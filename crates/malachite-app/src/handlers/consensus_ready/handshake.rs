// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use alloy_rpc_types_eth::BlockNumberOrTag;
use eyre::{eyre, Context};
use tracing::{debug, info, warn};

use arc_consensus_types::{BlockHash, Height};
use arc_eth_engine::capabilities::check_capabilities;
use arc_eth_engine::engine::{EngineAPI, EthereumAPI};
use arc_eth_engine::json_structures::ExecutionBlock;

use crate::finalize::{halt_on_rejected_block, BlockFinalizer, FinalizationFailure};
use crate::metrics::{AppMetrics, BindingHaltSite};
use crate::payload::{check_payload_binding, PayloadValidationResult, PayloadValidator};
use crate::store::repositories::{CertificatesRepository, PayloadsRepository};

#[derive(Debug)]
pub(super) struct HandshakeResult {
    pub(super) previous_block: ExecutionBlock,
    pub(super) latest_height: Height,
    pub(super) next_height: Height,
}

/// Target hash and heights needed to finish the handshake after a drive.
#[derive(Debug)]
pub(super) struct PendingCheckpointSync {
    /// Decided block hash from the CL's last certificate; the drive target.
    pub(super) target_hash: BlockHash,
    /// CL's latest committed height. Used as the drive target height and as
    /// `latest_height` on the finished handshake.
    pub(super) latest_height_cons: Height,
    /// EL height before the drive, for the replay-gap metric.
    pub(super) latest_height_el: Height,
}

/// What [`handshake_and_replay`] concluded.
#[derive(Debug)]
pub(super) enum HandshakeOutcome {
    /// EL and CL are reconciled; consensus can start.
    Complete(HandshakeResult),
    /// Missing decided payload. The caller must run the drive: it can take hours
    /// and must not block the app event loop.
    NeedsCheckpointSync(PendingCheckpointSync),
}

#[cfg(test)]
impl HandshakeOutcome {
    fn expect_complete(self) -> HandshakeResult {
        match self {
            Self::Complete(result) => result,
            other => panic!("expected a finished handshake, got {other:?}"),
        }
    }
}

/// Builds the handshake result once the EL sits at `latest_block`.
///
/// `latest_height_el` is the EL height *before* any replay or drive, so the
/// recorded gap reflects how far behind the EL started.
pub(super) fn finish_handshake(
    latest_block: ExecutionBlock,
    latest_height_el: Height,
    latest_height_cons: Height,
    metrics: &AppMetrics,
) -> HandshakeResult {
    let replayed_blocks = latest_height_cons
        .as_u64()
        .saturating_sub(latest_height_el.as_u64());
    metrics.set_handshake_replay_blocks(replayed_blocks);

    let next_height = Height::new(latest_block.block_number).increment();

    info!("🤝 Handshake complete: Next height will be {next_height}");

    HandshakeResult {
        previous_block: latest_block,
        latest_height: latest_height_cons,
        next_height,
    }
}

/// Reconciles the EL and the CL at start-up and returns the height consensus
/// resumes from, replaying any block the CL has committed but the EL has not.
///
/// `history_gap_allowed` says whether the node may start when the execution
/// layer is at a higher block than the consensus layer. If it may, consensus
/// resumes from the execution tip plus one and the blocks in between never get
/// certificates. If it may not, start-up fails.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handshake_and_replay(
    payload_validator: impl PayloadValidator,
    block_finalizer: impl BlockFinalizer,
    engine_api: impl EngineAPI,
    ethereum_api: impl EthereumAPI,
    certificates_repository: impl CertificatesRepository,
    payloads_repository: impl PayloadsRepository,
    metrics: &AppMetrics,
    history_gap_allowed: bool,
) -> eyre::Result<HandshakeOutcome> {
    // Node start-up: https://hackmd.io/@danielrachi/engine_api#Node-startup
    // Check compatibility with execution client
    {
        let _guard = metrics.start_engine_api_timer("check_capabilities");
        check_capabilities(&engine_api)
            .await
            .wrap_err("Call to check_capabilities failed in handshake_and_replay")?
    }

    // N.B. We only support the following cases:
    //
    // latest_height(EL) == latest_height(Consensus) --> Nothing to replay; when the
    // height is not genesis, the EL tip hash must match the certificate at that height
    // latest_height(EL) < latest_height(Consensus)  --> Replay all the missing blocks
    //
    // latest_height(EL) > latest_height(Consensus) is a supported start-up state
    // only on a node that prunes certificates. Such a node already accepts a
    // history that begins above genesis, so adopting the EL tip is fine.
    // On an archive node the same state is unrecoverable, because the skipped range
    // is never backfilled and the node would quietly stop being an archive, so it
    // stays fatal.

    let mut latest_block = {
        let _guard = metrics.start_engine_api_timer("get_block_by_number");
        ethereum_api
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await
            .wrap_err("Handshake: Could not get latest block from execution client")?
            .ok_or_else(|| eyre!("Handshake: Could not get latest block from execution client"))?
    };

    debug!("👉 Handshake: EL's latest_block: {:?}", latest_block);

    let latest_height_el = Height::new(latest_block.block_number);
    let latest_height_cons = certificates_repository
        .max_height()
        .await
        .wrap_err("Handshake: failed to get latest consensus height")?
        .unwrap_or_default();

    if latest_height_el > latest_height_cons {
        if history_gap_allowed {
            // Two ways to arrive here, both legitimate on a pruning node. A
            // previous boot's pipeline sync advanced the persisted EL toward the
            // network tip and the node restarted before consensus committed a
            // block, or the CL store was restored without a snapshot and starts
            // empty.
            //
            // Either way the resolution is the same. Adopt the EL tip as the
            // handshake baseline and let consensus resume from EL+1. Without this
            // branch the node exits here and crash-loops.
            let next_height = latest_height_el.increment();
            certificates_repository
                .advance_history_min_height(next_height)
                .await
                .wrap_err(
                    "Handshake: failed to advance certificate history to the consensus resume height",
                )?;

            info!(
                %latest_height_el,
                %latest_height_cons,
                %next_height,
                "🤝 Handshake: EL ahead of CL on a pruning node; adopting EL tip as baseline"
            );
            return Ok(HandshakeOutcome::Complete(HandshakeResult {
                previous_block: latest_block,
                latest_height: latest_height_el,
                next_height,
            }));
        }
        if latest_height_cons == Height::default() {
            return Err(eyre!(
                "Handshake: EL has blocks (height {latest_height_el}) but CL has no \
                committed state (height 0), and this node's current configuration \
                does not allow creating a new certificate history gap. Restore a \
                CL snapshot with `arc-node-consensus download`; if this was meant \
                to be a pruning node, start it with --full, --minimal, or \
                --prune.certificates.*"
            ));
        }
        return Err(eyre!(
            "Handshake: inconsistent state: EL latest height ({latest_height_el}) \
            is greater than CL latest committed height ({latest_height_cons}), and \
            this node's current configuration does not allow creating a new \
            certificate history gap. This may indicate CL database corruption or \
            a partial snapshot restore. Try re-downloading both snapshots with: \
            `arc-snapshots download`"
        ));
    }

    // Ensure EL hash equals CL hash
    if latest_height_el == latest_height_cons && latest_height_cons != Height::default() {
        ensure_el_hash_equals_cl_hash(latest_height_cons, &latest_block, &certificates_repository)
            .await?;
    }

    info!(
        "🤝 Handshake: EL latest height: {}, CL latest committed height: {}",
        latest_height_el, latest_height_cons
    );

    // Replay missing blocks from CL payloads. If a payload is missing at any height,
    // fall back to checkpoint sync using the block hash from the CL's latest certificate.
    let mut replay_height = latest_height_el.increment();
    while replay_height <= latest_height_cons {
        let previous_block = latest_block;

        match replay_block(
            replay_height,
            &previous_block,
            &payloads_repository,
            &payload_validator,
            &block_finalizer,
            metrics,
        )
        .await
        {
            Ok(block) => latest_block = block,
            Err(ReplayBlockError::PayloadMissing(h)) => {
                warn!(height = %h, latest_height_cons = %latest_height_cons, "🔄 Handshake: payload missing, triggering checkpoint sync");

                // This can happen when the EL does not shut down cleanly and does not flush a large
                // number of blocks to disk, "lower" than what the CL has pruned to. In that case, no
                // payload will be found to replay, since neither the CL's DB (due to pruning) or the
                // EL (due to the bad shutdown) will have it.
                //
                // In this case, we take the decided blockhash from the last stored certificate, and
                // trigger a checkpoint sync on the EL.
                let certificate = certificates_repository
                    .get(latest_height_cons)
                    .await
                    .wrap_err("Handshake: failed to get certificate")?
                    .ok_or_else(|| {
                        eyre!("Handshake: no certificate at height {latest_height_cons}")
                    })?;

                // The drive itself belongs to the caller, off the app event loop.
                return Ok(HandshakeOutcome::NeedsCheckpointSync(
                    PendingCheckpointSync {
                        target_hash: certificate.certificate.value_id.block_hash(),
                        latest_height_cons,
                        latest_height_el,
                    },
                ));
            }
            Err(ReplayBlockError::Fatal(e)) => {
                return Err(e);
            }
        }

        replay_height = replay_height.increment();
    }

    Ok(HandshakeOutcome::Complete(finish_handshake(
        latest_block,
        latest_height_el,
        latest_height_cons,
        metrics,
    )))
}

async fn ensure_el_hash_equals_cl_hash(
    height: Height,
    latest_block: &ExecutionBlock,
    certificates_repository: impl CertificatesRepository,
) -> eyre::Result<()> {
    let certificate = certificates_repository
        .get(height)
        .await
        .wrap_err("Handshake: failed to get certificate")?
        .ok_or_else(|| eyre!("Handshake: no certificate at height {height}"))?;

    let el_hash = latest_block.block_hash;
    let decided_hash = certificate.certificate.value_id.block_hash();

    if el_hash != decided_hash {
        return Err(eyre!(
            "Handshake: inconsistent state: EL and CL are both at height {height}, but the EL tip hash ({el_hash}) differs from the block the CL decided ({decided_hash}). Resync the execution client, or repair the execution fork with EL-fork tooling."
        ));
    }

    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum ReplayBlockError {
    /// The payload for this height was not found in the repository during replay.
    #[error("payload missing at height {0}")]
    PayloadMissing(Height),
    /// Binding, store, or Engine API failure.
    #[error(transparent)]
    Fatal(eyre::Report),
}

impl From<eyre::Report> for ReplayBlockError {
    fn from(err: eyre::Report) -> Self {
        Self::Fatal(err)
    }
}

/// Replays a single previously-decided block during startup.
///
/// Fetches the stored execution payload for the given `height`,
/// validates it via the engine, and finalises it with a
/// fork-choice update. This brings the execution client back
/// in sync with the consensus layer when the EL is behind.
///
/// Returns the resulting [`ExecutionBlock`] so the caller can
/// chain consecutive replays.
///
/// A rejection at this stage halts the node, as on the decided path:
/// the block was already decided by consensus, so every boot would
/// re-derive the verdict. No
/// [`InvalidPayload`][crate::invalid_payloads::InvalidPayload] is recorded.
async fn replay_block(
    height: Height,
    previous_block: &ExecutionBlock,
    payloads_repository: impl PayloadsRepository,
    payload_validator: impl PayloadValidator,
    block_finalizer: impl BlockFinalizer,
    metrics: &AppMetrics,
) -> Result<ExecutionBlock, ReplayBlockError> {
    info!("🔄 Replay: replaying block at height {height} from Consensus to Execution Client");

    let payload = match payloads_repository.get(height).await {
        Ok(Some(payload)) => payload,
        Ok(None) => return Err(ReplayBlockError::PayloadMissing(height)),
        Err(e) => {
            return Err(ReplayBlockError::Fatal(eyre::Report::from(e).wrap_err(
                format!("Replay: failed to fetch payload for height {height}"),
            )));
        }
    };

    let payload_hash = payload.block_hash();

    // The handshake takes the consensus position from the block number of the
    // replayed payload, so a payload that does not chain to `previous_block`
    // moves that position. Stop instead.
    if let Err(error) = check_payload_binding(&payload, height, Some(previous_block)) {
        metrics.inc_binding_halt_count(BindingHaltSite::Replay);

        return Err(eyre!(
            "Replay: payload {payload_hash} is not bound to its place in the chain at height {height}: {error}"
        )
        .into());
    }

    // EngineAPI: New payload
    let result = payload_validator
        .validate_payload(&payload)
        .await
        .map_err(|e| {
            ReplayBlockError::Fatal(e.wrap_err(format!(
                "Payload validation failed while replaying block at height={height}, payload_hash={payload_hash}"
            )))
        })?;

    if let PayloadValidationResult::Invalid { reason } = result {
        return Err(halt_on_rejected_block(
            metrics,
            height,
            format!(
                "Replay: Execution payload validation failed for block {payload_hash}: {reason}"
            ),
        )
        .into());
    }

    // EngineAPI: ForkchoiceUpdated
    let (new_latest_block, latest_valid_hash) = match block_finalizer
        .finalize_decided_block(height, &payload)
        .await
    {
        Ok(finalized) => finalized,
        Err(e) if FinalizationFailure::classify(&e).is_terminal() => {
            return Err(halt_on_rejected_block(
                metrics,
                height,
                format!("Replay: forkchoice update rejected block {payload_hash}: {e:#}"),
            )
            .into());
        }
        Err(e) => {
            return Err(ReplayBlockError::Fatal(e.wrap_err(format!(
                "Failed to finalize block while replaying height={height}, payload_hash={payload_hash}"
            ))));
        }
    };

    info!(
        "🔍 Replay: Updated canonical latest block; timestamp: {:?}, hash {:?}",
        new_latest_block.timestamp, latest_valid_hash
    );

    Ok(new_latest_block)
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::*;
    use super::*;
    use crate::finalize::MockBlockFinalizer;
    use crate::payload::MockPayloadValidator;
    use crate::store::repositories::mocks::{MockCertificatesRepository, MockPayloadsRepository};
    use crate::utils::HaltAndWait;
    use arc_eth_engine::engine::{ForkchoiceNotApplied, ForkchoiceVerdict};

    use arc_consensus_types::{
        CommitCertificateType, Round, StoredCommitCertificate, ValueId, B256,
    };
    use arc_eth_engine::mocks::{MockEngineAPI, MockEthereumAPI};
    use eyre::eyre;
    use malachitebft_core_types::CommitCertificate;
    use mockall::predicate::*;

    fn stored_commit_certificate(height: Height, block_hash: B256) -> StoredCommitCertificate {
        StoredCommitCertificate {
            certificate: CommitCertificate::new(
                height,
                Round::new(0),
                ValueId::new(block_hash),
                vec![],
            ),
            certificate_type: CommitCertificateType::Minimal,
            proposer: None,
        }
    }

    // Test 1: Exact sync (EL == CL)
    #[tokio::test]
    async fn test_exact_sync_no_replay_needed() {
        let el_height = 5u64;
        let cl_height = Height::new(el_height);
        let latest_block = test_execution_block(el_height, 1000);
        let expected_replayed = 0u64;

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().never();

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer.expect_finalize_decided_block().never();

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block, el_height);

        let tip_hash = latest_block.block_hash;
        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));
        certificates_repo.expect_get().return_once(move |height| {
            assert_eq!(height, cl_height);
            Ok(Some(stored_commit_certificate(cl_height, tip_hash)))
        });

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().never();

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result.unwrap().expect_complete();

        assert_eq!(previous_block.block_number, el_height);
        assert_eq!(previous_block.block_hash, tip_hash);
        assert_eq!(latest_height, cl_height);
        assert_eq!(next_height, cl_height.increment());
        assert_eq!(metrics.get_handshake_replay_blocks(), expected_replayed);
    }

    // Test 2: Single block replay (EL + 1 == CL)
    /// A stored payload that reports another block number moves the consensus
    /// position the handshake derives from it, so the handshake stops instead.
    #[tokio::test]
    async fn replay_stops_on_a_payload_that_reports_another_height() {
        let el_height = 4u64;
        let cl_height = Height::new(el_height + 1);
        let latest_block_el = test_execution_block(el_height, 1000);

        // The payload for height 5 reports block number 2.
        let payload_to_replay = test_payload(2, 1100);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().times(0);

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer.expect_finalize_decided_block().times(0);

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .return_once(move |_| Ok(Some(payload_to_replay)));

        let metrics = test_metrics();

        let error = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await
        .expect_err("an unbound stored payload must stop the handshake");

        assert!(
            error
                .to_string()
                .contains("is not bound to its place in the chain"),
            "got: {error:#}",
        );
        assert_eq!(metrics.get_binding_halt_count(BindingHaltSite::Replay), 1);
    }

    #[tokio::test]
    async fn test_single_block_replay() {
        let el_height = 4u64;
        let cl_height = Height::new(el_height + 1);
        let latest_block_el = test_execution_block(el_height, 1000);
        let replayed_block = test_execution_block(cl_height.as_u64(), 1100);
        let payload_to_replay = test_payload(cl_height.as_u64(), 1100);
        let expected_replayed = 1u64;

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .return_once(move |p| {
                assert_eq!(p.execution_block_number(), cl_height.as_u64());

                Ok(PayloadValidationResult::Valid)
            });

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer
            .expect_finalize_decided_block()
            .return_once(move |h, p| {
                assert_eq!(h, cl_height);
                assert_eq!(p.execution_block_number(), cl_height.as_u64());

                Ok((replayed_block, replayed_block.block_hash))
            });

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().return_once(move |h| {
            assert_eq!(h, cl_height);
            Ok(Some(payload_to_replay))
        });

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result.unwrap().expect_complete();

        assert_eq!(previous_block.block_number, cl_height.as_u64());
        assert_eq!(latest_height, cl_height);
        assert_eq!(next_height, cl_height.increment());
        assert_eq!(metrics.get_handshake_replay_blocks(), expected_replayed);
    }

    #[tokio::test]
    async fn test_validate_payload_error_during_replay() {
        let el_height = 4u64;
        let cl_height = Height::new(el_height + 1);
        let latest_block_el = test_execution_block(el_height, 1000);
        let payload_to_replay = test_payload(cl_height.as_u64(), 1100);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .return_once(|_| Err(eyre!("EL temporarily unavailable")));

        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(1)
            .return_once(move |_| Ok(Some(payload_to_replay)));

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Payload validation failed while replaying block"),
            "expected validation error, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_latest_block_error_propagates() {
        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .times(1)
            .returning(|_| Err(eyre!("EL temporarily unavailable")));

        let certificates_repo = MockCertificatesRepository::new();
        let payloads_repo = MockPayloadsRepository::new();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err = result.unwrap_err();
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("Handshake: Could not get latest block from execution client"),
            "expected wrap message, got: {err_msg}"
        );
        assert!(
            err_msg.contains("EL temporarily unavailable"),
            "expected chained EL error, got: {err_msg}"
        );
    }

    async fn do_multiple_block_replay(num_blocks: usize) {
        let el_height = 3u64;
        let cl_height = Height::new(el_height + num_blocks as u64);
        let latest_block_el = test_execution_block(el_height, 1000);
        let expected_replayed = num_blocks as u64;

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(num_blocks)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer
            .expect_finalize_decided_block()
            .times(num_blocks)
            .returning(|height, _| {
                let h = height.as_u64();
                let block = test_execution_block(h, 1000 + h);
                Ok((block, block.block_hash))
            });

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(num_blocks)
            .returning(|height| Ok(Some(test_payload(height.as_u64(), 1000 + height.as_u64()))));

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result.unwrap().expect_complete();

        assert_eq!(previous_block.block_number, cl_height.as_u64());
        assert_eq!(latest_height, cl_height);
        assert_eq!(next_height, cl_height.increment());
        assert_eq!(metrics.get_handshake_replay_blocks(), expected_replayed);
    }

    // Test 3: Multiple block replay (EL + i == CL)
    #[tokio::test]
    async fn test_multiple_block_replay() {
        for i in 1..=10 {
            println!("multiple_block_replay: Running test with {i} blocks");
            do_multiple_block_replay(i).await;
        }
    }

    // Test 4: Fresh start (both at genesis)
    #[tokio::test]
    async fn test_fresh_start_at_genesis() {
        let el_height = 0u64;
        let cl_height = Height::new(0);
        let genesis_block = test_execution_block(el_height, 0);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().never();

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer.expect_finalize_decided_block().never();

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(genesis_block, el_height);

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));
        certificates_repo.expect_get().never();

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().never();

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result.unwrap().expect_complete();

        assert_eq!(previous_block.block_number, 0);
        assert_eq!(latest_height, Height::new(0));
        assert_eq!(next_height, Height::new(1));
    }

    // Test 5: EL ahead of CL (generic case — both have data but EL is further).
    // history_gap_allowed=false is an archive node, where this stays fatal.
    #[tokio::test]
    async fn test_el_ahead_of_cl_error() {
        let el_height = 10u64;
        let cl_height = Height::new(5);
        let latest_block_el = test_execution_block(el_height, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let payloads_repo = MockPayloadsRepository::new();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("EL latest height (10)"),
            "should include the EL height, got: {err_msg}"
        );
        assert!(
            err_msg.contains("CL latest committed height (5)"),
            "should include the CL height, got: {err_msg}"
        );
        assert!(
            err_msg.contains("does not allow creating a new certificate history gap"),
            "should state the history gap restriction, got: {err_msg}"
        );
        assert!(
            err_msg.contains("CL database corruption"),
            "should name CL database corruption, got: {err_msg}"
        );
        assert!(
            err_msg.contains("partial snapshot restore"),
            "should name a partial snapshot restore, got: {err_msg}"
        );
        assert!(
            err_msg.contains("arc-snapshots download"),
            "should name the snapshot download command, got: {err_msg}"
        );
    }

    // Test 5b: EL has data but CL is at height 0, on an archive node. Fatal, and
    // the message must point at both ways out.
    #[tokio::test]
    async fn test_el_ahead_of_cl_missing_snapshot() {
        let el_height = 10u64;
        let latest_block_el = test_execution_block(el_height, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api =
            setup_mock_ethereum_api_with_block(latest_block_el, Height::default().as_u64());

        // CL has no data — max_height returns None → defaults to Height(0)
        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(None));

        let payloads_repo = MockPayloadsRepository::new();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("EL has blocks (height 10)"),
            "should include the EL height, got: {err_msg}"
        );
        assert!(
            err_msg.contains("CL has no committed state (height 0)"),
            "should include the CL height, got: {err_msg}"
        );
        assert!(
            err_msg.contains("does not allow creating a new certificate history gap"),
            "should state the history gap restriction, got: {err_msg}"
        );
        assert!(
            err_msg.contains("arc-node-consensus download"),
            "should name the CL snapshot download command, got: {err_msg}"
        );
        assert!(
            err_msg.contains("--full"),
            "should name the full pruning preset, got: {err_msg}"
        );
        assert!(
            err_msg.contains("--minimal"),
            "should name the minimal pruning preset, got: {err_msg}"
        );
        assert!(
            err_msg.contains("--prune.certificates.*"),
            "should name the certificate pruning option, got: {err_msg}"
        );
    }

    // Test 5c: EL ahead of CL (both non-zero) on a pruning node, so tolerated.
    // Mirrors Test 5, but with history_gap_allowed=true the handshake must not
    // error; it adopts the EL tip as the baseline so consensus resumes from EL+1.
    // The skipped heights hold no certificates, so the handshake also raises the
    // history to EL+1.
    #[tokio::test]
    async fn test_el_ahead_of_cl_tolerated_when_history_gap_allowed() {
        let el_height = 10u64;
        let cl_height = Height::new(5);
        let latest_block_el = test_execution_block(el_height, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));
        certificates_repo
            .expect_advance_history_min_height()
            .with(eq(Height::new(el_height).increment()))
            .times(1)
            .returning(|_| Ok(()));
        certificates_repo.expect_get().never();

        // The CL trails the EL, so nothing may be replayed.
        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().never();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            true,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result
            .expect("EL-ahead-of-CL must be tolerated on a pruning node")
            .expect_complete();
        assert_eq!(previous_block.block_number, el_height);
        assert_eq!(latest_height, Height::new(el_height));
        assert_eq!(next_height, Height::new(el_height).increment());
    }

    // Test 5d: EL has blocks but CL is empty (height 0) on a pruning node. Two
    // ways in: the pipeline-sync crash-loop scenario, where the EL reached the tip
    // and the node restarted before committing anything, and an execution-only
    // snapshot restore, where the CL store was never populated. Both must adopt
    // the EL tip instead of demanding a CL snapshot.
    #[tokio::test]
    async fn test_el_ahead_of_empty_cl_tolerated_when_history_gap_allowed() {
        let el_height = 11885u64;
        let latest_block_el = test_execution_block(el_height, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api =
            setup_mock_ethereum_api_with_block(latest_block_el, Height::default().as_u64());

        // CL has no data — max_height returns None → defaults to Height(0).
        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(None));
        certificates_repo
            .expect_advance_history_min_height()
            .with(eq(Height::new(el_height).increment()))
            .times(1)
            .returning(|_| Ok(()));
        certificates_repo.expect_get().never();

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().never();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            true,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result
            .expect("EL-ahead-of-empty-CL must be tolerated on a pruning node")
            .expect_complete();
        assert_eq!(previous_block.block_number, el_height);
        assert_eq!(latest_height, Height::new(el_height));
        assert_eq!(next_height, Height::new(el_height).increment());
    }

    // Test 6: Missing latest block from EL
    #[tokio::test]
    async fn test_missing_latest_block_from_el() {
        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_no_block();

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo.expect_max_height().never();

        let payloads_repo = MockPayloadsRepository::new();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("Could not get latest block from execution client"));
    }

    // Test 7: Missing payload during replay triggers checkpoint sync, which fails
    // if the CL's latest certificate is also missing (corrupted CL DB)
    #[tokio::test]
    async fn test_missing_payload_and_certificate_during_replay() {
        let el_height = 4u64;
        let cl_height = Height::new(5);
        let latest_block_el = test_execution_block(el_height, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        // No payload found for replay height
        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().times(1).returning(|_| Ok(None));

        // Will fallback to checkpoint sync, but no certificate found either
        certificates_repo.expect_get().return_once(move |height| {
            assert_eq!(height, cl_height);
            Ok(None)
        });

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("no certificate at height"));
    }

    // Test 8: Invalid payload during replay
    #[tokio::test]
    async fn test_invalid_payload_during_replay() {
        let el_height = 4u64;
        let cl_height = Height::new(5);
        let latest_block_el = test_execution_block(el_height, 1000);
        let payload_to_replay = test_payload(5, 1100);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .return_once(|_| {
                Ok(PayloadValidationResult::Invalid {
                    reason: "test".into(),
                })
            });

        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(1)
            .return_once(move |_| Ok(Some(payload_to_replay.clone())));

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let error = result.unwrap_err();
        assert!(error.downcast_ref::<HaltAndWait>().is_some(), "{error:#}");
        assert!(format!("{error:#}").contains("Execution payload validation failed"));
        assert_eq!(metrics.get_finalization_rejected(), 1);
    }

    // Test 9: Finalization failure during replay
    #[tokio::test]
    async fn test_finalization_failure_during_replay() {
        let el_height = 4u64;
        let cl_height = Height::new(5);
        let latest_block_el = test_execution_block(el_height, 1000);
        let payload_to_replay = test_payload(5, 1100);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer
            .expect_finalize_decided_block()
            .times(1)
            .returning(|_, _| Err(eyre!("Finalization failed")));

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(1)
            .returning(move |_| Ok(Some(payload_to_replay.clone())));

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let error = result.unwrap_err();
        assert!(error.downcast_ref::<HaltAndWait>().is_none(), "{error:#}");
        assert!(error.to_string().contains("Failed to finalize block"));
        assert_eq!(metrics.get_finalization_rejected(), 0);
    }

    #[tokio::test]
    async fn a_rejected_forkchoice_during_replay_halts() {
        let cl_height = Height::new(5);
        let latest_block_el = test_execution_block(4, 1000);
        let payload_to_replay = test_payload(5, 1100);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer
            .expect_finalize_decided_block()
            .times(1)
            .returning(|_, _| {
                Err(eyre::Report::new(ForkchoiceNotApplied {
                    head_block_hash: B256::repeat_byte(0x22),
                    verdict: ForkchoiceVerdict::Invalid {
                        validation_error: "bad state root".into(),
                    },
                }))
            });

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(1)
            .returning(move |_| Ok(Some(payload_to_replay.clone())));

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let error = result.unwrap_err();
        assert!(error.downcast_ref::<HaltAndWait>().is_some(), "{error:#}");
        assert!(format!("{error:#}").contains("bad state root"));
        assert_eq!(metrics.get_finalization_rejected(), 1);
    }

    // Test 10: Capability check failure
    #[tokio::test]
    async fn test_capability_check_failure() {
        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_exchange_capabilities()
            .return_once(|| Err(eyre!("Capability check failed")));

        let ethereum_api = setup_mock_ethereum_api_with_block(test_execution_block(5, 1000), 5);

        let certificates_repo = MockCertificatesRepository::new();
        let payloads_repo = MockPayloadsRepository::new();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("check_capabilities"));
    }

    // Test 11: Empty consensus DB with the EL still at genesis.
    // Tests 5b and 5d cover an empty CL under an EL that is ahead of the CL.
    #[tokio::test]
    async fn test_empty_consensus_db_at_genesis() {
        let el_height = 0u64;
        let genesis_block = test_execution_block(el_height, 0);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().never();

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer.expect_finalize_decided_block().never();

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(genesis_block, el_height);

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(|| Ok(None)); // Empty DB returns None
        certificates_repo.expect_get().never();

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().never();

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result.unwrap().expect_complete();

        assert_eq!(previous_block.block_number, 0);
        assert_eq!(latest_height, Height::new(0)); // Defaults to 0
        assert_eq!(next_height, Height::new(1));
    }

    #[tokio::test]
    async fn handshake_fails_when_equal_height_tip_hash_differs() {
        let height = Height::new(5);
        let latest_block = test_execution_block(5, 1000);
        let el_hash = latest_block.block_hash;
        let decided_hash = B256::repeat_byte(0xAA);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().never();

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer.expect_finalize_decided_block().never();

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block, height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(height)));
        certificates_repo.expect_get().return_once(move |h| {
            assert_eq!(h, height);
            Ok(Some(stored_commit_certificate(height, decided_hash)))
        });

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().never();

        let metrics = test_metrics();

        let err_msg = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err_msg.contains("inconsistent state"));
        assert!(err_msg.contains(&format!("{}", el_hash)));
        assert!(err_msg.contains(&format!("{}", decided_hash)));
        assert!(err_msg.contains("both at height 5"));
        assert!(err_msg.contains("Resync the execution client"));
        assert!(err_msg.contains("EL-fork tooling"));
    }

    #[tokio::test]
    async fn handshake_fails_when_certificate_missing_at_equal_height() {
        let height = Height::new(5);
        let latest_block = test_execution_block(5, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block, height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(height)));
        certificates_repo.expect_get().return_once(move |h| {
            assert_eq!(h, height);
            Ok(None)
        });

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo.expect_get().never();

        let metrics = test_metrics();

        let err_msg = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err_msg.contains("no certificate at height 5"));
    }

    #[tokio::test]
    async fn handshake_fails_when_tip_certificate_read_fails() {
        let height = Height::new(5);
        let latest_block = test_execution_block(5, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block, height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(height)));
        certificates_repo.expect_get().return_once(move |h| {
            assert_eq!(h, height);
            Err(std::io::Error::other("certificate read failed"))
        });

        let payloads_repo = MockPayloadsRepository::new();
        let metrics = test_metrics();

        let err_msg = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err_msg.contains("failed to get certificate"));
    }

    // Test 12: Large gap replay
    #[tokio::test]
    async fn test_large_gap_replay() {
        let el_height = 0u64;
        let cl_height = Height::new(20);
        let latest_block_el = test_execution_block(el_height, 0);

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(20) // Heights 1 to 20
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer
            .expect_finalize_decided_block()
            .times(20)
            .returning(|height, _| {
                let h = height.as_u64();
                let block = test_execution_block(h, h * 100);
                Ok((block, block.block_hash))
            });

        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(20)
            .returning(|height| Ok(Some(test_payload(height.as_u64(), height.as_u64() * 100))));

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = result.unwrap().expect_complete();

        assert_eq!(previous_block.block_number, 20);
        assert_eq!(latest_height, cl_height);
        assert_eq!(next_height, Height::new(21));
    }

    // Test 17: Repository errors propagate correctly
    #[tokio::test]
    async fn test_certificates_repo_error_propagates() {
        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(test_execution_block(5, 1000), 5);

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(|| Err(std::io::Error::other("Decided blocks fetch error")));

        let payloads_repo = MockPayloadsRepository::new();
        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("failed to get latest consensus height"));
    }

    #[tokio::test]
    async fn test_payloads_repo_error_propagates() {
        let el_height = 4u64;
        let cl_height = Height::new(5);
        let latest_block_el = test_execution_block(el_height, 1000);

        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();
        let ethereum_api = setup_mock_ethereum_api_with_block(latest_block_el, cl_height.as_u64());

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(1)
            .returning(|_| Err(std::io::Error::other("Payload fetch error")));

        let metrics = test_metrics();

        let result = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await;

        let err = result.unwrap_err();
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("Replay: failed to fetch payload"),
            "Expected payload fetch error, got: {err_msg}"
        );
        assert!(
            err_msg.contains("Payload fetch error"),
            "expected chained store error, got: {err_msg}"
        );
    }

    // Test: Partial replay then checkpoint sync
    // Replays heights 5..7 successfully, payload missing at height 8,
    // triggers checkpoint sync from that point.
    // This also covers the case where height 5 (or initial height) does not
    // have a payload in the repository.
    #[tokio::test]
    async fn test_partial_replay_then_checkpoint_sync() {
        use arc_consensus_types::{CommitCertificateType, Round, StoredCommitCertificate, ValueId};
        use malachitebft_core_types::CommitCertificate;

        // Replay covers heights [5, 10]
        let el_height = 4u64;
        let cl_height = Height::new(10);

        let check_point_block_hash = B256::repeat_byte(0xAA);
        let latest_block_el = test_execution_block(el_height, 1000);

        // Heights 5, 6, 7 replay successfully; height 8 is missing
        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(3)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut block_finalizer = MockBlockFinalizer::new();
        block_finalizer
            .expect_finalize_decided_block()
            .times(3)
            .returning(|height, _| {
                assert!(height >= Height::new(5) && height <= Height::new(7));
                let h = height.as_u64();
                let block = test_execution_block(h, 1000 + h);
                Ok((block, block.block_hash))
            });

        // The drive belongs to the caller, so the handshake must not send the FCU.
        let mut engine_api = setup_mock_engine_api_success();
        engine_api.expect_forkchoice_updated().never();

        // Only the handshake's own initial EL tip read; no checkpoint polling.
        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .return_once(move |_| Ok(Some(latest_block_el)));

        // Simulate having a cert at the latest height
        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(cl_height)));
        certificates_repo.expect_get().return_once(move |_| {
            Ok(Some(StoredCommitCertificate {
                certificate: CommitCertificate::new(
                    cl_height,
                    Round::new(0),
                    ValueId::new(check_point_block_hash),
                    vec![],
                ),
                certificate_type: CommitCertificateType::Minimal,
                proposer: None,
            }))
        });

        let mut payloads_repo = MockPayloadsRepository::new();
        payloads_repo
            .expect_get()
            .times(4) // 3 successful + 1 missing at height 8
            .returning(|height| {
                let h = height.as_u64();
                if h <= 7 {
                    Ok(Some(test_payload(h, 1000 + h)))
                } else {
                    Ok(None)
                }
            });

        let metrics = test_metrics();

        let outcome = handshake_and_replay(
            &payload_validator,
            &block_finalizer,
            &engine_api,
            &ethereum_api,
            &certificates_repo,
            &payloads_repo,
            &metrics,
            false,
        )
        .await
        .unwrap();

        let HandshakeOutcome::NeedsCheckpointSync(PendingCheckpointSync {
            target_hash,
            latest_height_cons,
            latest_height_el,
        }) = outcome
        else {
            panic!("a missing payload must hand the drive back to the caller");
        };
        assert_eq!(target_hash, check_point_block_hash);
        assert_eq!(latest_height_cons, cl_height);
        assert_eq!(latest_height_el, Height::new(el_height));
    }

    /// The caller's half of the recovery: driving the EL to the requested target
    /// then folding the result back into a handshake result.
    #[tokio::test]
    async fn test_checkpoint_request_drives_el_and_finishes_handshake() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        use super::super::pipeline_sync::checkpoint_sync;

        let el_height = Height::new(4);
        let cl_height = Height::new(10);
        let check_point_block_hash = B256::repeat_byte(0xAA);
        let check_point_block = ExecutionBlock {
            block_hash: check_point_block_hash,
            block_number: cl_height.as_u64(),
            parent_hash: B256::repeat_byte(0x09),
            timestamp: 2000,
        };

        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(move |_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Syncing,
                    None,
                )))
            });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(cl_height.as_u64())))
            .returning(move |_| Ok(Some(check_point_block)));
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| Ok(Some(check_point_block)));

        let block = checkpoint_sync(
            check_point_block_hash,
            cl_height,
            &engine_api,
            &ethereum_api,
        )
        .await
        .expect("a drive the EL accepts and completes must succeed");

        let metrics = test_metrics();
        let HandshakeResult {
            previous_block,
            latest_height,
            next_height,
        } = finish_handshake(block, el_height, cl_height, &metrics);

        assert_eq!(previous_block.block_hash, check_point_block_hash);
        assert_eq!(previous_block.block_number, cl_height.as_u64());
        assert_eq!(latest_height, cl_height);
        assert_eq!(next_height, cl_height.increment());
        assert_eq!(metrics.get_handshake_replay_blocks(), 6);
    }
}

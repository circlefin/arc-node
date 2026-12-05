// Copyright 2026 Circle Internet Group, Inc. All rights reserved.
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

use eyre::eyre;
use tracing::{debug, error, info, warn};

use malachitebft_app_channel::Reply;
use malachitebft_core_types::CommitCertificate;

use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::{ArcContext, Height};
use arc_eth_engine::engine::Engine;
use arc_eth_engine::json_structures::ExecutionBlock;

use crate::block::ConsensusBlock;
use crate::handlers::finalized::{self, DecidedHeight};
use crate::metrics::{AppMetrics, BindingHaltSite};
use crate::payload::check_payload_binding;
use crate::schedule::BlockSchedule;
use crate::state::State;
use crate::store::repositories::{DecidedBlocksRepository, UndecidedBlocksRepository};
use crate::store::services::{ProdPruningService, PruningService};
use crate::store::StoreError;
use crate::utils::sync_state::sync_state;
use crate::utils::HaltAndWait;

/// Handles the `Decided` message from the consensus engine.
///
/// This is called when the consensus engine has decided on a value for a given height and round.
/// It makes the decision durable, then spawns the forkchoice update that makes the block canonical
/// on the execution layer. The `Finalized` message that follows waits for that task and ends the
/// height on its outcome.
///
/// The execution-layer call runs off the event loop, so this handler cannot block on the engine.
/// The payload was already executed by `newPayload` at proposal validation, long before any vote.
///
/// The `commit_ack` channel is consumed once the certificate is durably stored, so the sync actor
/// can advertise the new tip height. If the commit fails before the store completes (block lookup
/// or storage error), the channel is dropped and no acknowledgement is sent.
#[tracing::instrument(
    name = "decided",
    skip_all,
    fields(
        height = %certificate.height,
        round = %certificate.round,
    )
)]
pub async fn handle(
    state: &mut State,
    engine: &Engine,
    certificate: CommitCertificate<ArcContext>,
    commit_ack: Reply<()>,
) -> eyre::Result<()> {
    let decided_height = certificate.height;
    let decided_value_id = certificate.value_id;

    finalized::refuse_if_in_flight(state.finalization.take(), decided_height)?;

    store_proposal_monitor_on_decision(state, decided_height, &decided_value_id).await;

    let previous_block = state.previous_block;
    let (store, metrics) = (state.store(), state.metrics());

    let pruning_service = ProdPruningService::new(store, &state.config().prune);

    let execution_payload = decide(
        store, // undecided blocks repository
        store, // decided blocks repository
        pruning_service,
        certificate,
        metrics,
        commit_ack,
        previous_block.as_ref(),
    )
    .await
    .inspect_err(|e| error!("🔴 Failed to process decided value: {e:#}"))?;

    info!("🟢 Successfully committed the decided value");

    let catch_up_threshold = state.env_config().sync_catch_up_threshold;
    let schedule = state
        .consensus_params()
        .target_block_time()
        .and_then(BlockSchedule::new);
    let new_sync_state = sync_state(
        execution_payload.execution_timestamp(),
        execution_payload.execution_block_number(),
        schedule,
        catch_up_threshold,
    );
    state.sync_state = new_sync_state;

    let decided = DecidedHeight {
        height: decided_height,
        execution_payload,
        sync_state: new_sync_state,
    };
    state.finalization = Some(finalized::spawn(state, engine, decided));

    Ok(())
}

/// Update proposal monitor data upon decision.
async fn store_proposal_monitor_on_decision(
    state: &mut State,
    decided_height: Height,
    decided_value_id: &arc_consensus_types::ValueId,
) {
    let Some(mut monitor) = state.proposal_monitor.take() else {
        warn!(%decided_height, "No proposal monitor found for decided height");
        return;
    };
    assert!(monitor.height == decided_height);

    monitor.mark_decided(decided_value_id);

    if let Err(e) = state.store().store_proposal_monitor_data(monitor).await {
        error!(
            %decided_height,
            "Failed to store proposal monitor data: {e}"
        );
    }
}

/// Makes the decision durable, acknowledges it, and returns the payload to make
/// canonical.
///
/// The `commit_ack` channel is consumed inside `commit` once the certificate has been durably
/// stored. If we error out before reaching the store (block lookup), the channel is dropped here
/// without firing.
///
/// Every rejection here reads only durable state, so a restart re-derives it: those end as
/// [`HaltAndWait`]. Failures of the store itself may clear on their own, so they propagate and
/// end the process instead.
async fn decide(
    undecided_blocks: impl UndecidedBlocksRepository,
    decided_blocks: impl DecidedBlocksRepository,
    pruning_service: impl PruningService,
    certificate: CommitCertificate<ArcContext>,
    metrics: &AppMetrics,
    commit_ack: Reply<()>,
    previous_block: Option<&ExecutionBlock>,
) -> eyre::Result<ArcPayload> {
    let height = certificate.height;
    let round = certificate.round;
    let value_id = certificate.value_id;

    // Prefer a valid block across rounds. If none exists, retain any matching row so
    // the checks below can distinguish an invalid block from a missing payload.
    let block = match undecided_blocks
        .get_valid_by_hash(height, value_id.block_hash())
        .await
    {
        Ok(Some(block)) => block,
        Ok(None) => match undecided_blocks
            .get_by_hash(height, value_id.block_hash())
            .await
        {
            Ok(Some(block)) => block,
            Ok(None) => {
                // The network committed a value whose payload this node does not
                // hold. Every boot reads the same rows and lands here again.
                return Err(HaltAndWait::new(format!(
                    "cannot find undecided block for certificate with height={height}, \
                     round={round}, value_id={value_id}"
                ))
                .into());
            }
            Err(e) => {
                return Err(eyre!(
                    "Failed to retrieve undecided block for certificate with height={height}, round={round}, value_id={value_id}: {e}"
                ));
            }
        },
        Err(e) => {
            return Err(eyre!(
                "Failed to retrieve undecided block for certificate with height={height}, round={round}, value_id={value_id}: {e}"
            ));
        }
    };

    // Binding before the stored verdict. Every ingestion path rejects an unbound
    // payload before consensus votes on it, so reaching this point means an
    // invariant broke. The certificate is already durable and already advertised,
    // so the node stops here whatever the row reads.
    if let Err(error) = check_payload_binding(&block.execution_payload, height, previous_block) {
        error!(
            %height, %round, %value_id,
            "🛑 Chain anomaly: decided payload is not bound to its place in the chain; halting",
        );

        metrics.inc_binding_halt_count(BindingHaltSite::Decided);

        return Err(HaltAndWait::new(format!(
            "decided payload is not bound to its place in the chain at height={height}, \
             round={round}, value_id={value_id}: {error}"
        ))
        .into());
    }

    // Only finalize a block the engine marked valid. The verdict came from
    // `newPayload`, so it is a property of the block, not of this run: the
    // network decided a value this node's execution layer rejects.
    if !block.validity.is_valid() {
        return Err(HaltAndWait::new(format!(
            "refusing to finalize undecided block marked invalid for certificate with \
             height={height}, round={round}, value_id={value_id}"
        ))
        .into());
    }

    debug!(
        "🎁 Block size: {:?}, payload size: {:?}",
        block.size_bytes(),
        block.payload_size()
    );

    // Commit the decision to the store before finalizing the block.
    // This way we ensure that latest decided height >= latest finalized block.
    commit(
        decided_blocks,
        pruning_service,
        certificate,
        &block,
        commit_ack,
    )
    .await
    .map_err(|e| {
        if e.downcast_ref::<HaltAndWait>().is_some() {
            e
        } else {
            e.wrap_err(format!(
                "Failed to commit block at height={height}, round={round}, value_id={value_id}"
            ))
        }
    })?;

    Ok(block.execution_payload)
}

/// Stores the decision, acknowledges it, then cleans up stale consensus data and prunes
/// historical certificates.
///
/// The `commit_ack` channel is consumed immediately after the certificate is durably stored —
/// before any post-store work — so the sync actor learns the new tip even if a later step fails.
/// If the store itself fails, the channel is dropped without firing.
async fn commit(
    decided_blocks: impl DecidedBlocksRepository,
    pruning_service: impl PruningService,
    certificate: CommitCertificate<ArcContext>,
    block: &ConsensusBlock,
    commit_ack: Reply<()>,
) -> eyre::Result<()> {
    let certificate_height = certificate.height;
    let certificate_round = certificate.round;
    let value_id = certificate.value_id;

    if let Err(e) = decided_blocks
        .store(certificate, block.execution_payload.clone(), block.proposer)
        .await
    {
        let report = eyre::Report::new(e);

        // A second, different decision at a height already decided. Storing it
        // would rewrite history, and no restart resolves the disagreement.
        if is_conflicting_decided_block(&report) {
            return Err(HaltAndWait::new(format!(
                "conflicting decision at an already-decided height={certificate_height}, \
                 round={certificate_round}, value_id={value_id}: {report:#}"
            ))
            .into());
        }

        return Err(report.wrap_err(format!(
            "Failed to store decided block at height={certificate_height}, \
             round={certificate_round}, value_id={value_id}"
        )));
    }

    if commit_ack.send(()).is_err() {
        error!(
            %certificate_height,
            "Decided: Failed to send commit acknowledgement (sync actor may not be notified)"
        );
    }

    // Clean up stale consensus data (undecided blocks and pending proposals up to the certificate height)
    if let Err(e) = pruning_service
        .clean_stale_consensus_data(certificate_height)
        .await
    {
        error!("Failed to clean stale consensus data: {e}");
    }

    // Prune historical decided certificates if pruning is enabled
    if let Err(e) = pruning_service
        .prune_historical_certs(certificate_height)
        .await
    {
        error!("Failed to prune historical data: {e}");
    }

    Ok(())
}

/// Whether the store refused a write because the height already holds a
/// different decision.
fn is_conflicting_decided_block(error: &eyre::Report) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<StoreError>(),
            Some(StoreError::ConflictingDecidedBlock { .. })
        )
    })
}

#[cfg(test)]
mod tests {

    use eyre::eyre;
    use mockall::predicate::*;

    use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, U256};
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use arc_consensus_types::payload::ArcPayload;
    use arc_consensus_types::signing::Signature;
    use arc_consensus_types::{Address, Height, Round, ValueId, B256};
    use malachitebft_app_channel::app::types::core::Validity;
    use malachitebft_core_types::{CommitCertificate, CommitSignature};

    use crate::metrics::AppMetrics;
    use crate::store::repositories::mocks::{
        MockDecidedBlocksRepository, MockUndecidedBlocksRepository,
    };
    use crate::store::services::mocks::MockPruningService;

    use super::*;

    // Helper functions for creating test fixtures
    fn test_execution_block(height: u64, timestamp: u64) -> ExecutionBlock {
        ExecutionBlock {
            block_hash: B256::repeat_byte((height % 256) as u8),
            block_number: height,
            parent_hash: if height > 0 {
                B256::repeat_byte(((height - 1) % 256) as u8)
            } else {
                B256::ZERO
            },
            timestamp,
        }
    }

    fn test_execution_payload(height: u64, timestamp: u64) -> ExecutionPayloadV3 {
        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: if height > 0 {
                        B256::repeat_byte(((height - 1) % 256) as u8)
                    } else {
                        B256::ZERO
                    },
                    fee_recipient: AlloyAddress::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: height,
                    gas_limit: 30000000,
                    gas_used: 0,
                    timestamp,
                    extra_data: AlloyBytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::repeat_byte((height % 256) as u8),
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        }
    }

    fn test_consensus_block(height: u64, round: u32, timestamp: u64) -> ConsensusBlock {
        ConsensusBlock {
            height: Height::new(height),
            round: Round::new(round),
            valid_round: Round::Nil,
            proposer: Address::default(),
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(test_execution_payload(height, timestamp)),
            signature: Some(Signature::test()),
        }
    }

    fn legacy_payload_mut(payload: &mut ArcPayload) -> &mut ExecutionPayloadV3 {
        let ArcPayload::Legacy(inner) = payload else {
            panic!("test payload must be Legacy");
        };
        inner
    }

    fn test_commit_certificate(
        height: u64,
        round: u32,
        block_hash: B256,
    ) -> CommitCertificate<ArcContext> {
        CommitCertificate {
            height: Height::new(height),
            round: Round::new(round),
            value_id: ValueId::new(block_hash),
            commit_signatures: vec![CommitSignature::new(Address::default(), Signature::test())],
        }
    }

    fn test_metrics() -> AppMetrics {
        AppMetrics::default()
    }

    /// A dummy commit-ack channel for tests that don't assert ack delivery.
    /// The receiver is dropped, so a successful `commit_ack.send(())` will
    /// return `Err`, which `commit` logs and ignores.
    fn dummy_commit_ack() -> Reply<()> {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        tx
    }

    // Tests for decide() function

    // Successful decision with valid block found
    #[tokio::test]
    async fn test_decide_success() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .with(eq(Height::new(height)), eq(block_hash))
            .return_once(move |_, _| Ok(Some(consensus_block.clone())));

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_store()
            .return_once(move |cert, payload, proposer| {
                assert_eq!(cert.height, Height::new(height));
                assert_eq!(cert.round, Round::new(round));
                assert_eq!(payload.execution_block_number(), height);
                assert_eq!(proposer, Address::default());
                Ok(())
            });

        let mut pruning_service = MockPruningService::new();
        pruning_service
            .expect_clean_stale_consensus_data()
            .return_once(|_| Ok(()));
        pruning_service
            .expect_prune_historical_certs()
            .return_once(|_| Ok(vec![]));

        let metrics = test_metrics();

        let payload = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            None,
        )
        .await
        .expect("a valid, bound payload is committed");

        assert_eq!(payload.execution_block_number(), height);
        assert_eq!(payload.execution_timestamp(), timestamp);
    }

    /// Mocks that assert the decision never reaches the store.
    fn expect_no_commit() -> (MockDecidedBlocksRepository, MockPruningService) {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_store().times(0);

        (decided_blocks, MockPruningService::new())
    }

    /// A payload that reports a block number below its certificate height: a
    /// fresh block forked from an older ancestor, or an older payload re-proposed.
    #[tokio::test]
    async fn decide_halts_when_the_decided_payload_reports_another_height() {
        let height = 11u64;
        let round = 0u32;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);

        let mut consensus_block = test_consensus_block(height, round, 1000);
        legacy_payload_mut(&mut consensus_block.execution_payload)
            .payload_inner
            .payload_inner
            .block_number = 5;

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .with(eq(Height::new(height)), eq(block_hash))
            .return_once(move |_, _| Ok(Some(consensus_block.clone())));

        let (decided_blocks, pruning_service) = expect_no_commit();
        let metrics = test_metrics();

        let error = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            Some(&test_execution_block(height - 1, 900)),
        )
        .await
        .expect_err("an unbound payload must not be finalized");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "expected a fail-stop, got: {error:#}",
        );
        assert!(
            format!("{error:#}").contains("does not match consensus height"),
            "the halt must name the broken rule, got: {error:#}",
        );
        assert_eq!(metrics.get_binding_halt_count(BindingHaltSite::Decided), 1);
    }

    #[tokio::test]
    async fn decide_halts_when_the_decided_payload_does_not_extend_the_previous_block() {
        let height = 11u64;
        let round = 0u32;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);

        let mut consensus_block = test_consensus_block(height, round, 1000);
        legacy_payload_mut(&mut consensus_block.execution_payload)
            .payload_inner
            .payload_inner
            .parent_hash = B256::repeat_byte(0xAB);

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .with(eq(Height::new(height)), eq(block_hash))
            .return_once(move |_, _| Ok(Some(consensus_block.clone())));

        let (decided_blocks, pruning_service) = expect_no_commit();
        let metrics = test_metrics();

        let error = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            Some(&test_execution_block(height - 1, 900)),
        )
        .await
        .expect_err("a payload that extends another block must not be finalized");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "expected a fail-stop, got: {error:#}",
        );
        assert!(
            format!("{error:#}").contains("is not the block finalized at the previous height"),
            "the halt must name the broken rule, got: {error:#}",
        );
        assert_eq!(metrics.get_binding_halt_count(BindingHaltSite::Decided), 1);
    }

    /// The reachable path: the ingestion rules already marked the row `Invalid`,
    /// so the binding must be read before the stored verdict, and the halt must
    /// name the binding rather than the verdict.
    #[tokio::test]
    async fn decide_halts_on_an_unbound_payload_whose_row_is_already_invalid() {
        let height = 11u64;
        let round = 0u32;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);

        let mut consensus_block = test_consensus_block(height, round, 1000);
        consensus_block.validity = Validity::Invalid;
        legacy_payload_mut(&mut consensus_block.execution_payload)
            .payload_inner
            .payload_inner
            .block_number = 5;

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .return_once(|_, _| Ok(None));
        undecided_blocks
            .expect_get_by_hash()
            .return_once(move |_, _| Ok(Some(consensus_block.clone())));

        let (decided_blocks, pruning_service) = expect_no_commit();
        let metrics = test_metrics();

        let error = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            Some(&test_execution_block(height - 1, 900)),
        )
        .await
        .expect_err("an unbound payload must not be finalized");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "the binding must be read before the stored verdict, got: {error:#}",
        );
        assert!(
            format!("{error:#}").contains("does not match consensus height"),
            "the halt must name the binding, not the verdict, got: {error:#}",
        );
    }

    /// A bound payload whose row reads `Invalid`: the network decided a value
    /// this node's execution layer rejected. The verdict is durable, so every
    /// boot re-derives it and the node must stop rather than exit.
    #[tokio::test]
    async fn decide_halts_on_a_bound_payload_marked_invalid() {
        let height = 11u64;
        let round = 0u32;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);

        let mut consensus_block = test_consensus_block(height, round, 1000);
        consensus_block.validity = Validity::Invalid;

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .return_once(|_, _| Ok(None));
        undecided_blocks
            .expect_get_by_hash()
            .return_once(move |_, _| Ok(Some(consensus_block.clone())));

        let (decided_blocks, pruning_service) = expect_no_commit();
        let metrics = test_metrics();

        let error = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            Some(&test_execution_block(height - 1, 900)),
        )
        .await
        .expect_err("a block marked invalid must not be finalized");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "a decided block the engine rejected must fail-stop, got: {error:#}",
        );
        assert!(
            error.to_string().contains("marked invalid"),
            "got: {error:#}",
        );
    }

    /// The same payload and previous block, with the binding intact: the
    /// decision proceeds, so the tests above pin the binding and nothing else.
    #[tokio::test]
    async fn decide_commits_a_payload_that_extends_the_previous_block() {
        let height = 11u64;
        let round = 0u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .return_once(move |_, _| Ok(Some(consensus_block.clone())));

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_store()
            .times(1)
            .returning(|_, _, _| Ok(()));

        let mut pruning_service = MockPruningService::new();
        pruning_service
            .expect_clean_stale_consensus_data()
            .return_once(|_| Ok(()));
        pruning_service
            .expect_prune_historical_certs()
            .return_once(|_| Ok(vec![]));

        let metrics = test_metrics();

        let payload = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            Some(&test_execution_block(height - 1, 900)),
        )
        .await
        .expect("a bound payload is committed");

        assert_eq!(payload.execution_block_number(), height);
        assert_eq!(payload.execution_timestamp(), timestamp);
    }

    /// The network committed a value whose payload this node does not hold.
    /// The rows are durable, so a restart reads the same thing.
    #[tokio::test]
    async fn decide_halts_when_the_decided_block_is_missing() {
        let height = 5u64;
        let round = 2u32;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .with(eq(Height::new(height)), eq(block_hash))
            .return_once(|_, _| Ok(None));
        undecided_blocks
            .expect_get_by_hash()
            .with(eq(Height::new(height)), eq(block_hash))
            .return_once(|_, _| Ok(None));

        let (decided_blocks, pruning_service) = expect_no_commit();
        let metrics = test_metrics();

        let error = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            None,
        )
        .await
        .expect_err("a missing payload must not be committed");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "a missing decided block must fail-stop, got: {error:#}",
        );
        assert!(
            error.to_string().contains("cannot find undecided block"),
            "got: {error:#}",
        );
    }

    // Repository error when fetching undecided block
    #[tokio::test]
    async fn test_decide_undecided_blocks_fetch_error() {
        let height = 5u64;
        let round = 2u32;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .with(eq(Height::new(height)), eq(block_hash))
            .return_once(|_, _| Err(std::io::Error::other("Database error")));

        let decided_blocks = MockDecidedBlocksRepository::new();
        let pruning_service = MockPruningService::new();
        let metrics = test_metrics();

        let error = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            None,
        )
        .await
        .expect_err("a failed read must not be committed");

        assert!(error
            .to_string()
            .contains("Failed to retrieve undecided block"));
        assert!(
            error.downcast_ref::<HaltAndWait>().is_none(),
            "a store read that may clear on its own must exit, not halt: {error:#}",
        );
    }

    // Commit failure propagates error
    #[tokio::test]
    async fn test_decide_commit_failure() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_valid_by_hash()
            .with(eq(Height::new(height)), eq(block_hash))
            .return_once(move |_, _| Ok(Some(consensus_block.clone())));

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_store()
            .return_once(|_, _, _| Err(std::io::Error::other("Store failed")));

        let pruning_service = MockPruningService::new();
        let metrics = test_metrics();

        let error = decide(
            undecided_blocks,
            decided_blocks,
            pruning_service,
            certificate,
            &metrics,
            dummy_commit_ack(),
            None,
        )
        .await
        .expect_err("a failed store must not be committed");

        assert!(error.to_string().contains("Failed to commit block"));
        assert!(
            error.downcast_ref::<HaltAndWait>().is_none(),
            "a store write that may clear on its own must exit, not halt: {error:#}",
        );
    }

    // Tests for commit() function

    // Successful commit flow
    #[tokio::test]
    async fn test_commit_success() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_store()
            .return_once(move |cert, payload, proposer| {
                assert_eq!(cert.height, Height::new(height));
                assert_eq!(cert.round, Round::new(round));
                assert_eq!(payload.execution_block_number(), height);
                assert_eq!(proposer, Address::default());
                Ok(())
            });

        let mut pruning_service = MockPruningService::new();
        pruning_service
            .expect_clean_stale_consensus_data()
            .with(eq(Height::new(height)))
            .return_once(|_| Ok(()));
        pruning_service
            .expect_prune_historical_certs()
            .with(eq(Height::new(height)))
            .return_once(|_| Ok(vec![Height::new(1), Height::new(2)]));

        commit(
            decided_blocks,
            pruning_service,
            certificate,
            &consensus_block,
            dummy_commit_ack(),
        )
        .await
        .expect("the decision is stored");
    }

    // DecidedBlocksRepository store failure
    #[tokio::test]
    async fn test_commit_store_failure() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_store()
            .return_once(|_, _, _| Err(std::io::Error::other("Store failed")));

        let pruning_service = MockPruningService::new();

        let error = commit(
            decided_blocks,
            pruning_service,
            certificate,
            &consensus_block,
            dummy_commit_ack(),
        )
        .await
        .expect_err("a failed store must be reported");

        assert!(error.to_string().contains("Failed to store decided block"));
    }

    /// Committing makes no execution-layer call, so a height that is stored is
    /// never later un-decided by a forkchoice failure.
    #[tokio::test]
    async fn commit_does_not_touch_the_execution_layer() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_store().return_once(|_, _, _| Ok(()));

        let mut pruning_service = MockPruningService::new();
        pruning_service
            .expect_clean_stale_consensus_data()
            .return_once(|_| Ok(()));
        pruning_service
            .expect_prune_historical_certs()
            .return_once(|_| Ok(vec![]));
        // The execution-layer recovery window is trimmed after finalization, not here.
        pruning_service.expect_prune_decided_blocks().never();

        commit(
            decided_blocks,
            pruning_service,
            certificate,
            &consensus_block,
            dummy_commit_ack(),
        )
        .await
        .expect("the decision is stored");
    }

    // Pruning errors are logged but don't fail the operation
    #[tokio::test]
    async fn test_commit_pruning_errors_logged_not_fatal() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_store().return_once(|_, _, _| Ok(()));

        let mut pruning_service = MockPruningService::new();

        // Stale data cleanup fails - but is logged, not fatal
        pruning_service
            .expect_clean_stale_consensus_data()
            .return_once(|_| Err(std::io::Error::other("Cleanup failed")));

        // Historical cert pruning fails - but is logged, not fatal
        pruning_service
            .expect_prune_historical_certs()
            .return_once(|_| Err(std::io::Error::other("Historical prune failed")));

        commit(
            decided_blocks,
            pruning_service,
            certificate,
            &consensus_block,
            dummy_commit_ack(),
        )
        .await
        .expect("pruning failures must not fail the commit");
    }

    /// commit_ack must fire as soon as the certificate is durable, before any
    /// post-store step — sync should learn the new tip even if cleanup fails.
    #[tokio::test]
    async fn test_commit_acks_when_store_succeeds_but_cleanup_fails() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_store().return_once(|_, _, _| Ok(()));

        let mut pruning_service = MockPruningService::new();
        pruning_service
            .expect_clean_stale_consensus_data()
            .return_once(|_| Err(std::io::Error::other("Cleanup failed")));
        pruning_service
            .expect_prune_historical_certs()
            .return_once(|_| Ok(vec![]));

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();

        commit(
            decided_blocks,
            pruning_service,
            certificate,
            &consensus_block,
            ack_tx,
        )
        .await
        .expect("the decision is stored");

        assert_eq!(
            ack_rx.await,
            Ok(()),
            "ack must be sent when store succeeds, even if cleanup later fails"
        );
    }

    /// commit_ack must NOT fire if the durable store fails — otherwise sync
    /// would advertise a height we cannot serve.
    #[tokio::test]
    async fn test_commit_does_not_ack_when_store_fails() {
        let height = 5u64;
        let round = 2u32;
        let timestamp = 1000u64;
        let block_hash = B256::repeat_byte((height % 256) as u8);
        let certificate = test_commit_certificate(height, round, block_hash);
        let consensus_block = test_consensus_block(height, round, timestamp);

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_store()
            .return_once(|_, _, _| Err(std::io::Error::other("Store failed")));

        let pruning_service = MockPruningService::new();

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();

        let result = commit(
            decided_blocks,
            pruning_service,
            certificate,
            &consensus_block,
            ack_tx,
        )
        .await;

        assert!(result.is_err(), "expected store failure");
        // Sender dropped without sending → recv resolves to Err(RecvError)
        assert!(
            ack_rx.await.is_err(),
            "ack channel must be dropped (not sent) when store fails"
        );
    }

    /// The conflict the store guard raises must be recognised through the
    /// wrapping the commit path applies, or it would exit into a crash loop
    /// instead of halting.
    #[test]
    fn a_conflicting_decision_is_recognised_through_wrapping() {
        let conflict = eyre::Report::new(StoreError::ConflictingDecidedBlock {
            height: Height::new(41),
            detail: "a different execution payload is already stored for this height".to_string(),
        });

        assert!(is_conflicting_decided_block(&conflict));
        assert!(is_conflicting_decided_block(
            &conflict.wrap_err("Failed to store decided block")
        ));
    }

    #[test]
    fn an_ordinary_store_failure_is_not_a_conflict() {
        let other = eyre::Report::new(StoreError::Migration("schema busy".to_string()));

        assert!(!is_conflicting_decided_block(&other));
        assert!(!is_conflicting_decided_block(&eyre!("disk full")));
    }
}

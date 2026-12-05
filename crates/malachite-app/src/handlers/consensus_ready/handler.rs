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

use eyre::{eyre, Context};
use tracing::{error, info, warn};

use arc_consensus_types::{ArcContext, ConsensusParams, Height, ValidatorSet};
use arc_eth_engine::engine::{Engine, EthereumAPI};
use arc_eth_engine::json_structures::ExecutionBlock;
use malachitebft_app_channel::{Reply, SyncRequest};
use malachitebft_core_types::HeightParams;
use tokio::sync::mpsc;

use crate::finalize::EngineBlockFinalizer;
use crate::metrics::AppMetrics;
use crate::payload::EnginePayloadValidator;
use crate::state::State;
use crate::store::repositories::{CertificatesRepository, PendingProposalsRepository};
use crate::utils::check_halt_height;

use super::handshake::{
    finish_handshake, handshake_and_replay, HandshakeOutcome, HandshakeResult,
    PendingCheckpointSync,
};
use super::pipeline_sync::{
    checkpoint_sync, try_pipeline_sync, PipelineSyncInputs, PipelineSyncOutcome, SkipReason,
    SNAPSHOT_RESTORE_GUIDANCE,
};

// Traits referenced only by the `#[cfg(test)]` `on_consensus_ready` signature.
#[cfg(test)]
use crate::finalize::BlockFinalizer;
#[cfg(test)]
use crate::payload::PayloadValidator;
#[cfg(test)]
use crate::store::repositories::PayloadsRepository;
#[cfg(test)]
use arc_eth_engine::engine::EngineAPI;

/// What the spawned startup task produces: the finished handshake, plus a
/// non-fatal pipeline-sync outcome when that ran. In-flight drive failures are
/// the task `Err`, so this type cannot represent a drive the EL may still be
/// executing.
pub(crate) struct StartupOutput {
    handshake: HandshakeResult,
    outcome: Option<AppliedPipelineSync>,
}

/// Non-fatal pipeline-sync result applied by [`finalize_consensus_ready`].
#[derive(Debug)]
enum AppliedPipelineSync {
    Synced(ExecutionBlock),
    Skipped(SkipReason),
}

impl AppliedPipelineSync {
    fn from_outcome(outcome: PipelineSyncOutcome) -> eyre::Result<Self> {
        match outcome {
            PipelineSyncOutcome::Synced(block) => Ok(Self::Synced(block)),
            PipelineSyncOutcome::Skipped(reason) => Ok(Self::Skipped(reason)),
            PipelineSyncOutcome::Failed(e) => Err(e),
        }
    }

    fn metric_label(&self) -> &'static str {
        match self {
            Self::Synced(_) => "synced",
            Self::Skipped(reason) => reason.as_str(),
        }
    }
}

/// In-flight pre-consensus EL work, owned by the app event loop.
///
/// Crash recovery and pipeline sync run on this task rather than on the loop,
/// and neither drive has a deadline. The peer-tip probe still uses
/// `--pipeline-sync-peer-probe-timeout`. Keeping the drives off the loop is
/// load-bearing: the loop must receive `GetHistoryMinHeight` to answer it, so
/// a parked loop stalls the sync actor that the probe is itself waiting on. The
/// loop finalises `ConsensusReady` via [`finalize_startup`] once the task
/// completes.
pub(crate) struct PendingConsensusReady {
    reply: Reply<(Height, HeightParams<ArcContext>)>,
    /// Awaited by the event loop via [`await_startup`]; a `JoinError` is fatal
    /// so a failed drive cannot fall back to value-sync.
    task: tokio::task::JoinHandle<eyre::Result<StartupOutput>>,
}

impl PendingConsensusReady {
    /// Abort an unfinished drive. Used whenever the app loop returns so the
    /// `JoinHandle` is not detached. Aborting the task does not stop the EL.
    pub(crate) fn abort_if_unfinished(self) {
        if !self.task.is_finished() {
            warn!(
                "Pre-consensus EL startup was still running when the app loop stopped, so the EL \
                 state is unknown. It may still be executing a forkchoice it already accepted, \
                 which value-sync cannot race. {SNAPSHOT_RESTORE_GUIDANCE}"
            );
            self.task.abort();
        }
    }
}

/// Handles the `ConsensusReady` message from the consensus engine.
///
/// Performs the handshake and replay with the execution client inline (this only
/// talks to the EL and the local store, so it cannot deadlock the app loop), then
/// either:
/// - replies immediately with the starting height and validator set, returning
///   `Ok(None)`, when nothing long-running is left; or
/// - returns `Err` if pipeline sync is enabled but no sync actor is present; or
/// - spawns the remaining EL work (crash recovery, pipeline sync, or both) and
///   returns `Ok(Some(PendingConsensusReady))` for the caller's event loop to
///   finalise via [`finalize_startup`].
pub(crate) async fn begin(
    state: &mut State,
    engine: &Engine,
    sync_requests: Option<&mpsc::Sender<SyncRequest<ArcContext>>>,
    reply: Reply<(Height, HeightParams<ArcContext>)>,
) -> eyre::Result<Option<PendingConsensusReady>> {
    let (store, stats, metrics) = (state.store(), state.stats(), state.metrics());
    let max_pending_proposals = state.max_pending_proposals();

    // Whether this node is allowed to start when the execution layer is at a
    // higher block than the consensus layer. Starting means the blocks in
    // between never get certificates, so only a node that prunes them can do it.
    let history_gap_allowed = state.config().prune.enabled();

    // Handshake + replay. Safe to run inline on the app loop: it talks only to the
    // EL and the local store, never back to the app loop, so it cannot deadlock.
    let payload_validator = EnginePayloadValidator::new(engine, metrics);
    let block_finalizer = EngineBlockFinalizer::new(engine, stats, metrics);
    let handshake = handshake_and_replay(
        &payload_validator,
        &block_finalizer,
        engine.api.as_ref(),
        engine.eth.as_ref(),
        store,
        store,
        metrics,
        history_gap_allowed,
    )
    .await?;

    // Pre-consensus EL pipeline-sync inputs. Only built when the feature is enabled
    // and a sync actor is present (value sync enabled). The sync-request channel is
    // cloned (owned) so the probe can run on its own task.
    let pipeline_sync = {
        let exec = &state.config().execution;
        if !exec.pipeline_sync {
            None
        } else {
            match sync_requests {
                Some(tx) => Some(PipelineSyncInputs {
                    sync_requests: tx.clone(),
                    min_gap: exec.pipeline_sync_min_gap,
                    peer_probe_timeout: exec.pipeline_sync_peer_probe_timeout,
                    max_passes: exec.pipeline_sync_max_passes,
                }),
                // Startup rejects `--pipeline-sync` without value sync, so this
                // only happens if that check was skipped or the engine was built
                // with `with_no_sync()`. Fail rather than probe nothing.
                None => {
                    return Err(eyre!(
                        "Pipeline sync is enabled but no sync actor is available to probe peer \
                         tips. Startup validation should have rejected this combination; \
                         enable value sync or disable pipeline sync."
                    ));
                }
            }
        }
    };

    // Nothing long-running left: finalise inline, no task.
    let (handshake, pipeline_sync) = match (handshake, pipeline_sync) {
        (HandshakeOutcome::Complete(handshake), None) => {
            let ready = finalize_consensus_ready(
                metrics,
                store,
                store,
                engine.eth.as_ref(),
                max_pending_proposals,
                handshake,
                None,
            )
            .await?;
            apply_ready(state, ready, reply).await?;
            return Ok(None);
        }
        (handshake, pipeline_sync) => (handshake, pipeline_sync),
    };

    // Spawn the remaining EL work so the app loop stays responsive (see
    // `PendingConsensusReady`).
    let engine = engine.clone();
    let metrics = metrics.clone();
    let task = tokio::spawn(async move {
        // Bind the trait-object references first so they are `Sized` values that
        // satisfy the `&impl ...Api` parameters (via the blanket `impl Api for &T`),
        // mirroring the inline call path.
        let engine_api = engine.api.as_ref();
        let ethereum_api = engine.eth.as_ref();

        let handshake = match handshake {
            HandshakeOutcome::Complete(handshake) => handshake,
            HandshakeOutcome::NeedsCheckpointSync(PendingCheckpointSync {
                target_hash,
                latest_height_cons,
                latest_height_el,
            }) => {
                info!(
                    %target_hash,
                    local_height = %latest_height_el,
                    target_height = %latest_height_cons,
                    gap = latest_height_cons
                        .as_u64()
                        .saturating_sub(latest_height_el.as_u64()),
                    "🔄 Handshake: recovering unflushed EL blocks; \
                     waiting for the drive to finish, however long it takes"
                );
                let block =
                    checkpoint_sync(target_hash, latest_height_cons, &engine_api, &ethereum_api)
                        .await
                        .map_err(|failure| {
                            eyre::Report::from(failure)
                                .wrap_err("Handshake: failed to recover unflushed EL blocks")
                        })?;
                finish_handshake(block, latest_height_el, latest_height_cons, &metrics)
            }
        };

        let outcome = match pipeline_sync {
            Some(inputs) => {
                let local_height = Height::new(handshake.previous_block.block_number);
                Some(AppliedPipelineSync::from_outcome(
                    try_pipeline_sync(local_height, inputs, &engine_api, &ethereum_api).await,
                )?)
            }
            None => None,
        };

        Ok(StartupOutput { handshake, outcome })
    });

    Ok(Some(PendingConsensusReady { reply, task }))
}

/// Awaits the in-flight startup task and returns its result. The caller
/// guarantees a task is pending (via the event loop's `select!` precondition)
/// and turns a `JoinError` into a fatal error via [`startup_task_died`].
pub(crate) async fn await_startup(
    pending: &mut Option<PendingConsensusReady>,
) -> Result<eyre::Result<StartupOutput>, tokio::task::JoinError> {
    (&mut pending
        .as_mut()
        .expect("await_startup called without a pending startup task")
        .task)
        .await
}

/// Turns a startup task that panicked or was cancelled into the fatal error the
/// app loop shuts down on.
///
/// The task may have died after the EL accepted a forkchoice, and nothing here
/// can tell, so the node must not risk value-sync racing an in-flight staged sync.
pub(crate) fn startup_task_died(e: tokio::task::JoinError) -> eyre::Report {
    eyre::Report::new(e).wrap_err(format!(
        "Pre-consensus EL startup task did not complete, so the EL state is unknown. It may \
         still be executing a forkchoice it already accepted, which value-sync cannot race. \
         {SNAPSHOT_RESTORE_GUIDANCE}"
    ))
}

/// Wraps an app-loop error that fired while a startup drive was still running.
/// Dropping the task does not stop an EL that already accepted a forkchoice.
pub(crate) fn startup_abandoned(e: eyre::Report) -> eyre::Report {
    e.wrap_err(format!(
        "Pre-consensus EL startup was still running when the app loop stopped, so the EL \
         state is unknown. It may still be executing a forkchoice it already accepted, \
         which value-sync cannot race. {SNAPSHOT_RESTORE_GUIDANCE}"
    ))
}

/// Finalises a `ConsensusReady` whose startup task has completed.
///
/// Applies the pipeline-sync `outcome` when there was one (advancing the start
/// height when the EL was driven to the network tip), resolves the validator set
/// and consensus params for the starting height, updates `state`, and sends the
/// `StartHeight` reply.
pub(crate) async fn finalize_startup(
    state: &mut State,
    engine: &Engine,
    pending: PendingConsensusReady,
    startup: StartupOutput,
) -> eyre::Result<()> {
    let PendingConsensusReady { reply, .. } = pending;
    let StartupOutput { handshake, outcome } = startup;
    let (store, metrics) = (state.store(), state.metrics());
    let max_pending_proposals = state.max_pending_proposals();
    let ready = finalize_consensus_ready(
        metrics,
        store,
        store,
        engine.eth.as_ref(),
        max_pending_proposals,
        handshake,
        outcome,
    )
    .await?;
    apply_ready(state, ready, reply).await?;
    Ok(())
}

/// Applies a finalised `ConsensusReady` result to `state` and sends the reply that
/// instructs consensus to start at `next_height`.
///
/// A start height at or above the configured halt height stops the node instead of
/// sending that reply. This is the path that chooses the height to run.
async fn apply_ready(
    state: &mut State,
    ready: (Height, ValidatorSet, ConsensusParams, ExecutionBlock, bool),
    reply: Reply<(Height, HeightParams<ArcContext>)>,
) -> eyre::Result<()> {
    check_halt_height(state.store(), ready.0, state.env_config().halt_height).await?;

    let (next_height, next_validator_set, next_consensus_params, previous_block, pipeline_synced) =
        ready;
    let timeouts = next_consensus_params.timeouts();

    // Update state with the previous block, current height and validator set
    state.previous_block = Some(previous_block);
    state.current_height = next_height;
    state.set_validator_set(next_validator_set.clone());
    state.set_consensus_params(next_consensus_params);

    // If EL pipeline sync ran, the EL may briefly report SYNCING on the first
    // synced payload while it transitions from staged backfill to live sync.
    // Flag it so that one transient is treated as expected rather than an error.
    if pipeline_synced {
        state.note_pipeline_sync_completed();
    }

    let next_height_params = HeightParams::new(next_validator_set, timeouts, None);

    if let Err(e) = reply.send((next_height, next_height_params)) {
        error!("🔴 ConsensusReady: Failed to send reply: {e:?}");
    }
    Ok(())
}

/// Combined handshake + finalize, retained for tests that exercise the full
/// `ConsensusReady` path against mock repositories and engine APIs. Production
/// runs the two halves separately (see [`begin`]) so the long-running EL work can
/// run between them without blocking the app event loop. These tests only cover
/// handshakes that complete on their own.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn on_consensus_ready(
    metrics: &AppMetrics,
    pending_proposals_repository: impl PendingProposalsRepository,
    payloads_repository: impl PayloadsRepository,
    certificates_repository: impl CertificatesRepository,
    payload_validator: impl PayloadValidator,
    block_finalizer: impl BlockFinalizer,
    engine_api: impl EngineAPI,
    ethereum_api: impl EthereumAPI,
    history_gap_allowed: bool,
    max_pending_proposals: usize,
    pipeline_outcome: Option<AppliedPipelineSync>,
) -> eyre::Result<(Height, ValidatorSet, ConsensusParams, ExecutionBlock, bool)> {
    // Perform handshake and replay any missing blocks
    let HandshakeOutcome::Complete(handshake) = handshake_and_replay(
        payload_validator,
        block_finalizer,
        &engine_api,
        &ethereum_api,
        &certificates_repository,
        payloads_repository,
        metrics,
        history_gap_allowed,
    )
    .await?
    else {
        panic!("on_consensus_ready does not cover the checkpoint-sync recovery path")
    };

    finalize_consensus_ready(
        metrics,
        pending_proposals_repository,
        certificates_repository,
        ethereum_api,
        max_pending_proposals,
        handshake,
        pipeline_outcome,
    )
    .await
}

/// Post-handshake half of `ConsensusReady`: applies the pre-consensus EL
/// pipeline-sync outcome (if any), prunes pending proposals, and resolves the
/// starting validator set and consensus params.
///
/// Split from the handshake so long-running EL work (crash recovery, pipeline
/// sync) can run off the app event loop. This function only applies a non-fatal
/// pipeline-sync outcome: a skip starts consensus at the current EL height.
#[allow(clippy::too_many_arguments)]
async fn finalize_consensus_ready(
    metrics: &AppMetrics,
    pending_proposals_repository: impl PendingProposalsRepository,
    certificates_repository: impl CertificatesRepository,
    ethereum_api: impl EthereumAPI,
    max_pending_proposals: usize,
    handshake: HandshakeResult,
    pipeline_outcome: Option<AppliedPipelineSync>,
) -> eyre::Result<(Height, ValidatorSet, ConsensusParams, ExecutionBlock, bool)> {
    let HandshakeResult {
        mut previous_block,
        mut latest_height,
        mut next_height,
    } = handshake;

    let mut pipeline_synced = false;
    if let Some(applied) = pipeline_outcome {
        metrics.inc_pipeline_sync_outcome(applied.metric_label());
        match applied {
            AppliedPipelineSync::Synced(block) => {
                let local_height = Height::new(previous_block.block_number);
                let synced_height = Height::new(block.block_number);
                let advanced = synced_height.as_u64().saturating_sub(local_height.as_u64());
                metrics.set_pipeline_sync_blocks(advanced);
                info!(
                    %local_height,
                    %synced_height,
                    advanced,
                    "🚀 Pipeline sync: EL advanced; consensus will start from here"
                );
                latest_height = synced_height;
                next_height = synced_height.increment();
                previous_block = block;
                pipeline_synced = true;

                // The skipped range is never backfilled, so the first certificate this node
                // will hold is the one it is about to decide.
                certificates_repository
                    .advance_history_min_height(next_height)
                    .await
                    .wrap_err("Failed to advance certificate history after pipeline sync")?;
            }
            AppliedPipelineSync::Skipped(reason) => {
                info!(
                    reason = reason.as_str(),
                    local_height = %Height::new(previous_block.block_number),
                    "Pipeline sync skipped; consensus will start at the current EL height"
                );
            }
        }
    }

    // Prune pending proposals that are either no longer relevant or exceed storage limits
    enforce_pending_proposals_limit(
        pending_proposals_repository,
        metrics,
        max_pending_proposals,
        next_height,
    )
    .await?;

    // The validator set for the next height is the one committed at latest_height.
    let validator_set = ethereum_api
        .get_signing_validator_set(next_height.as_u64())
        .await
        .wrap_err("Failed to get the signing validator set at ConsensusReady")?;

    // The consensus params for the next height are the same as the latest committed height
    let consensus_params = ethereum_api
        .get_consensus_params(latest_height.as_u64())
        .await
        .inspect_err(|e| {
            error!(%latest_height, "Failed to get the consensus params at ConsensusReady: {e}");
            error!(%latest_height, "Using default consensus params as a fallback");
        })
        .unwrap_or_default();

    Ok((
        next_height,
        validator_set,
        consensus_params,
        previous_block,
        pipeline_synced,
    ))
}

/// Enforce pending proposals limit on startup.
/// Cleans up any excess proposals from previous runs.
async fn enforce_pending_proposals_limit(
    pending_proposals_repository: impl PendingProposalsRepository,
    metrics: &AppMetrics,
    max_pending_proposals: usize,
    current_height: Height,
) -> eyre::Result<()> {
    pending_proposals_repository
        .enforce_limit(max_pending_proposals, current_height)
        .await
        .wrap_err("failed to enforce pending proposals limit on startup")?;

    // Update metrics
    let pending_count = pending_proposals_repository
        .count()
        .await
        .wrap_err("failed to get pending proposals count after enforcing limit")?;

    metrics.observe_pending_proposal_parts_count(pending_count);

    Ok(())
}

#[cfg(test)]
#[allow(clippy::result_large_err)]
mod tests {
    use super::super::test_fixtures::*;
    use super::*;
    use crate::finalize::MockBlockFinalizer;
    use crate::payload::MockPayloadValidator;
    use crate::state::open_state_with_halt;
    use crate::store::repositories::mocks::{
        MockCertificatesRepository, MockPayloadsRepository, MockPendingProposalsRepository,
    };
    use crate::utils::await_halt;
    use crate::utils::HaltAndWait;

    use alloy_rpc_types_eth::BlockNumberOrTag;
    use arc_consensus_types::{
        CommitCertificateType, Round, StoredCommitCertificate, ValueId, B256,
    };
    use arc_eth_engine::mocks::MockEthereumAPI;
    use eyre::eyre;
    use malachitebft_core_types::CommitCertificate;
    use mockall::predicate::*;

    fn ready_at(height: u64) -> (Height, ValidatorSet, ConsensusParams, ExecutionBlock, bool) {
        (
            Height::new(height),
            ValidatorSet::default(),
            ConsensusParams::default(),
            test_execution_block(height, 1_000),
            false,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn apply_ready_halts_without_starting_at_or_above_the_cutoff() {
        for next in [10_u64, 11] {
            let (mut state, _dir) = open_state_with_halt(Some(Height::new(10))).await;
            let (tx, rx) = tokio::sync::oneshot::channel();

            let error = await_halt(apply_ready(&mut state, ready_at(next), tx)).await;
            assert!(error.downcast_ref::<HaltAndWait>().is_some(), "{error:#}");
            assert!(
                rx.await.is_err(),
                "consensus must not be told to start height {next}"
            );
            assert_eq!(state.current_height, Height::new(0));
        }
    }

    #[tokio::test]
    async fn apply_ready_starts_the_height_below_the_cutoff() {
        let (mut state, _dir) = open_state_with_halt(Some(Height::new(10))).await;
        let (tx, rx) = tokio::sync::oneshot::channel();

        apply_ready(&mut state, ready_at(9), tx)
            .await
            .expect("a start height below the cutoff must proceed");

        let (height, _) = rx.await.expect("the start reply is sent");
        assert_eq!(height, Height::new(9));
        assert_eq!(state.current_height, Height::new(9));
    }

    #[tokio::test]
    async fn test_on_consensus_ready_fallback_to_default_params() {
        let metrics = test_metrics();

        let mut pending_proposals_repo = MockPendingProposalsRepository::new();
        pending_proposals_repo
            .expect_enforce_limit()
            .returning(|_, _| Ok(Vec::new()));
        pending_proposals_repo.expect_count().returning(|| Ok(0));

        let payloads_repo = MockPayloadsRepository::new();
        let mut certificates_repo = MockCertificatesRepository::new();
        let payload_validator = MockPayloadValidator::new();
        let block_finalizer = MockBlockFinalizer::new();
        let engine_api = setup_mock_engine_api_success();

        let latest_height = Height::new(5);
        let latest_block = test_execution_block(latest_height.as_u64(), 1000);

        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(latest_height)));
        let tip_hash = latest_block.block_hash;
        certificates_repo
            .expect_get()
            .return_once(move |height| Ok(Some(tip_certificate(height, tip_hash))));

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| Ok(Some(latest_block)));
        ethereum_api
            .expect_get_signing_validator_set()
            .with(eq(latest_height.increment().as_u64()))
            .returning(|_| Ok(test_validator_set()));
        ethereum_api
            .expect_get_consensus_params()
            .with(eq(latest_height.as_u64()))
            .returning(|_| Err(eyre!("mock get_consensus_params failed")));

        let (next_height, _, consensus_params, _, _) = on_consensus_ready(
            &metrics,
            pending_proposals_repo,
            payloads_repo,
            certificates_repo,
            payload_validator,
            block_finalizer,
            &engine_api,
            &ethereum_api,
            false,
            10,
            None,
        )
        .await
        .unwrap();

        assert_eq!(next_height, latest_height.increment());
        assert_eq!(consensus_params, ConsensusParams::default());
    }

    /// Builds the mocks for a `ConsensusReady` whose EL sits at `local_height`,
    /// expecting consensus to start at `next_height`.
    fn setup_pipeline_sync_mocks(
        local_height: Height,
        next_height: Height,
    ) -> (
        MockPendingProposalsRepository,
        MockCertificatesRepository,
        MockEthereumAPI,
    ) {
        let mut pending_proposals_repo = MockPendingProposalsRepository::new();
        pending_proposals_repo
            .expect_enforce_limit()
            .returning(|_, _| Ok(Vec::new()));
        pending_proposals_repo.expect_count().returning(|| Ok(0));

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(move || Ok(Some(local_height)));

        let local_block = test_execution_block(local_height.as_u64(), 1000);
        let tip_hash = local_block.block_hash;
        certificates_repo
            .expect_get()
            .return_once(move |height| Ok(Some(tip_certificate(height, tip_hash))));
        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| Ok(Some(local_block)));
        ethereum_api
            .expect_get_signing_validator_set()
            .with(eq(next_height.as_u64()))
            .returning(|_| Ok(test_validator_set()));
        ethereum_api
            .expect_get_consensus_params()
            .returning(|_| Ok(ConsensusParams::default()));

        (pending_proposals_repo, certificates_repo, ethereum_api)
    }

    fn tip_certificate(height: Height, block_hash: B256) -> StoredCommitCertificate {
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

    #[tokio::test]
    async fn test_pipeline_sync_raises_certificate_history_floor_to_start_height() {
        let local_height = Height::new(5);
        let synced_height = Height::new(100);
        let next_height = synced_height.increment();

        let (pending_proposals_repo, mut certificates_repo, ethereum_api) =
            setup_pipeline_sync_mocks(local_height, next_height);
        certificates_repo
            .expect_advance_history_min_height()
            .with(eq(next_height))
            .times(1)
            .returning(|_| Ok(()));

        let (start_height, _, _, _, pipeline_synced) = on_consensus_ready(
            &test_metrics(),
            pending_proposals_repo,
            MockPayloadsRepository::new(),
            certificates_repo,
            MockPayloadValidator::new(),
            MockBlockFinalizer::new(),
            &setup_mock_engine_api_success(),
            &ethereum_api,
            true,
            10,
            Some(AppliedPipelineSync::Synced(test_execution_block(
                synced_height.as_u64(),
                2000,
            ))),
        )
        .await
        .unwrap();

        assert_eq!(start_height, next_height);
        assert!(pipeline_synced);
    }

    #[tokio::test]
    async fn test_skipped_pipeline_sync_leaves_certificate_history_floor() {
        let local_height = Height::new(5);
        let next_height = local_height.increment();

        let (pending_proposals_repo, mut certificates_repo, ethereum_api) =
            setup_pipeline_sync_mocks(local_height, next_height);
        certificates_repo
            .expect_advance_history_min_height()
            .never();

        let (start_height, _, _, _, pipeline_synced) = on_consensus_ready(
            &test_metrics(),
            pending_proposals_repo,
            MockPayloadsRepository::new(),
            certificates_repo,
            MockPayloadValidator::new(),
            MockBlockFinalizer::new(),
            &setup_mock_engine_api_success(),
            &ethereum_api,
            true,
            10,
            Some(AppliedPipelineSync::Skipped(SkipReason::GapBelowMin)),
        )
        .await
        .unwrap();

        assert_eq!(start_height, next_height);
        assert!(!pipeline_synced);
    }

    #[test]
    fn applied_pipeline_sync_from_failed_outcome_is_err() {
        let err = AppliedPipelineSync::from_outcome(PipelineSyncOutcome::Failed(eyre!(
            "IPC closed mid-poll"
        )))
        .expect_err("an in-flight drive must not become a success payload");
        assert!(format!("{err:#}").contains("IPC closed mid-poll"));
    }

    // A panicked or cancelled startup task used to skip into value-sync. The EL
    // state is unknown, so this must stay fatal.
    #[tokio::test]
    async fn startup_task_died_asks_for_a_snapshot_restore() {
        let join_err = tokio::spawn(async { panic!("startup task panicked") })
            .await
            .expect_err("the task must not complete");
        let msg = format!("{:#}", startup_task_died(join_err));
        assert!(msg.contains("EL state is unknown"));
        assert!(msg.contains("delete the EL and CL datadirs"));
    }

    #[test]
    fn startup_abandoned_asks_for_a_snapshot_restore() {
        let msg = format!("{:#}", startup_abandoned(eyre!("consensus channel closed")));
        assert!(msg.contains("startup was still running"));
        assert!(msg.contains("delete the EL and CL datadirs"));
        assert!(msg.contains("consensus channel closed"));
    }

    // A probe that never found a peer sent no forkchoice, so the EL is untouched
    // and consensus must still start.
    #[tokio::test]
    async fn test_probe_miss_starts_consensus_at_current_height() {
        let local_height = Height::new(5);
        let next_height = local_height.increment();

        let (pending_proposals_repo, mut certificates_repo, ethereum_api) =
            setup_pipeline_sync_mocks(local_height, next_height);
        certificates_repo
            .expect_advance_history_min_height()
            .never();

        let (start_height, _, _, _, pipeline_synced) = on_consensus_ready(
            &test_metrics(),
            pending_proposals_repo,
            MockPayloadsRepository::new(),
            certificates_repo,
            MockPayloadValidator::new(),
            MockBlockFinalizer::new(),
            &setup_mock_engine_api_success(),
            &ethereum_api,
            true,
            10,
            Some(AppliedPipelineSync::Skipped(SkipReason::NoPeerTip)),
        )
        .await
        .expect("a probe miss must not stop consensus from starting");

        assert_eq!(start_height, next_height);
        assert!(!pipeline_synced);
    }

    /// Builds the mocks for a `ConsensusReady` on a node whose EL is at
    /// `el_height` and whose CL store is empty, expecting consensus to start at
    /// `el_height + 1`.
    fn setup_empty_cl_mocks(
        el_height: Height,
    ) -> (
        MockPendingProposalsRepository,
        MockCertificatesRepository,
        MockEthereumAPI,
    ) {
        let mut pending_proposals_repo = MockPendingProposalsRepository::new();
        pending_proposals_repo
            .expect_enforce_limit()
            .returning(|_, _| Ok(Vec::new()));
        pending_proposals_repo.expect_count().returning(|| Ok(0));

        let mut certificates_repo = MockCertificatesRepository::new();
        certificates_repo
            .expect_max_height()
            .return_once(|| Ok(None));

        let el_block = test_execution_block(el_height.as_u64(), 1000);
        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| Ok(Some(el_block)));
        ethereum_api
            .expect_get_signing_validator_set()
            .with(eq(el_height.increment().as_u64()))
            .returning(|_| Ok(test_validator_set()));
        ethereum_api
            .expect_get_consensus_params()
            .returning(|_| Ok(ConsensusParams::default()));

        (pending_proposals_repo, certificates_repo, ethereum_api)
    }

    // A pruning node restored with execution data but no consensus data: the
    // handshake adopts the EL tip, and the whole ConsensusReady path, not just
    // the handshake, must carry that through to the start height.
    #[tokio::test]
    async fn test_empty_cl_adopts_el_tip_when_history_gap_allowed() {
        let el_height = Height::new(100);
        let next_height = el_height.increment();

        let (pending_proposals_repo, mut certificates_repo, ethereum_api) =
            setup_empty_cl_mocks(el_height);
        certificates_repo
            .expect_advance_history_min_height()
            .with(eq(next_height))
            .times(1)
            .returning(|_| Ok(()));

        let (start_height, _, _, previous_block, pipeline_synced) = on_consensus_ready(
            &test_metrics(),
            pending_proposals_repo,
            MockPayloadsRepository::new(),
            certificates_repo,
            MockPayloadValidator::new(),
            MockBlockFinalizer::new(),
            &setup_mock_engine_api_success(),
            &ethereum_api,
            true,
            10,
            None,
        )
        .await
        .unwrap();

        assert_eq!(start_height, next_height);
        assert_eq!(previous_block.block_number, el_height.as_u64());
        assert!(!pipeline_synced);
    }

    // The same state on an archive node stays fatal, and nothing is written.
    #[tokio::test]
    async fn test_empty_cl_is_fatal_when_history_gap_disallowed() {
        let el_height = Height::new(100);

        let (pending_proposals_repo, mut certificates_repo, ethereum_api) =
            setup_empty_cl_mocks(el_height);
        certificates_repo
            .expect_advance_history_min_height()
            .never();

        let error = on_consensus_ready(
            &test_metrics(),
            pending_proposals_repo,
            MockPayloadsRepository::new(),
            certificates_repo,
            MockPayloadValidator::new(),
            MockBlockFinalizer::new(),
            &setup_mock_engine_api_success(),
            &ethereum_api,
            false,
            10,
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("does not allow creating a new certificate history gap"),
            "should state the history gap restriction, got: {error}"
        );
    }
}

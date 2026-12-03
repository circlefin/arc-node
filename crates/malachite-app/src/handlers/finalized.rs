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

use std::time::Duration;

use eyre::{bail, eyre, Context as _};
use tracing::{debug, error, info, warn};

use malachitebft_app_channel::app::engine::host::HeightParams;
use malachitebft_app_channel::app::types::MisbehaviorEvidence;
use malachitebft_app_channel::Reply;
use malachitebft_core_types::CommitCertificate;

use arc_consensus_types::evidence::StoredMisbehaviorEvidence;
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::{ArcContext, Height};
use arc_eth_engine::engine::{Engine, EthereumAPI};

use crate::finalize::{
    halt_on_rejected_block, BlockFinalizer, EngineBlockFinalizer, FinalizationFailure,
};
use crate::metrics::AppMetrics;
use crate::schedule::BlockSchedule;
use crate::state::{NextHeightInfo, State};
use crate::stats::Stats;
use crate::store::services::{ProdPruningService, PruningService};
use crate::utils::check_halt_height;
use crate::utils::sync_state::SyncState;

/// A decision that is durably stored but not yet canonical on the execution
/// layer: the input of the finalization task.
#[derive(Debug)]
pub(crate) struct DecidedHeight {
    pub height: Height,
    pub execution_payload: ArcPayload,
    /// How far behind the node was when the block was decided; selects whether
    /// the next height is paced.
    pub sync_state: SyncState,
}

/// Execution-layer finalization of a decided height, running off the app event loop.
///
/// `Decided` spawns it, so the forkchoice update and the next height's reads run while
/// consensus holds the height until its target time. `Finalized` takes it over and the
/// loop finishes the height via [`finalize`] once it completes.
pub(crate) struct FinalizationTask {
    height: Height,
    task: tokio::task::JoinHandle<eyre::Result<NextHeightInfo>>,
}

impl FinalizationTask {
    /// Abort an unfinished finalization. Used when the app loop stops so the
    /// `JoinHandle` is not detached. The execution layer may still apply a
    /// forkchoice it already accepted; the boot handshake reconciles that.
    pub(crate) fn abort_if_unfinished(self) {
        if !self.task.is_finished() {
            warn!(
                height = %self.height,
                "Execution-layer finalization was still running when the app loop stopped"
            );
            self.task.abort();
        }
    }
}

/// Starts the execution-layer finalization of a durably stored decision.
pub(crate) fn spawn(state: &State, engine: &Engine, decided: DecidedHeight) -> FinalizationTask {
    let height = decided.height;
    let engine = engine.clone();
    let store = state.store().clone();
    let prune_config = state.config().prune.clone();
    let metrics = state.metrics().clone();
    let stats = state.stats().clone();

    let task = tokio::spawn(async move {
        let block_finalizer = EngineBlockFinalizer::new(&engine, &stats, &metrics);
        let pruning_service = ProdPruningService::new(&store, &prune_config);

        finalize_and_prepare(
            block_finalizer,
            pruning_service,
            engine.eth.as_ref(),
            &metrics,
            &stats,
            decided,
        )
        .await
    });

    FinalizationTask { height, task }
}

/// Refuses a decision while a finalization is still held in state: replacing it
/// would detach the task and leave its outcome unread.
pub(crate) fn refuse_if_in_flight(
    in_flight: Option<FinalizationTask>,
    height: Height,
) -> eyre::Result<()> {
    let Some(in_flight) = in_flight else {
        return Ok(());
    };

    let in_flight_height = in_flight.height;
    in_flight.abort_if_unfinished();
    bail!(
        "Decided: height {height} was decided while the finalization of height \
         {in_flight_height} was still in flight"
    );
}

/// A finalization whose `Finalized` reply waits for it, owned by the app event loop.
///
/// The loop keeps serving proposal parts, sync requests and `GetHistoryMinHeight`
/// until the task completes.
///
/// At most one of these exists at a time: consensus cannot decide the next
/// height before this reply starts it.
pub(crate) struct PendingFinalized {
    reply: Reply<HeightParams<ArcContext>>,
    finalization: FinalizationTask,
}

impl PendingFinalized {
    pub(crate) fn height(&self) -> Height {
        self.finalization.height
    }

    pub(crate) fn abort_if_unfinished(self) {
        self.finalization.abort_if_unfinished();
    }

    /// Hands `self` to the event loop, refusing it while another is pending.
    pub(crate) fn install(self, slot: &mut Option<PendingFinalized>) -> eyre::Result<()> {
        if let Some(in_flight) = slot.take() {
            let (in_flight_height, height) = (in_flight.height(), self.height());
            in_flight.abort_if_unfinished();
            self.abort_if_unfinished();
            bail!(
                "Finalized: height {height} was finalized while height {in_flight_height} \
                 was still being finalized"
            );
        }

        *slot = Some(self);
        Ok(())
    }
}

/// Handles the `Finalized` message from the consensus engine.
///
/// This message always follows a corresponding `Decided` message, which made the decision
/// durable and started its execution-layer finalization.
///
/// Stores the height's misbehavior evidence and extended certificate inline, then hands the
/// reply back to the event loop to send once the finalization completes. Consensus is never
/// told that finalization failed: a failure ends the process or halts the node, so the height
/// is never run a second time.
#[tracing::instrument(
    name = "finalized",
    skip_all,
    fields(
        height = %certificate.height,
        round = %certificate.round,
    ))]
pub(crate) async fn begin(
    state: &mut State,
    certificate: CommitCertificate<ArcContext>,
    evidence: MisbehaviorEvidence<ArcContext>,
    reply: Reply<HeightParams<ArcContext>>,
) -> eyre::Result<PendingFinalized> {
    let Some(finalization) = state.finalization.take() else {
        bail!("Finalized: Received message without a corresponding decision in state");
    };

    if finalization.height != certificate.height {
        let decided_height = finalization.height;
        finalization.abort_if_unfinished();
        bail!(
            "Finalized: certificate is for height {} but height {decided_height} was decided",
            certificate.height,
        );
    }

    // Store misbehavior evidence if any was observed during this height
    if !evidence.is_empty() {
        let stored_evidence = StoredMisbehaviorEvidence::from_misbehavior_evidence(
            certificate.height,
            &evidence,
            state.validator_set(),
        );

        let validators_count = stored_evidence.validators.len();
        let validator_addresses = stored_evidence
            .validators
            .iter()
            .map(|v| v.address.to_string())
            .collect::<Vec<_>>()
            .join(", ");

        let unresolved_keys = stored_evidence
            .validators
            .iter()
            .filter(|v| v.public_key.is_none())
            .map(|v| v.address.to_string())
            .collect::<Vec<_>>();

        if !unresolved_keys.is_empty() {
            warn!(
                addresses = %unresolved_keys.join(", "),
                "Offender absent from the validator set; evidence stored without a signing key and cannot be verified externally"
            );
        }

        if let Err(e) = state
            .store()
            .store_misbehavior_evidence(stored_evidence)
            .await
        {
            error!(
                %validators_count,
                %validator_addresses,
                "Failed to store misbehavior evidence: {e:#}"
            );
        } else {
            warn!(
                %validators_count,
                %validator_addresses,
                "Stored misbehavior evidence"
            );
        }
    }

    let signatures_count = certificate.commit_signatures.len();

    if let Err(e) = state.store().extend_certificate(certificate).await {
        error!(
            %signatures_count,
            "Failed to store extended certificate: {e}"
        );

        // Continue anyway - shouldn't block consensus progress
    }

    Ok(PendingFinalized {
        reply,
        finalization,
    })
}

/// Awaits the in-flight finalization. The caller guarantees a task is pending
/// via the event loop's `select!` precondition.
pub(crate) async fn await_finalized(
    pending: &mut Option<PendingFinalized>,
) -> Result<eyre::Result<NextHeightInfo>, tokio::task::JoinError> {
    (&mut pending
        .as_mut()
        .expect("await_finalized called without a pending finalization")
        .finalization
        .task)
        .await
}

/// Turns a finalization task that panicked or was cancelled into a fatal error.
pub(crate) fn finalize_task_died(height: Height, e: tokio::task::JoinError) -> eyre::Report {
    eyre::Report::new(e).wrap_err(format!(
        "Execution-layer finalization task for height {height} did not complete"
    ))
}

/// Finishes a height whose finalization task has completed: advances the state
/// and replies with the next height's parameters so consensus can start it.
pub(crate) async fn finalize(
    state: &mut State,
    pending: PendingFinalized,
    info: NextHeightInfo,
) -> eyre::Result<()> {
    let height = pending.height();
    let PendingFinalized { reply, .. } = pending;

    let next_params = start_next_height(state, info).await?;

    info!(
        duration = ?state.stats().height_started().elapsed(),
        "Height duration from started until finalized"
    );

    reply.send(next_params).map_err(|e| {
        eyre!("Finalized: Failed to send next height params for height {height}: {e:?}")
    })?;

    Ok(())
}

/// The execution-layer half of finalization, off the app event loop.
///
/// Makes the decided block canonical, reads the next height's validator set and
/// consensus params — both of which need that block canonical — and prunes the
/// decided blocks the execution-layer recovery window no longer needs.
///
/// Failures are classified rather than retried. The transport already retries
/// connection errors and timeouts, and a non-`VALID` status is a stable answer:
/// re-sending the same forkchoice update re-derives it.
async fn finalize_and_prepare(
    block_finalizer: impl BlockFinalizer,
    pruning_service: impl PruningService,
    ethereum_api: impl EthereumAPI,
    metrics: &AppMetrics,
    stats: &Stats,
    decided: DecidedHeight,
) -> eyre::Result<NextHeightInfo> {
    let DecidedHeight {
        height,
        execution_payload,
        sync_state,
    } = decided;

    let result = async {
        let (decided_block, _latest_valid_hash) = block_finalizer
            .finalize_decided_block(height, &execution_payload)
            .await
            .wrap_err_with(|| format!("Failed to finalize block at height={height}"))?;

        metrics.observe_block_finalize_time(stats.height_started().elapsed().as_secs_f64());

        prepare_next_height(height, decided_block, sync_state, ethereum_api).await
    }
    .await;

    let info = match result {
        Ok(info) => info,
        Err(e) => return Err(end_height_on_failure(metrics, height, e)),
    };

    // Always performed, even if pruning is disabled, as the CL does not store
    // historical blocks anymore, besides the few needed to recover from EL amnesia.
    if let Err(e) = pruning_service.prune_decided_blocks().await {
        error!("Failed to prune decided blocks: {e}");
    }

    Ok(info)
}

/// Turns a finalization failure into the error that ends the height.
///
/// A stable rejection re-derives on every boot, so exiting would crash-loop
/// across a process boundary; the node halts for an operator instead. Anything
/// else ends the process, and the boot handshake replays every height from the
/// execution layer's up to the consensus layer's.
fn end_height_on_failure(metrics: &AppMetrics, height: Height, e: eyre::Report) -> eyre::Report {
    let failure = FinalizationFailure::classify(&e);

    if failure.is_terminal() {
        return halt_on_rejected_block(metrics, height, format!("{e:#}"));
    }

    error!(
        %height,
        class = failure.as_str(),
        "🔴 Failed to finalize an already-decided block; exiting so the boot handshake replays: {e:#}"
    );

    e
}

/// Prepares the next height by incrementing the height, fetching the new validator set
/// and consensus params, and determining the target block time based on the sync state.
///
/// Both reads are pinned to the decided height, so they run after the forkchoice update
/// that makes that block canonical.
async fn prepare_next_height(
    decided_height: Height,
    decided_block: arc_eth_engine::json_structures::ExecutionBlock,
    sync_state: SyncState,
    ethereum_api: impl EthereumAPI,
) -> eyre::Result<NextHeightInfo> {
    let next_height = decided_height.increment();

    // Fetch the signing validator set for the next consensus height.
    let validator_set = ethereum_api
        .get_signing_validator_set(next_height.as_u64())
        .await
        .wrap_err_with(|| {
            format!("Failed to fetch signing validator set for next height {next_height}")
        })?;

    // Fetch the consensus params for the next height
    // NOTE: Consensus params are fetched at the decided height for the next height
    let consensus_params = ethereum_api
        .get_consensus_params(decided_height.as_u64())
        .await
        .inspect_err(|e| {
            error!(%decided_height, %next_height, "Failed to fetch consensus params for next height: {e}");
            error!(%decided_height, %next_height, "Using default consensus params as a fallback");
        })
        .unwrap_or_default();

    // If we are catching up, we skip the stable block times logic and start the next height right away.
    let target_time = match sync_state {
        SyncState::InSync => consensus_params.target_block_time(),
        SyncState::CatchingUp => {
            debug!("Node is catching up: no target duration for the next height");
            None
        }
    };

    Ok(NextHeightInfo {
        next_height,
        validator_set,
        consensus_params,
        decided_block,
        target_time,
    })
}

/// Prepare the start of the next height after a successful decision.
async fn start_next_height(
    state: &mut State,
    mut info: NextHeightInfo,
) -> eyre::Result<HeightParams<ArcContext>> {
    // The next height starts now; what is set here is the target duration it runs with. It is
    // derived from the decided block every validator holds, so all of them aim at the same
    // instant instead of a fixed interval from wherever each one happened to get here.
    let now_ms = Engine::timestamp_now_millis();

    // Report the schedule offset `e` on every height, including while catching up (when
    // `target_time` is `None` and pacing is off), so the gauge never goes stale. It is read from
    // the per-height target rather than `target_time`, which is cleared during catch-up.
    if let Some(schedule) = info
        .consensus_params
        .target_block_time()
        .and_then(BlockSchedule::new)
    {
        let parent_slot = schedule.instant_millis(
            info.decided_block.timestamp,
            info.decided_block.block_number,
        );
        #[allow(clippy::cast_precision_loss)] // Epoch millis stay below f64's exact-integer bound.
        let offset_seconds = (now_ms as f64 - parent_slot as f64) / 1_000.0;
        state
            .metrics()
            .set_block_time_schedule_offset_seconds(offset_seconds);
    }

    if let Some(target) = info.target_time {
        let schedule = BlockSchedule::new(target);
        let delay = paced_delay(
            schedule,
            target,
            info.decided_block.timestamp,
            info.decided_block.block_number,
            now_ms,
        );
        debug!(
            anchor_secs = info.decided_block.timestamp,
            anchor_height = info.decided_block.block_number,
            now_ms,
            target_ms = target.as_millis(),
            delay_ms = delay.as_millis(),
            scheduled = schedule.is_some(),
            "Block-time schedule pacing"
        );
        info.target_time = Some(delay);
    }

    let next_height = info.next_height;
    let next_params = info.height_params();

    state.move_to_next_height(info);

    // Halt instead of starting a height at or above the configured halt height.
    let halt_height = state.env_config().halt_height;
    check_halt_height(state.store(), next_height, halt_height).await?;

    Ok(next_params)
}

/// The target duration for the next height: [`BlockSchedule::finalization_period`] when there is
/// a schedule, the raw target when there is none. Extracted from `start_next_height` so the
/// mapping can be tested without a `State`.
fn paced_delay(
    schedule: Option<BlockSchedule>,
    target: Duration,
    decided_timestamp: u64,
    decided_height: u64,
    now_ms: u64,
) -> Duration {
    schedule.map_or(target, |s| {
        s.finalization_period(decided_timestamp, decided_height, now_ms)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::open_state_with_halt;
    use crate::utils::{await_halt, HaltAndWait};

    use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, U256};
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use arc_consensus_types::payload::ArcPayload;
    use arc_consensus_types::{ConsensusParams, ValidatorSet, B256};
    use arc_eth_engine::engine::{ForkchoiceNotApplied, ForkchoiceVerdict};
    use arc_eth_engine::json_structures::ExecutionBlock;
    use arc_eth_engine::mocks::MockEthereumAPI;
    use std::sync::Arc;

    use crate::finalize::MockBlockFinalizer;
    use crate::store::services::mocks::MockPruningService;

    const DECIDED_HEIGHT: u64 = 41;

    fn test_payload(height: u64, timestamp: u64) -> ExecutionPayloadV3 {
        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::repeat_byte(0x11),
                    fee_recipient: AlloyAddress::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: height,
                    gas_limit: 30_000_000,
                    gas_used: 0,
                    timestamp,
                    extra_data: AlloyBytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::repeat_byte(0x22),
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        }
    }

    fn decided(sync_state: SyncState) -> DecidedHeight {
        DecidedHeight {
            height: Height::new(DECIDED_HEIGHT),
            execution_payload: ArcPayload::Legacy(test_payload(DECIDED_HEIGHT, 1_000)),
            sync_state,
        }
    }

    fn rejecting_finalizer(verdict: ForkchoiceVerdict) -> MockBlockFinalizer {
        let mut finalizer = MockBlockFinalizer::new();
        finalizer
            .expect_finalize_decided_block()
            .return_once(move |_, _| {
                Err(eyre::Report::new(ForkchoiceNotApplied {
                    head_block_hash: B256::repeat_byte(0x22),
                    verdict,
                }))
            });
        finalizer
    }

    /// Pruning must not run when the block never became canonical: the
    /// execution-layer recovery window is the only way back.
    fn expect_no_pruning() -> MockPruningService {
        let mut pruning = MockPruningService::new();
        pruning.expect_prune_decided_blocks().never();
        pruning
    }

    fn ethereum_api_that_is_never_called() -> MockEthereumAPI {
        let mut api = MockEthereumAPI::new();
        api.expect_get_signing_validator_set().never();
        api
    }

    fn ethereum_api_for_next_height() -> MockEthereumAPI {
        let mut api = MockEthereumAPI::new();
        api.expect_get_signing_validator_set().returning(|_| {
            Ok(ValidatorSet {
                validators: Arc::new(vec![]),
            })
        });
        api.expect_get_consensus_params()
            .returning(|_| Ok(ConsensusParams::default()));
        api
    }

    /// An `INVALID` verdict on a block the network already decided cannot be
    /// undone by retrying or rebooting, so the node stops for an operator.
    /// Crucially it does not return a next height, so consensus is never told
    /// to do anything further with this height.
    #[tokio::test]
    async fn a_rejected_block_halts_the_node() {
        let metrics = AppMetrics::default();

        let error = finalize_and_prepare(
            rejecting_finalizer(ForkchoiceVerdict::Invalid {
                validation_error: "bad state root".to_string(),
            }),
            expect_no_pruning(),
            &ethereum_api_that_is_never_called(),
            &metrics,
            &Stats::default(),
            decided(SyncState::InSync),
        )
        .await
        .expect_err("a rejected block must not start the next height");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "expected a fail-stop, got: {error:#}",
        );
        assert_eq!(metrics.get_finalization_rejected(), 1);
    }

    /// The event loop adds context to this error before the node inspects it,
    /// and the node only parks if it still recognises the halt afterwards.
    /// Losing it there would turn a deliberate park into a crash loop.
    #[tokio::test]
    async fn a_halt_survives_the_context_the_event_loop_adds() {
        let error = finalize_and_prepare(
            rejecting_finalizer(ForkchoiceVerdict::Invalid {
                validation_error: "bad state root".to_string(),
            }),
            expect_no_pruning(),
            &ethereum_api_that_is_never_called(),
            &AppMetrics::default(),
            &Stats::default(),
            decided(SyncState::InSync),
        )
        .await
        .expect_err("a rejected block must not start the next height");

        let wrapped =
            error.wrap_err("Error finalizing a height after the execution layer applied it");

        assert!(
            wrapped.downcast_ref::<HaltAndWait>().is_some(),
            "the node reads this error through the same wrapping, got: {wrapped:#}",
        );
    }

    /// An execution layer that has no verdict yet is behind, not wrong. The
    /// node exits so the boot handshake replays the gap.
    #[tokio::test]
    async fn an_execution_layer_that_is_not_ready_exits_instead_of_halting() {
        for verdict in [ForkchoiceVerdict::Syncing, ForkchoiceVerdict::Accepted] {
            let metrics = AppMetrics::default();

            let error = finalize_and_prepare(
                rejecting_finalizer(verdict),
                expect_no_pruning(),
                &ethereum_api_that_is_never_called(),
                &metrics,
                &Stats::default(),
                decided(SyncState::InSync),
            )
            .await
            .expect_err("a height that did not finalize must not start the next one");

            assert!(
                error.downcast_ref::<HaltAndWait>().is_none(),
                "a not-ready engine must exit, not park the node: {error:#}",
            );
            assert_eq!(
                metrics.get_finalization_rejected(),
                0,
                "only a rejection may raise the halt signal",
            );
        }
    }

    /// A call that never produced a status at all: transport error or timeout.
    #[tokio::test]
    async fn an_unreachable_execution_layer_exits() {
        let metrics = AppMetrics::default();

        let mut finalizer = MockBlockFinalizer::new();
        finalizer
            .expect_finalize_decided_block()
            .return_once(|_, _| Err(eyre!("IPC closed mid-call")));

        let error = finalize_and_prepare(
            finalizer,
            expect_no_pruning(),
            &ethereum_api_that_is_never_called(),
            &metrics,
            &Stats::default(),
            decided(SyncState::InSync),
        )
        .await
        .expect_err("a height that did not finalize must not start the next one");

        assert!(error.downcast_ref::<HaltAndWait>().is_none());
        assert_eq!(
            metrics.get_finalization_rejected(),
            0,
            "only a rejection may raise the halt signal",
        );
    }

    #[tokio::test]
    async fn a_finalized_block_prepares_the_next_height() {
        let metrics = AppMetrics::default();

        let mut finalizer = MockBlockFinalizer::new();
        finalizer
            .expect_finalize_decided_block()
            .return_once(|height, _| {
                assert_eq!(height, Height::new(DECIDED_HEIGHT));
                Ok((
                    ExecutionBlock {
                        block_hash: B256::repeat_byte(0x22),
                        block_number: DECIDED_HEIGHT,
                        parent_hash: B256::repeat_byte(0x11),
                        timestamp: 1_000,
                    },
                    B256::repeat_byte(0x22),
                ))
            });

        let mut pruning = MockPruningService::new();
        pruning
            .expect_prune_decided_blocks()
            .times(1)
            .returning(|| Ok(vec![]));

        let info = finalize_and_prepare(
            finalizer,
            pruning,
            &ethereum_api_for_next_height(),
            &metrics,
            &Stats::default(),
            decided(SyncState::InSync),
        )
        .await
        .expect("a finalized block starts the next height");

        assert_eq!(info.next_height, Height::new(DECIDED_HEIGHT + 1));
        assert_eq!(metrics.get_finalization_rejected(), 0);
    }

    const TARGET: Duration = Duration::from_millis(500);
    // The shortest a paced height can run: the target less the schedule's max per-height correction.
    const FLOOR_MS: u64 = 450;

    // A height-0 block sits at the start of its second, so its scheduled slot is `ts * 1000` ms.
    fn slot_ms(decided_timestamp: u64) -> u64 {
        decided_timestamp.saturating_mul(1_000)
    }

    #[test]
    fn without_a_schedule_the_delay_is_the_raw_target() {
        // A sub-millisecond target has no schedule, so pacing keeps the configured target.
        assert_eq!(paced_delay(None, TARGET, 1_000, 0, slot_ms(1_000)), TARGET);
    }

    #[test]
    fn a_partial_interval_is_paced_in_milliseconds() {
        // 520 ms into the 2*target (1000 ms) window past the decided slot leaves 480 ms until due
        // — above the floor, so it is paced exactly.
        let schedule = BlockSchedule::new(TARGET);
        let now_ms = slot_ms(1_000).saturating_add(520);
        assert_eq!(
            paced_delay(schedule, TARGET, 1_000, 0, now_ms),
            Duration::from_millis(480),
        );
    }

    #[test]
    fn a_node_past_its_due_instant_is_held_only_to_the_floor() {
        // Well past the due instant, the next height still holds for the floor rather than running
        // back to back, so the correction drains over the following heights.
        let schedule = BlockSchedule::new(TARGET);
        let now_ms = slot_ms(1_000).saturating_add(5_000);
        assert_eq!(
            paced_delay(schedule, TARGET, 1_000, 0, now_ms),
            Duration::from_millis(FLOOR_MS),
        );
    }

    fn next_height_info(height: u64) -> NextHeightInfo {
        NextHeightInfo {
            next_height: Height::new(height),
            validator_set: Default::default(),
            consensus_params: Default::default(),
            decided_block: ExecutionBlock {
                block_hash: Default::default(),
                block_number: height.saturating_sub(1),
                parent_hash: Default::default(),
                timestamp: 1_000,
            },
            target_time: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn start_next_height_halts_at_or_above_the_cutoff() {
        for next in [10_u64, 11] {
            let (mut state, _dir) = open_state_with_halt(Some(Height::new(10))).await;
            let error = await_halt(start_next_height(&mut state, next_height_info(next))).await;
            assert!(error.downcast_ref::<HaltAndWait>().is_some(), "{error:#}");
        }
    }

    #[tokio::test]
    async fn start_next_height_starts_below_the_cutoff() {
        let (mut state, _dir) = open_state_with_halt(Some(Height::new(10))).await;
        start_next_height(&mut state, next_height_info(9))
            .await
            .expect("a next height below the cutoff must start");
        assert_eq!(state.current_height, Height::new(9));
    }

    /// A finalization task that never completes; the receiver resolves once the
    /// task is dropped, i.e. aborted.
    fn running_finalization(height: u64) -> (FinalizationTask, tokio::sync::oneshot::Receiver<()>) {
        let (alive, dropped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _alive = alive;
            std::future::pending::<eyre::Result<NextHeightInfo>>().await
        });
        let finalization = FinalizationTask {
            height: Height::new(height),
            task,
        };
        (finalization, dropped)
    }

    fn pending_finalized(height: u64) -> (PendingFinalized, tokio::sync::oneshot::Receiver<()>) {
        let (finalization, dropped) = running_finalization(height);
        let (reply, _rx) = tokio::sync::oneshot::channel();
        (
            PendingFinalized {
                reply,
                finalization,
            },
            dropped,
        )
    }

    async fn assert_aborted(dropped: tokio::sync::oneshot::Receiver<()>) {
        let outcome = tokio::time::timeout(Duration::from_secs(5), dropped)
            .await
            .expect("an aborted task is dropped promptly");
        assert!(outcome.is_err(), "the task must be aborted, not completed");
    }

    #[tokio::test]
    async fn a_decision_with_no_finalization_in_flight_proceeds() {
        refuse_if_in_flight(None, Height::new(DECIDED_HEIGHT))
            .expect("nothing in flight, nothing to refuse");
    }

    #[tokio::test]
    async fn a_decision_while_a_finalization_is_in_flight_is_refused_and_aborts_it() {
        let (in_flight, dropped) = running_finalization(DECIDED_HEIGHT);

        let error = refuse_if_in_flight(Some(in_flight), Height::new(DECIDED_HEIGHT))
            .expect_err("a second decision must not replace the running finalization");

        assert!(error.to_string().contains("still in flight"), "{error:#}");
        assert_aborted(dropped).await;
    }

    #[tokio::test]
    async fn a_pending_finalization_is_installed_into_an_empty_slot() {
        let (pending, _dropped) = pending_finalized(DECIDED_HEIGHT);
        let mut slot = None;

        pending.install(&mut slot).expect("the slot is empty");

        assert_eq!(
            slot.as_ref().map(PendingFinalized::height),
            Some(Height::new(DECIDED_HEIGHT))
        );
    }

    #[tokio::test]
    async fn a_second_pending_finalization_is_refused_and_both_are_aborted() {
        let (first, first_dropped) = pending_finalized(DECIDED_HEIGHT);
        let (second, second_dropped) = pending_finalized(DECIDED_HEIGHT);
        let mut slot = Some(first);

        let error = second
            .install(&mut slot)
            .expect_err("a second pending finalization must not replace the first");

        assert!(
            error.to_string().contains("still being finalized"),
            "{error:#}"
        );
        assert!(slot.is_none());
        assert_aborted(first_dropped).await;
        assert_aborted(second_dropped).await;
    }
}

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

use std::collections::HashMap;
use std::time::Duration;

use alloy_rpc_types_engine::PayloadStatusEnum;
use alloy_rpc_types_eth::BlockNumberOrTag;
use eyre::{eyre, Context};
use tracing::{info, warn};

use arc_consensus_types::{ArcContext, BlockHash, Height};
use arc_eth_engine::engine::{EngineAPI, EthereumAPI};
use arc_eth_engine::json_structures::ExecutionBlock;
use malachitebft_app_channel::{PeerTip, SyncRequest};
use tokio::sync::mpsc;

/// Inputs for the optional pre-consensus EL pipeline-sync attempt.
///
/// Built only when `--pipeline-sync` is enabled and a sync actor is present
/// (value sync enabled). Owns a clone of the sync-request channel so the probe
/// can run on its own task and ask peers for their advertised tip.
/// Archive + `--pipeline-sync` is rejected at start (`Config::validate`); this
/// module does not re-check pruning.
pub(super) struct PipelineSyncInputs {
    /// Channel to the consensus sync actor, used for the pre-consensus tip probe.
    pub(super) sync_requests: mpsc::Sender<SyncRequest<ArcContext>>,
    /// Minimum local-EL-to-network-tip gap (blocks) below which pipeline sync is skipped.
    pub(super) min_gap: u64,
    /// Upper bound on the peer-tip probe. Bounds only probing; the post-FCU poll runs to completion.
    pub(super) peer_probe_timeout: Duration,
    /// Maximum number of back-to-back drive passes before starting consensus at the driven tip.
    pub(super) max_passes: u64,
}

/// Shared operator steps when a drive may have left the EL executing, or when
/// crash recovery cannot continue. Handshake and pipeline-sync failures, and a
/// startup task that did not finish, all use this so the wipe instruction is
/// one paragraph.
pub(super) const SNAPSHOT_RESTORE_GUIDANCE: &str = "Stop both the consensus and execution \
    processes, delete the EL and CL datadirs, restore a matched snapshot pair, and start again.";

/// Reason a pre-consensus EL pipeline-sync attempt was skipped.
///
/// Rendered to a low-cardinality, stable string via [`Self::as_str`] for the
/// `pipeline_sync_outcome_count` metric label and the skip log field.
///
/// Every variant is non-fatal: none can leave the EL executing toward a target,
/// so consensus starts at the current EL height and value-sync closes the gap.
/// The one fatal case is [`PipelineSyncOutcome::Failed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SkipReason {
    /// No peer advertised a usable tip within the probe window.
    NoPeerTip,
    /// A peer-tip probe request did not return within the probe window.
    PeerProbeTimeout,
    /// The local-EL-to-network-tip gap was below the configured minimum.
    GapBelowMin,
    /// The gap is still at or above `min_gap` but is no longer shrinking, so
    /// another pass would add more fresh blocks than it removes.
    GapNotShrinking,
    /// The EL answered with a status that rejected the forkchoice, so nothing started.
    ForkchoiceRejected,
}

impl SkipReason {
    /// Stable label for logs and metrics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NoPeerTip => "no_peer_tip",
            Self::PeerProbeTimeout => "peer_probe_timeout",
            Self::GapBelowMin => "gap_below_min",
            Self::GapNotShrinking => "gap_not_shrinking",
            Self::ForkchoiceRejected => "forkchoice_rejected",
        }
    }
}

/// Result of the pre-consensus EL pipeline-sync attempt.
pub(crate) enum PipelineSyncOutcome {
    /// At least one pass drove the EL; this is the tip of the last successful
    /// drive. A later probe miss, rejected forkchoice, or handoff does not undo it.
    Synced(ExecutionBlock),
    /// No pass drove the EL. Consensus starts at the current EL height and
    /// value-sync closes the gap.
    Skipped(SkipReason),
    /// The EL accepted a forkchoice — or the call never returned a status — and
    /// the drive then failed, so the EL may still be executing toward that
    /// target. Fatal: value-sync would fail with `EngineNotReady`, so the caller
    /// exits instead.
    Failed(eyre::Report),
}

/// How far a [`checkpoint_sync`] drive got before failing — the distinction that
/// decides whether a failure is recoverable. A received rejected status means
/// the EL started nothing. A returned `Syncing`/`Valid`, or a call that never
/// returned a status, means the EL may be executing toward the target, and any
/// other use of the Engine API races that work.
#[derive(Debug)]
pub(super) enum DriveFailure {
    /// The EL answered with a status that rejected the forkchoice. Nothing was started.
    NotStarted(eyre::Report),
    /// The EL accepted the forkchoice, or the call never returned a status so we
    /// cannot tell. It may still be executing toward the target.
    InFlight(eyre::Report),
}

impl DriveFailure {
    /// The underlying cause, without the phase-specific operator guidance.
    #[cfg(test)]
    fn cause(&self) -> &eyre::Report {
        match self {
            Self::NotStarted(e) | Self::InFlight(e) => e,
        }
    }

    /// Handshake crash recovery uses this via `?`. Pipeline sync turns a
    /// rejected forkchoice into a skip before this runs.
    fn into_report(self) -> eyre::Report {
        match self {
            Self::NotStarted(e) => e.wrap_err(format!(
                "Checkpoint sync: the EL did not accept the forkchoice, so no staged sync \
                 started. Restarting retries the same drive and will not recover. \
                 {SNAPSHOT_RESTORE_GUIDANCE}"
            )),
            Self::InFlight(e) => e.wrap_err(format!(
                "Checkpoint sync failed after the EL accepted the forkchoice, or after the \
                 call never returned a status, so the EL may still be executing toward that \
                 target and value-sync would fail with EngineNotReady. {SNAPSHOT_RESTORE_GUIDANCE}"
            )),
        }
    }
}

impl From<DriveFailure> for eyre::Report {
    fn from(failure: DriveFailure) -> Self {
        failure.into_report()
    }
}

/// Why a pass drove nothing, which [`try_pipeline_sync`] folds into a terminal
/// outcome.
enum PassStop {
    /// No forkchoice was sent, so the EL is untouched: the gap was below
    /// `min_gap` or no longer shrinking, the peer-tip probe found nothing, or
    /// the EL rejected the forkchoice with a status.
    Skip(SkipReason),
    /// The EL accepted a forkchoice (or the call never returned a status) and
    /// the drive then failed.
    InFlight(eyre::Report),
}

impl PassStop {
    /// Decide what stopping here means for the run as a whole: fatal only when
    /// the EL accepted a forkchoice and may still be executing toward it.
    /// Everything else left the EL untouched, so an earlier successful drive
    /// still stands and an attempt that never drove anything is just a skip.
    fn into_outcome(self, last_synced: Option<ExecutionBlock>, pass: u64) -> PipelineSyncOutcome {
        let skip_reason = match self {
            Self::Skip(reason) => reason,
            Self::InFlight(e) => {
                return PipelineSyncOutcome::Failed(
                    e.wrap_err(format!("Pipeline sync: drive failed on pass {pass}")),
                );
            }
        };

        match last_synced {
            Some(block) => PipelineSyncOutcome::Synced(block),
            None => PipelineSyncOutcome::Skipped(skip_reason),
        }
    }
}

const INITIAL_PEER_SETTLE: Duration = Duration::from_secs(2);
const PEER_PROBE_POLL_INTERVAL: Duration = Duration::from_millis(500);

async fn probe_peer_tips(
    inputs: &PipelineSyncInputs,
    pass: u64,
) -> Result<Vec<PeerTip<ArcContext>>, SkipReason> {
    let probe_start = tokio::time::Instant::now();

    loop {
        let remaining = inputs
            .peer_probe_timeout
            .checked_sub(probe_start.elapsed())
            .filter(|remaining| !remaining.is_zero());
        let Some(remaining) = remaining else {
            warn!(
                pass,
                timeout = ?inputs.peer_probe_timeout,
                "Pipeline sync: no peer advertised a usable tip within the probe window"
            );
            return Err(SkipReason::NoPeerTip);
        };

        match tokio::time::timeout(
            remaining,
            SyncRequest::probe_peer_tips(&inputs.sync_requests),
        )
        .await
        {
            Ok(Ok(peers)) if !peers.is_empty() => return Ok(peers),
            Ok(Ok(_empty)) => {}
            Ok(Err(e)) => {
                warn!(%e, pass, "Pipeline sync: peer tip probe request failed; retrying within probe window");
            }
            Err(_elapsed) => {
                warn!(
                    pass,
                    timeout = ?inputs.peer_probe_timeout,
                    "Pipeline sync: peer tip probe did not return within the probe window"
                );
                return Err(SkipReason::PeerProbeTimeout);
            }
        }

        tokio::time::sleep(PEER_PROBE_POLL_INTERVAL).await;
    }
}

fn select_pipeline_target(peers: &[PeerTip<ArcContext>]) -> (Height, BlockHash, usize) {
    let target_height = peers
        .iter()
        .map(|peer| peer.height)
        .max()
        .expect("peers is non-empty (checked by probe_peer_tips)");

    let mut hash_support = HashMap::<BlockHash, usize>::new();
    for peer in peers.iter().filter(|peer| peer.height == target_height) {
        let count = hash_support.entry(peer.value_id.block_hash()).or_default();
        *count = count.saturating_add(1);
    }

    let (target_hash, support) = hash_support
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .expect("at least one peer at target_height");

    (target_height, target_hash, support)
}

async fn run_pipeline_sync_pass(
    current_height: Height,
    previous_gap: Option<u64>,
    inputs: &PipelineSyncInputs,
    engine_api: &impl EngineAPI,
    ethereum_api: &impl EthereumAPI,
    pass: u64,
) -> Result<(ExecutionBlock, u64), PassStop> {
    let peers = probe_peer_tips(inputs, pass)
        .await
        .map_err(PassStop::Skip)?;
    let (target_height, target_hash, support) = select_pipeline_target(&peers);
    let gap = target_height
        .as_u64()
        .saturating_sub(current_height.as_u64());

    if let PassDecision::Handoff(reason) = pass_decision(gap, previous_gap, inputs.min_gap) {
        info!(
            %current_height,
            %target_height,
            gap,
            prev_gap = ?previous_gap,
            min_gap = inputs.min_gap,
            pass,
            reason = reason.as_str(),
            "Pipeline sync: this pass will not drive"
        );
        return Err(PassStop::Skip(reason));
    }

    info!(
        %current_height,
        %target_height,
        gap,
        peer_support = support,
        peer_count = peers.len(),
        block_hash = %target_hash,
        pass,
        "🚀 Pipeline sync: driving EL to network tip via forkchoice"
    );

    checkpoint_sync(target_hash, target_height, engine_api, ethereum_api)
        .await
        .map(|block| (block, gap))
        .map_err(|failure| match failure {
            DriveFailure::NotStarted(e) => {
                warn!(
                    %e,
                    pass,
                    "Pipeline sync: the EL did not accept the forkchoice; nothing was started"
                );
                PassStop::Skip(SkipReason::ForkchoiceRejected)
            }
            failure @ DriveFailure::InFlight(_) => PassStop::InFlight(failure.into_report()),
        })
}

/// Attempt EL pipeline sync to the network tip before consensus starts.
///
/// Probes peers for their advertised tip (height + block hash) via the sync
/// actor, corroborates across peers, and — if the local EL is at least
/// `min_gap` blocks behind — drives the EL into Reth's staged pipeline sync with
/// a single forkchoice update, polling until the EL reaches the tip.
///
/// This repeats for up to `max_passes` passes: after each drive it re-probes the
/// (now higher) tip and drives again, shrinking the gap that accrued during the
/// previous pass. It stops once the gap drops below `min_gap` or stops shrinking
/// (see [`pass_decision`]); consensus then starts at the driven tip and CL sync
/// closes whatever remains. With `max_passes == 1` this is exactly the original
/// single-pass behavior.
///
/// The returned `value_id`s are unverified at this layer; agreement across
/// independent peers is the trust signal here, and consensus re-verifies decided
/// values normally once it resumes. (Verifying the commit certificate against the
/// validator set is a follow-up; `PeerValueId` does not currently carry the
/// certificate.)
///
/// Exactly one failure is fatal: [`DriveFailure::InFlight`] — the EL accepted a
/// forkchoice, or the call never returned a status so we cannot tell — because
/// value-sync would hit `EngineNotReady` racing it. Every other miss — no
/// eligible peer, probe timeout, a forkchoice the EL rejected with a status, a
/// gap below `min_gap`, or a gap that stopped shrinking — leaves the EL untouched
/// and yields [`PipelineSyncOutcome::Skipped`], or `Synced` at the tip an earlier
/// pass already reached.
pub(super) async fn try_pipeline_sync(
    local_height: Height,
    inputs: PipelineSyncInputs,
    engine_api: &impl EngineAPI,
    ethereum_api: &impl EthereumAPI,
) -> PipelineSyncOutcome {
    // Validated > 0 when the feature is enabled; clamp defensively so a stray 0
    // still runs one pass rather than none.
    let max_passes = inputs.max_passes.max(1);

    let mut current_height = local_height;
    // Set once any pass drives successfully. Any later non-fatal miss reports
    // `Synced` at this tip; live catch-up closes the remaining gap.
    let mut last_synced: Option<ExecutionBlock> = None;
    // Previous pass's gap, for the "no longer shrinking" floor guard.
    let mut prev_gap: Option<u64> = None;

    for pass in 0..max_passes {
        // Give the peer mesh time to form before the first probe. Later passes
        // skip this fixed overhead because peers are already advertising tips.
        if pass == 0 {
            tokio::time::sleep(INITIAL_PEER_SETTLE).await;
        }

        match run_pipeline_sync_pass(
            current_height,
            prev_gap,
            &inputs,
            engine_api,
            ethereum_api,
            pass,
        )
        .await
        {
            Ok((block, gap)) => {
                current_height = Height::new(block.block_number);
                last_synced = Some(block);
                prev_gap = Some(gap);
            }
            Err(stop) => return stop.into_outcome(last_synced, pass),
        }
    }

    // Any pass that drove nothing returns early, and `max_passes` is at least
    // one. Reaching this point therefore means the final pass synced.
    let synced = last_synced.expect("at least one pipeline sync pass completed");
    PipelineSyncOutcome::Synced(synced)
}

/// Per-pass control decision for the [`try_pipeline_sync`] convergence loop.
#[derive(Debug, PartialEq, Eq)]
enum PassDecision {
    /// Gap is at/above `min_gap` and still shrinking — drive another pass.
    Drive,
    /// Do not send a forkchoice this pass. The reason distinguishes a gap
    /// already below `min_gap` from one that stopped shrinking.
    Handoff(SkipReason),
}

/// Decide whether to run another pipeline-sync pass.
///
/// Drives while the gap is at or above `min_gap` AND strictly smaller than the
/// previous pass's gap. It hands off once the gap drops below `min_gap` (live
/// catch-up can close it) or stops shrinking — the per-pass overhead ×
/// block-production rate imposes a floor below which another pass would add more
/// fresh blocks than it removes.
fn pass_decision(gap: u64, prev_gap: Option<u64>, min_gap: u64) -> PassDecision {
    if gap < min_gap {
        return PassDecision::Handoff(SkipReason::GapBelowMin);
    }
    if let Some(prev) = prev_gap {
        if gap >= prev {
            return PassDecision::Handoff(SkipReason::GapNotShrinking);
        }
    }
    PassDecision::Drive
}

const CHECKPOINT_PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(30);
const CHECKPOINT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Consecutive `EthereumAPI` errors tolerated while polling a drive already
/// underway, so a dropped IPC response cannot discard a staged sync in progress.
/// Each error is one exhausted `ETH_GET_BLOCK_RETRY` budget (six attempts and
/// 1.2s of fibonacci delay), then the 2s poll. The last error does not poll.
/// Twenty fast failures therefore abort after 62s.
const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 20;

fn should_log_checkpoint_progress(
    next_log_at: &mut tokio::time::Instant,
    now: tokio::time::Instant,
) -> bool {
    if now < *next_log_at {
        return false;
    }

    *next_log_at = now
        .checked_add(CHECKPOINT_PROGRESS_LOG_INTERVAL)
        .unwrap_or(now);
    true
}

fn validate_forkchoice_status(
    status: PayloadStatusEnum,
    target_block_hash: BlockHash,
    target_block_height: Height,
) -> eyre::Result<()> {
    match status {
        PayloadStatusEnum::Syncing => {
            info!("🔄 Checkpoint sync: EL acknowledged, polling until complete");
            Ok(())
        }
        PayloadStatusEnum::Valid => {
            // A Valid FCU only confirms that the target header is canonical.
            // Execution may still be behind, so use the same completion path
            // as Syncing.
            info!(
                block_hash = %target_block_hash,
                height = %target_block_height,
                "🔄 Checkpoint sync: EL reports target as valid; verifying execution reached it"
            );
            Ok(())
        }
        status => Err(eyre!("Checkpoint sync: unexpected FCU status: {status}")),
    }
}

/// Tolerate a transient `EthereumAPI` error while a drive is underway, or give
/// up once they stop looking transient.
fn tolerate_poll_error(
    consecutive_errors: &mut u32,
    e: eyre::Report,
    context: &'static str,
) -> eyre::Result<()> {
    *consecutive_errors = consecutive_errors.saturating_add(1);
    if *consecutive_errors >= MAX_CONSECUTIVE_POLL_ERRORS {
        return Err(e.wrap_err(format!(
            "Checkpoint sync: {context} failed {consecutive_errors} times in a row"
        )));
    }
    warn!(%e, attempt = *consecutive_errors, "Checkpoint sync: {context} failed; retrying");
    Ok(())
}

async fn wait_for_target_header(
    ethereum_api: &impl EthereumAPI,
    target_block_hash: BlockHash,
    target_block_height: Height,
    start: tokio::time::Instant,
) -> eyre::Result<ExecutionBlock> {
    let block_number = BlockNumberOrTag::Number(target_block_height.as_u64());
    let mut next_log_at = start;
    let mut consecutive_errors = 0u32;

    loop {
        match ethereum_api.get_block_by_number(block_number).await {
            Ok(Some(block)) => {
                if block.block_hash != target_block_hash {
                    return Err(eyre!(
                        "Checkpoint sync: block hash mismatch at height {target_block_height}: \
                         expected {target_block_hash}, got {}",
                        block.block_hash
                    ));
                }
                return Ok(block);
            }
            Ok(None) => consecutive_errors = 0,
            Err(e) => tolerate_poll_error(&mut consecutive_errors, e, "target header lookup")?,
        }

        if should_log_checkpoint_progress(&mut next_log_at, tokio::time::Instant::now()) {
            info!(
                target_height = %target_block_height,
                elapsed = ?start.elapsed(),
                "🔄 Checkpoint sync: still syncing"
            );
        }
        tokio::time::sleep(CHECKPOINT_POLL_INTERVAL).await;
    }
}

async fn wait_for_execution(
    ethereum_api: &impl EthereumAPI,
    target_block_height: Height,
    start: tokio::time::Instant,
) -> eyre::Result<()> {
    let target = target_block_height.as_u64();
    let mut next_log_at = start;
    let mut consecutive_errors = 0u32;
    // `latest` at the previous progress log, so each line reports movement rather
    // than only position. Zero advance is normal, not a failure signal: reth
    // commits Finish in batches, so `latest` stays put for the whole of a long
    // Execution or MerkleExecute stage.
    let mut last_logged_latest: Option<u64> = None;

    loop {
        // A failed read tells us nothing about the EL's height, so it must not
        // reach the comparison or the progress log — reporting it as `latest = 0`
        // would make the next line's `advanced` the absolute height.
        let latest = match ethereum_api
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await
        {
            Ok(block) => {
                consecutive_errors = 0;
                Some(block.map(|block| block.block_number).unwrap_or(0))
            }
            Err(e) => {
                tolerate_poll_error(&mut consecutive_errors, e, "latest block lookup")?;
                None
            }
        };

        if let Some(latest) = latest {
            if latest >= target {
                return Ok(());
            }

            if should_log_checkpoint_progress(&mut next_log_at, tokio::time::Instant::now()) {
                info!(
                    latest,
                    target,
                    remaining = target.saturating_sub(latest),
                    advanced = latest.saturating_sub(last_logged_latest.unwrap_or(latest)),
                    elapsed = ?start.elapsed(),
                    "🔄 Checkpoint sync: header available, waiting for EL to finish executing"
                );
                last_logged_latest = Some(latest);
            }
        }

        tokio::time::sleep(CHECKPOINT_POLL_INTERVAL).await;
    }
}

/// Trigger EL peer-to-peer sync via `forkchoice_updated`, then poll until complete.
///
/// There is no wall-clock deadline: a progressing drive waits until Reth's Finish
/// stage / `latest` reaches the target. Aborting on elapsed time cannot tell a
/// slow-but-healthy stage (MerkleExecute can take tens of minutes) from a stuck
/// EL, and would not stop the EL anyway. Callers must therefore run this off the
/// app event loop.
///
/// Errors carry the drive phase (see [`DriveFailure`]): a received rejected
/// status is [`DriveFailure::NotStarted`]; a `Syncing`/`Valid` reply, or a call
/// that never returned a status, is [`DriveFailure::InFlight`].
pub(super) async fn checkpoint_sync(
    target_block_hash: arc_consensus_types::BlockHash,
    target_block_height: Height,
    engine_api: impl EngineAPI,
    ethereum_api: impl EthereumAPI,
) -> Result<ExecutionBlock, DriveFailure> {
    info!(block_hash = %target_block_hash, height = %target_block_height, "🔄 Checkpoint sync: targeting block hash");

    let fcu_result = engine_api
        .forkchoice_updated(
            target_block_hash,
            None,
            arc_eth_engine::ENGINE_FORKCHOICE_UPDATED_TIMEOUT,
        )
        .await
        .wrap_err("Checkpoint sync: forkchoice_updated failed")
        // A timeout or dropped IPC does not mean the EL ignored the request: the
        // JSON-RPC is already on the wire, and cancelling our wait does not stop
        // Reth. Treat an unknown status as in-flight so value-sync cannot race it.
        .map_err(DriveFailure::InFlight)?;

    validate_forkchoice_status(
        fcu_result.payload_status.status,
        target_block_hash,
        target_block_height,
    )
    .map_err(DriveFailure::NotStarted)?;

    // Past this point the EL has accepted the forkchoice and may be executing
    // toward the target, so every later failure is `InFlight`.

    let start = tokio::time::Instant::now();

    // Two-phase poll:
    //   1. Wait for reth to expose the target *header* at `Number(target)`.
    //      This trips as soon as the Bodies stage commits.
    //   2. Wait for `eth_getBlockByNumber("latest").number >= target`. That
    //      tag tracks reth's Finish stage (the last stage in staged sync), so
    //      it only advances once Headers → Bodies → SenderRecovery →
    //      Execution → Hashing → ... → Finish have all committed for a block.
    //      This is our strict, monotonic executed-tip signal.
    //
    // A state-touching probe here (eth_call at `target`) is not reliable:
    // reth's historical state provider serves a stale answer for an unexecuted
    // height by walking back to the last available state trie. See reth#23234
    // for the sibling issue on the FCU response path.
    let target_block =
        wait_for_target_header(&ethereum_api, target_block_hash, target_block_height, start)
            .await
            .map_err(DriveFailure::InFlight)?;
    wait_for_execution(&ethereum_api, target_block_height, start)
        .await
        .map_err(DriveFailure::InFlight)?;

    info!(
        height = target_block.block_number,
        block_hash = %target_block.block_hash,
        "🔄 Checkpoint sync: complete"
    );
    Ok(target_block)
}

#[cfg(test)]
mod tests {
    use super::*;

    use arc_consensus_types::B256;
    use arc_eth_engine::mocks::{MockEngineAPI, MockEthereumAPI};
    use mockall::predicate::*;

    #[test]
    fn checkpoint_progress_log_is_throttled_for_30_seconds() {
        let start = tokio::time::Instant::now();
        let mut next_log_at = start;

        assert!(should_log_checkpoint_progress(&mut next_log_at, start));
        assert!(!should_log_checkpoint_progress(
            &mut next_log_at,
            start + Duration::from_secs(29),
        ));
        assert!(should_log_checkpoint_progress(
            &mut next_log_at,
            start + Duration::from_secs(30),
        ));
    }

    // First pass, gap well above min_gap and no prior gap → drive.
    #[test]
    fn pass_decision_drives_when_gap_large_and_no_prior() {
        assert_eq!(pass_decision(1000, None, 256), PassDecision::Drive);
    }

    // Gap below min_gap → hand off as GapBelowMin, even if a prior gap exists.
    #[test]
    fn pass_decision_hands_off_when_below_min_gap() {
        assert_eq!(
            pass_decision(100, None, 256),
            PassDecision::Handoff(SkipReason::GapBelowMin)
        );
        assert_eq!(
            pass_decision(100, Some(500_000), 256),
            PassDecision::Handoff(SkipReason::GapBelowMin)
        );
    }

    // Gap still shrinking and above min_gap → keep driving.
    #[test]
    fn pass_decision_drives_while_gap_shrinks() {
        assert_eq!(pass_decision(2000, Some(500_000), 256), PassDecision::Drive);
    }

    // Gap no longer shrinking (floor reached) → hand off as GapNotShrinking.
    #[test]
    fn pass_decision_hands_off_when_gap_stops_shrinking() {
        assert_eq!(
            pass_decision(2000, Some(2000), 256),
            PassDecision::Handoff(SkipReason::GapNotShrinking)
        );
        assert_eq!(
            pass_decision(2500, Some(2000), 256),
            PassDecision::Handoff(SkipReason::GapNotShrinking)
        );
    }

    // Test: checkpoint_sync returns once target block matches the target hash
    #[tokio::test(start_paused = true)]
    async fn test_checkpoint_sync_polls_until_match() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let check_point_block_hash = B256::repeat_byte(0xBB);
        let check_point_block = ExecutionBlock {
            block_hash: check_point_block_hash,
            block_number: 50,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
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
        let mut poll_count = 0u32;
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(50)))
            .returning(move |_| {
                poll_count += 1;
                if poll_count < 3 {
                    // First two polls: block not yet available at target height
                    Ok(None)
                } else {
                    // Third poll: matches target
                    Ok(Some(check_point_block))
                }
            });
        // Once the header is available, completion is gated on the EL's
        // executed tip (`latest`) reaching the target. Return the target
        // block immediately so the gate passes on the first pass.
        let latest_block = check_point_block;
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| Ok(Some(latest_block)));

        let result = checkpoint_sync(
            check_point_block_hash,
            target_height,
            &engine_api,
            &ethereum_api,
        )
        .await;

        let block = result.unwrap();
        assert_eq!(block.block_hash, check_point_block_hash);
        assert_eq!(block.block_number, 50);
    }

    // Test: once the target header is available, checkpoint_sync waits for the EL
    // to actually execute to it before returning. Reth commits the header/body
    // stages before execution, so the block can be queryable while its state is
    // not — returning early crashes consensus with "state not available". The
    // `latest`-tag probe stands in for the Finish stage: it reports a lagging
    // number until Execution → Hashing → ... → Finish have all committed.
    #[tokio::test(start_paused = true)]
    async fn test_checkpoint_sync_waits_for_execution() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let check_point_block_hash = B256::repeat_byte(0xBB);
        let check_point_block = ExecutionBlock {
            block_hash: check_point_block_hash,
            block_number: 50,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };
        // A stale `latest` returned before the Finish stage catches up.
        let stale_latest = ExecutionBlock {
            block_hash: B256::repeat_byte(0x11),
            block_number: 40,
            parent_hash: B256::repeat_byte(0x10),
            timestamp: 4500,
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
        // Header is available on the first poll.
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(50)))
            .returning(move |_| Ok(Some(check_point_block)));

        // But execution lags: `latest` reports a stale height twice, then
        // catches up to the target.
        let mut latest_count = 0u32;
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| {
                latest_count += 1;
                if latest_count < 3 {
                    Ok(Some(stale_latest))
                } else {
                    Ok(Some(check_point_block))
                }
            });

        let result = checkpoint_sync(
            check_point_block_hash,
            target_height,
            &engine_api,
            &ethereum_api,
        )
        .await;

        let block = result.unwrap();
        assert_eq!(block.block_hash, check_point_block_hash);
        assert_eq!(block.block_number, 50);
    }

    // A progressing drive must not abort just because wall-clock time exceeds the
    // old 1-hour DEFAULT_CHECKPOINT_TIMEOUT. MerkleExecute is `wait_for_execution`,
    // so this holds `latest` behind the target for more than an hour.
    #[tokio::test(start_paused = true)]
    async fn test_checkpoint_sync_completes_after_more_than_one_hour() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let check_point_block_hash = B256::repeat_byte(0xBB);
        let check_point_block = ExecutionBlock {
            block_hash: check_point_block_hash,
            block_number: 50,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };
        let stale_latest = ExecutionBlock {
            block_hash: B256::repeat_byte(0x11),
            block_number: 40,
            parent_hash: B256::repeat_byte(0x10),
            timestamp: 4500,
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
        // Header is already available (Bodies committed); execution is the stall.
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(50)))
            .returning(move |_| Ok(Some(check_point_block)));

        let execution_available_after = Duration::from_secs(3600) + Duration::from_secs(60);
        let start = tokio::time::Instant::now();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| {
                if start.elapsed() < execution_available_after {
                    Ok(Some(stale_latest))
                } else {
                    Ok(Some(check_point_block))
                }
            });

        // Paused time auto-advances when the runtime goes idle, so the ~1800 poll
        // sleeps fast-forward on their own.
        let block = checkpoint_sync(
            check_point_block_hash,
            target_height,
            &engine_api,
            &ethereum_api,
        )
        .await
        .expect("a progressing drive must not abort on elapsed time");

        assert!(
            start.elapsed() >= execution_available_after,
            "the drive must wait for Finish, not return while latest is behind"
        );
        assert_eq!(block.block_hash, check_point_block_hash);
        assert_eq!(block.block_number, 50);
    }

    // Test: checkpoint_sync fails on unexpected FCU status
    #[tokio::test]
    async fn test_checkpoint_sync_unexpected_fcu_status() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_hash = B256::repeat_byte(0xDD);
        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(|_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Invalid {
                        validation_error: "block not found".to_string(),
                    },
                    None,
                )))
            });

        let ethereum_api = MockEthereumAPI::new();

        let result =
            checkpoint_sync(target_hash, Height::new(100), &engine_api, &ethereum_api).await;

        // A rejected status means the EL started nothing, so the drive is recoverable.
        let failure = result.expect_err("an unexpected FCU status must fail the drive");
        assert!(failure
            .cause()
            .to_string()
            .contains("unexpected FCU status"));
        assert!(matches!(failure, DriveFailure::NotStarted(_)));
    }

    // A transport error (timeout, dropped IPC) is not proof the EL ignored the
    // request: the JSON-RPC is already on the wire. Classify as in-flight so
    // pipeline sync cannot skip into value-sync while staged sync starts.
    #[tokio::test]
    async fn test_checkpoint_sync_fcu_rpc_error_is_in_flight() {
        let target_hash = B256::repeat_byte(0xDD);
        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(|_, _, _| Err(eyre!("forkchoice_updated timed out")));

        let ethereum_api = MockEthereumAPI::new();

        let result =
            checkpoint_sync(target_hash, Height::new(100), &engine_api, &ethereum_api).await;

        let failure = result.expect_err("an FCU call with no status must fail the drive");
        assert!(failure
            .cause()
            .to_string()
            .contains("forkchoice_updated failed"));
        assert!(matches!(failure, DriveFailure::InFlight(_)));
        assert!(format!("{:#}", failure.into_report()).contains("delete the EL and CL datadirs"));
    }

    // Test: checkpoint_sync fails when block at target height has a different hash
    #[tokio::test]
    async fn test_checkpoint_sync_block_hash_mismatch() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_hash = B256::repeat_byte(0xAA);
        let wrong_hash = B256::repeat_byte(0xFF);
        let target_height = Height::new(50);

        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(|_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Syncing,
                    None,
                )))
            });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(target_height.as_u64())))
            .returning(move |_| {
                Ok(Some(ExecutionBlock {
                    block_hash: wrong_hash,
                    block_number: target_height.as_u64(),
                    parent_hash: B256::ZERO,
                    timestamp: 1000,
                }))
            });

        let result = checkpoint_sync(target_hash, target_height, &engine_api, &ethereum_api).await;

        // The EL took the forkchoice before serving a different hash, so value-sync
        // must not be allowed to race it.
        let failure = result.expect_err("a hash mismatch must fail the drive");
        assert!(failure.cause().to_string().contains("block hash mismatch"));
        assert!(matches!(failure, DriveFailure::InFlight(_)));
    }

    // On a Valid FCU, checkpoint_sync still queries the block via the
    // Number(N) form and returns the target block — but *only* after the
    // Finish-stage gate (`latest`.number >= target) passes. Valid signals
    // only that the header is canonical (reth#23234), not that execution
    // reached it.
    #[tokio::test]
    async fn test_checkpoint_sync_valid_status_uses_hex_block_number() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let target_hash = B256::repeat_byte(0xAB);
        let target_block = ExecutionBlock {
            block_hash: target_hash,
            block_number: target_height.as_u64(),
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };

        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(move |_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Valid,
                    None,
                )))
            });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(50)))
            .return_once(move |_| Ok(Some(target_block)));

        // Even on a Valid FCU, checkpoint_sync must still confirm the EL
        // has finished executing to the target via the `latest`-tag probe.
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .times(1)
            .returning(move |_| Ok(Some(target_block)));

        let result = checkpoint_sync(target_hash, target_height, &engine_api, &ethereum_api).await;

        let block = result.unwrap();
        assert_eq!(block.block_hash, target_hash);
        assert_eq!(block.block_number, target_height.as_u64());
    }

    // On a Valid FCU where reth reports the target header as canonical
    // but the Execution stage still lags (reth#23234), checkpoint_sync must
    // wait for the Finish stage to reach the target and not return early on
    // Valid alone. `latest` reports a stale height twice, then catches up.
    #[tokio::test(start_paused = true)]
    async fn test_checkpoint_sync_valid_status_waits_for_execution() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let target_hash = B256::repeat_byte(0xAB);
        let target_block = ExecutionBlock {
            block_hash: target_hash,
            block_number: target_height.as_u64(),
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };
        let stale_latest = ExecutionBlock {
            block_hash: B256::repeat_byte(0x11),
            block_number: 40,
            parent_hash: B256::repeat_byte(0x10),
            timestamp: 4500,
        };

        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(move |_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Valid,
                    None,
                )))
            });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(50)))
            .returning(move |_| Ok(Some(target_block)));
        let mut latest_count = 0u32;
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| {
                latest_count += 1;
                if latest_count < 3 {
                    Ok(Some(stale_latest))
                } else {
                    Ok(Some(target_block))
                }
            });

        let result = checkpoint_sync(target_hash, target_height, &engine_api, &ethereum_api).await;

        let block = result.unwrap();
        assert_eq!(block.block_hash, target_hash);
        assert_eq!(block.block_number, target_height.as_u64());
    }

    /// Stand-in for the sync actor: answers each `ProbePeerTips` with the next
    /// scripted set of peer tips, then answers empty (which the probe reports as
    /// `NoPeerTip` once its window elapses).
    fn spawn_fake_sync_actor(
        tips_per_pass: Vec<Vec<(u64, B256)>>,
    ) -> mpsc::Sender<SyncRequest<ArcContext>> {
        use malachitebft_peer::PeerId;

        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut passes = tips_per_pass.into_iter();
            while let Some(SyncRequest::ProbePeerTips { reply }) = rx.recv().await {
                let tips = passes
                    .next()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(height, hash)| PeerTip {
                        peer: PeerId::random(),
                        height: Height::new(height),
                        value_id: arc_consensus_types::ValueId::new(hash),
                    })
                    .collect();
                let _ = reply.send(tips);
            }
        });
        tx
    }

    fn pipeline_inputs(
        sync_requests: mpsc::Sender<SyncRequest<ArcContext>>,
        max_passes: u64,
    ) -> PipelineSyncInputs {
        PipelineSyncInputs {
            sync_requests,
            min_gap: 100,
            peer_probe_timeout: Duration::from_secs(5),
            max_passes,
        }
    }

    // Pass 0 drives the EL 1000 blocks, then pass 1 finds no peer. Nothing was
    // sent on pass 1, so the tip from pass 0 stands.
    #[tokio::test(start_paused = true)]
    async fn later_probe_miss_keeps_the_tip_from_an_earlier_pass() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let tip_hash = B256::repeat_byte(0xB1);
        let tip = ExecutionBlock {
            block_hash: tip_hash,
            block_number: 1000,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };

        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .times(1)
            .returning(move |_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Syncing,
                    None,
                )))
            });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .returning(move |_| Ok(Some(tip)));

        // Pass 0 sees a tip at 1000; pass 1 gets no peers at all.
        let sync_requests = spawn_fake_sync_actor(vec![vec![(1000, tip_hash)]]);

        let outcome = try_pipeline_sync(
            Height::new(0),
            pipeline_inputs(sync_requests, 2),
            &&engine_api,
            &&ethereum_api,
        )
        .await;

        match outcome {
            PipelineSyncOutcome::Synced(block) => assert_eq!(block.block_number, 1000),
            _ => panic!("a probe miss after a successful drive must keep the driven tip"),
        }
    }

    // Pass 0 drives 1000 blocks; pass 1 sees a tip 1000 ahead of that (gap ==
    // prev_gap), so the floor guard hands off without a second forkchoice.
    #[tokio::test(start_paused = true)]
    async fn later_pass_keeps_tip_when_gap_stops_shrinking() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let first_tip_hash = B256::repeat_byte(0xB1);
        let second_tip_hash = B256::repeat_byte(0xB2);
        let first_tip = ExecutionBlock {
            block_hash: first_tip_hash,
            block_number: 1000,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };

        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .times(1)
            .returning(move |_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Syncing,
                    None,
                )))
            });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .returning(move |_| Ok(Some(first_tip)));

        let sync_requests = spawn_fake_sync_actor(vec![
            vec![(1000, first_tip_hash)],
            vec![(2000, second_tip_hash)],
        ]);

        let outcome = try_pipeline_sync(
            Height::new(0),
            pipeline_inputs(sync_requests, 2),
            &&engine_api,
            &&ethereum_api,
        )
        .await;

        match outcome {
            PipelineSyncOutcome::Synced(block) => assert_eq!(block.block_number, 1000),
            _ => panic!(
                "a gap that stopped shrinking must keep the driven tip and not send a second FCU"
            ),
        }
    }

    // An FCU call that never returns a status is not a skip: the EL may already
    // have accepted the request, so value-sync must not start.
    #[tokio::test(start_paused = true)]
    async fn fcu_rpc_error_is_fatal_not_skipped() {
        let tip_hash = B256::repeat_byte(0xB1);
        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(|_, _, _| Err(eyre!("forkchoice_updated timed out")));

        let ethereum_api = MockEthereumAPI::new();
        let sync_requests = spawn_fake_sync_actor(vec![vec![(1000, tip_hash)]]);

        let outcome = try_pipeline_sync(
            Height::new(0),
            pipeline_inputs(sync_requests, 1),
            &&engine_api,
            &&ethereum_api,
        )
        .await;

        match outcome {
            PipelineSyncOutcome::Failed(e) => {
                assert!(format!("{e:#}").contains("delete the EL and CL datadirs"));
            }
            _ => panic!("an FCU call that never returned a status must be fatal"),
        }
    }

    // A received Invalid status means the EL started nothing, so this is a skip.
    #[tokio::test(start_paused = true)]
    async fn drive_rejected_status_is_skipped_not_fatal() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let tip_hash = B256::repeat_byte(0xB1);
        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .return_once(|_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Invalid {
                        validation_error: "block not found".to_string(),
                    },
                    None,
                )))
            });

        let ethereum_api = MockEthereumAPI::new();
        let sync_requests = spawn_fake_sync_actor(vec![vec![(1000, tip_hash)]]);

        let outcome = try_pipeline_sync(
            Height::new(0),
            pipeline_inputs(sync_requests, 1),
            &&engine_api,
            &&ethereum_api,
        )
        .await;

        assert!(matches!(
            outcome,
            PipelineSyncOutcome::Skipped(SkipReason::ForkchoiceRejected)
        ));
    }

    // Pass 0 drives; pass 1's forkchoice is rejected. Nothing started on pass 1,
    // so the tip from pass 0 stands.
    #[tokio::test(start_paused = true)]
    async fn drive_rejected_after_earlier_drive_keeps_synced_tip() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let first_tip_hash = B256::repeat_byte(0xB1);
        let second_tip_hash = B256::repeat_byte(0xB2);
        let first_tip = ExecutionBlock {
            block_hash: first_tip_hash,
            block_number: 1000,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };

        let mut fcu_calls = 0;
        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .times(2)
            .returning(move |_, _, _| {
                fcu_calls += 1;
                if fcu_calls == 1 {
                    Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                        PayloadStatusEnum::Syncing,
                        None,
                    )))
                } else {
                    Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                        PayloadStatusEnum::Invalid {
                            validation_error: "block not found".to_string(),
                        },
                        None,
                    )))
                }
            });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .returning(move |_| Ok(Some(first_tip)));

        // Pass 1 tip must still shrink (gap 800 < prev 1000) so a second FCU is sent.
        let sync_requests = spawn_fake_sync_actor(vec![
            vec![(1000, first_tip_hash)],
            vec![(1800, second_tip_hash)],
        ]);

        let outcome = try_pipeline_sync(
            Height::new(0),
            pipeline_inputs(sync_requests, 2),
            &&engine_api,
            &&ethereum_api,
        )
        .await;

        match outcome {
            PipelineSyncOutcome::Synced(block) => assert_eq!(block.block_number, 1000),
            _ => panic!("a forkchoice the EL never accepted must not undo an earlier drive"),
        }
    }

    // Same shape, but pass 1's forkchoice is accepted and then the poll fails: the
    // EL is moving toward a target we never reached, so this is fatal regardless.
    #[tokio::test(start_paused = true)]
    async fn later_in_flight_drive_failure_is_fatal_despite_an_earlier_pass() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let first_tip_hash = B256::repeat_byte(0xB1);
        let second_tip_hash = B256::repeat_byte(0xB2);
        let first_tip = ExecutionBlock {
            block_hash: first_tip_hash,
            block_number: 1000,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
        };

        let mut engine_api = MockEngineAPI::new();
        engine_api
            .expect_forkchoice_updated()
            .times(2)
            .returning(move |_, _, _| {
                Ok(ForkchoiceUpdated::new(PayloadStatus::new(
                    PayloadStatusEnum::Syncing,
                    None,
                )))
            });

        // Pass 0's target resolves; pass 1's target height never does, and the
        // EL stops answering, so the poll gives up as `InFlight`.
        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(1000)))
            .returning(move |_| Ok(Some(first_tip)));
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| Ok(Some(first_tip)));
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(1500)))
            .returning(move |_| Err(eyre!("EL stopped answering mid-drive")));

        let sync_requests = spawn_fake_sync_actor(vec![
            vec![(1000, first_tip_hash)],
            vec![(1500, second_tip_hash)],
        ]);

        let outcome = try_pipeline_sync(
            Height::new(0),
            pipeline_inputs(sync_requests, 2),
            &&engine_api,
            &&ethereum_api,
        )
        .await;

        match outcome {
            PipelineSyncOutcome::Failed(e) => {
                assert!(format!("{e:#}").contains("delete the EL and CL datadirs"));
            }
            _ => panic!("a drive the EL accepted must be fatal once it fails"),
        }
    }

    // A dropped IPC response must not discard a staged sync already underway.
    #[tokio::test(start_paused = true)]
    async fn transient_poll_errors_are_retried() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let target_hash = B256::repeat_byte(0xBB);
        let target_block = ExecutionBlock {
            block_hash: target_hash,
            block_number: 50,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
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

        let mut header_calls = 0;
        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(50)))
            .returning(move |_| {
                header_calls += 1;
                if header_calls <= 3 {
                    Err(eyre!("IPC request failed"))
                } else {
                    Ok(Some(target_block))
                }
            });
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| Ok(Some(target_block)));

        let block = checkpoint_sync(target_hash, target_height, &engine_api, &ethereum_api)
            .await
            .expect("a few dropped responses must not fail a drive in progress");
        assert_eq!(block.block_number, 50);
    }

    // Same tolerance on the execution-wait phase: a failed `latest` read is not a
    // height of 0, so it neither ends the wait nor pollutes the progress log.
    #[tokio::test(start_paused = true)]
    async fn transient_latest_errors_are_retried() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let target_hash = B256::repeat_byte(0xBB);
        let target_block = ExecutionBlock {
            block_hash: target_hash,
            block_number: 50,
            parent_hash: B256::repeat_byte(0x31),
            timestamp: 5000,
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

        let mut latest_calls = 0;
        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Number(50)))
            .returning(move |_| Ok(Some(target_block)));
        ethereum_api
            .expect_get_block_by_number()
            .with(eq(BlockNumberOrTag::Latest))
            .returning(move |_| {
                latest_calls += 1;
                if latest_calls <= 3 {
                    Err(eyre!("IPC request failed"))
                } else {
                    Ok(Some(target_block))
                }
            });

        let block = checkpoint_sync(target_hash, target_height, &engine_api, &ethereum_api)
            .await
            .expect("a few dropped responses must not fail a drive in progress");
        assert_eq!(block.block_number, 50);
    }

    // A genuinely unreachable EL still surfaces, and as `InFlight` because the
    // forkchoice was already accepted.
    #[tokio::test(start_paused = true)]
    async fn persistent_poll_errors_give_up_as_in_flight() {
        use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

        let target_height = Height::new(50);
        let target_hash = B256::repeat_byte(0xBB);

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
            .returning(move |_| Err(eyre!("EL is down")));

        let failure = checkpoint_sync(target_hash, target_height, &engine_api, &ethereum_api)
            .await
            .expect_err("an EL that never answers must fail the drive");
        assert!(matches!(failure, DriveFailure::InFlight(_)));
        assert!(format!("{:#}", failure.into_report()).contains("times in a row"));
    }

    // Handshake crash-recovery uses this report via `?`. Restarting without a
    // snapshot restore would retry the same missing payloads and loop.
    #[test]
    fn not_started_report_asks_for_a_snapshot_restore() {
        let msg = format!(
            "{:#}",
            DriveFailure::NotStarted(eyre!("rejected")).into_report()
        );
        assert!(msg.contains("did not accept the forkchoice"));
        assert!(msg.contains("delete the EL and CL datadirs"));
    }
}

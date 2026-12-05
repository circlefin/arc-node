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

use backon::{BackoffBuilder, ConstantBuilder, Retryable};
use tracing::{debug, error, warn};

use malachitebft_app_channel::app::types::core::Validity;

use alloy_rpc_types_engine::PayloadStatusEnum;

use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::{Address, BlockHash, Height, Round};
use arc_eth_engine::deadline::EngineDeadline;
use arc_eth_engine::engine::Engine;
use arc_eth_engine::errors::EngineApiRpcError;
use arc_eth_engine::json_structures::ExecutionBlock;

use crate::block::ConsensusBlock;
use crate::metrics::app::{AppMetrics, InvalidPayloadSource};
use crate::schedule::{self, BlockSchedule, StampOutcome};
use crate::store::repositories::InvalidPayloadsRepository;
use crate::utils::sync_state::SyncState;
use arc_consensus_db::invalid_payloads::InvalidPayload;

pub async fn generate_payload_with_retry(
    previous_block: &ExecutionBlock,
    fee_recipient: &Address,
    generator: &impl PayloadGenerator,
    metrics: &AppMetrics,
    schedule: Option<BlockSchedule>,
    sync_state: SyncState,
) -> eyre::Result<ArcPayload> {
    const MAX_RETRIES: usize = 5;
    const RETRY_POLICY: ConstantBuilder = ConstantBuilder::new()
        .with_delay(Duration::from_millis(100))
        .with_max_times(MAX_RETRIES);

    // Derive the timestamp from the parent, not this node's clock; without a schedule this is a
    // plain non-decreasing `max(parent, now)`. Computed once: a retry re-forks the same parent,
    // so the stamp — and its log — must not change between attempts.
    let now_millis = Engine::timestamp_now_millis();
    let (timestamp, outcome) = schedule::next_timestamp(
        schedule,
        previous_block.timestamp,
        previous_block.block_number,
        now_millis,
    );
    log_stamp(
        schedule,
        outcome,
        sync_state,
        previous_block,
        now_millis,
        timestamp,
    );

    let call_once = || async {
        let _guard = metrics.start_engine_api_timer("generate_block");

        generator
            .generate_block(previous_block, timestamp, fee_recipient)
            .await
    };

    let mut attempt_num = 0usize;

    call_once
        .retry(RETRY_POLICY.build())
        .sleep(tokio::time::sleep) // give reth time to breathe
        .notify(|_e, dur| {
            // Bounded by MAX_RETRIES (5)
            #[allow(clippy::arithmetic_side_effects)]
            {
                attempt_num += 1;
            }
            let attempts_left = MAX_RETRIES.saturating_sub(attempt_num);
            error!(
                attempt = attempt_num,
                attempts_left,
                delay_ms = dur.as_millis(),
                "getPayload returned UnknownPayload (payload job dropped, or its build \
                 failed); retrying off the same previous block"
            );
        })
        .when(|e| {
            EngineApiRpcError::try_from(e)
                .map(|err| err.is_unknown_payload())
                .unwrap_or(false)
        })
        .await
}

/// Logs how the proposer stamped one proposal attempt.
///
/// This lives outside the pure schedule module because the log level depends on the node's sync
/// state: a hold (a parent ahead of this node's clock) and an in-sync re-anchor warn; a normal
/// stamp and a catching-up re-anchor debug.
fn log_stamp(
    schedule: Option<BlockSchedule>,
    outcome: StampOutcome,
    sync_state: SyncState,
    parent: &ExecutionBlock,
    now_millis: u64,
    timestamp_seconds: u64,
) {
    let parent_height = parent.block_number;
    let parent_slot_millis = schedule.map(|s| s.instant_millis(parent.timestamp, parent_height));
    match (outcome, parent_slot_millis) {
        (StampOutcome::Normal, Some(parent_slot_millis)) => debug!(
            parent_height,
            parent_slot_millis,
            now_millis,
            timestamp_seconds,
            "Block stamp: normal, one target interval after the parent slot",
        ),
        (StampOutcome::Normal, None) => debug!(
            parent_height,
            now_millis, timestamp_seconds, "Block stamp: no schedule, using wall clock",
        ),
        (StampOutcome::Hold, Some(parent_slot_millis)) => warn!(
            parent_height,
            parent_slot_millis,
            now_millis,
            timestamp_seconds,
            ahead_millis = parent_slot_millis.saturating_sub(now_millis),
            "Block stamp: re-using parent timestamp as it is ahead of the wall clock",
        ),
        (StampOutcome::Hold, None) => warn!(
            parent_timestamp = parent.timestamp,
            now_seconds = now_millis.saturating_div(1_000),
            skew_seconds = parent
                .timestamp
                .saturating_sub(now_millis.saturating_div(1_000)),
            "Block stamp: clock skew detected, parent timestamp is ahead of the wall clock",
        ),
        // Re-anchor is only reachable on the scheduled path, so the slot is always present.
        // `timestamp_seconds` is logged because `reanchor()` rounds to the nearest second, so the
        // stamp is not derivable from `parent_slot_millis`/`now_millis` like the others.
        (StampOutcome::Reanchor, Some(parent_slot_millis)) => {
            let target_millis = schedule.map_or(0, BlockSchedule::target_millis);
            // How far past its own due instant (one interval past the parent slot) the height ran.
            let behind_millis = now_millis
                .saturating_sub(parent_slot_millis)
                .saturating_sub(target_millis);
            if reanchor_is_alarming(sync_state) {
                warn!(
                    parent_height,
                    parent_slot_millis,
                    now_millis,
                    behind_millis,
                    timestamp_seconds,
                    "Block stamp: over an interval behind, re-anchoring to the wall clock",
                );
            } else {
                debug!(
                    parent_height,
                    parent_slot_millis,
                    now_millis,
                    behind_millis,
                    timestamp_seconds,
                    "Block stamp: re-anchoring to the wall clock while catching up",
                );
            }
        }
        // Re-anchor only happens on the scheduled path, so the slot is always present.
        (StampOutcome::Reanchor, None) => {
            debug_assert!(
                false,
                "re-anchor requires a schedule, so parent_slot is always Some"
            );
        }
    }
}

/// Whether a re-anchor warrants a warning: only when the node is in sync.
fn reanchor_is_alarming(sync_state: SyncState) -> bool {
    sync_state == SyncState::InSync
}

/// Introduced to improve testability of `generate_payload_with_retry`
#[cfg_attr(test, mockall::automock)]
pub trait PayloadGenerator: Send + Sync {
    async fn generate_block(
        &self,
        parent: &ExecutionBlock,
        timestamp: u64,
        fee_recipient: &Address,
    ) -> eyre::Result<ArcPayload>;
}

pub struct EnginePayloadGenerator<'a> {
    pub engine: &'a Engine,
    /// Consensus budget for the proposer's build sequence; extends the
    /// engine's per-call timeout floors when set.
    pub deadline: Option<EngineDeadline>,
    /// The consensus proposer's address; the payload builder stamps it into the V1 header's
    /// `proposer`.
    pub proposer: Address,
}

impl<'a> PayloadGenerator for EnginePayloadGenerator<'a> {
    async fn generate_block(
        &self,
        parent: &ExecutionBlock,
        timestamp: u64,
        fee_recipient: &Address,
    ) -> eyre::Result<ArcPayload> {
        self.engine
            .generate_block(
                parent,
                timestamp,
                fee_recipient,
                self.proposer,
                self.deadline,
            )
            .await
    }
}

/// Abstraction over execution payload validation.
///
/// This trait exists so that handler code can validate payloads
/// without depending on the concrete [`Engine`] type, making it
/// possible to substitute a mock in unit tests.
#[cfg_attr(test, mockall::automock)]
pub trait PayloadValidator {
    /// Validates an execution payload via the engine.
    async fn validate_payload(&self, payload: &ArcPayload)
        -> eyre::Result<PayloadValidationResult>;
}

impl<T> PayloadValidator for &T
where
    T: PayloadValidator + ?Sized,
{
    async fn validate_payload(
        &self,
        payload: &ArcPayload,
    ) -> eyre::Result<PayloadValidationResult> {
        (*self).validate_payload(payload).await
    }
}

/// [`PayloadValidator`] backed by a real [`Engine`] instance.
///
/// Delegates to the module-private [`validate_payload`] function,
/// which sends the payload to the execution client via
/// `engine.newPayload` and interprets the response.
pub struct EnginePayloadValidator<'a> {
    engine: &'a Engine,
    metrics: &'a AppMetrics,
    deadline: Option<EngineDeadline>,
}

impl<'a> EnginePayloadValidator<'a> {
    pub fn new(engine: &'a Engine, metrics: &'a AppMetrics) -> Self {
        Self {
            engine,
            metrics,
            deadline: None,
        }
    }

    /// Validator for the proposer's self-validation path: the consensus
    /// budget extends the engine's per-call timeout floor.
    pub fn new_with_deadline(
        engine: &'a Engine,
        metrics: &'a AppMetrics,
        deadline: EngineDeadline,
    ) -> Self {
        Self {
            engine,
            metrics,
            deadline: Some(deadline),
        }
    }
}

impl PayloadValidator for EnginePayloadValidator<'_> {
    async fn validate_payload(
        &self,
        payload: &ArcPayload,
    ) -> eyre::Result<PayloadValidationResult> {
        validate_payload(self.engine, payload, self.metrics, self.deadline).await
    }
}

/// Result of validating an execution payload via the engine.
///
/// Carries the engine's verdict so that callers can act on it (e.g. store the
/// rejection reason) without losing the detail across the call boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadValidationResult {
    /// The engine accepted the payload.
    Valid,
    /// The engine rejected the payload for the given reason.
    Invalid { reason: String },
}

impl std::fmt::Display for PayloadValidationResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Valid => write!(f, "Valid"),
            Self::Invalid { reason } => {
                write!(f, "Invalid: {reason}")
            }
        }
    }
}

/// The engine returned a status that yields no validity verdict — `SYNCING` or
/// `ACCEPTED`. In steady state ARC keeps the CL and EL in lockstep, so this is
/// unexpected; the one case where it is expected is the brief transition right
/// after EL pipeline sync, when the EL has not yet switched from staged backfill
/// to live sync. Returned as a typed error so callers can recognize it (e.g. via
/// [`eyre::Report::chain`]) and downgrade the log for that expected case.
#[derive(Debug, thiserror::Error)]
#[error("engine not ready (status {status}) for block {block_hash} at height {height}")]
pub struct EngineNotReady {
    /// Debug rendering of the engine `PayloadStatusEnum` (e.g. `Syncing`).
    pub status: String,
    /// Hash of the payload that triggered the status.
    pub block_hash: arc_consensus_types::BlockHash,
    /// Block height of the payload.
    pub height: u64,
}

/// Validates an execution payload by sending it to the engine via `newPayload`.
///
/// # Return values
///
/// - `Ok(Valid)`: the engine accepted the payload.
/// - `Ok(Invalid { reason })`: the engine rejected the payload, either via its
///   status response (`INVALID`) or via a non-internal JSON-RPC error.
/// - `Err(..)`: no verdict was obtained — the engine replied with an unexpected
///   status (`SYNCING` or `ACCEPTED`, logged as a warning), returned a JSON-RPC
///   internal error, or an unrelated internal error occurred in the call stack.
async fn validate_payload(
    engine: &Engine,
    execution_payload: &ArcPayload,
    metrics: &AppMetrics,
    deadline: Option<EngineDeadline>,
) -> eyre::Result<PayloadValidationResult> {
    let block_hash = execution_payload.block_hash();

    // EIP-4844 blobs are not supported and not needed for our use case.
    //
    // Rationale:
    // - Blobs are not required for private or public testnet deployments.
    //   Integration teams don't use them; blobs are typically used by L2s.
    // - Proper blob support requires propagating the actual blob data via
    //   consensus layer gossip mechanisms, which our current malachite-app
    //   implementation does not handle.
    // - Managing blob hashes alone without blob propagation is insufficient
    //   and would be an incomplete implementation.
    // - If blob support becomes necessary in the future, it will require
    //   a complete design including blob propagation mechanisms.
    let versioned_hashes = Vec::new();
    let _guard = metrics.start_engine_api_timer("notify_new_block");

    match engine
        .notify_new_block(execution_payload, versioned_hashes, deadline)
        .await
    {
        Ok(status) => match status.status {
            PayloadStatusEnum::Valid => Ok(PayloadValidationResult::Valid),
            PayloadStatusEnum::Invalid { validation_error } => {
                Ok(PayloadValidationResult::Invalid {
                    reason: validation_error,
                })
            }
            // The remaining cases are SYNCING and ACCEPTED:
            // - SYNCING: we don't expect this in ARC because the CL and EL are kept
            //   in sync. As a result, the EL should always have the information it
            //   needs to validate a payload.
            // - ACCEPTED: we don't expect to have side chains in ARC, so this status
            //   should never be returned.
            _ => {
                let height = execution_payload.execution_block_number();
                warn!(
                    %block_hash,
                    %height,
                    "Unexpected payload status: {status:?}",
                );
                Err(eyre::Report::new(EngineNotReady {
                    status: format!("{:?}", status.status),
                    block_hash,
                    height,
                }))
            }
        },
        Err(e) => {
            if let Ok(engine_api_error) = EngineApiRpcError::try_from(&e) {
                if !engine_api_error.is_internal_error() {
                    error!(
                        %block_hash,
                        "Invalid payload: {engine_api_error}",
                    );
                    return Ok(PayloadValidationResult::Invalid {
                        reason: engine_api_error.to_string(),
                    });
                }
            }

            // Internal failures provide no deterministic payload verdict.
            let msg = format!(
                "call to EngineAPI::new_payload failed when validating block: {block_hash}",
            );
            Err(e.wrap_err(msg))
        }
    }
}

/// Where the bytes under validation came from.
///
/// This is not stored. It only decides whether a rejection is written as an
/// [`InvalidPayload`]. [`Self::UnverifiedSync`] never is: those bytes are
/// unsigned, and the forensic row would name the certificate proposer as their
/// author.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadOrigin {
    /// A proposal signature covers the block, or the stored row still has one.
    Signed,
    /// This node built the block. Validation runs before that block is signed.
    SelfBuilt,
    /// Value-sync bytes. The proposer is the certificate's, not a signer of these bytes.
    UnverifiedSync,
}

impl PayloadOrigin {
    /// Whether the named proposer is the author of these bytes.
    ///
    /// [`Self::SelfBuilt`] counts: this node produced the block, before it is
    /// signed. [`Self::UnverifiedSync`] does not: the certificate proposer did
    /// not sign the bytes.
    pub(crate) const fn is_attributable(self) -> bool {
        !matches!(self, Self::UnverifiedSync)
    }
}

/// Validates a consensus block's payload and, when `payload_origin` allows it, stores
/// a forensic record if the engine rejects it.
///
/// This is the higher-level entry point for callers that have a
/// [`ConsensusBlock`] and an [`InvalidPayloadsRepository`]. It delegates
/// to [`PayloadValidator::validate_payload`] for the actual engine call
/// and then, for [`PayloadOrigin::Signed`] and
/// [`PayloadOrigin::SelfBuilt`], persists an [`InvalidPayload`] record
/// if the verdict is `Invalid`. [`PayloadOrigin::UnverifiedSync`] never
/// writes that record.
///
/// # Return contract
///
/// - `Ok(Validity::Valid)`: the engine accepted the payload.
/// - `Ok(Validity::Invalid)`: the engine rejected the payload. When the proposer
///   is attributable, persisting the [`InvalidPayload`] is **best-effort**: a
///   failure to append is logged at `error` but does not change the verdict
///   returned to the caller. The engine's verdict is authoritative and must
///   reach the consensus layer so the corresponding undecided block is marked
///   `Invalid` rather than left with a placeholder `Valid`.
/// - `Err(_)`: no verdict was obtained (engine transport error,
///   `SYNCING`/`ACCEPTED` status, etc.).
pub async fn validate_consensus_block(
    payload_validator: &impl PayloadValidator,
    block: &ConsensusBlock,
    store: &impl InvalidPayloadsRepository,
    metrics: &AppMetrics,
    payload_origin: PayloadOrigin,
) -> eyre::Result<Validity> {
    let result = payload_validator
        .validate_payload(&block.execution_payload)
        .await?;

    match result {
        PayloadValidationResult::Valid => Ok(Validity::Valid),
        PayloadValidationResult::Invalid { reason } => {
            warn!(
                height = %block.height,
                round = %block.round,
                block_hash = %block.self_reported_block_hash(),
                proposer = %block.proposer,
                reason = %reason,
                ?payload_origin,
                "Engine rejected payload",
            );
            metrics.inc_invalid_payloads_count(InvalidPayloadSource::EngineReject);
            if payload_origin.is_attributable() {
                let invalid = InvalidPayload::new_from_block(block, &reason);
                if let Err(e) = store.append(invalid).await {
                    error!(
                        height = %block.height,
                        round = %block.round,
                        block_hash = %block.self_reported_block_hash(),
                        proposer = %block.proposer,
                        "Failed to persist invalid-payload forensic record: {e}",
                    );
                }
            }
            Ok(Validity::Invalid)
        }
    }
}

/// An execution payload that does not belong at its place in the chain.
#[allow(clippy::enum_variant_names)]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PayloadBindingError {
    #[error("payload block number {actual} does not match consensus height {expected}")]
    HeightMismatch { expected: u64, actual: u64 },

    #[error(
        "payload parent hash {actual} is not the block finalized at the previous height ({expected})"
    )]
    ParentMismatch {
        expected: BlockHash,
        actual: BlockHash,
    },

    #[error("payload proposer {actual} is not the round proposer {expected}")]
    ProposerMismatch { expected: Address, actual: Address },
}

impl PayloadBindingError {
    /// The counter label for this rule. A wrong block number or proposer is a
    /// property of the payload alone. A wrong parent compares it against local
    /// state, so that label also rises when this node holds the wrong view of
    /// the previous height.
    pub fn invalid_payload_source(&self) -> InvalidPayloadSource {
        match self {
            Self::HeightMismatch { .. } => InvalidPayloadSource::PayloadHeight,
            Self::ParentMismatch { .. } => InvalidPayloadSource::PayloadParent,
            Self::ProposerMismatch { .. } => InvalidPayloadSource::PayloadProposer,
        }
    }
}

/// Makes sure that an execution payload belongs at the given consensus height.
///
/// Arc keeps one execution block per consensus height. A payload therefore
/// carries that height as its block number, and it extends the block that the
/// node finalized at the height before.
///
/// The parent rule needs the immediate predecessor. During batch value sync,
/// `previous_block` can lag by several heights. This function therefore applies
/// the parent rule only when `previous_block` sits one height below `height`.
pub fn check_payload_binding(
    payload: &ArcPayload,
    height: Height,
    previous_block: Option<&ExecutionBlock>,
) -> Result<(), PayloadBindingError> {
    let height = height.as_u64();
    let block_number = payload.execution_block_number();

    if block_number != height {
        return Err(PayloadBindingError::HeightMismatch {
            expected: height,
            actual: block_number,
        });
    }

    let Some(previous) = previous_block else {
        return Ok(());
    };

    if previous.block_number.checked_add(1) != Some(height) {
        return Ok(());
    }

    if payload.parent_hash() != previous.block_hash {
        return Err(PayloadBindingError::ParentMismatch {
            expected: previous.block_hash,
            actual: payload.parent_hash(),
        });
    }

    Ok(())
}

/// Makes sure the proposer a V1 payload commits to is the round's proposer.
/// Legacy payloads carry no proposer field and pass.
pub fn check_proposer_binding(
    payload: &ArcPayload,
    expected_proposer: Address,
) -> Result<(), PayloadBindingError> {
    let Some(fields) = payload.fields() else {
        return Ok(());
    };

    if fields.proposer != expected_proposer {
        return Err(PayloadBindingError::ProposerMismatch {
            expected: expected_proposer,
            actual: fields.proposer,
        });
    }

    Ok(())
}

/// Runs [`check_payload_binding`] on `block`, then [`check_proposer_binding`] against
/// `block.proposer` when `proposer_check` is [`ProposerCheck::Enforce`].
pub fn check_block_binding(
    block: &ConsensusBlock,
    previous_block: Option<&ExecutionBlock>,
    proposer_check: ProposerCheck,
) -> Result<(), PayloadBindingError> {
    check_payload_binding(&block.execution_payload, block.height, previous_block)?;
    match proposer_check {
        ProposerCheck::Enforce => check_proposer_binding(&block.execution_payload, block.proposer),
        ProposerCheck::Skip => Ok(()),
    }
}

/// A validity verdict together with the rule that produced it.
///
/// A caller that reconciles a fresh verdict with a stored one needs to know
/// which rule spoke. Only an engine verdict can differ between two runs against
/// the same parent state, so only an engine verdict describes replay divergence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockVerdict {
    /// The binding rules rejected the payload, and this is the rule that did. The
    /// engine was not asked. The rule reaches the caller because the two do not
    /// read alike: one blames the payload, the other can blame this node.
    Unbound(PayloadBindingError),
    /// The engine returned this verdict.
    Engine(Validity),
}

impl BlockVerdict {
    pub fn validity(&self) -> Validity {
        match self {
            Self::Unbound(_) => Validity::Invalid,
            Self::Engine(validity) => *validity,
        }
    }
}

/// Whether [`establish_block_validity`] runs the proposer-binding rule.
///
/// The rule needs `block.proposer` to be the round proposer the node validated
/// against the validator set. A live proposal holds that, and so does a signed
/// undecided row, which was checked before it was stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposerCheck {
    /// Enforce that a V1 payload commits the round proposer. Used on the live
    /// proposal paths and when re-validating a signed undecided row.
    Enforce,
    /// Skip the proposer check. Used on the value-sync path, which ingests
    /// already-decided blocks: their committed proposer is not re-validated
    /// against the round here, and a block decided before the rule shipped stays
    /// canonical. Re-validating an unsigned (value-sync) undecided row skips it
    /// for the same reason.
    Skip,
}

/// Decides whether a block from the network is valid.
///
/// Checks the payload's block number and parent hash, and the proposer a V1
/// payload commits, before calling the execution client. A mismatch is invalid
/// on its own: the engine is not asked, because it would accept a real block
/// that belongs at another height and insert that block into its block tree.
/// A payload that passes these checks gets its verdict from
/// [`validate_consensus_block`].
///
/// `payload_origin` is forwarded to that path and also gates the forensic write when
/// a binding check fails. [`PayloadOrigin::UnverifiedSync`] never writes that record.
///
/// `proposer_check` gates the proposer-binding rule (see [`ProposerCheck`]).
pub async fn establish_block_validity(
    payload_validator: &impl PayloadValidator,
    block: &ConsensusBlock,
    previous_block: Option<&ExecutionBlock>,
    store: &impl InvalidPayloadsRepository,
    metrics: &AppMetrics,
    payload_origin: PayloadOrigin,
    proposer_check: ProposerCheck,
) -> eyre::Result<BlockVerdict> {
    if let Err(error) = check_block_binding(block, previous_block, proposer_check) {
        warn!(
            height = %block.height,
            round = %block.round,
            block_hash = %block.self_reported_block_hash(),
            proposer = %block.proposer,
            reason = %error,
            ?payload_origin,
            "Payload failed a binding rule",
        );

        metrics.inc_invalid_payloads_count(error.invalid_payload_source());

        if payload_origin.is_attributable() {
            persist_invalid_payload_best_effort(
                store,
                InvalidPayload::new_from_block(block, &error.to_string()),
                block.height,
                block.round,
                block.proposer,
            )
            .await;
        }

        return Ok(BlockVerdict::Unbound(error));
    }

    validate_consensus_block(payload_validator, block, store, metrics, payload_origin)
        .await
        .map(BlockVerdict::Engine)
}

/// Outcome of (re-)validating a block whose verdict is already stored.
///
/// Derived from a [`validate_consensus_block`] result: an `Ok` is a definitive
/// (deterministic) engine verdict computed against a known parent state; an
/// `Err` is a transient outcome (`SYNCING`/`ACCEPTED`/transport) that carries no
/// verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictOutcome {
    /// The engine returned a definitive verdict.
    Deterministic(Validity),
    /// The engine could not produce a verdict (transient failure).
    Transient,
}

/// How to reconcile a freshly-computed verdict with one already stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlipResolution {
    /// Verdicts agree, or the fresh outcome is Transient: keep the stored verdict.
    KeepStored,
    /// Deterministic `Invalid -> Valid`: accept and persist the fresh `Valid` verdict.
    AcceptFresh,
    /// Deterministic `Valid -> Invalid`: a replay-divergence chain anomaly. The
    /// node must fail-stop rather than silently overwrite the verdict.
    HaltAnomaly,
}

/// Reconciles a stored verdict with a freshly-computed one for the same block.
///
/// The policy:
/// - A transient outcome never flips a verdict (the stored verdict is kept).
/// - A deterministic `Invalid -> Valid` flip is permitted — Malachite accepts it,
///   and it can revive a stuck chain.
/// - A deterministic `Valid -> Invalid` flip is a chain anomaly (binary,
///   chainspec/hardfork, or EL-state divergence). It must not be silently
///   overwritten; the node fail-stops and recovers via operator tooling.
pub fn resolve_verdict_flip(stored: Validity, fresh: VerdictOutcome) -> FlipResolution {
    let fresh = match fresh {
        VerdictOutcome::Transient => return FlipResolution::KeepStored,
        VerdictOutcome::Deterministic(fresh) => fresh,
    };

    match (stored, fresh) {
        (Validity::Valid, Validity::Valid) | (Validity::Invalid, Validity::Invalid) => {
            FlipResolution::KeepStored
        }
        (Validity::Invalid, Validity::Valid) => FlipResolution::AcceptFresh,
        (Validity::Valid, Validity::Invalid) => FlipResolution::HaltAnomaly,
    }
}

/// Persists a forensic [`InvalidPayload`] record on a best-effort basis.
///
/// A persistence failure is logged at `error` and swallowed so it cannot abort the
/// caller's primary path. For call sites where the block was never assembled, so only
/// `height`, `round`, and `proposer` are available; [`validate_consensus_block`] logs
/// `block_hash` too because it has the assembled block.
pub(crate) async fn persist_invalid_payload_best_effort(
    store: &impl InvalidPayloadsRepository,
    invalid: InvalidPayload,
    height: Height,
    round: Round,
    proposer: Address,
) {
    if let Err(e) = store.append(invalid).await {
        error!(
            %height, %round, %proposer,
            "Failed to persist invalid-payload forensic record: {e}",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use eyre::eyre;

    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::payload::{ArcPayload, ArcPayloadV1, EncryptedApsStateRoot};
    use malachitebft_app_channel::app::types::core::Validity;

    use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, U256};
    use alloy_rpc_types_engine::{
        ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3, PayloadStatus,
    };

    use arc_consensus_types::{Address, Height, Round, B256};
    use arc_eth_engine::engine::{MockEngineAPI, MockEthereumAPI};
    use arc_eth_engine::json_structures::ExecutionBlock;

    use crate::block::ConsensusBlock;
    use crate::metrics::app::AppMetrics;
    use crate::store::repositories::mocks::MockInvalidPayloadsRepository;
    use arc_consensus_db::invalid_payloads::InvalidPayload;

    fn test_payload(timestamp: u64) -> ArcPayload {
        ArcPayload::Legacy(ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::ZERO,
                    fee_recipient: AlloyAddress::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: 0,
                    gas_limit: 0,
                    gas_used: 0,
                    timestamp,
                    extra_data: AlloyBytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::ZERO,
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        })
    }

    #[tokio::test]
    async fn validate_payload_returns_valid_on_ok_status() {
        let mut mock = MockEngineAPI::new();
        mock.expect_new_payload().returning(|_, _, _, _| {
            Ok(PayloadStatus {
                status: PayloadStatusEnum::Valid,
                latest_valid_hash: None,
            })
        });

        let engine = Engine::new(Box::new(mock), Box::new(MockEthereumAPI::new()));
        let payload = test_payload(0);
        let metrics = AppMetrics::default();

        let result = validate_payload(&engine, &payload, &metrics, None)
            .await
            .expect("payload validation should succeed");

        assert_eq!(result, PayloadValidationResult::Valid);
    }

    #[tokio::test]
    async fn validate_payload_returns_invalid_on_invalid_status() {
        let mut mock = MockEngineAPI::new();
        mock.expect_new_payload().returning(|_, _, _, _| {
            Ok(PayloadStatus {
                status: PayloadStatusEnum::Invalid {
                    validation_error: "validation error".to_string(),
                },
                latest_valid_hash: None,
            })
        });

        let engine = Engine::new(Box::new(mock), Box::new(MockEthereumAPI::new()));
        let payload = test_payload(0);
        let metrics = AppMetrics::default();

        let result = validate_payload(&engine, &payload, &metrics, None)
            .await
            .expect("payload validation should succeed");

        assert_eq!(
            result,
            PayloadValidationResult::Invalid {
                reason: "validation error".to_string(),
            },
        );
    }

    #[tokio::test]
    async fn validate_payload_returns_invalid_on_non_internal_rpc_error() {
        let mut mock = MockEngineAPI::new();
        mock.expect_new_payload().returning(|_, _, _, _| {
            let rpc_error = EngineApiRpcError::new(42, "engine API error", None);
            Err(eyre::Report::new(rpc_error))
        });

        let engine = Engine::new(Box::new(mock), Box::new(MockEthereumAPI::new()));
        let payload = test_payload(0);
        let metrics = AppMetrics::default();

        let result = validate_payload(&engine, &payload, &metrics, None)
            .await
            .expect("should succeed without error");

        match &result {
            PayloadValidationResult::Invalid { reason } => {
                assert!(
                    reason.contains("engine API error"),
                    "reason should contain the RPC error message, got: {reason}",
                );
            }
            other => {
                panic!("expected Invalid, got {other:?}")
            }
        }
    }

    #[tokio::test]
    async fn validate_payload_propagates_internal_rpc_error() {
        let mut mock = MockEngineAPI::new();
        mock.expect_new_payload().returning(|_, _, _, _| {
            let rpc_error = EngineApiRpcError::new(-32603, "Internal error", None);
            Err(eyre::Report::new(rpc_error))
        });

        let engine = Engine::new(Box::new(mock), Box::new(MockEthereumAPI::new()));
        let payload = test_payload(0);
        let metrics = AppMetrics::default();

        let err = validate_payload(&engine, &payload, &metrics, None)
            .await
            .expect_err("internal RPC error should not produce a payload verdict");

        let engine_api_error = EngineApiRpcError::try_from(&err)
            .expect("error chain should preserve the Engine API error");
        assert!(engine_api_error.is_internal_error());
        assert!(
            err.to_string()
                .contains("call to EngineAPI::new_payload failed"),
            "error message should describe the failure, got: {err}",
        );
    }

    #[tokio::test]
    async fn validate_payload_propagates_other_errors() {
        let mut mock = MockEngineAPI::new();
        mock.expect_new_payload()
            .returning(|_, _, _, _| Err(eyre::eyre!("some error")));

        let engine = Engine::new(Box::new(mock), Box::new(MockEthereumAPI::new()));
        let payload = test_payload(0);
        let metrics = AppMetrics::default();

        let err = validate_payload(&engine, &payload, &metrics, None)
            .await
            .expect_err("payload validation should return an error");

        let msg = err.to_string();
        assert!(
            msg.contains("call to EngineAPI::new_payload failed"),
            "error message should describe the failure, got: {msg}",
        );
    }

    #[tokio::test]
    async fn validate_payload_returns_err_on_unexpected_status() {
        let test_cases = [PayloadStatusEnum::Syncing, PayloadStatusEnum::Accepted];

        for status in test_cases {
            let mut mock = MockEngineAPI::new();
            let status_for_mock = status.clone();
            mock.expect_new_payload().returning(move |_, _, _, _| {
                Ok(PayloadStatus {
                    status: status_for_mock.clone(),
                    latest_valid_hash: None,
                })
            });

            let engine = Engine::new(Box::new(mock), Box::new(MockEthereumAPI::new()));
            let payload = test_payload(0);
            let metrics = AppMetrics::default();

            let result = validate_payload(&engine, &payload, &metrics, None)
                .await
                .expect_err("payload validation should return an error");

            let not_ready = result
                .chain()
                .find_map(|c| c.downcast_ref::<EngineNotReady>())
                .expect("SYNCING/ACCEPTED must surface as a typed EngineNotReady error");
            assert_eq!(not_ready.status, format!("{status:?}"));
            assert_eq!(not_ready.block_hash, payload.block_hash());
            assert_eq!(not_ready.height, payload.execution_block_number());
        }
    }

    fn test_block() -> ConsensusBlock {
        ConsensusBlock {
            height: Height::new(1),
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            execution_payload: test_payload(0),
            validity: Validity::Valid,
            signature: None,
        }
    }

    /// Payload that carries `height` as its block number and `parent_hash` as its parent.
    fn bound_payload(height: u64, parent_hash: B256) -> ArcPayload {
        let mut payload = test_payload(0);
        let ArcPayload::Legacy(inner) = &mut payload else {
            panic!("test_payload must return a Legacy payload");
        };
        inner.payload_inner.payload_inner.block_number = height;
        inner.payload_inner.payload_inner.parent_hash = parent_hash;
        payload
    }

    /// V1 counterpart of [`bound_payload`] that commits `proposer` in its Arc fields.
    fn bound_v1_payload(height: u64, parent_hash: B256, proposer: Address) -> ArcPayload {
        let ArcPayload::Legacy(inner) = bound_payload(height, parent_hash) else {
            panic!("bound_payload must return a Legacy payload");
        };

        ArcPayload::V1(ArcPayloadV1::new(
            inner,
            ArcHeaderFieldsV1 {
                height,
                fork_id: 0,
                timestamp_nanos: 0,
                proposer,
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::ZERO,
            },
        ))
    }

    fn prev_block(number: u64, block_hash: B256) -> ExecutionBlock {
        ExecutionBlock {
            block_hash,
            block_number: number,
            parent_hash: B256::ZERO,
            timestamp: 0,
        }
    }

    fn block_at(height: u64, payload: ArcPayload) -> ConsensusBlock {
        ConsensusBlock {
            height: Height::new(height),
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            execution_payload: payload,
            validity: Validity::Valid,
            signature: None,
        }
    }

    #[test]
    fn binding_accepts_payload_at_its_height_that_extends_the_previous_block() {
        let parent = B256::repeat_byte(0x11);
        let payload = bound_payload(11, parent);

        check_payload_binding(&payload, Height::new(11), Some(&prev_block(10, parent)))
            .expect("a payload at its height that extends the previous block is bound");
    }

    /// A fresh block forked from an older canonical ancestor: block number 5
    /// proposed at height 11.
    #[test]
    fn binding_rejects_block_number_below_the_consensus_height() {
        let payload = bound_payload(5, B256::repeat_byte(0x44));

        let error = check_payload_binding(&payload, Height::new(11), None)
            .expect_err("block number 5 does not belong at height 11");

        assert!(
            matches!(
                error,
                PayloadBindingError::HeightMismatch {
                    expected: 11,
                    actual: 5
                }
            ),
            "got {error:?}",
        );
    }

    /// The height rule holds even when the payload extends the previous block,
    /// which is what a payload replayed from an older height looks like.
    #[test]
    fn binding_rejects_block_number_above_the_consensus_height() {
        let parent = B256::repeat_byte(0x11);
        let payload = bound_payload(12, parent);

        let error = check_payload_binding(&payload, Height::new(11), Some(&prev_block(10, parent)))
            .expect_err("block number 12 does not belong at height 11");

        assert!(
            matches!(
                error,
                PayloadBindingError::HeightMismatch {
                    expected: 11,
                    actual: 12
                }
            ),
            "got {error:?}",
        );
    }

    #[test]
    fn binding_rejects_parent_that_is_not_the_previous_block() {
        let expected = B256::repeat_byte(0x11);
        let other = B256::repeat_byte(0x22);
        let payload = bound_payload(11, other);

        let error =
            check_payload_binding(&payload, Height::new(11), Some(&prev_block(10, expected)))
                .expect_err("a payload that extends another block is not bound");

        match error {
            PayloadBindingError::ParentMismatch {
                expected: e,
                actual: a,
            } => {
                assert_eq!(e, expected);
                assert_eq!(a, other);
            }
            other => panic!("got {other:?}"),
        }
    }

    /// Batch value sync leaves `previous_block` several heights behind, so it is
    /// not the parent of the payload under test and the parent rule cannot apply.
    #[test]
    fn binding_skips_the_parent_rule_when_the_previous_block_lags() {
        let payload = bound_payload(11, B256::repeat_byte(0x22));

        check_payload_binding(
            &payload,
            Height::new(11),
            Some(&prev_block(7, B256::repeat_byte(0x11))),
        )
        .expect("the parent rule does not apply to a previous block that lags");
    }

    #[test]
    fn binding_skips_the_parent_rule_without_a_previous_block() {
        let payload = bound_payload(11, B256::repeat_byte(0x22));

        check_payload_binding(&payload, Height::new(11), None)
            .expect("the parent rule needs a previous block");
    }

    #[test]
    fn proposer_binding_accepts_a_v1_payload_that_commits_the_round_proposer() {
        let proposer = Address::new([0x11; 20]);
        let payload = bound_v1_payload(11, B256::ZERO, proposer);

        check_proposer_binding(&payload, proposer)
            .expect("a V1 payload that commits the round proposer is bound");
    }

    #[test]
    fn proposer_binding_rejects_a_v1_payload_that_commits_another_proposer() {
        let round_proposer = Address::new([0x11; 20]);
        let committed = Address::new([0x22; 20]);
        let payload = bound_v1_payload(11, B256::ZERO, committed);

        let error = check_proposer_binding(&payload, round_proposer)
            .expect_err("a V1 payload committing a different proposer is not bound");

        assert_eq!(
            error,
            PayloadBindingError::ProposerMismatch {
                expected: round_proposer,
                actual: committed,
            },
        );
    }

    #[test]
    fn proposer_binding_skips_a_legacy_payload_that_carries_no_proposer() {
        let payload = bound_payload(11, B256::ZERO);

        check_proposer_binding(&payload, Address::new([0x11; 20]))
            .expect("a Legacy payload carries no proposer commitment to bind");
    }

    #[tokio::test]
    async fn establish_block_validity_rejects_an_unbound_payload_without_asking_the_engine() {
        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(0);

        let mut store = MockInvalidPayloadsRepository::new();
        store
            .expect_append()
            .times(1)
            .withf(|ip: &InvalidPayload| {
                ip.height == Height::new(11)
                    && ip.reason.contains("does not match consensus height")
            })
            .returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let block = block_at(11, bound_payload(5, B256::ZERO));

        let verdict = establish_block_validity(
            &validator,
            &block,
            None,
            &store,
            &metrics,
            PayloadOrigin::Signed,
            ProposerCheck::Enforce,
        )
        .await
        .expect("a binding error is a verdict, not a failure");

        assert_eq!(
            verdict,
            BlockVerdict::Unbound(PayloadBindingError::HeightMismatch {
                expected: 11,
                actual: 5,
            }),
            "the caller must be able to tell which rule rejected the payload",
        );
        assert_eq!(verdict.validity(), Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    #[tokio::test]
    async fn establish_block_validity_skips_persist_for_unverified_sync() {
        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(0);

        let mut store = MockInvalidPayloadsRepository::new();
        store.expect_append().times(0);

        let metrics = AppMetrics::default();
        let block = block_at(11, bound_payload(5, B256::ZERO));

        let verdict = establish_block_validity(
            &validator,
            &block,
            None,
            &store,
            &metrics,
            PayloadOrigin::UnverifiedSync,
            ProposerCheck::Skip,
        )
        .await
        .expect("a binding error is a verdict, not a failure");

        assert_eq!(verdict.validity(), Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    /// The parent rule reaches the caller as its own variant. A caller that answers
    /// the two rules differently reads this, and the two rules blame different
    /// parties.
    #[tokio::test]
    async fn establish_block_validity_reports_which_rule_rejected_the_payload() {
        let expected = B256::repeat_byte(0xAB);

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(0);

        let mut store = MockInvalidPayloadsRepository::new();
        store.expect_append().times(1).returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let actual = B256::repeat_byte(0xCD);
        let block = block_at(11, bound_payload(11, actual));

        let verdict = establish_block_validity(
            &validator,
            &block,
            Some(&prev_block(10, expected)),
            &store,
            &metrics,
            PayloadOrigin::Signed,
            ProposerCheck::Enforce,
        )
        .await
        .expect("a binding error is a verdict, not a failure");

        assert_eq!(
            verdict,
            BlockVerdict::Unbound(PayloadBindingError::ParentMismatch { expected, actual }),
        );
        assert_eq!(
            metrics.get_invalid_payloads_count_by_source(InvalidPayloadSource::PayloadParent),
            1,
        );
    }

    #[tokio::test]
    async fn establish_block_validity_asks_the_engine_about_a_bound_payload() {
        let parent = B256::repeat_byte(0x11);

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut store = MockInvalidPayloadsRepository::new();
        store.expect_append().times(0);

        let metrics = AppMetrics::default();
        let block = block_at(11, bound_payload(11, parent));

        let verdict = establish_block_validity(
            &validator,
            &block,
            Some(&prev_block(10, parent)),
            &store,
            &metrics,
            PayloadOrigin::Signed,
            ProposerCheck::Enforce,
        )
        .await
        .expect("should succeed");

        assert_eq!(verdict, BlockVerdict::Engine(Validity::Valid));
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    #[tokio::test]
    async fn establish_block_validity_rejects_a_v1_payload_that_commits_the_wrong_proposer() {
        let round_proposer = Address::new([0x11; 20]);
        let committed = Address::new([0x22; 20]);

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(0);

        let mut store = MockInvalidPayloadsRepository::new();
        store
            .expect_append()
            .times(1)
            .withf(|ip: &InvalidPayload| ip.reason.contains("is not the round proposer"))
            .returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let parent = B256::repeat_byte(0x11);
        let mut block = block_at(11, bound_v1_payload(11, parent, committed));
        block.proposer = round_proposer;

        let verdict = establish_block_validity(
            &validator,
            &block,
            Some(&prev_block(10, parent)),
            &store,
            &metrics,
            PayloadOrigin::Signed,
            ProposerCheck::Enforce,
        )
        .await
        .expect("a binding error is a verdict, not a failure");

        assert_eq!(
            verdict,
            BlockVerdict::Unbound(PayloadBindingError::ProposerMismatch {
                expected: round_proposer,
                actual: committed,
            }),
        );
        assert_eq!(verdict.validity(), Validity::Invalid);
        assert_eq!(
            metrics.get_invalid_payloads_count_by_source(InvalidPayloadSource::PayloadProposer),
            1,
        );
    }

    #[tokio::test]
    async fn establish_block_validity_asks_the_engine_about_a_v1_payload_whose_proposer_matches() {
        let proposer = Address::new([0x11; 20]);
        let parent = B256::repeat_byte(0x11);

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut store = MockInvalidPayloadsRepository::new();
        store.expect_append().times(0);

        let metrics = AppMetrics::default();
        let mut block = block_at(11, bound_v1_payload(11, parent, proposer));
        block.proposer = proposer;

        let verdict = establish_block_validity(
            &validator,
            &block,
            Some(&prev_block(10, parent)),
            &store,
            &metrics,
            PayloadOrigin::Signed,
            ProposerCheck::Enforce,
        )
        .await
        .expect("should succeed");

        assert_eq!(verdict, BlockVerdict::Engine(Validity::Valid));
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    #[tokio::test]
    async fn validate_consensus_block_returns_valid() {
        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut store = MockInvalidPayloadsRepository::new();
        store.expect_append().times(0);

        let metrics = AppMetrics::default();
        let block = test_block();
        let result =
            validate_consensus_block(&validator, &block, &store, &metrics, PayloadOrigin::Signed)
                .await
                .expect("should succeed");

        assert_eq!(result, Validity::Valid);
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    #[tokio::test]
    async fn validate_consensus_block_returns_invalid_and_stores() {
        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().returning(|_| {
            Ok(PayloadValidationResult::Invalid {
                reason: "bad block".into(),
            })
        });

        let mut store = MockInvalidPayloadsRepository::new();
        store
            .expect_append()
            .times(1)
            .withf(|ip: &InvalidPayload| {
                ip.height == Height::new(1)
                    && ip.round == Round::new(0)
                    && ip.proposer_address == Address::new([0u8; 20])
                    && ip.reason == "bad block"
                    && ip.payload.is_some()
            })
            .returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let block = test_block();
        let result = validate_consensus_block(
            &validator,
            &block,
            &store,
            &metrics,
            PayloadOrigin::SelfBuilt,
        )
        .await
        .expect("should succeed");

        assert_eq!(result, Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    #[tokio::test]
    async fn validate_consensus_block_skips_persist_for_unverified_sync() {
        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().returning(|_| {
            Ok(PayloadValidationResult::Invalid {
                reason: "bad block".into(),
            })
        });

        let mut store = MockInvalidPayloadsRepository::new();
        store.expect_append().times(0);

        let metrics = AppMetrics::default();
        let block = test_block();
        let result = validate_consensus_block(
            &validator,
            &block,
            &store,
            &metrics,
            PayloadOrigin::UnverifiedSync,
        )
        .await
        .expect("should succeed");

        assert_eq!(result, Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    #[tokio::test]
    async fn validate_consensus_block_propagates_validation_error() {
        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .returning(|_| Err(eyre!("engine down")));

        let mut store = MockInvalidPayloadsRepository::new();
        store.expect_append().times(0);

        let metrics = AppMetrics::default();
        let block = test_block();
        let err =
            validate_consensus_block(&validator, &block, &store, &metrics, PayloadOrigin::Signed)
                .await
                .expect_err("should propagate error");

        assert!(
            err.to_string().contains("engine down"),
            "error should contain the original message, \
             got: {err}",
        );
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    #[tokio::test]
    async fn validate_consensus_block_returns_invalid_when_forensics_persist_fails() {
        // When the engine returns Invalid but persisting the forensic record
        // fails (e.g. transient DB issue), the engine's verdict is still the
        // authoritative answer and must be returned. Otherwise the caller
        // (validate_undecided_blocks) treats it as "no verdict obtained" and
        // leaves the placeholder `Valid` in undecided_blocks, masking a
        // rejected block.
        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().returning(|_| {
            Ok(PayloadValidationResult::Invalid {
                reason: "bad".into(),
            })
        });

        let mut store = MockInvalidPayloadsRepository::new();
        store
            .expect_append()
            .times(1)
            .returning(|_| Err(std::io::Error::other("disk full")));

        let metrics = AppMetrics::default();
        let block = test_block();
        let validity =
            validate_consensus_block(&validator, &block, &store, &metrics, PayloadOrigin::Signed)
                .await
                .expect("verdict should be returned even when forensics persist fails");

        assert_eq!(validity, Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    #[tokio::test]
    async fn persist_invalid_payload_best_effort_swallows_persistence_failure() {
        let mut store = MockInvalidPayloadsRepository::new();
        store
            .expect_append()
            .times(1)
            .returning(|_| Err(std::io::Error::other("disk full")));

        let height = Height::new(1);
        let round = Round::new(0);
        let proposer = Address::new([0u8; 20]);
        let invalid = InvalidPayload::new_without_payload(height, round, proposer, "bad");

        persist_invalid_payload_best_effort(&store, invalid, height, round, proposer).await;
    }

    #[derive(Clone, Debug)]
    enum Scenario {
        Success,
        UnknownPayloadUntil { succeed_on: usize },
        OtherError,
    }

    struct TestPayloadGenerator {
        scenario: Scenario,
        attempts: AtomicUsize,
        seen_timestamps: std::sync::Mutex<Vec<u64>>,
    }

    impl TestPayloadGenerator {
        fn new(scenario: Scenario) -> Self {
            Self {
                scenario,
                attempts: AtomicUsize::new(0),
                seen_timestamps: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn dummy_payload(timestamp: u64) -> ArcPayload {
            test_payload(timestamp)
        }
    }

    impl PayloadGenerator for TestPayloadGenerator {
        async fn generate_block(
            &self,
            _parent: &ExecutionBlock,
            timestamp: u64,
            _fee_recipient: &Address,
        ) -> eyre::Result<ArcPayload> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            self.seen_timestamps
                .lock()
                .expect("timestamps mutex poisoned")
                .push(timestamp);
            match self.scenario {
                Scenario::Success => Ok(Self::dummy_payload(timestamp)),
                Scenario::UnknownPayloadUntil { succeed_on } => {
                    if attempt < succeed_on {
                        Err(EngineApiRpcError::new(-38001, "Unknown payload", None).into())
                    } else {
                        Ok(Self::dummy_payload(timestamp))
                    }
                }
                Scenario::OtherError => Err(eyre!("a different error")),
            }
        }
    }

    fn parent_block(timestamp: u64) -> ExecutionBlock {
        ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 0,
            parent_hash: B256::ZERO,
            timestamp,
        }
    }

    fn fee_recipient() -> Address {
        AlloyAddress::ZERO.into()
    }

    fn metrics() -> AppMetrics {
        AppMetrics::new()
    }

    #[tokio::test]
    async fn retry_success_first_attempt() {
        let generator = TestPayloadGenerator::new(Scenario::Success);
        let payload = generate_payload_with_retry(
            &parent_block(0),
            &fee_recipient(),
            &generator,
            &metrics(),
            None,
            SyncState::InSync,
        )
        .await
        .expect("payload generation should succeed on first try");

        assert_eq!(
            generator.attempts.load(Ordering::SeqCst),
            1,
            "should only attempt once"
        );
        assert!(payload.execution_timestamp() >= parent_block(0).timestamp);
    }

    #[tokio::test]
    async fn a_scheduled_payload_reads_the_schedule_out_of_the_parent_block() {
        // Wiring only — the schedule's own behaviour is covered in `schedule`. A parent
        // stamped well ahead of the clock must hold, which fixes the answer no matter when
        // this runs, and is a different answer from the one every way of getting the two
        // block fields wrong produces.
        let schedule = BlockSchedule::new(Duration::from_millis(500));
        let parent = ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 10,
            parent_hash: B256::ZERO,
            timestamp: Engine::timestamp_now().saturating_add(1_000),
        };
        let generator = TestPayloadGenerator::new(Scenario::Success);

        let payload = generate_payload_with_retry(
            &parent,
            &fee_recipient(),
            &generator,
            &metrics(),
            schedule,
            SyncState::InSync,
        )
        .await
        .expect("payload generation should succeed");

        assert_eq!(payload.execution_timestamp(), parent.timestamp);
    }

    #[tokio::test]
    async fn a_scheduled_payload_reads_the_clock_in_milliseconds() {
        // The schedule works in milliseconds and the header in seconds, so this call site
        // is the one place the unit can be got wrong. A parent ten seconds behind re-anchors
        // on the clock, which lands within a second of now. Read the clock in seconds
        // instead and the parent looks far ahead, the schedule holds, and the header stays
        // ten seconds in the past — so the two units cannot both pass.
        let schedule = BlockSchedule::new(Duration::from_millis(500));
        let parent = ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 10,
            parent_hash: B256::ZERO,
            timestamp: Engine::timestamp_now().saturating_sub(10),
        };
        let generator = TestPayloadGenerator::new(Scenario::Success);

        let payload = generate_payload_with_retry(
            &parent,
            &fee_recipient(),
            &generator,
            &metrics(),
            schedule,
            SyncState::InSync,
        )
        .await
        .expect("payload generation should succeed");

        let off_by = payload
            .execution_timestamp()
            .abs_diff(Engine::timestamp_now());
        assert!(off_by <= 1, "stamped {off_by} s off the clock");
    }

    #[tokio::test]
    async fn a_scheduled_stamp_is_computed_once_across_retries() {
        // The stamp is read once, before the retry loop: a retry forks off the same parent, so it
        // reuses that timestamp rather than re-read the clock and the schedule on each attempt. A
        // parent stamped ahead of the clock holds, so every attempt sees that one held stamp.
        let schedule = BlockSchedule::new(Duration::from_millis(500));
        let parent = ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 10,
            parent_hash: B256::ZERO,
            timestamp: Engine::timestamp_now().saturating_add(1_000),
        };
        let generator = TestPayloadGenerator::new(Scenario::UnknownPayloadUntil { succeed_on: 3 });

        let payload = generate_payload_with_retry(
            &parent,
            &fee_recipient(),
            &generator,
            &metrics(),
            schedule,
            SyncState::InSync,
        )
        .await
        .expect("payload should eventually succeed");

        let seen = generator
            .seen_timestamps
            .lock()
            .expect("timestamps mutex poisoned")
            .clone();
        assert_eq!(seen.len(), 3, "should retry until success");
        assert!(
            seen.iter().all(|&t| t == parent.timestamp),
            "every attempt must receive the single held stamp, got {seen:?}",
        );
        assert_eq!(payload.execution_timestamp(), parent.timestamp);
    }

    #[test]
    fn a_reanchor_warns_only_when_in_sync() {
        // Inverting this drives the log level on the re-anchor arm: a warn storm on every
        // catch-up re-sync, or a silent stall in sync.
        assert!(reanchor_is_alarming(SyncState::InSync));
        assert!(!reanchor_is_alarming(SyncState::CatchingUp));
    }

    #[tokio::test]
    async fn retry_unknown_until_success() {
        let succeed_on = 6; // 5 failures + 1 success; limit of max retries
        let generator = TestPayloadGenerator::new(Scenario::UnknownPayloadUntil { succeed_on });
        let payload = generate_payload_with_retry(
            &parent_block(10),
            &fee_recipient(),
            &generator,
            &metrics(),
            None,
            SyncState::InSync,
        )
        .await
        .expect("payload should eventually succeed");

        assert_eq!(
            generator.attempts.load(Ordering::SeqCst),
            succeed_on,
            "attempt count should equal succeed_on"
        );
        assert!(payload.execution_timestamp() >= parent_block(10).timestamp);
    }

    #[tokio::test]
    async fn retry_unknown_too_late() {
        let succeed_on = 7; // exceeds max retries
        let generator = TestPayloadGenerator::new(Scenario::UnknownPayloadUntil { succeed_on });
        let err = generate_payload_with_retry(
            &parent_block(100),
            &fee_recipient(),
            &generator,
            &metrics(),
            None,
            SyncState::InSync,
        )
        .await
        .expect_err("should fail after exhausting retries");

        let engine_err =
            EngineApiRpcError::try_from(err).expect("error should be EngineApiRpcError");
        assert!(
            engine_err.is_unknown_payload(),
            "error should be UnknownPayload kind"
        );
        assert_eq!(
            generator.attempts.load(Ordering::SeqCst),
            6,
            "total attempts should be 6 (1 initial + 5 retries)"
        );
    }

    #[tokio::test]
    async fn retry_immediate_other_error() {
        let generator = TestPayloadGenerator::new(Scenario::OtherError);
        let err = generate_payload_with_retry(
            &parent_block(1000),
            &fee_recipient(),
            &generator,
            &metrics(),
            None,
            SyncState::InSync,
        )
        .await
        .expect_err("should fail immediately without retry");

        if let Ok(engine_err) = EngineApiRpcError::try_from(err) {
            assert!(
                !engine_err.is_unknown_payload(),
                "should not classify as UnknownPayload"
            );
        }
        assert_eq!(
            generator.attempts.load(Ordering::SeqCst),
            1,
            "should only attempt once"
        );
    }

    #[test]
    fn resolve_verdict_flip_keeps_stored_when_verdicts_match() {
        assert_eq!(
            resolve_verdict_flip(
                Validity::Valid,
                VerdictOutcome::Deterministic(Validity::Valid)
            ),
            FlipResolution::KeepStored,
        );
        assert_eq!(
            resolve_verdict_flip(
                Validity::Invalid,
                VerdictOutcome::Deterministic(Validity::Invalid),
            ),
            FlipResolution::KeepStored,
        );
    }

    #[test]
    fn resolve_verdict_flip_keeps_stored_on_transient() {
        assert_eq!(
            resolve_verdict_flip(Validity::Valid, VerdictOutcome::Transient),
            FlipResolution::KeepStored,
        );
        assert_eq!(
            resolve_verdict_flip(Validity::Invalid, VerdictOutcome::Transient),
            FlipResolution::KeepStored,
        );
    }

    #[test]
    fn resolve_verdict_flip_accepts_fresh_on_invalid_to_valid() {
        assert_eq!(
            resolve_verdict_flip(
                Validity::Invalid,
                VerdictOutcome::Deterministic(Validity::Valid),
            ),
            FlipResolution::AcceptFresh,
        );
    }

    #[test]
    fn resolve_verdict_flip_halts_on_valid_to_invalid() {
        assert_eq!(
            resolve_verdict_flip(
                Validity::Valid,
                VerdictOutcome::Deterministic(Validity::Invalid),
            ),
            FlipResolution::HaltAnomaly,
        );
    }
}

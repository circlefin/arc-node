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

use eyre::Context;
use tracing::{error, info, warn};

use malachitebft_app_channel::app::consensus::Role;
use malachitebft_app_channel::app::types::core::Validity;
use malachitebft_app_channel::app::types::ProposedValue;
use malachitebft_app_channel::Reply;

use arc_consensus_types::proposer::ProposerSelector;
use arc_consensus_types::{Address, ArcContext, BlockHash, Height, Round, ValidatorSet};
use arc_eth_engine::engine::Engine;
use arc_eth_engine::json_structures::ExecutionBlock;

use super::skew_gate;
use crate::admission::{AdmissionCheck, AdmissionSource, ValueGate};
use crate::block::ConsensusBlock;
use crate::metrics::{
    AppMetrics, InvalidPayloadSource, SkewNilVoteSource, TransientValidationSource,
    ValueAdmissionRefusalSource, VerdictFlip,
};
use crate::payload::{
    check_block_binding, establish_block_validity, persist_invalid_payload_best_effort,
    resolve_verdict_flip, validate_consensus_block, BlockVerdict, EnginePayloadValidator,
    FlipResolution, PayloadOrigin, PayloadValidator, ProposerCheck, VerdictOutcome,
};
use crate::proposal_parts::{
    assemble_block_from_parts, resolve_expected_proposer, validate_proposal_parts,
};
use crate::state::{attach_valid_proposal_value_ids, State};
use crate::store::keys::PendingPartsRowKey;
use crate::store::repositories::{InvalidPayloadsRepository, UndecidedBlocksRepository};
use crate::store::Store;
use crate::utils::HaltAndWait;
use arc_consensus_db::invalid_payloads::InvalidPayload;

/// Handles the `StartedRound` message from the consensus engine.
///
/// This is called when the consensus engine starts a new round for a given height.
/// The application performs the following steps:
/// 1. If it's the first round of a new height, it resets the height timer
/// 2. Updates the current round and proposer in the state
/// 3. Retrieves any pending proposal parts for the current height and round
/// 4. Processes the pending proposal parts to reconstruct any complete proposals,
///    adding the ones consensus would keep at its per-round cap to the undecided
///    blocks table
/// 5. Validates all undecided blocks for the current height and round by sending them
///    to the execution client, and updating their validity status
/// 6. Returns the valid proposed values to the consensus engine
#[allow(clippy::too_many_arguments)]
pub async fn handle(
    state: &mut State,
    engine: &Engine,
    admission: &dyn AdmissionSource,
    height: Height,
    round: Round,
    proposer: Address,
    role: Role,
    reply: Reply<Vec<ProposedValue<ArcContext>>>,
) -> eyre::Result<()> {
    // Consensus published the round's snapshot right before this message and
    // waits for the reply, so the snapshot read here is exact.
    let check = admission.check();

    // An ordinary error is swallowed (empty proposals, BFT liveness covers the
    // round). A `HaltAndWait` chain anomaly must instead shut the node down, so
    // it is propagated after replying to consensus.
    let (proposals, halt) = match on_started_round(
        state, engine, check, height, round, proposer, role,
    )
    .await
    {
        Ok(proposals) => {
            info!(%height, %round, "StartedRound: sending {} undecided proposals to consensus", proposals.len());
            (proposals, None)
        }
        Err(e) if e.downcast_ref::<HaltAndWait>().is_some() => {
            error!(%height, %round, "StartedRound: chain anomaly, halting: {e:#}");
            (Vec::new(), Some(e))
        }
        Err(e) => {
            error!(%height, %round, "StartedRound: failed to process pending proposal parts: {e}");

            // In case of error, we send an empty list of proposals to consensus
            (Vec::new(), None)
        }
    };

    if let Err(e) = reply.send(proposals) {
        error!("🔴 StartedRound: Failed to send reply: {e:?}");
    }

    match halt {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

async fn on_started_round(
    state: &mut State,
    engine: &Engine,
    check: Box<dyn AdmissionCheck>,
    height: Height,
    round: Round,
    proposer: Address,
    role: Role,
) -> eyre::Result<Vec<ProposedValue<ArcContext>>> {
    // If we are starting a new height, reset the height timer
    if round.as_i64() == 0 {
        let network_id = state.started_height(height, round, proposer);
        info!(%height, %network_id, "🦋 Started height");
    }

    info!(%height, %round, ?role, %proposer, "🔮 Started round");

    assert_eq!(state.current_height, height, "Consensus height mismatch");
    assert!(round != Round::Nil, "Round cannot be Nil");
    assert!(round >= state.current_round, "Round cannot go backwards");

    record_missed_rounds(
        state.metrics(),
        &state.ctx.proposer_selector,
        state.validator_set(),
        height,
        state.current_round,
        round,
    );

    state.current_round = round;
    state.current_proposer = Some(proposer);

    let proposals = fetch_and_process_pending_proposals(
        height,
        round,
        state.validator_set(),
        &state.ctx.proposer_selector,
        state.store(),
        engine,
        state.metrics(),
        state.previous_block.as_ref(),
        check,
    )
    .await?;

    // Second half of the pending-parts recording: record the value id the
    // early-arrived parts carry (engine-invalid blocks skipped).
    attach_valid_proposal_value_ids(&mut state.proposal_monitor, height, round, &proposals);

    Ok(proposals)
}

/// Increments the `consensus_round_missed` counter once for every round that was
/// started but skipped over between `prev_round` and `new_round`, attributing each
/// skipped round to the validator that round-robin would have made its proposer.
///
/// `prev_round` is the height's previously started round (`state.current_round`),
/// with `Round::Nil` treated as round 0; the skipped rounds are the half-open
/// range `prev_round..new_round`, so the round that actually started is never
/// counted as missed.
///
/// This is an at-least-once alerting signal, not an exact ledger. On a mid-height
/// restart `state.current_round` resets to `Round::Nil`, so a replayed
/// `StartedRound` for a round the node had already advanced past will re-count
/// rounds that were counted before the restart. The counter therefore never
/// under-counts missed rounds but may over-count across restarts — acceptable for
/// the alerting use case it serves.
fn record_missed_rounds(
    metrics: &AppMetrics,
    proposer_selector: &dyn ProposerSelector,
    validator_set: &ValidatorSet,
    height: Height,
    prev_round: Round,
    new_round: Round,
) {
    let mut missed_round = prev_round.or(Round::Some(0));

    while missed_round < new_round {
        let missed_proposer = proposer_selector
            .select_proposer(validator_set, height, missed_round)
            .address;

        warn!(%missed_proposer, %height, %missed_round, "Consensus round missed");

        metrics.inc_consensus_round_missed(missed_proposer);

        missed_round = missed_round.increment();
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_and_process_pending_proposals(
    height: Height,
    round: Round,
    validator_set: &ValidatorSet,
    proposer_selector: &dyn ProposerSelector,
    store: &Store,
    engine: &Engine,
    metrics: &AppMetrics,
    previous_block: Option<&ExecutionBlock>,
    check: Box<dyn AdmissionCheck>,
) -> eyre::Result<Vec<ProposedValue<ArcContext>>> {
    let pending_keys = store
        .get_pending_proposal_parts_keys(height, round)
        .await
        .wrap_err("failed to list pending proposal parts")?;

    info!(%height, %round, "StartedRound: Found {} pending proposal parts", pending_keys.len());

    let payload_validator = EnginePayloadValidator::new(engine, metrics);

    let mut gate = ValueGate::seeded(check, store, height)
        .await
        .wrap_err("failed to list the undecided values held for the height")?;

    // Validate each pending block with the engine and insert the row into
    // the undecided table with the engine's verdict. Rows always reflect a
    // real verdict; on a transient engine error we skip the insert. The
    // parts are pruned when height advances past them.
    process_pending_proposal_parts(
        store,
        pending_keys,
        height,
        round,
        validator_set,
        proposer_selector,
        &payload_validator,
        store,
        metrics,
        previous_block,
        &mut gate,
    )
    .await
    .wrap_err("Failed to validate pending proposal parts")?;

    // Re-validate undecided blocks that already exist in the store. This is
    // needed after a restart, when the execution client may have lost the
    // payloads from its in-memory tree and must be re-fed them.
    //
    // Apply the same vote-time clock-skew gate as the live-arrival path: a proposal
    // whose parts arrived before its round started — or an undecided block that was
    // stored, survived a crash, and is re-validated on recovery — must still be
    // prevoted nil when its timestamp is too far ahead of local time. The stored
    // block keeps its execution-only validity — only the vote is downgraded.
    validate_undecided_blocks(
        height,
        round,
        previous_block,
        store,
        &payload_validator,
        store,
        metrics,
        |block| {
            let validity = skew_gate::validity_for(
                block,
                skew_gate::local_time_secs(),
                metrics,
                SkewNilVoteSource::StartedRound,
            );
            block.to_proposed_value_with_validity(validity)
        },
    )
    .await
    .wrap_err("failed to validate undecided blocks")
}

/// Process the pending proposal parts for the current height, assembling them
/// into blocks, validating each block against the execution client, and
/// moving the validated blocks to the undecided table with their engine
/// verdict.
///
/// A row in the undecided table always reflects the engine's verdict at
/// insertion time: no placeholder `Valid` ever leaks. Parts rejected for good
/// — wrong proposer, bad signature, assembly failure, a value `gate` says
/// consensus would not keep, non-canonical hash — are removed from the pending
/// table. Only a transient engine error (transport error, `SYNCING`/`ACCEPTED`,
/// …) retains them for a later attempt; those rows are pruned when height
/// advances past them. BFT liveness covers the gap: the round times out and a
/// later proposer's block gets decided — this specific proposal does not need
/// to land. A value counts toward `gate`'s cap only once it is stored, so a row
/// kept or removed on the way does not refuse a later one.
///
/// Rows are stored before validation, so their total size is up to peers. Each
/// row is loaded only when its turn comes and is removed (or kept, on a transient
/// error) before the next is read: memory holds one row, and an interrupted pass
/// leaves only the rows it had not reached yet.
///
/// ## Important
/// This function assumes that the pending keys are for the current height and round.
#[allow(clippy::too_many_arguments)]
async fn process_pending_proposal_parts(
    store: &Store,
    pending_keys: Vec<PendingPartsRowKey>,
    current_height: Height,
    current_round: Round,
    validator_set: &ValidatorSet,
    proposer_selector: &dyn ProposerSelector,
    payload_validator: &impl PayloadValidator,
    invalid_payloads: &impl InvalidPayloadsRepository,
    metrics: &AppMetrics,
    previous_block: Option<&ExecutionBlock>,
    gate: &mut ValueGate,
) -> eyre::Result<()> {
    for key in pending_keys {
        let Some(parts) = store.get_pending_proposal_parts_row(key).await? else {
            continue;
        };
        let (height, round, proposer) = (parts.height(), parts.round(), parts.proposer());

        debug_assert_eq!(height, current_height, "Pending parts height mismatch");
        debug_assert_eq!(round, current_round, "Pending parts round mismatch");

        let expected_proposer = resolve_expected_proposer(proposer_selector, validator_set, &parts);

        if !validate_proposal_parts(&parts, expected_proposer) {
            store.remove_pending_proposal_parts(key).await?;
            continue;
        }

        let mut block = match assemble_block_from_parts(&parts) {
            Ok(block) => block,
            Err(e) => {
                warn!(%height, %round, %proposer, "Failed to assemble block from pending parts: {e}");
                metrics.inc_invalid_payloads_count(InvalidPayloadSource::AssemblyFailure);
                let invalid_payload = InvalidPayload::new_from_parts(&parts, &e.to_string());
                persist_invalid_payload_best_effort(
                    store,
                    invalid_payload,
                    height,
                    round,
                    proposer,
                )
                .await;
                store.remove_pending_proposal_parts(key).await?;
                continue;
            }
        };

        if !gate.would_admit(round, block.self_reported_block_hash()) {
            info!(
                %height, %round, %proposer,
                block_hash = %block.self_reported_block_hash(),
                "Consensus would not keep this pending value at its per-round cap; removing it unvalidated",
            );
            metrics.inc_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending,
            );
            store.remove_pending_proposal_parts(key).await?;
            continue;
        }

        // First time these parts are assembled into a block: parts for a future
        // height or round are stored pending without validation, so this is the
        // only place their proposer's timestamp is observed. Skip when the block
        // is already held as undecided (a restreamed re-proposal), whose delta is
        // hold time, not the proposer's clock — as on the sync and re-validation
        // paths. The delta still carries however long the parts waited for the
        // round to start, which bounds how tightly a threshold can be drawn here.
        // A store error here only affects a telemetry sample, so warn and treat
        // the block as not-yet-undecided rather than aborting the round's parts.
        let already_undecided = match store
            .get_by_hash(block.height, block.self_reported_block_hash())
            .await
        {
            Ok(existing) => existing.is_some(),
            Err(e) => {
                warn!(
                    %height, %round, %proposer,
                    "Failed to check the undecided store before recording proposed-timestamp skew: {e}",
                );
                false
            }
        };
        if !already_undecided {
            metrics.observe_proposed_timestamp_skew(
                block.proposer,
                block.execution_payload.execution_timestamp(),
                Engine::timestamp_now(),
            );
        }

        // Engine verdict before insert: a transient engine error must not be
        // recorded as a permanent `Invalid` verdict against this block.
        // These pending parts were just validated against the round proposer
        // above, so enforce that the payload commits that same proposer.
        let validity = match establish_block_validity(
            payload_validator,
            &block,
            previous_block,
            invalid_payloads,
            metrics,
            PayloadOrigin::Signed,
            ProposerCheck::Enforce,
        )
        .await
        {
            Ok(verdict) => verdict.validity(),
            Err(e) => {
                warn!(
                    %height, %round, %proposer,
                    "Skipping pending parts: transient engine validation error: {e:#}"
                );
                metrics.inc_transient_validation_errors_count(
                    TransientValidationSource::StartedRoundPending,
                );
                continue;
            }
        };

        block.validity = validity;

        // Don't key a non-canonical block into the undecided table; its invalid
        // record was already persisted by `establish_block_validity`.
        if !block.may_be_stored_as_undecided() {
            warn!(
                %height, %round, %proposer,
                block_hash = %block.self_reported_block_hash(),
                "Pending block self-reported hash is not canonical; not storing as undecided",
            );
            store.remove_pending_proposal_parts(key).await?;
            continue;
        }

        info!(%height, %round, %proposer, ?validity, "Added pending block to undecided");

        // Atomically remove from pending and store as undecided.
        // This ensures that if the process fails, the parts are not lost.
        let block_hash = block.self_reported_block_hash();
        remove_pending_parts_and_store_undecided_block(store, key, block).await?;
        gate.admit(round, block_hash);
    }

    Ok(())
}

/// Re-sends every undecided block for the given height and round to the
/// execution client. This is the **restart recovery** path: after a crash,
/// the EL may have lost the in-memory tree state for these blocks and must
/// be re-fed them so subsequent `forkchoice_updated` calls can succeed.
///
/// The stored row's `validity` was set by `process_pending_proposal_parts`
/// at insertion time, so this function does not need to *establish* a verdict
/// — it only refreshes the EL's view and reconciles any change.
///
/// Each block's stored verdict is reconciled with the fresh engine verdict via
/// [`resolve_verdict_flip`]: a transient error keeps the existing verdict; a
/// deterministic `Invalid -> Valid` flip is allowed and  the new verdict is persisted; a
/// deterministic `Valid -> Invalid` flip is a chain anomaly that halts the node.
///
/// A row that breaks the binding rules is invalid whatever the engine answers,
/// and the engine answers `Valid` for a genuine block that sits at another
/// height. That verdict does not come from the engine, so it stays out of
/// [`resolve_verdict_flip`] in both directions: the engine cannot revive the
/// row, and the binding error is not read back as replay divergence. The
/// proposer rule applies to signed rows only: a value-sync row's proposer was
/// never checked against the round.
///
/// A forensic [`InvalidPayload`] row names the block's proposer. Value sync
/// stores its row with no proposal signature, so re-validation updates the
/// verdict and the invalid-payload metric and does not write that record.
///
/// Blocks are loaded one at a time and only what `keep` returns for each
/// re-validated block is retained, so memory does not grow with the number of
/// blocks stored for the round.
#[allow(clippy::too_many_arguments)]
async fn validate_undecided_blocks<T>(
    height: Height,
    round: Round,
    previous_block: Option<&ExecutionBlock>,
    undecided_blocks: &impl UndecidedBlocksRepository,
    payload_validator: &impl PayloadValidator,
    invalid_payloads: &impl InvalidPayloadsRepository,
    metrics: &AppMetrics,
    keep: impl FnMut(&ConsensusBlock) -> T,
) -> eyre::Result<Vec<T>> {
    UndecidedRevalidation {
        height,
        round,
        previous_block,
        undecided_blocks,
        payload_validator,
        invalid_payloads,
        metrics,
    }
    .revalidate_all(keep)
    .await
}

/// Repositories and coordinates shared by one round's undecided-block re-validation.
struct UndecidedRevalidation<'a, U, V, I> {
    height: Height,
    round: Round,
    previous_block: Option<&'a ExecutionBlock>,
    undecided_blocks: &'a U,
    payload_validator: &'a V,
    invalid_payloads: &'a I,
    metrics: &'a AppMetrics,
}

impl<U, V, I> UndecidedRevalidation<'_, U, V, I>
where
    U: UndecidedBlocksRepository,
    V: PayloadValidator,
    I: InvalidPayloadsRepository,
{
    async fn revalidate_all<T>(
        &self,
        mut keep: impl FnMut(&ConsensusBlock) -> T,
    ) -> eyre::Result<Vec<T>> {
        let height = self.height;
        let round = self.round;
        let fetch_context = || {
            format!(
                "Failed to fetch undecided blocks for height {height} and round {round} \
                 from the state before sending them to execution client for validation"
            )
        };
        let block_hashes = self
            .undecided_blocks
            .get_hashes_by_round(height, round)
            .await
            .wrap_err_with(fetch_context)?;

        let mut kept = Vec::with_capacity(block_hashes.len());
        for block_hash in block_hashes {
            let Some(block) = self
                .undecided_blocks
                .get_by_round_and_hash(height, round, block_hash)
                .await
                .wrap_err_with(fetch_context)?
            else {
                continue;
            };
            kept.push(keep(&self.revalidate_one(block).await?));
        }
        Ok(kept)
    }

    /// Re-validates one undecided row: binding first, then the engine and flip policy.
    async fn revalidate_one(&self, mut block: ConsensusBlock) -> eyre::Result<ConsensusBlock> {
        let height = self.height;
        let round = self.round;
        let block_hash = block.self_reported_block_hash();
        let existing_validity = block.validity;

        info!(%height, %round, %block_hash, ?existing_validity, "Re-validating undecided block");

        if let Err(error) =
            check_block_binding(&block, self.previous_block, Self::proposer_check(&block))
        {
            warn!(
                %height, %round, %block_hash, ?existing_validity, reason = %error,
                "Undecided block breaks a binding rule; keeping it invalid",
            );

            self.correct_stored_valid_unbound(&mut block).await?;
            return Ok(block);
        }

        self.reconcile_engine(block_hash, existing_validity, &mut block)
            .await?;

        if !block.validity.is_valid() {
            warn!(%height, %round, %block_hash, "Undecided block is invalid");
        }

        Ok(block)
    }

    /// A row that still reads `Valid` but breaks the binding rules predates those
    /// rules. [`establish_block_validity`] counts the rejection and writes the
    /// forensic record when the proposer is attributable. A row that is already
    /// `Invalid` already carries both.
    async fn correct_stored_valid_unbound(&self, block: &mut ConsensusBlock) -> eyre::Result<()> {
        if !block.validity.is_valid() {
            return Ok(());
        }

        let verdict = establish_block_validity(
            self.payload_validator,
            block,
            self.previous_block,
            self.invalid_payloads,
            self.metrics,
            Self::payload_origin(block),
            Self::proposer_check(block),
        )
        .await?;

        // The caller already rejected this payload. The same inputs cannot pass
        // that check on the second call, so the engine is not asked.
        assert!(
            matches!(verdict, BlockVerdict::Unbound(_)),
            "binding check already failed for this payload"
        );

        block.validity = Validity::Invalid;
        let height = self.height;
        let round = self.round;
        let block_hash = block.self_reported_block_hash();
        self.undecided_blocks
            .store_undecided_block(block.clone())
            .await
            .wrap_err_with(|| {
                format!(
                    "Failed to store undecided block {block_hash} as Invalid after a \
                     binding rejection at height={height} round={round}"
                )
            })
    }

    /// Asks the engine again and reconciles the stored verdict with the fresh one.
    async fn reconcile_engine(
        &self,
        block_hash: BlockHash,
        existing_validity: Validity,
        block: &mut ConsensusBlock,
    ) -> eyre::Result<()> {
        let height = self.height;
        let round = self.round;
        let outcome = match validate_consensus_block(
            self.payload_validator,
            block,
            self.invalid_payloads,
            self.metrics,
            Self::payload_origin(block),
        )
        .await
        {
            Ok(validity) => VerdictOutcome::Deterministic(validity),
            Err(e) => {
                warn!(
                    %height, %round, %block_hash, ?existing_validity,
                    "Re-validation failed transiently; keeping existing verdict: {e:#}",
                );
                self.metrics.inc_transient_validation_errors_count(
                    TransientValidationSource::StartedRoundRevalidation,
                );
                VerdictOutcome::Transient
            }
        };

        match resolve_verdict_flip(existing_validity, outcome) {
            FlipResolution::KeepStored => {
                // Deterministic Valid -> Valid or Invalid -> Invalid: no change, no write.
                Ok(())
            }

            FlipResolution::AcceptFresh => {
                // Deterministic Invalid -> Valid: Malachite permits this and it can
                // revive a stuck chain. Persist the fresh verdict so the row matches.
                info!(
                    %height, %round, %block_hash,
                    from = ?existing_validity, to = ?Validity::Valid,
                    "Engine verdict flipped Invalid -> Valid on re-validation; accepting fresh verdict",
                );

                self.metrics
                    .inc_verdict_flip_count(VerdictFlip::InvalidToValid);
                block.validity = Validity::Valid;

                self.undecided_blocks
                    .store_undecided_block(block.clone())
                    .await
                    .wrap_err_with(|| {
                        format!(
                            "Failed to persist re-validated undecided block {block_hash} \
                             at height={height} round={round}"
                        )
                    })
            }

            FlipResolution::HaltAnomaly => {
                // Deterministic Valid -> Invalid: a block we previously accepted is
                // now rejected against the same parent state — replay divergence
                // (binary, chainspec/hardfork, or EL-state corruption). Do not
                // silently overwrite the verdict; fail-stop for operator
                // intervention. Recovery is via EL-fork tooling.
                error!(
                    %height, %round, %block_hash,
                    "🛑 Chain anomaly: engine flipped Valid -> Invalid on re-validation; halting",
                );

                self.metrics
                    .inc_verdict_flip_count(VerdictFlip::ValidToInvalid);

                Err(HaltAndWait::new(format!(
                    "deterministic Valid->Invalid verdict flip on re-validation \
                     at height={height} round={round} block_hash={block_hash}"
                ))
                .into())
            }
        }
    }

    /// Value sync leaves `signature` empty. Only a signed proposal earns a
    /// forensic record; that record names `proposer`.
    fn payload_origin(block: &ConsensusBlock) -> PayloadOrigin {
        if block.signature.is_some() {
            PayloadOrigin::Signed
        } else {
            PayloadOrigin::UnverifiedSync
        }
    }

    /// A signed row's `block.proposer` was checked against the round before the
    /// row was stored. A value-sync row's was not, so its proposer is not checked.
    fn proposer_check(block: &ConsensusBlock) -> ProposerCheck {
        match Self::payload_origin(block) {
            PayloadOrigin::Signed | PayloadOrigin::SelfBuilt => ProposerCheck::Enforce,
            PayloadOrigin::UnverifiedSync => ProposerCheck::Skip,
        }
    }
}

/// Atomically removes the pending proposal parts row and stores the undecided block.
/// This ensures that if the process fails, the parts are not lost.
async fn remove_pending_parts_and_store_undecided_block(
    store: &Store,
    key: PendingPartsRowKey,
    block: ConsensusBlock,
) -> eyre::Result<()> {
    let height = block.height;
    let round = block.round;
    let block_hash = block.self_reported_block_hash();

    store
        .remove_pending_parts_and_store_undecided_block(key, block)
        .await
        .wrap_err_with(|| {
            format!(
                "Failed to atomically remove pending parts and store undecided block at height={}, round={}, block_hash={}",
                height, round, block_hash
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::admission::testing::{real_snapshot, CapCheck};
    use crate::payload::{MockPayloadValidator, PayloadValidationResult};
    use crate::store::repositories::mocks::{
        MockInvalidPayloadsRepository, MockUndecidedBlocksRepository,
    };
    use alloy_rpc_types_engine::{PayloadStatus, PayloadStatusEnum};
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::payload::ArcPayload;
    use arc_consensus_types::payload::{ArcPayloadV1, EncryptedApsStateRoot};
    use arc_eth_engine::engine::{MockEngineAPI, MockEthereumAPI};

    use std::sync::{Arc, Mutex};

    use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, U256};
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use arbitrary::{Arbitrary, Unstructured};
    use arc_consensus_db::{DbMetrics, DbUpgrade};
    use arc_consensus_types::proposer::RoundRobin;
    use arc_consensus_types::{BlockHash, ProposalParts, Validator, ValueId, B256};
    use arc_signer::local::{LocalSigningProvider, PrivateKey};
    use bytesize::ByteSize;
    use malachitebft_core_types::Validity;
    use tempfile::tempdir;

    use crate::handlers::test_utils::{
        signed_parts_for_single_validator, signed_parts_without_data,
    };
    use crate::proposal_parts::make_proposal_parts;

    /// Serves `blocks` through the hash listing and per-block read that
    /// re-validation uses.
    fn serve_undecided(undecided: &mut MockUndecidedBlocksRepository, blocks: Vec<ConsensusBlock>) {
        let hashes = blocks
            .iter()
            .map(ConsensusBlock::self_reported_block_hash)
            .collect::<Vec<_>>();
        undecided
            .expect_get_hashes_by_round()
            .returning(move |_, _| Ok(hashes.clone()));
        undecided
            .expect_get_by_round_and_hash()
            .returning(move |_, _, block_hash| {
                Ok(blocks
                    .iter()
                    .find(|block| block.self_reported_block_hash() == block_hash)
                    .cloned())
            });
    }

    fn create_dummy_block(height: Height, round: Round, seed: u8) -> ConsensusBlock {
        let bytes = [seed; 1024];
        let mut u = Unstructured::new(&bytes);

        let proposer = Address::arbitrary(&mut u).unwrap();

        // The block number carries the height, so the block is bound to it.
        let mut execution_payload = ExecutionPayloadV3::arbitrary(&mut u).unwrap();
        execution_payload.payload_inner.payload_inner.block_number = height.as_u64();

        ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(execution_payload),
            signature: None,
        }
    }

    /// Same bytes as [`create_dummy_block`], with a proposal signature set.
    /// Re-validation writes a forensic record only for a signed row.
    fn create_signed_dummy_block(height: Height, round: Round, seed: u8) -> ConsensusBlock {
        let mut block = create_dummy_block(height, round, seed);
        block.signature = Some(arc_consensus_types::signing::Signature::test());
        block
    }

    async fn test_store() -> (Store, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let store = Store::open(
            dir.path().join("db"),
            DbMetrics::default(),
            DbUpgrade::Skip,
            ByteSize::mib(64),
        )
        .await
        .unwrap();
        (store, dir)
    }

    #[test]
    fn record_missed_rounds_counts_each_skipped_round() {
        // Advancing from a fresh height (previous round Nil) straight to round 3
        // means rounds 0, 1 and 2 were started but never decided: three missed
        // rounds, each attributed to that round's round-robin proposer. The round
        // that actually started (3) is not itself a miss.
        let keys: Vec<PrivateKey> = (0..4)
            .map(|_| PrivateKey::generate(rand::rngs::OsRng))
            .collect();
        let validator_set =
            ValidatorSet::new(keys.iter().map(|k| Validator::new(k.public_key(), 1)));
        let selector = RoundRobin;
        let height = Height::new(1);
        let metrics = AppMetrics::default();

        record_missed_rounds(
            &metrics,
            &selector,
            &validator_set,
            height,
            Round::Nil,
            Round::new(3),
        );

        // At height 1 the round-robin index is `round % 4`, so rounds 0..=3 map to
        // four distinct proposers; assert exactly one increment per skipped round.
        for missed in [Round::new(0), Round::new(1), Round::new(2)] {
            let proposer = selector
                .select_proposer(&validator_set, height, missed)
                .address;
            assert_eq!(
                metrics.get_consensus_round_missed_count(proposer),
                1,
                "round {missed} should be counted once against its proposer",
            );
        }

        let started = selector
            .select_proposer(&validator_set, height, Round::new(3))
            .address;
        assert_eq!(
            metrics.get_consensus_round_missed_count(started),
            0,
            "the round that actually started is not a missed round",
        );
    }

    #[test]
    fn record_missed_rounds_starting_round_zero_is_noop() {
        // Starting round 0 of a fresh height (previous round Nil) skips nothing.
        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator_set = ValidatorSet::new(vec![Validator::new(signing_key.public_key(), 1)]);
        let selector = RoundRobin;
        let height = Height::new(1);
        let metrics = AppMetrics::default();

        record_missed_rounds(
            &metrics,
            &selector,
            &validator_set,
            height,
            Round::Nil,
            Round::new(0),
        );

        let proposer = selector
            .select_proposer(&validator_set, height, Round::new(0))
            .address;
        assert_eq!(
            metrics.get_consensus_round_missed_count(proposer),
            0,
            "no round is skipped when starting at round 0",
        );
    }

    #[test]
    fn record_missed_rounds_same_round_is_noop() {
        // prev_round == new_round exercises the `missed_round < new_round` loop
        // boundary: re-entering the current round counts nothing.
        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator_set = ValidatorSet::new(vec![Validator::new(signing_key.public_key(), 1)]);
        let selector = RoundRobin;
        let height = Height::new(1);
        let metrics = AppMetrics::default();

        record_missed_rounds(
            &metrics,
            &selector,
            &validator_set,
            height,
            Round::new(2),
            Round::new(2),
        );

        let proposer = selector
            .select_proposer(&validator_set, height, Round::new(2))
            .address;
        assert_eq!(
            metrics.get_consensus_round_missed_count(proposer),
            0,
            "re-entering the same round is not a miss",
        );
    }

    #[tokio::test]
    async fn validate_undecided_blocks_all_valid() {
        // Stored rows already reflect a real Valid verdict from
        // process_pending_proposal_parts, so re-validation that returns Valid
        // does not write anything back.
        let height = Height::new(1);
        let round = Round::new(0);

        let block1 = create_dummy_block(height, round, 0x11);
        let block2 = create_dummy_block(height, round, 0x22);
        let blocks = vec![block1, block2];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(2)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|b| b.validity == Validity::Valid));
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    #[tokio::test]
    async fn validate_undecided_blocks_records_no_timestamp_skew() {
        // Re-validation re-reads blocks that were already observed when their
        // parts arrived, and it runs on every round start. Recording here would
        // double-count those proposals and, after a restart, contribute the age
        // of a stored block rather than the proposer's clock offset.
        let height = Height::new(1);
        let round = Round::new(0);

        let blocks = vec![create_dummy_block(height, round, 0x11)];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(result.len(), 1, "the block should still be re-validated");
        assert!(
            !metrics.has_proposed_timestamp_skew_observations(),
            "undecided-block re-validation must not record proposed-timestamp skew",
        );
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_records_timestamp_skew() {
        // Counterpart to the exclusion above: parts buffered for a future height
        // or round are stored without validation, so this is the only place
        // their proposer's timestamp is ever observed.
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (parts, _block_hash) =
            signed_parts_for_single_validator(height, round, &signing_key, 0xAA).await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads.expect_append().times(0);

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("validate-and-insert should succeed");

        assert!(
            metrics.has_proposed_timestamp_skew_observations(),
            "assembling buffered parts is the only observation point for those proposals",
        );
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_skips_skew_for_stored_reproposal() {
        // A restreamed re-proposal re-assembles a block already held as
        // undecided; the buffered-parts path must skip it, like the received
        // path, so hold time is not recorded as the proposer's clock skew.
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (parts, _block_hash) =
            signed_parts_for_single_validator(height, round, &signing_key, 0xAA).await;

        // The block is already undecided, as it would be after this node first
        // assembled and stored it.
        let block = assemble_block_from_parts(&parts).unwrap();
        store.store_undecided_block(block).await.unwrap();

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads.expect_append().times(0);

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("validate-and-insert should succeed");

        assert!(
            !metrics.has_proposed_timestamp_skew_observations(),
            "a re-proposal already held as undecided must not record a second skew sample",
        );
    }

    #[tokio::test]
    async fn validate_undecided_blocks_valid_to_invalid_halts() {
        // A deterministic Valid -> Invalid flip on re-validation is a chain
        // anomaly: the node must fail-stop (HaltAndWait) rather than silently
        // overwrite the verdict. No re-store happens.
        let height = Height::new(1);
        let round = Round::new(0);

        let block = create_signed_dummy_block(height, round, 0x11);
        let blocks = vec![block];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(1).returning(|_| {
            Ok(PayloadValidationResult::Invalid {
                reason: "bad block".into(),
            })
        });

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(1).returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let err = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect_err("Valid -> Invalid flip should halt");

        assert!(
            err.downcast_ref::<HaltAndWait>().is_some(),
            "error should be a HaltAndWait, got: {err:#}",
        );
        assert_eq!(
            metrics.get_verdict_flip_count(VerdictFlip::ValidToInvalid),
            1
        );
    }

    #[tokio::test]
    async fn validate_undecided_blocks_empty() {
        let height = Height::new(1);
        let round = Round::new(0);

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, vec![]);

        let validator = MockPayloadValidator::new();
        let invalid = MockInvalidPayloadsRepository::new();

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert!(result.is_empty());
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    #[tokio::test]
    async fn validate_undecided_blocks_skips_a_block_gone_after_listing() {
        let height = Height::new(1);
        let round = Round::new(0);

        let kept = create_dummy_block(height, round, 0x11);
        let gone = create_dummy_block(height, round, 0x22);

        let mut undecided = MockUndecidedBlocksRepository::new();
        let hashes = vec![
            gone.self_reported_block_hash(),
            kept.self_reported_block_hash(),
        ];
        undecided
            .expect_get_hashes_by_round()
            .returning(move |_, _| Ok(hashes.clone()));
        let served = kept.clone();
        undecided
            .expect_get_by_round_and_hash()
            .returning(move |_, _, block_hash| {
                Ok((block_hash == served.self_reported_block_hash()).then(|| served.clone()))
            });
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));
        let invalid = MockInvalidPayloadsRepository::new();

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::self_reported_block_hash,
        )
        .await
        .expect("a block removed after listing is skipped, not an error");

        assert_eq!(result, vec![kept.self_reported_block_hash()]);
    }

    /// Each block is read only after the previous one is re-validated; loading
    /// every block of the round first would break this call order.
    #[tokio::test]
    async fn validate_undecided_blocks_reads_each_block_only_when_its_turn_comes() {
        let height = Height::new(1);
        let round = Round::new(0);

        let blocks = vec![
            create_dummy_block(height, round, 0x11),
            create_dummy_block(height, round, 0x22),
        ];
        let hashes = blocks
            .iter()
            .map(ConsensusBlock::self_reported_block_hash)
            .collect::<Vec<_>>();

        let mut sequence = mockall::Sequence::new();
        let mut undecided = MockUndecidedBlocksRepository::new();
        let mut validator = MockPayloadValidator::new();
        let listed = hashes.clone();
        undecided
            .expect_get_hashes_by_round()
            .times(1)
            .in_sequence(&mut sequence)
            .return_once(move |_, _| Ok(listed));
        for block in blocks {
            let block_hash = block.self_reported_block_hash();
            undecided
                .expect_get_by_round_and_hash()
                .withf(move |_, _, hash| *hash == block_hash)
                .times(1)
                .in_sequence(&mut sequence)
                .return_once(move |_, _, _| Ok(Some(block)));
            validator
                .expect_validate_payload()
                .times(1)
                .in_sequence(&mut sequence)
                .returning(|_| Ok(PayloadValidationResult::Valid));
        }
        undecided.expect_store_undecided_block().times(0);
        let invalid = MockInvalidPayloadsRepository::new();

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::self_reported_block_hash,
        )
        .await
        .expect("re-validation should succeed");

        assert_eq!(result, hashes);
    }

    #[tokio::test]
    async fn validate_undecided_blocks_repository_error() {
        let height = Height::new(1);
        let round = Round::new(0);

        let mut undecided = MockUndecidedBlocksRepository::new();
        undecided
            .expect_get_hashes_by_round()
            .returning(|_, _| Err(std::io::Error::other("DB connection failed")));

        let validator = MockPayloadValidator::new();
        let invalid = MockInvalidPayloadsRepository::new();

        let metrics = AppMetrics::default();
        let err = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect_err("should propagate repository error");

        assert!(
            err.to_string().contains("Failed to fetch undecided blocks"),
            "error should describe the failure, got: {err}",
        );
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    #[tokio::test]
    async fn validate_undecided_blocks_validation_error_keeps_existing_verdict() {
        // When the engine call fails transiently during re-validation we keep
        // the stored row's existing verdict. The row already reflects a real
        // engine verdict set at insertion time by process_pending_proposal_parts,
        // so a momentary outage must not flip it.
        let height = Height::new(1);
        let round = Round::new(0);

        let block1 = create_dummy_block(height, round, 0x11);
        let block2 = create_dummy_block(height, round, 0x22);
        let blocks = vec![block1, block2];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);

        // Neither block triggers a store: the errored block keeps its verdict
        // (no write), the successful one re-validates to the same verdict (no write).
        undecided.expect_store_undecided_block().times(0);

        let mut call_count = 0usize;
        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(2)
            .returning(move |_| {
                call_count += 1;
                if call_count == 1 {
                    Err(eyre::eyre!("engine down"))
                } else {
                    Ok(PayloadValidationResult::Valid)
                }
            });

        // Engine `Err` is not a verdict, so no forensic record is written.
        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed despite one block erroring");

        assert_eq!(result.len(), 2, "both blocks should be returned");
        assert_eq!(
            result[0].validity,
            Validity::Valid,
            "errored block keeps its existing Valid verdict — not flipped to Invalid",
        );
        assert_eq!(result[1].validity, Validity::Valid);
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
        assert_eq!(
            metrics.get_transient_validation_errors_count_by_source(
                TransientValidationSource::StartedRoundRevalidation
            ),
            1,
        );
    }

    #[tokio::test]
    async fn validate_undecided_blocks_invalid_to_valid_accepts_and_persists() {
        // A deterministic Invalid -> Valid flip is permitted: accept the fresh
        // Valid verdict and persist it.
        let height = Height::new(1);
        let round = Round::new(0);

        let mut block = create_dummy_block(height, round, 0x44);
        block.validity = Validity::Invalid;
        let blocks = vec![block];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        let persisted = Arc::new(Mutex::new(Vec::<Validity>::new()));
        let persisted_clone = Arc::clone(&persisted);
        undecided
            .expect_store_undecided_block()
            .times(1)
            .returning(move |b| {
                persisted_clone.lock().unwrap().push(b.validity);
                Ok(())
            });

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("Invalid -> Valid flip should succeed");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].validity, Validity::Valid);
        assert_eq!(*persisted.lock().unwrap(), vec![Validity::Valid]);
        assert_eq!(
            metrics.get_verdict_flip_count(VerdictFlip::InvalidToValid),
            1
        );
    }

    #[tokio::test]
    async fn validate_undecided_blocks_invalid_to_invalid_keeps() {
        // Verdicts match (Invalid -> Invalid): no re-store, no flip recorded.
        let height = Height::new(1);
        let round = Round::new(0);

        let mut block = create_signed_dummy_block(height, round, 0x55);
        block.validity = Validity::Invalid;
        let blocks = vec![block];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(1).returning(|_| {
            Ok(PayloadValidationResult::Invalid {
                reason: "still bad".into(),
            })
        });

        // A signed row still gets a forensic record on an Invalid verdict.
        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(1).returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].validity, Validity::Invalid);
        assert_eq!(
            metrics.get_verdict_flip_count(VerdictFlip::ValidToInvalid),
            0
        );
        assert_eq!(
            metrics.get_verdict_flip_count(VerdictFlip::InvalidToValid),
            0
        );
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    /// Value sync stores the row with no proposal signature. Re-validation still
    /// counts the rejection and does not write a forensic record.
    #[tokio::test]
    async fn validate_undecided_blocks_unsigned_invalid_skips_forensic_record() {
        let height = Height::new(1);
        let round = Round::new(0);

        let mut block = create_dummy_block(height, round, 0x55);
        block.validity = Validity::Invalid;
        let blocks = vec![block];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(1).returning(|_| {
            Ok(PayloadValidationResult::Invalid {
                reason: "still bad".into(),
            })
        });

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].validity, Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    #[tokio::test]
    async fn validate_undecided_blocks_invalid_transient_keeps_existing() {
        // Stored Invalid + transient engine error: keep the Invalid verdict, no
        // re-store, no flip recorded.
        let height = Height::new(1);
        let round = Round::new(0);

        let mut block = create_dummy_block(height, round, 0x66);
        block.validity = Validity::Invalid;
        let blocks = vec![block];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Err(eyre::eyre!("engine down")));

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let result = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("transient error should not fail");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].validity, Validity::Invalid);
        assert_eq!(
            metrics.get_verdict_flip_count(VerdictFlip::InvalidToValid),
            0
        );
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_increments_on_assembly_failure() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let parts = signed_parts_without_data(height, round, &signing_key).await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        // Assembly fails before validation, so the engine is never called.
        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().times(0);
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads.expect_append().times(0);

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("should handle assembly failure gracefully");

        assert_eq!(metrics.get_invalid_payloads_count(), 1);

        let remaining = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert!(
            remaining.is_empty(),
            "parts that can never assemble must be removed from pending"
        );
    }

    /// Parts whose proposer does not match the round's expected proposer can
    /// never become valid, so they are dropped from the pending table.
    #[tokio::test]
    async fn process_pending_proposal_parts_removes_pending_on_wrong_proposer() {
        let (store, _dir) = test_store().await;

        let validator_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(validator_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        // Parts signed by a key outside the validator set.
        let foreign_key = PrivateKey::generate(rand::rngs::OsRng);
        let height = Height::new(1);
        let round = Round::new(0);
        let (parts, _block_hash) =
            signed_parts_for_single_validator(height, round, &foreign_key, 0xEE).await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        // Rejected before assembly, so neither the engine nor forensics are reached.
        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().times(0);
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads.expect_append().times(0);

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("should handle a non-proposer's parts gracefully");

        let remaining = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert!(
            remaining.is_empty(),
            "parts from a non-proposer must be removed from pending"
        );
        assert_eq!(
            metrics.get_invalid_payloads_count(),
            0,
            "the proposer check must reject, not the assembly arm"
        );
    }

    /// Builds a payload whose contents vary with `seed` and whose self-reported
    /// hash is canonical for those contents.
    fn canonical_payload(payload_height: u64, seed: u8) -> ArcPayload {
        let mut inner = ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::ZERO,
                    fee_recipient: AlloyAddress::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::repeat_byte(seed),
                    block_number: payload_height,
                    gas_limit: 30_000_000,
                    gas_used: 0,
                    timestamp: 1_000,
                    extra_data: AlloyBytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::ZERO,
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        };
        inner.payload_inner.payload_inner.block_hash = ArcPayload::Legacy(inner.clone())
            .canonical_block_hash()
            .expect("test payload must have a canonical hash");
        ArcPayload::Legacy(inner)
    }

    /// Like [`signed_parts_for_single_validator`], but the payload's
    /// self-reported hash is canonical for its contents unless
    /// `self_reported_hash` overrides it. Needed wherever a test depends on
    /// canonicality, which an `Arbitrary` payload cannot provide.
    async fn canonical_parts_for_single_validator(
        height: Height,
        round: Round,
        signing_key: &PrivateKey,
        seed: u8,
        self_reported_hash: Option<arc_consensus_types::BlockHash>,
    ) -> (ProposalParts, arc_consensus_types::BlockHash) {
        canonical_parts_with_payload_height(
            height,
            height.as_u64(),
            round,
            signing_key,
            seed,
            self_reported_hash,
        )
        .await
    }

    /// Canonical counterpart of [`signed_parts_with_payload_height`]: the
    /// payload reports `payload_height` as its block number while its hash stays
    /// canonical, so a binding defect is not confounded with a forged hash.
    async fn canonical_parts_with_payload_height(
        height: Height,
        payload_height: u64,
        round: Round,
        signing_key: &PrivateKey,
        seed: u8,
        self_reported_hash: Option<arc_consensus_types::BlockHash>,
    ) -> (ProposalParts, arc_consensus_types::BlockHash) {
        let proposer = Address::from_public_key(&signing_key.public_key());
        let mut execution_payload = canonical_payload(payload_height, seed);
        if let Some(hash) = self_reported_hash {
            let ArcPayload::Legacy(inner) = &mut execution_payload else {
                unreachable!("canonical_payload returns a legacy payload")
            };
            inner.payload_inner.payload_inner.block_hash = hash;
        }
        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload,
            signature: None,
        };
        let block_hash = block.self_reported_block_hash();

        let provider = LocalSigningProvider::new(signing_key.clone());
        let (raw_parts, _sig) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        (ProposalParts::new(raw_parts).unwrap(), block_hash)
    }

    /// Canonical V1 counterpart of [`canonical_parts_for_single_validator`]: the
    /// block's proposer is the signer (the round proposer), but the V1 header
    /// commits `committed_proposer`. Drives the proposer-binding rule.
    #[cfg(feature = "payload-v1")]
    async fn canonical_v1_parts_committing_proposer(
        height: Height,
        round: Round,
        signing_key: &PrivateKey,
        seed: u8,
        committed_proposer: Address,
    ) -> (ProposalParts, arc_consensus_types::BlockHash) {
        let proposer = Address::from_public_key(&signing_key.public_key());

        let ArcPayload::Legacy(inner) = canonical_payload(height.as_u64(), seed) else {
            unreachable!("canonical_payload returns a legacy payload")
        };
        let mut execution_payload = ArcPayload::V1(ArcPayloadV1::new(
            inner,
            ArcHeaderFieldsV1 {
                height: height.as_u64(),
                fork_id: 0,
                timestamp_nanos: 0,
                proposer: committed_proposer,
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::ZERO,
            },
        ));
        let canonical = execution_payload
            .canonical_block_hash()
            .expect("a V1 payload must have a canonical hash");
        if let ArcPayload::V1(v) = &mut execution_payload {
            v.inner.payload_inner.payload_inner.block_hash = canonical;
        }

        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload,
            signature: None,
        };
        let block_hash = block.self_reported_block_hash();

        let provider = LocalSigningProvider::new(signing_key.clone());
        let (raw_parts, _sig) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        (ProposalParts::new(raw_parts).unwrap(), block_hash)
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_inserts_valid_block_and_clears_pending() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (parts, block_hash) =
            signed_parts_for_single_validator(height, round, &signing_key, 0xAA).await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads.expect_append().times(0);

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("validate-and-insert should succeed");

        let stored = store
            .get_undecided_block(height, round, block_hash)
            .await
            .unwrap()
            .expect("undecided block should be stored");
        assert_eq!(stored.validity, Validity::Valid);

        let remaining = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert!(remaining.is_empty(), "pending parts must be removed");
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    /// One validator's signed parts at (`height`, `round`): those for `held` are
    /// stored as undecided blocks, those for `pending` in the pending table.
    /// Returns the pending keys and their block hashes.
    async fn held_and_pending(
        store: &Store,
        signing_key: &PrivateKey,
        height: Height,
        round: Round,
        held: &[u8],
        pending: &[u8],
    ) -> Vec<(PendingPartsRowKey, BlockHash)> {
        let mut hashes = std::collections::BTreeSet::new();
        for seed in held {
            let (parts, block_hash) =
                signed_parts_for_single_validator(height, round, signing_key, *seed).await;
            assert!(hashes.insert(block_hash), "seeds must give distinct values");
            let block = assemble_block_from_parts(&parts).unwrap();
            store.store_undecided_block(block).await.unwrap();
        }
        let mut keys = Vec::new();
        for seed in pending {
            let (parts, block_hash) =
                signed_parts_for_single_validator(height, round, signing_key, *seed).await;
            assert!(hashes.insert(block_hash), "seeds must give distinct values");
            store
                .store_pending_proposal_parts(parts.clone(), 100, height)
                .await
                .unwrap();
            keys.push((parts.pending_key(), block_hash));
        }
        keys
    }

    fn single_validator() -> (PrivateKey, ValidatorSet) {
        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator_set = ValidatorSet::new(vec![Validator::new(signing_key.public_key(), 1)]);
        (signing_key, validator_set)
    }

    fn validator_accepting(times: usize) -> MockPayloadValidator {
        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(times)
            .returning(|_| Ok(PayloadValidationResult::Valid));
        payload_validator
    }

    /// Two values are held for the round, so a pending third one is past the cap:
    /// its row is removed without an engine call and nothing is stored for it.
    #[tokio::test]
    async fn process_pending_proposal_parts_removes_a_value_consensus_would_not_keep() {
        let (store, _dir) = test_store().await;
        let (signing_key, validator_set) = single_validator();
        let (height, round) = (Height::new(1), Round::new(0));
        let pending =
            held_and_pending(&store, &signing_key, height, round, &[0x22, 0x44], &[0x66]).await;
        let metrics = AppMetrics::default();
        let mut gate = ValueGate::seeded(Box::new(CapCheck::at(height, 2)), &store, height)
            .await
            .unwrap();
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads.expect_append().times(0);

        process_pending_proposal_parts(
            &store,
            vec![pending[0].0],
            height,
            round,
            &validator_set,
            &RoundRobin,
            &validator_accepting(0),
            &invalid_payloads,
            &metrics,
            None,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(store
            .get_undecided_block(height, round, pending[0].1)
            .await
            .unwrap()
            .is_none());
        assert!(
            store
                .get_pending_proposal_parts_keys(height, round)
                .await
                .unwrap()
                .is_empty(),
            "the refused row must be removed"
        );
        assert_eq!(
            metrics.get_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending
            ),
            1
        );
    }

    /// A pending value consensus keeps past the cap, through a polka or a matching
    /// entry at another round, is validated and moved to the undecided table.
    #[tokio::test]
    async fn process_pending_proposal_parts_promotes_a_value_consensus_keeps_beyond_the_cap() {
        let (store, _dir) = test_store().await;
        let (signing_key, validator_set) = single_validator();
        let (height, round) = (Height::new(1), Round::new(0));
        let pending =
            held_and_pending(&store, &signing_key, height, round, &[0x22, 0x44], &[0x66]).await;
        let metrics = AppMetrics::default();
        let mut check = CapCheck::at(height, 2);
        check.beyond_cap.insert(ValueId::new(pending[0].1));
        let mut gate = ValueGate::seeded(Box::new(check), &store, height)
            .await
            .unwrap();

        process_pending_proposal_parts(
            &store,
            vec![pending[0].0],
            height,
            round,
            &validator_set,
            &RoundRobin,
            &validator_accepting(1),
            &MockInvalidPayloadsRepository::new(),
            &metrics,
            None,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(store
            .get_undecided_block(height, round, pending[0].1)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            metrics.get_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending
            ),
            0
        );
    }

    /// Values promoted at one round start are checked against the cap together:
    /// with room for one, the first is promoted and the second removed.
    #[tokio::test]
    async fn process_pending_proposal_parts_checks_promoted_values_against_the_cap_together() {
        let (store, _dir) = test_store().await;
        let (signing_key, validator_set) = single_validator();
        let (height, round) = (Height::new(1), Round::new(0));
        let pending =
            held_and_pending(&store, &signing_key, height, round, &[], &[0x66, 0x88]).await;
        let metrics = AppMetrics::default();
        let mut gate = ValueGate::seeded(Box::new(CapCheck::at(height, 1)), &store, height)
            .await
            .unwrap();

        process_pending_proposal_parts(
            &store,
            pending.iter().map(|(key, _)| *key).collect(),
            height,
            round,
            &validator_set,
            &RoundRobin,
            &validator_accepting(1),
            &MockInvalidPayloadsRepository::new(),
            &metrics,
            None,
            &mut gate,
        )
        .await
        .unwrap();

        let stored = store.get_undecided_block_keys(height).await.unwrap();
        assert_eq!(stored, vec![(round, pending[0].1)]);
        assert!(store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            metrics.get_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending
            ),
            1
        );
    }

    /// Against consensus's own snapshot, a pending third value for a round that
    /// already holds two is removed without an engine call.
    #[tokio::test]
    async fn process_pending_proposal_parts_removes_a_third_value_at_the_real_cap() {
        let (store, _dir) = test_store().await;
        let (signing_key, validator_set) = single_validator();
        let (height, round) = (Height::new(1), Round::new(0));
        let pending =
            held_and_pending(&store, &signing_key, height, round, &[0x22, 0x44], &[0x66]).await;
        let metrics = AppMetrics::default();
        let snapshot = real_snapshot(height, &validator_set, &[]);
        let mut gate = ValueGate::seeded(Box::new(snapshot), &store, height)
            .await
            .unwrap();

        process_pending_proposal_parts(
            &store,
            vec![pending[0].0],
            height,
            round,
            &validator_set,
            &RoundRobin,
            &validator_accepting(0),
            &MockInvalidPayloadsRepository::new(),
            &metrics,
            None,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            metrics.get_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending
            ),
            1
        );
    }

    /// A pending value with a polka in consensus's own snapshot is kept past a
    /// full round, so it is validated and promoted. The polka names the value id
    /// the block hands to consensus.
    #[tokio::test]
    async fn process_pending_proposal_parts_promotes_a_value_with_a_real_polka_beyond_the_cap() {
        let (store, _dir) = test_store().await;
        let (signing_key, validator_set) = single_validator();
        let (height, round) = (Height::new(1), Round::new(0));
        let pending =
            held_and_pending(&store, &signing_key, height, round, &[0x22, 0x44], &[0x66]).await;
        let (parts, _) = signed_parts_for_single_validator(height, round, &signing_key, 0x66).await;
        let value_id = assemble_block_from_parts(&parts)
            .unwrap()
            .to_proposed_value_with_validity(Validity::Valid)
            .value
            .id();
        let metrics = AppMetrics::default();
        let snapshot = real_snapshot(height, &validator_set, &[(round, value_id)]);
        let mut gate = ValueGate::seeded(Box::new(snapshot), &store, height)
            .await
            .unwrap();

        process_pending_proposal_parts(
            &store,
            vec![pending[0].0],
            height,
            round,
            &validator_set,
            &RoundRobin,
            &validator_accepting(1),
            &MockInvalidPayloadsRepository::new(),
            &metrics,
            None,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(store
            .get_undecided_block(height, round, pending[0].1)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            metrics.get_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending
            ),
            0
        );
    }

    /// Against consensus's own snapshot, a pending value held at round 0 is kept
    /// past a full round 1, so it is validated and promoted, while a fresh value
    /// pending at round 1 is removed.
    #[tokio::test]
    async fn process_pending_proposal_parts_promotes_a_value_held_at_another_round() {
        let (store, _dir) = test_store().await;
        let (signing_key, validator_set) = single_validator();
        let (height, round) = (Height::new(1), Round::new(1));
        held_and_pending(&store, &signing_key, height, Round::new(0), &[0x66], &[]).await;
        let pending = held_and_pending(
            &store,
            &signing_key,
            height,
            round,
            &[0x22, 0x44],
            &[0x66, 0x88],
        )
        .await;
        let metrics = AppMetrics::default();
        let snapshot = real_snapshot(height, &validator_set, &[]);
        let mut gate = ValueGate::seeded(Box::new(snapshot), &store, height)
            .await
            .unwrap();

        process_pending_proposal_parts(
            &store,
            pending.iter().map(|(key, _)| *key).collect(),
            height,
            round,
            &validator_set,
            &RoundRobin,
            &validator_accepting(1),
            &MockInvalidPayloadsRepository::new(),
            &metrics,
            None,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(store
            .get_undecided_block(height, round, pending[0].1)
            .await
            .unwrap()
            .is_some());
        assert!(store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            metrics.get_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending
            ),
            1
        );
    }

    /// A value that hits a transient engine error is not stored, so it must not
    /// take the slot of a later row consensus would keep: that row is promoted
    /// and the first one stays pending for a later attempt.
    #[tokio::test]
    async fn process_pending_proposal_parts_transient_error_leaves_the_slot_to_a_later_row() {
        let (store, _dir) = test_store().await;
        let (signing_key, validator_set) = single_validator();
        let (height, round) = (Height::new(1), Round::new(0));
        let pending =
            held_and_pending(&store, &signing_key, height, round, &[0x22], &[0x66, 0x88]).await;
        let metrics = AppMetrics::default();
        let mut gate = ValueGate::seeded(Box::new(CapCheck::at(height, 2)), &store, height)
            .await
            .unwrap();

        let mut payload_validator = MockPayloadValidator::new();
        let mut calls = 0;
        payload_validator
            .expect_validate_payload()
            .times(2)
            .returning(move |_| {
                calls += 1;
                if calls == 1 {
                    Err(eyre::eyre!("engine unavailable"))
                } else {
                    Ok(PayloadValidationResult::Valid)
                }
            });

        process_pending_proposal_parts(
            &store,
            pending.iter().map(|(key, _)| *key).collect(),
            height,
            round,
            &validator_set,
            &RoundRobin,
            &payload_validator,
            &MockInvalidPayloadsRepository::new(),
            &metrics,
            None,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(
            store
                .get_undecided_block(height, round, pending[1].1)
                .await
                .unwrap()
                .is_some(),
            "the later row must be promoted"
        );
        assert_eq!(
            store
                .get_pending_proposal_parts_keys(height, round)
                .await
                .unwrap(),
            vec![pending[0].0],
            "the row that hit the transient error stays pending"
        );
        assert_eq!(
            metrics.get_value_admission_refused_count(
                ValueAdmissionRefusalSource::StartedRoundPending
            ),
            0
        );
    }

    /// Accepts the first `accept` payloads, then never answers: the node dying
    /// while the engine validates the next row.
    struct StallAfter {
        accept: usize,
        calls: Mutex<usize>,
        stalled: tokio::sync::Notify,
    }

    impl PayloadValidator for StallAfter {
        async fn validate_payload(
            &self,
            _payload: &ArcPayload,
        ) -> eyre::Result<PayloadValidationResult> {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call > self.accept {
                self.stalled.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(PayloadValidationResult::Valid)
        }
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_interrupted_pass_keeps_only_unreached_rows() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        for seed in [0x11, 0x22, 0x33] {
            let (parts, _) =
                signed_parts_for_single_validator(height, round, &signing_key, seed).await;
            store
                .store_pending_proposal_parts(parts, 100, height)
                .await
                .unwrap();
        }
        let keys = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert_eq!(keys.len(), 3);

        let selector = RoundRobin;
        let metrics = AppMetrics::default();
        let payload_validator = StallAfter {
            accept: 1,
            calls: Mutex::new(0),
            stalled: tokio::sync::Notify::new(),
        };
        let invalid_payloads = MockInvalidPayloadsRepository::new();
        let mut gate = ValueGate::admitting_everything(height);

        tokio::select! {
            _ = process_pending_proposal_parts(
                &store,
                keys.clone(),
                height,
                round,
                &validator_set,
                &selector,
                &payload_validator,
                &invalid_payloads,
                &metrics,
                None,
                &mut gate,
            ) => panic!("the pass must stall on the second row"),
            _ = payload_validator.stalled.notified() => {}
        }

        let remaining = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert_eq!(
            remaining,
            keys[1..],
            "only the row handled before the interruption is gone"
        );
        let undecided = store.get_undecided_blocks(height, round).await.unwrap();
        assert_eq!(undecided.len(), 1, "the handled row moved to undecided");
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_skips_a_row_gone_after_listing() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (kept, kept_hash) =
            signed_parts_for_single_validator(height, round, &signing_key, 0x11).await;
        let (gone, _) = signed_parts_for_single_validator(height, round, &signing_key, 0x22).await;
        for parts in [&kept, &gone] {
            store
                .store_pending_proposal_parts(parts.clone(), 100, height)
                .await
                .unwrap();
        }
        let keys = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        store
            .remove_pending_proposal_parts(gone.pending_key())
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();
        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));
        let invalid_payloads = MockInvalidPayloadsRepository::new();

        process_pending_proposal_parts(
            &store,
            keys,
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("a row removed after listing is skipped, not an error");

        assert!(store
            .get_undecided_block(height, round, kept_hash)
            .await
            .unwrap()
            .is_some());
        assert!(store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap()
            .is_empty());
    }

    /// Accepts every payload and, on its first call, removes `doomed` from the
    /// pending table: a row that disappears while an earlier row is validated.
    struct RemoveOnFirstCall {
        store: Store,
        doomed: Mutex<Option<PendingPartsRowKey>>,
        calls: Mutex<usize>,
    }

    impl PayloadValidator for RemoveOnFirstCall {
        async fn validate_payload(
            &self,
            _payload: &ArcPayload,
        ) -> eyre::Result<PayloadValidationResult> {
            *self.calls.lock().unwrap() += 1;
            let doomed = self.doomed.lock().unwrap().take();
            if let Some(key) = doomed {
                self.store.remove_pending_proposal_parts(key).await?;
            }
            Ok(PayloadValidationResult::Valid)
        }
    }

    /// A row is read only when its turn comes, so one removed while an earlier
    /// row is being validated is never validated. A pass that loaded every row
    /// up front would still validate it from memory.
    #[tokio::test]
    async fn process_pending_proposal_parts_reads_each_row_only_when_its_turn_comes() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        for seed in [0x11, 0x22, 0x33] {
            let (parts, _) =
                canonical_parts_for_single_validator(height, round, &signing_key, seed, None).await;
            store
                .store_pending_proposal_parts(parts, 100, height)
                .await
                .unwrap();
        }
        let keys = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert_eq!(keys.len(), 3);

        let selector = RoundRobin;
        let metrics = AppMetrics::default();
        let payload_validator = RemoveOnFirstCall {
            store: store.clone(),
            doomed: Mutex::new(keys.last().copied()),
            calls: Mutex::new(0),
        };
        let invalid_payloads = MockInvalidPayloadsRepository::new();

        process_pending_proposal_parts(
            &store,
            keys,
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("a row removed mid-pass is skipped, not an error");

        assert_eq!(
            *payload_validator.calls.lock().unwrap(),
            2,
            "the row removed mid-pass must not reach the engine"
        );
        let undecided = store.get_undecided_blocks(height, round).await.unwrap();
        assert_eq!(undecided.len(), 2);
        assert!(store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap()
            .is_empty());
    }

    /// The whole round-start sequence, which is where a rejection has to survive:
    /// `process_pending_proposal_parts` writes the binding verdict, and
    /// `validate_undecided_blocks` reads the same row back two statements later.
    /// The engine answers `VALID` here, because the payload is a genuine block
    /// that sits at another height. Consensus must still receive `Invalid`.
    #[tokio::test]
    async fn fetch_and_process_pending_proposals_keeps_an_unbound_payload_invalid() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(11);
        let round = Round::new(0);
        let (parts, _block_hash) =
            canonical_parts_with_payload_height(height, 5, round, &signing_key, 0xAA, None).await;

        store
            .store_pending_proposal_parts(parts, 100, height)
            .await
            .unwrap();

        let mut engine_mock = MockEngineAPI::new();
        engine_mock.expect_new_payload().returning(|_, _, _, _| {
            Ok(PayloadStatus {
                status: PayloadStatusEnum::Valid,
                latest_valid_hash: None,
            })
        });
        let engine = Engine::new(Box::new(engine_mock), Box::new(MockEthereumAPI::new()));

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let proposals = fetch_and_process_pending_proposals(
            height,
            round,
            &validator_set,
            &selector,
            &store,
            &engine,
            &metrics,
            None,
            Box::new(CapCheck::default()),
        )
        .await
        .expect("round start should succeed");

        assert_eq!(proposals.len(), 1);
        assert_eq!(
            proposals[0].validity,
            Validity::Invalid,
            "the engine verdict must not revive a binding rejection",
        );
    }

    /// A proposal whose parts arrived before its round started (buffered as
    /// pending) is still prevoted nil when its timestamp is too far ahead of local
    /// time, while the stored block keeps its execution-only `Valid` verdict — so it
    /// stays adoptable via a commit certificate. Mirrors the live-arrival path and
    /// closes the early-arrival bypass.
    #[tokio::test]
    async fn fetch_and_process_pending_proposals_votes_nil_on_future_timestamp_but_stores_valid() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(11);
        let round = Round::new(0);

        // A block bound to the height (execution-valid) but stamped far ahead of
        // local time, streamed as pending parts.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let proposer = Address::from_public_key(&signing_key.public_key());
        let mut u = Unstructured::new(&[0xAB; 1024]);
        let mut execution_payload = ExecutionPayloadV3::arbitrary(&mut u).unwrap();
        execution_payload.payload_inner.payload_inner.block_number = height.as_u64();
        execution_payload.payload_inner.payload_inner.timestamp = now + 3600;
        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(execution_payload),
            signature: None,
        };
        let provider = LocalSigningProvider::new(signing_key.clone());
        let (raw_parts, _sig) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        let parts = ProposalParts::new(raw_parts).unwrap();

        store
            .store_pending_proposal_parts(parts, 100, height)
            .await
            .unwrap();

        let mut engine_mock = MockEngineAPI::new();
        engine_mock.expect_new_payload().returning(|_, _, _, _| {
            Ok(PayloadStatus {
                status: PayloadStatusEnum::Valid,
                latest_valid_hash: None,
            })
        });
        let engine = Engine::new(Box::new(engine_mock), Box::new(MockEthereumAPI::new()));

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let proposals = fetch_and_process_pending_proposals(
            height,
            round,
            &validator_set,
            &selector,
            &store,
            &engine,
            &metrics,
            None,
            Box::new(CapCheck::default()),
        )
        .await
        .expect("round start should succeed");

        assert_eq!(proposals.len(), 1);
        assert_eq!(
            proposals[0].validity,
            Validity::Invalid,
            "a too-far-future pending proposal must be prevoted nil",
        );

        let stored = store.get_by_round(height, round).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored[0].validity,
            Validity::Valid,
            "the stored block keeps its execution-only Valid verdict",
        );
    }

    /// A signed row that predates the rules reads `Valid` and breaks them. The
    /// engine is not asked, and the verdict is corrected together with a forensic
    /// record.
    #[tokio::test]
    async fn validate_undecided_blocks_corrects_a_stored_valid_unbound_row() {
        let height = Height::new(11);
        let round = Round::new(0);

        let mut block = create_signed_dummy_block(height, round, 0xCC);
        let ArcPayload::Legacy(inner) = &mut block.execution_payload else {
            panic!("test payload must be Legacy");
        };
        inner.payload_inner.payload_inner.block_number = 5;

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, vec![block.clone()]);
        undecided
            .expect_store_undecided_block()
            .times(1)
            .withf(|b: &ConsensusBlock| b.validity == Validity::Invalid)
            .returning(|_| Ok(()));

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(0);

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid
            .expect_append()
            .times(1)
            .withf(|ip: &InvalidPayload| ip.reason.contains("does not match consensus height"))
            .returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let blocks = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].validity, Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    /// An unsigned row that predates the rules is corrected the same way. It has
    /// no proposal signature, so no forensic record is written.
    #[tokio::test]
    async fn validate_undecided_blocks_unsigned_unbound_row_skips_forensic_record() {
        let height = Height::new(11);
        let round = Round::new(0);

        let mut block = create_dummy_block(height, round, 0xCC);
        let ArcPayload::Legacy(inner) = &mut block.execution_payload else {
            panic!("test payload must be Legacy");
        };
        inner.payload_inner.payload_inner.block_number = 5;

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, vec![block.clone()]);
        undecided
            .expect_store_undecided_block()
            .times(1)
            .withf(|b: &ConsensusBlock| b.validity == Validity::Invalid)
            .returning(|_| Ok(()));

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(0);

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let blocks = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].validity, Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    /// Rewraps `block`'s Legacy payload as V1, committing `committed_proposer`.
    fn with_v1_proposer(mut block: ConsensusBlock, committed_proposer: Address) -> ConsensusBlock {
        let ArcPayload::Legacy(inner) = block.execution_payload else {
            panic!("test payload must be Legacy");
        };
        block.execution_payload = ArcPayload::V1(ArcPayloadV1::new(
            inner,
            ArcHeaderFieldsV1 {
                height: block.height.as_u64(),
                fork_id: 0,
                timestamp_nanos: 0,
                proposer: committed_proposer,
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::ZERO,
            },
        ));
        block
    }

    /// A signed V1 row that reads `Valid` but commits another proposer is
    /// corrected to `Invalid` without asking the engine.
    #[tokio::test]
    async fn validate_undecided_blocks_corrects_a_signed_row_that_commits_the_wrong_proposer() {
        let height = Height::new(11);
        let round = Round::new(0);
        let block = with_v1_proposer(
            create_signed_dummy_block(height, round, 0xCC),
            Address::new([0x99; 20]),
        );

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, vec![block]);
        undecided
            .expect_store_undecided_block()
            .times(1)
            .withf(|b: &ConsensusBlock| b.validity == Validity::Invalid)
            .returning(|_| Ok(()));

        let mut validator = MockPayloadValidator::new();
        validator.expect_validate_payload().times(0);

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid
            .expect_append()
            .times(1)
            .withf(|ip: &InvalidPayload| ip.reason.contains("is not the round proposer"))
            .returning(|_| Ok(()));

        let metrics = AppMetrics::default();
        let blocks = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].validity, Validity::Invalid);
        assert_eq!(
            metrics.get_invalid_payloads_count_by_source(InvalidPayloadSource::PayloadProposer),
            1,
        );
    }

    /// An unsigned row's proposer was never checked against the round, so the
    /// proposer rule does not apply and the engine decides.
    #[tokio::test]
    async fn validate_undecided_blocks_skips_the_proposer_rule_for_an_unsigned_row() {
        let height = Height::new(11);
        let round = Round::new(0);
        let block = with_v1_proposer(
            create_dummy_block(height, round, 0xCC),
            Address::new([0x99; 20]),
        );

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, vec![block]);
        undecided.expect_store_undecided_block().times(0);

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let blocks = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect("should succeed");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].validity, Validity::Valid);
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
    }

    /// The proposer rule through the whole round-start sequence. The engine
    /// answers `VALID`, so without the rule in re-validation the `Invalid` row
    /// written from the pending parts would flip back to `Valid`.
    #[cfg(feature = "payload-v1")]
    #[tokio::test]
    async fn fetch_and_process_pending_proposals_keeps_a_wrong_proposer_payload_invalid() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (parts, _block_hash) = canonical_v1_parts_committing_proposer(
            height,
            round,
            &signing_key,
            0xAA,
            Address::new([0x99; 20]),
        )
        .await;

        store
            .store_pending_proposal_parts(parts, 100, height)
            .await
            .unwrap();

        let mut engine_mock = MockEngineAPI::new();
        engine_mock.expect_new_payload().returning(|_, _, _, _| {
            Ok(PayloadStatus {
                status: PayloadStatusEnum::Valid,
                latest_valid_hash: None,
            })
        });
        let engine = Engine::new(Box::new(engine_mock), Box::new(MockEthereumAPI::new()));

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let proposals = fetch_and_process_pending_proposals(
            height,
            round,
            &validator_set,
            &selector,
            &store,
            &engine,
            &metrics,
            None,
            Box::new(CapCheck::default()),
        )
        .await
        .expect("round start should succeed");

        assert_eq!(proposals.len(), 1);
        assert_eq!(
            proposals[0].validity,
            Validity::Invalid,
            "the engine verdict must not revive a proposer-rule rejection",
        );
        assert_eq!(
            metrics.get_invalid_payloads_count_by_source(InvalidPayloadSource::PayloadProposer),
            1,
        );
    }

    /// The parent rule through the whole round-start sequence. This is the branch
    /// where `previous_block` threading into the re-validation step matters.
    #[tokio::test]
    async fn fetch_and_process_pending_proposals_keeps_a_parent_mismatch_invalid() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(11);
        let round = Round::new(0);
        // Bound to the height, so only the parent rule can reject it.
        let (parts, _block_hash) =
            canonical_parts_for_single_validator(height, round, &signing_key, 0xDD, None).await;

        store
            .store_pending_proposal_parts(parts, 100, height)
            .await
            .unwrap();

        let mut engine_mock = MockEngineAPI::new();
        engine_mock.expect_new_payload().times(0);
        let engine = Engine::new(Box::new(engine_mock), Box::new(MockEthereumAPI::new()));

        // The immediate predecessor, and not the block the payload extends.
        let previous_block = ExecutionBlock {
            block_hash: arc_consensus_types::B256::repeat_byte(0xAB),
            block_number: 10,
            parent_hash: arc_consensus_types::B256::ZERO,
            timestamp: 0,
        };

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let proposals = fetch_and_process_pending_proposals(
            height,
            round,
            &validator_set,
            &selector,
            &store,
            &engine,
            &metrics,
            Some(&previous_block),
            Box::new(CapCheck::default()),
        )
        .await
        .expect("round start should succeed");

        assert_eq!(proposals.len(), 1);
        assert_eq!(
            proposals[0].validity,
            Validity::Invalid,
            "the engine verdict must not revive a parent-rule rejection",
        );
        assert_eq!(
            metrics.get_invalid_payloads_count_by_source(InvalidPayloadSource::PayloadParent),
            1,
            "the parent rule must be the rule that rejected it",
        );
    }

    /// Pending parts whose payload belongs at another height: the row lands as
    /// `Invalid` and the engine never sees the payload.
    #[tokio::test]
    async fn process_pending_proposal_parts_rejects_a_payload_from_another_height() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(11);
        let round = Round::new(0);
        let (parts, block_hash) =
            canonical_parts_with_payload_height(height, 5, round, &signing_key, 0xAA, None).await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().times(0);

        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads
            .expect_append()
            .times(1)
            .withf(|ip: &InvalidPayload| ip.reason.contains("does not match consensus height"))
            .returning(|_| Ok(()));

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("a binding error is a verdict, not a failure");

        let stored = store
            .get_undecided_block(height, round, block_hash)
            .await
            .unwrap()
            .expect("undecided block should be stored");
        assert_eq!(stored.validity, Validity::Invalid);
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    /// Pending V1 parts whose committed proposer is not the round proposer: the
    /// proposer rule rejects the block before the engine sees it, and the row
    /// lands `Invalid`. Pins `ProposerCheck::Enforce` at this call site, which a
    /// flip to `Skip` would otherwise pass unnoticed.
    #[cfg(feature = "payload-v1")]
    #[tokio::test]
    async fn process_pending_proposal_parts_rejects_a_v1_payload_that_commits_the_wrong_proposer() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        // The signer is the round proposer, but the V1 header commits a different one.
        let committed_proposer = Address::new([0x99; 20]);
        let (parts, block_hash) = canonical_v1_parts_committing_proposer(
            height,
            round,
            &signing_key,
            0xAA,
            committed_proposer,
        )
        .await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        // The proposer rule rejects before the engine is asked.
        let mut payload_validator = MockPayloadValidator::new();
        payload_validator.expect_validate_payload().times(0);
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads
            .expect_append()
            .times(1)
            .returning(|_| Ok(()));

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("a proposer-binding error is a verdict, not a failure");

        let stored = store
            .get_undecided_block(height, round, block_hash)
            .await
            .unwrap()
            .expect("undecided block should be stored");
        assert_eq!(stored.validity, Validity::Invalid);
        assert_eq!(
            metrics.get_invalid_payloads_count_by_source(InvalidPayloadSource::PayloadProposer),
            1,
            "the proposer rule must be the rule that rejected it",
        );
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_inserts_invalid_block_and_clears_pending() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (parts, block_hash) =
            canonical_parts_for_single_validator(height, round, &signing_key, 0xBB, None).await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| {
                Ok(PayloadValidationResult::Invalid {
                    reason: "engine rejected".into(),
                })
            });
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads
            .expect_append()
            .times(1)
            .returning(|_| Ok(()));

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("validate-and-insert should succeed with Invalid verdict");

        let stored = store
            .get_undecided_block(height, round, block_hash)
            .await
            .unwrap()
            .expect("undecided block should be stored");
        assert_eq!(stored.validity, Validity::Invalid);

        let remaining = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert!(remaining.is_empty(), "pending parts must be removed");
        assert_eq!(metrics.get_invalid_payloads_count(), 1);
    }

    /// Two pending part-sets advertising the same block hash collide on the
    /// undecided key, whatever order they are processed in. Only the block whose
    /// contents actually produce that hash is stored.
    #[tokio::test]
    async fn process_pending_proposal_parts_keeps_canonical_block_on_hash_collision() {
        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (canonical_parts, block_hash) =
            canonical_parts_for_single_validator(height, round, &signing_key, 0xAA, None).await;
        let (colliding_parts, colliding_hash) = canonical_parts_for_single_validator(
            height,
            round,
            &signing_key,
            0xDD,
            Some(block_hash),
        )
        .await;
        assert_eq!(
            colliding_hash, block_hash,
            "both part-sets must advertise the same block hash"
        );

        for pending_parts in [
            vec![canonical_parts.clone(), colliding_parts.clone()],
            vec![colliding_parts.clone(), canonical_parts.clone()],
        ] {
            let (store, _dir) = test_store().await;
            for parts in &pending_parts {
                store
                    .store_pending_proposal_parts(parts.clone(), 100, height)
                    .await
                    .unwrap();
            }

            let selector = RoundRobin;
            let metrics = AppMetrics::default();

            // Both part-sets reach the engine — the canonicality guard runs on its
            // verdict — and it accepts only the payload whose contents match the hash.
            let mut payload_validator = MockPayloadValidator::new();
            payload_validator
                .expect_validate_payload()
                .times(2)
                .returning(|payload| {
                    if payload
                        .payload_inner()
                        .payload_inner
                        .payload_inner
                        .prev_randao
                        == B256::repeat_byte(0xAA)
                    {
                        Ok(PayloadValidationResult::Valid)
                    } else {
                        Ok(PayloadValidationResult::Invalid {
                            reason: "block hash mismatch".into(),
                        })
                    }
                });
            let mut invalid_payloads = MockInvalidPayloadsRepository::new();
            invalid_payloads
                .expect_append()
                .times(1)
                .returning(|_| Ok(()));

            process_pending_proposal_parts(
                &store,
                pending_parts
                    .iter()
                    .map(ProposalParts::pending_key)
                    .collect(),
                height,
                round,
                &validator_set,
                &selector,
                &payload_validator,
                &invalid_payloads,
                &metrics,
                None,
                &mut ValueGate::admitting_everything(height),
            )
            .await
            .expect("processing colliding pending parts should succeed");

            let stored = store
                .get_undecided_block(height, round, block_hash)
                .await
                .unwrap()
                .expect("undecided block should be stored");
            assert_eq!(stored.validity, Validity::Valid);
            assert_eq!(
                stored
                    .execution_payload
                    .payload_inner()
                    .payload_inner
                    .payload_inner
                    .prev_randao,
                B256::repeat_byte(0xAA),
                "the block whose contents produce the advertised hash must survive"
            );

            let remaining = store
                .get_pending_proposal_parts_keys(height, round)
                .await
                .unwrap();
            assert!(
                remaining.is_empty(),
                "both the stored and the rejected part-sets must leave pending"
            );
        }
    }

    #[tokio::test]
    async fn process_pending_proposal_parts_skips_insert_on_transient_engine_error() {
        let (store, _dir) = test_store().await;

        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator = Validator::new(signing_key.public_key(), 1);
        let validator_set = ValidatorSet::new(vec![validator]);

        let height = Height::new(1);
        let round = Round::new(0);
        let (parts, block_hash) =
            signed_parts_for_single_validator(height, round, &signing_key, 0xCC).await;

        store
            .store_pending_proposal_parts(parts.clone(), 100, height)
            .await
            .unwrap();

        let selector = RoundRobin;
        let metrics = AppMetrics::default();

        let mut payload_validator = MockPayloadValidator::new();
        payload_validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Err(eyre::eyre!("engine unreachable")));
        let mut invalid_payloads = MockInvalidPayloadsRepository::new();
        invalid_payloads.expect_append().times(0);

        process_pending_proposal_parts(
            &store,
            vec![parts.pending_key()],
            height,
            round,
            &validator_set,
            &selector,
            &payload_validator,
            &invalid_payloads,
            &metrics,
            None,
            &mut ValueGate::admitting_everything(height),
        )
        .await
        .expect("transient engine error must not fail the handler");

        let stored = store
            .get_undecided_block(height, round, block_hash)
            .await
            .unwrap();
        assert!(
            stored.is_none(),
            "no undecided row should be inserted when the engine errors",
        );

        let remaining = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert_eq!(
            remaining.len(),
            1,
            "pending parts must stay in place for cleanup on commit",
        );
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
        assert_eq!(
            metrics.get_transient_validation_errors_count_by_source(
                TransientValidationSource::StartedRoundPending
            ),
            1,
        );
    }

    #[tokio::test]
    async fn validate_undecided_blocks_propagates_persist_error() {
        let height = Height::new(1);
        let round = Round::new(0);

        // Stored block is Invalid; re-validation returns Valid (Invalid -> Valid
        // flip), so the fresh verdict is persisted and the persist fails — the
        // error must propagate.
        let mut block = create_dummy_block(height, round, 0x33);
        block.validity = Validity::Invalid;
        let blocks = vec![block];

        let mut undecided = MockUndecidedBlocksRepository::new();
        serve_undecided(&mut undecided, blocks);
        undecided
            .expect_store_undecided_block()
            .times(1)
            .returning(|_| Err(std::io::Error::other("disk full")));

        let mut validator = MockPayloadValidator::new();
        validator
            .expect_validate_payload()
            .times(1)
            .returning(|_| Ok(PayloadValidationResult::Valid));

        // A Valid verdict writes no forensic record.
        let mut invalid = MockInvalidPayloadsRepository::new();
        invalid.expect_append().times(0);

        let metrics = AppMetrics::default();
        let err = validate_undecided_blocks(
            height,
            round,
            None,
            &undecided,
            &validator,
            &invalid,
            &metrics,
            ConsensusBlock::clone,
        )
        .await
        .expect_err("persist error should propagate");

        assert!(
            err.to_string()
                .contains("Failed to persist re-validated undecided block"),
            "error should describe the persist failure, got: {err}",
        );
        assert_eq!(metrics.get_invalid_payloads_count(), 0);
        assert_eq!(
            metrics.get_verdict_flip_count(VerdictFlip::InvalidToValid),
            1
        );
    }
}

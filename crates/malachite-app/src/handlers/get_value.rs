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

use std::time::{Duration, Instant};

use alloy_rpc_types_eth::BlockId;
use eyre::{eyre, Context};
use itertools::Itertools;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use malachitebft_app_channel::app::streaming::{StreamId, StreamMessage};
use malachitebft_app_channel::app::types::core::Round;
use malachitebft_app_channel::app::types::LocallyProposedValue;
use malachitebft_app_channel::{NetworkMsg, Reply};
use malachitebft_core_types::Validity;

use arc_consensus_types::signing::{Signature, SigningProvider};
use arc_consensus_types::{Address, ArcContext, Height, ProposalPart};
use arc_eth_engine::deadline::EngineDeadline;
use arc_eth_engine::engine::Engine;
use arc_eth_engine::errors::EngineApiRpcError;
use arc_eth_engine::json_structures::ExecutionBlock;

use crate::block::ConsensusBlock;
use crate::metrics::{AppMetrics, BindingHaltSite};
use crate::payload::{
    check_block_binding, check_payload_binding, check_proposer_binding,
    generate_payload_with_retry, validate_consensus_block, EnginePayloadGenerator,
    EnginePayloadValidator, PayloadOrigin, ProposerCheck,
};
use crate::proposal_parts::{prepare_stream, stream_proposal};
use crate::schedule::BlockSchedule;
use crate::state::State;
use crate::store::repositories::{InvalidPayloadsRepository, UndecidedBlocksRepository};
use crate::utils::pretty::PrettyPayload;
use crate::utils::sync_state::SyncState;
use crate::utils::HaltAndWait;

type NetworkHandle = mpsc::Sender<NetworkMsg<ArcContext>>;

/// Handles the `GetValue` message from the consensus engine.
///
/// Called when the consensus engine requests a new value to propose in a given height and round.
///
/// Malachite assumes that the application is deterministic when providing proposals, namely replies
/// to the `getValue()` primitive implemented by this handler. This requires storing and re-using
/// previously produced values.
///
/// - First, check if there is a previously built block for the given height and round.
/// - If so, to adhere to the crash-recovery model, the same block must be re-proposed.
/// - Otherwise, which should be common case, build a new block using the execution engine.
/// - Start a new stream to propagate the proposal, with the stored or new block, to all processes.
/// - Returns to the consensus engine the stored or new block's hash as the proposed value.
pub async fn handle(
    state: &mut State,
    network: NetworkHandle,
    engine: &Engine,
    height: Height,
    round: Round,
    timeout: Duration,
    reply: Reply<LocallyProposedValue<ArcContext>>,
) -> eyre::Result<()> {
    let metrics = state.metrics().clone();
    let store = state.store().clone();

    let address = state.address();
    let fee_recipient = state.fee_recipient();
    let stream_id = state.next_stream_id(height, round);
    let previous_block = state.previous_block.as_ref();
    // Only the proposer is asked for a value, and a proposer is a validator, so it has a signer.
    let signing_provider = state
        .signing_provider()
        .ok_or_else(|| eyre!("asked to propose a value, but this node has no signing key"))?;
    // The per-height target, so stamping has a schedule whether or not pacing is on.
    let schedule = state
        .consensus_params()
        .target_block_time()
        .and_then(BlockSchedule::new);
    // Used only to pick the re-anchor log level.
    let sync_state = state.sync_state;

    let proposed_value = on_get_value(
        network,
        engine,
        metrics,
        store.clone(),
        store,
        height,
        round,
        address,
        previous_block,
        fee_recipient,
        signing_provider,
        stream_id,
        timeout,
        schedule,
        sync_state,
    )
    .await?;

    if let Some(proposed_value) = proposed_value {
        if round.as_i64() == 0 {
            if let Some(monitor) = &mut state.proposal_monitor {
                debug_assert_eq!(monitor.height, height, "proposal monitor height mismatch");
                monitor.record_proposal(proposed_value.value.id());
            } else {
                warn!(%height, %round, "No proposal monitor present");
            }
        }

        // Feed the byzantine amnesia state machine with the value we're about
        // to propose locally, so a later nil-prevote at this (height, round)
        // can be overridden with `NilOrVal::Val(value_id)`. No-op when the
        // byzantine feature is off or the amnesia trigger is inactive.
        #[cfg(feature = "byzantine")]
        if let Some(byz) = &state.ctx.byzantine {
            byz.amnesia
                .record_proposed_value(height, round, proposed_value.value.id());
        }

        if let Err(e) = reply.send(proposed_value) {
            error!("🔴 GetValue: Failed to send reply: {e:?}");
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn on_get_value(
    network: NetworkHandle,
    engine: &Engine,
    metrics: AppMetrics,
    undecided_blocks: impl UndecidedBlocksRepository,
    invalid_payloads: impl InvalidPayloadsRepository,
    height: Height,
    round: Round,
    address: Address,
    previous_block: Option<&ExecutionBlock>,
    fee_recipient: Address,
    signing_provider: &impl SigningProvider<ArcContext>,
    stream_id: StreamId,
    timeout: Duration,
    schedule: Option<BlockSchedule>,
    sync_state: SyncState,
) -> eyre::Result<Option<LocallyProposedValue<ArcContext>>> {
    let block = get_previously_built_block(&undecided_blocks, address, height, round)
        .await
        .wrap_err_with(|| {
            format!(
                "Proposer failed to get previously built block for height {} and round {}",
                height, round,
            )
        })?;
    let deadline = EngineDeadline::within(timeout);

    let mut block = match block {
        Some(block) => {
            info!(block_hash = %block.self_reported_block_hash(), "✅ Using previously built block");

            check_reused_block_binding(&block, height, round, previous_block, &metrics)?;

            block
        }
        None => {
            info!(%height, %round, "🌈 Building new block");

            let previous_block = previous_block.ok_or_else(|| {
                eyre!("No previous block available to build new block at height={height} and round={round}")
            })?;

            check_previous_block_is_predecessor(previous_block, height, &metrics)?;

            // Engine API calls below share the round's full propose budget;
            // this outer timeout is the binding deadline (per-call timeouts
            // never undercut it, see `EngineDeadline::call_timeout`).
            let task = build_and_validate_block(
                engine,
                &metrics,
                &invalid_payloads,
                height,
                round,
                address,
                previous_block,
                &fee_recipient,
                deadline,
                schedule,
                sync_state,
            );

            let result = match tokio::time::timeout_at(deadline.timeout_at(), task).await {
                Ok(result) => result,
                Err(_) => {
                    error!(%height, %round, "⏰ Proposer timed out while building block after {timeout:?}");
                    return Ok(None);
                }
            };

            match result {
                Ok(block) => block,
                Err(build_error) => {
                    if should_not_propose_with_blocklisted_recipient(
                        engine,
                        &build_error,
                        fee_recipient,
                        previous_block,
                        deadline,
                        height,
                        round,
                    )
                    .await
                    {
                        return Ok(None);
                    }

                    return Err(build_error).wrap_err_with(|| {
                        format!(
                            "Proposer failed to build new block at height={height} and round={round}"
                        )
                    });
                }
            }
        }
    };

    let proposed_value = LocallyProposedValue::from(&block);

    debug!(
        %height, %round,
        block_size = %block.size_bytes(),
        payload_size = %block.payload_size(),
        "🎁 Sending proposal: {proposed_value:?}",
    );

    let block_hash = block.self_reported_block_hash();

    let Some((stream_messages, signature)) =
        sign_proposal_stream(stream_id, signing_provider, &block, deadline, height, round).await
    else {
        return Ok(None);
    };

    // A newly built block leaves `signature` unset, so it is stored here with
    // the signature just produced. A reused block already holds that signature.
    // Undecided rows are keyed by height, round, and block hash, so writing the
    // same signed block again would replace the same row.
    if block.signature.as_ref() != Some(&signature) {
        block.signature = Some(signature);
        undecided_blocks
            .store_undecided_block(block)
            .await
            .wrap_err_with(|| format!("Proposer failed to store block {block_hash}"))?;
    }

    tokio::spawn(async move {
        if let Err(e) = stream_proposal(network, height, round, stream_messages).await {
            error!(%height, %round, "🔴 Failed to stream proposal parts: {e:#}");
        }
    });

    debug!(%height, %round, "✅ Proposal sent");

    Ok(Some(proposed_value))
}

/// Signs and prepares the proposal-part stream for `block`, returning `None` to
/// abstain for this round when signing fails or exceeds `deadline`.
///
/// A remote-signer failure while proposing is round-local, not node-fatal: the
/// proposer returns no value, the consensus `GetValue` request times out, and the
/// network rotates to the next proposer. Propagating the error instead would bubble
/// up to the app event loop, which treats it as fatal and shuts the whole node
/// down — losing in-memory state and p2p connections — over a transient signer blip.
///
/// `deadline` bounds the full build-and-sign operation to the round: a hung or
/// partitioned signer makes the proposer abstain promptly rather than blocking
/// the single-threaded consensus loop past the round it is proposing for.
async fn sign_proposal_stream(
    stream_id: StreamId,
    signing_provider: &impl SigningProvider<ArcContext>,
    block: &ConsensusBlock,
    deadline: EngineDeadline,
    height: Height,
    round: Round,
) -> Option<(Vec<StreamMessage<ProposalPart>>, Signature)> {
    let signing_budget = deadline
        .timeout_at()
        .saturating_duration_since(tokio::time::Instant::now());

    match tokio::time::timeout_at(
        deadline.timeout_at(),
        prepare_stream(stream_id, signing_provider, block),
    )
    .await
    {
        Ok(Ok(Some(prepared))) => Some(prepared),
        Ok(Ok(None)) => {
            warn!(
                %height, %round, block_hash = %block.self_reported_block_hash(),
                "⚠️ Abstaining from proposal: the signer declined to sign proposal parts"
            );
            None
        }
        Ok(Err(error)) => {
            warn!(
                %height, %round, block_hash = %block.self_reported_block_hash(),
                "⚠️ Abstaining from proposal: failed to sign proposal parts: {error:#}"
            );
            None
        }
        Err(_elapsed) => {
            warn!(
                %height, %round, block_hash = %block.self_reported_block_hash(),
                "⚠️ Abstaining from proposal: signing proposal parts exceeded the remaining {signing_budget:?} round budget"
            );
            None
        }
    }
}

/// Builds a new execution payload and validates it via the Engine API.
///
/// If the engine rejects the payload, an [`InvalidPayload`] record is
/// persisted (handled by [`validate_consensus_block`]) and the function
/// returns an error since a self-built block should never be invalid.
#[allow(clippy::too_many_arguments)]
async fn build_and_validate_block(
    engine: &Engine,
    metrics: &AppMetrics,
    store: &impl InvalidPayloadsRepository,
    height: Height,
    round: Round,
    proposer: Address,
    previous_block: &ExecutionBlock,
    fee_recipient: &Address,
    deadline: EngineDeadline,
    schedule: Option<BlockSchedule>,
    sync_state: SyncState,
) -> eyre::Result<ConsensusBlock> {
    let start = Instant::now();

    let block = build_block(
        engine,
        metrics,
        height,
        round,
        proposer,
        previous_block,
        fee_recipient,
        deadline,
        schedule,
        sync_state,
    )
    .await?;

    check_built_block_binding(&block, previous_block)?;

    let validator = EnginePayloadValidator::new_with_deadline(engine, metrics, deadline);
    let validity =
        validate_consensus_block(&validator, &block, store, metrics, PayloadOrigin::SelfBuilt)
            .await
            .wrap_err_with(|| {
                format!(
            "Payload validation failed on self-built block at height={height}, round={round}: {}",
            block.self_reported_block_hash()
        )
            })?;

    if !validity.is_valid() {
        return Err(eyre!(
            "Self-built block {} is invalid",
            block.self_reported_block_hash()
        ));
    }

    debug!(
        "✅ Proposer validated self-built block {}",
        block.self_reported_block_hash()
    );

    metrics.observe_block_build_time(start.elapsed().as_secs_f64());

    Ok(block)
}

/// Build a new block.
#[allow(clippy::too_many_arguments)]
pub async fn build_block(
    engine: &Engine,
    metrics: &AppMetrics,
    height: Height,
    round: Round,
    proposer: Address,
    previous_block: &ExecutionBlock,
    fee_recipient: &Address,
    deadline: EngineDeadline,
    schedule: Option<BlockSchedule>,
    sync_state: SyncState,
) -> eyre::Result<ConsensusBlock> {
    let generator = EnginePayloadGenerator {
        engine,
        deadline: Some(deadline), // TODO: make this configurable
        proposer,
    };

    let execution_payload = generate_payload_with_retry(
        previous_block,
        fee_recipient,
        &generator,
        metrics,
        schedule,
        sync_state,
    )
    .await?;

    debug!(
        "🌈 Got execution payload: {:?}",
        PrettyPayload(&execution_payload)
    );

    Ok(ConsensusBlock {
        height,
        round,
        valid_round: Round::Nil,
        proposer,
        validity: Validity::Valid,
        execution_payload,
        signature: None,
    })
}

/// Returns true if the given `build_error` is an UnknownPayload error and the build
/// failure was caused by a blocklisted fee recipient.
/// UnknownPayload covers a broad class of errors that reth returns when something
/// goes wrong during the building of a payload.
/// If true, the node will not propose a value for this round.
/// The function uses previous_block to query the blocklist because if the block
/// build failed, we don't have the block for that height, only the error it
/// returned.
async fn should_not_propose_with_blocklisted_recipient(
    engine: &Engine,
    build_error: &eyre::Report,
    fee_recipient: Address,
    previous_block: &ExecutionBlock,
    deadline: EngineDeadline,
    height: Height,
    round: Round,
) -> bool {
    // Not an UnknownPayload error, so the build failed for another reason.
    if !EngineApiRpcError::try_from(build_error).is_ok_and(|e| e.is_unknown_payload()) {
        return false;
    }

    let query = engine
        .eth
        .is_address_blocklisted(fee_recipient, BlockId::from(previous_block.block_hash));

    match tokio::time::timeout_at(deadline.timeout_at(), query).await {
        Ok(Ok(true)) => {
            warn!(
                %height, %round,
                "⚠️ Fee recipient {fee_recipient} is currently blocklisted on the \
                 ARC native-coin blocklist. Skipping this proposer turn; restart \
                 with a different --suggested-fee-recipient to recover."
            );
            true
        }
        // The fee recipient is not blocklisted, so the UnknownPayload error is
        // due to something else.
        Ok(Ok(false)) => false,
        // If the query fails, return false so that the node keeps the original
        // error
        Ok(Err(query_error)) => {
            warn!(
                %height, %round,
                "Could not query the Blocklist after an \
                 UnknownPayload build error: \
                 {query_error:#}"
            );
            false
        }
        // If the timeout is reached, return false so that the node can act on the
        // original error.
        Err(_elapsed) => {
            warn!(
                %height, %round,
                "Skipping Blocklist query after an UnknownPayload build error: \
                 round timeout reached"
            );
            false
        }
    }
}

/// Makes sure that the node's own previous block sits one height below the height
/// it is about to propose at.
///
/// This asks about local state, not about a payload, so it needs no engine call
/// and it runs before one. A payload built on a previous block that is not the
/// predecessor comes back numbered for the wrong height, and reporting that as a
/// bad payload names the wrong cause.
///
/// The mismatch is deterministic and survives a restart, so the node stops rather
/// than exiting and reading the same state again.
fn check_previous_block_is_predecessor(
    previous_block: &ExecutionBlock,
    height: Height,
    metrics: &AppMetrics,
) -> eyre::Result<()> {
    if previous_block.block_number.checked_add(1) == Some(height.as_u64()) {
        return Ok(());
    }

    error!(
        %height,
        previous_block.number = %previous_block.block_number,
        "🛑 Chain anomaly: the previous block is not the predecessor of this height; halting",
    );

    metrics.inc_binding_halt_count(BindingHaltSite::PreviousBlock);

    Err(HaltAndWait::new(format!(
        "previous block {} is not the predecessor of height {height}",
        previous_block.block_number
    ))
    .into())
}

/// Applies the binding rules to the payload the engine just built.
///
/// The forkchoice response only confirms that the engine accepted the head we
/// named. No code compares `payload.parent_hash` to that head once `getPayload`
/// returns, or the proposer a V1 payload commits to the one this node passed in.
/// This is that comparison.
///
/// The caller established that `previous_block` sits one height below, so every
/// rule applies here and a failure means the engine returned a payload it should
/// not have built.
fn check_built_block_binding(
    block: &ConsensusBlock,
    previous_block: &ExecutionBlock,
) -> eyre::Result<()> {
    check_block_binding(block, Some(previous_block), ProposerCheck::Enforce).wrap_err_with(|| {
        format!(
            "Engine returned a payload that breaks a binding rule at height={}, round={}",
            block.height, block.round,
        )
    })
}

/// Applies the binding rules to a stored block before this node re-proposes it.
///
/// Re-proposing is the crash-recovery path, and the one place that streams a payload
/// the current round never checked. A restart reads the same row and breaks the same
/// rule, so the node stops with the reason rather than exiting and reading it again.
///
/// Round start reads the same rows and answers differently: it marks an unbound one
/// invalid and continues. Rejecting a candidate there costs a nil prevote and nothing
/// else. Here the row is the block to propose, and the node cannot tell a stale row of
/// its own from one that value sync stored for the same proposer slot.
///
/// Consensus receives no reply on this path. A `GetValue` reply carries a value, so
/// there is nothing to send when no value can be proposed. The build-timeout path
/// declines the same way, and there the round times out. Here the node stops the
/// consensus engine first, so no timeout matters.
fn check_reused_block_binding(
    block: &ConsensusBlock,
    height: Height,
    round: Round,
    previous_block: Option<&ExecutionBlock>,
    metrics: &AppMetrics,
) -> eyre::Result<()> {
    let Err(error) = check_payload_binding(&block.execution_payload, height, previous_block)
        .and_then(|()| check_proposer_binding(&block.execution_payload, block.proposer))
    else {
        return Ok(());
    };

    error!(
        %height, %round,
        "🛑 Chain anomaly: previously built block breaks a binding rule; halting",
    );

    metrics.inc_binding_halt_count(BindingHaltSite::ReusedBlock);

    Err(HaltAndWait::new(format!(
        "previously built block breaks a binding rule at height={height}, round={round}: {error}"
    ))
    .into())
}

/// Retrieves a previously built block by a proposer for the given height and round, if any.
///
/// There should be at most one block for a given height, round, and proposer.
/// Produces an error if multiple matching blocks are found in the undecided blocks database.
async fn get_previously_built_block(
    undecided_blocks: impl UndecidedBlocksRepository,
    proposer: Address,
    height: Height,
    round: Round,
) -> eyre::Result<Option<ConsensusBlock>> {
    let blocks = undecided_blocks.get_by_round(height, round).await?;
    let block = blocks
        .into_iter()
        .filter(|p| p.proposer == proposer)
        .at_most_one()
        .map_err(|dups| {
            let hashes: Vec<_> = dups.map(|b| b.self_reported_block_hash()).collect();
            eyre!("Multiple undecided blocks found for proposer {proposer} at height {height} and round {round}: {hashes:?}")
        })?;

    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    use mockall::predicate::*;

    use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, U256};
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use async_trait::async_trait;
    use bytes::Bytes;
    use malachitebft_core_types::{ValidatorProof, Validity, VoteExtensionScope};

    use arc_consensus_types::payload::ArcPayload;
    use arc_consensus_types::signing::{
        PublicKey, SignedExtension, SignedProposal, SignedVote, Signer, SigningError,
        SigningProvider, VerificationResult, Verifier,
    };
    use arc_consensus_types::{Proposal, Vote, B256};
    use arc_eth_engine::mocks::{MockEngineAPI, MockEthereumAPI};
    use arc_signer::local::{LocalSigningProvider, PrivateKey};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::proposal_parts::make_proposal_parts;
    use crate::store::repositories::mocks::{
        MockInvalidPayloadsRepository, MockUndecidedBlocksRepository,
    };
    use crate::utils::HaltAndWait;

    /// How a [`TestSigner`] responds to a signing request.
    #[derive(Clone)]
    enum SignBehavior {
        /// Delegate to the inner local signer (succeeds).
        Succeed,
        /// Fail every signing request, as a downed remote signer would.
        Fail,
        /// Decline every signing request, as a signer enforcing a watermark would.
        Refuse,
        /// Sleep for the given duration before delegating, as a hung or
        /// partitioned signer would.
        Slow(Duration),
    }

    /// A [`SigningProvider`] test double that can simulate a failing remote signer.
    ///
    /// All operations delegate to an inner [`LocalSigningProvider`] except
    /// `sign_proposal_parts` — the only signing call on the propose path — whose
    /// outcome is controlled by [`SignBehavior`]. Signing calls are counted, so a
    /// test can assert that restreaming reuses a signature rather than making one:
    /// Ed25519 is deterministic, so comparing bytes cannot tell the two apart.
    #[derive(Clone)]
    struct TestSigner {
        inner: LocalSigningProvider,
        behavior: SignBehavior,
        sign_calls: Arc<AtomicUsize>,
    }

    impl TestSigner {
        fn with_behavior(behavior: SignBehavior) -> Self {
            let key = PrivateKey::generate(rand::thread_rng());
            Self {
                inner: LocalSigningProvider::new(key),
                behavior,
                sign_calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn sign_calls(&self) -> usize {
            self.sign_calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl Signer<ArcContext> for TestSigner {
        async fn sign_vote(
            &self,
            vote: Vote,
        ) -> Result<Option<SignedVote<ArcContext>>, SigningError> {
            self.inner.sign_vote(vote).await
        }

        async fn sign_proposal(
            &self,
            proposal: Proposal,
        ) -> Result<Option<SignedProposal<ArcContext>>, SigningError> {
            self.inner.sign_proposal(proposal).await
        }

        async fn sign_vote_extension(
            &self,
            scope: VoteExtensionScope<ArcContext>,
            extension: Bytes,
        ) -> Result<SignedExtension<ArcContext>, SigningError> {
            self.inner.sign_vote_extension(scope, extension).await
        }

        async fn sign_validator_proof(
            &self,
            public_key: Vec<u8>,
            peer_id: Vec<u8>,
        ) -> Result<ValidatorProof<ArcContext>, SigningError> {
            self.inner.sign_validator_proof(public_key, peer_id).await
        }
    }

    #[async_trait]
    impl Verifier<ArcContext> for TestSigner {
        async fn verify_signed_vote(
            &self,
            vote: &Vote,
            signature: &Signature,
            public_key: &PublicKey,
        ) -> Result<VerificationResult, SigningError> {
            self.inner
                .verify_signed_vote(vote, signature, public_key)
                .await
        }

        async fn verify_signed_proposal(
            &self,
            proposal: &Proposal,
            signature: &Signature,
            public_key: &PublicKey,
        ) -> Result<VerificationResult, SigningError> {
            self.inner
                .verify_signed_proposal(proposal, signature, public_key)
                .await
        }

        async fn verify_signed_vote_extension(
            &self,
            scope: &VoteExtensionScope<ArcContext>,
            extension: &Bytes,
            signature: &Signature,
            public_key: &PublicKey,
        ) -> Result<VerificationResult, SigningError> {
            self.inner
                .verify_signed_vote_extension(scope, extension, signature, public_key)
                .await
        }

        async fn verify_validator_proof(
            &self,
            proof: &ValidatorProof<ArcContext>,
        ) -> Result<VerificationResult, SigningError> {
            self.inner.verify_validator_proof(proof).await
        }
    }

    #[async_trait]
    impl SigningProvider<ArcContext> for TestSigner {
        async fn sign_proposal_parts(
            &self,
            hash: &[u8],
            _height: Height,
            _round: Round,
        ) -> Result<Option<Signature>, SigningError> {
            self.sign_calls.fetch_add(1, Ordering::Relaxed);

            match &self.behavior {
                SignBehavior::Succeed => Ok(Some(self.inner.sign(hash))),
                SignBehavior::Refuse => Ok(None),
                SignBehavior::Fail => Err(SigningError::from_source("remote signer unavailable")),
                SignBehavior::Slow(delay) => {
                    tokio::time::sleep(*delay).await;
                    Ok(Some(self.inner.sign(hash)))
                }
            }
        }

        async fn verify_signed_bytes(
            &self,
            bytes: &[u8],
            signature: &Signature,
            public_key: &PublicKey,
        ) -> Result<VerificationResult, SigningError> {
            self.inner
                .verify_signed_bytes(bytes, signature, public_key)
                .await
        }
    }

    /// Restreaming must reuse the block's signature, never make a new one: under v2
    /// the watermark has usually advanced past this height and round, so a re-sign
    /// would be refused as stale even with identical bytes.
    ///
    /// Ed25519 is deterministic, so the same key over the same message yields
    /// byte-identical output — comparing signatures cannot distinguish reuse from
    /// re-signing. Counting the signer's calls can.
    #[tokio::test]
    async fn restreaming_reuses_the_signature_instead_of_re_signing() {
        let signer = TestSigner::with_behavior(SignBehavior::Succeed);
        let height = Height::new(4);
        let round = Round::new(0);

        let mut block = unsigned_block(height, round);
        let (_parts, signature) = make_proposal_parts(&signer, &block)
            .await
            .expect("first stream signs")
            .expect("the test signer does not refuse");
        assert_eq!(signer.sign_calls(), 1, "streaming a new proposal must sign");

        block.signature = Some(signature);
        let (_parts, restreamed) = make_proposal_parts(&signer, &block)
            .await
            .expect("restream reuses")
            .expect("the test signer does not refuse");

        assert_eq!(signer.sign_calls(), 1, "restreaming must not re-sign");
        assert_eq!(
            restreamed, signature,
            "restream must carry the same signature"
        );
    }

    fn unsigned_block(height: Height, round: Round) -> ConsensusBlock {
        let mut block = test_block(height, round, Address::new([1u8; 20]), 0xAA);
        block.signature = None;
        block
    }

    fn test_execution_payload(block_hash_byte: u8) -> ExecutionPayloadV3 {
        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::ZERO,
                    fee_recipient: AlloyAddress::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: 1,
                    gas_limit: 30000000,
                    gas_used: 0,
                    timestamp: 1000,
                    extra_data: AlloyBytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::repeat_byte(block_hash_byte),
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        }
    }

    fn test_block(
        height: Height,
        round: Round,
        proposer: Address,
        block_hash_byte: u8,
    ) -> ConsensusBlock {
        ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(test_execution_payload(block_hash_byte)),
            signature: Some(Signature::test()),
        }
    }

    #[test]
    fn previous_block_one_height_below_is_the_predecessor() {
        let previous_block = ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 10,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };

        check_previous_block_is_predecessor(
            &previous_block,
            Height::new(11),
            &AppMetrics::default(),
        )
        .expect("block 10 is the predecessor of height 11");
    }

    /// Stale local state names itself, rather than being reported as a bad
    /// payload once the engine builds on it.
    #[test]
    fn previous_block_at_another_height_fail_stops() {
        let previous_block = ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 7,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };

        let metrics = AppMetrics::default();
        let error = check_previous_block_is_predecessor(&previous_block, Height::new(11), &metrics)
            .expect_err("block 7 is not the predecessor of height 11");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "expected a fail-stop, got: {error:#}",
        );
        assert!(
            format!("{error:#}").contains("is not the predecessor of height 11"),
            "the halt must name the local state, got: {error:#}",
        );
        assert_eq!(
            metrics.get_binding_halt_count(BindingHaltSite::PreviousBlock),
            1,
        );
    }

    #[test]
    fn reused_block_at_its_height_is_accepted() {
        let height = Height::new(1);
        let round = Round::new(2);
        let block = test_block(height, round, Address::new([1u8; 20]), 0xAA);

        // The payload reports block number 1 and extends the zero hash.
        let previous_block = ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 0,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };

        check_reused_block_binding(
            &block,
            height,
            round,
            Some(&previous_block),
            &AppMetrics::default(),
        )
        .expect("a reused block at its height is bound");
    }

    /// A stored row that breaks the binding rules stops the node, rather than being
    /// streamed to the network or exiting the process.
    #[test]
    fn reused_block_from_another_height_fail_stops() {
        let height = Height::new(7);
        let round = Round::new(0);
        // The payload reports block number 1, so it does not belong at height 7.
        let block = test_block(height, round, Address::new([1u8; 20]), 0xAA);

        let metrics = AppMetrics::default();
        let error = check_reused_block_binding(&block, height, round, None, &metrics)
            .expect_err("a reused block from another height must not be proposed");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "expected a fail-stop, got: {error:#}",
        );
        assert!(
            format!("{error:#}").contains("does not match consensus height"),
            "the halt must name the broken rule, got: {error:#}",
        );
        assert_eq!(
            metrics.get_binding_halt_count(BindingHaltSite::ReusedBlock),
            1,
        );
    }

    /// The parent rule reaches this arm too. A stored row can carry the right block
    /// number and still extend a block that is not the one finalized below it.
    #[test]
    fn reused_block_that_extends_another_block_fail_stops() {
        let height = Height::new(1);
        let round = Round::new(0);
        // The payload reports block number 1 and extends the zero hash.
        let block = test_block(height, round, Address::new([1u8; 20]), 0xAA);

        // The immediate predecessor, and not the block the payload extends.
        let previous_block = ExecutionBlock {
            block_hash: B256::repeat_byte(0xAB),
            block_number: 0,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };

        let metrics = AppMetrics::default();
        let error =
            check_reused_block_binding(&block, height, round, Some(&previous_block), &metrics)
                .expect_err("a reused block that extends another block must not be proposed");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "expected a fail-stop, got: {error:#}",
        );
        assert!(
            format!("{error:#}").contains("is not the block finalized at the previous height"),
            "the halt must name the broken rule, got: {error:#}",
        );
        assert_eq!(
            metrics.get_binding_halt_count(BindingHaltSite::ReusedBlock),
            1,
        );
    }

    /// The block below the test payload, which reports block number 1 and extends
    /// the zero hash.
    fn genesis_block() -> ExecutionBlock {
        ExecutionBlock {
            block_hash: B256::ZERO,
            block_number: 0,
            parent_hash: B256::ZERO,
            timestamp: 0,
        }
    }

    /// `test_block` with its payload rewrapped as V1, committing `committed_proposer`.
    fn v1_block_committing(proposer: Address, committed_proposer: Address) -> ConsensusBlock {
        use arc_consensus_types::header::ArcHeaderFieldsV1;
        use arc_consensus_types::payload::{ArcPayloadV1, EncryptedApsStateRoot};

        let mut block = test_block(Height::new(1), Round::new(0), proposer, 0xAA);
        block.execution_payload = ArcPayload::V1(ArcPayloadV1::new(
            test_execution_payload(0xAA),
            ArcHeaderFieldsV1 {
                height: 1,
                fork_id: 0,
                timestamp_nanos: 0,
                proposer: committed_proposer,
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::ZERO,
            },
        ));
        block
    }

    #[test]
    fn built_block_that_extends_another_block_is_rejected() {
        let block = test_block(Height::new(1), Round::new(0), Address::new([1u8; 20]), 0xAA);
        let previous_block = ExecutionBlock {
            block_hash: B256::repeat_byte(0xAB),
            ..genesis_block()
        };

        let error = check_built_block_binding(&block, &previous_block)
            .expect_err("a payload built on another block must not be proposed");

        assert!(
            format!("{error:#}").contains("is not the block finalized at the previous height"),
            "the error must name the broken rule, got: {error:#}",
        );
    }

    #[test]
    fn built_v1_block_that_commits_this_node_is_accepted() {
        let proposer = Address::new([1u8; 20]);
        let block = v1_block_committing(proposer, proposer);

        check_built_block_binding(&block, &genesis_block())
            .expect("a payload that commits this node is bound");
    }

    /// An engine that stamps a zero proposer, for example one at the wrong version.
    #[test]
    fn built_v1_block_that_commits_a_zero_proposer_is_rejected() {
        let block = v1_block_committing(Address::new([1u8; 20]), Address::new([0u8; 20]));

        let error = check_built_block_binding(&block, &genesis_block())
            .expect_err("a payload that commits another proposer must not be proposed");

        assert!(
            format!("{error:#}").contains("is not the round proposer"),
            "the error must name the broken rule, got: {error:#}",
        );
    }

    #[test]
    fn reused_v1_block_that_commits_another_proposer_fail_stops() {
        let block = v1_block_committing(Address::new([1u8; 20]), Address::new([0x99; 20]));

        let metrics = AppMetrics::default();
        let error = check_reused_block_binding(
            &block,
            block.height,
            block.round,
            Some(&genesis_block()),
            &metrics,
        )
        .expect_err("a reused block that commits another proposer must not be proposed");

        assert!(
            error.downcast_ref::<HaltAndWait>().is_some(),
            "expected a fail-stop, got: {error:#}",
        );
        assert!(
            format!("{error:#}").contains("is not the round proposer"),
            "the halt must name the broken rule, got: {error:#}",
        );
        assert_eq!(
            metrics.get_binding_halt_count(BindingHaltSite::ReusedBlock),
            1,
        );
    }

    /// A reused block already carries the signature the stream will send, so the
    /// undecided row is left as stored.
    #[tokio::test]
    async fn reused_block_is_not_written_again() {
        let height = Height::new(1);
        let round = Round::new(0);
        let proposer = Address::new([1u8; 20]);
        let block = test_block(height, round, proposer, 0x11);
        let block_hash = block.self_reported_block_hash();

        let mut undecided = MockUndecidedBlocksRepository::new();
        undecided
            .expect_get_by_round()
            .with(eq(height), eq(round))
            .return_once(move |_, _| Ok(vec![block]));
        undecided.expect_store_undecided_block().times(0);

        let (network, mut inbound) = mpsc::channel(8);
        tokio::spawn(async move { while inbound.recv().await.is_some() {} });

        let engine = Engine::new(
            Box::new(MockEngineAPI::new()),
            Box::new(MockEthereumAPI::new()),
        );
        let signer = TestSigner::with_behavior(SignBehavior::Succeed);

        let proposed = on_get_value(
            network,
            &engine,
            AppMetrics::default(),
            undecided,
            MockInvalidPayloadsRepository::new(),
            height,
            round,
            proposer,
            None,
            Address::new([2u8; 20]),
            &signer,
            StreamId::new(Bytes::from_static(&[42; 20])),
            Duration::from_secs(5),
            None,
            SyncState::InSync,
        )
        .await
        .expect("a reused block is proposed");

        let proposed = proposed.expect("the reused block is a proposal");
        assert_eq!(proposed.value.id(), block_hash.into());
    }

    #[tokio::test]
    async fn returns_none_when_no_blocks_stored() {
        let height = Height::new(1);
        let round = Round::new(0);

        let mut mock = MockUndecidedBlocksRepository::new();
        mock.expect_get_by_round()
            .with(eq(height), eq(round))
            .return_once(|_, _| Ok(vec![]));

        let result = get_previously_built_block(mock, Address::new([1u8; 20]), height, round).await;

        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn returns_block_when_single_match() {
        let height = Height::new(5);
        let round = Round::new(2);
        let proposer = Address::new([1u8; 20]);
        let block = test_block(height, round, proposer, 0xAA);
        let expected_hash = block.self_reported_block_hash();

        let mut mock = MockUndecidedBlocksRepository::new();
        mock.expect_get_by_round()
            .with(eq(height), eq(round))
            .return_once(move |_, _| Ok(vec![block]));

        let result = get_previously_built_block(mock, proposer, height, round).await;

        let found = result.unwrap().unwrap();
        assert_eq!(found.self_reported_block_hash(), expected_hash);
        assert_eq!(found.proposer, proposer);
    }

    #[tokio::test]
    async fn returns_none_when_proposer_does_not_match() {
        let height = Height::new(5);
        let round = Round::new(2);
        let stored_proposer = Address::new([1u8; 20]);
        let queried_proposer = Address::new([2u8; 20]);
        let block = test_block(height, round, stored_proposer, 0xAA);

        let mut mock = MockUndecidedBlocksRepository::new();
        mock.expect_get_by_round()
            .with(eq(height), eq(round))
            .return_once(move |_, _| Ok(vec![block]));

        let result = get_previously_built_block(mock, queried_proposer, height, round).await;

        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn returns_matching_block_among_different_proposers() {
        let height = Height::new(5);
        let round = Round::new(2);
        let proposer_a = Address::new([1u8; 20]);
        let proposer_b = Address::new([2u8; 20]);
        let block_a = test_block(height, round, proposer_a, 0xAA);
        let block_b = test_block(height, round, proposer_b, 0xBB);
        let expected_hash = block_a.self_reported_block_hash();

        let mut mock = MockUndecidedBlocksRepository::new();
        mock.expect_get_by_round()
            .with(eq(height), eq(round))
            .return_once(move |_, _| Ok(vec![block_a, block_b]));

        let result = get_previously_built_block(mock, proposer_a, height, round).await;

        let found = result.unwrap().unwrap();
        assert_eq!(found.self_reported_block_hash(), expected_hash);
        assert_eq!(found.proposer, proposer_a);
    }

    #[tokio::test]
    async fn errors_when_multiple_blocks_for_same_proposer() {
        let height = Height::new(5);
        let round = Round::new(2);
        let proposer = Address::new([1u8; 20]);
        let block_1 = test_block(height, round, proposer, 0xAA);
        let block_2 = test_block(height, round, proposer, 0xBB);

        let mut mock = MockUndecidedBlocksRepository::new();
        mock.expect_get_by_round()
            .with(eq(height), eq(round))
            .return_once(move |_, _| Ok(vec![block_1, block_2]));

        let result = get_previously_built_block(mock, proposer, height, round).await;

        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Multiple undecided blocks found"),
            "Expected 'Multiple undecided blocks found' in error, got: {msg}"
        );
    }

    #[tokio::test]
    async fn propagates_repository_error() {
        let height = Height::new(5);
        let round = Round::new(2);

        let mut mock = MockUndecidedBlocksRepository::new();
        mock.expect_get_by_round()
            .with(eq(height), eq(round))
            .return_once(|_, _| Err(std::io::Error::other("db connection lost")));

        let result = get_previously_built_block(mock, Address::new([1u8; 20]), height, round).await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("db connection lost"));
    }

    #[tokio::test(start_paused = true)]
    async fn abstains_when_proposal_signing_fails() {
        let height = Height::new(7);
        let round = Round::new(0);
        let block = unsigned_block(height, round);
        let signer = TestSigner::with_behavior(SignBehavior::Fail);
        let stream_id = StreamId::new(Bytes::from_static(&[42; 20]));
        let budget = Duration::from_secs(1);
        let started_at = tokio::time::Instant::now();

        let result = sign_proposal_stream(
            stream_id,
            &signer,
            &block,
            EngineDeadline::within(budget),
            height,
            round,
        )
        .await;

        assert!(
            result.is_none(),
            "a signing failure must abstain (None), never propagate and crash the node"
        );
        assert!(
            started_at.elapsed() < budget,
            "a signing failure must return before the round deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn abstains_when_the_signer_declines_proposal_parts() {
        let height = Height::new(7);
        let round = Round::new(0);
        let block = unsigned_block(height, round);
        let signer = TestSigner::with_behavior(SignBehavior::Refuse);
        let stream_id = StreamId::new(Bytes::from_static(&[42; 20]));
        let budget = Duration::from_secs(1);
        let started_at = tokio::time::Instant::now();

        let result = sign_proposal_stream(
            stream_id,
            &signer,
            &block,
            EngineDeadline::within(budget),
            height,
            round,
        )
        .await;

        assert!(
            result.is_none(),
            "a refusal must abstain (None), the same way a signing failure does"
        );
        assert!(
            started_at.elapsed() < budget,
            "a refusal is immediate and must not wait out the round deadline"
        );
    }

    #[tokio::test]
    async fn prepares_stream_when_proposal_signing_succeeds() {
        let height = Height::new(7);
        let round = Round::new(0);
        let block = unsigned_block(height, round);
        let signer = TestSigner::with_behavior(SignBehavior::Succeed);
        let stream_id = StreamId::new(Bytes::from_static(&[42; 20]));

        let result = sign_proposal_stream(
            stream_id,
            &signer,
            &block,
            EngineDeadline::within(Duration::from_secs(1)),
            height,
            round,
        )
        .await;

        assert!(
            result.is_some(),
            "a healthy signer must yield a prepared proposal-part stream"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn abstains_when_proposal_signing_exceeds_remaining_round_budget() {
        let height = Height::new(7);
        let round = Round::new(0);
        let block = unsigned_block(height, round);
        // Signer eventually succeeds, but only well past the round budget.
        let signer = TestSigner::with_behavior(SignBehavior::Slow(Duration::from_secs(30)));
        let stream_id = StreamId::new(Bytes::from_static(&[42; 20]));
        let deadline = EngineDeadline::within(Duration::from_secs(3));
        tokio::time::advance(Duration::from_secs(2)).await;
        let started_at = tokio::time::Instant::now();

        let result =
            sign_proposal_stream(stream_id, &signer, &block, deadline, height, round).await;

        assert!(
            result.is_none(),
            "signing that exceeds the round budget must abstain, not block the consensus loop"
        );
        assert_eq!(started_at.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn unknown_payload_with_blocklisted_recipient_returns_true() {
        let parent_hash = B256::repeat_byte(0xAB);
        let previous_block = ExecutionBlock {
            block_hash: parent_hash,
            block_number: 9,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };
        let height = Height::new(10);
        let round = Round::new(0);
        let fee_recipient = Address::new([7u8; 20]);
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted()
            .withf(move |addr, block| {
                *addr == fee_recipient && *block == BlockId::from(parent_hash)
            })
            .times(1)
            .returning(|_, _| Ok(true));
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let build_error =
            eyre::Report::new(EngineApiRpcError::new(-38001, "Unknown payload", None));
        let deadline = EngineDeadline::within(Duration::from_secs(30));

        assert!(
            should_not_propose_with_blocklisted_recipient(
                &engine,
                &build_error,
                fee_recipient,
                &previous_block,
                deadline,
                height,
                round,
            )
            .await
        );
    }

    #[tokio::test]
    async fn unknown_payload_without_blocklisted_recipient_returns_false() {
        let parent_hash = B256::repeat_byte(0xAB);
        let previous_block = ExecutionBlock {
            block_hash: parent_hash,
            block_number: 9,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };
        let height = Height::new(10);
        let round = Round::new(0);
        let fee_recipient = Address::new([7u8; 20]);
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted()
            .withf(move |addr, block| {
                *addr == fee_recipient && *block == BlockId::from(parent_hash)
            })
            .times(1)
            .returning(|_, _| Ok(false));
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let build_error =
            eyre::Report::new(EngineApiRpcError::new(-38001, "Unknown payload", None));
        let deadline = EngineDeadline::within(Duration::from_secs(30));

        assert!(
            !should_not_propose_with_blocklisted_recipient(
                &engine,
                &build_error,
                fee_recipient,
                &previous_block,
                deadline,
                height,
                round,
            )
            .await
        );
    }

    #[tokio::test]
    async fn unknown_payload_with_failed_blocklist_query_returns_false() {
        let parent_hash = B256::repeat_byte(0xAB);
        let previous_block = ExecutionBlock {
            block_hash: parent_hash,
            block_number: 9,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };
        let height = Height::new(10);
        let round = Round::new(0);
        let fee_recipient = Address::new([7u8; 20]);
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted()
            .withf(move |addr, block| {
                *addr == fee_recipient && *block == BlockId::from(parent_hash)
            })
            .times(1)
            .returning(|_, _| Err(eyre::eyre!("eth_call failed")));
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let build_error =
            eyre::Report::new(EngineApiRpcError::new(-38001, "Unknown payload", None));
        let deadline = EngineDeadline::within(Duration::from_secs(30));

        assert!(
            !should_not_propose_with_blocklisted_recipient(
                &engine,
                &build_error,
                fee_recipient,
                &previous_block,
                deadline,
                height,
                round,
            )
            .await
        );
    }

    /// Pins non-UnknownPayload failures as fatal without a diagnostic call.
    #[tokio::test]
    async fn non_unknown_payload_error_never_runs_diagnostic() {
        let parent_hash = B256::repeat_byte(0xAB);
        let previous_block = ExecutionBlock {
            block_hash: parent_hash,
            block_number: 9,
            parent_hash: B256::ZERO,
            timestamp: 0,
        };
        let height = Height::new(10);
        let round = Round::new(0);
        let fee_recipient = Address::new([7u8; 20]);
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted().times(0);
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let build_error = eyre::Report::new(EngineApiRpcError::new(-32603, "Internal error", None));
        let deadline = EngineDeadline::within(Duration::from_secs(30));

        assert!(
            !should_not_propose_with_blocklisted_recipient(
                &engine,
                &build_error,
                fee_recipient,
                &previous_block,
                deadline,
                height,
                round,
            )
            .await
        );
    }
}

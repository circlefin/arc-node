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

use bytes::Bytes;
use eyre::{eyre, Context as _};
use sha3::Digest;
use ssz::{Decode, Encode};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::streaming::CHUNK_SIZE;

use malachitebft_app_channel::app::streaming::{StreamContent, StreamId, StreamMessage};
use malachitebft_app_channel::app::types::core::{Round, Validity};
use malachitebft_app_channel::NetworkMsg;

#[cfg(not(feature = "payload-v1"))]
use alloy_rpc_types_engine::ExecutionPayloadV3;
use arc_consensus_types::payload::ArcPayload;
#[cfg(not(feature = "payload-v1"))]
use arc_consensus_types::payload::UnsupportedPayloadVariant;
use arc_consensus_types::proposer::ProposerSelector;
use arc_consensus_types::signing::{
    ArcVerifier, Signature, SigningError, SigningProvider, VerificationResult,
};
use arc_consensus_types::{
    ArcContext, Height, ProposalData, ProposalFin, ProposalInit, ProposalPart, ProposalParts,
    Validator, ValidatorSet,
};

use crate::block::ConsensusBlock;

/// Why a block cannot become proposal parts.
///
/// Signing is the only failure today, but this stays a named enum rather than a bare
/// [`SigningError`]: it is the block-to-parts boundary of this layer, so a future failure mode
/// adds a variant here without changing the [`prepare_stream`] and [`make_proposal_parts`]
/// signatures the rest of the layer depends on.
#[derive(Debug, thiserror::Error)]
pub enum ProposalPartsError {
    #[error(transparent)]
    Signing(#[from] SigningError),
    #[cfg(not(feature = "payload-v1"))]
    #[error(transparent)]
    UnsupportedPayload(#[from] UnsupportedPayloadVariant),
}

#[cfg_attr(test, mockall::automock(type Error = std::io::Error;))]
pub trait PublishProposalPart {
    type Error: std::error::Error + Send + Sync + 'static;

    async fn publish_proposal_part(
        &self,
        msg: StreamMessage<ProposalPart>,
    ) -> Result<(), Self::Error>;
}

impl<T> PublishProposalPart for &'_ T
where
    T: PublishProposalPart,
{
    type Error = T::Error;

    async fn publish_proposal_part(
        &self,
        msg: StreamMessage<ProposalPart>,
    ) -> Result<(), Self::Error> {
        (*self).publish_proposal_part(msg).await
    }
}

impl PublishProposalPart for mpsc::Sender<NetworkMsg<ArcContext>> {
    type Error = mpsc::error::SendError<NetworkMsg<ArcContext>>;

    async fn publish_proposal_part(
        &self,
        msg: StreamMessage<ProposalPart>,
    ) -> Result<(), Self::Error> {
        self.send(NetworkMsg::PublishProposalPart(msg)).await
    }
}

/// Streams the given proposal parts over the network.
pub async fn stream_proposal(
    publish: impl PublishProposalPart,
    height: Height,
    round: Round,
    stream_messages: Vec<StreamMessage<ProposalPart>>,
) -> Result<(), eyre::Error> {
    for msg in stream_messages {
        info!(
            %height, %round, stream_id = %msg.stream_id, sequence = %msg.sequence,
            "Streaming proposal part: {:?}", msg.content
        );

        publish
            .publish_proposal_part(msg)
            .await
            .wrap_err("Failed to send proposal part to network")?;
    }

    Ok(())
}

/// Splits the given consensus block into proposal parts and prepares stream messages
/// for each part, along with the signature of the entire proposal.
///
/// `Ok(None)` means the signer declined to sign the parts, so there is nothing to stream.
pub async fn prepare_stream(
    stream_id: StreamId,
    signing_provider: &impl SigningProvider<ArcContext>,
    consensus_block: &ConsensusBlock,
) -> Result<Option<(Vec<StreamMessage<ProposalPart>>, Signature)>, ProposalPartsError> {
    let Some((parts, signature)) = make_proposal_parts(signing_provider, consensus_block).await?
    else {
        return Ok(None);
    };

    // +1 for the Fin message; Vec length <= isize::MAX, so +1 cannot overflow usize
    #[allow(clippy::arithmetic_side_effects)]
    let mut msgs = Vec::with_capacity(parts.len() + 1);
    let mut sequence = 0u64;

    for part in parts {
        let msg = StreamMessage::new(stream_id.clone(), sequence, StreamContent::Data(part));
        // Bounded by parts.len() which is bounded by MAX_MESSAGES_PER_STREAM
        #[allow(clippy::arithmetic_side_effects)]
        {
            sequence += 1;
        }
        msgs.push(msg);
    }

    msgs.push(StreamMessage::new(stream_id, sequence, StreamContent::Fin));

    Ok(Some((msgs, signature)))
}

/// Splits the given consensus block into proposal parts and computes the signature
/// for the entire proposal.
///
/// `Ok(None)` means the signer declined to sign; the block is left unsigned.
pub(crate) async fn make_proposal_parts(
    signing_provider: &impl SigningProvider<ArcContext>,
    block: &ConsensusBlock,
) -> Result<Option<(Vec<ProposalPart>, Signature)>, ProposalPartsError> {
    let mut hasher = sha3::Keccak256::new();
    let mut parts = Vec::new();
    // TODO(PayloadHardfork): Switch on a runtime-activated hardfork flag. Encode counterpart of
    // the decode switch in `assemble_block_from_parts`; both sides must move together.
    #[cfg(not(feature = "payload-v1"))]
    let data = block.execution_payload.try_as_legacy()?.as_ssz_bytes();
    #[cfg(feature = "payload-v1")]
    let data = block.execution_payload.as_ssz_bytes();

    // Init
    {
        debug_assert!(
            block.valid_round.is_nil(),
            "valid_round must be nil, got {}",
            block.valid_round
        );

        parts.push(ProposalPart::Init(ProposalInit::new(
            block.height,
            block.round,
            Round::Nil,
            block.proposer,
        )));

        hasher.update(block.height.as_u64().to_be_bytes().as_slice());
        hasher.update(block.round.as_i64().to_be_bytes().as_slice());
    }

    // Data
    {
        for chunk in data.chunks(CHUNK_SIZE) {
            let chunk_data = ProposalData::new(Bytes::copy_from_slice(chunk));
            parts.push(ProposalPart::Data(chunk_data));
            hasher.update(chunk);
        }
    }

    // Fin
    let signature = match &block.signature {
        Some(signature) => {
            // Restreaming: reuse the signature, never re-sign. Under v2 the watermark
            // has usually advanced past this height and round, so a re-sign would be
            // refused as stale even with identical bytes. See the guard in
            // restream_proposal.rs.
            *signature
        }
        None => {
            // We are streaming a new proposal, so we need to sign it
            let hash = hasher.finalize().to_vec();

            match signing_provider
                .sign_proposal_parts(&hash, block.height, block.round)
                .await?
            {
                Some(signature) => signature,
                None => return Ok(None),
            }
        }
    };

    parts.push(ProposalPart::Fin(ProposalFin::new(signature)));

    Ok(Some((parts, signature)))
}

/// Validates the proposal parts by checking the proposer and signature.
///
/// Every node runs this for each proposal it receives, and the check needs no key of its own — it
/// verifies against the proposer's public key. It therefore takes no signing provider, so a node
/// that never signs does not have to hold one to receive proposals.
///
/// ## Important
/// This function assumes that the parts are for the current height
pub fn validate_proposal_parts(parts: &ProposalParts, expected_proposer: &Validator) -> bool {
    // Check that the parts are from the expected proposer
    if expected_proposer.address != parts.proposer() {
        warn!(
            parts.height = %parts.height(),
            parts.round = %parts.round(),
            parts.proposer = %parts.proposer(),
            expected_proposer = %expected_proposer.address,
            "Received proposal part from non-proposer, ignoring"
        );

        return false;
    }

    let fin = parts.fin();
    let hash = parts.hash();

    // Check proposal parts signature
    // NOTE: `expected_proposer` is guaranteed to be the proposer of these parts
    match ArcVerifier::verify_signed_bytes(&hash, &fin.signature, &expected_proposer.public_key) {
        VerificationResult::Valid => true,

        VerificationResult::Invalid => {
            warn!(
                parts.height = %parts.height(),
                parts.round = %parts.round(),
                parts.proposer = %parts.proposer(),
                parts.hash = %hex::encode(hash),
                parts.signature = %hex::encode(fin.signature.to_bytes()),
                "Received proposal parts with invalid signature, ignoring"
            );

            false
        }
    }
}

/// Resolves the expected proposer for a set of proposal parts.
///
/// Selection uses `parts.round()`, which the parts signature covers. Restreamed parts
/// carry the round and proposer the block was stored with, so the same round resolves
/// the original proposer.
pub fn resolve_expected_proposer<'a>(
    proposer_selector: &dyn ProposerSelector,
    validator_set: &'a ValidatorSet,
    parts: &ProposalParts,
) -> &'a Validator {
    proposer_selector.select_proposer(validator_set, parts.height(), parts.round())
}

/// Re-assemble a [`ConsensusBlock`] from its [`ProposalParts`].
pub fn assemble_block_from_parts(parts: &ProposalParts) -> eyre::Result<ConsensusBlock> {
    // Calculate total size and allocate buffer
    let total_size = parts.data_size();
    let mut block_bytes = Vec::with_capacity(total_size);

    // Concatenate all chunks
    for part in parts.data() {
        block_bytes.extend_from_slice(&part.bytes);
    }

    // TODO(PayloadHardfork): Switch on a runtime-activated hardfork flag.
    #[cfg(not(feature = "payload-v1"))]
    let execution_payload = ExecutionPayloadV3::from_ssz_bytes(&block_bytes)
        .map(ArcPayload::from)
        .map_err(|e| eyre!("Failed to decode execution payload: {e:?}"))?;
    #[cfg(feature = "payload-v1")]
    let execution_payload = ArcPayload::from_ssz_bytes(&block_bytes)
        .map_err(|e| eyre!("Failed to decode execution payload: {e:?}"))?;

    let consensus_block = ConsensusBlock {
        height: parts.height(),
        round: parts.round(),
        valid_round: Round::Nil,
        proposer: parts.proposer(),
        validity: Validity::Valid,
        execution_payload,
        signature: Some(parts.fin().signature),
    };

    Ok(consensus_block)
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloy_rpc_types_engine::ExecutionPayloadV3;
    use arc_consensus_types::proposer::RoundRobin;
    use arc_consensus_types::{Address, ProposalFin, ProposalInit, ValidatorSet};
    #[cfg(feature = "payload-v1")]
    use arc_shared::assertions::assert_err;
    use arc_signer::local::{LocalSigningProvider, PrivateKey, PublicKey};

    fn make_validator_set(n: usize) -> (Vec<PrivateKey>, ValidatorSet) {
        let mut rng = rand::thread_rng();
        let keys: Vec<PrivateKey> = (0..n).map(|_| PrivateKey::generate(&mut rng)).collect();
        let validators: Vec<Validator> = keys
            .iter()
            .map(|k| Validator::new(k.public_key(), 1))
            .collect();
        (keys, ValidatorSet::new(validators))
    }

    /// Build minimal ProposalParts with the given init fields and sign with the given key.
    async fn make_signed_parts(
        height: Height,
        round: Round,
        pol_round: Round,
        proposer_pub: PublicKey,
        signing_key: &PrivateKey,
    ) -> ProposalParts {
        use sha3::Digest;

        let proposer = Address::from_public_key(&proposer_pub);
        let init = ProposalInit::new(height, round, pol_round, proposer);

        let mut hasher = sha3::Keccak256::new();
        hasher.update(height.as_u64().to_be_bytes());
        hasher.update(round.as_i64().to_be_bytes());
        let hash = hasher.finalize().to_vec();

        let provider = LocalSigningProvider::new(signing_key.clone());
        let signature = provider.sign(&hash);

        ProposalParts::new(vec![
            ProposalPart::Init(init),
            ProposalPart::Fin(ProposalFin::new(signature)),
        ])
        .unwrap()
    }

    #[test]
    fn resolve_proposer_without_pol_round_uses_parts_round() {
        let selector = RoundRobin;
        let (_keys, validator_set) = make_validator_set(3);

        let height = Height::new(1);
        let round = Round::new(2);

        // Build minimal parts with pol_round = Nil
        let init = ProposalInit::new(
            height,
            round,
            Round::Nil,
            validator_set.get_by_index(0).unwrap().address,
        );
        let fin = ProposalFin::new(arc_consensus_types::signing::Signature::test());
        let parts =
            ProposalParts::new(vec![ProposalPart::Init(init), ProposalPart::Fin(fin)]).unwrap();

        let expected = resolve_expected_proposer(&selector, &validator_set, &parts);
        let round_proposer = selector.select_proposer(&validator_set, height, round);

        assert_eq!(expected.address, round_proposer.address);
    }

    #[test]
    fn resolve_proposer_with_pol_round_still_uses_parts_round() {
        let selector = RoundRobin;
        let (_keys, validator_set) = make_validator_set(3);

        let height = Height::new(1);
        let parts_round = Round::new(2);
        let pol_round = Round::new(0);

        let parts_round_proposer = selector.select_proposer(&validator_set, height, parts_round);
        let pol_round_proposer = selector.select_proposer(&validator_set, height, pol_round);

        // Ensure they differ so the test is meaningful
        assert_ne!(
            parts_round_proposer.address, pol_round_proposer.address,
            "Test requires different proposers for parts_round and pol_round"
        );

        // Parts with non-Nil pol_round
        let init = ProposalInit::new(height, parts_round, pol_round, pol_round_proposer.address);
        let fin = ProposalFin::new(arc_consensus_types::signing::Signature::test());
        let parts =
            ProposalParts::new(vec![ProposalPart::Init(init), ProposalPart::Fin(fin)]).unwrap();

        let expected = resolve_expected_proposer(&selector, &validator_set, &parts);

        // Always resolves to the parts.round() proposer, regardless of pol_round
        assert_eq!(expected.address, parts_round_proposer.address);
        assert_ne!(expected.address, pol_round_proposer.address);
    }

    /// Parts signed by the proposer for parts.round() pass validation.
    #[tokio::test]
    async fn proposal_parts_from_correct_proposer_pass_validation() {
        let selector = RoundRobin;
        let (keys, validator_set) = make_validator_set(3);

        let height = Height::new(1);
        let round = Round::new(2);

        let expected_proposer = selector.select_proposer(&validator_set, height, round);
        let signing_key = keys
            .iter()
            .find(|k| Address::from_public_key(&k.public_key()) == expected_proposer.address)
            .unwrap();

        let parts = make_signed_parts(
            height,
            round,
            Round::Nil,
            signing_key.public_key(),
            signing_key,
        )
        .await;

        let resolved = resolve_expected_proposer(&selector, &validator_set, &parts);
        assert!(validate_proposal_parts(&parts, resolved));
    }

    /// Parts carrying a non-Nil pol_round but signed by the pol_round proposer
    /// rather than the parts.round() proposer fail validation.
    #[tokio::test]
    async fn proposal_parts_signed_by_non_proposer_fail_validation() {
        let selector = RoundRobin;
        let (keys, validator_set) = make_validator_set(3);

        let height = Height::new(1);
        let pol_round = Round::new(0);
        let parts_round = Round::new(2);

        let pol_round_proposer = selector.select_proposer(&validator_set, height, pol_round);
        let parts_round_proposer = selector.select_proposer(&validator_set, height, parts_round);

        assert_ne!(pol_round_proposer.address, parts_round_proposer.address);

        let signing_key = keys
            .iter()
            .find(|k| Address::from_public_key(&k.public_key()) == pol_round_proposer.address)
            .unwrap();

        // Parts with round=parts_round, pol_round set, signed by pol_round proposer
        let parts = make_signed_parts(
            height,
            parts_round,
            pol_round,
            signing_key.public_key(),
            signing_key,
        )
        .await;

        // resolve_expected_proposer uses parts_round, not pol_round
        let resolved = resolve_expected_proposer(&selector, &validator_set, &parts);
        assert_eq!(resolved.address, parts_round_proposer.address);

        // Validation fails: parts.proposer() is pol_round proposer, but expected is parts_round proposer
        assert!(!validate_proposal_parts(&parts, resolved));
    }

    /// Restreamed parts carry a nil pol_round and keep the round, proposer and
    /// signature the block was stored with.
    #[tokio::test]
    async fn restreamed_parts_pin_pol_round_to_nil_and_pass_validation() {
        use arbitrary::{Arbitrary, Unstructured};

        let mut u = Unstructured::new(&[0u8; 512]);
        let payload = ExecutionPayloadV3::arbitrary(&mut u).unwrap();

        let selector = RoundRobin;
        let (keys, validator_set) = make_validator_set(3);

        let height = Height::new(1);
        let round = Round::new(2);

        let round_proposer = selector.select_proposer(&validator_set, height, round);

        let signing_key = keys
            .iter()
            .find(|k| Address::from_public_key(&k.public_key()) == round_proposer.address)
            .unwrap();
        let provider = LocalSigningProvider::new(signing_key.clone());

        let mut block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer: round_proposer.address,
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(payload),
            signature: None,
        };

        // Original stream signs the block
        let (_, signature) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        block.signature = Some(signature);

        // Restream reuses the stored signature, round and proposer
        let (raw_parts, _) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        let parts = ProposalParts::new(raw_parts).unwrap();

        assert_eq!(parts.init().pol_round, Round::Nil);

        let resolved = resolve_expected_proposer(&selector, &validator_set, &parts);
        assert_eq!(resolved.address, round_proposer.address);
        assert!(validate_proposal_parts(&parts, resolved));
    }

    /// A stream whose Init carries a non-nil pol_round still assembles to a nil
    /// valid_round, and its signature verifies either way because pol_round is unsigned.
    #[tokio::test]
    async fn assemble_block_pins_valid_round_to_nil_for_non_nil_init() {
        use arbitrary::{Arbitrary, Unstructured};

        let mut u = Unstructured::new(&[0u8; 512]);
        let payload = ArcPayload::Legacy(ExecutionPayloadV3::arbitrary(&mut u).unwrap());

        let selector = RoundRobin;
        let (keys, validator_set) = make_validator_set(3);

        let height = Height::new(10);
        let round = Round::new(3);
        let pol_round = Round::new(1);

        let round_proposer = selector.select_proposer(&validator_set, height, round);
        let pol_round_proposer = selector.select_proposer(&validator_set, height, pol_round);

        assert_ne!(
            round_proposer.address, pol_round_proposer.address,
            "Test requires round and pol_round to select different proposers"
        );

        let proposer = round_proposer.address;
        let signing_key = keys
            .iter()
            .find(|k| Address::from_public_key(&k.public_key()) == proposer)
            .unwrap();

        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: payload,
            signature: None,
        };

        let provider = LocalSigningProvider::new(signing_key.clone());
        let (raw_parts, _sig) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");

        // Rebuild the stream with a non-nil pol_round, leaving the data and signature intact
        let mutated = raw_parts
            .into_iter()
            .map(|part| match part {
                ProposalPart::Init(_) => {
                    ProposalPart::Init(ProposalInit::new(height, round, pol_round, proposer))
                }
                part @ (ProposalPart::Data(_) | ProposalPart::Fin(_)) => part,
            })
            .collect::<Vec<_>>();
        let parts = ProposalParts::new(mutated).unwrap();

        assert_eq!(parts.init().pol_round, pol_round);

        let resolved = resolve_expected_proposer(&selector, &validator_set, &parts);
        assert_eq!(
            resolved.address, round_proposer.address,
            "proposer selection must use parts.round(), not the mutated pol_round"
        );
        assert!(
            validate_proposal_parts(&parts, resolved),
            "pol_round is outside the signed digest, so the signature still verifies"
        );

        let assembled = assemble_block_from_parts(&parts).unwrap();
        assert_eq!(assembled.valid_round, Round::Nil);
        assert_eq!(
            assembled.execution_payload, block.execution_payload,
            "assemble_block_from_parts must reassemble the exact Legacy payload"
        );
    }

    #[tokio::test]
    async fn assemble_block_preserves_nil_valid_round() {
        use arbitrary::{Arbitrary, Unstructured};

        let mut u = Unstructured::new(&[0u8; 512]);
        let payload = ArcPayload::Legacy(ExecutionPayloadV3::arbitrary(&mut u).unwrap());

        let (keys, _) = make_validator_set(1);
        let signing_key = &keys[0];
        let proposer = Address::from_public_key(&signing_key.public_key());

        let block = ConsensusBlock {
            height: Height::new(5),
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: payload,
            signature: None,
        };

        let provider = LocalSigningProvider::new(signing_key.clone());
        let (raw_parts, _sig) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        let parts = ProposalParts::new(raw_parts).unwrap();

        assert_eq!(parts.init().pol_round, Round::Nil);

        let assembled = assemble_block_from_parts(&parts).unwrap();
        assert_eq!(assembled.valid_round, Round::Nil);
    }

    /// A V1 block round trips over the gossip wire: `prepare_stream` streams it, and the receiver
    /// reassembles the exact block, every `ArcHeaderFieldsV1` field included. The streamed
    /// signature also verifies against the proposer, so the receive path's signature check is
    /// covered too.
    #[cfg(feature = "payload-v1")]
    #[tokio::test]
    async fn v1_payload_round_trips_over_the_gossip_wire() {
        use arbitrary::{Arbitrary, Unstructured};
        use arc_consensus_types::header::ArcHeaderFieldsV1;
        use arc_consensus_types::payload::{ArcPayloadV1, EncryptedApsStateRoot};
        use arc_consensus_types::B256;

        let mut u = Unstructured::new(&[0u8; 512]);
        let inner = ExecutionPayloadV3::arbitrary(&mut u).unwrap();

        let (keys, _) = make_validator_set(1);
        let signing_key = &keys[0];
        let proposer = Address::from_public_key(&signing_key.public_key());

        let height = Height::new(1);
        let round = Round::new(0);
        let mut block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: ArcPayload::V1(ArcPayloadV1::new(
                inner,
                ArcHeaderFieldsV1 {
                    height: height.as_u64(),
                    fork_id: 0,
                    timestamp_nanos: 0,
                    proposer,
                    encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                    next_block_validator_set_hash: B256::ZERO,
                },
            )),
            signature: None,
        };

        let provider = LocalSigningProvider::new(signing_key.clone());
        let stream_id = crate::streaming::new_stream_id(height, round, 0);

        // Stream, then collect the Data-content parts a receiver reassembles from the stream.
        let (msgs, signature) = prepare_stream(stream_id, &provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        let raw_parts: Vec<ProposalPart> = msgs
            .into_iter()
            .filter_map(|m| m.content.into_data())
            .collect();
        let parts = ProposalParts::new(raw_parts).unwrap();

        // The signature over the parts verifies against the proposer's key.
        let validator = Validator::new(signing_key.public_key(), 1);
        assert!(validate_proposal_parts(&parts, &validator));

        // The block reassembles byte for byte, including every V1 Arc field.
        block.signature = Some(signature);
        assert_eq!(assemble_block_from_parts(&parts).unwrap(), block);
    }

    /// Execution payload with fixed contents, shared by the golden wire tests so a golden only
    /// moves when the wire schema moves.
    fn golden_inner_payload() -> ExecutionPayloadV3 {
        use alloy_primitives::{Address as EthAddress, Bloom, Bytes as EthBytes, B256, U256};
        use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2};

        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::repeat_byte(0x11),
                    fee_recipient: EthAddress::repeat_byte(0x22),
                    state_root: B256::repeat_byte(0x33),
                    receipts_root: B256::repeat_byte(0x44),
                    logs_bloom: Bloom::repeat_byte(0x55),
                    prev_randao: B256::repeat_byte(0x66),
                    block_number: 99,
                    gas_limit: 30_000_000,
                    gas_used: 21_000,
                    timestamp: 1_700_000_123,
                    extra_data: EthBytes::from_static(b"arc-node-extra"),
                    base_fee_per_gas: U256::from(7_000_000_000u64),
                    block_hash: B256::repeat_byte(0x7c),
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 131_072,
            excess_blob_gas: 262_144,
        }
    }

    /// The fixed inner payload as a Legacy `ArcPayload`.
    fn golden_legacy_payload() -> ArcPayload {
        ArcPayload::Legacy(golden_inner_payload())
    }

    /// The fixed inner payload wrapped as a V1 `ArcPayload`, with fixed Arc fields.
    #[cfg(feature = "payload-v1")]
    fn golden_v1_payload() -> ArcPayload {
        use arc_consensus_types::header::ArcHeaderFieldsV1;
        use arc_consensus_types::payload::{ArcPayloadV1, EncryptedApsStateRoot};
        use arc_consensus_types::B256;

        ArcPayload::V1(ArcPayloadV1::new(
            golden_inner_payload(),
            ArcHeaderFieldsV1 {
                height: 99,
                fork_id: 7,
                timestamp_nanos: 1_700_000_123_000_000_000,
                proposer: Address::repeat_byte(0xab),
                encrypted_aps_state_root: EncryptedApsStateRoot::repeat_byte(0x88),
                next_block_validator_set_hash: B256::repeat_byte(0xcd),
            },
        ))
    }

    /// Freezes the proposal-parts gossip wire, which a round trip cannot pin: a coordinated change
    /// to the payload SSZ, the height or round encoding, or the hash preimage order passes encode
    /// and decode together while a peer on the older version computes a different proposal hash and
    /// rejects the block. The streamed Data parts are version-first `ArcPayload` SSZ: byte 0 is the
    /// `ArcPayloadVersion` (`0x00` for Legacy), and the body follows. `make_proposal_parts` hashes
    /// the height, the round, then each payload chunk into the Keccak the proposer signs and every
    /// receiver verifies, so these bytes are that hash's preimage. ed25519 is deterministic
    /// (RFC 8032), so a fixed key over a fixed block pins the signature too. A failure means the
    /// gossip wire moved; regenerate only as a deliberate, coordinated network upgrade.
    #[cfg(feature = "payload-v1")]
    #[tokio::test]
    async fn proposal_parts_wire_bytes_are_stable() {
        let signing_key = PrivateKey::from([0x11; 32]);
        let proposer = Address::from_public_key(&signing_key.public_key());

        let block = ConsensusBlock {
            height: Height::new(99),
            round: Round::new(2),
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: golden_legacy_payload(),
            signature: None,
        };

        let provider = LocalSigningProvider::new(signing_key);
        let (parts, signature) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");

        // Concatenated Data parts are the payload bytes a peer reassembles and hashes.
        let mut payload_bytes = Vec::new();
        let mut data_part_count = 0u64;
        for part in &parts {
            if let ProposalPart::Data(data) = part {
                payload_bytes.extend_from_slice(&data.bytes);
                data_part_count += 1;
            }
        }

        assert_eq!(
            payload_bytes,
            block.execution_payload.as_ssz_bytes(),
            "the streamed Data parts must reassemble to version-first ArcPayload SSZ"
        );

        goldie::assert_json!(serde_json::json!({
            "payload_ssz": hex::encode(&payload_bytes),
            "data_part_count": data_part_count,
            "signature": hex::encode(signature.to_bytes()),
        }));
    }

    /// The V1 counterpart of [`proposal_parts_wire_bytes_are_stable`], pinning the V1 gossip wire
    /// the same way. A V1 payload's SSZ leads with `0x01`, so this golden's `payload_ssz` must
    /// start with that byte where the Legacy golden starts with `0x00`.
    #[cfg(feature = "payload-v1")]
    #[tokio::test]
    async fn proposal_parts_wire_bytes_are_stable_v1() {
        let signing_key = PrivateKey::from([0x11; 32]);
        let proposer = Address::from_public_key(&signing_key.public_key());

        let block = ConsensusBlock {
            height: Height::new(99),
            round: Round::new(2),
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: golden_v1_payload(),
            signature: None,
        };

        let provider = LocalSigningProvider::new(signing_key);
        let (parts, signature) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");

        let mut payload_bytes = Vec::new();
        let mut data_part_count = 0u64;
        for part in &parts {
            if let ProposalPart::Data(data) = part {
                payload_bytes.extend_from_slice(&data.bytes);
                data_part_count += 1;
            }
        }

        assert_eq!(
            payload_bytes,
            block.execution_payload.as_ssz_bytes(),
            "the streamed Data parts must reassemble to version-first ArcPayload SSZ"
        );

        goldie::assert_json!(serde_json::json!({
            "payload_ssz": hex::encode(&payload_bytes),
            "data_part_count": data_part_count,
            "signature": hex::encode(signature.to_bytes()),
        }));
    }

    /// A pending row written by a pre-upgrade binary holds bare `ExecutionPayloadV3` SSZ, whose
    /// byte 0 is `parent_hash[0]`, not an `ArcPayloadVersion`. The version-first decoder must
    /// reject it rather than silently produce a block. This is the pre-upgrade pending-row case:
    /// the height is undecided, so the node drops the parts and takes the next proposal.
    #[cfg(feature = "payload-v1")]
    #[tokio::test]
    async fn assemble_rejects_bare_execution_payload_v3_from_a_pre_upgrade_row() {
        // The Legacy golden's inner payload, streamed the old way (no version byte). Byte 0 is
        // `parent_hash[0]` = 0x11, which names no `ArcPayloadVersion`.
        let bare_ssz = golden_inner_payload().as_ssz_bytes();

        let (keys, _) = make_validator_set(1);
        let signing_key = &keys[0];
        let proposer = Address::from_public_key(&signing_key.public_key());

        let parts = ProposalParts::new(vec![
            ProposalPart::Init(ProposalInit::new(
                Height::new(1),
                Round::new(0),
                Round::Nil,
                proposer,
            )),
            ProposalPart::Data(ProposalData::new(Bytes::from(bare_ssz))),
            ProposalPart::Fin(ProposalFin::new(Signature::test())),
        ])
        .unwrap();

        let err = assert_err!(assemble_block_from_parts(&parts));
        assert!(
            err.to_string()
                .contains("Failed to decode execution payload"),
            "unexpected error: {err}"
        );
    }

    /// Without `payload-v1`, a Legacy payload streams as bare `ExecutionPayloadV3` SSZ, the
    /// pre-upgrade gossip wire, and reassembles to the same payload.
    #[cfg(not(feature = "payload-v1"))]
    #[tokio::test]
    async fn a_legacy_payload_streams_as_bare_execution_payload_v3_ssz() {
        let signing_key = PrivateKey::from([0x11; 32]);
        let proposer = Address::from_public_key(&signing_key.public_key());

        let block = ConsensusBlock {
            height: Height::new(99),
            round: Round::new(2),
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: golden_legacy_payload(),
            signature: None,
        };

        let provider = LocalSigningProvider::new(signing_key);
        let (parts, _signature) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");

        let mut payload_bytes = Vec::new();
        for part in &parts {
            if let ProposalPart::Data(data) = part {
                payload_bytes.extend_from_slice(&data.bytes);
            }
        }
        assert_eq!(payload_bytes, golden_inner_payload().as_ssz_bytes());

        let parts = ProposalParts::new(parts).unwrap();
        let assembled = assemble_block_from_parts(&parts).unwrap();
        assert_eq!(assembled.execution_payload, block.execution_payload);
    }
}

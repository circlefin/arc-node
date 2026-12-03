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

use alloy_rpc_types_engine::PayloadError;
use bytesize::ByteSize;
use ssz::Encode;

use malachitebft_app_channel::app::types::core::{CommitCertificate, Round, Validity};
use malachitebft_app_channel::app::types::{LocallyProposedValue, ProposedValue};

use crate::payload::ArcPayload;
use crate::ssz::{SszBlock, SszSignature};
use crate::{signing::Signature, Address, ArcContext, BlockHash, Height, Value};

/// A block as seen by the consensus layer.
///
/// This includes the execution payload, the metadata required for consensus,
/// and the signature for its proposal parts.
/// Note that this is a block that has been proposed but not yet decided, that is,
/// consensus has not yet been reached on it. Therefore, it might not become the
/// next head of the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsensusBlock {
    pub height: Height,
    pub round: Round,
    /// Deprecated: always [`Round::Nil`]. Retained for wire and on-disk compatibility.
    pub valid_round: Round,
    pub proposer: Address,
    pub validity: Validity,
    pub execution_payload: ArcPayload,
    pub signature: Option<Signature>,
}

impl ConsensusBlock {
    /// Returns the block hash carried verbatim in the execution payload.
    ///
    /// Not recomputed from the payload, so it is untrusted; use
    /// [`Self::canonical_block_hash`] where a verified hash is required.
    pub fn self_reported_block_hash(&self) -> BlockHash {
        self.execution_payload.block_hash()
    }

    /// Recomputes the canonical block hash from the execution payload contents.
    pub fn canonical_block_hash(&self) -> Result<BlockHash, PayloadError> {
        self.execution_payload.canonical_block_hash()
    }

    /// Returns whether the self-reported block hash matches the hash recomputed
    /// from the payload contents.
    pub fn self_reported_hash_is_canonical(&self) -> bool {
        self.canonical_block_hash()
            .is_ok_and(|canonical| canonical == self.self_reported_block_hash())
    }

    /// Returns whether this block may be keyed into the undecided-blocks table:
    /// valid blocks always may; invalid blocks only if their self-reported hash
    /// is canonical.
    pub fn may_be_stored_as_undecided(&self) -> bool {
        self.validity.is_valid() || self.self_reported_hash_is_canonical()
    }

    /// Returns the size of the block in bytes when encoded using SSZ.
    pub fn size_bytes(&self) -> ByteSize {
        // TODO: Cache this
        ByteSize::b(block_as_ssz_data(self).ssz_bytes_len() as u64)
    }

    /// Returns the size of the inner execution payload in bytes when encoded using SSZ. For a V1
    /// payload this leaves out the version byte and the Arc fields.
    pub fn payload_size(&self) -> ByteSize {
        ByteSize::b(self.execution_payload.payload_inner().ssz_bytes_len() as u64)
    }

    /// Builds the [`ProposedValue`] voted on for this block, using `validity` for
    /// the vote instead of the block's persisted [`Self::validity`].
    ///
    /// The value id is always the self-reported (wire) hash peers vote on; only
    /// the vote validity is overridden, so a caller can prevote nil on a block it
    /// still stores with a different (execution-only) validity.
    pub fn to_proposed_value_with_validity(&self, validity: Validity) -> ProposedValue<ArcContext> {
        ProposedValue {
            height: self.height,
            round: self.round,
            proposer: self.proposer,
            valid_round: self.valid_round,
            value: Value::new(self.self_reported_block_hash()),
            validity,
        }
    }
}

// The value id is the self-reported (wire) hash that peers vote on.
impl From<&ConsensusBlock> for ProposedValue<ArcContext> {
    fn from(block: &ConsensusBlock) -> Self {
        block.to_proposed_value_with_validity(block.validity)
    }
}

impl From<&ConsensusBlock> for LocallyProposedValue<ArcContext> {
    fn from(block: &ConsensusBlock) -> Self {
        LocallyProposedValue {
            height: block.height,
            round: block.round,
            value: Value::new(block.self_reported_block_hash()),
        }
    }
}

/// Converts a ConsensusBlock into a tuple suitable for SSZ encoding.
///
/// The payload slot leads with the payload's own version byte, whatever the variant.
pub fn block_as_ssz_data(block: &ConsensusBlock) -> SszBlock<&'_ ArcPayload> {
    (
        block.height.as_u64(),
        block.round.as_u32(),
        block.valid_round.as_u32(),
        block.proposer.to_alloy_address(),
        block.validity.is_valid(),
        &block.execution_payload,
        block.signature.map(SszSignature),
    )
}

/// Decided block, ie. an execution payload together with its commit certificate.
/// A decided block is a block for which consensus has been reached and therefore
/// it can't be removed from the chain.
#[derive(Clone, Debug)]
pub struct DecidedBlock {
    pub execution_payload: ArcPayload,
    pub certificate: CommitCertificate<ArcContext>,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error(
    "block hash mismatch: the execution payload reports {payload}, \
     the commit certificate reports {certificate}"
)]
pub struct BlockHashMismatch {
    payload: BlockHash,
    certificate: BlockHash,
}

impl DecidedBlock {
    /// Creates a new decided block from an execution payload and a commit certificate.
    /// The block hash in the execution payload must match the hash in the commit certificate.
    pub fn new(
        execution_payload: ArcPayload,
        certificate: CommitCertificate<ArcContext>,
    ) -> Result<Self, BlockHashMismatch> {
        let payload = execution_payload.block_hash();
        let certificate_block_hash = certificate.value_id.block_hash();

        if payload != certificate_block_hash {
            return Err(BlockHashMismatch {
                payload,
                certificate: certificate_block_hash,
            });
        }

        Ok(Self {
            execution_payload,
            certificate,
        })
    }

    /// Returns the height at which the block was decided.
    pub fn height(&self) -> Height {
        self.certificate.height
    }
}

#[cfg(test)]
mod tests {
    use alloy_rpc_types_engine::ExecutionPayloadV3;
    use arc_shared::assertions::{assert_err, assert_ok};
    use rstest::rstest;

    use super::*;
    use crate::header::ArcHeaderFieldsV1;
    use crate::payload::{ArcPayloadV1, EncryptedApsStateRoot};
    use crate::{Block, B256};

    fn block_with_self_reported_hash(self_reported: BlockHash) -> ConsensusBlock {
        let inner: Block = Block::default();
        let mut payload = ExecutionPayloadV3::from_block_unchecked(self_reported, &inner);
        payload.payload_inner.payload_inner.block_hash = self_reported;

        ConsensusBlock {
            height: Height::new(1),
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(payload),
            signature: None,
        }
    }

    #[test]
    fn canonical_block_hash_is_independent_of_self_reported_hash() {
        let canonical = block_with_self_reported_hash(B256::ZERO)
            .canonical_block_hash()
            .expect("recompute canonical hash");

        // The canonical hash is derived from the payload contents, so it is the
        // same regardless of which value the payload claims as its block hash.
        let other = block_with_self_reported_hash(B256::repeat_byte(0xAB))
            .canonical_block_hash()
            .expect("recompute canonical hash");

        assert_eq!(canonical, other);
    }

    #[test]
    fn self_reported_hash_is_canonical_only_when_it_matches_contents() {
        let canonical = block_with_self_reported_hash(B256::ZERO)
            .canonical_block_hash()
            .expect("recompute canonical hash");

        let matching = block_with_self_reported_hash(canonical);
        assert_eq!(matching.self_reported_block_hash(), canonical);
        assert!(matching.self_reported_hash_is_canonical());

        let mismatched = block_with_self_reported_hash(B256::repeat_byte(0x99));
        assert!(!mismatched.self_reported_hash_is_canonical());
        assert_eq!(
            mismatched.canonical_block_hash().expect("recompute"),
            canonical
        );
    }

    #[test]
    fn may_be_stored_as_undecided_rejects_only_invalid_non_canonical_blocks() {
        let canonical = block_with_self_reported_hash(B256::ZERO)
            .canonical_block_hash()
            .expect("recompute canonical hash");

        let mut valid_non_canonical = block_with_self_reported_hash(B256::repeat_byte(0x99));
        valid_non_canonical.validity = Validity::Valid;
        assert!(valid_non_canonical.may_be_stored_as_undecided());

        let mut invalid_canonical = block_with_self_reported_hash(canonical);
        invalid_canonical.validity = Validity::Invalid;
        assert!(invalid_canonical.may_be_stored_as_undecided());

        let mut invalid_non_canonical = block_with_self_reported_hash(B256::repeat_byte(0x99));
        invalid_non_canonical.validity = Validity::Invalid;
        assert!(!invalid_non_canonical.may_be_stored_as_undecided());
    }

    /// An execution payload with every fixed field nonzero and distinct, and both
    /// variable-length regions populated.
    fn populated_inner_payload() -> ExecutionPayloadV3 {
        let mut payload =
            ExecutionPayloadV3::from_block_unchecked(B256::repeat_byte(0x7c), &Block::default());

        payload.blob_gas_used = 131_072;
        payload.excess_blob_gas = 262_144;
        payload.payload_inner.withdrawals = vec![alloy_eips::eip4895::Withdrawal {
            index: 3,
            validator_index: 7,
            address: alloy_primitives::Address::repeat_byte(0x5a),
            amount: 11,
        }];

        let v1 = &mut payload.payload_inner.payload_inner;
        v1.parent_hash = B256::repeat_byte(0x11);
        v1.fee_recipient = alloy_primitives::Address::repeat_byte(0x22);
        v1.state_root = B256::repeat_byte(0x33);
        v1.receipts_root = B256::repeat_byte(0x44);
        v1.logs_bloom = alloy_primitives::Bloom::repeat_byte(0x55);
        v1.prev_randao = B256::repeat_byte(0x66);
        v1.base_fee_per_gas = alloy_primitives::U256::from(7_000_000_000u64);
        v1.block_number = 99;
        v1.gas_limit = 30_000_000;
        v1.gas_used = 21_000;
        v1.timestamp = 1_700_000_123;
        v1.block_hash = B256::repeat_byte(0x7c);
        v1.extra_data = alloy_primitives::Bytes::from_static(b"arc-node-extra");
        v1.transactions = vec![
            alloy_primitives::Bytes::from_static(&[0x02, 0x01, 0x02, 0x03]),
            alloy_primitives::Bytes::from_static(&[0x02, 0x0a, 0x0b, 0x0c, 0x0d]),
        ];

        payload
    }

    fn certificate_for(block_hash: BlockHash) -> CommitCertificate<ArcContext> {
        CommitCertificate::new(
            Height::new(1),
            Round::new(0),
            Value::new(block_hash).id(),
            vec![],
        )
    }

    #[test]
    fn to_proposed_value_with_validity_overrides_only_the_vote_validity() {
        let mut block = block_with_self_reported_hash(B256::repeat_byte(0x7));
        block.validity = Validity::Valid;

        let voted = block.to_proposed_value_with_validity(Validity::Invalid);

        // The vote validity is overridden, while the block's persisted validity
        // is untouched and the value id + metadata still match the block.
        assert_eq!(voted.validity, Validity::Invalid);
        assert_eq!(block.validity, Validity::Valid);
        assert_eq!(voted.value, Value::new(block.self_reported_block_hash()));
        assert_eq!(voted.height, block.height);
        assert_eq!(voted.round, block.round);
        assert_eq!(voted.proposer, block.proposer);
        assert_eq!(voted.valid_round, block.valid_round);

        // The `From` impl keeps deriving the vote validity from the block.
        assert_eq!(ProposedValue::from(&block).validity, Validity::Valid);
    }

    #[test]
    fn decided_block_is_constructible_when_payload_and_certificate_agree() {
        let payload = ArcPayload::Legacy(populated_inner_payload());
        let certificate = certificate_for(payload.block_hash());

        let decided = assert_ok!(DecidedBlock::new(payload.clone(), certificate));
        assert_eq!(decided.execution_payload, payload);
        assert_eq!(decided.height(), Height::new(1));
    }

    #[test]
    fn decided_block_reports_a_hash_mismatch_instead_of_panicking() {
        let payload = ArcPayload::Legacy(populated_inner_payload());
        let disagreeing = BlockHash::repeat_byte(0x99);
        assert_ne!(payload.block_hash(), disagreeing);

        let error = assert_err!(DecidedBlock::new(
            payload.clone(),
            certificate_for(disagreeing)
        ));

        assert_eq!(error.payload, payload.block_hash());
        assert_eq!(error.certificate, disagreeing);
    }

    /// Both variable-length regions empty, so every offset points at the end of the fixed
    /// section.
    fn empty_inner_payload() -> ExecutionPayloadV3 {
        ExecutionPayloadV3::from_block_unchecked(B256::ZERO, &Block::default())
    }

    /// The golden catches a field swap only while no two same-typed fields hold the same
    /// bytes.
    #[test]
    fn populated_inner_payload_leaves_no_field_zero_or_duplicated() {
        let payload = populated_inner_payload();
        let v1 = &payload.payload_inner.payload_inner;

        let hashes = [
            v1.parent_hash,
            v1.state_root,
            v1.receipts_root,
            v1.prev_randao,
            v1.block_hash,
        ];
        assert!(hashes.iter().all(|h| !h.is_zero()), "a hash field is zero");
        assert_eq!(
            hashes
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            hashes.len(),
            "two hash fields share a value, so a swap between them is invisible"
        );

        let numbers = [
            v1.block_number,
            v1.gas_limit,
            v1.gas_used,
            v1.timestamp,
            payload.blob_gas_used,
            payload.excess_blob_gas,
        ];
        assert!(numbers.iter().all(|n| *n != 0), "a u64 field is zero");
        assert_eq!(
            numbers
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            numbers.len(),
            "two u64 fields share a value, so a swap between them is invisible"
        );

        assert!(!v1.fee_recipient.is_zero());
        assert!(!v1.logs_bloom.is_zero());
        assert!(!v1.base_fee_per_gas.is_zero());
        assert!(!v1.extra_data.is_empty());
        assert!(!v1.transactions.is_empty());
        assert!(!payload.payload_inner.withdrawals.is_empty());
    }

    fn block_holding(inner: ExecutionPayloadV3, signature: Option<Signature>) -> ConsensusBlock {
        ConsensusBlock {
            height: Height::new(7),
            round: Round::new(2),
            valid_round: Round::new(1),
            proposer: Address::new([0x3c; 20]),
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(inner),
            signature,
        }
    }

    fn v1_block_holding(inner: ExecutionPayloadV3) -> ConsensusBlock {
        let payload = ArcPayloadV1::new(
            inner,
            ArcHeaderFieldsV1 {
                height: 7,
                fork_id: 5,
                timestamp_nanos: 1_700_000_123_000_000_000,
                proposer: Address::new([0x3c; 20]),
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::repeat_byte(0x99),
            },
        );

        ConsensusBlock {
            execution_payload: ArcPayload::V1(payload),
            ..block_holding(empty_inner_payload(), None)
        }
    }

    /// A `None` signature collapses the last slot from 65 bytes to a lone union selector.
    /// The empty and populated payloads exercise different offset arithmetic.
    #[rstest]
    #[case::legacy_populated_signed(block_holding(
        populated_inner_payload(),
        Some(Signature::from_bytes([0xa5; 64]))
    ))]
    #[case::legacy_populated_unsigned(block_holding(populated_inner_payload(), None))]
    #[case::legacy_empty_signed(block_holding(
        empty_inner_payload(),
        Some(Signature::from_bytes([0xa5; 64]))
    ))]
    #[case::legacy_empty_unsigned(block_holding(empty_inner_payload(), None))]
    #[case::v1(v1_block_holding(populated_inner_payload()))]
    fn consensus_block_ssz_round_trips_through_the_versioned_slot(#[case] block: ConsensusBlock) {
        use ssz::Decode as _;

        let encoded = block_as_ssz_data(&block).as_ssz_bytes();

        let (_, _, _, _, _, payload, _) =
            assert_ok!(SszBlock::<ArcPayload>::from_ssz_bytes(&encoded));
        assert_eq!(payload, block.execution_payload);
        assert_eq!(block.size_bytes(), ByteSize::b(encoded.len() as u64));
    }

    #[test]
    fn consensus_block_ssz_is_stable() {
        let inner = populated_inner_payload();
        let block = block_holding(inner, Some(Signature::from_bytes([0xa5; 64])));
        let encoded = block_as_ssz_data(&block).as_ssz_bytes();

        goldie::assert_json!(serde_json::json!({
            "block_ssz": alloy_primitives::hex::encode(&encoded),
            "size_bytes": block.size_bytes().as_u64(),
            "payload_size": block.payload_size().as_u64(),
        }));
    }
}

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
use malachitebft_proto::Protobuf;
use prost::Message;
use ssz::Encode;
use std::time::UNIX_EPOCH;

use arc_consensus_types::block::{block_as_ssz_data, ConsensusBlock};
use arc_consensus_types::codec::proto as proto_funcs;
use arc_consensus_types::evidence::StoredMisbehaviorEvidence;
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::proposal_monitor::ProposalMonitor;
use arc_consensus_types::{proto, ProposalParts, StoredCommitCertificate};

use crate::invalid_payloads::StoredInvalidPayloads;
use crate::versions::{
    CommitCertificateVersion, ConsensusBlockVersion, ExecutionPayloadVersion,
    InvalidPayloadsVersion, MisbehaviorEvidenceVersion, ProposalMonitorDataVersion,
    ProposalPartsVersion,
};

// Every encode_* function writes a 1-byte row version tag.
// `1 + len` cannot overflow: a valid allocation is at most isize::MAX bytes.

pub fn encode_proposal_parts(parts: &ProposalParts) -> Result<Vec<u8>, malachitebft_proto::Error> {
    let proto = proto_funcs::encode_proposal_parts(parts)?;
    let proto_bytes = proto.encode_to_vec();
    // version byte + encoded protobuf
    #[allow(clippy::arithmetic_side_effects)]
    let mut bytes = Vec::with_capacity(1 + proto_bytes.len());
    bytes.push(ProposalPartsVersion::V1 as u8);
    bytes.extend_from_slice(&proto_bytes);
    Ok(bytes)
}

/// Encodes a commit certificate into its byte representation
pub fn encode_certificate(
    certificate: &StoredCommitCertificate,
) -> Result<Vec<u8>, malachitebft_proto::Error> {
    let proto = proto_funcs::encode_store_commit_certificate(certificate)?;
    let proto_bytes = proto.encode_to_vec();
    // version byte + encoded protobuf
    #[allow(clippy::arithmetic_side_effects)]
    let mut bytes = Vec::with_capacity(1 + proto_bytes.len());
    bytes.push(CommitCertificateVersion::V1 as u8);
    bytes.extend_from_slice(&proto_bytes);
    Ok(bytes)
}

/// Encodes a decided payload into its row.
pub fn encode_decided_payload(payload: &ArcPayload) -> Vec<u8> {
    #[allow(clippy::arithmetic_side_effects)]
    let mut bytes = Vec::with_capacity(1 + payload.ssz_bytes_len());
    bytes.push(ExecutionPayloadVersion::V4 as u8);
    payload.ssz_append(&mut bytes);
    bytes
}

/// Encodes a block into its byte representation.
pub fn encode_block(block: &ConsensusBlock) -> Bytes {
    let data = block_as_ssz_data(block);

    #[allow(clippy::arithmetic_side_effects)]
    let mut bytes = Vec::with_capacity(1 + data.ssz_bytes_len());
    bytes.push(ConsensusBlockVersion::V2 as u8);
    data.ssz_append(&mut bytes);
    Bytes::from(bytes)
}

/// Encodes proposal monitor data into its byte representation.
pub fn encode_proposal_monitor_data(
    data: &ProposalMonitor,
) -> Result<Vec<u8>, malachitebft_proto::Error> {
    // SystemTime is converted to milliseconds since UNIX_EPOCH.
    // u64 millis covers ~584 million years from epoch — truncation is unreachable.
    let start_time_ms = {
        let duration = data
            .start_time
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        #[allow(clippy::cast_possible_truncation)]
        let ms = duration.as_millis() as u64;
        ms
    };

    let receive_time_ms = data
        .proposal_receive_time
        .map(|t| {
            let duration = t.duration_since(UNIX_EPOCH).unwrap_or_default();
            #[allow(clippy::cast_possible_truncation)]
            let ms = duration.as_millis() as u64;
            ms
        })
        .unwrap_or(0);

    // Convert Option<ValueId> to bytes (empty = not present)
    let value_id_bytes = data
        .value_id
        .map(|v| Bytes::from(v.block_hash().to_vec()))
        .unwrap_or_default();

    let successful_state = data.successful.as_u32();

    let proto_data = proto::ProtoProposalMonitorData {
        height: data.height.as_u64(),
        proposer: Some(data.proposer.to_proto()?),
        start_time_ms,
        receive_time_ms,
        value_id: value_id_bytes,
        successful_state,
        synced: data.synced,
    };

    let proto_bytes = proto_data.encode_to_vec();
    // version byte + encoded protobuf
    #[allow(clippy::arithmetic_side_effects)]
    let mut bytes = Vec::with_capacity(1 + proto_bytes.len());
    bytes.push(ProposalMonitorDataVersion::V1 as u8);
    bytes.extend_from_slice(&proto_bytes);
    Ok(bytes)
}

/// Encodes misbehavior evidence into its byte representation.
pub fn encode_misbehavior_evidence(
    evidence: &StoredMisbehaviorEvidence,
) -> Result<Vec<u8>, malachitebft_proto::Error> {
    let validators = evidence
        .validators
        .iter()
        .map(|v| {
            let double_votes = v
                .double_votes
                .iter()
                .map(|dv| {
                    Ok(proto::ProtoDoubleVote {
                        first: Some(proto_funcs::encode_vote(&dv.first)?),
                        second: Some(proto_funcs::encode_vote(&dv.second)?),
                    })
                })
                .collect::<Result<Vec<_>, malachitebft_proto::Error>>()?;

            let double_proposals = v
                .double_proposals
                .iter()
                .map(|dp| {
                    Ok(proto::ProtoDoubleProposal {
                        first: Some(proto_funcs::encode_signed_proposal(&dp.first)?),
                        second: Some(proto_funcs::encode_signed_proposal(&dp.second)?),
                    })
                })
                .collect::<Result<Vec<_>, malachitebft_proto::Error>>()?;

            Ok(proto::ProtoValidatorEvidence {
                address: Some(v.address.to_proto()?),
                double_votes,
                double_proposals,
                public_key: v.public_key.map(|pk| pk.as_bytes().to_vec().into()),
            })
        })
        .collect::<Result<Vec<_>, malachitebft_proto::Error>>()?;

    let proto_evidence = proto::ProtoMisbehaviorEvidence {
        height: evidence.height.as_u64(),
        validators,
    };

    let proto_bytes = proto_evidence.encode_to_vec();
    // version byte + encoded protobuf
    #[allow(clippy::arithmetic_side_effects)]
    let mut bytes = Vec::with_capacity(1 + proto_bytes.len());
    bytes.push(MisbehaviorEvidenceVersion::V2 as u8);
    bytes.extend_from_slice(&proto_bytes);
    Ok(bytes)
}

/// Encodes invalid payloads into their byte representation.
///
/// Always writes a V2 row: the nested payload field leads with its own payload version byte, so a
/// Legacy payload is written as `ArcPayloadVersion::Legacy || ssz`.
pub fn encode_invalid_payloads(
    stored: &StoredInvalidPayloads,
) -> Result<Vec<u8>, malachitebft_proto::Error> {
    let proto_payloads = proto::ProtoInvalidPayloads {
        height: stored.height.as_u64(),
        payloads: invalid_payload_entries(stored)?,
    };

    let proto_bytes = proto_payloads.encode_to_vec();
    // version byte + encoded protobuf
    #[allow(clippy::arithmetic_side_effects)]
    let mut bytes = Vec::with_capacity(1 + proto_bytes.len());
    bytes.push(InvalidPayloadsVersion::V2 as u8);
    bytes.extend_from_slice(&proto_bytes);
    Ok(bytes)
}

/// The entries of an invalid-payloads row, each nested payload field written version-first.
fn invalid_payload_entries(
    stored: &StoredInvalidPayloads,
) -> Result<Vec<proto::ProtoInvalidPayload>, malachitebft_proto::Error> {
    stored
        .payloads
        .iter()
        .map(|p| {
            Ok(proto::ProtoInvalidPayload {
                height: p.height.as_u64(),
                round: p.round.as_u32().ok_or_else(|| {
                    malachitebft_proto::Error::Other(format!(
                        "stored invalid payload {p} is missing the round",
                    ))
                })?,
                proposer_address: Some(p.proposer_address.to_proto()?),
                payload: p.payload.as_ref().map(|pl| Bytes::from(pl.as_ssz_bytes())),
                reason: p.reason.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder;
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use arbitrary::Unstructured;
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::payload::{ArcPayloadV1, ArcPayloadVersion, EncryptedApsStateRoot};
    use arc_consensus_types::ssz::SszBlock;
    use arc_consensus_types::{
        signing::Signature, Address, Height, ProposalData, ProposalFin, ProposalInit, ProposalPart,
        ValueId, B256,
    };
    use arc_consensus_types::{ArcContext, CommitCertificate, CommitCertificateType};
    use arc_shared::assertions::{assert_ok, assert_some};
    use malachitebft_app_channel::app::types::core::{CommitSignature, Round, Validity};
    use rstest::rstest;

    fn create_test_execution_payload() -> ExecutionPayloadV3 {
        // Use arbitrary to generate a valid ExecutionPayloadV3
        Unstructured::new(&[0xab; 1024])
            .arbitrary::<ExecutionPayloadV3>()
            .unwrap()
    }

    fn create_test_legacy_payload() -> ArcPayload {
        ArcPayload::Legacy(create_test_execution_payload())
    }

    /// A payload with fixed contents, for the goldens below.
    ///
    /// Not [`create_test_execution_payload`], whose contents come from `arbitrary` and so
    /// can move when that crate does. A golden must only move when the schema moves.
    fn golden_execution_payload() -> ExecutionPayloadV3 {
        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::repeat_byte(0x11),
                    fee_recipient: alloy_primitives::Address::repeat_byte(0x22),
                    state_root: B256::repeat_byte(0x33),
                    receipts_root: B256::repeat_byte(0x44),
                    logs_bloom: alloy_primitives::Bloom::repeat_byte(0x55),
                    prev_randao: B256::repeat_byte(0x66),
                    block_number: 99,
                    gas_limit: 30_000_000,
                    gas_used: 21_000,
                    timestamp: 1_700_000_123,
                    extra_data: alloy_primitives::Bytes::from_static(b"arc-node-extra"),
                    base_fee_per_gas: alloy_primitives::U256::from(7_000_000_000u64),
                    block_hash: B256::repeat_byte(0x7c),
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 131_072,
            excess_blob_gas: 262_144,
        }
    }

    /// The V1 counterpart of [`golden_execution_payload`], fixed contents included.
    fn golden_v1_payload() -> ArcPayload {
        ArcPayload::V1(ArcPayloadV1::new(
            golden_execution_payload(),
            ArcHeaderFieldsV1 {
                height: 99,
                fork_id: 5,
                timestamp_nanos: 1_700_000_123_000_000_000,
                proposer: Address::new([0x88; 20]),
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::repeat_byte(0x99),
            },
        ))
    }

    /// A V1 payload, whose SSZ names its own version.
    fn create_test_v1_payload() -> ArcPayload {
        ArcPayload::V1(ArcPayloadV1::new(
            create_test_execution_payload(),
            ArcHeaderFieldsV1 {
                height: 1,
                fork_id: 0,
                timestamp_nanos: 0,
                proposer: Address::new([0u8; 20]),
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::ZERO,
            },
        ))
    }

    fn create_test_proposal_parts() -> ProposalParts {
        let signature = Signature::from_bytes([0u8; 64]);

        let parts = vec![
            ProposalPart::Init(ProposalInit::new(
                Height::new(1),
                Round::new(0),
                Round::Nil,
                Address::new([0u8; 20]),
            )),
            ProposalPart::Data(ProposalData::new(Bytes::from_static(b"test data"))),
            ProposalPart::Fin(ProposalFin::new(signature)),
        ];

        ProposalParts::new(parts).unwrap()
    }

    fn create_test_commit_certificate() -> CommitCertificate<ArcContext> {
        let signature = Signature::from_bytes([0u8; 64]);
        let address = Address::new([0u8; 20]);
        let commit_sig = CommitSignature::new(address, signature);

        // Get a valid block hash from a test payload
        let payload = create_test_execution_payload();
        let block_hash = payload.payload_inner.payload_inner.block_hash;

        CommitCertificate {
            height: Height::new(1),
            round: Round::new(0),
            value_id: ValueId::new(block_hash),
            commit_signatures: vec![commit_sig],
        }
    }

    fn create_test_consensus_block() -> ConsensusBlock {
        let signature = Signature::from_bytes([0u8; 64]);

        ConsensusBlock {
            height: Height::new(1),
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            validity: Validity::Valid,
            execution_payload: create_test_legacy_payload(),
            signature: Some(signature),
        }
    }

    #[rstest]
    #[case::legacy(create_test_legacy_payload())]
    #[case::v1(create_test_v1_payload())]
    fn execution_payload_row_round_trips_both_variants(#[case] payload: ArcPayload) {
        let encoded = encode_decided_payload(&payload);

        assert_eq!(encoded[0], ExecutionPayloadVersion::V4 as u8);

        let decoded = assert_ok!(decoder::decode_decided_payload(&encoded));
        assert_eq!(decoded, payload);
    }

    #[test]
    fn legacy_execution_payload_row_is_row_tag_then_payload_version() {
        let payload = create_test_legacy_payload();
        let encoded = encode_decided_payload(&payload);

        assert_eq!(&encoded[..2], [0x04, 0x00]);
        assert_eq!(&encoded[2..], payload.payload_inner().as_ssz_bytes());
    }

    #[test]
    fn v1_execution_payload_row_is_row_tag_then_payload_version() {
        let payload = create_test_v1_payload();
        let encoded = encode_decided_payload(&payload);

        assert_eq!(&encoded[..2], [0x04, 0x01]);
        assert_eq!(&encoded[1..], payload.as_ssz_bytes());
    }

    /// The decided-payload row as it lands on disk: a version byte, then the payload SSZ.
    ///
    /// Reading the version byte off the enum instead would let a change to the discriminant
    /// pass while every stored row became unreadable. A failure here means the on-disk
    /// schema moved; regenerate only after deciding that is intended.
    #[test]
    fn encoded_execution_payload_row_is_stable() {
        let encoded = encode_decided_payload(&ArcPayload::Legacy(golden_execution_payload()));

        goldie::assert_json!(serde_json::json!({
            "version_byte": encoded[0],
            "row": alloy_primitives::hex::encode(&encoded),
        }));
    }

    /// Same contract as [`encoded_execution_payload_row_is_stable`], for a V1 payload.
    #[test]
    fn encoded_v1_execution_payload_row_is_stable() {
        let encoded = encode_decided_payload(&golden_v1_payload());

        goldie::assert_json!(serde_json::json!({
            "version_byte": encoded[0],
            "row": alloy_primitives::hex::encode(&encoded),
        }));
    }

    #[test]
    fn test_encode_proposal_parts() {
        let parts = create_test_proposal_parts();
        let encoded = encode_proposal_parts(&parts).expect("should encode");

        // Check that version byte is correct
        assert_eq!(encoded[0], ProposalPartsVersion::V1 as u8);

        // Check that decoding works without error
        let decoded = decoder::decode_proposal_parts(&encoded).expect("should decode");
        assert_eq!(decoded, parts);
    }

    #[test]
    fn test_encode_certificate() {
        let cert = create_test_commit_certificate();

        for tpe in [
            CommitCertificateType::Unknown,
            CommitCertificateType::Minimal,
            CommitCertificateType::Extended,
        ] {
            let stored = StoredCommitCertificate {
                certificate: cert.clone(),
                certificate_type: tpe,
                proposer: Some(Address::new([0u8; 20])),
            };
            let encoded = encode_certificate(&stored).expect("should encode");

            // Check that version byte is correct
            assert_eq!(encoded[0], CommitCertificateVersion::V1 as u8);

            // Check that decoding works without error
            let decoded = decoder::decode_certificate(&encoded).expect("should decode");

            assert_eq!(decoded, stored);
        }
    }

    /// Every table writes a Legacy payload version-first: its `0x00` byte, then the bare
    /// [`ExecutionPayloadV3`] SSZ.
    #[test]
    fn legacy_rows_lead_their_payload_with_its_version_byte() {
        use ssz::Decode as _;

        let inner = create_test_execution_payload();
        let payload = ArcPayload::Legacy(inner.clone());

        let decided_row = encode_decided_payload(&payload);
        assert_eq!(decided_row[0], ExecutionPayloadVersion::V4 as u8);
        assert_eq!(decided_row[1], ArcPayloadVersion::Legacy.as_byte());
        assert_eq!(
            assert_ok!(ExecutionPayloadV3::from_ssz_bytes(&decided_row[2..])),
            inner
        );

        let block = ConsensusBlock {
            execution_payload: payload.clone(),
            ..create_test_consensus_block()
        };
        let undecided_row = encode_block(&block);
        assert_eq!(undecided_row[0], ConsensusBlockVersion::V2 as u8);
        let (_, _, _, _, _, slot, _) =
            assert_ok!(SszBlock::<ArcPayload>::from_ssz_bytes(&undecided_row[1..]));
        assert_eq!(slot, payload);

        let invalid_payloads_row =
            assert_ok!(encode_invalid_payloads(&invalid_payloads_holding(payload)));
        assert_eq!(invalid_payloads_row[0], InvalidPayloadsVersion::V2 as u8);
        let nested = nested_payload_field(&invalid_payloads_row, 0);
        assert_eq!(nested[0], ArcPayloadVersion::Legacy.as_byte());
        assert_eq!(
            assert_ok!(ExecutionPayloadV3::from_ssz_bytes(&nested[1..])),
            inner
        );
    }

    #[rstest]
    #[case::legacy(create_test_legacy_payload())]
    #[case::v1(create_test_v1_payload())]
    fn block_row_round_trips_both_variants(#[case] payload: ArcPayload) {
        let block = ConsensusBlock {
            execution_payload: payload,
            ..create_test_consensus_block()
        };
        let encoded = encode_block(&block);

        assert_eq!(encoded[0], ConsensusBlockVersion::V2 as u8);

        let decoded = assert_ok!(decoder::decode_block(&encoded));
        assert_eq!(decoded, block);
    }

    /// The undecided-block row as it lands on disk. Same contract as
    /// [`encoded_execution_payload_row_is_stable`], for the other table.
    #[test]
    fn encoded_block_row_is_stable() {
        let block = ConsensusBlock {
            execution_payload: ArcPayload::Legacy(golden_execution_payload()),
            ..create_test_consensus_block()
        };
        let encoded = encode_block(&block);

        goldie::assert_json!(serde_json::json!({
            "version_byte": encoded[0],
            "row": alloy_primitives::hex::encode(&encoded),
        }));
    }

    /// Same contract as [`encoded_block_row_is_stable`], for a V1 payload slot.
    #[test]
    fn encoded_v1_block_row_is_stable() {
        let block = ConsensusBlock {
            execution_payload: golden_v1_payload(),
            ..create_test_consensus_block()
        };
        let encoded = encode_block(&block);

        goldie::assert_json!(serde_json::json!({
            "version_byte": encoded[0],
            "row": alloy_primitives::hex::encode(&encoded),
        }));
    }

    /// The nested payload field of the entry at `index`, which the protobuf carries as opaque
    /// bytes.
    fn nested_payload_field(row: &[u8], index: usize) -> Vec<u8> {
        let proto = assert_ok!(proto::ProtoInvalidPayloads::decode(&row[1..]));
        assert_some!(proto.payloads[index].payload.clone()).to_vec()
    }

    #[test]
    fn legacy_invalid_payloads_row_nests_a_version_first_payload() {
        let payload = create_test_legacy_payload();
        let stored = invalid_payloads_holding(payload.clone());
        let encoded = assert_ok!(encode_invalid_payloads(&stored));

        assert_eq!(encoded[0], InvalidPayloadsVersion::V2 as u8);
        assert_eq!(nested_payload_field(&encoded, 0), payload.as_ssz_bytes());

        let decoded = assert_ok!(decoder::decode_invalid_payloads(&encoded));
        assert_eq!(decoded, stored);
    }

    #[test]
    fn v1_invalid_payloads_row_nests_a_version_first_payload() {
        let payload = create_test_v1_payload();
        let stored = invalid_payloads_holding(payload.clone());
        let encoded = assert_ok!(encode_invalid_payloads(&stored));

        assert_eq!(encoded[0], InvalidPayloadsVersion::V2 as u8);
        assert_eq!(nested_payload_field(&encoded, 0), payload.as_ssz_bytes());

        let decoded = assert_ok!(decoder::decode_invalid_payloads(&encoded));
        assert_eq!(decoded, stored);
    }

    #[test]
    fn mixed_invalid_payloads_row_frames_every_entry_version_first() {
        let legacy = create_test_legacy_payload();
        let mut stored = invalid_payloads_holding(legacy.clone());
        let mut v1_entry = stored.payloads[0].clone();
        v1_entry.payload = Some(create_test_v1_payload());
        stored.payloads.push(v1_entry);

        let encoded = assert_ok!(encode_invalid_payloads(&stored));

        assert_eq!(encoded[0], InvalidPayloadsVersion::V2 as u8);
        assert_eq!(nested_payload_field(&encoded, 0), legacy.as_ssz_bytes());

        let decoded = assert_ok!(decoder::decode_invalid_payloads(&encoded));
        assert_eq!(decoded, stored);
    }

    fn invalid_payloads_holding(payload: ArcPayload) -> StoredInvalidPayloads {
        use crate::invalid_payloads::InvalidPayload;

        StoredInvalidPayloads {
            height: Height::new(5),
            payloads: vec![InvalidPayload {
                height: Height::new(5),
                round: Round::new(0),
                proposer_address: Address::new([1u8; 20]),
                payload: Some(payload),
                reason: "bad block".to_string(),
            }],
        }
    }

    /// The invalid-payloads row as it lands on disk. Same contract as
    /// [`encoded_execution_payload_row_is_stable`].
    #[test]
    fn encoded_invalid_payloads_row_is_stable() {
        let stored = invalid_payloads_holding(ArcPayload::Legacy(golden_execution_payload()));
        let encoded = assert_ok!(encode_invalid_payloads(&stored));

        goldie::assert_json!(serde_json::json!({
            "version_byte": encoded[0],
            "row": alloy_primitives::hex::encode(&encoded),
        }));
    }

    #[test]
    fn test_encode_invalid_payloads_without_payload() {
        use crate::invalid_payloads::InvalidPayload;

        let stored = StoredInvalidPayloads {
            height: Height::new(7),
            payloads: vec![InvalidPayload {
                height: Height::new(7),
                round: Round::new(1),
                proposer_address: Address::new([2u8; 20]),
                payload: None,
                reason: "engine error".to_string(),
            }],
        };

        let encoded = assert_ok!(encode_invalid_payloads(&stored));
        assert_eq!(encoded[0], InvalidPayloadsVersion::V2 as u8);

        let decoded = assert_ok!(decoder::decode_invalid_payloads(&encoded));
        assert_eq!(decoded, stored);
    }

    #[test]
    fn test_encode_invalid_payloads_empty() {
        let stored = StoredInvalidPayloads {
            height: Height::new(1),
            payloads: vec![],
        };

        let encoded = assert_ok!(encode_invalid_payloads(&stored));
        assert_eq!(encoded[0], InvalidPayloadsVersion::V2 as u8);

        let decoded = assert_ok!(decoder::decode_invalid_payloads(&encoded));
        assert_eq!(decoded, stored);
    }
}

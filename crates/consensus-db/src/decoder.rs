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

use alloy_rpc_types_engine::ExecutionPayloadV3;
use prost::Message;
use ssz::Decode;
use std::time::{Duration, UNIX_EPOCH};

use arc_consensus_types::block::ConsensusBlock;
use arc_consensus_types::codec::proto as proto_funcs;
use arc_consensus_types::evidence::{
    DoubleProposal, DoubleVote, StoredMisbehaviorEvidence, ValidatorEvidence,
};
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::proposal_monitor::ProposalMonitor;
use arc_consensus_types::signing::PublicKey;
use arc_consensus_types::ssz::SszBlock;
use arc_consensus_types::{
    proto, Address, Height, ProposalParts, StoredCommitCertificate, ValueId,
};
use malachitebft_app_channel::app::types::core::{Round, Validity};
use malachitebft_proto::Protobuf;
use tracing::debug;

use crate::invalid_payloads::{InvalidPayload, StoredInvalidPayloads};
use crate::versions::{
    CommitCertificateVersion, ConsensusBlockVersion, ExecutionPayloadVersion,
    InvalidPayloadsVersion, MisbehaviorEvidenceVersion, ProposalMonitorDataVersion,
    ProposalPartsVersion,
};

/// Error while decoding a value from the database.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// The version of the data is not supported.
    #[error(
        "Unsupported version: {0}; please upgrade the database by running `malachite-app upgrade`"
    )]
    UnsupportedVersion(u8),

    /// The data is empty.
    #[error("Empty version")]
    EmptyVersion,

    /// The SSZ decoding error.
    #[error("SSZ decoding error: `{0:?}`")]
    Ssz(ssz::DecodeError),

    /// The Protobuf decoding error.
    #[error("Protobuf decoding error: `{0:?}`")]
    Protobuf(prost::DecodeError),

    /// The Protobuf error (local types).
    #[error("Protobuf error: `{0:?}`")]
    Proto(malachitebft_proto::Error),
}

impl From<ssz::DecodeError> for DecodeError {
    fn from(err: ssz::DecodeError) -> Self {
        DecodeError::Ssz(err)
    }
}

impl From<prost::DecodeError> for DecodeError {
    fn from(err: prost::DecodeError) -> Self {
        DecodeError::Protobuf(err)
    }
}

/// The version tag `bytes` leads with.
///
/// Each table numbers its own tag, so the caller names the enum; all of them convert from
/// the byte and hand back the byte they reject.
fn leading_version<V: TryFrom<u8, Error = u8>>(bytes: &[u8]) -> Result<V, DecodeError> {
    let byte = *bytes.first().ok_or(DecodeError::EmptyVersion)?;
    V::try_from(byte).map_err(DecodeError::UnsupportedVersion)
}

/// Reads [`ArcPayload`]'s own SSZ, which leads with the payload's version byte. Three stored
/// formats hold it: the body of a V4 decided-payloads row, the payload slot of a V2
/// consensus-block row, and the payload field nested inside a V2 invalid-payloads row.
///
/// A change to that framing moves all three, so it needs an [`ExecutionPayloadVersion`] bump, a
/// [`ConsensusBlockVersion`] bump, and an [`InvalidPayloadsVersion`] bump.
///
/// An unknown payload version is an SSZ error, not
/// [`UnsupportedVersion`][DecodeError::UnsupportedVersion]. No database upgrade makes a payload
/// layout this binary lacks readable.
fn decode_versioned_payload(bytes: &[u8]) -> Result<ArcPayload, DecodeError> {
    ArcPayload::from_ssz_bytes(bytes).map_err(DecodeError::Ssz)
}

/// Decodes a decided-payloads row.
pub fn decode_decided_payload(bytes: &[u8]) -> Result<ArcPayload, DecodeError> {
    match leading_version::<ExecutionPayloadVersion>(bytes)? {
        // A V3 row's body is a bare execution payload, which names no layout.
        ExecutionPayloadVersion::V3 => ExecutionPayloadV3::from_ssz_bytes(&bytes[1..])
            .map(ArcPayload::from)
            .map_err(DecodeError::Ssz),
        // A V4 row's body leads with its own payload version.
        ExecutionPayloadVersion::V4 => decode_versioned_payload(&bytes[1..]),
    }
}

/// Decodes a proposal parts from its byte representation.
pub fn decode_proposal_parts(bytes: &[u8]) -> Result<ProposalParts, DecodeError> {
    match leading_version::<ProposalPartsVersion>(bytes)? {
        ProposalPartsVersion::V1 => {
            let proto = proto::ProposalParts::decode(&bytes[1..])?;
            proto_funcs::decode_proposal_parts(proto).map_err(DecodeError::Proto)
        }
    }
}

/// Decodes a commit certificate from its byte representation
pub fn decode_certificate(bytes: &[u8]) -> Result<StoredCommitCertificate, DecodeError> {
    match leading_version::<CommitCertificateVersion>(bytes)? {
        CommitCertificateVersion::V1 => {
            let proto = proto::store::CommitCertificate::decode(&bytes[1..])?;
            proto_funcs::decode_store_commit_certificate(proto).map_err(DecodeError::Proto)
        }
    }
}

/// Decodes a block from its byte representation.
pub fn decode_block(bytes: &[u8]) -> Result<ConsensusBlock, DecodeError> {
    match leading_version::<ConsensusBlockVersion>(bytes)? {
        // A V1 row's payload slot is a bare execution payload, which names no layout.
        ConsensusBlockVersion::V1 => decode_block_tuple::<ExecutionPayloadV3>(&bytes[1..]),
        // A V2 row's slot leads with its own payload version.
        ConsensusBlockVersion::V2 => decode_block_tuple::<ArcPayload>(&bytes[1..]),
    }
}

/// Reads an [`SszBlock`] tuple whose payload slot decodes as `P`.
///
/// Generic rather than taking a version value: the slot's type has to be named before the tuple
/// decode starts.
fn decode_block_tuple<P>(bytes: &[u8]) -> Result<ConsensusBlock, DecodeError>
where
    P: Decode + Into<ArcPayload>,
{
    let (height, round, valid_round, proposer, is_valid, payload, signature) =
        SszBlock::<P>::from_ssz_bytes(bytes)?;

    if let Some(stored_valid_round) = valid_round {
        debug!(
            height, round = ?round, valid_round = stored_valid_round,
            "Unexpected non-nil deprecated valid_round field on stored block",
        );
    }

    Ok(ConsensusBlock {
        height: Height::new(height),
        round: Round::from(round),
        valid_round: Round::Nil,
        proposer: Address::from(proposer),
        validity: Validity::from_bool(is_valid),
        execution_payload: payload.into(),
        signature: signature.map(|s| s.0),
    })
}

/// Decodes proposal monitor data from its byte representation.
pub fn decode_proposal_monitor_data(bytes: &[u8]) -> Result<ProposalMonitor, DecodeError> {
    use arc_consensus_types::proposal_monitor::ProposalSuccessState;

    match leading_version::<ProposalMonitorDataVersion>(bytes)? {
        ProposalMonitorDataVersion::V1 => {
            let proto_data = proto::ProtoProposalMonitorData::decode(&bytes[1..])?;

            let proposer = proto_data
                .proposer
                .ok_or_else(|| proto_error("Missing proposer in proposal monitor data"))
                .and_then(|a| Address::from_proto(a).map_err(DecodeError::Proto))?;

            // SystemTime + Duration panics only on overflow past year ~30 billion — safe for millis from proto
            #[allow(clippy::arithmetic_side_effects)]
            let start_time = UNIX_EPOCH + Duration::from_millis(proto_data.start_time_ms);

            // Convert times from milliseconds; 0 = not present
            let proposal_receive_time = if proto_data.receive_time_ms > 0 {
                #[allow(clippy::arithmetic_side_effects)]
                Some(UNIX_EPOCH + Duration::from_millis(proto_data.receive_time_ms))
            } else {
                None
            };

            // Convert value_id from bytes (empty = not present)
            let value_id = if proto_data.value_id.len() == 32 {
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&proto_data.value_id);
                Some(ValueId::new(hash.into()))
            } else {
                None
            };

            // Convert successful_state back to Option<bool>
            let successful = ProposalSuccessState::from(proto_data.successful_state);

            Ok(ProposalMonitor {
                height: Height::new(proto_data.height),
                proposer,
                start_time,
                proposal_receive_time,
                value_id,
                successful,
                synced: proto_data.synced,
            })
        }
    }
}

/// Decodes misbehavior evidence from its byte representation.
pub fn decode_misbehavior_evidence(bytes: &[u8]) -> Result<StoredMisbehaviorEvidence, DecodeError> {
    match leading_version::<MisbehaviorEvidenceVersion>(bytes)? {
        // V1 and V2 share one proto shape; V1 rows simply carry no `public_key`,
        // so the same decode path serves both.
        MisbehaviorEvidenceVersion::V1 | MisbehaviorEvidenceVersion::V2 => {
            let proto_evidence = proto::ProtoMisbehaviorEvidence::decode(&bytes[1..])?;
            decode_proto_misbehavior_evidence(proto_evidence)
        }
    }
}

/// Decode a proto misbehavior evidence into domain type.
fn decode_proto_misbehavior_evidence(
    proto_evidence: proto::ProtoMisbehaviorEvidence,
) -> Result<StoredMisbehaviorEvidence, DecodeError> {
    let validators = proto_evidence
        .validators
        .into_iter()
        .map(decode_proto_validator_evidence)
        .collect::<Result<Vec<_>, DecodeError>>()?;

    Ok(StoredMisbehaviorEvidence {
        height: Height::new(proto_evidence.height),
        validators,
    })
}

/// Decode a proto validator evidence into domain type.
fn decode_proto_validator_evidence(
    v: proto::ProtoValidatorEvidence,
) -> Result<ValidatorEvidence, DecodeError> {
    let address = v
        .address
        .ok_or_else(|| proto_error("Missing address in validator evidence"))
        .and_then(|a| Address::from_proto(a).map_err(DecodeError::Proto))?;

    let double_votes = v
        .double_votes
        .into_iter()
        .map(decode_proto_double_vote)
        .collect::<Result<Vec<_>, DecodeError>>()?;

    let double_proposals = v
        .double_proposals
        .into_iter()
        .map(decode_proto_double_proposal)
        .collect::<Result<Vec<_>, DecodeError>>()?;

    let public_key = v
        .public_key
        .as_deref()
        .map(|bytes| {
            let key_bytes: [u8; 32] = bytes.try_into().map_err(|_| {
                proto_error("Signer public key in validator evidence is not 32 bytes")
            })?;
            PublicKey::from_bytes(key_bytes)
                .map_err(|e| proto_error(&format!("Invalid signer public key in evidence: {e}")))
        })
        .transpose()?;

    Ok(ValidatorEvidence {
        address,
        double_votes,
        double_proposals,
        public_key,
    })
}

/// Decode a proto double vote into domain type.
fn decode_proto_double_vote(dv: proto::ProtoDoubleVote) -> Result<DoubleVote, DecodeError> {
    let first = dv
        .first
        .ok_or_else(|| proto_error("Missing first vote in double vote"))
        .and_then(|m| proto_funcs::decode_vote(m).map_err(DecodeError::Proto))?;

    let second = dv
        .second
        .ok_or_else(|| proto_error("Missing second vote in double vote"))
        .and_then(|m| proto_funcs::decode_vote(m).map_err(DecodeError::Proto))?;

    Ok(DoubleVote { first, second })
}

/// Decode a proto double proposal into domain type.
fn decode_proto_double_proposal(
    dp: proto::ProtoDoubleProposal,
) -> Result<DoubleProposal, DecodeError> {
    let first = dp
        .first
        .ok_or_else(|| proto_error("Missing first proposal in double proposal"))
        .and_then(|m| proto_funcs::decode_signed_proposal(m).map_err(DecodeError::Proto))?;

    let second = dp
        .second
        .ok_or_else(|| proto_error("Missing second proposal in double proposal"))
        .and_then(|m| proto_funcs::decode_signed_proposal(m).map_err(DecodeError::Proto))?;

    Ok(DoubleProposal { first, second })
}

/// Decodes invalid payloads from their byte representation.
pub fn decode_invalid_payloads(bytes: &[u8]) -> Result<StoredInvalidPayloads, DecodeError> {
    let version = leading_version::<InvalidPayloadsVersion>(bytes)?;

    let proto = proto::ProtoInvalidPayloads::decode(&bytes[1..])?;
    decode_proto_invalid_payloads(proto, version)
}

/// Decode proto invalid payloads into domain type.
fn decode_proto_invalid_payloads(
    proto: proto::ProtoInvalidPayloads,
    version: InvalidPayloadsVersion,
) -> Result<StoredInvalidPayloads, DecodeError> {
    let payloads = proto
        .payloads
        .into_iter()
        .map(|p| decode_proto_invalid_payload(p, version))
        .collect::<Result<Vec<_>, DecodeError>>()?;

    Ok(StoredInvalidPayloads {
        height: Height::new(proto.height),
        payloads,
    })
}

/// Decode a single proto invalid payload into domain type.
fn decode_proto_invalid_payload(
    p: proto::ProtoInvalidPayload,
    version: InvalidPayloadsVersion,
) -> Result<InvalidPayload, DecodeError> {
    let address = p
        .proposer_address
        .ok_or_else(|| proto_error("Missing proposer_address in invalid payload"))
        .and_then(|a| Address::from_proto(a).map_err(DecodeError::Proto))?;

    let payload = p
        .payload
        .as_ref()
        .map(|bytes| match version {
            // A V1 row's nested payload is bare execution payload SSZ, naming no layout.
            InvalidPayloadsVersion::V1 => ExecutionPayloadV3::from_ssz_bytes(bytes)
                .map(ArcPayload::from)
                .map_err(DecodeError::Ssz),
            InvalidPayloadsVersion::V2 => decode_versioned_payload(bytes),
        })
        .transpose()?;

    Ok(InvalidPayload {
        height: Height::new(p.height),
        round: Round::new(p.round),
        proposer_address: address,
        payload,
        reason: p.reason,
    })
}

fn proto_error(msg: &str) -> DecodeError {
    DecodeError::Proto(malachitebft_proto::Error::Other(msg.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder;
    use crate::test_fixtures;
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2};
    use arc_consensus_types::proposal_monitor::{ProposalMonitor, ProposalSuccessState};
    use arc_consensus_types::{
        signing::Signature, Address, CommitCertificateType, Height, StoredCommitCertificate,
        ValueId, B256,
    };
    use arc_shared::assertions::{assert_err_matches, assert_ok, assert_some};
    use malachitebft_app_channel::app::types::core::Round;
    use rstest::rstest;
    use ssz::Encode;

    use std::time::{Duration, UNIX_EPOCH};

    /// A stored row holding a non-nil `valid_round` decodes to nil, leaving every
    /// other field intact.
    #[test]
    fn test_decode_block_pins_stored_valid_round_to_nil() {
        for valid_round in [Round::Nil, Round::new(0), Round::new(1)] {
            let block = ConsensusBlock {
                valid_round,
                ..test_fixtures::consensus_block()
            };

            let decoded = decode_block(&encoder::encode_block(&block)).expect("should decode");

            assert_eq!(
                decoded.valid_round,
                Round::Nil,
                "stored valid_round {valid_round} must decode as nil"
            );
            assert_eq!(decoded.height, block.height);
            assert_eq!(decoded.round, block.round);
            assert_eq!(decoded.proposer, block.proposer);
            assert_eq!(decoded.execution_payload, block.execution_payload);
            assert_eq!(decoded.signature, block.signature);
        }
    }

    #[rstest]
    #[case::legacy(test_fixtures::legacy_payload())]
    #[case::v1(test_fixtures::v1_payload())]
    fn test_decode_versioned_payload_valid(#[case] payload: ArcPayload) {
        let encoded = payload.as_ssz_bytes();
        let decoded = assert_ok!(decode_versioned_payload(&encoded));
        assert_eq!(decoded, payload);
    }

    /// [`decode_versioned_payload`] reads no row tag, so an unknown payload version byte is an SSZ
    /// error from [`ArcPayload`], not `UnsupportedVersion`.
    #[test]
    fn test_decode_versioned_payload_unsupported_version() {
        let mut encoded = test_fixtures::v1_payload().as_ssz_bytes();
        encoded[0] = 0xFF;

        assert_err_matches!(
            decode_versioned_payload(&encoded),
            DecodeError::Ssz(ssz::DecodeError::BytesInvalid(msg))
                if msg.contains("unknown ArcPayload version byte: 255")
        );
    }

    #[test]
    fn test_decode_versioned_payload_empty() {
        assert_err_matches!(
            decode_versioned_payload(&[]),
            DecodeError::Ssz(ssz::DecodeError::InvalidByteLength {
                len: 0,
                expected: 1
            })
        );
    }

    #[test]
    fn test_decode_decided_payload_empty() {
        assert_err_matches!(decode_decided_payload(&[]), DecodeError::EmptyVersion);
    }

    #[rstest]
    #[case::bare_legacy_payload(test_fixtures::legacy_payload().as_ssz_bytes(), 0x00)]
    #[case::bare_v1_payload(test_fixtures::v1_payload().as_ssz_bytes(), 0x01)]
    #[case::unassigned_tag(vec![0x05, 1, 2, 3], 0x05)]
    fn test_decode_decided_payload_unsupported_version(#[case] row: Vec<u8>, #[case] tag: u8) {
        assert_err_matches!(
            decode_decided_payload(&row),
            DecodeError::UnsupportedVersion(byte) if byte == tag
        );
    }

    /// A decided row as earlier releases wrote it: the `V3` byte, then bare execution payload
    /// SSZ. This build no longer writes it but still reads it.
    #[test]
    fn decodes_a_v3_decided_row() {
        let payload = test_fixtures::legacy_payload();
        let mut row = vec![ExecutionPayloadVersion::V3 as u8];
        row.extend_from_slice(&payload.payload_inner().as_ssz_bytes());

        assert_eq!(assert_ok!(decode_decided_payload(&row)), payload);
    }

    #[test]
    fn test_decode_decided_payload_v4_row_with_unknown_payload_version() {
        let row = [ExecutionPayloadVersion::V4 as u8, 0x02, 1, 2, 3];

        assert_err_matches!(
            decode_decided_payload(&row),
            DecodeError::Ssz(ssz::DecodeError::BytesInvalid(msg))
                if msg.contains("unknown ArcPayload version byte: 2")
        );
    }

    #[test]
    fn test_decode_proposal_parts_valid() {
        let parts = test_fixtures::proposal_parts();
        let encoded = encoder::encode_proposal_parts(&parts).expect("should encode");
        let decoded = decode_proposal_parts(&encoded).expect("should decode");
        assert_eq!(decoded, parts);
    }

    #[test]
    fn test_decode_proposal_parts_empty() {
        let result = decode_proposal_parts(&[]);
        assert!(matches!(result, Err(DecodeError::EmptyVersion)));
    }

    #[test]
    fn test_decode_proposal_parts_unsupported_version() {
        let mut bytes = vec![0x99]; // Unsupported version
        bytes.extend_from_slice(&[1, 2, 3]);
        let result = decode_proposal_parts(&bytes);
        assert!(matches!(result, Err(DecodeError::UnsupportedVersion(0x99))));
    }

    #[test]
    fn test_decode_certificate_valid() {
        let cert = test_fixtures::commit_certificate();

        for tpe in [
            CommitCertificateType::Unknown,
            CommitCertificateType::Minimal,
            CommitCertificateType::Extended,
        ] {
            let cert = StoredCommitCertificate {
                certificate: cert.clone(),
                certificate_type: tpe,
                proposer: Some(Address::new([0u8; 20])),
            };

            let encoded = encoder::encode_certificate(&cert).expect("should encode");
            let stored = decode_certificate(&encoded).expect("should decode");

            assert_eq!(stored, cert);
        }
    }

    #[test]
    fn test_decode_certificate_empty() {
        let result = decode_certificate(&[]);
        assert!(matches!(result, Err(DecodeError::EmptyVersion)));
    }

    #[test]
    fn test_decode_certificate_unsupported_version() {
        let mut bytes = vec![0x42]; // Unsupported version
        bytes.extend_from_slice(&[1, 2, 3]);
        let result = decode_certificate(&bytes);
        assert!(matches!(result, Err(DecodeError::UnsupportedVersion(0x42))));
    }

    #[rstest]
    #[case::legacy(test_fixtures::legacy_payload())]
    #[case::v1(test_fixtures::v1_payload())]
    fn test_decode_block_valid(#[case] payload: ArcPayload) {
        let block = ConsensusBlock {
            execution_payload: payload,
            ..test_fixtures::consensus_block()
        };
        let encoded = encoder::encode_block(&block);
        let decoded = assert_ok!(decode_block(&encoded));
        assert_eq!(decoded, block);
    }

    /// No row is read through the `Vec<u8>` slot `SszBlock`'s docs warn about. The tuple starts
    /// at byte 1, which is the whole of the row's head.
    #[test]
    fn v2_block_tuple_decodes_without_a_byte_slot() {
        let block = ConsensusBlock {
            execution_payload: test_fixtures::v1_payload(),
            ..test_fixtures::consensus_block()
        };
        let encoded = encoder::encode_block(&block);

        let (_, _, _, _, _, decoded, _) =
            assert_ok!(SszBlock::<ArcPayload>::from_ssz_bytes(&encoded[1..]));
        assert_eq!(decoded, block.execution_payload);
    }

    #[test]
    fn decode_block_rejects_a_v2_row_without_a_tuple() {
        assert_err_matches!(
            decode_block(&[ConsensusBlockVersion::V2 as u8]),
            DecodeError::Ssz(ssz::DecodeError::InvalidByteLength { len: 0, .. })
        );
    }

    /// The slot is located by its own bytes rather than by counting offsets into the tuple.
    #[test]
    fn decode_block_rejects_an_unknown_payload_version_in_the_slot() {
        let block = ConsensusBlock {
            execution_payload: test_fixtures::v1_payload(),
            ..test_fixtures::consensus_block()
        };
        let mut row = encoder::encode_block(&block).to_vec();

        let slot = block.execution_payload.as_ssz_bytes();
        let start = assert_some!(row.windows(slot.len()).position(|w| w == slot));
        row[start] = 0xAB;

        assert_err_matches!(
            decode_block(&row),
            DecodeError::Ssz(ssz::DecodeError::BytesInvalid(msg))
                if msg.contains("unknown ArcPayload version byte: 171")
        );
    }

    /// An undecided row whose payload slot carries no version, as stored rows have it.
    ///
    /// The tuple comes from `arc-consensus-types`, behind this table's
    /// `ConsensusBlockVersion::V1` byte. Earlier releases wrote this row; this build reads it but
    /// writes a Legacy block as a V2 row.
    /// A golden would be rewritten by a framing change rather than fail on it, so the bytes are
    /// spelled out here.
    const FROZEN_PRE_SWAP_UNDECIDED_ROW: &str = "\
        0107000000000000002d000000320000003c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c0137000000920200000102\
        000000010100000011111111111111111111111111111111111111111111111111111111111111112222222222222222\
        222222222222222222222222333333333333333333333333333333333333333333333333333333333333333344444444\
        444444444444444444444444444444444444444444444444444444445555555555555555555555555555555555555555\
        555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        555555555555555555555555555555555555555555555555555555555555555555555555555555555555555566666666\
        66666666666666666666666666666666666666666666666666666666630000000000000080c3c9010000000008520000\
        000000007bf15365000000001002000000863ba101000000000000000000000000000000000000000000000000000000\
        7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c1e0200002f0200000000020000000000\
        00000400000000006172632d6e6f64652d6578747261080000000c00000002010203020a0b0c0d030000000000000007\
        000000000000005a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a0b0000000000000001a5a5a5a5a5a5a5a5a5a5a5a5\
        a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5\
        a5a5a5a5";

    #[test]
    fn decodes_a_frozen_pre_swap_undecided_row() {
        let bytes = assert_ok!(alloy_primitives::hex::decode(FROZEN_PRE_SWAP_UNDECIDED_ROW));

        let block = assert_ok!(
            decode_block(&bytes),
            "row from the previous release must decode"
        );

        assert_eq!(block.height, Height::new(7));
        assert_eq!(block.round, Round::new(2));
        // The row stores a valid_round of 1, which decode pins to nil.
        assert_eq!(block.valid_round, Round::Nil);
        assert_eq!(block.proposer, Address::new([0x3c; 20]));
        assert_eq!(block.validity, Validity::Valid);
        assert_eq!(block.signature, Some(Signature::from_bytes([0xa5; 64])));
        assert_eq!(block.execution_payload.header_version(), None);

        let payload = block.execution_payload.payload_inner();
        assert_eq!(payload.blob_gas_used, 131_072);
        assert_eq!(payload.excess_blob_gas, 262_144);

        let withdrawals = &payload.payload_inner.withdrawals;
        assert_eq!(withdrawals.len(), 1);
        assert_eq!(withdrawals[0].index, 3);
        assert_eq!(withdrawals[0].validator_index, 7);
        assert_eq!(
            withdrawals[0].address,
            alloy_primitives::Address::repeat_byte(0x5a)
        );
        assert_eq!(withdrawals[0].amount, 11);

        let v1 = &payload.payload_inner.payload_inner;
        assert_eq!(v1.parent_hash, B256::repeat_byte(0x11));
        assert_eq!(
            v1.fee_recipient,
            alloy_primitives::Address::repeat_byte(0x22)
        );
        assert_eq!(v1.state_root, B256::repeat_byte(0x33));
        assert_eq!(v1.receipts_root, B256::repeat_byte(0x44));
        assert_eq!(v1.logs_bloom, alloy_primitives::Bloom::repeat_byte(0x55));
        assert_eq!(v1.prev_randao, B256::repeat_byte(0x66));
        assert_eq!(v1.block_number, 99);
        assert_eq!(v1.gas_limit, 30_000_000);
        assert_eq!(v1.gas_used, 21_000);
        assert_eq!(v1.timestamp, 1_700_000_123);
        assert_eq!(
            v1.extra_data,
            alloy_primitives::Bytes::from_static(b"arc-node-extra")
        );
        assert_eq!(
            v1.base_fee_per_gas,
            alloy_primitives::U256::from(7_000_000_000u64)
        );
        assert_eq!(v1.block_hash, B256::repeat_byte(0x7c));
        assert_eq!(
            v1.transactions,
            vec![
                alloy_primitives::Bytes::from_static(&[0x02, 0x01, 0x02, 0x03]),
                alloy_primitives::Bytes::from_static(&[0x02, 0x0a, 0x0b, 0x0c, 0x0d]),
            ]
        );

        let reencoded = encoder::encode_block(&block);
        assert_eq!(reencoded[0], ConsensusBlockVersion::V2 as u8);
        assert_eq!(assert_ok!(decode_block(&reencoded)), block);
    }

    #[test]
    fn test_decode_block_empty() {
        let result = decode_block(&[]);
        assert!(matches!(result, Err(DecodeError::EmptyVersion)));
    }

    #[test]
    fn test_decode_block_unsupported_version() {
        let mut bytes = vec![0xAB]; // Unsupported version
        bytes.extend_from_slice(&[1, 2, 3]);
        let result = decode_block(&bytes);
        assert!(matches!(result, Err(DecodeError::UnsupportedVersion(0xAB))));
    }

    fn create_test_proposal_monitor(
        height: u64,
        with_proposal: bool,
        successful: ProposalSuccessState,
        synced: bool,
    ) -> ProposalMonitor {
        #[allow(clippy::arithmetic_side_effects)]
        let start_time = UNIX_EPOCH + Duration::from_secs(1000000);
        let proposer = Address::new([0x42; 20]);

        let mut monitor = ProposalMonitor::new(Height::new(height), proposer, start_time);

        if with_proposal {
            #[allow(clippy::arithmetic_side_effects)]
            let receive_time = start_time + Duration::from_millis(150);
            let value_id = ValueId::new(B256::repeat_byte(0xAB));
            monitor.proposal_receive_time = Some(receive_time);
            monitor.value_id = Some(value_id);
        }

        monitor.successful = successful;
        monitor.synced = synced;

        monitor
    }

    #[test]
    fn test_decode_proposal_monitor_data_empty() {
        let result = decode_proposal_monitor_data(&[]);
        assert!(matches!(result, Err(DecodeError::EmptyVersion)));
    }

    #[test]
    fn test_decode_proposal_monitor_data_unsupported_version() {
        let mut bytes = vec![0xFF]; // Unsupported version
        bytes.extend_from_slice(&[1, 2, 3]);
        let result = decode_proposal_monitor_data(&bytes);
        assert!(matches!(result, Err(DecodeError::UnsupportedVersion(0xFF))));
    }

    #[test]
    fn test_decode_proposal_monitor_data_valid_full() {
        let monitor =
            create_test_proposal_monitor(42, true, ProposalSuccessState::Successful, false);
        let encoded = encoder::encode_proposal_monitor_data(&monitor).expect("should encode");
        let decoded = decode_proposal_monitor_data(&encoded).expect("should decode");

        assert_eq!(decoded.height, monitor.height);
        assert_eq!(decoded.proposer, monitor.proposer);
        assert_eq!(decoded.value_id, monitor.value_id);
        assert_eq!(decoded.successful, monitor.successful);
        assert_eq!(decoded.synced, monitor.synced);
        // Times are converted to/from milliseconds, so we compare at that precision
        assert!(
            decoded
                .start_time
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
                == monitor
                    .start_time
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
        );
        assert!(decoded.proposal_receive_time.is_some());
    }

    #[test]
    fn test_decode_proposal_monitor_data_valid_no_proposal() {
        let monitor =
            create_test_proposal_monitor(100, false, ProposalSuccessState::Unknown, false);
        let encoded = encoder::encode_proposal_monitor_data(&monitor).expect("should encode");
        let decoded = decode_proposal_monitor_data(&encoded).expect("should decode");

        assert_eq!(decoded.height, monitor.height);
        assert_eq!(decoded.proposer, monitor.proposer);
        assert!(decoded.proposal_receive_time.is_none());
        assert!(decoded.value_id.is_none());
        assert!(decoded.successful.is_unknown());
        assert!(!decoded.synced);
    }

    #[test]
    fn test_decode_proposal_monitor_data_synced() {
        let monitor =
            create_test_proposal_monitor(50, false, ProposalSuccessState::Unsuccessful, true);
        let encoded = encoder::encode_proposal_monitor_data(&monitor).expect("should encode");
        let decoded = decode_proposal_monitor_data(&encoded).expect("should decode");

        assert_eq!(decoded.height, monitor.height);
        assert!(decoded.synced);
        assert_eq!(decoded.successful, ProposalSuccessState::Unsuccessful);
    }

    #[rstest]
    #[case::legacy(test_fixtures::legacy_payload())]
    #[case::v1(test_fixtures::v1_payload())]
    fn test_decode_invalid_payloads_valid(#[case] payload: ArcPayload) {
        let stored = StoredInvalidPayloads {
            height: Height::new(5),
            payloads: vec![InvalidPayload {
                height: Height::new(5),
                round: Round::new(0),
                proposer_address: Address::new([1u8; 20]),
                payload: Some(payload),
                reason: "bad payload".to_string(),
            }],
        };
        let encoded = assert_ok!(encoder::encode_invalid_payloads(&stored));
        let decoded = assert_ok!(decode_invalid_payloads(&encoded));
        assert_eq!(decoded, stored);
    }

    /// A stored invalid-payloads row: this table's `InvalidPayloadsVersion::V1` byte over a
    /// protobuf whose payload field is bare [`ExecutionPayloadV3`] SSZ.
    ///
    /// A previous release wrote this all-Legacy row; this build still reads it but no longer writes
    /// this framing (it now writes V2). Spelling the bytes out rather than regenerating them with
    /// the current encoder means a framing change fails this test instead of silently rewriting a
    /// golden.
    const FROZEN_V1_INVALID_PAYLOADS_ROW: &str = "\
        01080512c80408051a160a140101010101010101010101010101010101010101229e04111111111111111111111111111111\
        1111111111111111111111111111111111222222222222222222222222222222222222222233333333333333333333333333\
        3333333333333333333333333333333333333344444444444444444444444444444444444444444444444444444444444444\
        4455555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        5555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        5555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        5555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        5555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555555\
        555555555555556666666666666666666666666666666666666666666666666666666666666666630000000000000080c3c9\
        010000000008520000000000007bf15365000000001002000000863ba1010000000000000000000000000000000000000000\
        000000000000007c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c1e0200001e020000000002\
        000000000000000400000000006172632d6e6f64652d65787472612a0b626164207061796c6f6164";

    /// The value [`FROZEN_V1_INVALID_PAYLOADS_ROW`] holds.
    fn frozen_v1_invalid_payloads() -> StoredInvalidPayloads {
        let payload = ExecutionPayloadV3 {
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
        };

        StoredInvalidPayloads {
            height: Height::new(5),
            payloads: vec![InvalidPayload {
                height: Height::new(5),
                round: Round::new(0),
                proposer_address: Address::new([1u8; 20]),
                payload: Some(ArcPayload::Legacy(payload)),
                reason: "bad payload".to_string(),
            }],
        }
    }

    /// A V1 row's nested payload has no version byte. Read as versioned, `parent_hash[0]` stands
    /// in for the version.
    #[test]
    fn decodes_a_frozen_v1_invalid_payloads_row() {
        let bytes = assert_ok!(alloy_primitives::hex::decode(
            FROZEN_V1_INVALID_PAYLOADS_ROW
        ));

        let stored = assert_ok!(
            decode_invalid_payloads(&bytes),
            "row from the previous release must decode"
        );
        assert_eq!(stored, frozen_v1_invalid_payloads());

        // Re-encoding writes V2 (version-first nested payloads), which round-trips to the same value.
        let reencoded = assert_ok!(encoder::encode_invalid_payloads(&stored));
        assert_eq!(reencoded[0], InvalidPayloadsVersion::V2 as u8);
        assert_eq!(assert_ok!(decode_invalid_payloads(&reencoded)), stored);
    }

    #[test]
    fn test_decode_invalid_payloads_without_payload() {
        let stored = StoredInvalidPayloads {
            height: Height::new(3),
            payloads: vec![InvalidPayload {
                height: Height::new(3),
                round: Round::new(0),
                proposer_address: Address::new([5u8; 20]),
                payload: None,
                reason: "engine error".to_string(),
            }],
        };
        let encoded = assert_ok!(encoder::encode_invalid_payloads(&stored));
        let decoded = assert_ok!(decode_invalid_payloads(&encoded));
        assert_eq!(decoded, stored);
    }

    #[test]
    fn test_decode_invalid_payloads_empty() {
        let result = decode_invalid_payloads(&[]);
        assert!(matches!(result, Err(DecodeError::EmptyVersion)));
    }

    #[test]
    fn test_decode_invalid_payloads_unsupported_version() {
        let mut bytes = vec![0xFE];
        bytes.extend_from_slice(&[1, 2, 3]);
        let result = decode_invalid_payloads(&bytes);
        assert!(matches!(result, Err(DecodeError::UnsupportedVersion(0xFE))));
    }

    fn evidence_with_key(public_key: Option<PublicKey>) -> StoredMisbehaviorEvidence {
        use arc_consensus_types::Vote;
        use malachitebft_core_types::{NilOrVal, SignedMessage};

        let height = Height::new(7);
        let round = Round::new(1);
        let address = Address::new([3u8; 20]);
        let signature = Signature::from_bytes([0xcd; 64]);

        let vote = |byte: u8| {
            SignedMessage::new(
                Vote::new_precommit(
                    height,
                    round,
                    NilOrVal::Val(ValueId::new(B256::repeat_byte(byte))),
                    address,
                ),
                signature,
            )
        };

        StoredMisbehaviorEvidence {
            height,
            validators: vec![ValidatorEvidence {
                address,
                double_votes: vec![DoubleVote {
                    first: vote(0x11),
                    second: vote(0x22),
                }],
                double_proposals: vec![],
                public_key,
            }],
        }
    }

    #[test]
    fn test_misbehavior_evidence_v2_round_trips_the_public_key() {
        let key = arc_consensus_types::signing::PrivateKey::from([0x42; 32]).public_key();
        let stored = evidence_with_key(Some(key));

        let encoded = encoder::encode_misbehavior_evidence(&stored).expect("should encode");
        assert_eq!(encoded[0], MisbehaviorEvidenceVersion::V2 as u8);

        let decoded = decode_misbehavior_evidence(&encoded).expect("should decode");
        assert_eq!(decoded, stored);
        assert_eq!(decoded.validators[0].public_key, Some(key));
    }

    #[test]
    fn test_misbehavior_evidence_v1_row_decodes_without_a_public_key() {
        // A V1 row is byte-identical to a V2 row that carries no key, apart from
        // the leading version byte — this is what pre-upgrade records look like.
        let mut encoded =
            encoder::encode_misbehavior_evidence(&evidence_with_key(None)).expect("should encode");
        encoded[0] = MisbehaviorEvidenceVersion::V1 as u8;

        let decoded = decode_misbehavior_evidence(&encoded).expect("should decode");
        assert_eq!(decoded.validators[0].public_key, None);
    }

    #[test]
    fn test_misbehavior_evidence_rejects_a_short_public_key() {
        let stored = evidence_with_key(None);
        let mut proto = proto::ProtoMisbehaviorEvidence {
            height: stored.height.as_u64(),
            validators: vec![],
        };
        proto.validators.push(proto::ProtoValidatorEvidence {
            address: Some(stored.validators[0].address.to_proto().unwrap()),
            double_votes: vec![],
            double_proposals: vec![],
            public_key: Some(vec![0x01; 31].into()),
        });

        let mut bytes = vec![MisbehaviorEvidenceVersion::V2 as u8];
        bytes.extend_from_slice(&proto.encode_to_vec());

        let result = decode_misbehavior_evidence(&bytes);
        assert!(matches!(result, Err(DecodeError::Proto(_))));
    }
}

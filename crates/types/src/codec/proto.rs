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
use prost::encoding::{decode_key, skip_field, DecodeContext, WireType};
use prost::{decode_length_delimiter, Message};

use malachitebft_app::engine::util::streaming::{StreamContent, StreamId, StreamMessage};
use malachitebft_core_consensus::{LivenessMsg, ProposedValue, SignedConsensusMsg};
use malachitebft_core_types::{
    CommitCertificate, CommitSignature, ExtendedCommitCertificate, ExtendedCommitSignature,
    NilOrVal, PolkaCertificate, PolkaSignature, Round, RoundCertificate, RoundCertificateType,
    RoundSignature, SignedExtension, SignedProposal, SignedVote, ValidatorProof, Validity,
};
use malachitebft_proto::{Error as ProtoError, Protobuf};
use malachitebft_signing_ed25519::Signature;
use malachitebft_sync::{self as sync, PeerId};
use tracing::debug;

use crate::{decode_votetype, encode_votetype, proto, StoredCommitCertificate};
use crate::{
    Address, ArcContext, CommitCertificateType, Height, Proposal, ProposalPart, ProposalParts,
    Value, ValueId, Vote,
};

use super::{Codec, HasEncodedLen};

/// Upper bound on signatures per certificate. Well above any realistic validator set size,
/// but prevents unbounded allocation from a malicious peer sending inflated repeated fields.
pub const MAX_SIGNATURES_PER_CERTIFICATE: usize = 1_000;

/// Upper bound on values in a single sync response.
const MAX_SYNC_VALUES: usize = 1_000;

/// Length of the random salt in an encoded stream message. The gossip message ID hashes
/// the message in 8-byte words, and any 16 contiguous bytes cover one full word.
pub(crate) const STREAM_MESSAGE_SALT_LEN: usize = 16;

// Field numbers from `crates/types/proto`, used to count repeated elements on the wire.
const LIVENESS_POLKA_CERTIFICATE_TAG: u32 = 2;
const LIVENESS_ROUND_CERTIFICATE_TAG: u32 = 3;
const SYNC_RESPONSE_VALUE_RESPONSE_TAG: u32 = 1;
const VALUE_RESPONSE_VALUES_TAG: u32 = 2;
const SYNCED_VALUE_CERTIFICATE_TAG: u32 = 2;
const CERTIFICATE_SIGNATURES_TAG: u32 = 4;

const POLKA_CERTIFICATE_SIGNATURES: RepeatedFieldLimit = RepeatedFieldLimit::new(
    "PolkaCertificate signature count",
    MAX_SIGNATURES_PER_CERTIFICATE,
);
const ROUND_CERTIFICATE_SIGNATURES: RepeatedFieldLimit = RepeatedFieldLimit::new(
    "RoundCertificate signature count",
    MAX_SIGNATURES_PER_CERTIFICATE,
);
const SYNC_RESPONSE_VALUES: RepeatedFieldLimit =
    RepeatedFieldLimit::new("ValueResponse value count", MAX_SYNC_VALUES);
const EXTENDED_COMMIT_CERTIFICATE_SIGNATURES: RepeatedFieldLimit = RepeatedFieldLimit::new(
    "ExtendedCommitCertificate signature count",
    MAX_SIGNATURES_PER_CERTIFICATE,
);

/// Counts a repeated field on the wire, before `prost` materialises its elements. One counter
/// spans every occurrence of the parent field, since `prost` merges repeated message fields.
struct RepeatedFieldLimit {
    name: &'static str,
    max: usize,
    remaining: usize,
}

impl RepeatedFieldLimit {
    const fn new(name: &'static str, max: usize) -> Self {
        Self {
            name,
            max,
            remaining: max,
        }
    }

    fn take_one(&mut self) -> Result<(), ProtoError> {
        self.remaining = self.remaining.checked_sub(1).ok_or_else(|| {
            ProtoError::Other(format!("{} exceeds maximum {}", self.name, self.max))
        })?;
        Ok(())
    }

    /// Counts the occurrences of field `tag` in `buf`, stopping at the first one past the limit.
    fn take_field(&mut self, buf: &[u8], tag: u32) -> Result<(), ProtoError> {
        for_each_message_field(buf, |field_tag, _| {
            if field_tag == tag {
                self.take_one()
            } else {
                Ok(())
            }
        })
    }
}

/// Calls `visit` with the tag and payload of every length-delimited field in `buf`, skipping
/// all other fields. Nothing is decoded or allocated.
fn for_each_message_field(
    mut buf: &[u8],
    mut visit: impl FnMut(u32, &[u8]) -> Result<(), ProtoError>,
) -> Result<(), ProtoError> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_key(&mut buf)?;
        if wire_type != WireType::LengthDelimited {
            skip_field(wire_type, tag, &mut buf, DecodeContext::default())?;
            continue;
        }

        let len = decode_length_delimiter(&mut buf)?;
        let Some((payload, rest)) = buf.split_at_checked(len) else {
            return Err(ProtoError::Other(format!(
                "length-delimited field {tag} is truncated"
            )));
        };
        visit(tag, payload)?;
        buf = rest;
    }

    Ok(())
}

fn check_liveness_message_limits(bytes: &[u8]) -> Result<(), ProtoError> {
    let mut polka_signatures = POLKA_CERTIFICATE_SIGNATURES;
    let mut round_signatures = ROUND_CERTIFICATE_SIGNATURES;

    for_each_message_field(bytes, |tag, certificate| match tag {
        LIVENESS_POLKA_CERTIFICATE_TAG => {
            polka_signatures.take_field(certificate, CERTIFICATE_SIGNATURES_TAG)
        }
        LIVENESS_ROUND_CERTIFICATE_TAG => {
            round_signatures.take_field(certificate, CERTIFICATE_SIGNATURES_TAG)
        }
        _ => Ok(()),
    })
}

fn check_polka_certificate_limits(bytes: &[u8]) -> Result<(), ProtoError> {
    let mut signatures = POLKA_CERTIFICATE_SIGNATURES;
    signatures.take_field(bytes, CERTIFICATE_SIGNATURES_TAG)
}

fn check_sync_response_limits(bytes: &[u8]) -> Result<(), ProtoError> {
    let mut values = SYNC_RESPONSE_VALUES;

    for_each_message_field(bytes, |tag, value_response| {
        if tag != SYNC_RESPONSE_VALUE_RESPONSE_TAG {
            return Ok(());
        }

        for_each_message_field(value_response, |tag, synced_value| {
            if tag != VALUE_RESPONSE_VALUES_TAG {
                return Ok(());
            }
            values.take_one()?;

            let mut signatures = EXTENDED_COMMIT_CERTIFICATE_SIGNATURES;
            for_each_message_field(synced_value, |tag, certificate| {
                if tag == SYNCED_VALUE_CERTIFICATE_TAG {
                    signatures.take_field(certificate, CERTIFICATE_SIGNATURES_TAG)
                } else {
                    Ok(())
                }
            })
        })
    })
}

#[derive(Copy, Clone, Debug)]
pub struct ProtobufCodec;

impl Codec<Value> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<Value, Self::Error> {
        Protobuf::from_bytes(&bytes)
    }

    fn encode(&self, msg: &Value) -> Result<Bytes, Self::Error> {
        Protobuf::to_bytes(msg)
    }
}

impl Codec<ProposalPart> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<ProposalPart, Self::Error> {
        Protobuf::from_bytes(&bytes)
    }

    fn encode(&self, msg: &ProposalPart) -> Result<Bytes, Self::Error> {
        Protobuf::to_bytes(msg)
    }
}

impl Codec<ProposalParts> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<ProposalParts, Self::Error> {
        Protobuf::from_bytes(&bytes)
    }

    fn encode(&self, msg: &ProposalParts) -> Result<Bytes, Self::Error> {
        Protobuf::to_bytes(msg)
    }
}

impl Codec<Signature> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<Signature, Self::Error> {
        let proto = proto::Signature::decode(bytes.as_ref())?;
        decode_signature(proto)
    }

    fn encode(&self, msg: &Signature) -> Result<Bytes, Self::Error> {
        Ok(Bytes::from(
            proto::Signature {
                bytes: Bytes::copy_from_slice(msg.to_bytes().as_ref()),
            }
            .encode_to_vec(),
        ))
    }
}

impl Codec<SignedConsensusMsg<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<SignedConsensusMsg<ArcContext>, Self::Error> {
        let proto = proto::SignedMessage::decode(bytes.as_ref())?;

        let signature = proto
            .signature
            .ok_or_else(|| ProtoError::missing_field::<proto::SignedMessage>("signature"))
            .and_then(decode_signature)?;

        let proto_message = proto
            .message
            .ok_or_else(|| ProtoError::missing_field::<proto::SignedMessage>("message"))?;

        match proto_message {
            proto::signed_message::Message::Proposal(proto) => {
                let proposal = Proposal::from_proto(proto)?;
                Ok(SignedConsensusMsg::Proposal(SignedProposal::new(
                    proposal, signature,
                )))
            }
            proto::signed_message::Message::Vote(vote) => {
                let vote = Vote::from_proto(vote)?;
                Ok(SignedConsensusMsg::Vote(SignedVote::new(vote, signature)))
            }
        }
    }

    fn encode(&self, msg: &SignedConsensusMsg<ArcContext>) -> Result<Bytes, Self::Error> {
        match msg {
            SignedConsensusMsg::Vote(vote) => {
                let proto = proto::SignedMessage {
                    message: Some(proto::signed_message::Message::Vote(
                        vote.message.to_proto()?,
                    )),
                    signature: Some(encode_signature(&vote.signature)),
                };
                Ok(Bytes::from(proto.encode_to_vec()))
            }
            SignedConsensusMsg::Proposal(proposal) => {
                let proto = proto::SignedMessage {
                    message: Some(proto::signed_message::Message::Proposal(
                        proposal.message.to_proto()?,
                    )),
                    signature: Some(encode_signature(&proposal.signature)),
                };
                Ok(Bytes::from(proto.encode_to_vec()))
            }
        }
    }
}

pub fn encode_round_certificate(
    certificate: &RoundCertificate<ArcContext>,
) -> Result<proto::RoundCertificate, ProtoError> {
    Ok(proto::RoundCertificate {
        height: certificate.height.as_u64(),
        round: certificate.round.as_u32().expect("round should not be nil"),
        cert_type: match certificate.cert_type {
            RoundCertificateType::Precommit => proto::RoundCertificateType::Precommit.into(),
            RoundCertificateType::Skip => proto::RoundCertificateType::Skip.into(),
        },
        signatures: certificate
            .round_signatures
            .iter()
            .map(|sig| -> Result<proto::RoundSignature, ProtoError> {
                let value_id = match sig.value_id {
                    NilOrVal::Nil => None,
                    NilOrVal::Val(value_id) => Some(value_id.to_proto()?),
                };
                Ok(proto::RoundSignature {
                    vote_type: encode_votetype(sig.vote_type).into(),
                    validator_address: Some(sig.address.to_proto()?),
                    signature: Some(encode_signature(&sig.signature)),
                    value_id,
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
    })
}

pub fn decode_round_certificate(
    certificate: proto::RoundCertificate,
) -> Result<RoundCertificate<ArcContext>, ProtoError> {
    if certificate.signatures.len() > MAX_SIGNATURES_PER_CERTIFICATE {
        return Err(ProtoError::Other(format!(
            "RoundCertificate signature count {} exceeds maximum {MAX_SIGNATURES_PER_CERTIFICATE}",
            certificate.signatures.len(),
        )));
    }

    Ok(RoundCertificate {
        height: Height::new(certificate.height),
        round: Round::new(certificate.round),
        cert_type: match proto::RoundCertificateType::try_from(certificate.cert_type)
            .map_err(|_| ProtoError::Other("Unknown RoundCertificateType".into()))?
        {
            proto::RoundCertificateType::Precommit => RoundCertificateType::Precommit,
            proto::RoundCertificateType::Skip => RoundCertificateType::Skip,
        },
        round_signatures: certificate
            .signatures
            .into_iter()
            .map(|sig| -> Result<RoundSignature<ArcContext>, ProtoError> {
                let vote_type = decode_votetype(sig.vote_type());
                let address = sig.validator_address.ok_or_else(|| {
                    ProtoError::missing_field::<proto::RoundCertificate>("validator_address")
                })?;

                let signature = sig.signature.ok_or_else(|| {
                    ProtoError::missing_field::<proto::RoundCertificate>("signature")
                })?;

                let value_id = match sig.value_id {
                    None => NilOrVal::Nil,
                    Some(value_id) => NilOrVal::Val(ValueId::from_proto(value_id)?),
                };

                let signature = decode_signature(signature)?;
                let address = Address::from_proto(address)?;
                Ok(RoundSignature::new(vote_type, value_id, address, signature))
            })
            .collect::<Result<Vec<_>, _>>()?,
    })
}

impl Codec<LivenessMsg<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<LivenessMsg<ArcContext>, Self::Error> {
        check_liveness_message_limits(&bytes)?;
        let msg = proto::LivenessMessage::decode(bytes.as_ref())?;
        match msg.message {
            Some(proto::liveness_message::Message::Vote(vote)) => {
                Ok(LivenessMsg::Vote(decode_vote(vote)?))
            }
            Some(proto::liveness_message::Message::PolkaCertificate(cert)) => Ok(
                LivenessMsg::PolkaCertificate(decode_polka_certificate(cert)?),
            ),
            Some(proto::liveness_message::Message::RoundCertificate(cert)) => Ok(
                LivenessMsg::SkipRoundCertificate(decode_round_certificate(cert)?),
            ),
            None => Err(ProtoError::missing_field::<proto::LivenessMessage>(
                "message",
            )),
        }
    }

    fn encode(&self, msg: &LivenessMsg<ArcContext>) -> Result<Bytes, Self::Error> {
        match msg {
            LivenessMsg::Vote(vote) => {
                let message = encode_vote(vote)?;
                Ok(Bytes::from(
                    proto::LivenessMessage {
                        message: Some(proto::liveness_message::Message::Vote(message)),
                    }
                    .encode_to_vec(),
                ))
            }
            LivenessMsg::PolkaCertificate(cert) => {
                let message = encode_polka_certificate(cert)?;
                Ok(Bytes::from(
                    proto::LivenessMessage {
                        message: Some(proto::liveness_message::Message::PolkaCertificate(message)),
                    }
                    .encode_to_vec(),
                ))
            }
            LivenessMsg::SkipRoundCertificate(cert) => {
                let message = encode_round_certificate(cert)?;
                Ok(Bytes::from(
                    proto::LivenessMessage {
                        message: Some(proto::liveness_message::Message::RoundCertificate(message)),
                    }
                    .encode_to_vec(),
                ))
            }
        }
    }
}

impl Codec<StreamMessage<ProposalPart>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<StreamMessage<ProposalPart>, Self::Error> {
        // NOTE: stream_id length is not validated here — overall message size is already
        // bounded by libp2p gossipsub's max_transmit_size, and the exact stream_id format
        // (== 16 bytes) is enforced in PartStreamsMap::insert.
        let proto = proto::StreamMessage::decode(bytes.as_ref())?;

        let proto_content = proto
            .content
            .ok_or_else(|| ProtoError::missing_field::<proto::StreamMessage>("content"))?;

        let content = match proto_content {
            proto::stream_message::Content::Data(data) => {
                StreamContent::Data(ProposalPart::from_bytes(&data)?)
            }
            proto::stream_message::Content::Fin(_) => StreamContent::Fin,
        };

        Ok(StreamMessage {
            stream_id: StreamId::new(proto.stream_id),
            sequence: proto.sequence,
            content,
        })
    }

    fn encode(&self, msg: &StreamMessage<ProposalPart>) -> Result<Bytes, Self::Error> {
        let proto = proto::StreamMessage {
            stream_id: msg.stream_id.to_bytes(),
            sequence: msg.sequence,
            content: match &msg.content {
                StreamContent::Data(data) => {
                    Some(proto::stream_message::Content::Data(data.to_bytes()?))
                }
                StreamContent::Fin => Some(proto::stream_message::Content::Fin(true)),
            },
            salt: Bytes::copy_from_slice(&rand::random::<[u8; STREAM_MESSAGE_SALT_LEN]>()),
        };

        Ok(Bytes::from(proto.encode_to_vec()))
    }
}

// The codec is the one layer that still reads and writes the deprecated `valid_round`
// wire field; the deprecation targets its consumers.
#[allow(deprecated)]
impl Codec<ProposedValue<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<ProposedValue<ArcContext>, Self::Error> {
        let proto = proto::ProposedValue::decode(bytes.as_ref())?;

        let proposer = proto
            .proposer
            .ok_or_else(|| ProtoError::missing_field::<proto::ProposedValue>("proposer"))?;

        let value = proto
            .value
            .ok_or_else(|| ProtoError::missing_field::<proto::ProposedValue>("value"))?;

        let height = Height::new(proto.height);
        let round = Round::new(proto.round);

        if let Some(valid_round) = proto.valid_round {
            debug!(
                %height, %round, valid_round,
                "Unexpected non-nil deprecated valid_round field on proposed value",
            );
        }

        Ok(ProposedValue {
            height,
            round,
            valid_round: Round::Nil,
            proposer: Address::from_proto(proposer)?,
            value: Value::from_proto(value)?,
            validity: Validity::from_bool(proto.validity),
        })
    }

    fn encode(&self, msg: &ProposedValue<ArcContext>) -> Result<Bytes, Self::Error> {
        let proto = proto::ProposedValue {
            height: msg.height.as_u64(),
            round: msg
                .round
                .as_u32()
                .expect("round is always Some in a valid proposal"),
            valid_round: msg.valid_round.as_u32(),
            proposer: Some(msg.proposer.to_proto()?),
            value: Some(msg.value.to_proto()?),
            validity: msg.validity.to_bool(),
        };

        Ok(Bytes::from(proto.encode_to_vec()))
    }
}

impl Codec<PolkaCertificate<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<PolkaCertificate<ArcContext>, Self::Error> {
        check_polka_certificate_limits(&bytes)?;
        let proto = proto::PolkaCertificate::decode(bytes.as_ref())?;
        decode_polka_certificate(proto)
    }

    fn encode(&self, msg: &PolkaCertificate<ArcContext>) -> Result<Bytes, Self::Error> {
        let proto = encode_polka_certificate(msg)?;
        Ok(Bytes::from(proto.encode_to_vec()))
    }
}

impl Codec<sync::Status<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<sync::Status<ArcContext>, Self::Error> {
        let proto = proto::Status::decode(bytes.as_ref())?;

        let proto_peer_id = proto
            .peer_id
            .ok_or_else(|| ProtoError::missing_field::<proto::Status>("peer_id"))?;

        Ok(sync::Status {
            peer_id: PeerId::from_bytes(proto_peer_id.id.as_ref())
                .map_err(|e| ProtoError::Other(format!("Invalid peer ID: {e}")))?,
            tip_height: Height::new(proto.height),
            history_min_height: Height::new(proto.earliest_height),
        })
    }

    fn encode(&self, msg: &sync::Status<ArcContext>) -> Result<Bytes, Self::Error> {
        let proto = proto::Status {
            peer_id: Some(proto::PeerId {
                id: Bytes::from(msg.peer_id.to_bytes()),
            }),
            height: msg.tip_height.as_u64(),
            earliest_height: msg.history_min_height.as_u64(),
        };

        Ok(Bytes::from(proto.encode_to_vec()))
    }
}

impl Codec<sync::Request<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<sync::Request<ArcContext>, Self::Error> {
        let proto = proto::SyncRequest::decode(bytes.as_ref())?;
        let request = proto
            .request
            .ok_or_else(|| ProtoError::missing_field::<proto::SyncRequest>("request"))?;

        match request {
            proto::sync_request::Request::ValueRequest(req) => Ok(sync::Request::ValueRequest(
                sync::ValueRequest::new(Height::new(req.range_start)..=Height::new(req.range_end)),
            )),
        }
    }

    fn encode(&self, msg: &sync::Request<ArcContext>) -> Result<Bytes, Self::Error> {
        let proto = match msg {
            sync::Request::ValueRequest(req) => proto::SyncRequest {
                request: Some(proto::sync_request::Request::ValueRequest(
                    proto::ValueRequest {
                        range_start: req.range.start().as_u64(),
                        range_end: req.range.end().as_u64(),
                    },
                )),
            },
        };

        Ok(Bytes::from(proto.encode_to_vec()))
    }
}

impl Codec<sync::Response<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<sync::Response<ArcContext>, Self::Error> {
        check_sync_response_limits(&bytes)?;
        decode_sync_response(proto::SyncResponse::decode(bytes)?)
    }

    fn encode(&self, response: &sync::Response<ArcContext>) -> Result<Bytes, Self::Error> {
        encode_sync_response(response).map(|proto| proto.encode_to_vec().into())
    }
}

impl HasEncodedLen<sync::Response<ArcContext>> for ProtobufCodec {
    fn encoded_len(&self, response: &sync::Response<ArcContext>) -> Result<usize, Self::Error> {
        let proto = encode_sync_response(response)?;
        Ok(proto.encoded_len())
    }
}

pub fn decode_sync_response(
    proto_response: proto::SyncResponse,
) -> Result<sync::Response<ArcContext>, ProtoError> {
    let response = proto_response
        .response
        .ok_or_else(|| ProtoError::missing_field::<proto::SyncResponse>("messages"))?;

    let response = match response {
        proto::sync_response::Response::ValueResponse(value_response) => {
            if value_response.values.len() > MAX_SYNC_VALUES {
                return Err(ProtoError::Other(format!(
                    "ValueResponse value count {} exceeds maximum {MAX_SYNC_VALUES}",
                    value_response.values.len(),
                )));
            }
            sync::Response::ValueResponse(sync::ValueResponse::new(
                Height::new(value_response.start_height),
                value_response
                    .values
                    .into_iter()
                    .map(decode_synced_value)
                    .collect::<Result<Vec<_>, _>>()?,
            ))
        }
    };

    Ok(response)
}

pub fn encode_sync_response(
    response: &sync::Response<ArcContext>,
) -> Result<proto::SyncResponse, ProtoError> {
    let proto = match response {
        sync::Response::ValueResponse(value_response) => proto::SyncResponse {
            response: Some(proto::sync_response::Response::ValueResponse(
                proto::ValueResponse {
                    start_height: value_response.start_height.as_u64(),
                    values: value_response
                        .values
                        .iter()
                        .map(encode_synced_value)
                        .collect::<Result<Vec<_>, _>>()?,
                },
            )),
        },
    };

    Ok(proto)
}

pub fn encode_synced_value(
    synced_value: &sync::RawDecidedValue<ArcContext>,
) -> Result<proto::SyncedValue, ProtoError> {
    let certificate = encode_sync_commit_certificate(&synced_value.certificate)?;

    Ok(proto::SyncedValue {
        value_bytes: synced_value.value_bytes.clone(),
        certificate: Some(certificate),
    })
}

pub fn decode_synced_value(
    proto: proto::SyncedValue,
) -> Result<sync::RawDecidedValue<ArcContext>, ProtoError> {
    let proto_certificate = proto
        .certificate
        .ok_or_else(|| ProtoError::missing_field::<proto::SyncedValue>("certificate"))?;

    let certificate = decode_sync_commit_certificate(proto_certificate)?;

    Ok(sync::RawDecidedValue {
        value_bytes: proto.value_bytes,
        certificate,
    })
}

pub(crate) fn encode_polka_certificate(
    polka_certificate: &PolkaCertificate<ArcContext>,
) -> Result<proto::PolkaCertificate, ProtoError> {
    Ok(proto::PolkaCertificate {
        height: polka_certificate.height.as_u64(),
        round: polka_certificate
            .round
            .as_u32()
            .expect("round should not be nil"),
        value_id: Some(polka_certificate.value_id.to_proto()?),
        signatures: polka_certificate
            .polka_signatures
            .iter()
            .map(|sig| -> Result<proto::PolkaSignature, ProtoError> {
                let address = sig.address.to_proto()?;
                let signature = encode_signature(&sig.signature);
                Ok(proto::PolkaSignature {
                    validator_address: Some(address),
                    signature: Some(signature),
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
    })
}

pub(crate) fn decode_polka_certificate(
    certificate: proto::PolkaCertificate,
) -> Result<PolkaCertificate<ArcContext>, ProtoError> {
    if certificate.signatures.len() > MAX_SIGNATURES_PER_CERTIFICATE {
        return Err(ProtoError::Other(format!(
            "PolkaCertificate signature count {} exceeds maximum {MAX_SIGNATURES_PER_CERTIFICATE}",
            certificate.signatures.len(),
        )));
    }

    let value_id = certificate
        .value_id
        .ok_or_else(|| ProtoError::missing_field::<proto::PolkaCertificate>("value_id"))
        .and_then(ValueId::from_proto)?;

    Ok(PolkaCertificate {
        height: Height::new(certificate.height),
        round: Round::new(certificate.round),
        value_id,
        polka_signatures: certificate
            .signatures
            .into_iter()
            .map(|sig| -> Result<PolkaSignature<ArcContext>, ProtoError> {
                let address = sig.validator_address.ok_or_else(|| {
                    ProtoError::missing_field::<proto::PolkaCertificate>("validator_address")
                })?;
                let signature = sig.signature.ok_or_else(|| {
                    ProtoError::missing_field::<proto::PolkaCertificate>("signature")
                })?;
                let signature = decode_signature(signature)?;
                let address = Address::from_proto(address)?;
                Ok(PolkaSignature::new(address, signature))
            })
            .collect::<Result<Vec<_>, _>>()?,
    })
}

pub fn decode_store_commit_certificate(
    proto: proto::store::CommitCertificate,
) -> Result<StoredCommitCertificate, ProtoError> {
    if proto
        .signatures
        .iter()
        .any(|signature| signature.extension.is_some())
    {
        return Err(ProtoError::Other(
            "Stored CommitCertificate signatures must not contain vote extensions".to_owned(),
        ));
    }

    let certificate = decode_commit_certificate_fields(
        proto.height,
        proto.round,
        proto.value_id,
        proto.signatures,
    )?;

    let certificate_type = CommitCertificateType::from(proto.extended);
    let proposer = proto.proposer.map(Address::from_proto).transpose()?;

    Ok(StoredCommitCertificate {
        certificate,
        certificate_type,
        proposer,
    })
}

pub fn encode_store_commit_certificate(
    certificate: &StoredCommitCertificate,
) -> Result<proto::store::CommitCertificate, ProtoError> {
    let StoredCommitCertificate {
        certificate,
        certificate_type,
        proposer,
    } = certificate;

    Ok(proto::store::CommitCertificate {
        height: certificate.height.as_u64(),
        round: certificate.round.as_u32().expect("round should not be nil"),
        value_id: Some(certificate.value_id.to_proto()?),
        signatures: encode_commit_signatures(&certificate.commit_signatures)?,
        proposer: proposer.map(|p| p.to_proto()).transpose()?,
        extended: certificate_type.as_bool(),
    })
}

pub fn decode_sync_commit_certificate(
    certificate: proto::sync::CommitCertificate,
) -> Result<ExtendedCommitCertificate<ArcContext>, ProtoError> {
    if certificate.signatures.len() > MAX_SIGNATURES_PER_CERTIFICATE {
        return Err(ProtoError::Other(format!(
            "ExtendedCommitCertificate signature count {} exceeds maximum {MAX_SIGNATURES_PER_CERTIFICATE}",
            certificate.signatures.len(),
        )));
    }

    let value_id = certificate
        .value_id
        .ok_or_else(|| ProtoError::missing_field::<proto::sync::CommitCertificate>("value_id"))
        .and_then(ValueId::from_proto)?;

    let commit_signatures = certificate
        .signatures
        .into_iter()
        .map(
            |sig| -> Result<ExtendedCommitSignature<ArcContext>, ProtoError> {
                let address = sig.validator_address.ok_or_else(|| {
                    ProtoError::missing_field::<proto::sync::CommitSignature>("validator_address")
                })?;
                let signature = sig.signature.ok_or_else(|| {
                    ProtoError::missing_field::<proto::sync::CommitSignature>("signature")
                })?;
                let extension = sig.extension.map(decode_extension).transpose()?;
                Ok(ExtendedCommitSignature::new(
                    Address::from_proto(address)?,
                    decode_signature(signature)?,
                    extension,
                ))
            },
        )
        .collect::<Result<Vec<_>, _>>()?;

    Ok(ExtendedCommitCertificate {
        height: Height::new(certificate.height),
        round: Round::new(certificate.round),
        value_id,
        commit_signatures,
    })
}

pub fn encode_sync_commit_certificate(
    certificate: &ExtendedCommitCertificate<ArcContext>,
) -> Result<proto::sync::CommitCertificate, ProtoError> {
    Ok(proto::sync::CommitCertificate {
        height: certificate.height.as_u64(),
        round: certificate.round.as_u32().expect("round should not be nil"),
        value_id: Some(certificate.value_id.to_proto()?),
        signatures: certificate
            .commit_signatures
            .iter()
            .map(|sig| -> Result<proto::sync::CommitSignature, ProtoError> {
                Ok(proto::sync::CommitSignature {
                    validator_address: Some(sig.address.to_proto()?),
                    signature: Some(encode_signature(&sig.signature)),
                    extension: sig.extension.as_ref().map(encode_extension).transpose()?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
    })
}

fn decode_commit_certificate_fields(
    height: u64,
    round: u32,
    value_id: Option<proto::ValueId>,
    signatures: Vec<proto::sync::CommitSignature>,
) -> Result<CommitCertificate<ArcContext>, ProtoError> {
    if signatures.len() > MAX_SIGNATURES_PER_CERTIFICATE {
        return Err(ProtoError::Other(format!(
            "CommitCertificate signature count {} exceeds maximum {MAX_SIGNATURES_PER_CERTIFICATE}",
            signatures.len(),
        )));
    }

    let value_id = value_id
        .ok_or_else(|| ProtoError::missing_field::<proto::sync::CommitCertificate>("value_id"))
        .and_then(ValueId::from_proto)?;

    let commit_signatures = signatures
        .into_iter()
        .map(|sig| -> Result<CommitSignature<ArcContext>, ProtoError> {
            let address = sig.validator_address.ok_or_else(|| {
                ProtoError::missing_field::<proto::sync::CommitSignature>("validator_address")
            })?;
            let signature = sig.signature.ok_or_else(|| {
                ProtoError::missing_field::<proto::sync::CommitSignature>("signature")
            })?;
            let signature = decode_signature(signature)?;
            let address = Address::from_proto(address)?;
            Ok(CommitSignature::new(address, signature))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(CommitCertificate {
        height: Height::new(height),
        round: Round::new(round),
        value_id,
        commit_signatures,
    })
}

fn encode_commit_signatures(
    commit_signatures: &[CommitSignature<ArcContext>],
) -> Result<Vec<proto::sync::CommitSignature>, ProtoError> {
    commit_signatures
        .iter()
        .map(|sig| -> Result<proto::sync::CommitSignature, ProtoError> {
            let address = sig.address.to_proto()?;
            let signature = encode_signature(&sig.signature);
            Ok(proto::sync::CommitSignature {
                validator_address: Some(address),
                signature: Some(signature),
                extension: None,
            })
        })
        .collect()
}

pub fn decode_extension(ext: proto::Extension) -> Result<SignedExtension<ArcContext>, ProtoError> {
    let signature = ext
        .signature
        .ok_or_else(|| ProtoError::missing_field::<proto::Extension>("signature"))
        .and_then(decode_signature)?;

    Ok(SignedExtension::new(ext.data, signature))
}

pub fn encode_extension(ext: &SignedExtension<ArcContext>) -> Result<proto::Extension, ProtoError> {
    Ok(proto::Extension {
        data: ext.message.clone(),
        signature: Some(encode_signature(&ext.signature)),
    })
}

pub fn encode_vote(vote: &SignedVote<ArcContext>) -> Result<proto::SignedMessage, ProtoError> {
    Ok(proto::SignedMessage {
        message: Some(proto::signed_message::Message::Vote(
            vote.message.to_proto()?,
        )),
        signature: Some(encode_signature(&vote.signature)),
    })
}

pub fn decode_vote(msg: proto::SignedMessage) -> Result<SignedVote<ArcContext>, ProtoError> {
    let signature = msg
        .signature
        .ok_or_else(|| ProtoError::missing_field::<proto::SignedMessage>("signature"))?;

    let vote = match msg.message {
        Some(proto::signed_message::Message::Vote(v)) => Ok(v),
        _ => Err(ProtoError::Other(
            "Invalid message type: not a vote".to_string(),
        )),
    }?;

    let signature = decode_signature(signature)?;
    let vote = Vote::from_proto(vote)?;
    Ok(SignedVote::new(vote, signature))
}

pub fn encode_signature(signature: &Signature) -> proto::Signature {
    proto::Signature {
        bytes: Bytes::copy_from_slice(signature.to_bytes().as_ref()),
    }
}

pub fn decode_signature(signature: proto::Signature) -> Result<Signature, ProtoError> {
    let bytes = <[u8; 64]>::try_from(signature.bytes.as_ref())
        .map_err(|_| ProtoError::Other("Invalid signature length".to_string()))?;
    Ok(Signature::from_bytes(bytes))
}

impl Codec<ValidatorProof<ArcContext>> for ProtobufCodec {
    type Error = ProtoError;

    fn decode(&self, bytes: Bytes) -> Result<ValidatorProof<ArcContext>, Self::Error> {
        let proto = proto::ValidatorProof::decode(bytes.as_ref())?;
        let signature = proto
            .signature
            .ok_or_else(|| ProtoError::missing_field::<proto::ValidatorProof>("signature"))?;
        let signature = decode_signature(signature)?;

        Ok(ValidatorProof::new(
            proto.public_key.to_vec(),
            proto.peer_id.to_vec(),
            signature,
        ))
    }

    fn encode(&self, msg: &ValidatorProof<ArcContext>) -> Result<Bytes, Self::Error> {
        let proto = proto::ValidatorProof {
            public_key: Bytes::from(msg.public_key.clone()),
            peer_id: Bytes::from(msg.peer_id.clone()),
            signature: Some(encode_signature(&msg.signature)),
        };
        Ok(Bytes::from(proto.encode_to_vec()))
    }
}

pub fn decode_proposal_parts(
    proposal_parts: proto::ProposalParts,
) -> Result<ProposalParts, ProtoError> {
    ProposalParts::from_proto(proposal_parts)
}

pub fn encode_proposal_parts(
    proposal_parts: &ProposalParts,
) -> Result<proto::ProposalParts, ProtoError> {
    ProposalParts::to_proto(proposal_parts)
}

pub fn encode_signed_proposal(
    proposal: &SignedProposal<ArcContext>,
) -> Result<proto::SignedMessage, ProtoError> {
    Ok(proto::SignedMessage {
        message: Some(proto::signed_message::Message::Proposal(
            proposal.message.to_proto()?,
        )),
        signature: Some(encode_signature(&proposal.signature)),
    })
}

pub fn decode_signed_proposal(
    msg: proto::SignedMessage,
) -> Result<SignedProposal<ArcContext>, ProtoError> {
    let signature = msg
        .signature
        .ok_or_else(|| ProtoError::missing_field::<proto::SignedMessage>("signature"))?;

    let proposal = match msg.message {
        Some(proto::signed_message::Message::Proposal(p)) => Ok(p),
        _ => Err(ProtoError::Other(
            "Invalid message type: not a proposal".to_string(),
        )),
    }?;

    let signature = decode_signature(signature)?;
    let proposal = Proposal::from_proto(proposal)?;
    Ok(SignedProposal::new(proposal, signature))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, BlockHash, Height};
    use malachitebft_core_types::{NilOrVal, Round, RoundSignature, VoteType};
    use malachitebft_signing_ed25519::Signature;

    #[test]
    fn test_round_certificate_encode_decode() {
        // Create test data
        let height = Height::new(1);
        let round = Round::new(2);
        let address = Address::new([1; 20]);
        let signature = Signature::from_bytes([2; 64]);
        let cert_type = RoundCertificateType::Skip;

        // Create a round signature
        let round_sig = RoundSignature::new(VoteType::Prevote, NilOrVal::Nil, address, signature);

        // Create the round certificate
        let certificate = RoundCertificate {
            height,
            round,
            cert_type,
            round_signatures: vec![round_sig],
        };

        // Encode the certificate
        let encoded = encode_round_certificate(&certificate).unwrap();

        // Decode the certificate
        let decoded = decode_round_certificate(encoded).unwrap();

        // Verify the decoded data matches the original
        assert_eq!(decoded.height, certificate.height);
        assert_eq!(decoded.round, certificate.round);
        assert_eq!(
            decoded.round_signatures.len(),
            certificate.round_signatures.len()
        );

        // Verify the signature details
        let decoded_sig = &decoded.round_signatures[0];
        let original_sig = &certificate.round_signatures[0];
        assert_eq!(decoded_sig.vote_type, original_sig.vote_type);
        assert_eq!(decoded_sig.value_id, original_sig.value_id);
        assert_eq!(decoded_sig.address, original_sig.address);
        assert_eq!(
            decoded_sig.signature.to_bytes(),
            original_sig.signature.to_bytes()
        );
    }

    #[test]
    fn test_extended_commit_certificate_encode_decode() {
        let certificate = ExtendedCommitCertificate {
            height: Height::new(1),
            round: Round::new(2),
            value_id: ValueId::new(BlockHash::repeat_byte(3)),
            commit_signatures: vec![ExtendedCommitSignature::new(
                Address::new([4; 20]),
                Signature::from_bytes([5; 64]),
                Some(SignedExtension::new(
                    Bytes::from_static(b"extension"),
                    Signature::from_bytes([6; 64]),
                )),
            )],
        };

        let encoded = encode_sync_commit_certificate(&certificate).unwrap();
        let decoded = decode_sync_commit_certificate(encoded).unwrap();

        assert_eq!(decoded, certificate);
    }

    #[test]
    fn test_extended_commit_certificate_decodes_without_extensions() {
        let legacy = proto::sync::CommitCertificate {
            height: 1,
            round: 2,
            value_id: Some(proto::ValueId {
                block_hash: Bytes::from(vec![3; 32]),
            }),
            signatures: vec![proto::sync::CommitSignature {
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![4; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![5; 64]),
                }),
                extension: None,
            }],
        };

        // An unset optional field omits tag 3, matching bytes from the schema before it existed.
        let encoded = legacy.encode_to_vec();
        let proto = proto::sync::CommitCertificate::decode(encoded.as_slice()).unwrap();
        let decoded = decode_sync_commit_certificate(proto).unwrap();

        assert_eq!(decoded.commit_signatures.len(), 1);
        assert!(decoded.commit_signatures[0].extension.is_none());
    }

    #[test]
    fn test_validator_proof_encode_decode() {
        use malachitebft_core_types::ValidatorProof;

        let codec = ProtobufCodec;

        let public_key = vec![0x01; 32];
        let peer_id = vec![0x02; 38];
        let signature = Signature::from_bytes([0x03; 64]);

        let proof =
            ValidatorProof::<ArcContext>::new(public_key.clone(), peer_id.clone(), signature);

        let encoded = codec.encode(&proof).expect("encoding should succeed");
        let decoded: ValidatorProof<ArcContext> =
            codec.decode(encoded).expect("decoding should succeed");

        assert_eq!(decoded.public_key, public_key);
        assert_eq!(decoded.peer_id, peer_id);
        assert_eq!(decoded.signature.to_bytes(), signature.to_bytes());
    }

    #[test]
    fn test_validator_proof_decode_missing_signature_fails() {
        use prost::Message;

        let codec = ProtobufCodec;

        // Create a proto message with no signature field
        let proto_without_sig = proto::ValidatorProof {
            public_key: Bytes::from(vec![0x01; 32]),
            peer_id: Bytes::from(vec![0x02; 38]),
            signature: None,
        };

        let encoded = Bytes::from(proto_without_sig.encode_to_vec());
        let result: Result<ValidatorProof<ArcContext>, _> = codec.decode(encoded);

        assert!(
            result.is_err(),
            "decoding should fail when signature is missing"
        );
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("signature"),
            "error should mention missing signature field"
        );
    }

    #[test]
    fn test_decode_sync_status_with_invalid_peer_id_returns_error() {
        use prost::Message;

        let codec = ProtobufCodec;

        // Valid protobuf Status with peer_id bytes that are not a valid multihash.
        let proto_msg = proto::Status {
            peer_id: Some(proto::PeerId {
                id: Bytes::from(vec![0xFF, 0xFF, 0xFF]),
            }),
            height: 1,
            earliest_height: 0,
        };

        let encoded = Bytes::from(proto_msg.encode_to_vec());
        let result: Result<sync::Status<ArcContext>, _> = codec.decode(encoded);

        assert!(
            result.is_err(),
            "decoding a sync::Status with invalid peer_id bytes must return Err, not panic"
        );
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("Invalid peer ID"),
            "error should mention invalid peer ID, got: {err}"
        );
    }

    #[test]
    fn test_store_commit_certificate_rejects_vote_extensions() {
        let certificate = proto::store::CommitCertificate {
            height: 1,
            round: 0,
            value_id: Some(proto::ValueId {
                block_hash: Bytes::from(vec![0u8; 32]),
            }),
            signatures: vec![proto::sync::CommitSignature {
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
                extension: Some(proto::Extension {
                    data: Bytes::from_static(b"extension"),
                    signature: Some(proto::Signature {
                        bytes: Bytes::from(vec![0u8; 64]),
                    }),
                }),
            }],
            proposer: None,
            extended: None,
        };

        let result = decode_store_commit_certificate(certificate);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("vote extensions"));
    }

    #[test]
    fn test_extended_commit_certificate_rejects_excessive_signatures() {
        let oversized: Vec<proto::sync::CommitSignature> = (0..MAX_SIGNATURES_PER_CERTIFICATE + 1)
            .map(|_| proto::sync::CommitSignature {
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
                extension: None,
            })
            .collect();

        let certificate = proto::sync::CommitCertificate {
            height: 1,
            round: 0,
            value_id: Some(proto::ValueId {
                block_hash: Bytes::from(vec![0u8; 32]),
            }),
            signatures: oversized,
        };

        let result = decode_sync_commit_certificate(certificate);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"));
    }

    #[test]
    fn test_commit_certificate_rejects_excessive_signatures() {
        let oversized: Vec<proto::sync::CommitSignature> = (0..MAX_SIGNATURES_PER_CERTIFICATE + 1)
            .map(|_| proto::sync::CommitSignature {
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
                extension: None,
            })
            .collect();

        let result = decode_commit_certificate_fields(
            1,
            0,
            Some(proto::ValueId {
                block_hash: Bytes::from(vec![0u8; 32]),
            }),
            oversized,
        );

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"),);
    }

    #[test]
    fn test_polka_certificate_rejects_excessive_signatures() {
        let oversized: Vec<proto::PolkaSignature> = (0..MAX_SIGNATURES_PER_CERTIFICATE + 1)
            .map(|_| proto::PolkaSignature {
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
            })
            .collect();

        let cert = proto::PolkaCertificate {
            height: 1,
            round: 0,
            value_id: Some(proto::ValueId {
                block_hash: Bytes::from(vec![0u8; 32]),
            }),
            signatures: oversized,
        };

        let result = decode_polka_certificate(cert);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"),);
    }

    #[test]
    fn test_round_certificate_rejects_excessive_signatures() {
        let oversized: Vec<proto::RoundSignature> = (0..MAX_SIGNATURES_PER_CERTIFICATE + 1)
            .map(|_| proto::RoundSignature {
                vote_type: 0,
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
                value_id: None,
            })
            .collect();

        let cert = proto::RoundCertificate {
            height: 1,
            round: 0,
            cert_type: 0,
            signatures: oversized,
        };

        let result = decode_round_certificate(cert);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"),);
    }

    #[test]
    fn test_value_response_rejects_excessive_values() {
        let oversized: Vec<proto::SyncedValue> = (0..MAX_SYNC_VALUES + 1)
            .map(|_| proto::SyncedValue {
                value_bytes: Bytes::new(),
                certificate: Some(proto::sync::CommitCertificate {
                    height: 1,
                    round: 0,
                    value_id: Some(proto::ValueId {
                        block_hash: Bytes::from(vec![0u8; 32]),
                    }),
                    signatures: vec![],
                }),
            })
            .collect();

        let proto_response = proto::SyncResponse {
            response: Some(proto::sync_response::Response::ValueResponse(
                proto::ValueResponse {
                    start_height: 1,
                    values: oversized,
                },
            )),
        };

        let result = decode_sync_response(proto_response);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"),);
    }

    #[test]
    fn test_commit_certificate_accepts_max_signatures() {
        let at_limit: Vec<proto::sync::CommitSignature> = (0..MAX_SIGNATURES_PER_CERTIFICATE)
            .map(|_| proto::sync::CommitSignature {
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
                extension: None,
            })
            .collect();

        let result = decode_commit_certificate_fields(
            1,
            0,
            Some(proto::ValueId {
                block_hash: Bytes::from(vec![0u8; 32]),
            }),
            at_limit,
        );

        assert!(result.is_ok());
    }

    #[test]
    fn test_polka_certificate_accepts_max_signatures() {
        let at_limit: Vec<proto::PolkaSignature> = (0..MAX_SIGNATURES_PER_CERTIFICATE)
            .map(|_| proto::PolkaSignature {
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
            })
            .collect();

        let cert = proto::PolkaCertificate {
            height: 1,
            round: 0,
            value_id: Some(proto::ValueId {
                block_hash: Bytes::from(vec![0u8; 32]),
            }),
            signatures: at_limit,
        };

        assert!(decode_polka_certificate(cert).is_ok());
    }

    #[test]
    fn test_round_certificate_accepts_max_signatures() {
        let at_limit: Vec<proto::RoundSignature> = (0..MAX_SIGNATURES_PER_CERTIFICATE)
            .map(|_| proto::RoundSignature {
                vote_type: 0,
                validator_address: Some(proto::Address {
                    value: Bytes::from(vec![0u8; 20]),
                }),
                signature: Some(proto::Signature {
                    bytes: Bytes::from(vec![0u8; 64]),
                }),
                value_id: None,
            })
            .collect();

        let cert = proto::RoundCertificate {
            height: 1,
            round: 0,
            cert_type: 0,
            signatures: at_limit,
        };

        assert!(decode_round_certificate(cert).is_ok());
    }

    #[test]
    fn test_value_response_accepts_max_values() {
        let at_limit: Vec<proto::SyncedValue> = (0..MAX_SYNC_VALUES)
            .map(|_| proto::SyncedValue {
                value_bytes: Bytes::new(),
                certificate: Some(proto::sync::CommitCertificate {
                    height: 1,
                    round: 0,
                    value_id: Some(proto::ValueId {
                        block_hash: Bytes::from(vec![0u8; 32]),
                    }),
                    signatures: vec![],
                }),
            })
            .collect();

        let proto_response = proto::SyncResponse {
            response: Some(proto::sync_response::Response::ValueResponse(
                proto::ValueResponse {
                    start_height: 1,
                    values: at_limit,
                },
            )),
        };

        assert!(decode_sync_response(proto_response).is_ok());
    }

    #[test]
    #[allow(deprecated)] // exercises the deprecated valid_round wire field on purpose
    fn proposed_value_decode_pins_valid_round_to_nil() {
        let codec = ProtobufCodec;

        for valid_round in [None, Some(0), Some(1), Some(u32::MAX)] {
            let proto_value = proto::ProposedValue {
                height: 4,
                round: 2,
                valid_round,
                proposer: Some(Address::new([1u8; 20]).to_proto().unwrap()),
                value: Some(Value::new(BlockHash::from([2u8; 32])).to_proto().unwrap()),
                validity: true,
            };

            let bytes = Bytes::from(proto_value.encode_to_vec());
            let decoded: ProposedValue<ArcContext> = codec.decode(bytes).unwrap();

            assert_eq!(
                decoded.valid_round,
                Round::Nil,
                "valid_round {valid_round:?} must decode as nil"
            );
            assert_eq!(decoded.round, Round::new(2));
        }
    }

    #[test]
    #[allow(deprecated)] // asserts the deprecated valid_round wire field stays unset
    fn proposed_value_encode_omits_valid_round() {
        let codec = ProtobufCodec;

        let value = ProposedValue::<ArcContext> {
            height: Height::new(4),
            round: Round::new(2),
            valid_round: Round::Nil,
            proposer: Address::new([1u8; 20]),
            value: Value::new(BlockHash::from([2u8; 32])),
            validity: Validity::Valid,
        };

        let bytes = codec.encode(&value).unwrap();
        let proto_value = proto::ProposedValue::decode(bytes.as_ref()).unwrap();

        assert_eq!(proto_value.valid_round, None);
    }

    /// Each empty element encodes as 2 bytes (key + zero length), so this fills ~4 MiB,
    /// the gossip message cap.
    const OVERSIZED_ELEMENT_COUNT: usize = 2 * 1024 * 1024;

    /// A key with wire type 7, which no protobuf decoder accepts.
    const CORRUPT_KEY: u8 = 0x07;

    /// A repeated field that is bounded on the wire, with the codec entry point guarding it.
    struct BoundedField {
        case: &'static str,
        limit: RepeatedFieldLimit,
        /// Encodes a message whose bounded field holds `n` valid elements.
        encode: fn(usize) -> Bytes,
        /// Encodes a message far over the limit that ends in a corrupt key.
        encode_oversized: fn() -> Bytes,
        /// Encodes `n` elements as two halves that `prost` merges into one field.
        encode_merged: fn(usize) -> Bytes,
        /// Counts the bounded field's elements after a plain `prost` decode.
        decoded_len: fn(&[u8]) -> usize,
        check_limits: fn(&[u8]) -> Result<(), ProtoError>,
        decode: fn(Bytes) -> Result<(), ProtoError>,
    }

    const BOUNDED_FIELDS: &[BoundedField] = &[
        BoundedField {
            case: "liveness polka certificate",
            limit: POLKA_CERTIFICATE_SIGNATURES,
            encode: liveness_polka_certificate,
            encode_oversized: oversized_liveness_polka_certificate,
            encode_merged: |n| merged(liveness_polka_certificate, n),
            decoded_len: liveness_certificate_len,
            check_limits: check_liveness_message_limits,
            decode: decode_liveness_message,
        },
        BoundedField {
            case: "liveness round certificate",
            limit: ROUND_CERTIFICATE_SIGNATURES,
            encode: liveness_round_certificate,
            encode_oversized: oversized_liveness_round_certificate,
            encode_merged: |n| merged(liveness_round_certificate, n),
            decoded_len: liveness_certificate_len,
            check_limits: check_liveness_message_limits,
            decode: decode_liveness_message,
        },
        BoundedField {
            case: "standalone polka certificate",
            limit: POLKA_CERTIFICATE_SIGNATURES,
            encode: standalone_polka_certificate,
            encode_oversized: oversized_standalone_polka_certificate,
            encode_merged: |n| merged(standalone_polka_certificate, n),
            decoded_len: standalone_polka_certificate_len,
            check_limits: check_polka_certificate_limits,
            decode: decode_standalone_polka_certificate,
        },
        BoundedField {
            case: "sync response values",
            limit: SYNC_RESPONSE_VALUES,
            encode: sync_response_values,
            encode_oversized: oversized_sync_response_values,
            encode_merged: |n| merged(sync_response_values, n),
            decoded_len: sync_response_values_len,
            check_limits: check_sync_response_limits,
            decode: decode_sync_response_bytes,
        },
        BoundedField {
            case: "sync response extended commit certificate",
            limit: EXTENDED_COMMIT_CERTIFICATE_SIGNATURES,
            encode: sync_response_commit_signatures,
            encode_oversized: oversized_sync_response_commit_signatures,
            encode_merged: merged_sync_response_commit_signatures,
            decoded_len: sync_response_commit_signatures_len,
            check_limits: check_sync_response_limits,
            decode: decode_sync_response_bytes,
        },
    ];

    fn proto_address() -> proto::Address {
        proto::Address {
            value: Bytes::from(vec![0u8; 20]),
        }
    }

    fn proto_signature() -> proto::Signature {
        proto::Signature {
            bytes: Bytes::from(vec![0u8; 64]),
        }
    }

    fn proto_value_id() -> proto::ValueId {
        proto::ValueId {
            block_hash: Bytes::from(vec![0u8; 32]),
        }
    }

    fn polka_certificate(signatures: usize) -> proto::PolkaCertificate {
        let signature = proto::PolkaSignature {
            validator_address: Some(proto_address()),
            signature: Some(proto_signature()),
        };
        proto::PolkaCertificate {
            height: 1,
            round: 0,
            value_id: Some(proto_value_id()),
            signatures: vec![signature; signatures],
        }
    }

    fn round_certificate(signatures: usize) -> proto::RoundCertificate {
        let signature = proto::RoundSignature {
            vote_type: 0,
            validator_address: Some(proto_address()),
            signature: Some(proto_signature()),
            value_id: None,
        };
        proto::RoundCertificate {
            height: 1,
            round: 0,
            cert_type: 0,
            signatures: vec![signature; signatures],
        }
    }

    fn liveness_message(message: proto::liveness_message::Message) -> Bytes {
        proto::LivenessMessage {
            message: Some(message),
        }
        .encode_to_vec()
        .into()
    }

    fn liveness_polka_certificate(signatures: usize) -> Bytes {
        liveness_message(proto::liveness_message::Message::PolkaCertificate(
            polka_certificate(signatures),
        ))
    }

    fn liveness_round_certificate(signatures: usize) -> Bytes {
        liveness_message(proto::liveness_message::Message::RoundCertificate(
            round_certificate(signatures),
        ))
    }

    fn standalone_polka_certificate(signatures: usize) -> Bytes {
        polka_certificate(signatures).encode_to_vec().into()
    }

    fn synced_value(signatures: usize) -> proto::SyncedValue {
        let signature = proto::sync::CommitSignature {
            validator_address: Some(proto_address()),
            signature: Some(proto_signature()),
            extension: None,
        };
        proto::SyncedValue {
            value_bytes: Bytes::new(),
            certificate: Some(proto::sync::CommitCertificate {
                height: 1,
                round: 0,
                value_id: Some(proto_value_id()),
                signatures: vec![signature; signatures],
            }),
        }
    }

    fn sync_response(values: Vec<proto::SyncedValue>) -> Bytes {
        proto::SyncResponse {
            response: Some(proto::sync_response::Response::ValueResponse(
                proto::ValueResponse {
                    start_height: 1,
                    values,
                },
            )),
        }
        .encode_to_vec()
        .into()
    }

    fn sync_response_values(values: usize) -> Bytes {
        sync_response(vec![synced_value(0); values])
    }

    fn sync_response_commit_signatures(signatures: usize) -> Bytes {
        sync_response(vec![synced_value(signatures)])
    }

    fn length_delimited(tag: u32, payload: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        prost::encoding::encode_key(tag, WireType::LengthDelimited, &mut buf);
        prost::encode_length_delimiter(payload.len(), &mut buf).unwrap();
        buf.extend_from_slice(payload);
        buf
    }

    /// Empty elements of field `tag` followed by a corrupt key, so a walk that runs past the
    /// limit fails on the key rather than on the limit.
    fn oversized_repeated_field(tag: u32) -> Vec<u8> {
        let mut buf = length_delimited(tag, &[]).repeat(OVERSIZED_ELEMENT_COUNT);
        buf.push(CORRUPT_KEY);
        buf
    }

    fn oversized_liveness_polka_certificate() -> Bytes {
        length_delimited(
            LIVENESS_POLKA_CERTIFICATE_TAG,
            &oversized_repeated_field(CERTIFICATE_SIGNATURES_TAG),
        )
        .into()
    }

    fn oversized_liveness_round_certificate() -> Bytes {
        length_delimited(
            LIVENESS_ROUND_CERTIFICATE_TAG,
            &oversized_repeated_field(CERTIFICATE_SIGNATURES_TAG),
        )
        .into()
    }

    fn oversized_standalone_polka_certificate() -> Bytes {
        oversized_repeated_field(CERTIFICATE_SIGNATURES_TAG).into()
    }

    fn oversized_sync_response_values() -> Bytes {
        length_delimited(
            SYNC_RESPONSE_VALUE_RESPONSE_TAG,
            &oversized_repeated_field(VALUE_RESPONSE_VALUES_TAG),
        )
        .into()
    }

    fn oversized_sync_response_commit_signatures() -> Bytes {
        let certificate = oversized_repeated_field(CERTIFICATE_SIGNATURES_TAG);
        let synced_value = length_delimited(SYNCED_VALUE_CERTIFICATE_TAG, &certificate);
        let value_response = length_delimited(VALUE_RESPONSE_VALUES_TAG, &synced_value);
        length_delimited(SYNC_RESPONSE_VALUE_RESPONSE_TAG, &value_response).into()
    }

    /// Concatenates two encodings, which `prost` decodes as one merged message.
    fn merged(encode: fn(usize) -> Bytes, n: usize) -> Bytes {
        [encode(n / 2), encode(n.div_ceil(2))].concat().into()
    }

    /// One synced value whose certificate occurs twice, so `prost` merges the signatures.
    fn merged_sync_response_commit_signatures(n: usize) -> Bytes {
        let synced_value = [synced_value(n / 2), synced_value(n.div_ceil(2))]
            .map(|value| value.encode_to_vec())
            .concat();
        let value_response = length_delimited(VALUE_RESPONSE_VALUES_TAG, &synced_value);
        length_delimited(SYNC_RESPONSE_VALUE_RESPONSE_TAG, &value_response).into()
    }

    fn liveness_certificate_len(bytes: &[u8]) -> usize {
        match proto::LivenessMessage::decode(bytes).unwrap().message {
            Some(proto::liveness_message::Message::PolkaCertificate(certificate)) => {
                certificate.signatures.len()
            }
            Some(proto::liveness_message::Message::RoundCertificate(certificate)) => {
                certificate.signatures.len()
            }
            other => panic!("expected a certificate, got {other:?}"),
        }
    }

    fn standalone_polka_certificate_len(bytes: &[u8]) -> usize {
        proto::PolkaCertificate::decode(bytes)
            .unwrap()
            .signatures
            .len()
    }

    fn decoded_synced_values(bytes: &[u8]) -> Vec<proto::SyncedValue> {
        match proto::SyncResponse::decode(bytes).unwrap().response {
            Some(proto::sync_response::Response::ValueResponse(response)) => response.values,
            other => panic!("expected a value response, got {other:?}"),
        }
    }

    fn sync_response_values_len(bytes: &[u8]) -> usize {
        decoded_synced_values(bytes).len()
    }

    fn sync_response_commit_signatures_len(bytes: &[u8]) -> usize {
        let values = decoded_synced_values(bytes);
        let [value] = values.as_slice() else {
            panic!("expected one synced value, got {}", values.len());
        };
        value.certificate.as_ref().unwrap().signatures.len()
    }

    fn decode_liveness_message(bytes: Bytes) -> Result<(), ProtoError> {
        Codec::<LivenessMsg<ArcContext>>::decode(&ProtobufCodec, bytes).map(drop)
    }

    fn decode_standalone_polka_certificate(bytes: Bytes) -> Result<(), ProtoError> {
        Codec::<PolkaCertificate<ArcContext>>::decode(&ProtobufCodec, bytes).map(drop)
    }

    fn decode_sync_response_bytes(bytes: Bytes) -> Result<(), ProtoError> {
        Codec::<sync::Response<ArcContext>>::decode(&ProtobufCodec, bytes).map(drop)
    }

    /// Pins the error raised on the wire, which unlike the post-decode check carries no count.
    fn assert_limit_exceeded(
        case: &str,
        limit: &RepeatedFieldLimit,
        result: Result<(), ProtoError>,
    ) {
        let expected = format!("{} exceeds maximum {}", limit.name, limit.max);
        match result {
            Err(ProtoError::Other(message)) => assert_eq!(message, expected, "{case}"),
            other => panic!("{case}: expected `{expected}`, got {other:?}"),
        }
    }

    #[test]
    fn bounded_fields_accept_messages_at_the_limit() {
        for field in BOUNDED_FIELDS {
            let bytes = (field.encode)(field.limit.max);
            if let Err(e) = (field.check_limits)(&bytes) {
                panic!("{}: wire check rejected the limit: {e}", field.case);
            }
            if let Err(e) = (field.decode)(bytes) {
                panic!("{}: decode rejected the limit: {e}", field.case);
            }
        }
    }

    #[test]
    fn bounded_fields_reject_one_over_the_limit_on_the_wire() {
        for field in BOUNDED_FIELDS {
            let bytes = (field.encode)(field.limit.max.checked_add(1).unwrap());
            assert_limit_exceeded(field.case, &field.limit, (field.check_limits)(&bytes));
            assert_limit_exceeded(field.case, &field.limit, (field.decode)(bytes));
        }
    }

    #[test]
    fn bounded_fields_stop_oversized_messages_at_the_limit() {
        for field in BOUNDED_FIELDS {
            // Walking on to the corrupt key would surface a decode error instead.
            let result = (field.decode)((field.encode_oversized)());
            assert_limit_exceeded(field.case, &field.limit, result);
        }
    }

    #[test]
    fn bounded_fields_accept_merged_occurrences_at_the_limit() {
        for field in BOUNDED_FIELDS {
            let bytes = (field.encode_merged)(field.limit.max);
            if let Err(e) = (field.check_limits)(&bytes) {
                panic!("{}: wire check rejected the merged limit: {e}", field.case);
            }
            if let Err(e) = (field.decode)(bytes) {
                panic!("{}: decode rejected the merged limit: {e}", field.case);
            }
        }
    }

    #[test]
    fn bounded_field_limits_span_merged_occurrences() {
        for field in BOUNDED_FIELDS {
            let over_limit = field.limit.max.checked_add(1).unwrap();
            let bytes = (field.encode_merged)(over_limit);
            // Each half fits the limit, but `prost` merges them into one field over it.
            assert_eq!((field.decoded_len)(&bytes), over_limit, "{}", field.case);
            assert_limit_exceeded(field.case, &field.limit, (field.check_limits)(&bytes));
            assert_limit_exceeded(field.case, &field.limit, (field.decode)(bytes));
        }
    }
}

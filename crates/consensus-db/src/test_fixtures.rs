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

//! Record builders shared by the tests of the modules that encode, decode and
//! migrate them.

use alloy_rpc_types_engine::ExecutionPayloadV3;
use arbitrary::Unstructured;
use bytes::Bytes;
use malachitebft_app_channel::app::types::core::{
    CommitCertificate, CommitSignature, Round, Validity,
};

use arc_consensus_types::block::ConsensusBlock;
use arc_consensus_types::header::ArcHeaderFieldsV1;
use arc_consensus_types::payload::{ArcPayload, ArcPayloadV1, EncryptedApsStateRoot};
use arc_consensus_types::ssz::{SszBlock, SszSignature};
use arc_consensus_types::{
    signing::Signature, Address, ArcContext, CommitCertificateType, Height, ProposalData,
    ProposalFin, ProposalInit, ProposalPart, ProposalParts, StoredCommitCertificate, ValueId, B256,
};
use ssz::Encode;

use crate::versions::{ConsensusBlockVersion, ExecutionPayloadVersion};

pub(crate) fn execution_payload() -> ExecutionPayloadV3 {
    Unstructured::new(&[0xab; 1024])
        .arbitrary::<ExecutionPayloadV3>()
        .unwrap()
}

pub(crate) fn legacy_payload() -> ArcPayload {
    ArcPayload::Legacy(execution_payload())
}

pub(crate) fn v1_payload() -> ArcPayload {
    ArcPayload::V1(ArcPayloadV1::new(
        execution_payload(),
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

pub(crate) fn proposal_parts() -> ProposalParts {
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

pub(crate) fn commit_certificate() -> CommitCertificate<ArcContext> {
    let signature = Signature::from_bytes([0u8; 64]);
    let address = Address::new([0u8; 20]);
    let commit_sig = CommitSignature::new(address, signature);

    let payload = execution_payload();
    let block_hash = payload.payload_inner.payload_inner.block_hash;

    CommitCertificate {
        height: Height::new(1),
        round: Round::new(0),
        value_id: ValueId::new(block_hash),
        commit_signatures: vec![commit_sig],
    }
}

pub(crate) fn stored_commit_certificate() -> StoredCommitCertificate {
    StoredCommitCertificate {
        certificate: commit_certificate(),
        certificate_type: CommitCertificateType::Extended,
        proposer: Some(Address::new([0u8; 20])),
    }
}

pub(crate) fn consensus_block() -> ConsensusBlock {
    let signature = Signature::from_bytes([0u8; 64]);

    ConsensusBlock {
        height: Height::new(1),
        round: Round::new(0),
        valid_round: Round::Nil,
        proposer: Address::new([0u8; 20]),
        validity: Validity::Valid,
        execution_payload: legacy_payload(),
        signature: Some(signature),
    }
}

/// The decided-payloads row the v0 -> v1 step produces: a row tag over a bare execution
/// payload. The encoder writes `ExecutionPayloadVersion::V4` rows now, so this one is
/// built here rather than taken from it.
pub(crate) fn v1_decided_payload_row() -> Vec<u8> {
    let mut row = vec![ExecutionPayloadVersion::V3 as u8];
    row.extend_from_slice(&execution_payload().as_ssz_bytes());
    row
}

/// The undecided-blocks row the v0 -> v1 step produces, whose payload slot holds a bare
/// execution payload. The encoder writes `ConsensusBlockVersion::V2` rows now.
pub(crate) fn v1_block_row() -> Vec<u8> {
    let block = consensus_block();
    let data: SszBlock<ExecutionPayloadV3> = (
        block.height.as_u64(),
        block.round.as_u32(),
        block.valid_round.as_u32(),
        block.proposer.to_alloy_address(),
        block.validity.is_valid(),
        execution_payload(),
        block.signature.map(SszSignature),
    );

    let mut row = vec![ConsensusBlockVersion::V1 as u8];
    row.extend_from_slice(&data.as_ssz_bytes());
    row
}

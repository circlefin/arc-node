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

//! Shared helpers for handler unit tests.

use sha3::Digest;

use alloy_rpc_types_engine::ExecutionPayloadV3;
use arbitrary::{Arbitrary, Unstructured};
use malachitebft_app_channel::app::streaming::{StreamContent, StreamId, StreamMessage};
use malachitebft_core_types::Validity;

use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::{
    Address, BlockHash, Height, ProposalFin, ProposalInit, ProposalPart, ProposalParts, Round,
};
use arc_signer::local::{LocalSigningProvider, PrivateKey};

use crate::block::ConsensusBlock;
use crate::proposal_parts::make_proposal_parts;

/// Builds signed `ProposalParts` that assemble cleanly into a block, alongside
/// the block's self-reported hash. `seed` varies the generated payload so callers
/// can build distinct blocks for the same height and round.
pub(super) async fn signed_parts_for_single_validator(
    height: Height,
    round: Round,
    signing_key: &PrivateKey,
    seed: u8,
) -> (ProposalParts, BlockHash) {
    signed_parts_with_payload_height(height, height.as_u64(), round, signing_key, seed).await
}

/// Parts for `height` whose payload reports `payload_height` as its block
/// number. The two differ only in a test of the binding rules.
pub(super) async fn signed_parts_with_payload_height(
    height: Height,
    payload_height: u64,
    round: Round,
    signing_key: &PrivateKey,
    seed: u8,
) -> (ProposalParts, BlockHash) {
    let proposer = Address::from_public_key(&signing_key.public_key());
    let bytes = [seed; 1024];
    let mut u = Unstructured::new(&bytes);

    let mut execution_payload = ExecutionPayloadV3::arbitrary(&mut u).unwrap();
    execution_payload.payload_inner.payload_inner.block_number = payload_height;

    let block = ConsensusBlock {
        height,
        round,
        valid_round: Round::Nil,
        proposer,
        validity: Validity::Valid,
        execution_payload: ArcPayload::Legacy(execution_payload),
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

/// Builds signed `ProposalParts` with only `Init` and `Fin` (no data chunks).
/// Useful for exercising assembly-failure paths: with no data chunks the
/// reassembled bytes are empty, so `assemble_block_from_parts` finds no leading
/// `ArcPayload` version byte and fails with `InvalidByteLength`. The signature
/// over `height + round` still verifies against the signer.
pub(super) async fn signed_parts_without_data(
    height: Height,
    round: Round,
    signing_key: &PrivateKey,
) -> ProposalParts {
    let proposer = Address::from_public_key(&signing_key.public_key());
    let init = ProposalInit::new(height, round, Round::Nil, proposer);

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

/// Same data-less proposal as [`signed_parts_without_data`], but emitted as the
/// stream of [`StreamMessage`]s a peer would gossip, ready to feed through
/// `on_received_proposal_part`. The completed stream reassembles to empty bytes,
/// so `assemble_block_from_parts` finds no `ArcPayload` version byte and fails,
/// exercising the assembly-failure path.
pub(super) async fn signed_stream_without_data(
    stream_id: StreamId,
    height: Height,
    round: Round,
    signing_key: &PrivateKey,
) -> Vec<StreamMessage<ProposalPart>> {
    let proposer = Address::from_public_key(&signing_key.public_key());
    let init = ProposalInit::new(height, round, Round::Nil, proposer);

    let mut hasher = sha3::Keccak256::new();
    hasher.update(height.as_u64().to_be_bytes());
    hasher.update(round.as_i64().to_be_bytes());
    let hash = hasher.finalize().to_vec();

    let provider = LocalSigningProvider::new(signing_key.clone());
    let signature = provider.sign(&hash);

    vec![
        StreamMessage::new(
            stream_id.clone(),
            0,
            StreamContent::Data(ProposalPart::Init(init)),
        ),
        StreamMessage::new(
            stream_id.clone(),
            1,
            StreamContent::Data(ProposalPart::Fin(ProposalFin::new(signature))),
        ),
        StreamMessage::new(stream_id, 2, StreamContent::Fin),
    ]
}

// Copyright 2026 Circle Internet Group, Inc. All rights reserved.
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

use alloy_primitives::B256;
use alloy_rpc_types_engine::{
    ExecutionData, ExecutionPayload, ExecutionPayloadV3, ForkchoiceState, PayloadAttributes,
};
use alloy_rpc_types_eth::{BlockNumberOrTag, Header};
use arc_consensus_types::header::ArcHeaderFieldsV1;
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_execution_e2e::{ArcTestNode, DEFAULT_FEE_RECIPIENT};

/// Builds default payload attributes for the next block.
pub fn next_payload_attributes(parent: &Header) -> PayloadAttributes {
    PayloadAttributes {
        timestamp: parent.timestamp + 1,
        prev_randao: B256::ZERO,
        suggested_fee_recipient: DEFAULT_FEE_RECIPIENT,
        withdrawals: Some(vec![]),
        parent_beacon_block_root: Some(parent.hash),
        slot_number: None,
        target_gas_limit: None,
    }
}

/// Builds a forkchoice state where head, safe, and finalized point to the same block.
pub fn forkchoice_state(block_hash: B256) -> ForkchoiceState {
    ForkchoiceState {
        head_block_hash: block_hash,
        safe_block_hash: block_hash,
        finalized_block_hash: block_hash,
    }
}

/// Wraps stock attributes with the zero proposer, for tests that do not care about the proposer.
/// Only a chain forced to V1 commits it into the header; the default Legacy setup drops it.
pub fn build_attributes(payload_attributes: PayloadAttributes) -> Option<ArcPayloadAttributes> {
    Some(ArcPayloadAttributes::with_placeholder_proposer(
        payload_attributes,
    ))
}

/// Mutates the execution payload and recomputes the block hash.
pub fn mutate_payload(
    data: &mut ExecutionData,
    mutate: impl FnOnce(&mut ExecutionPayload),
) -> eyre::Result<()> {
    mutate(&mut data.payload);
    rehash_payload(data)
}

fn rehash_payload(data: &mut ExecutionData) -> eyre::Result<()> {
    let block_hash = data.clone().into_block_raw()?.hash_slow();
    data.payload.as_v1_mut().block_hash = block_hash;
    Ok(())
}

/// Builds one block on the canonical head and returns it as the consensus layer sees it: a
/// [`Legacy`][ArcPayload::Legacy] payload on a stock spec, or [`V1`][ArcPayload::V1] under a
/// force-V1 spec.
pub async fn build_arc_payload(node: &ArcTestNode) -> eyre::Result<ArcPayload> {
    let parent = node.get_block(BlockNumberOrTag::Latest).await?;
    let payload_attributes =
        ArcPayloadAttributes::with_placeholder_proposer(next_payload_attributes(&parent.header));
    build_arc_payload_with_attributes(node, parent.header.hash, payload_attributes).await
}

/// Builds one block with caller-supplied [`ArcPayloadAttributes`] on top of `parent_hash` and
/// returns it as an [`ArcPayload`]. Lets a test drive the Arc header fields the consensus layer
/// owns.
pub async fn build_arc_payload_with_attributes(
    node: &ArcTestNode,
    parent_hash: B256,
    payload_attributes: ArcPayloadAttributes,
) -> eyre::Result<ArcPayload> {
    let fcu_result = node
        .fork_choice_updated(forkchoice_state(parent_hash), Some(payload_attributes))
        .await?;
    let payload_id = fcu_result
        .payload_id
        .ok_or_else(|| eyre::eyre!("forkChoiceUpdated did not return a payload ID"))?;
    node.get_arc_payload(payload_id).await
}

/// Mutates the inner execution payload of an [`ArcPayload`], then rewrites its self-reported hash to
/// the canonical hash for the payload's variant, so ingress reaches the intended validation instead
/// of stopping at the hash check.
pub fn mutate_arc_payload(
    payload: &mut ArcPayload,
    mutate: impl FnOnce(&mut ExecutionPayloadV3),
) -> eyre::Result<()> {
    match payload {
        ArcPayload::Legacy(p) => mutate(p),
        ArcPayload::V1(v) => mutate(&mut v.inner),
    }
    let canonical = payload.canonical_block_hash()?;
    match payload {
        ArcPayload::Legacy(p) => p.payload_inner.payload_inner.block_hash = canonical,
        ArcPayload::V1(v) => v.inner.payload_inner.payload_inner.block_hash = canonical,
    }
    Ok(())
}

/// Mutates the Arc V1 fields of a payload, then rewrites its self-reported hash to the canonical
/// hash so ingress reaches header validation instead of stopping at the hash check. Errors if the
/// payload is Legacy.
pub fn mutate_arc_v1_fields(
    payload: &mut ArcPayload,
    mutate: impl FnOnce(&mut ArcHeaderFieldsV1),
) -> eyre::Result<()> {
    match payload {
        ArcPayload::V1(v) => mutate(&mut v.fields),
        ArcPayload::Legacy(_) => eyre::bail!("mutate_arc_v1_fields expects a V1 payload"),
    }
    let canonical = payload.canonical_block_hash()?;
    if let ArcPayload::V1(v) = payload {
        v.inner.payload_inner.payload_inner.block_hash = canonical;
    }
    Ok(())
}

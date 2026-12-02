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

//! The proposer travels from the forkchoice call into the built V1 header.
//!
//! The consensus layer owns the proposer and sends it in `ArcPayloadAttributes`. The payload
//! builder stamps it into the V1 header's `proposer` and re-seals, so the block hash commits to it.

use alloy_rpc_types_engine::PayloadStatusEnum;
use alloy_rpc_types_eth::BlockNumberOrTag;
use arc_consensus_types::header::ArcHeaderVersion;
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_consensus_types::Address;
use arc_execution_e2e::{ArcSetup, ArcTestNode};
use arc_shared::assertions::{assert_ok, assert_some};
use eyre::Result;

use super::helpers::payload::{
    build_arc_payload, build_arc_payload_with_attributes, next_payload_attributes,
};

/// The build path: the supplied proposer is stamped into the built V1 header, its block hash commits
/// to it, `engine_newPayloadV4` accepts the block, and the header adopted by forkchoice keeps it.
#[tokio::test]
async fn build_with_a_proposer_stamps_it_into_the_accepted_v1_header() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let proposer = Address::repeat_byte(0x42);
    let parent = node.get_block(BlockNumberOrTag::Latest).await?;
    let attributes = ArcPayloadAttributes::new(next_payload_attributes(&parent.header), proposer);

    let payload = build_arc_payload_with_attributes(&node, parent.header.hash, attributes).await?;
    assert_eq!(payload.header_version(), Some(ArcHeaderVersion::V1));
    assert_eq!(assert_some!(payload.fields()).proposer, proposer);
    assert_eq!(
        assert_ok!(payload.canonical_block_hash()),
        payload.block_hash()
    );

    let block_hash = payload.block_hash();
    let block_number = payload.execution_block_number();
    assert_eq!(
        node.new_payload_arc(&payload).await?,
        PayloadStatusEnum::Valid
    );

    node.adopt(block_hash).await?;
    let sealed = node.sealed_header(block_number)?;
    let fields = assert_some!(sealed.header().fields(), "the adopted header is V1");
    assert_eq!(fields.proposer, proposer);
    Ok(())
}

/// The default helper supplies the zero proposer, so the built V1 header commits to it.
#[tokio::test]
async fn build_with_the_default_helper_stamps_the_zero_proposer() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let payload = build_arc_payload(&node).await?;
    assert_eq!(payload.header_version(), Some(ArcHeaderVersion::V1));
    assert_eq!(assert_some!(payload.fields()).proposer, Address::ZERO);
    Ok(())
}

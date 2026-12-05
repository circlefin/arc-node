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

//! The sidecar params of `engine_newPayloadV4`, driven through the handler that serves the method.
//!
//! Arc unregisters reth's handler and registers its own so param 0 can be an `ArcPayload`. Every
//! param rule reth's handler applied has to be re-applied by Arc's, and only a test that goes
//! through the registered handler can tell whether it still is.

use alloy_eips::eip7685::{Requests, RequestsOrHash};
use alloy_primitives::B256;
use alloy_rpc_types_engine::PayloadStatusEnum;
use arc_consensus_types::header::ArcHeaderVersion;
use arc_execution_e2e::{ArcSetup, ArcTestNode};
use eyre::Result;

use super::helpers::payload::build_arc_payload;

/// The JSON-RPC error code reth maps a rejected requests hash to.
const INVALID_PAYLOAD_ATTRIBUTES_CODE: i32 = -38003;

/// Reth rejects `executionRequests` sent as a bare hash unless the node was started with
/// `--engine.accept-execution-requests-hash`, which no e2e node is. Accepting one uninvited would
/// let a caller assert an arbitrary `requests_hash` into the header Arc seals.
#[tokio::test]
async fn a_requests_hash_is_rejected_by_the_served_new_payload_v4() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node = ArcTestNode::start(ArcSetup::new()).await?;
    let payload = build_arc_payload(&node).await?;

    let err = node
        .new_payload_arc_with_params(
            &payload,
            Vec::new(),
            payload.parent_hash(),
            RequestsOrHash::Hash(B256::ZERO),
        )
        .await
        .expect_err("a requests hash must be rejected on a node that did not opt in");

    match err {
        jsonrpsee::core::client::Error::Call(obj) => {
            assert_eq!(obj.code(), INVALID_PAYLOAD_ATTRIBUTES_CODE);
        }
        other => panic!("expected a JSON-RPC call error, got {other:?}"),
    }
    Ok(())
}

/// The same params as a requests list, so the rejection above is about the hash form and not about
/// the node refusing every `executionRequests` value.
#[tokio::test]
async fn an_empty_requests_list_is_accepted_by_the_served_new_payload_v4() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node = ArcTestNode::start(ArcSetup::new()).await?;
    let payload = build_arc_payload(&node).await?;

    let status = node
        .new_payload_arc_with_params(
            &payload,
            Vec::new(),
            payload.parent_hash(),
            RequestsOrHash::Requests(Requests::default()),
        )
        .await?;

    assert_eq!(status.status, PayloadStatusEnum::Valid);
    Ok(())
}

/// Arc reconstructs a V1 header with the beacon root fixed to the parent hash, so the sidecar's own
/// value never reaches the header. Any other root must be rejected, not silently corrected.
#[tokio::test]
async fn a_v1_payload_with_a_non_parent_beacon_root_is_invalid() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;
    let payload = build_arc_payload(&node).await?;

    let status = node
        .new_payload_arc_with_params(
            &payload,
            Vec::new(),
            B256::repeat_byte(0x11),
            RequestsOrHash::Requests(Requests::default()),
        )
        .await?;

    assert!(
        matches!(status.status, PayloadStatusEnum::Invalid { .. }),
        "expected an Invalid verdict, got {:?}",
        status.status
    );
    Ok(())
}

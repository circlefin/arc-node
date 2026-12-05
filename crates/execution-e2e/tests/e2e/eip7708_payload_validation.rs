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

//! EIP-7708 payload validation e2e tests.
//!
//! Verifies that Engine API accepts payloads containing EIP-7708 Transfer logs
//! and rejects payloads with corrupted state roots.

use alloy_network::ReceiptResponse;
use alloy_primitives::{address, B256, U256};
use alloy_rpc_types_engine::PayloadStatusEnum;
use alloy_rpc_types_eth::TransactionRequest;
use arc_consensus_types::header::ArcHeaderVersion;
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use eyre::Result;
use rstest::rstest;

use super::helpers::{
    payload::{build_arc_payload, mutate_arc_payload},
    utils::send_and_mine,
};

/// Test #42: Payload with EIP-7708 Transfer log is accepted as VALID.
#[rstest]
#[case::v1(Some(ArcHeaderVersion::V1))]
#[case::legacy(None)]
#[tokio::test]
async fn test_payload_with_eip7708_log_accepted(
    #[case] version: Option<ArcHeaderVersion>,
) -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new().with_forced_header_version(version)).await?;
    let signer = node.wallet_signer(0)?;

    // Produce block 1 with a value transfer (triggers EIP-7708 log)
    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(address!(
                "0x000000000000000000000000000000000000bEEF"
            ))),
            value: Some(U256::from(1_000_000)),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status());

    let payload = build_arc_payload(&node).await?;

    let status = node.new_payload_arc(&payload).await?;
    assert!(matches!(status, PayloadStatusEnum::Valid));

    Ok(())
}

/// Test #43: Payload with corrupted stateRoot after EIP-7708 tx is rejected as INVALID.
#[rstest]
#[case::v1(Some(ArcHeaderVersion::V1))]
#[case::legacy(None)]
#[tokio::test]
async fn test_payload_with_corrupted_state_root_rejected(
    #[case] version: Option<ArcHeaderVersion>,
) -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new().with_forced_header_version(version)).await?;
    let signer = node.wallet_signer(0)?;
    // Produce block 1 with a value transfer
    send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(address!(
                "0x000000000000000000000000000000000000bEEF"
            ))),
            value: Some(U256::from(1_000_000)),
            ..Default::default()
        },
    )
    .await?;

    let mut payload = build_arc_payload(&node).await?;

    // Corrupt the state root
    mutate_arc_payload(&mut payload, |inner| {
        inner.payload_inner.payload_inner.state_root = B256::repeat_byte(0xDE);
    })?;

    let status = node.new_payload_arc(&payload).await?;

    assert!(
        matches!(status, PayloadStatusEnum::Invalid { .. }),
        "Expected INVALID status for corrupted state root, got {status:?}"
    );

    Ok(())
}

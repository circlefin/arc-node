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

//! EIP-7708 STATICCALL e2e tests.
//!
//! A value-bearing CALL inside a STATICCALL (read-only) context is a static violation, so no value
//! moves and no EIP-7708 log is emitted. The control test performs the same transfer outside a
//! static context to prove the transfer would otherwise happen, so the STATICCALL case is not
//! vacuous.

use super::helpers;
use super::helpers::{
    contracts::Ending,
    eip7708::receipt_transfer_logs,
    utils::{deploy_and_mine, send_and_mine},
};
use alloy_network::ReceiptResponse;
use alloy_primitives::U256;
use alloy_rpc_types_eth::TransactionRequest;
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use eyre::Result;

const FUNDING: u128 = 1_000_000;

/// Control: a normal (non-static) call lets the pre-funded sender move its balance to the target,
/// emitting one EIP-7708 log. Confirms the transfer the STATICCALL case blocks is real.
#[tokio::test]
async fn test_value_transfer_outside_static_emits_log() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (recipient, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
        150_000,
    )
    .await?;
    // Pre-funded sender that forwards its whole balance to `recipient`.
    let (sender_contract, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        helpers::contracts::send_selfbalance_contract(recipient, Ending::Stop),
        U256::from(FUNDING),
        150_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(sender_contract)),
            value: Some(U256::ZERO),
            gas: Some(200_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status());
    assert_eq!(receipt_transfer_logs(&receipt).len(), 1);
    assert_eq!(node.balance(recipient, None).await?, U256::from(FUNDING));

    Ok(())
}

/// STATICCALL: the same value transfer, attempted inside a read-only context, is rejected. No value
/// moves and no EIP-7708 log appears in the receipt or the trace.
#[tokio::test]
async fn test_value_transfer_under_staticcall_no_log() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (recipient, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
        150_000,
    )
    .await?;
    let (sender_contract, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        helpers::contracts::send_selfbalance_contract(recipient, Ending::Stop),
        U256::from(FUNDING),
        150_000,
    )
    .await?;
    // Entry contract invokes the sender via STATICCALL, so its value transfer runs read-only.
    let (entry, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        helpers::contracts::staticcall_target_contract(sender_contract),
        U256::ZERO,
        150_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(entry)),
            value: Some(U256::ZERO),
            gas: Some(200_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status());
    assert_eq!(receipt_transfer_logs(&receipt).len(), 0);
    // The transfer was blocked: nothing reached the recipient, the sender keeps its balance.
    assert_eq!(node.balance(recipient, None).await?, U256::ZERO);
    assert_eq!(
        node.balance(sender_contract, None).await?,
        U256::from(FUNDING)
    );

    Ok(())
}

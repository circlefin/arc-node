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

//! EIP-7708 nested-call e2e tests.
//!
//! Builds `A -> B -> C` (and deeper) call chains and varies which frame reverts and whether the
//! revert is caught. Each case pins the exact surviving `(from, to, value)` transfers on the
//! receipt; the per-block balance check (`ArcTestNode::assert_balance_changes`) compares them
//! with the callTracer's logs. A log emitted by a frame that itself succeeded must still
//! disappear from both the receipt and the trace when an ancestor reverts. The SELFDESTRUCT
//! (opcode-source) variant lives in `call_from_trace_differential`.

use super::helpers;
use super::helpers::contracts::Ending;
use super::helpers::{
    eip7708::{assert_transfer_log, receipt_transfer_logs},
    utils::{deploy_and_mine, send_and_mine},
};
use alloy_network::ReceiptResponse;
use alloy_primitives::{Address, Bytes, U256};
use alloy_rpc_types_eth::{TransactionReceipt, TransactionRequest};
use alloy_signer_local::PrivateKeySigner;
use arc_evm_node::rpc_types::ArcRpcReceipt;
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use eyre::Result;

/// Deploys `code` with the given `endowment` and returns its address.
async fn deploy(
    node: &mut ArcTestNode,
    signer: &PrivateKeySigner,
    code: Bytes,
    endowment: U256,
) -> Result<Address> {
    let (addr, _) = deploy_and_mine(node, signer.clone(), code, endowment, 150_000).await?;
    Ok(addr)
}

/// Sends `value` to `to` with an explicit gas limit (so reverting txs still submit) and mines.
async fn call(
    node: &mut ArcTestNode,
    signer: &PrivateKeySigner,
    to: Address,
    value: U256,
    gas: u64,
) -> Result<TransactionReceipt<ArcRpcReceipt>> {
    send_and_mine(
        node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(to)),
            value: Some(value),
            gas: Some(gas),
            ..Default::default()
        },
    )
    .await
}

/// N1: `A -> B -> C`, all succeed. Three transfers (sender->A, A->B, B->C) all persist.
#[tokio::test]
async fn test_nested_all_succeed_three_logs() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let c = deploy(
        &mut node,
        &signer,
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    let b = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(c, Ending::Stop),
        U256::ZERO,
    )
    .await?;
    let a = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(b, Ending::Stop),
        U256::ZERO,
    )
    .await?;

    let value = U256::from(1_000_000);
    let receipt = call(&mut node, &signer, a, value, 300_000).await?;
    assert!(receipt.status());
    // Each hop forwards the full value, so the three surviving transfers are exactly this chain.
    assert_eq!(receipt_transfer_logs(&receipt).len(), 3);
    assert_transfer_log(&receipt, 0, sender, a, value);
    assert_transfer_log(&receipt, 1, a, b, value);
    assert_transfer_log(&receipt, 2, b, c, value);

    Ok(())
}

/// N2: leaf `C` reverts, `B` swallows it. sender->A and A->B persist; B->C is rolled back.
#[tokio::test]
async fn test_nested_leaf_revert_caught() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let c = deploy(
        &mut node,
        &signer,
        helpers::contracts::reverting_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    let b = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(c, Ending::Stop),
        U256::ZERO,
    )
    .await?;
    let a = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(b, Ending::Stop),
        U256::ZERO,
    )
    .await?;

    let value = U256::from(1_000_000);
    let receipt = call(&mut node, &signer, a, value, 300_000).await?;
    assert!(receipt.status());
    // B->C is rolled back; the two survivors are sender->A and A->B, in that order.
    assert_eq!(receipt_transfer_logs(&receipt).len(), 2);
    assert_transfer_log(&receipt, 0, sender, a, value);
    assert_transfer_log(&receipt, 1, a, b, value);

    Ok(())
}

/// N3 (core): `C` emits a log and succeeds, but its parent `B` reverts; `A` swallows B's revert.
/// Only the top-level sender->A transfer persists; A->B and B->C are rolled back and must be absent
/// from both receipt and trace even though C itself did not revert.
#[tokio::test]
async fn test_nested_mid_revert_hides_descendant_log() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let c = deploy(
        &mut node,
        &signer,
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    let b = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(c, Ending::Revert),
        U256::ZERO,
    )
    .await?;
    let a = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(b, Ending::Stop),
        U256::ZERO,
    )
    .await?;

    let value = U256::from(1_000_000);
    let receipt = call(&mut node, &signer, a, value, 300_000).await?;
    assert!(receipt.status());
    // A->B and B->C are rolled back with B's revert; only the top-level sender->A survives.
    assert_eq!(receipt_transfer_logs(&receipt).len(), 1);
    assert_transfer_log(&receipt, 0, sender, a, value);

    Ok(())
}

/// N4: the whole transaction reverts (uncaught), so every frame rolls back. The log here sits on a
/// sub-frame (B->C) and must be hidden from both the receipt and the trace. A reverted top frame's
/// own log is now hidden the same way, after the reverted-root-frame fix this PR pins (see
/// `test_reverted_call_no_log`). B is the top frame here but carries no incoming value, so it has
/// no log of its own — this case isolates the sub-frame log.
#[tokio::test]
async fn test_nested_whole_tx_revert_subframe_log_hidden() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let c = deploy(
        &mut node,
        &signer,
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    // B is pre-funded and sends its own balance to C, then reverts — the transaction sends no value.
    let b = deploy(
        &mut node,
        &signer,
        helpers::contracts::send_selfbalance_contract(c, Ending::Revert),
        U256::from(1_000_000),
    )
    .await?;

    let receipt = call(&mut node, &signer, b, U256::ZERO, 300_000).await?;
    assert!(!receipt.status());
    assert_eq!(receipt_transfer_logs(&receipt).len(), 0);
    // Not vacuous: the B->C transfer really ran inside the frame and was unwound by the whole-tx
    // revert — B keeps its full endowment and C received nothing, so the hidden log had a real
    // (rolled-back) transfer behind it, not "no transfer ever happened".
    assert_eq!(node.balance(b, None).await?, U256::from(1_000_000));
    assert_eq!(node.balance(c, None).await?, U256::ZERO);

    Ok(())
}

/// N6: one sibling succeeds and one reverts within the same transaction. A->B1 persists, A->B2 is
/// rolled back; the trace must show exactly the surviving transfers.
#[tokio::test]
async fn test_nested_mixed_sibling_survive_and_revert() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let b1 = deploy(
        &mut node,
        &signer,
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    let b2 = deploy(
        &mut node,
        &signer,
        helpers::contracts::reverting_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    let a = deploy(
        &mut node,
        &signer,
        helpers::contracts::call_two_targets_contract(b1, b2, 500_000),
        U256::ZERO,
    )
    .await?;

    let value = U256::from(1_000_000);
    let per_sibling = U256::from(500_000);
    let receipt = call(&mut node, &signer, a, value, 300_000).await?;
    assert!(receipt.status());
    // Pin WHICH sibling survived: sender->A, then A->b1 (the payable one). A->b2 is rolled back and
    // must be absent. A count-only oracle would stay green even if the EL mislabeled the survivor.
    assert_eq!(receipt_transfer_logs(&receipt).len(), 2);
    assert_transfer_log(&receipt, 0, sender, a, value);
    assert_transfer_log(&receipt, 1, a, b1, per_sibling);
    // And the reverted sibling truly got nothing.
    assert_eq!(node.balance(b2, None).await?, U256::ZERO);

    Ok(())
}

/// N7: four levels `A -> B -> C -> D`; `B` reverts, so the D log (two levels below the reverting
/// frame) must be hidden. Exercises ancestor propagation across more than one level.
#[tokio::test]
async fn test_nested_grandchild_log_hidden_by_ancestor_revert() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let d = deploy(
        &mut node,
        &signer,
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    let c = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(d, Ending::Stop),
        U256::ZERO,
    )
    .await?;
    let b = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(c, Ending::Revert),
        U256::ZERO,
    )
    .await?;
    let a = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(b, Ending::Stop),
        U256::ZERO,
    )
    .await?;

    let value = U256::from(1_000_000);
    let receipt = call(&mut node, &signer, a, value, 400_000).await?;
    assert!(receipt.status());
    // B reverts two levels up from D, hiding A->B, B->C and C->D; only sender->A survives. The
    // companion `*_control_logs_present` test proves the grandchild C->D log exists un-hidden.
    assert_eq!(receipt_transfer_logs(&receipt).len(), 1);
    assert_transfer_log(&receipt, 0, sender, a, value);

    Ok(())
}

/// N7-control: the same four-level chain but `B` does NOT revert, so all four transfers persist —
/// crucially the grandchild C->D log that N7 asserts is hidden. Without this, N7 cannot tell "the
/// grandchild log was rolled back" from "the grandchild transfer never happened".
#[tokio::test]
async fn test_nested_grandchild_control_logs_present() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let d = deploy(
        &mut node,
        &signer,
        helpers::contracts::payable_contract_deploy_code(),
        U256::ZERO,
    )
    .await?;
    let c = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(d, Ending::Stop),
        U256::ZERO,
    )
    .await?;
    let b = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(c, Ending::Stop),
        U256::ZERO,
    )
    .await?;
    let a = deploy(
        &mut node,
        &signer,
        helpers::contracts::forward_value_contract(b, Ending::Stop),
        U256::ZERO,
    )
    .await?;

    let value = U256::from(1_000_000);
    let receipt = call(&mut node, &signer, a, value, 400_000).await?;
    assert!(receipt.status());
    assert_eq!(receipt_transfer_logs(&receipt).len(), 4);
    assert_transfer_log(&receipt, 0, sender, a, value);
    assert_transfer_log(&receipt, 1, a, b, value);
    assert_transfer_log(&receipt, 2, b, c, value);
    assert_transfer_log(&receipt, 3, c, d, value);

    Ok(())
}

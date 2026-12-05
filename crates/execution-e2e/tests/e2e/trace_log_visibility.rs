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

//! callTracer log-visibility e2e tests for plain EVM `LOG` opcodes.
//!
//! These complement the EIP-7708 trace tests: there the logs come from SYSTEM_ADDRESS, here a
//! contract emits its own `LOG1` events. The point is the same invariant — the callTracer's logs
//! must match the receipt's — but it exercises the general path, proving the revm-inspectors
//! geth-builder fix is not specific to protocol-injected transfer logs.
//!
//! The fix gates every frame's logs on that frame not having errored. Before it, a reverted *root*
//! frame kept its logs in the trace (a phantom), while descendant frames were already gated. These
//! tests pin the whole matrix: a surviving vs reverted top-level frame, a reverted child caught by
//! a surviving parent, an all-success nest, a whole-tx revert, and a `LOG` barred by STATICCALL.

use super::helpers::{
    contracts::{
        log_emitter_contract_deploy_code, log_then_call_contract_deploy_code, right_pad_address,
        static_call_contract_deploy_code, Ending,
    },
    eip7708::call_tracer_options,
    utils::{deploy_and_mine, send_and_mine},
};
use alloy_network::ReceiptResponse;
use alloy_primitives::{b256, B256, U256};
use alloy_rpc_types_eth::{TransactionInput, TransactionRequest};
use alloy_rpc_types_trace::geth::GethTrace;
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use eyre::Result;

/// topic0 of the outer/first contract's `LOG1`.
const LOG_TOPIC_A: B256 =
    b256!("0x00000000000000000000000000000000000000000000000000000000c0ffee01");
/// topic0 of the inner/second contract's `LOG1`.
const LOG_TOPIC_B: B256 =
    b256!("0x00000000000000000000000000000000000000000000000000000000c0ffee02");

/// Counts the logs carrying `topic` as a topic across every frame of a callTracer trace.
fn count_trace_logs_with_topic(trace: &GethTrace, topic: B256) -> usize {
    let GethTrace::CallTracer(top) = trace else {
        panic!("expected callTracer output, got {trace:?}");
    };
    top.iter()
        .flat_map(|frame| &frame.logs)
        .filter(|log| log.topics.as_deref().is_some_and(|t| t.contains(&topic)))
        .count()
}

/// Top-level `LOG`, success: the receipt carries the log and the trace surfaces the same log.
#[tokio::test]
async fn test_top_level_log_success_shown() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (emitter, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_emitter_contract_deploy_code(LOG_TOPIC_A, Ending::Stop),
        U256::ZERO,
        100_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(emitter)),
            gas: Some(100_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status());
    assert_eq!(receipt.logs().len(), 1);
    assert_eq!(receipt.logs()[0].topics()[0], LOG_TOPIC_A);

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_A), 1);
    Ok(())
}

/// Top-level `LOG`, revert (the phantom guard for a plain log): the frame rolls back, so the
/// receipt carries no log and the trace must show none. Before the revm-inspectors fix the root
/// frame's log leaked into the trace even though the transaction reverted.
#[tokio::test]
async fn test_top_level_log_revert_absent() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (emitter, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_emitter_contract_deploy_code(LOG_TOPIC_A, Ending::Revert),
        U256::ZERO,
        100_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(emitter)),
            gas: Some(100_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(!receipt.status());
    assert_eq!(receipt.logs().len(), 0);

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_A), 0);
    Ok(())
}

/// Nested, child reverts caught by a surviving parent: the parent's log sticks, the reverted
/// child's log is dropped. Exercises the descendant gating (already correct before the fix) as a
/// regression guard, alongside a surviving root.
#[tokio::test]
async fn test_nested_child_revert_only_parent_shown() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (child, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_emitter_contract_deploy_code(LOG_TOPIC_B, Ending::Revert),
        U256::ZERO,
        100_000,
    )
    .await?;
    let (parent, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_then_call_contract_deploy_code(LOG_TOPIC_A, Ending::Stop),
        U256::ZERO,
        100_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(parent)),
            input: TransactionInput::new(right_pad_address(child)),
            gas: Some(200_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status());
    assert_eq!(receipt.logs().len(), 1);
    assert_eq!(receipt.logs()[0].topics()[0], LOG_TOPIC_A);

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_A), 1);
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_B), 0);
    Ok(())
}

/// Nested, all success: both the parent's and the child's logs stick, and the trace surfaces both.
#[tokio::test]
async fn test_nested_all_success_both_shown() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (child, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_emitter_contract_deploy_code(LOG_TOPIC_B, Ending::Stop),
        U256::ZERO,
        100_000,
    )
    .await?;
    let (parent, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_then_call_contract_deploy_code(LOG_TOPIC_A, Ending::Stop),
        U256::ZERO,
        100_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(parent)),
            input: TransactionInput::new(right_pad_address(child)),
            gas: Some(200_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status());
    assert_eq!(receipt.logs().len(), 2);

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_A), 1);
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_B), 1);
    Ok(())
}

/// Nested, whole-tx revert: the child succeeds internally but the parent (the root frame) reverts
/// afterward, rolling back the entire transaction. Neither log reaches the receipt, and the trace
/// must show neither — the parent log via the new root gating, the child log via descendant gating.
#[tokio::test]
async fn test_nested_whole_tx_revert_both_absent() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (child, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_emitter_contract_deploy_code(LOG_TOPIC_B, Ending::Stop),
        U256::ZERO,
        100_000,
    )
    .await?;
    let (parent, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_then_call_contract_deploy_code(LOG_TOPIC_A, Ending::Revert),
        U256::ZERO,
        100_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(parent)),
            input: TransactionInput::new(right_pad_address(child)),
            gas: Some(200_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(!receipt.status());
    assert_eq!(receipt.logs().len(), 0);

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_A), 0);
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_B), 0);
    Ok(())
}

/// `LOG` in a read-only (STATICCALL) context: the callee's `LOG1` is illegal under STATICCALL, so
/// the static call reverts and its log never reaches the receipt or the trace. The surviving
/// parent keeps the transaction successful. `test_nested_all_success_both_shown` is the non-static
/// control that proves the same child emits a visible log under a plain CALL, so the empty result
/// here is not vacuous.
#[tokio::test]
async fn test_log_in_static_context_absent() -> Result<()> {
    reth_tracing::init_test_tracing();
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;

    let (child, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        log_emitter_contract_deploy_code(LOG_TOPIC_B, Ending::Stop),
        U256::ZERO,
        100_000,
    )
    .await?;
    let (parent, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        static_call_contract_deploy_code(),
        U256::ZERO,
        100_000,
    )
    .await?;

    let receipt = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(parent)),
            input: TransactionInput::new(right_pad_address(child)),
            gas: Some(200_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status());
    assert_eq!(receipt.logs().len(), 0);

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    assert_eq!(count_trace_logs_with_topic(&trace, LOG_TOPIC_B), 0);
    Ok(())
}

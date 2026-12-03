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

//! Differential trace coverage: native value moved according to `callTracer` must equal the
//! EIP-7708 Transfer logs and the `prestateTracer` state diff, across the failure modes behind
//! a trace that reported a rolled-back transfer as successful.
//!
//! `produce_block` makes the comparison (see `ArcTestNode::assert_balance_changes`); these
//! cases mine the failure modes. Each failure case has a control that succeeds, so the
//! comparison is shown to discriminate. Completion out-of-gas lives in `call_from_trace.rs`.

use alloy_network::ReceiptResponse;
use alloy_primitives::{address, Address, Bytes, U256};
use alloy_rpc_types_eth::{TransactionInput, TransactionRequest};
use alloy_rpc_types_trace::geth::GethTrace;
use alloy_sol_types::{sol, SolCall};
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use eyre::Result;
use rstest::rstest;

use crate::helpers::call_from::{allow_failure, mine_aggregate3, AMOUNT, RECIPIENT};
use crate::helpers::contracts::{
    call_then_revert_contract_deploy_code, call_then_stop_contract_deploy_code, right_pad_address,
    selfdestruct_contract_deploy_code, token_transfer_then_revert_deploy_code,
    transfer_then_end_contract_deploy_code, Ending,
};
use crate::helpers::eip7708::{call_tracer_options, receipt_transfer_logs};
use crate::helpers::utils::{deploy_and_mine, send_and_mine};

/// A CallFrom child sends value to `RECIPIENT`, then ends as `ending`.
///
/// `Stop` is the control; `Revert` and `Halt` roll the transfer back inside a batch that
/// itself succeeds, so only the trace of the child can disagree with the logs. Beyond the
/// per-block balance check, the trace is pinned directly: the child appears as the transparent
/// `sender -> child` frame with the error its ending produces, and its value transfer frame is
/// still recorded but keeps an EIP-7708 log only when the transfer persisted.
#[rstest]
#[case::child_stops(Ending::Stop, None)]
#[case::child_reverts(Ending::Revert, Some("execution reverted"))]
#[case::child_halts(Ending::Halt, Some("invalid opcode: INVALID"))]
#[tokio::test]
async fn call_from_child_end_trace_matches_logs_and_state(
    #[case] ending: Ending,
    #[case] expected_error: Option<&str>,
) -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let (child, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        transfer_then_end_contract_deploy_code(RECIPIENT, AMOUNT, ending),
        U256::from(AMOUNT),
        500_000,
    )
    .await?;

    let receipt = mine_aggregate3(
        &mut node,
        signer,
        vec![allow_failure(child, Bytes::new())],
        400_000,
    )
    .await?;

    let persisted = matches!(ending, Ending::Stop);
    assert!(
        receipt.status(),
        "aggregate3 with allowFailure must succeed"
    );
    let expected_balance = if persisted {
        U256::from(AMOUNT)
    } else {
        U256::ZERO
    };
    assert_eq!(node.balance(RECIPIENT, None).await?, expected_balance);
    let expected_logs = if persisted {
        vec![(child, RECIPIENT, U256::from(AMOUNT))]
    } else {
        vec![]
    };
    assert_eq!(receipt.logs().len(), expected_logs.len());
    assert_eq!(receipt_transfer_logs(&receipt), expected_logs);

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    let GethTrace::CallTracer(top) = &trace else {
        panic!("expected call tracer output, got {trace:?}");
    };
    assert_eq!(top.calls.len(), 1, "one transparent CallFrom subcall");
    let subcall = &top.calls[0];
    assert_eq!(subcall.from, sender, "CallFrom keeps the spoofed sender");
    assert_eq!(subcall.to, Some(child));
    assert_eq!(subcall.error.as_deref(), expected_error);
    assert_eq!(subcall.calls.len(), 1, "the child's value transfer frame");
    let transfer = &subcall.calls[0];
    assert_eq!(transfer.from, child);
    assert_eq!(transfer.to, Some(RECIPIENT));
    assert_eq!(transfer.value, Some(U256::from(AMOUNT)));
    assert_eq!(
        transfer.logs.len(),
        usize::from(persisted),
        "the transfer keeps its EIP-7708 log only when it persisted"
    );
    Ok(())
}

/// A contract holding value self-destructs to `RECIPIENT`.
///
/// `direct` is the control. Otherwise an outer contract calls a middle contract and stops,
/// and the middle contract calls the destructor and then reverts. The transaction succeeds,
/// so the trace reaches the SELFDESTRUCT frame. A wrapper that reverts the whole transaction
/// would fail the root frame, and neither walk would look at that frame.
#[rstest]
#[case::direct(false)]
#[case::undone_by_middle_revert(true)]
#[tokio::test]
async fn selfdestruct_trace_matches_logs_and_state(#[case] middle_reverts: bool) -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let (destructor, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        selfdestruct_contract_deploy_code(),
        U256::from(AMOUNT),
        200_000,
    )
    .await?;
    let entry = if middle_reverts {
        let (middle, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            call_then_revert_contract_deploy_code(destructor),
            U256::ZERO,
            200_000,
        )
        .await?;
        deploy_and_mine(
            &mut node,
            signer.clone(),
            call_then_stop_contract_deploy_code(middle),
            U256::ZERO,
            200_000,
        )
        .await?
        .0
    } else {
        destructor
    };

    let receipt = send_and_mine(
        &mut node,
        signer,
        TransactionRequest {
            from: Some(sender),
            to: Some(TxKind::Call(entry)),
            gas: Some(400_000),
            input: TransactionInput::new(right_pad_address(RECIPIENT)),
            ..Default::default()
        },
    )
    .await?;

    assert!(
        receipt.status(),
        "the outer call stops, so the transaction succeeds"
    );
    let expected_balance = if middle_reverts {
        U256::ZERO
    } else {
        U256::from(AMOUNT)
    };
    assert_eq!(node.balance(RECIPIENT, None).await?, expected_balance);
    let expected_logs = if middle_reverts {
        vec![]
    } else {
        vec![(destructor, RECIPIENT, U256::from(AMOUNT))]
    };
    assert_eq!(receipt.logs().len(), expected_logs.len());
    assert_eq!(receipt_transfer_logs(&receipt), expected_logs);
    Ok(())
}

const NATIVE_FIAT_TOKEN: Address = address!("0x3600000000000000000000000000000000000000");
/// Operator wallet in the localdev genesis. It holds the NativeFiatToken minter role.
const OPERATOR_WALLET: usize = 7;

/// A CallFrom child transfers NativeFiatToken to `RECIPIENT` and then reverts.
///
/// The child holds the tokens, and NativeFiatToken performs the native move. The batch
/// succeeds, so the trace has to record that the move was rolled back with the child.
#[tokio::test]
async fn native_fiat_token_transfer_reverted_by_child() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let operator = node.wallet_signer(OPERATOR_WALLET)?;
    let sender = operator.address();
    let usdc = U256::from(1_000_000u64);

    let (child, _) = deploy_and_mine(
        &mut node,
        operator.clone(),
        token_transfer_then_revert_deploy_code(NATIVE_FIAT_TOKEN, RECIPIENT, usdc),
        U256::ZERO,
        500_000,
    )
    .await?;
    let mint = INativeFiatToken::mintCall {
        to: child,
        amount: usdc,
    }
    .abi_encode();
    let minted = send_and_mine(
        &mut node,
        operator.clone(),
        TransactionRequest {
            from: Some(sender),
            to: Some(TxKind::Call(NATIVE_FIAT_TOKEN)),
            gas: Some(500_000),
            input: TransactionInput::new(mint.into()),
            ..Default::default()
        },
    )
    .await?;
    assert!(minted.status());
    let receipt = mine_aggregate3(
        &mut node,
        operator,
        vec![allow_failure(child, Bytes::new())],
        500_000,
    )
    .await?;

    assert!(
        receipt.status(),
        "aggregate3 with allowFailure must succeed"
    );
    assert_eq!(node.balance(RECIPIENT, None).await?, U256::ZERO);
    assert_eq!(receipt.logs().len(), 0);
    Ok(())
}

sol! {
    interface INativeFiatToken {
        function mint(address to, uint256 amount) public;
        function transfer(address to, uint256 amount) public returns (bool);
    }
}

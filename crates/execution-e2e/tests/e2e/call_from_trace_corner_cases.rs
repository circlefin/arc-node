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

//! Corner cases for `debug_traceTransaction` over `CallFrom` subcalls.
//!
//! `CallFrom` (precompile `0x1800..0003`, Zero7) lets its two allowed callers —
//! `Multicall3From` and `Memo` — dispatch a child call under a spoofed `msg.sender`.
//! The tracer renders that child transparently: the frame reads as `sender -> target`,
//! not `Multicall3From -> CallFrom -> target`. These tests pin that the transparent
//! rendering stays faithful at the edges the reviewer flagged (a child that stops, reverts, or
//! halts is covered in `call_from_trace_differential`):
//!   - a batch with one surviving and one reverted child keeps trace/receipt parity,
//!   - an unauthorized direct caller reverts with no spoofed child in the trace,
//!   - `CallFrom`-routed calldata is counted against `--arc.rpc.max-trace-bytes`,
//!   - the second allowed caller, `Memo`, drives a subcall like `Multicall3From`,
//!   - a codeless target resolves without pushing a child frame,
//!   - spoofing a contract (not `tx.origin`) through `Multicall3From` is rejected.

use std::num::NonZeroUsize;

use alloy_network::ReceiptResponse;
use alloy_primitives::{address, Address, Bytes, B256, U256};
use alloy_rpc_types_eth::{TransactionInput, TransactionRequest};
use alloy_rpc_types_trace::geth::GethTrace;
use alloy_sol_types::SolCall;
use arc_execution_config::call_from::{MEMO_ADDRESS, MULTICALL3_FROM_ADDRESS};
use arc_execution_e2e::{ArcSetup, ArcTestNode, BalanceSource, TxKind};
use arc_precompiles::call_from::CALL_FROM_ADDRESS;
use eyre::Result;

use crate::helpers::call_from::{
    allow_failure, mine_aggregate3, ICallFrom, IMemo, IMulticall3From, AMOUNT, RECIPIENT,
};
use crate::helpers::contracts::{
    forward_calldata_contract_deploy_code, payable_contract_deploy_code, send_selfbalance_contract,
    Ending,
};
use crate::helpers::eip7708::{call_tracer_options, receipt_transfer_logs};
use crate::helpers::utils::{deploy_and_mine, send_and_mine};

const RECIPIENT_OK: Address = address!("0x00000000000000000000000000000000c0ffee02");
const RECIPIENT_BAD: Address = address!("0x00000000000000000000000000000000c0ffee03");
const TX_GAS_LIMIT: u64 = 500_000;

/// A batch with one surviving and one reverted child surfaces exactly the surviving transfer:
/// two transparent subcalls, and trace/receipt parity on the single persisted EIP-7708 log.
#[tokio::test]
async fn call_from_batch_mixed_success_and_revert() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    // Surviving child: sends its balance to RECIPIENT_OK and returns.
    let (ok_helper, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        send_selfbalance_contract(RECIPIENT_OK, Ending::Stop),
        U256::from(AMOUNT),
        500_000,
    )
    .await?;
    // Reverting child: sends its balance to RECIPIENT_BAD, then reverts (rolls the transfer back).
    let (bad_helper, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        send_selfbalance_contract(RECIPIENT_BAD, Ending::Revert),
        U256::from(AMOUNT),
        500_000,
    )
    .await?;

    let receipt = mine_aggregate3(
        &mut node,
        signer,
        vec![
            allow_failure(ok_helper, Bytes::new()),
            allow_failure(bad_helper, Bytes::new()),
        ],
        TX_GAS_LIMIT,
    )
    .await?;

    assert!(
        receipt.status(),
        "aggregate3 with allowFailure must succeed"
    );
    assert_eq!(
        node.balance(RECIPIENT_OK, None).await?,
        U256::from(AMOUNT),
        "surviving transfer must persist"
    );
    assert_eq!(
        node.balance(RECIPIENT_BAD, None).await?,
        U256::ZERO,
        "reverted transfer must roll back"
    );

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;

    let GethTrace::CallTracer(top) = &trace else {
        panic!("expected call tracer output, got {trace:?}");
    };
    let output = top.output.as_ref().expect("aggregate3 returns its results");
    let results = IMulticall3From::aggregate3Call::abi_decode_returns(output)?;
    assert_eq!(results.len(), 2);
    assert!(results[0].success, "first child survived");
    assert!(!results[1].success, "second child reverted");

    assert_eq!(top.calls.len(), 2, "two transparent CallFrom subcalls");
    assert_eq!(top.calls[0].from, sender);
    assert_eq!(top.calls[0].to, Some(ok_helper));
    assert_eq!(top.calls[0].error, None, "first child succeeded");
    assert_eq!(top.calls[1].from, sender);
    assert_eq!(top.calls[1].to, Some(bad_helper));
    assert_eq!(
        top.calls[1].error.as_deref(),
        Some("execution reverted"),
        "second child reverted explicitly, not out of gas"
    );
    Ok(())
}

/// An unauthorized direct caller (an EOA, not Multicall3From/Memo) is rejected: the call
/// reverts and no spoofed child executes. The tracer still renders the frame transparently
/// — `to` is the decoded `target`, not the `CallFrom` precompile — but the frame carries the
/// error and has no children, so nothing the caller asked to spoof actually ran.
#[tokio::test]
async fn call_from_unauthorized_caller_reverts() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    // A well-formed callFrom payload; the caller restriction fires before it is ever decoded.
    let calldata = ICallFrom::callFromCall {
        sender,
        target: RECIPIENT,
        data: Bytes::new(),
    }
    .abi_encode();
    let receipt = send_and_mine(
        &mut node,
        signer,
        TransactionRequest {
            from: Some(sender),
            to: Some(TxKind::Call(CALL_FROM_ADDRESS)),
            gas: Some(200_000),
            input: TransactionInput::new(calldata.into()),
            ..Default::default()
        },
    )
    .await?;

    assert!(
        !receipt.status(),
        "a direct EOA call to the CallFrom precompile is an unauthorized caller and must revert"
    );

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    let GethTrace::CallTracer(top) = &trace else {
        panic!("expected call tracer output, got {trace:?}");
    };
    assert_eq!(top.from, sender);
    // Transparent rendering points `to` at the named target even though the call was rejected.
    assert_eq!(top.to, Some(RECIPIENT));
    // Pin the specific rejection: the allowlist guard fires (not an OOG or unrelated revert).
    assert_eq!(top.error.as_deref(), Some("execution reverted"));
    assert_eq!(
        top.revert_reason.as_deref(),
        Some("unauthorized caller"),
        "the rejection is the CallFrom caller allowlist, not some other failure"
    );
    assert!(
        top.calls.is_empty(),
        "no spoofed child executes under the rejected call"
    );
    Ok(())
}

/// `CallFrom`-routed calldata is charged against the trace byte cap at the CallFrom dispatch frame,
/// not just at the batch entry. The trace charges each frame's call input cumulatively. For the
/// routed path the payload is charged twice — once in the `aggregate3` entry calldata, and again in
/// the `callFrom(sender, target, data)` input when `Multicall3From` dispatches into the CallFrom
/// precompile (`0x1800..0003`). The cap is set to sit *above* the entry frame but *below* the
/// cumulative total after the CallFrom frame, so the overflow is attributable to the routed
/// CallFrom input and is only reached after CallFrom is actually entered. A direct call carrying the
/// same payload charges it once and stays under the cap.
///
/// Measured for `PAYLOAD_LEN = 1024` (ABI padding makes these exact):
///   frame 1  Multicall3From entry (aggregate3 calldata)  = 1252 B  → total 1252
///   frame 2  CallFrom precompile  (callFrom calldata)     = 1156 B  → total 2408
/// so any cap in `(1252, 2408)` trips at frame 2. `LIMIT = 1800` sits in that window with margin.
#[tokio::test]
async fn call_from_routed_input_counts_toward_trace_cap() -> Result<()> {
    reth_tracing::init_test_tracing();

    const LIMIT: usize = 1800;
    const PAYLOAD_LEN: usize = 1024;

    let limit = NonZeroUsize::new(LIMIT).expect("limit is non-zero");
    let mut node = ArcTestNode::start(ArcSetup::new().with_max_trace_bytes(limit)).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let (target, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        payable_contract_deploy_code(),
        U256::ZERO,
        500_000,
    )
    .await?;

    let payload = Bytes::from(vec![0u8; PAYLOAD_LEN]);

    // Direct call carrying the payload: under the cap, traces fine.
    let direct = send_and_mine(
        &mut node,
        signer.clone(),
        TransactionRequest {
            from: Some(sender),
            to: Some(TxKind::Call(target)),
            gas: Some(200_000),
            input: TransactionInput::new(payload.clone()),
            ..Default::default()
        },
    )
    .await?;
    assert!(
        direct.status(),
        "direct call to the no-op target must succeed"
    );
    node.trace_transaction(direct.transaction_hash, call_tracer_options())
        .await
        .expect("a direct under-cap call must trace");

    // Same payload routed through Multicall3From -> CallFrom: over the cap, the trace fails.
    let calls = vec![allow_failure(target, payload.clone())];

    // Guard the invariant this test depends on: the aggregate3 entry frame alone must fit under the
    // cap, so the overflow is only reached after descending into the CallFrom dispatch frame. If
    // the entry frame already exceeded the cap, the trace would abort before CallFrom is entered and
    // the test would pass for the wrong reason.
    let entry_frame_input_len = IMulticall3From::aggregate3Call {
        calls: calls.clone(),
    }
    .abi_encode()
    .len();
    assert!(
        entry_frame_input_len <= LIMIT,
        "aggregate3 entry frame ({entry_frame_input_len} B) must fit under the cap ({LIMIT} B) so \
         the overflow is charged at the CallFrom dispatch, not at the Multicall3From entry"
    );

    // The node re-traces each mined tx for post-block balance reconciliation; with this low cap
    // that would trip on the routed aggregate3 (whose trace exceeds the cap at the CallFrom frame).
    // Skip the trace-derived balance sources for that tx — this test asserts the explicit trace
    // fails below, not balance parity.
    node.skip_balance_sources(|receipt| {
        if receipt.to() == Some(MULTICALL3_FROM_ADDRESS) {
            &[
                BalanceSource::CallTrace,
                BalanceSource::StateDiff,
                BalanceSource::Parity,
            ]
        } else {
            &[]
        }
    });

    let routed = mine_aggregate3(&mut node, signer, calls, TX_GAS_LIMIT).await?;
    assert!(
        routed.status(),
        "the batch executes fine; only its trace is capped"
    );
    let err = node
        .trace_transaction(routed.transaction_hash, call_tracer_options())
        .await
        .expect_err("a CallFrom-routed over-cap trace must fail");
    let expected = format!("trace byte limit of {LIMIT} exceeded");
    assert!(
        err.to_string().contains(&expected),
        "expected `{expected}`, got: {err}"
    );
    Ok(())
}

/// The second allowed caller, `Memo`, drives a sender-preserving subcall the same way
/// `Multicall3From` does: the child shows as the transparent `sender -> child` frame, and its
/// transfer persists with its EIP-7708 log next to Memo's own events.
#[tokio::test]
async fn memo_caller_subcall_transfer_persists() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let (child, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        send_selfbalance_contract(RECIPIENT, Ending::Stop),
        U256::from(AMOUNT),
        500_000,
    )
    .await?;

    let calldata = IMemo::memoCall {
        target: child,
        data: Bytes::new(),
        memoId: B256::ZERO,
        memoData: Bytes::new(),
    }
    .abi_encode();
    let receipt = send_and_mine(
        &mut node,
        signer,
        TransactionRequest {
            from: Some(sender),
            to: Some(TxKind::Call(MEMO_ADDRESS)),
            gas: Some(TX_GAS_LIMIT),
            input: TransactionInput::new(calldata.into()),
            ..Default::default()
        },
    )
    .await?;

    assert!(receipt.status(), "a Memo from an EOA must succeed");
    assert_eq!(node.balance(RECIPIENT, None).await?, U256::from(AMOUNT));
    assert_eq!(
        receipt_transfer_logs(&receipt),
        vec![(child, RECIPIENT, U256::from(AMOUNT))],
        "exactly the child's transfer, besides Memo's own events"
    );

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    let GethTrace::CallTracer(top) = &trace else {
        panic!("expected call tracer output, got {trace:?}");
    };
    assert_eq!(top.to, Some(MEMO_ADDRESS));
    assert_eq!(top.error, None);
    assert_eq!(top.calls.len(), 1, "one transparent CallFrom subcall");
    let subcall = &top.calls[0];
    assert_eq!(subcall.from, sender, "CallFrom keeps the spoofed sender");
    assert_eq!(subcall.to, Some(child));
    assert_eq!(subcall.error, None);
    assert_eq!(subcall.calls.len(), 1, "the child's value transfer frame");
    assert_eq!(subcall.calls[0].to, Some(RECIPIENT));
    assert_eq!(subcall.calls[0].value, Some(U256::from(AMOUNT)));
    Ok(())
}

/// A codeless target resolves without pushing a child frame (`FrameInitOutcome::Immediate`):
/// the subcall succeeds with empty return data, renders as a transparent leaf with nothing
/// under it, and moves no value.
#[tokio::test]
async fn call_from_codeless_target_resolves_immediately() -> Result<()> {
    reth_tracing::init_test_tracing();

    let codeless = address!("0x00000000000000000000000000000000dead0001");
    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    let receipt = mine_aggregate3(
        &mut node,
        signer,
        vec![allow_failure(codeless, Bytes::new())],
        TX_GAS_LIMIT,
    )
    .await?;
    assert!(receipt.status(), "the batch must succeed");
    assert!(
        receipt.logs().is_empty(),
        "nothing executed, nothing logged"
    );

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    let GethTrace::CallTracer(top) = &trace else {
        panic!("expected call tracer output, got {trace:?}");
    };
    let output = top.output.as_ref().expect("aggregate3 returns its results");
    let results = IMulticall3From::aggregate3Call::abi_decode_returns(output)?;
    assert_eq!(results.len(), 1);
    assert!(results[0].success, "a call to a codeless account succeeds");
    assert!(results[0].returnData.is_empty());

    assert_eq!(top.calls.len(), 1, "one transparent CallFrom subcall");
    let subcall = &top.calls[0];
    assert_eq!(subcall.from, sender);
    assert_eq!(subcall.to, Some(codeless));
    assert_eq!(subcall.error, None);
    assert!(subcall.calls.is_empty(), "no child frame was pushed");
    Ok(())
}

/// Guard ⑤ (anti-spoofing) through a contract caller: an intermediate contract reaches
/// `Multicall3From`, which then asks CallFrom to spoof the intermediate contract. That sender is
/// neither the CallFrom caller nor `tx.origin`, so CallFrom rejects the subcall before the child
/// runs, and `aggregate3` records the failure. Unit tests in `crates/evm` cover the guard itself;
/// this pins it through the real `Multicall3From` path.
#[tokio::test]
async fn call_from_spoofing_from_contract_caller_rejected() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let sender = signer.address();

    // The spoofed child would send RECIPIENT its balance, if the guard let it run.
    let (child, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        send_selfbalance_contract(RECIPIENT, Ending::Stop),
        U256::from(AMOUNT),
        500_000,
    )
    .await?;
    let (forwarder, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        forward_calldata_contract_deploy_code(MULTICALL3_FROM_ADDRESS),
        U256::ZERO,
        500_000,
    )
    .await?;

    let calldata = IMulticall3From::aggregate3Call {
        calls: vec![allow_failure(child, Bytes::new())],
    }
    .abi_encode();
    let receipt = send_and_mine(
        &mut node,
        signer,
        TransactionRequest {
            from: Some(sender),
            to: Some(TxKind::Call(forwarder)),
            gas: Some(TX_GAS_LIMIT),
            input: TransactionInput::new(calldata.into()),
            ..Default::default()
        },
    )
    .await?;

    assert!(receipt.status(), "the forwarder swallows the batch result");
    assert_eq!(node.balance(RECIPIENT, None).await?, U256::ZERO);
    assert!(receipt.logs().is_empty());

    let trace = node
        .trace_transaction(receipt.transaction_hash, call_tracer_options())
        .await?;
    let GethTrace::CallTracer(top) = &trace else {
        panic!("expected call tracer output, got {trace:?}");
    };
    let batch = &top.calls[0];
    assert_eq!(batch.from, forwarder);
    assert_eq!(batch.to, Some(MULTICALL3_FROM_ADDRESS));
    let output = batch
        .output
        .as_ref()
        .expect("aggregate3 returns its results");
    let results = IMulticall3From::aggregate3Call::abi_decode_returns(output)?;
    assert!(
        !results[0].success,
        "aggregate3 records the rejected subcall"
    );

    assert_eq!(batch.calls.len(), 1, "one transparent CallFrom subcall");
    let rejected = &batch.calls[0];
    assert_eq!(
        rejected.from, forwarder,
        "the spoofed sender is the contract"
    );
    assert_eq!(rejected.to, Some(child));
    assert_eq!(rejected.error.as_deref(), Some("execution reverted"));
    assert_eq!(
        rejected.revert_reason.as_deref(),
        Some("sender spoofing requires tx.origin as sender"),
        "the rejection is the anti-spoofing guard, not another failure"
    );
    assert!(rejected.calls.is_empty(), "the child never ran");
    Ok(())
}

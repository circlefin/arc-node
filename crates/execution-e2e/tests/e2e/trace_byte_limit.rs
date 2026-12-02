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

//! Launched-node coverage for `--arc.rpc.max-trace-bytes`: `debug_traceTransaction`
//! fails for a transaction whose calls pass the tracer more input than the cap, and
//! traces a transaction under it. The corner cases pin the exact boundary (`>`, not
//! `>=`), the per-transaction reset, a single oversized call, and that the cap is
//! tracer-agnostic (it fires for prestateTracer too, not only callTracer).

use std::num::NonZeroUsize;

use alloy_network::ReceiptResponse;
use alloy_primitives::{address, Address, TxHash, U256};
use alloy_rpc_types_eth::{BlockNumberOrTag, TransactionRequest};
use alloy_rpc_types_trace::geth::{
    GethDebugBuiltInTracerType, GethDebugTracerType, GethDebugTracingOptions, TraceResult,
};
use alloy_signer_local::PrivateKeySigner;
use arc_execution_e2e::{ArcSetup, ArcTestNode, BalanceSource, TxKind};
use eyre::Result;

use crate::helpers::contracts::repeated_call_contract_deploy_code;
use crate::helpers::eip7708::call_tracer_options;
use crate::helpers::utils::deploy_and_mine;

const CALL_TARGET: Address = address!("0x00000000000000000000000000000000000d1e00");
const ARGS_LEN: u16 = 1024;
/// Fits two calls of `ARGS_LEN` bytes, not three.
const MAX_TRACE_BYTES: usize = 3000;

/// `debug_traceTransaction` options selecting the prestateTracer, to prove the cap is
/// enforced before the inspector sees a frame, regardless of which tracer is installed.
fn prestate_tracer_options() -> GethDebugTracingOptions {
    GethDebugTracingOptions {
        tracer: Some(GethDebugTracerType::BuiltInTracer(
            GethDebugBuiltInTracerType::PreStateTracer,
        )),
        ..Default::default()
    }
}

/// Deploys a contract making `calls` calls of `args_len` input bytes, mines a tx
/// calling it, and returns that tx's hash.
async fn mine_repeated_calls(
    node: &mut ArcTestNode,
    signer: PrivateKeySigner,
    calls: usize,
    args_len: u16,
    cap: usize,
) -> Result<TxHash> {
    let (contract, _) = deploy_and_mine(
        node,
        signer.clone(),
        repeated_call_contract_deploy_code(CALL_TARGET, calls, args_len),
        U256::ZERO,
        500_000,
    )
    .await?;
    let hash = node
        .send_tx(
            signer.clone(),
            TransactionRequest {
                from: Some(signer.address()),
                to: Some(TxKind::Call(contract)),
                gas: Some(500_000),
                ..Default::default()
            },
        )
        .await?;
    // An over-cap tx cannot be re-traced during the node's post-block balance reconciliation
    // (CallTrace/StateDiff/Parity run the capped tracer in produce_block and hit the cap), so skip
    // the trace-derived balance sources for it — these tests assert tracing behavior, not balance
    // parity, and block state still covers it. Under-cap txs trace fine, so keep the check for them.
    if calls * usize::from(args_len) > cap {
        node.skip_balance_sources(move |receipt| {
            if receipt.transaction_hash == hash {
                &[
                    BalanceSource::CallTrace,
                    BalanceSource::StateDiff,
                    BalanceSource::Parity,
                ]
            } else {
                &[]
            }
        });
    }
    node.produce_block().await?;
    let receipt = node.get_receipt(hash).await?;
    assert!(receipt.status(), "call tx must succeed on chain");
    Ok(hash)
}

#[tokio::test]
async fn trace_byte_limit_fails_over_limit_trace() -> Result<()> {
    reth_tracing::init_test_tracing();

    let limit = NonZeroUsize::new(MAX_TRACE_BYTES).expect("limit is non-zero");
    let mut node = ArcTestNode::start(ArcSetup::new().with_max_trace_bytes(limit)).await?;
    let signer = node.wallet_signer(0)?;

    let under =
        mine_repeated_calls(&mut node, signer.clone(), 2, ARGS_LEN, MAX_TRACE_BYTES).await?;
    node.trace_transaction(under, call_tracer_options())
        .await
        .expect("under-limit tx should trace");

    let over = mine_repeated_calls(&mut node, signer, 3, ARGS_LEN, MAX_TRACE_BYTES).await?;
    let err = node
        .trace_transaction(over, call_tracer_options())
        .await
        .expect_err("over-limit tx should fail to trace");
    let expected = format!("trace byte limit of {MAX_TRACE_BYTES} exceeded");
    assert!(
        err.to_string().contains(&expected),
        "expected `{expected}`, got: {err}"
    );
    Ok(())
}

/// The cap is strictly `>`: a trace whose recorded bytes equal the limit exactly still
/// succeeds; one byte more fails. With `ARGS_LEN`-byte calls and a `2 * ARGS_LEN` cap, two
/// calls land exactly on the limit and three overshoot it.
#[tokio::test]
async fn trace_byte_limit_exact_boundary() -> Result<()> {
    reth_tracing::init_test_tracing();

    let boundary = 2 * usize::from(ARGS_LEN);
    let limit = NonZeroUsize::new(boundary).expect("limit is non-zero");
    let mut node = ArcTestNode::start(ArcSetup::new().with_max_trace_bytes(limit)).await?;
    let signer = node.wallet_signer(0)?;

    let at_limit = mine_repeated_calls(&mut node, signer.clone(), 2, ARGS_LEN, boundary).await?;
    node.trace_transaction(at_limit, call_tracer_options())
        .await
        .expect("a trace recording exactly the limit must succeed");

    let over = mine_repeated_calls(&mut node, signer, 3, ARGS_LEN, boundary).await?;
    let err = node
        .trace_transaction(over, call_tracer_options())
        .await
        .expect_err("one byte over the limit must fail");
    assert!(
        err.to_string()
            .contains(&format!("trace byte limit of {boundary} exceeded")),
        "got: {err}"
    );
    Ok(())
}

/// The budget is per transaction and resets at each transaction boundary. That reset is only
/// observable when a single tracer walks several transactions — i.e. block tracing — so this test
/// traces one block holding two transactions whose input is individually under the cap but jointly
/// over it (2 * 2048 = 4096 > 3000). Both trace successfully only because the budget resets between
/// them; without the reset the second transaction would overflow mid-block. (`debug_traceTransaction`
/// per tx cannot exercise this: each request builds a fresh tracer starting at zero.)
#[tokio::test]
async fn trace_byte_limit_resets_between_transactions() -> Result<()> {
    reth_tracing::init_test_tracing();

    let limit = NonZeroUsize::new(MAX_TRACE_BYTES).expect("limit is non-zero");
    let mut node = ArcTestNode::start(ArcSetup::new().with_max_trace_bytes(limit)).await?;
    let signer = node.wallet_signer(0)?;

    let (contract, _) = deploy_and_mine(
        &mut node,
        signer.clone(),
        repeated_call_contract_deploy_code(CALL_TARGET, 2, ARGS_LEN),
        U256::ZERO,
        500_000,
    )
    .await?;

    // Both transactions go into the SAME block (consecutive pending nonces), so one tracer walks
    // both when the block is traced below.
    let request = || TransactionRequest {
        from: Some(signer.address()),
        to: Some(TxKind::Call(contract)),
        gas: Some(500_000),
        ..Default::default()
    };
    let first = node.send_tx(signer.clone(), request()).await?;
    let second = node.send_tx(signer.clone(), request()).await?;
    node.produce_block().await?;

    let block = node.get_block(BlockNumberOrTag::Latest).await?;
    let txs = &block.transactions;
    assert!(
        txs.hashes().any(|h| h == first) && txs.hashes().any(|h| h == second),
        "both transactions must share one block for the per-tx reset to be exercised"
    );

    // Trace the whole block with a single tracer: each tx must stay under the cap on its own, which
    // only holds if the running byte budget resets at the transaction boundary.
    let results = node
        .trace_block(block.header.hash, call_tracer_options())
        .await?;
    assert_eq!(results.len(), 2, "both txs traced in one block");
    for result in results {
        match result {
            TraceResult::Success { .. } => {}
            TraceResult::Error { error, tx_hash } => panic!(
                "block trace failed for {tx_hash:?}: {error} — the per-tx byte budget did not reset"
            ),
        }
    }
    Ok(())
}

/// A single oversized call trips the cap on its own — the budget is the sum of call input,
/// not a per-call allowance.
#[tokio::test]
async fn trace_byte_limit_single_large_call() -> Result<()> {
    reth_tracing::init_test_tracing();

    const LIMIT: usize = 1024;
    const BIG_ARGS: u16 = 2048;

    let limit = NonZeroUsize::new(LIMIT).expect("limit is non-zero");
    let mut node = ArcTestNode::start(ArcSetup::new().with_max_trace_bytes(limit)).await?;
    let signer = node.wallet_signer(0)?;

    let over = mine_repeated_calls(&mut node, signer, 1, BIG_ARGS, LIMIT).await?;
    let err = node
        .trace_transaction(over, call_tracer_options())
        .await
        .expect_err("a single call larger than the cap must fail");
    assert!(
        err.to_string()
            .contains(&format!("trace byte limit of {LIMIT} exceeded")),
        "got: {err}"
    );
    Ok(())
}

/// The cap is tracer-agnostic: it is charged before the inspector sees a frame, so the
/// prestateTracer hits the same limit as the callTracer.
#[tokio::test]
async fn trace_byte_limit_applies_to_prestate_tracer() -> Result<()> {
    reth_tracing::init_test_tracing();

    let limit = NonZeroUsize::new(MAX_TRACE_BYTES).expect("limit is non-zero");
    let mut node = ArcTestNode::start(ArcSetup::new().with_max_trace_bytes(limit)).await?;
    let signer = node.wallet_signer(0)?;

    let over = mine_repeated_calls(&mut node, signer, 3, ARGS_LEN, MAX_TRACE_BYTES).await?;
    let err = node
        .trace_transaction(over, prestate_tracer_options())
        .await
        .expect_err("over-limit tx should fail to trace under prestateTracer too");
    assert!(
        err.to_string()
            .contains(&format!("trace byte limit of {MAX_TRACE_BYTES} exceeded")),
        "got: {err}"
    );
    Ok(())
}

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

//! Cross-check of a block's native balance changes across independent sources: per
//! transaction the EIP-7708 Transfer logs, the `callTracer` frames with and without logs, the
//! parity `trace` output, and the `prestateTracer` diff, and for the block the account state
//! the node stored.
//!
//! Arc credits the whole fee, base fee included, to the block's fee recipient, so the
//! receipt-derived sources move the fee from the sender to the fee recipient like a transfer.
//!
//! Logs and call frames record mint and burn against the zero address, which state holds as
//! an ordinary account. A comparison against a state source leaves the zero address out of
//! both sides.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;

use alloy_consensus::BlockHeader;
use alloy_primitives::{Address, B256, I256, U256};
use alloy_rpc_types_eth::{BlockId, TransactionReceipt};
use alloy_rpc_types_trace::geth::{
    CallFrame, GethDebugBuiltInTracerType, GethDebugTracerConfig, GethDebugTracerType,
    GethDebugTracingOptions, GethTrace, PreStateConfig, PreStateFrame, TraceResult,
};
use alloy_rpc_types_trace::parity::{Action, CallType, LocalizedTransactionTrace};
use alloy_sol_types::SolInterface;
use arc_evm_node::rpc_types::ArcRpcReceipt;
use arc_precompiles::{
    INativeCoinAuthority::INativeCoinAuthorityCalls, NATIVE_COIN_AUTHORITY_ADDRESS,
};
use eyre::Result;
use reth_provider::{AccountReader, ChangeSetReader, HeaderProvider, StateProviderFactory};

use crate::eip7708::{
    call_tracer_options, receipt_transfers, trace_logged_transfers, TransferEntry,
};
use crate::ArcTestNode;

/// A source of the native balance changes that
/// [`ArcTestNode::assert_balance_changes`] compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalanceSource {
    /// The receipt's EIP-7708 Transfer logs, plus the fee.
    Logs,
    /// The `callTracer` frames that persisted, with logs, plus the fee. Includes the
    /// `NativeCoinAuthority` mint, burn, and transfer calls behind the NativeFiatToken
    /// ERC-20 interface.
    CallTrace,
    /// The same `callTracer` frames without logs. Skipping [`Self::CallTrace`] skips this too.
    CallTraceWithoutLogs,
    /// The parity `trace` output, plus the fee.
    Parity,
    /// The `prestateTracer` diff.
    StateDiff,
    /// The account changesets the node stored for the block, against the post-block state.
    ///
    /// This covers the whole block, so a transaction that skips it skips it for its block.
    BlockState,
}

impl BalanceSource {
    fn records_supply(self) -> bool {
        matches!(
            self,
            Self::Logs | Self::CallTrace | Self::CallTraceWithoutLogs | Self::Parity
        )
    }
}

/// Selects the [`BalanceSource`]s a transaction skips.
pub(crate) type SkipFilter =
    Box<dyn Fn(&TransactionReceipt<ArcRpcReceipt>) -> &'static [BalanceSource] + Send + Sync>;

/// Net native balance change per address.
type NetTransfers = BTreeMap<Address, I256>;

/// Asserts that every source of the native balance changes in `block_hash` agrees.
///
/// Fetches the block's receipts once and runs each tracer over the block once. When a
/// transaction skips a tracer, the block's other transactions are traced one by one, since a
/// block trace fails as a whole.
pub(crate) async fn assert_block(node: &ArcTestNode, block_hash: B256) -> Result<()> {
    let header = node
        .node
        .inner
        .provider()
        .header(block_hash)?
        .ok_or_else(|| eyre::eyre!("header for block {block_hash} not found"))?;
    let number = header.number();
    let beneficiary = header.beneficiary();

    let receipts = node
        .get_block_receipts(BlockId::Hash(block_hash.into()))
        .await?;
    let skips: Vec<Vec<BalanceSource>> = receipts
        .iter()
        .map(|receipt| node.skipped_balance_sources(receipt))
        .collect();
    let call_traces = traces(
        node,
        block_hash,
        &receipts,
        &skips,
        BalanceSource::CallTrace,
        call_tracer_options(true),
    )
    .await?;
    let call_traces_without_logs = traces(
        node,
        block_hash,
        &receipts,
        &skips,
        BalanceSource::CallTraceWithoutLogs,
        call_tracer_options(false),
    )
    .await?;
    let parity = parity_traces(node, block_hash, &receipts, &skips).await?;
    let state_diffs = traces(
        node,
        block_hash,
        &receipts,
        &skips,
        BalanceSource::StateDiff,
        prestate_diff_options(),
    )
    .await?;

    let mut block_expected = Some(NetTransfers::new());
    for (index, receipt) in receipts.iter().enumerate() {
        let skip = &skips[index];
        let call_trace = call_traces[index].as_ref();
        let call_trace_without_logs = call_traces_without_logs[index].as_ref();
        let parity_trace = parity[index].as_deref();
        let state_diff = state_diffs[index].clone();
        let label = format!("block {number} tx {}", receipt.transaction_hash);
        let fee = U256::from(receipt.effective_gas_price)
            .checked_mul(U256::from(receipt.gas_used))
            .expect("fee fits in U256");

        let mut sources = Vec::new();
        if !skipped(skip, BalanceSource::Logs) {
            let mut net = receipt_log_transfers(receipt)?;
            move_value(&mut net, receipt.from, beneficiary, fee);
            sources.push((BalanceSource::Logs, drop_zero(net)));
        }
        if let Some(trace) = call_trace {
            let GethTrace::CallTracer(root) = trace else {
                eyre::bail!("{label}: expected callTracer output, got {trace:?}");
            };
            if !skip.contains(&BalanceSource::Logs) {
                assert_logged_transfers_equal(
                    &label,
                    trace_logged_transfers(root)?,
                    receipt_transfers(receipt)?,
                );
            }
            let mut net = trace_transfers(root);
            move_value(&mut net, receipt.from, beneficiary, fee);
            sources.push((BalanceSource::CallTrace, drop_zero(net)));
        }
        if let Some(trace) = call_trace_without_logs {
            let GethTrace::CallTracer(root) = trace else {
                eyre::bail!("{label}: expected callTracer output, got {trace:?}");
            };
            let mut net = trace_transfers(root);
            move_value(&mut net, receipt.from, beneficiary, fee);
            sources.push((BalanceSource::CallTraceWithoutLogs, drop_zero(net)));
        }
        if let Some(trace) = parity_trace {
            let mut net = parity_transfers(&label, trace)?;
            move_value(&mut net, receipt.from, beneficiary, fee);
            sources.push((BalanceSource::Parity, drop_zero(net)));
        }
        if let Some(trace) = state_diff {
            sources.push((BalanceSource::StateDiff, state_diff_transfers(trace)?));
        }
        assert_sources_agree(&label, &sources);

        block_expected = match (block_expected, sources.first()) {
            (Some(mut sum), Some((_, net))) if !skip.contains(&BalanceSource::BlockState) => {
                for (address, amount) in without_supply(net) {
                    credit(&mut sum, address, amount);
                }
                Some(sum)
            }
            _ => None,
        };
    }

    if let Some(expected) = block_expected {
        assert_nets_equal(
            &format!("block {number}"),
            ("transactions", &drop_zero(expected)),
            (
                "block state",
                &without_supply(&block_state_changes(node, number, block_hash)?),
            ),
        );
    }
    Ok(())
}

fn assert_sources_agree(label: &str, sources: &[(BalanceSource, NetTransfers)]) {
    for (i, (a, a_net)) in sources.iter().enumerate() {
        for (b, b_net) in sources.iter().skip(i + 1) {
            let (a_cmp, b_cmp) = if a.records_supply() && b.records_supply() {
                (Cow::Borrowed(a_net), Cow::Borrowed(b_net))
            } else {
                (
                    Cow::Owned(without_supply(a_net)),
                    Cow::Owned(without_supply(b_net)),
                )
            };
            assert_nets_equal(label, (a, &a_cmp), (b, &b_cmp));
        }
    }
}

/// Addresses whose net change differs between `a` and `b`, with each side's value.
fn divergences(a: &NetTransfers, b: &NetTransfers) -> Vec<(Address, I256, I256)> {
    a.keys()
        .chain(b.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|address| {
            let a_value = a.get(address).copied().unwrap_or(I256::ZERO);
            let b_value = b.get(address).copied().unwrap_or(I256::ZERO);
            (a_value != b_value).then_some((*address, a_value, b_value))
        })
        .collect()
}

/// Panics with the diverging addresses, like `0xc0ffee01: CallTrace 10000000000000000, Logs 0`.
fn assert_nets_equal(
    label: &str,
    (a_name, a): (impl Debug, &NetTransfers),
    (b_name, b): (impl Debug, &NetTransfers),
) {
    let diverging = divergences(a, b);
    assert!(
        diverging.is_empty(),
        "{label}: net balance changes differ\n{}",
        diverging
            .iter()
            .map(|(address, a_value, b_value)| {
                format!("  {address:#x}: {a_name:?} {a_value}, {b_name:?} {b_value}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// Traces every transaction that does not skip `source`, in block order.
async fn traces(
    node: &ArcTestNode,
    block_hash: B256,
    receipts: &[TransactionReceipt<ArcRpcReceipt>],
    skips: &[Vec<BalanceSource>],
    source: BalanceSource,
    options: GethDebugTracingOptions,
) -> Result<Vec<Option<GethTrace>>> {
    if receipts.is_empty() {
        return Ok(Vec::new());
    }
    if skips.iter().all(|skip| !skipped(skip, source)) {
        let results = node.trace_block(block_hash, options).await?;
        eyre::ensure!(
            results.len() == receipts.len(),
            "{source:?}: block trace returned {} results for {} transactions",
            results.len(),
            receipts.len()
        );
        return results
            .into_iter()
            .zip(receipts)
            .map(|(result, receipt)| match result {
                TraceResult::Success { result, tx_hash } => {
                    eyre::ensure!(
                        tx_hash.is_none_or(|hash| hash == receipt.transaction_hash),
                        "{source:?}: block trace is out of order at {}",
                        receipt.transaction_hash
                    );
                    Ok(Some(result))
                }
                TraceResult::Error { error, .. } => Err(eyre::eyre!(
                    "{source:?}: tracing {} failed: {error}",
                    receipt.transaction_hash
                )),
            })
            .collect();
    }

    let mut traces = Vec::with_capacity(receipts.len());
    for (receipt, skip) in receipts.iter().zip(skips) {
        traces.push(if skipped(skip, source) {
            None
        } else {
            Some(
                node.trace_transaction(receipt.transaction_hash, options.clone())
                    .await?,
            )
        });
    }
    Ok(traces)
}

/// Parity traces for every transaction that does not skip [`BalanceSource::Parity`].
async fn parity_traces(
    node: &ArcTestNode,
    block_hash: B256,
    receipts: &[TransactionReceipt<ArcRpcReceipt>],
    skips: &[Vec<BalanceSource>],
) -> Result<Vec<Option<Vec<LocalizedTransactionTrace>>>> {
    if receipts.is_empty() {
        return Ok(Vec::new());
    }
    if skips
        .iter()
        .all(|skip| !skipped(skip, BalanceSource::Parity))
    {
        let grouped = group_parity_traces(node.parity_trace_block(block_hash).await?);
        return receipts
            .iter()
            .map(|receipt| {
                grouped
                    .get(&receipt.transaction_hash)
                    .cloned()
                    .map(Some)
                    .ok_or_else(|| {
                        eyre::eyre!("parity trace for {} is missing", receipt.transaction_hash)
                    })
            })
            .collect();
    }

    let mut traces = Vec::with_capacity(receipts.len());
    for (receipt, skip) in receipts.iter().zip(skips) {
        traces.push(if skipped(skip, BalanceSource::Parity) {
            None
        } else {
            Some(
                node.parity_trace_transaction(receipt.transaction_hash)
                    .await?,
            )
        });
    }
    Ok(traces)
}

fn group_parity_traces(
    traces: Vec<LocalizedTransactionTrace>,
) -> BTreeMap<B256, Vec<LocalizedTransactionTrace>> {
    let mut grouped: BTreeMap<B256, Vec<LocalizedTransactionTrace>> = BTreeMap::new();
    for trace in traces {
        if let Some(hash) = trace.transaction_hash {
            grouped.entry(hash).or_default().push(trace);
        }
    }
    grouped
}

/// Sums the native value the parity traces report as persisted.
///
/// A trace with an error, and every trace under it, contributed nothing. `NativeCoinAuthority`
/// mint, burn, and transfer calls move balance without a trace value.
fn parity_transfers(label: &str, traces: &[LocalizedTransactionTrace]) -> Result<NetTransfers> {
    let failed = traces
        .iter()
        .filter(|trace| trace.trace.error.is_some())
        .map(|trace| trace.trace.trace_address.clone())
        .collect::<Vec<_>>();
    let mut net = NetTransfers::new();
    for localized in traces {
        let trace = &localized.trace;
        if failed
            .iter()
            .any(|prefix| trace.trace_address.starts_with(prefix))
        {
            continue;
        }
        match &trace.action {
            Action::Call(call) if call.call_type == CallType::Call => {
                move_value(&mut net, call.from, call.to, call.value);
                if call.to == NATIVE_COIN_AUTHORITY_ADDRESS {
                    native_coin_authority_move(&mut net, &call.input);
                }
            }
            Action::Create(create) => {
                let to = trace
                    .result
                    .as_ref()
                    .and_then(|output| output.created_contract())
                    .ok_or_else(|| eyre::eyre!("{label}: create trace has no created address"))?;
                move_value(&mut net, create.from, to, create.value);
            }
            Action::Selfdestruct(selfdestruct) => move_value(
                &mut net,
                selfdestruct.address,
                selfdestruct.refund_address,
                selfdestruct.balance,
            ),
            Action::Call(_) | Action::Reward(_) => {}
        }
    }
    Ok(drop_zero(net))
}

fn skipped(skip: &[BalanceSource], source: BalanceSource) -> bool {
    skip.contains(&source)
        || (source == BalanceSource::CallTraceWithoutLogs
            && skip.contains(&BalanceSource::CallTrace))
}

fn prestate_diff_options() -> GethDebugTracingOptions {
    GethDebugTracingOptions {
        tracer: Some(GethDebugTracerType::BuiltInTracer(
            GethDebugBuiltInTracerType::PreStateTracer,
        )),
        tracer_config: GethDebugTracerConfig(
            serde_json::to_value(PreStateConfig {
                diff_mode: Some(true),
                ..Default::default()
            })
            .expect("prestate config serializes"),
        ),
        ..Default::default()
    }
}

fn credit(net: &mut NetTransfers, address: Address, amount: I256) {
    let entry = net.entry(address).or_insert(I256::ZERO);
    *entry = entry.checked_add(amount).expect("net transfer overflow");
}

fn move_value(net: &mut NetTransfers, from: Address, to: Address, value: U256) {
    let amount = signed(value);
    credit(net, from, -amount);
    credit(net, to, amount);
}

fn drop_zero(net: NetTransfers) -> NetTransfers {
    net.into_iter().filter(|(_, v)| !v.is_zero()).collect()
}

fn without_supply(net: &NetTransfers) -> NetTransfers {
    net.iter()
        .filter(|(address, _)| **address != Address::ZERO)
        .map(|(address, amount)| (*address, *amount))
        .collect()
}

fn signed(value: U256) -> I256 {
    I256::try_from(value).expect("balance fits in I256")
}

/// Sums the EIP-7708 Transfer logs in the receipt.
fn receipt_log_transfers(receipt: &TransactionReceipt<ArcRpcReceipt>) -> Result<NetTransfers> {
    let mut net = NetTransfers::new();
    for (from, to, value) in receipt_transfers(receipt)? {
        move_value(&mut net, from, to, value);
    }
    Ok(drop_zero(net))
}

/// Panics unless the trace and the receipt report the same EIP-7708 transfers.
///
/// Compares `(from, to, value)` entries rather than balance nets or a log count: a trace log
/// with the wrong counterparty or value leaves every net and the count unchanged. Order is not
/// compared. The callTracer groups logs by frame, so its walk order differs from execution
/// order when a frame logs after a child call, and its per-log `index` is not renumbered after
/// a rollback.
fn assert_logged_transfers_equal(
    label: &str,
    mut trace: Vec<TransferEntry>,
    mut receipt: Vec<TransferEntry>,
) {
    trace.sort_unstable();
    receipt.sort_unstable();
    assert_eq!(
        trace, receipt,
        "{label}: callTracer withLog Transfer logs must equal the receipt's (from, to, value)"
    );
}

/// Applies the native move of a `NativeCoinAuthority` call, which moves balance without a
/// frame value. Mint and burn use the zero address as the counterparty, as their EIP-7708
/// Transfer logs do.
fn native_coin_authority_move(net: &mut NetTransfers, input: &[u8]) {
    match INativeCoinAuthorityCalls::abi_decode(input) {
        Ok(INativeCoinAuthorityCalls::transfer(call)) => {
            move_value(net, call.from, call.to, call.amount)
        }
        Ok(INativeCoinAuthorityCalls::mint(call)) => {
            move_value(net, Address::ZERO, call.to, call.amount)
        }
        Ok(INativeCoinAuthorityCalls::burn(call)) => {
            move_value(net, call.from, Address::ZERO, call.amount)
        }
        Ok(INativeCoinAuthorityCalls::totalSupply(_)) | Err(_) => {}
    }
}

/// Sums the native value moved by the call frames that persisted: frame values, and the
/// `NativeCoinAuthority` mint, burn, and transfer calls.
///
/// A frame with an error reverts its whole subtree, so neither the frame nor its descendants
/// contribute. A call that succeeded under a parent that then reverted keeps its value and
/// has no error of its own, and that value did not persist.
fn trace_transfers(root: &CallFrame) -> NetTransfers {
    fn walk(frame: &CallFrame, net: &mut NetTransfers) {
        if frame.error.is_some() {
            return;
        }
        let moves_value = matches!(
            frame.typ.as_str(),
            "CALL" | "CREATE" | "CREATE2" | "SELFDESTRUCT"
        );
        if let (true, Some(value), Some(to)) = (moves_value, frame.value, frame.to) {
            move_value(net, frame.from, to, value);
        }
        if frame.typ == "CALL" && frame.to == Some(NATIVE_COIN_AUTHORITY_ADDRESS) {
            native_coin_authority_move(net, &frame.input);
        }
        for child in &frame.calls {
            walk(child, net);
        }
    }
    let mut net = NetTransfers::new();
    walk(root, &mut net);
    drop_zero(net)
}

/// Balance change per address from the `prestateTracer` diff.
///
/// The tracer omits unchanged fields, so a missing `pre` balance is a created or
/// zero-balance account and a missing `post` balance is a cleared or unchanged one.
fn state_diff_transfers(diff_trace: GethTrace) -> Result<NetTransfers> {
    let GethTrace::PreStateTracer(PreStateFrame::Diff(diff)) = diff_trace else {
        eyre::bail!("expected prestate diff output, got {diff_trace:?}");
    };
    let addresses: BTreeSet<Address> = diff.pre.keys().chain(diff.post.keys()).copied().collect();
    let mut net = NetTransfers::new();
    for address in addresses {
        let pre = diff.pre.get(&address).and_then(|a| a.balance);
        let post = diff.post.get(&address).and_then(|a| a.balance);
        let delta = match (pre, post) {
            (Some(pre), Some(post)) => signed(post) - signed(pre),
            (Some(pre), None) => {
                // Absent from post: balance unchanged unless the account was cleared.
                if diff.post.contains_key(&address) {
                    I256::ZERO
                } else {
                    -signed(pre)
                }
            }
            (None, Some(post)) => signed(post),
            (None, None) => I256::ZERO,
        };
        credit(&mut net, address, delta);
    }
    Ok(drop_zero(net))
}

/// Balance change per address across the block, read from the node's storage rather than a
/// tracer: the account changesets hold each changed account as it was before the block.
fn block_state_changes(node: &ArcTestNode, number: u64, block_hash: B256) -> Result<NetTransfers> {
    let provider = node.node.inner.provider();
    let post_state = provider.state_by_block_hash(block_hash)?;
    let mut net = NetTransfers::new();
    for before in provider.account_block_changeset(number)? {
        let pre = before.info.map_or(U256::ZERO, |account| account.balance);
        let post = post_state
            .basic_account(&before.address)?
            .map_or(U256::ZERO, |account| account.balance);
        let delta = signed(post)
            .checked_sub(signed(pre))
            .expect("balance change fits in I256");
        credit(&mut net, before.address, delta);
    }
    Ok(drop_zero(net))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;
    use rstest::rstest;

    const A: Address = address!("0x00000000000000000000000000000000c0ffee01");
    const B: Address = address!("0x00000000000000000000000000000000c0ffee02");
    const C: Address = address!("0x00000000000000000000000000000000c0ffee03");

    fn t(from: Address, to: Address, value: u64) -> TransferEntry {
        (from, to, U256::from(value))
    }

    #[test]
    fn logged_transfers_equal_ignores_order() {
        assert_logged_transfers_equal(
            "test",
            vec![t(A, B, 5), t(B, C, 7)],
            vec![t(B, C, 7), t(A, B, 5)],
        );
    }

    /// The trace and the receipt disagree on the logged transfers. The last three cases keep the
    /// log count the same, so only an entry-wise comparison catches them.
    #[rstest]
    #[case::phantom_in_trace(vec![t(A, B, 5), t(A, B, 5)], vec![t(A, B, 5)])]
    #[case::missing_from_trace(vec![], vec![t(A, B, 5)])]
    #[case::wrong_recipient(vec![t(A, C, 5)], vec![t(A, B, 5)])]
    #[case::wrong_value(vec![t(A, B, 4)], vec![t(A, B, 5)])]
    #[case::swapped_direction(vec![t(B, A, 5)], vec![t(A, B, 5)])]
    #[should_panic(expected = "callTracer withLog Transfer logs must equal the receipt's")]
    fn logged_transfers_equal_rejects(
        #[case] trace: Vec<TransferEntry>,
        #[case] receipt: Vec<TransferEntry>,
    ) {
        assert_logged_transfers_equal("test", trace, receipt);
    }

    fn net(entries: &[(Address, i64)]) -> NetTransfers {
        entries
            .iter()
            .map(|(address, value)| (*address, I256::try_from(*value).expect("fits in I256")))
            .collect()
    }

    #[rstest]
    #[case::equal(&[(A, 5)], &[(A, 5)], &[])]
    #[case::value_differs(&[(A, 5)], &[(A, 7)], &[(A, 5, 7)])]
    #[case::missing_on_right(&[(A, 5)], &[], &[(A, 5, 0)])]
    #[case::missing_on_left(&[], &[(B, -3)], &[(B, 0, -3)])]
    #[case::only_differing_addresses(&[(A, 5), (B, 1)], &[(A, 5), (B, 2)], &[(B, 1, 2)])]
    fn divergences_lists_each_differing_address(
        #[case] a: &[(Address, i64)],
        #[case] b: &[(Address, i64)],
        #[case] expected: &[(Address, i64, i64)],
    ) {
        let expected: Vec<_> = expected
            .iter()
            .map(|(address, x, y)| {
                (
                    *address,
                    I256::try_from(*x).expect("fits in I256"),
                    I256::try_from(*y).expect("fits in I256"),
                )
            })
            .collect();
        assert_eq!(divergences(&net(a), &net(b)), expected);
    }

    #[test]
    #[should_panic(expected = "0x00000000000000000000000000000000c0ffee01: CallTrace 5, Logs 0")]
    fn assert_nets_equal_names_the_diverging_address_and_sources() {
        assert_nets_equal(
            "block 1 tx 0x01",
            (BalanceSource::CallTrace, &net(&[(A, 5)])),
            (BalanceSource::Logs, &net(&[])),
        );
    }

    #[test]
    fn assert_nets_equal_accepts_equal_nets() {
        assert_nets_equal(
            "block 1 tx 0x01",
            (BalanceSource::Logs, &net(&[(A, 5)])),
            (BalanceSource::Parity, &net(&[(A, 5)])),
        );
    }
}

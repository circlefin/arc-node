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

//! `eth_simulateV1` with `traceTransfers`.
//!
//! Upstream reth attaches revm-inspectors' `TransferInspector` when a client sets
//! `traceTransfers`. It writes a synthetic `0xeeee…eeee` ERC-7528 `Transfer` log before the EVM
//! takes the frame checkpoint, so every successful transfer was reported twice (next to Arc's
//! EIP-7708 log at `0xffff…fffe`) and every failed transfer left a phantom log.
//!
//! Arc's forked `eth_simulateV1` ignores the flag. These tests pin the exact set of transfer logs
//! for successful and failed transfers: the only transfer logs are Arc's EIP-7708 logs, one per
//! transfer that took effect, and none from a transfer that was rolled back.

use super::helpers;

use alloy_network::ReceiptResponse;
use alloy_primitives::{address, Address, B256, U256};
use alloy_rpc_types_eth::{TransactionInput, TransactionReceipt, TransactionRequest};
use arc_evm_node::rpc_types::ArcRpcReceipt;
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use arc_precompiles::native_coin_control::{
    compute_is_blocklisted_storage_slot, NATIVE_COIN_CONTROL_ADDRESS,
};
use eyre::{eyre, Result};
use helpers::{
    contracts::{
        call_target_with_value_contract_deploy_code, call_then_revert_contract_deploy_code,
        reverting_contract_deploy_code, right_pad_address, selfdestruct_to_contract_deploy_code,
        transfer_then_end_contract_deploy_code, Ending,
    },
    eip7708::{SYSTEM_ADDRESS, TRANSFER_EVENT_SIGNATURE},
    utils::{deploy_and_mine, send_and_mine},
};
use rstest::rstest;
use serde_json::{json, Value};

/// revm-inspectors' `TRANSFER_LOG_EMITTER`: the synthetic native-transfer log that must never appear.
const SYNTHETIC_EMITTER: Address = address!("0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");

/// Account with no balance in genesis.
const RECIPIENT: Address = address!("0x000000000000000000000000000000000000bEEF");

/// Address the blocklist override marks as blocklisted.
const BLOCKED: Address = address!("0x000000000000000000000000000000000000c0dE");

/// One native transfer as reported by a log: `(from, to, amount)`.
type Transfer = (Address, Address, u64);

/// What one simulated call must report.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CallOutcome {
    /// `status` of the call: `true` for success.
    success: bool,
    /// Transfers reported by the call's logs, in log order. Always emitted by `0xffff…fffe`.
    transfers: Vec<Transfer>,
}

fn ok(transfers: &[Transfer]) -> CallOutcome {
    CallOutcome {
        success: true,
        transfers: transfers.to_vec(),
    }
}

fn failed(transfers: &[Transfer]) -> CallOutcome {
    CallOutcome {
        success: false,
        transfers: transfers.to_vec(),
    }
}

/// Contracts deployed on the test chain, and the sender.
struct Fixture {
    node: ArcTestNode,
    sender: Address,
    /// Forwards `msg.value` to the address in `calldata[0..20]` and succeeds whatever the inner
    /// call does.
    forwarder: Address,
    /// Reverts on every call.
    reverter: Address,
    /// Funded with 10 wei; selfdestructs to [`RECIPIENT`].
    selfdestructer: Address,
    /// Calls `selfdestructer`, then reverts: the selfdestruct is rolled back.
    call_then_revert_selfdestruct: Address,
    /// Funded with 10 wei; sends 1 wei to [`RECIPIENT`] and then stops.
    transfer_then_stop: Address,
    /// Funded with 10 wei; sends 1 wei to [`RECIPIENT`] and then reverts.
    transfer_then_revert: Address,
    /// Funded with 10 wei; sends 1 wei to [`RECIPIENT`] and then halts (`INVALID`).
    transfer_then_halt: Address,
}

impl Fixture {
    async fn start() -> Result<Self> {
        reth_tracing::init_test_tracing();
        let mut node = ArcTestNode::start(ArcSetup::new()).await?;
        let signer = node.wallet_signer(0)?;
        let sender = signer.address();

        let (forwarder, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            call_target_with_value_contract_deploy_code(),
            U256::ZERO,
            200_000,
        )
        .await?;
        let (reverter, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            reverting_contract_deploy_code(),
            U256::ZERO,
            200_000,
        )
        .await?;
        let (selfdestructer, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            selfdestruct_to_contract_deploy_code(RECIPIENT),
            U256::from(10),
            200_000,
        )
        .await?;
        let (call_then_revert_selfdestruct, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            call_then_revert_contract_deploy_code(selfdestructer),
            U256::ZERO,
            200_000,
        )
        .await?;
        let (transfer_then_stop, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            transfer_then_end_contract_deploy_code(RECIPIENT, 1, Ending::Stop),
            U256::from(10),
            200_000,
        )
        .await?;
        let (transfer_then_revert, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            transfer_then_end_contract_deploy_code(RECIPIENT, 1, Ending::Revert),
            U256::from(10),
            200_000,
        )
        .await?;

        let (transfer_then_halt, _) = deploy_and_mine(
            &mut node,
            signer.clone(),
            transfer_then_end_contract_deploy_code(RECIPIENT, 1, Ending::Halt),
            U256::from(10),
            200_000,
        )
        .await?;

        Ok(Self {
            node,
            sender,
            forwarder,
            reverter,
            selfdestructer,
            call_then_revert_selfdestruct,
            transfer_then_stop,
            transfer_then_revert,
            transfer_then_halt,
        })
    }

    /// A call from the sender to `to` carrying `value` wei and `input`.
    fn call(&self, to: Address, value: u64, input: Option<String>) -> Value {
        let mut call = json!({
            "from": addr(self.sender),
            "to": addr(to),
            "value": format!("{value:#x}"),
        });
        if let Some(input) = input {
            call["input"] = json!(input);
        }
        call
    }

    /// A call through the forwarder, which sends `value` on to `target`.
    fn forward(&self, target: Address, value: u64) -> Value {
        self.call(
            self.forwarder,
            value,
            Some(right_pad_address(target).to_string()),
        )
    }

    /// Calls `eth_simulateV1` over `latest` with one block, as a client would.
    async fn simulate(
        &self,
        trace_transfers: Option<bool>,
        state_overrides: Value,
        calls: Vec<Value>,
    ) -> Result<Value> {
        let mut payload = json!({
            "blockStateCalls": [{ "stateOverrides": state_overrides, "calls": calls }],
        });
        if let Some(flag) = trace_transfers {
            payload["traceTransfers"] = json!(flag);
        }
        let params = json!([payload, "latest"]).to_string();
        self.node
            .raw_rpc_request("eth_simulateV1", &params)
            .await?
            .map_err(|err| eyre!("eth_simulateV1 failed: {err}"))
    }
}

fn addr(address: Address) -> String {
    format!("{address:#x}")
}

/// State override that marks `account` as blocklisted in the native coin control precompile.
fn blocklist_override(account: Address) -> Value {
    let slot = format!("{:#x}", compute_is_blocklisted_storage_slot(account));
    json!({
        addr(NATIVE_COIN_CONTROL_ADDRESS): {
            "stateDiff": { slot: format!("{:#066x}", 1) },
        },
    })
}

/// Parses an address out of a 32-byte left-padded topic.
fn topic_address(topic: &Value) -> Result<Address> {
    let topic: B256 = topic
        .as_str()
        .ok_or_else(|| eyre!("topic is not a string: {topic}"))?
        .parse()?;
    Ok(Address::from_slice(&topic[12..]))
}

/// Reads every call of the first simulated block into a [`CallOutcome`], asserting on the way that
/// each log is a `Transfer` emitted by the EIP-7708 system address and that none comes from the
/// synthetic emitter.
fn outcomes(result: &Value) -> Result<Vec<CallOutcome>> {
    let calls = result[0]["calls"]
        .as_array()
        .ok_or_else(|| eyre!("no calls in {result}"))?;
    calls
        .iter()
        .map(|call| {
            let success = call["status"] == json!("0x1");
            let transfers = call["logs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|log| {
                    let emitter = log["address"]
                        .as_str()
                        .ok_or_else(|| eyre!("log without address: {log}"))?
                        .parse::<Address>()?;
                    assert_ne!(
                        emitter, SYNTHETIC_EMITTER,
                        "synthetic {SYNTHETIC_EMITTER:#x} log must never be reported; got {result}"
                    );
                    assert_eq!(
                        emitter, SYSTEM_ADDRESS,
                        "only EIP-7708 transfer logs are expected; got {result}"
                    );
                    let topics = log["topics"]
                        .as_array()
                        .ok_or_else(|| eyre!("log without topics: {log}"))?;
                    assert_eq!(topics.len(), 3, "malformed transfer log in {result}");
                    assert_eq!(
                        topics[0]
                            .as_str()
                            .ok_or_else(|| eyre!("topic0 is not a string in {log}"))?
                            .parse::<B256>()?,
                        TRANSFER_EVENT_SIGNATURE
                    );
                    let amount = U256::from_str_radix(
                        log["data"]
                            .as_str()
                            .ok_or_else(|| eyre!("log without data: {log}"))?
                            .trim_start_matches("0x"),
                        16,
                    )?;
                    Ok((
                        topic_address(&topics[1])?,
                        topic_address(&topics[2])?,
                        amount.to::<u64>(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(CallOutcome { success, transfers })
        })
        .collect()
}

/// A transfer scenario: which state overrides and calls to simulate, and what each call must report.
///
/// Every scenario is run with `traceTransfers: true`, the flag that used to add the synthetic log.
#[derive(Debug, Clone, Copy)]
enum Scenario {
    // ---- Transfers that take effect: exactly one EIP-7708 log each, none doubled. ----
    /// EOA to EOA.
    Success,
    /// Two hops: sender to forwarder to recipient.
    SuccessTwoHops,
    /// The same transfer twice in one block: one log per call, not cumulative.
    SuccessTwoCalls,
    /// Inner transfer succeeds and the outer call stops.
    InnerTransferThenStop,

    // ---- Transfers that move nothing: no log of any kind. ----
    /// Zero value.
    ZeroValue,
    /// Sender is the recipient (EIP-7708 emits no log for self-transfers).
    SelfTransfer,

    // ---- Failed transfers: the phantom log must be absent. ----
    /// Top-level callee reverts, so the sender's transfer is rolled back.
    CalleeReverts,
    /// Forwarder's inner call reverts and the forwarder swallows it: the outer call succeeds, but
    /// the inner transfer did not happen.
    NestedCalleeRevertsSwallowed,
    /// Inner transfer succeeds, then its caller reverts: both transfers roll back.
    InnerTransferThenOuterReverts,
    /// A reverted call followed by a good one in the same block: only the good one logs.
    SecondCallReverts,
    /// Frame rejected because the recipient is blocklisted (nested, swallowed by the forwarder).
    NestedBlocklistedRecipient,
    /// Frame rejected because the recipient is the zero address (nested, swallowed).
    NestedZeroAddressRecipient,

    // ---- SELFDESTRUCT moves the contract's balance: one EIP-7708 log, and none if rolled back. ----
    /// The contract selfdestructs to the recipient: its 10 wei move.
    SelfdestructDirect,
    /// 1 wei is sent to the contract, which then selfdestructs: both moves are logged.
    SelfdestructWithValue,
    /// A contract calls the selfdestructer, then reverts at the top level.
    SelfdestructThenTopLevelRevert,
    /// The selfdestruct is rolled back by a nested revert that the forwarder swallows. The outer
    /// call succeeds. The 10 wei did not move.
    SelfdestructRolledBackNestedSwallowed,

    // ---- Failures at the top level (see `simulate_top_level_failure_returns_no_logs`). ----
    /// The sender sends value straight to a blocklisted address. The whole request fails.
    TopLevelBlocklistedRecipient,
    /// The sender sends value straight to the zero address.
    TopLevelZeroAddressRecipient,
    /// An inner transfer succeeds, then the outer call halts with an invalid opcode.
    InnerTransferThenOuterHalts,
}

impl Scenario {
    /// State overrides for the simulated block.
    fn state_overrides(self) -> Value {
        match self {
            Self::NestedBlocklistedRecipient | Self::TopLevelBlocklistedRecipient => {
                blocklist_override(BLOCKED)
            }
            _ => json!({}),
        }
    }

    /// The calls to simulate, and the outcome each must have.
    fn calls(self, f: &Fixture) -> (Vec<Value>, Vec<CallOutcome>) {
        let (s, fw) = (f.sender, f.forwarder);
        match self {
            Self::Success => (
                vec![f.call(RECIPIENT, 1, None)],
                vec![ok(&[(s, RECIPIENT, 1)])],
            ),
            Self::SuccessTwoHops => (
                vec![f.forward(RECIPIENT, 3)],
                vec![ok(&[(s, fw, 3), (fw, RECIPIENT, 3)])],
            ),
            Self::SuccessTwoCalls => (
                vec![f.call(RECIPIENT, 1, None), f.call(RECIPIENT, 1, None)],
                vec![ok(&[(s, RECIPIENT, 1)]), ok(&[(s, RECIPIENT, 1)])],
            ),
            Self::InnerTransferThenStop => (
                vec![f.call(f.transfer_then_stop, 2, None)],
                vec![ok(&[
                    (s, f.transfer_then_stop, 2),
                    (f.transfer_then_stop, RECIPIENT, 1),
                ])],
            ),
            Self::ZeroValue => (vec![f.call(RECIPIENT, 0, None)], vec![ok(&[])]),
            Self::SelfTransfer => (vec![f.call(s, 1, None)], vec![ok(&[])]),
            Self::CalleeReverts => (vec![f.call(f.reverter, 1, None)], vec![failed(&[])]),
            Self::NestedCalleeRevertsSwallowed => {
                (vec![f.forward(f.reverter, 1)], vec![ok(&[(s, fw, 1)])])
            }
            Self::InnerTransferThenOuterReverts => (
                vec![f.call(f.transfer_then_revert, 2, None)],
                vec![failed(&[])],
            ),
            Self::SecondCallReverts => (
                vec![f.call(RECIPIENT, 1, None), f.call(f.reverter, 1, None)],
                vec![ok(&[(s, RECIPIENT, 1)]), failed(&[])],
            ),
            Self::NestedBlocklistedRecipient => {
                (vec![f.forward(BLOCKED, 1)], vec![ok(&[(s, fw, 1)])])
            }
            Self::NestedZeroAddressRecipient => {
                (vec![f.forward(Address::ZERO, 1)], vec![ok(&[(s, fw, 1)])])
            }
            Self::SelfdestructDirect => (
                vec![f.call(f.selfdestructer, 0, None)],
                vec![ok(&[(f.selfdestructer, RECIPIENT, 10)])],
            ),
            Self::SelfdestructWithValue => (
                vec![f.call(f.selfdestructer, 1, None)],
                vec![ok(&[
                    (s, f.selfdestructer, 1),
                    (f.selfdestructer, RECIPIENT, 11),
                ])],
            ),
            Self::SelfdestructThenTopLevelRevert => (
                vec![f.call(f.call_then_revert_selfdestruct, 0, None)],
                vec![failed(&[])],
            ),
            Self::SelfdestructRolledBackNestedSwallowed => (
                vec![f.forward(f.call_then_revert_selfdestruct, 1)],
                vec![ok(&[(s, fw, 1)])],
            ),
            Self::TopLevelBlocklistedRecipient => (vec![f.call(BLOCKED, 1, None)], vec![]),
            Self::TopLevelZeroAddressRecipient => {
                (vec![f.call(Address::ZERO, 1, None)], vec![failed(&[])])
            }
            Self::InnerTransferThenOuterHalts => (
                vec![f.call(f.transfer_then_halt, 2, None)],
                vec![failed(&[])],
            ),
        }
    }
}

#[rstest]
#[case::success(Scenario::Success)]
#[case::success_two_hops(Scenario::SuccessTwoHops)]
#[case::success_two_calls(Scenario::SuccessTwoCalls)]
#[case::inner_transfer_then_stop(Scenario::InnerTransferThenStop)]
#[case::zero_value(Scenario::ZeroValue)]
#[case::self_transfer(Scenario::SelfTransfer)]
#[case::callee_reverts(Scenario::CalleeReverts)]
#[case::nested_callee_reverts_swallowed(Scenario::NestedCalleeRevertsSwallowed)]
#[case::inner_transfer_then_outer_reverts(Scenario::InnerTransferThenOuterReverts)]
#[case::second_call_reverts(Scenario::SecondCallReverts)]
#[case::nested_blocklisted_recipient(Scenario::NestedBlocklistedRecipient)]
#[case::nested_zero_address_recipient(Scenario::NestedZeroAddressRecipient)]
#[case::selfdestruct_direct(Scenario::SelfdestructDirect)]
#[case::selfdestruct_with_value(Scenario::SelfdestructWithValue)]
#[case::selfdestruct_then_top_level_revert(Scenario::SelfdestructThenTopLevelRevert)]
#[case::selfdestruct_rolled_back_nested_swallowed(Scenario::SelfdestructRolledBackNestedSwallowed)]
#[tokio::test]
async fn simulate_reports_only_the_transfers_that_took_effect(
    #[case] scenario: Scenario,
) -> Result<()> {
    let f = Fixture::start().await?;
    let (calls, expected) = scenario.calls(&f);

    let result = f
        .simulate(Some(true), scenario.state_overrides(), calls)
        .await?;

    assert_eq!(outcomes(&result)?, expected, "{scenario:?}; got {result}");
    Ok(())
}

/// The flag is ignored: absent, `false` and `true` all give the same response, so a client cannot
/// get a different log set by choosing it.
#[rstest]
#[case::absent(None)]
#[case::explicit_false(Some(false))]
#[case::explicit_true(Some(true))]
#[tokio::test]
async fn simulate_logs_do_not_depend_on_trace_transfers(#[case] flag: Option<bool>) -> Result<()> {
    let f = Fixture::start().await?;
    let (calls, expected) = Scenario::SuccessTwoHops.calls(&f);

    let result = f.simulate(flag, json!({}), calls).await?;

    assert_eq!(outcomes(&result)?, expected, "flag {flag:?}; got {result}");
    Ok(())
}

/// How a top-level transfer failure shows up in the response.
#[derive(Debug, Clone, Copy)]
enum Failure {
    /// The whole request fails. The error message contains the text.
    RequestError(&'static str),
    /// The call is reported as failed (`status 0x0`) with no logs. `error.message` contains the text.
    CallFailed(&'static str),
}

/// Transfers that fail at the top level, so no frame is left to keep a log. The expected
/// failure is pinned for each one: a different error would not pass.
///
/// The old code gave the same result here: a failed top-level call carries no logs, and a failed
/// request has no result. These cases guard that this stays true.
#[rstest]
#[case::blocklisted_recipient(
    Scenario::TopLevelBlocklistedRecipient,
    Failure::RequestError("Blocked address")
)]
#[case::zero_address_recipient(
    Scenario::TopLevelZeroAddressRecipient,
    Failure::CallFailed("Zero address not allowed")
)]
#[case::callee_reverts(Scenario::CalleeReverts, Failure::CallFailed("execution reverted"))]
#[case::inner_transfer_then_outer_halts(
    Scenario::InnerTransferThenOuterHalts,
    Failure::CallFailed("InvalidFEOpcode")
)]
#[tokio::test]
async fn simulate_top_level_failure_returns_no_logs(
    #[case] scenario: Scenario,
    #[case] expected: Failure,
) -> Result<()> {
    let f = Fixture::start().await?;
    let (calls, _) = scenario.calls(&f);

    let outcome = f
        .simulate(Some(true), scenario.state_overrides(), calls)
        .await;

    match (expected, outcome) {
        (Failure::RequestError(text), Err(err)) => {
            assert!(
                err.to_string().contains(text),
                "expected {text:?}; got {err}"
            );
        }
        (Failure::CallFailed(text), Ok(result)) => {
            assert_eq!(outcomes(&result)?, vec![failed(&[])], "got {result}");
            let message = result[0]["calls"][0]["error"]["message"]
                .as_str()
                .unwrap_or_default();
            assert!(
                message.contains(text),
                "expected {text:?} in the error; got {result}"
            );
        }
        (expected, outcome) => panic!("expected {expected:?}; got {outcome:?}"),
    }
    Ok(())
}

/// Cross-check: what the simulation reports for a transaction equals what the chain records for
/// the same transaction once mined. Failed transfers must match too: neither logs anything.
#[rstest]
#[case::success_two_hops(Scenario::SuccessTwoHops)]
#[case::inner_transfer_then_stop(Scenario::InnerTransferThenStop)]
#[case::callee_reverts(Scenario::CalleeReverts)]
#[case::nested_callee_reverts_swallowed(Scenario::NestedCalleeRevertsSwallowed)]
#[case::inner_transfer_then_outer_reverts(Scenario::InnerTransferThenOuterReverts)]
#[case::selfdestruct_direct(Scenario::SelfdestructDirect)]
#[case::selfdestruct_with_value(Scenario::SelfdestructWithValue)]
#[case::selfdestruct_rolled_back_nested_swallowed(Scenario::SelfdestructRolledBackNestedSwallowed)]
#[tokio::test]
async fn simulate_logs_equal_mined_receipt_logs(#[case] scenario: Scenario) -> Result<()> {
    let mut f = Fixture::start().await?;
    let (calls, _) = scenario.calls(&f);
    assert_eq!(calls.len(), 1, "parity cases are single-call scenarios");

    let simulated = f.simulate(Some(true), json!({}), calls.clone()).await?;
    let simulated = outcomes(&simulated)?;

    let call = &calls[0];
    let to: Address = call["to"].as_str().unwrap().parse()?;
    let value = u64::from_str_radix(call["value"].as_str().unwrap().trim_start_matches("0x"), 16)?;
    let input = call["input"].as_str().map(str::to_owned);
    let signer = f.node.wallet_signer(0)?;
    let receipt =
        send_and_mine(&mut f.node, signer, tx_request(f.sender, to, value, input)).await?;

    assert_eq!(receipt.status(), simulated[0].success, "{scenario:?}");
    assert_eq!(
        receipt_transfers(&receipt)?,
        simulated[0].transfers,
        "{scenario:?}"
    );
    Ok(())
}

/// A contract that selfdestructs in its own init code, in the transaction that creates it. The
/// creation moves 5 wei into the new account and the selfdestruct moves them out: two logs, and no
/// synthetic copy of either.
#[tokio::test]
async fn simulate_create_that_selfdestructs_in_init_code() -> Result<()> {
    let f = Fixture::start().await?;
    // `PUSH20 <RECIPIENT> SELFDESTRUCT`
    let init_code = format!("0x73{}ff", alloy_primitives::hex::encode(RECIPIENT));
    let create = json!({ "from": addr(f.sender), "value": "0x5", "input": init_code });

    let result = f.simulate(Some(true), json!({}), vec![create]).await?;

    let outcomes = outcomes(&result)?;
    assert_eq!(outcomes.len(), 1, "got {result}");
    assert!(outcomes[0].success, "got {result}");
    let [first, second] = outcomes[0].transfers[..] else {
        panic!("expected exactly 2 transfer logs, got {result}");
    };
    let created = first.1;
    assert_eq!(first, (f.sender, created, 5), "got {result}");
    assert_eq!(second, (created, RECIPIENT, 5), "got {result}");
    Ok(())
}

fn tx_request(from: Address, to: Address, value: u64, input: Option<String>) -> TransactionRequest {
    TransactionRequest {
        from: Some(from),
        to: Some(TxKind::Call(to)),
        value: Some(U256::from(value)),
        gas: Some(300_000),
        input: TransactionInput::new(
            input
                .map(|hex| hex.parse().expect("valid calldata"))
                .unwrap_or_default(),
        ),
        ..Default::default()
    }
}

/// Transfers recorded in a mined receipt, asserting each log is an EIP-7708 `Transfer`.
fn receipt_transfers(receipt: &TransactionReceipt<ArcRpcReceipt>) -> Result<Vec<Transfer>> {
    receipt
        .logs()
        .iter()
        .map(|log| {
            assert_eq!(log.address(), SYSTEM_ADDRESS);
            let topics = log.topics();
            assert_eq!(topics[0], TRANSFER_EVENT_SIGNATURE);
            let amount = U256::from_be_slice(log.data().data.as_ref());
            Ok((
                Address::from_slice(&topics[1][12..]),
                Address::from_slice(&topics[2][12..]),
                amount.to::<u64>(),
            ))
        })
        .collect()
}

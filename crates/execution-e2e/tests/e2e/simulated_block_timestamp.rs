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

//! Block timestamps the RPC uses for blocks it builds rather than reads: the pending block and
//! `eth_simulateV1` blocks.

use alloy_primitives::U256;
use alloy_rpc_types_eth::BlockNumberOrTag;
use arc_execution_e2e::{chainspec::LOCAL_DEV, ArcSetup, ArcTestNode};
use arc_shared::chain_ids::MAINNET_CHAIN_ID;
use eyre::{eyre, Result};
use reth_chainspec::Chain;
use std::sync::Arc;

/// Init code that returns `block.timestamp` as a 32-byte word:
/// `TIMESTAMP PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN`.
const RETURN_TIMESTAMP_INITCODE: &str = "0x4260005260206000f3";

fn parse_hex(value: &serde_json::Value) -> Result<U256> {
    let hex = value
        .as_str()
        .ok_or_else(|| eyre!("expected a hex string, got {value}"))?;
    Ok(U256::from_str_radix(hex.trim_start_matches("0x"), 16)?)
}

async fn latest_timestamp(node: &ArcTestNode) -> Result<u64> {
    let block = node.get_block_json(BlockNumberOrTag::Latest).await?;
    Ok(parse_hex(&block["timestamp"])?.to())
}

/// Simulates one block over latest that returns `block.timestamp`, with `block_overrides` as given.
///
/// Returns the simulated header's timestamp and the timestamp the EVM observed.
async fn simulate_timestamp(node: &ArcTestNode, block_overrides: &str) -> Result<(U256, U256)> {
    let params = format!(
        r#"[{{"blockStateCalls":[{{"blockOverrides":{block_overrides},"calls":[{{"input":"{RETURN_TIMESTAMP_INITCODE}"}}]}}]}},"latest"]"#
    );
    let blocks = node
        .raw_rpc_request("eth_simulateV1", &params)
        .await?
        .map_err(|err| eyre!("eth_simulateV1 failed: {err}"))?;
    let block = &blocks[0];
    Ok((
        parse_hex(&block["timestamp"])?,
        parse_hex(&block["calls"][0]["returnData"])?,
    ))
}

#[tokio::test]
async fn pending_call_runs_at_latest_block_timestamp() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    node.produce_block().await?;
    let latest = latest_timestamp(&node).await?;

    let output = node
        .raw_rpc_request(
            "eth_call",
            &format!(r#"[{{"input":"{RETURN_TIMESTAMP_INITCODE}"}},"pending"]"#),
        )
        .await?
        .map_err(|err| eyre!("eth_call on pending failed: {err}"))?;

    assert_eq!(parse_hex(&output)?, U256::from(latest));
    Ok(())
}

#[tokio::test]
async fn simulate_accepts_block_at_parent_timestamp() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    node.produce_block().await?;
    let latest = latest_timestamp(&node).await?;

    let (header, observed) =
        simulate_timestamp(&node, &format!(r#"{{"time":"0x{latest:x}"}}"#)).await?;

    assert_eq!((header, observed), (U256::from(latest), U256::from(latest)));
    Ok(())
}

#[tokio::test]
async fn simulate_defaults_to_one_second_after_parent() -> Result<()> {
    reth_tracing::init_test_tracing();

    // Reth's default step comes from the chain's block-time hint: 12 seconds for Arc mainnet,
    // which has none, but one second for localdev's 200 ms hint rounded up.
    let mut spec = (**LOCAL_DEV).clone();
    spec.inner.chain = Chain::from_id(MAINNET_CHAIN_ID);
    let mut node = ArcTestNode::start(ArcSetup::new().with_chain_spec(Arc::new(spec))).await?;
    node.produce_block().await?;
    let latest = latest_timestamp(&node).await?;

    let (header, observed) = simulate_timestamp(&node, "{}").await?;

    let expected = U256::from(latest + 1);
    assert_eq!((header, observed), (expected, expected));
    Ok(())
}

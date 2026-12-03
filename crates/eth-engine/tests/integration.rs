// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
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

#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::unwrap_used
)]

use std::path::Path;
use std::time::{Duration, Instant};

use jsonrpsee::rpc_params;
use serde_json::Value;
use tempfile::TempDir;

use reth_node_builder::{NodeBuilder, NodeConfig};
use reth_rpc_eth_api::helpers::SpawnBlocking;
use reth_tasks::TaskExecutor;

use alloy_rpc_types::{BlockId, BlockNumberOrTag, TransactionRequest};
use arc_consensus_types::header::ArcHeaderFieldsV1;
use arc_consensus_types::payload::{ArcPayload, ArcPayloadV1, EncryptedApsStateRoot};
use arc_consensus_types::{Address, B256};
use arc_eth_engine::engine::Engine;
use arc_eth_engine::errors::EngineApiRpcError;
use arc_eth_engine::ipc::engine_ipc::EngineIPC;
use arc_eth_engine::ipc::ethereum_ipc::EthereumIPC;
use arc_eth_engine::retry::NoRetry;
use arc_evm_node::node::{ArcNode, ArcRpcConfig};
use arc_evm_node::{ArcRpcLimits, DEFAULT_TX_RELAY_TIMEOUT};
use arc_execution_config::addresses_denylist::{
    AddressesDenylistConfig, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, DENYLIST_ADDRESS_LOCALDEV,
};
use arc_execution_config::chainspec::ArcChainSpec;
use arc_execution_config::chainspec::{HeaderVersionProvider, LOCAL_DEV};
use arc_execution_txpool::InvalidTxListConfig;
use arc_shared::assertions::assert_ok;

/// Common test suite for engine implementations
async fn test_engine_common(engine: &Engine, initial_block_number: BlockNumberOrTag) {
    // Test getting chain ID
    let chain_id = engine
        .eth
        .get_chain_id()
        .await
        .expect("Failed to get chain ID");
    assert_eq!(chain_id, "0x539"); // 1337 in hex

    // Test getting genesis block
    let genesis_block = engine
        .eth
        .get_genesis_block()
        .await
        .expect("Failed to get genesis block");
    assert!(
        !genesis_block.block_hash.is_zero(),
        "Genesis hash should not be zero"
    );

    // Test getting a block
    let block = engine
        .eth
        .get_block_by_number(initial_block_number)
        .await
        .expect("Failed to get block");
    assert!(block.is_some(), "Block should exist");

    // Test get signing validator set (queries contract at consensus_height - 1 = 0)
    let validator_set = engine
        .eth
        .get_signing_validator_set(1)
        .await
        .expect("Failed to get signing validator set");
    assert!(
        !validator_set.validators.is_empty(),
        "Validator set should not be empty"
    );

    // Test get consensus params
    let consensus_params = engine
        .eth
        .get_consensus_params(0)
        .await
        .expect("Failed to get consensus params");
    assert!(
        consensus_params.timeouts().propose > Duration::ZERO,
        "Consensus params should have valid timeout_propose"
    );

    // Test exchange capabilities
    let capabilities = engine.check_capabilities().await;
    assert!(
        capabilities.is_ok(),
        "Failed to check capabilities: {:?}",
        capabilities
    );

    // Test generate new block
    let fee_recipient = Address::repeat_byte(0xBE);
    let block = engine
        .generate_block(
            &block.unwrap(),
            Engine::timestamp_now() + 1,
            &fee_recipient,
            Address::ZERO,
            None,
        )
        .await
        .expect("Failed to generate new block");

    // Guard against ArcPayload's canonical hash drifting from the EL's block hash.
    assert_eq!(
        assert_ok!(block.canonical_block_hash()),
        block.block_hash(),
        "ArcPayload::canonical_block_hash drifted from the execution layer's block hash",
    );

    // Test notify new block
    let status = engine
        .notify_new_block(&block, Vec::new(), None)
        .await
        .expect("Failed to notify new block");
    assert!(
        status.status.is_valid(),
        "Block validation failed: {:?}",
        status
    );

    // The header layout belongs to the chain, so a payload in the layout `LOCAL_DEV` does not stamp
    // is rejected however well formed it is. The two layouts hash differently, so the self-reported
    // hash is rewritten to the other layout's canonical hash. Nothing about the payload is
    // malformed, which is what makes the rejection about the layout alone. A chain that stamps V1
    // reads a V1 payload back as a V1 header: `crates/execution-e2e/tests/e2e/header_version.rs`.
    let other_layout = if LOCAL_DEV.expected_header_version().is_none() {
        let fields = ArcHeaderFieldsV1 {
            height: block.execution_block_number(),
            fork_id: 0,
            timestamp_nanos: block.execution_timestamp() * 1_000_000_000,
            proposer: fee_recipient,
            encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
            next_block_validator_set_hash: Default::default(),
        };
        let mut v1 = ArcPayloadV1::new(block.payload_inner().clone(), fields);
        let canonical_hash = assert_ok!(ArcPayload::V1(v1.clone()).canonical_block_hash());
        v1.inner.payload_inner.payload_inner.block_hash = canonical_hash;
        ArcPayload::V1(v1)
    } else {
        let mut legacy = block.payload_inner().clone();
        let canonical_hash = assert_ok!(ArcPayload::Legacy(legacy.clone()).canonical_block_hash());
        legacy.payload_inner.payload_inner.block_hash = canonical_hash;
        ArcPayload::Legacy(legacy)
    };
    let status = engine
        .notify_new_block(&other_layout, Vec::new(), None)
        .await
        .expect("a payload in the other layout should return a status, not a transport error");
    assert!(
        status.status.is_invalid(),
        "a payload in a layout the chain does not stamp must be rejected: {status:?}"
    );

    // Tampered: the self-reported hash no longer matches the canonical hash. Ingress rejects it with
    // an `Invalid` verdict, which is a status rather than a transport error.
    let mut tampered_inner = block.payload_inner().clone();
    tampered_inner.payload_inner.payload_inner.block_hash = B256::repeat_byte(0xAB);
    let tampered = ArcPayload::Legacy(tampered_inner);
    let status = engine
        .notify_new_block(&tampered, Vec::new(), None)
        .await
        .expect("tampered payload should still return a status, not a transport error");
    assert!(
        status.status.is_invalid(),
        "tampered payload must be rejected as Invalid: {status:?}"
    );

    // Test set latest forkchoice state
    let head_block_hash = engine
        .set_latest_forkchoice_state(block.block_hash())
        .await
        .expect("Failed to set latest forkchoice state");
    assert!(head_block_hash.len() == 32);
}

/// Localdev dev-mode node config serving RPC on the `ipc_path` and `auth_ipc_path` sockets only.
/// Network ports are left to the OS, so nodes in concurrent tests don't collide.
fn dev_node_config(ipc_path: &Path, auth_ipc_path: &Path) -> NodeConfig<ArcChainSpec> {
    let mut node_config: NodeConfig<ArcChainSpec> =
        NodeConfig::new(LOCAL_DEV.clone()).with_unused_ports();
    node_config.rpc.ipcpath = ipc_path.to_string_lossy().to_string();
    node_config.rpc.auth_ipc = true;
    node_config.rpc.auth_ipc_path = auth_ipc_path.to_string_lossy().to_string();
    node_config.rpc.http = false;
    node_config.rpc.ws = false;
    node_config.set_dev(true)
}

fn dev_arc_node() -> ArcNode {
    ArcNode::new(
        ArcRpcConfig::default(),
        InvalidTxListConfig::default(),
        AddressesDenylistConfig::new(
            DENYLIST_ADDRESS_LOCALDEV,
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        ),
        None,
        true,
        true,
        false,
        ArcRpcLimits::default(),
        std::time::Duration::from_secs(0), // disable rebroadcast in integration tests
        Vec::new(),
        DEFAULT_TX_RELAY_TIMEOUT,
    )
}

#[tokio::test]
async fn test_engine() {
    let executor = TaskExecutor::test();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ipc_path = temp_dir.path().join("reth.ipc");
    let auth_ipc_path = temp_dir.path().join("auth.ipc");

    // Build and start the reth node with Arc types
    let node_handle = NodeBuilder::new(dev_node_config(&ipc_path, &auth_ipc_path))
        .testing_node(executor)
        .node(dev_arc_node())
        .launch()
        .await
        .expect("Failed to launch reth node");

    // Spawn the node in a background task
    let node_task = tokio::spawn(async move {
        println!("Node task started, waiting for exit...");
        node_handle
            .node_exit_future
            .await
            .expect("Node exited unexpectedly");
    });

    // Test IPC engine
    {
        let engine = Engine::new_ipc(auth_ipc_path.to_str().unwrap(), ipc_path.to_str().unwrap())
            .await
            .expect("Failed to connect to IPC socket");

        // Configure Osaka activation from the localdev chainspec (chain_id = 1337)
        engine.set_osaka_from_chain_id(1337);

        // Run common engine tests
        test_engine_common(&engine, BlockNumberOrTag::Number(0)).await;

        // Test IPC error handling
        let ipc_client =
            EngineIPC::new_with_timeout(auth_ipc_path.to_str().unwrap(), Duration::from_secs(5))
                .await
                .expect("Failed to build IPC client for error test");
        let params = rpc_params!(1u64);
        let err = ipc_client
            .rpc_request::<Value>(
                "engine_newPayloadV4",
                params,
                Duration::from_secs(5),
                NoRetry,
            )
            .await
            .expect_err("malformed IPC payload should error");
        assert!(
            err.downcast_ref::<EngineApiRpcError>().is_some(),
            "IPC error should downcast to EngineApiRpcError"
        );
    }

    // Shutdown the node at the end of the test
    node_task.abort();
}

#[tokio::test]
async fn test_engine_over_consensus_ipc() {
    let executor = TaskExecutor::test();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ipc_path = temp_dir.path().join("reth.ipc");
    let auth_ipc_path = temp_dir.path().join("auth.ipc");
    let consensus_ipc_path = temp_dir.path().join("consensus.ipc");

    let arc_node = dev_arc_node()
        .with_consensus_ipcpath(Some(consensus_ipc_path.to_string_lossy().to_string()));
    let node_handle = NodeBuilder::new(dev_node_config(&ipc_path, &auth_ipc_path))
        .testing_node(executor)
        .node(arc_node)
        .launch()
        .await
        .expect("Failed to launch reth node");
    let node_task = tokio::spawn(async move {
        node_handle
            .node_exit_future
            .await
            .expect("Node exited unexpectedly");
    });

    // Every `EthereumAPI` call consensus makes goes through the consensus socket.
    let engine = Engine::new_ipc(
        auth_ipc_path.to_str().unwrap(),
        consensus_ipc_path.to_str().unwrap(),
    )
    .await
    .expect("Failed to connect to the consensus IPC socket");
    engine.set_osaka_from_chain_id(1337);

    test_engine_common(&engine, BlockNumberOrTag::Number(0)).await;

    let blocklisted = engine
        .eth
        .is_address_blocklisted(Address::repeat_byte(0xBE), BlockId::latest())
        .await
        .expect("Failed to check the blocklist");
    assert!(!blocklisted);

    let payloads = engine
        .eth
        .get_execution_payloads(&[BlockNumberOrTag::Number(1)])
        .await
        .expect("Failed to get execution payloads");
    assert!(
        matches!(payloads.as_slice(), [Some(_)]),
        "block 1 should be returned: {payloads:?}"
    );

    // Methods outside the consensus set are not served on the consensus socket.
    let eth = EthereumIPC::new(consensus_ipc_path.to_str().unwrap())
        .await
        .expect("Failed to connect to the consensus IPC socket");
    for method in ["eth_blockNumber", "txpool_status"] {
        let err = eth
            .rpc_request::<Value>(method, rpc_params!(), Duration::from_secs(5))
            .await
            .expect_err("method outside the consensus set should be refused");
        assert!(
            format!("{err:?}").contains("Method not found"),
            "{method} should be unknown on the consensus socket: {err:?}"
        );
    }

    node_task.abort();
}

#[tokio::test]
async fn test_consensus_ipc_eth_call_does_not_wait_for_public_permits() {
    // Consensus gives each `eth_call` attempt this long (`ETH_DEFAULT_TIMEOUT`).
    const CONSENSUS_CALL_TIMEOUT: Duration = Duration::from_secs(1);

    let executor = TaskExecutor::test();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let ipc_path = temp_dir.path().join("reth.ipc");
    let auth_ipc_path = temp_dir.path().join("auth.ipc");
    let consensus_ipc_path = temp_dir.path().join("consensus.ipc");

    let arc_node = dev_arc_node()
        .with_consensus_ipcpath(Some(consensus_ipc_path.to_string_lossy().to_string()));
    let node_handle = NodeBuilder::new(dev_node_config(&ipc_path, &auth_ipc_path))
        .testing_node(executor)
        .node(arc_node)
        .launch()
        .await
        .expect("Failed to launch reth node");

    // Hold every blocking-IO permit of the public `EthApi`, as long-running public calls would.
    let public_permits = node_handle
        .node
        .add_ons_handle
        .eth_api()
        .blocking_io_task_guard()
        .clone();
    let all_permits = u32::try_from(public_permits.available_permits()).unwrap();
    let _held = public_permits
        .acquire_many_owned(all_permits)
        .await
        .expect("Failed to hold the public permits");

    let node_task = tokio::spawn(async move {
        node_handle
            .node_exit_future
            .await
            .expect("Node exited unexpectedly");
    });

    // An `eth_call` on the shared socket waits for a public permit until it times out.
    let shared = EthereumIPC::new(ipc_path.to_str().unwrap())
        .await
        .expect("Failed to connect to the IPC socket");
    let call = TransactionRequest::default().to(alloy_primitives::Address::ZERO);
    let err = shared
        .rpc_request::<Value>(
            "eth_call",
            rpc_params!(call, BlockNumberOrTag::Latest),
            CONSENSUS_CALL_TIMEOUT,
        )
        .await
        .expect_err("eth_call on the shared socket should wait for a public permit");
    assert!(
        format!("{err:?}").contains("timed out"),
        "eth_call on the shared socket should time out: {err:?}"
    );

    // The consensus socket has its own permits, so the validator-set read answers on its
    // first attempt.
    let consensus = EthereumIPC::new(consensus_ipc_path.to_str().unwrap())
        .await
        .expect("Failed to connect to the consensus IPC socket");
    let started = Instant::now();
    let validator_set = consensus
        .get_signing_validator_set(1)
        .await
        .expect("Failed to get signing validator set");
    assert!(
        started.elapsed() < CONSENSUS_CALL_TIMEOUT,
        "the validator-set read took {:?}",
        started.elapsed()
    );
    assert!(!validator_set.validators.is_empty());

    node_task.abort();
}

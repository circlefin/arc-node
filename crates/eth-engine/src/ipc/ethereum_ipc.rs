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

use std::time::Duration;

use alloy_rpc_types::{BlockId, BlockNumberOrTag, TransactionRequest};
use alloy_sol_types::SolCall;
use arc_consensus_types::payload::ArcPayload;
use async_trait::async_trait;
use backon::BackoffBuilder;
use eyre::Context;
use jsonrpsee::core::traits::ToRpcParams;
use jsonrpsee::rpc_params;
use serde::de::DeserializeOwned;
use tracing::{debug, error, trace};

use arc_consensus_types::validator_registry::{
    abi_decode_validator_set, getActiveValidatorSetCall, SkippedValidator, ValidatorSetDecodeError,
};
use arc_consensus_types::{Address, ConsensusParams, ValidatorSet};
use arc_execution_config::native_coin_control::NATIVE_COIN_CONTROL_ADDRESS;
use arc_shared::metrics::validator_set::record_skipped_validator;

use crate::abi_utils::{
    abi_decode_consensus_params, abi_decode_is_blocklisted, consensusParamsCall, isBlocklistedCall,
};
use crate::constants::{
    ETH_BATCH_REQUEST_TIMEOUT, ETH_CALL_RETRY, ETH_DEFAULT_TIMEOUT, ETH_GET_BLOCK_RETRY,
    IPC_CLIENT_TIMEOUT, PROTOCOL_CONFIG_ADDRESS, VALIDATOR_REGISTRY_ADDRESS,
};
use crate::engine::EthereumAPI;
use crate::ipc::ipc_builder::Ipc;
use crate::json_structures::*;
use crate::retry::NoRetry;
use crate::rpc_block::RpcBlock;
use crate::sync_payload::payload_from_rpc_block;

/// Logs each active validator dropped for a malformed public key and counts it in
/// `arc_validator_set_skipped_total`.
fn record_skipped_validators(skipped: &[SkippedValidator]) {
    for validator in skipped {
        error!(
            public_key = %format!("0x{}", hex::encode(&validator.public_key)),
            "Skipping active validator with malformed public key: {}",
            validator.reason,
        );
        record_skipped_validator();
    }
}

/// Generate ABI parameters for IPC calls to get active validator set
fn abi_get_active_validator_set_params_ipc(
    block_height: u64,
) -> eyre::Result<(TransactionRequest, BlockNumberOrTag)> {
    // Encode the 4‑byte selector + (no args)
    let calldata = getActiveValidatorSetCall {}.abi_encode();

    let tx_request = TransactionRequest {
        to: Some(alloy_primitives::TxKind::Call(VALIDATOR_REGISTRY_ADDRESS)),
        input: alloy_primitives::Bytes::from(calldata).into(),
        ..Default::default()
    };

    let block_number = BlockNumberOrTag::Number(block_height);

    Ok((tx_request, block_number))
}

/// Generate ABI parameters for IPC calls to get consensus params
fn abi_get_consensus_params_params_ipc(
    block_height: u64,
) -> eyre::Result<(TransactionRequest, BlockNumberOrTag)> {
    // Encode the 4‑byte selector + (no args)
    let calldata = consensusParamsCall {}.abi_encode();

    let tx_request = TransactionRequest {
        to: Some(alloy_primitives::TxKind::Call(PROTOCOL_CONFIG_ADDRESS)),
        input: alloy_primitives::Bytes::from(calldata).into(),
        ..Default::default()
    };

    let block_number = BlockNumberOrTag::Number(block_height);

    Ok((tx_request, block_number))
}

/// IPC client for Ethereum server.
pub struct EthereumIPC {
    ipc: Ipc,
}

impl std::fmt::Display for EthereumIPC {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EthereumIPC:{}", self.ipc.socket_path())
    }
}

impl EthereumIPC {
    /// Create a new `EthereumIPC` struct given the IPC socket path.
    pub async fn new(socket_path: &str) -> eyre::Result<Self> {
        Self::new_with_timeout(socket_path, IPC_CLIENT_TIMEOUT).await
    }

    /// Create a new `EthereumIPC` struct with custom timeout.
    pub async fn new_with_timeout(socket_path: &str, timeout: Duration) -> eyre::Result<Self> {
        let ipc = Ipc::new_with_timeout(socket_path, timeout).await?;
        Ok(Self { ipc })
    }

    /// Returns a future that resolves when the IPC connection closes.
    pub fn on_disconnect(&self) -> impl std::future::Future<Output = ()> + 'static {
        let client = self.ipc.client_arc();
        async move {
            let _ = client.on_disconnect().await;
        }
    }

    /// Send an RPC request to the Ethereum RPC endpoint via IPC.
    pub async fn rpc_request<D: DeserializeOwned>(
        &self,
        method: &str,
        params: impl ToRpcParams + Clone + Send,
        timeout: Duration,
    ) -> eyre::Result<D> {
        self.ipc.rpc_request(method, params, timeout, NoRetry).await
    }

    /// Get the eth1 chain id of the given endpoint.
    pub async fn get_chain_id(&self) -> eyre::Result<String> {
        self.ipc
            .build_rpc_request("eth_chainId", rpc_params!())
            .timeout(ETH_DEFAULT_TIMEOUT)
            .retry(ETH_CALL_RETRY.build())
            .send()
            .await
    }

    /// Get the genesis block.
    pub async fn get_genesis_block(&self) -> eyre::Result<ExecutionBlock> {
        let block: Option<ExecutionBlock> = self
            .rpc_request(
                "eth_getBlockByNumber",
                rpc_params!("0x0", false),
                ETH_DEFAULT_TIMEOUT,
            )
            .await?;

        block.ok_or_else(|| eyre::eyre!("Genesis block not found"))
    }

    /// Get the validator set that signs at the given consensus height.
    /// Queries the registry at `consensus_height - 1` (saturating), because
    /// the set active at height H is the one committed after executing H-1.
    #[tracing::instrument(skip(self))]
    pub async fn get_signing_validator_set(
        &self,
        consensus_height: u64,
    ) -> eyre::Result<ValidatorSet> {
        let block_height = consensus_height.saturating_sub(1);
        let params = abi_get_active_validator_set_params_ipc(block_height)?;
        debug!("eth_call params: {params:?}",);

        // Extract the transaction object and block number from the params tuple
        let (tx_request, block_number) = params;

        let result: String = self
            .ipc
            .build_rpc_request("eth_call", rpc_params!(tx_request, block_number))
            .timeout(ETH_DEFAULT_TIMEOUT)
            .retry(ETH_CALL_RETRY.build())
            .send()
            .await?;

        trace!("eth_call result: {result}");
        let result = hex::decode(result.trim_start_matches("0x"))?;

        // The decoder drops validators whose registry public key does not decode and returns them
        // here, including when no valid key is left. This is the consensus read path, so it owns
        // the ERROR log and the `arc_validator_set_skipped_total` metric. The chain runs on the
        // surviving set until governance removes the bad registrations.
        let decoded = abi_decode_validator_set(&result).inspect_err(|err| {
            if let ValidatorSetDecodeError::Empty { skipped } = err {
                record_skipped_validators(skipped);
            }
        })?;
        record_skipped_validators(&decoded.skipped);
        Ok(decoded.set)
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_consensus_params(&self, block_height: u64) -> eyre::Result<ConsensusParams> {
        let params = abi_get_consensus_params_params_ipc(block_height)?;
        debug!("eth_call params: {params:?}",);

        // Extract the transaction object and block number from the params tuple
        let (tx_request, block_number) = params;

        let result: String = self
            .ipc
            .build_rpc_request("eth_call", rpc_params!(tx_request, block_number))
            .timeout(ETH_DEFAULT_TIMEOUT)
            .retry(ETH_CALL_RETRY.build())
            .send()
            .await?;

        trace!("eth_call result: {result}");
        let result = hex::decode(result.trim_start_matches("0x"))?;

        abi_decode_consensus_params(result)
    }

    /// Returns whether `address` is on the NativeCoinControl blocklist at `block`.
    ///
    /// Calls the precompile's `isBlocklisted(address)` view function through
    /// `eth_call`.
    /// The call leaves `from` unset, so the caller defaults to the zero address.
    /// Arc aborts an `eth_call` from a blocklisted caller, so a blocklisted zero
    /// address would make this return an error instead of the true status. That is
    /// an accepted low risk: the validator-set query already depends on the zero
    /// address staying unblocked.
    #[tracing::instrument(skip(self))]
    pub async fn is_address_blocklisted(
        &self,
        address: Address,
        block: BlockId,
    ) -> eyre::Result<bool> {
        let calldata = isBlocklistedCall {
            account: address.to_alloy_address(),
        }
        .abi_encode();

        let tx_request = TransactionRequest {
            to: Some(alloy_primitives::TxKind::Call(NATIVE_COIN_CONTROL_ADDRESS)),
            input: alloy_primitives::Bytes::from(calldata).into(),
            ..Default::default()
        };

        let result: String = self
            .ipc
            .build_rpc_request("eth_call", rpc_params!(tx_request, block))
            .timeout(ETH_DEFAULT_TIMEOUT)
            .retry(ETH_CALL_RETRY.build())
            .send()
            .await?;

        debug!("eth_call isBlocklisted result: {result}");
        let result = hex::decode(result.trim_start_matches("0x"))?;
        abi_decode_is_blocklisted(result)
    }

    /// Get a block by its number or tag.
    ///
    /// Request failures, including transport, timeout, and JSON-RPC errors, use
    /// [`ETH_GET_BLOCK_RETRY`]. Callers that poll this method count one exhausted
    /// budget as a single failure.
    pub async fn get_block_by_number(
        &self,
        block_number: BlockNumberOrTag,
    ) -> eyre::Result<Option<ExecutionBlock>> {
        let return_full_transaction_objects = false;
        self.ipc
            .build_rpc_request(
                "eth_getBlockByNumber",
                rpc_params!(block_number, return_full_transaction_objects),
            )
            .timeout(ETH_DEFAULT_TIMEOUT)
            .retry(ETH_GET_BLOCK_RETRY.build())
            .send()
            .await
    }

    /// Get a batch of full execution payloads.
    async fn get_execution_payloads(
        &self,
        block_numbers: &[BlockNumberOrTag],
    ) -> eyre::Result<Vec<Option<ArcPayload>>> {
        if block_numbers.is_empty() {
            return Ok(vec![]);
        }
        debug!("EthereumIPC: get_execution_payloads for block_numbers={block_numbers:?}");

        let return_full_transaction_objects = true;
        let params_list = block_numbers
            .iter()
            .map(|block_number| rpc_params![*block_number, return_full_transaction_objects])
            .collect::<Vec<_>>();
        let batch_blocks: Vec<Option<Option<RpcBlock>>> = self
            .ipc
            .batch_request(
                "eth_getBlockByNumber",
                &params_list,
                ETH_BATCH_REQUEST_TIMEOUT,
            )
            .await
            .wrap_err("Failed to send IPC batch request")?;

        let mut results = Vec::with_capacity(block_numbers.len());
        for (idx, block) in batch_blocks.into_iter().enumerate() {
            match block {
                // `None` when the block fails verification, dropping that entry, not the batch.
                Some(Some(b)) => {
                    results.push(payload_from_rpc_block(b));
                }
                Some(None) => {
                    debug!(idx=%idx, block_number=%block_numbers[idx], "No block found for request");
                    results.push(None);
                }
                None => {
                    debug!(idx=%idx, block_number=%block_numbers[idx], "Request failed for block");
                    results.push(None);
                }
            }
        }

        Ok(results)
    }
}

#[async_trait]
impl EthereumAPI for EthereumIPC {
    /// Get the eth1 chain id of the given endpoint.
    async fn get_chain_id(&self) -> eyre::Result<String> {
        self.get_chain_id()
            .await
            .wrap_err("EthereumIPC get_chain_id call failed")
    }

    /// Get the genesis block.
    async fn get_genesis_block(&self) -> eyre::Result<ExecutionBlock> {
        self.get_genesis_block()
            .await
            .wrap_err("EthereumIPC get_genesis_block call failed")
    }

    async fn get_signing_validator_set(&self, consensus_height: u64) -> eyre::Result<ValidatorSet> {
        self.get_signing_validator_set(consensus_height)
            .await
            .wrap_err_with(|| {
                format!(
                    "EthereumIPC get_signing_validator_set call failed for consensus_height={consensus_height}"
                )
            })
    }

    /// Get the consensus parameters at a specific block height.
    async fn get_consensus_params(&self, block_height: u64) -> eyre::Result<ConsensusParams> {
        self.get_consensus_params(block_height).await
    }

    async fn is_address_blocklisted(&self, address: Address, block: BlockId) -> eyre::Result<bool> {
        self.is_address_blocklisted(address, block)
            .await
            .wrap_err_with(|| {
                format!("EthereumIPC is_address_blocklisted call failed for address={address}")
            })
    }

    /// Get a block by its number or tag.
    async fn get_block_by_number(
        &self,
        block_number: BlockNumberOrTag,
    ) -> eyre::Result<Option<ExecutionBlock>> {
        self.get_block_by_number(block_number)
            .await
            .wrap_err_with(|| {
                format!(
                    "EthereumIPC get_block_by_number call failed for block number={block_number}"
                )
            })
    }

    /// Get a batch of full execution payloads.
    async fn get_execution_payloads(
        &self,
        block_numbers: &[BlockNumberOrTag],
    ) -> eyre::Result<Vec<Option<ArcPayload>>> {
        self.get_execution_payloads(block_numbers)
            .await
            .wrap_err_with(|| {
                format!("EthereumIPC get_execution_payloads call failed for block_numbers={block_numbers:?}")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::EngineApiRpcError;
    use crate::sync_payload::test_utils::{
        sample_transaction, self_consistent_block, self_consistent_header, v1_fields,
        with_tampered_hash,
    };
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{address, bytes, TxKind, B256};
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::rpc_header::ArcRpcBlock;
    use arc_consensus_types::SystemTx;
    use arc_shared::assertions::{assert_none, assert_ok, assert_some};
    use rstest::rstest;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::task::JoinHandle;
    use tokio::time::{sleep, Duration};

    #[test]
    fn test_encode_get_valset_params_abi_ipc() {
        let block_number = 4567;
        let (tx_request, block_tag) =
            abi_get_active_validator_set_params_ipc(block_number).unwrap();

        // Check the transaction request has the expected address
        if let Some(alloy_primitives::TxKind::Call(address)) = tx_request.to {
            assert_eq!(address, VALIDATOR_REGISTRY_ADDRESS);
        } else {
            panic!("Expected Call transaction type");
        }

        // Check the block number
        assert_eq!(block_tag, BlockNumberOrTag::Number(block_number));
    }

    #[test]
    fn test_encode_get_consensus_params_abi_ipc() {
        let block_number = 4567;
        let (tx_request, block_tag) = abi_get_consensus_params_params_ipc(block_number).unwrap();

        // Check the transaction request has the expected address
        if let Some(alloy_primitives::TxKind::Call(address)) = tx_request.to {
            assert_eq!(address, PROTOCOL_CONFIG_ADDRESS);
        } else {
            panic!("Expected Call transaction type");
        }

        // Check the block number
        assert_eq!(block_tag, BlockNumberOrTag::Number(block_number));
    }

    /// A Legacy block whose reported hash matches its contents, which the rebuild requires.
    fn create_test_block(
        number: u64,
        parent_hash: &str,
        timestamp: u64,
        gas_used: u64,
    ) -> ArcRpcBlock {
        self_consistent_block(
            number,
            parent_hash.parse().expect("a valid parent hash"),
            timestamp,
            gas_used,
            None,
            vec![],
        )
    }

    /// Successful `eth_getBlockByNumber` reply, or a JSON-RPC error for that block tag.
    type MockBlockReply = Result<Option<serde_json::Value>, (i32, &'static str)>;

    /// Per-tag reply list. Each request advances an index that sticks on the last reply.
    struct MockTagReplies {
        replies: Vec<MockBlockReply>,
        next: AtomicUsize,
    }

    impl MockTagReplies {
        fn new(replies: Vec<MockBlockReply>) -> Self {
            Self {
                replies,
                next: AtomicUsize::new(0),
            }
        }

        fn next_reply(&self) -> Option<&MockBlockReply> {
            if self.replies.is_empty() {
                return None;
            }
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            let idx = i.min(self.replies.len().saturating_sub(1));
            Some(&self.replies[idx])
        }
    }

    async fn start_mock_ipc_server(
        responses: HashMap<String, Option<ArcRpcBlock>>,
    ) -> eyre::Result<(String, MockServerHandle)> {
        let replies = responses
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    vec![Ok(v.map(|block| serde_json::to_value(block).unwrap()))],
                )
            })
            .collect();
        start_mock_ipc_server_replies(replies).await
    }

    async fn start_mock_ipc_server_replies(
        responses: HashMap<String, Vec<MockBlockReply>>,
    ) -> eyre::Result<(String, MockServerHandle)> {
        let temp_dir = tempfile::tempdir()?;
        let socket_path = temp_dir.path().join("mock_ipc.sock");
        let socket_path = socket_path.to_string_lossy().to_string();

        let _ = std::fs::remove_file(&socket_path); // Just in case

        let listener = UnixListener::bind(&socket_path)?;
        let responses = Arc::new(
            responses
                .into_iter()
                .map(|(k, replies)| (k, MockTagReplies::new(replies)))
                .collect::<HashMap<_, _>>(),
        );
        let server_jh = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let responses = responses.clone();
                        tokio::spawn(async move { handle_ipc_connection(stream, responses).await });
                    }
                    Err(e) => {
                        eprintln!("Failed to accept connection: {}", e);
                        break;
                    }
                }
            }
        });

        let handle = MockServerHandle {
            _temp_dir_guard: temp_dir,
            _server_jh: server_jh,
        };

        // Give the server time to breathe
        sleep(Duration::from_millis(50)).await;

        Ok((socket_path, handle))
    }

    struct MockServerHandle {
        _temp_dir_guard: tempfile::TempDir,
        _server_jh: JoinHandle<()>,
    }

    async fn handle_ipc_connection(
        stream: UnixStream,
        responses: Arc<HashMap<String, MockTagReplies>>,
    ) {
        // Big buffer not to complicate this test infra with framing
        let mut buffer = vec![0; 64 * 1024];
        let (mut reader, mut writer) = stream.into_split();

        while let Ok(n) = reader.read(&mut buffer).await {
            if n == 0 {
                break;
            }

            let request_str = String::from_utf8_lossy(&buffer[..n]);
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&request_str) else {
                continue;
            };

            let response = if value.is_array() {
                // Handle batch request
                let batch_request = value.as_array().unwrap();
                let mut batch_response = Vec::new();

                for request in batch_request {
                    let response = handle_single_request(request, &responses);
                    batch_response.push(response);
                }
                // Simulate out-of-order responses
                batch_response.reverse();

                serde_json::Value::Array(batch_response)
            } else {
                // Handle single request
                handle_single_request(&value, &responses)
            };

            let response_str = serde_json::to_string(&response).unwrap() + "\n";

            writer.write_all(response_str.as_bytes()).await.unwrap();
            writer.flush().await.unwrap();
        }
    }

    fn handle_single_request(
        request: &serde_json::Value,
        responses: &HashMap<String, MockTagReplies>,
    ) -> serde_json::Value {
        let Some(method) = request.get("method").and_then(|m| m.as_str()) else {
            return serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32600, "message": "Invalid Request"}
            });
        };
        if method != "eth_getBlockByNumber" {
            return serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.get("id").unwrap_or(&serde_json::Value::Null),
                "error": {"code": -32601, "message": "Method not found"}
            });
        };
        let Some(params) = request.get("params").and_then(|p| p.as_array()) else {
            return serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.get("id").unwrap_or(&serde_json::Value::Null),
                "error": {"code": -32602, "message": "Invalid params"}
            });
        };
        if params.is_empty() {
            return serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.get("id").unwrap_or(&serde_json::Value::Null),
                "error": {"code": -32602, "message": "Invalid params"}
            });
        };
        let Some(block_number) = params[0].as_str() else {
            return serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.get("id").unwrap_or(&serde_json::Value::Null),
                "error": {"code": -32602, "message": "Invalid params"}
            });
        };
        // Honor `return_full_transaction_objects` the way a real node does: `false` returns the
        // body as transaction hashes only. The sync rebuild path asks for `true`; if it ever
        // flipped to `false`, the block would arrive hash-only, the rebuild would drop every
        // transaction, and its `verify_hash` would fail the batch test.
        let full = params
            .get(1)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        match responses
            .get(block_number)
            .and_then(MockTagReplies::next_reply)
        {
            None => {
                // Block number not found in our test data - return null
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request.get("id").unwrap_or(&serde_json::Value::Null),
                    "result": null
                })
            }
            Some(Err((code, message))) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.get("id").unwrap_or(&serde_json::Value::Null),
                "error": {"code": code, "message": message}
            }),
            Some(Ok(result)) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.get("id").unwrap_or(&serde_json::Value::Null),
                "result": with_full_flag(result, full)
            }),
        }
    }

    /// Applies `return_full_transaction_objects` to a stored reply: `full` keeps the body as
    /// transaction objects, otherwise it is reduced to hashes.
    fn with_full_flag(block: &Option<serde_json::Value>, full: bool) -> Option<serde_json::Value> {
        block.clone().map(|mut block| {
            if !full {
                if let Some(serde_json::Value::Array(transactions)) = block.get_mut("transactions")
                {
                    for transaction in transactions.iter_mut() {
                        *transaction = transaction["hash"].clone();
                    }
                }
            }
            block
        })
    }

    #[tokio::test]
    async fn test_ethereum_ipc_get_genesis_block_success() {
        let genesis_block = create_test_block(
            0,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0,
            0,
        );
        let genesis_hash = genesis_block.header.hash;

        let mut responses = HashMap::new();
        responses.insert("0x0".to_string(), Some(genesis_block));

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let result = ethereum_ipc.get_genesis_block().await.unwrap();
        assert_eq!(result.block_hash, genesis_hash);
        assert_eq!(result.timestamp, 0);
    }

    #[tokio::test]
    async fn test_ethereum_ipc_get_genesis_block_not_found() {
        let responses = HashMap::new(); // No blocks available

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let err = ethereum_ipc.get_genesis_block().await.unwrap_err();
        assert!(err.to_string().contains("Genesis block not found"));
    }

    /// A pruned EL answers this call with JSON-RPC code 4444, and genesis recovery
    /// keys off that code. The recovery tests build the error type directly, which
    /// skips the conversion from a wire response, so this pins that a real IPC reply
    /// still arrives as an error the recovery path recognizes.
    #[tokio::test]
    async fn test_ethereum_ipc_get_genesis_block_pruned_history_is_recognized() {
        let mut responses = HashMap::new();
        responses.insert(
            "0x0".to_string(),
            vec![Err((4444, "pruned history unavailable"))],
        );

        let (socket_path, _handle) = start_mock_ipc_server_replies(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let err = ethereum_ipc.get_genesis_block().await.unwrap_err();

        assert!(
            EngineApiRpcError::report_is_pruned_history(&err),
            "recovery would not fire for a real pruned-history reply: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_get_block_by_number_retries_a_transient_error() {
        let block = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            1000,
            0,
        );

        let mut responses = HashMap::new();
        responses.insert(
            "latest".to_string(),
            vec![
                Err((-32000, "temporarily unavailable")),
                Ok(Some(serde_json::to_value(block).unwrap())),
            ],
        );

        let (socket_path, _handle) = start_mock_ipc_server_replies(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let result = ethereum_ipc
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await
            .unwrap()
            .expect("block after a transient error");
        assert_eq!(result.block_number, 1);
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_success() {
        let block1 = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            0,
        );
        let block2 = create_test_block(
            2,
            "0x1234567890123456789012345678901234567890123456789012345678901234",
            0xc8,
            26000,
        );

        let mut responses = HashMap::new();
        responses.insert("0x1".to_string(), Some(block1));
        responses.insert("0x2".to_string(), Some(block2));

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1), BlockNumberOrTag::Number(2)];
        let result = assert_ok!(ethereum_ipc.get_execution_payloads(&block_numbers).await);

        assert_eq!(result.len(), 2);
        let payload1 = assert_some!(result[0].as_ref());
        let payload2 = assert_some!(result[1].as_ref());

        assert_eq!(payload1.execution_block_number(), 1);
        assert_eq!(payload1.gas_used(), 0);
        assert_eq!(payload2.execution_block_number(), 2);
        assert_eq!(payload2.gas_used(), 26000);
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payload_preserves_system_transaction_bytes() {
        let transaction = SystemTx {
            chain_id: 1337,
            nonce: 9,
            gas_limit: 10_000_000,
            from: address!("fffffffffffffffffffffffffffffffffffffffe"),
            to: TxKind::Call(address!("0000000000000000000000000000000000000004")),
            data: bytes!("616476616e63652065706f6368"),
        };
        let expected = transaction.encoded_2718();
        // The rebuild re-derives the transactions root, so the header must commit to the body.
        let header = self_consistent_header(
            1,
            B256::ZERO,
            0x64,
            0,
            None,
            std::slice::from_ref(&transaction),
        );
        let mut block = serde_json::to_value(ArcRpcBlock::<()>::empty(header)).unwrap();
        let mut rpc_transaction = serde_json::to_value(transaction).unwrap();
        rpc_transaction["type"] = serde_json::json!("0x77");
        rpc_transaction["hash"] =
            serde_json::json!(format!("{:#x}", alloy_primitives::keccak256(&expected)));
        block["transactions"] = serde_json::json!([rpc_transaction]);

        let mut responses = HashMap::new();
        responses.insert("0x1".to_string(), vec![Ok(Some(block))]);

        let (socket_path, _handle) = start_mock_ipc_server_replies(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();
        let payloads = ethereum_ipc
            .get_execution_payloads(&[BlockNumberOrTag::Number(1)])
            .await
            .unwrap();

        assert_eq!(
            payloads[0].as_ref().unwrap().transactions()[0].as_ref(),
            expected
        );
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_partial_failure() {
        let block1 = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            33344,
        );

        let mut responses = HashMap::new();
        responses.insert("0x1".to_string(), Some(block1));
        responses.insert("0x999".to_string(), None); // Missing block

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1), BlockNumberOrTag::Number(0x999)];
        let result = assert_ok!(ethereum_ipc.get_execution_payloads(&block_numbers).await);

        assert_eq!(result.len(), 2);
        assert_none!(result[1].as_ref());

        let payload = assert_some!(result[0].as_ref());
        assert_eq!(payload.execution_block_number(), 1);
        assert_eq!(payload.gas_used(), 33344);
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_empty_request() {
        let responses = HashMap::new();
        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let result = ethereum_ipc.get_execution_payloads(&[]).await.unwrap();
        assert_eq!(result.len(), 0);
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_all_missing() {
        let responses = HashMap::new(); // No blocks available

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1), BlockNumberOrTag::Number(2)];
        let result = ethereum_ipc
            .get_execution_payloads(&block_numbers)
            .await
            .unwrap();

        assert_eq!(result.len(), 2);
        assert!(result[0].is_none());
        assert!(result[1].is_none());
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_connection_error() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("non_existent_socket.sock");
        let socket_path = socket_path.to_string_lossy().to_string();

        let result = EthereumIPC::new(&socket_path).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_single_block() {
        let block1 = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            12345,
        );

        let mut responses = HashMap::new();
        responses.insert("0x1".to_string(), Some(block1));

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1)];
        let result = assert_ok!(ethereum_ipc.get_execution_payloads(&block_numbers).await);

        assert_eq!(result.len(), 1);
        let payload = assert_some!(result[0].as_ref());
        assert_eq!(payload.execution_block_number(), 1);
        assert_eq!(payload.gas_used(), 12345);
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_response_length_validation() {
        let block1 = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            12345,
        );
        let mut responses = HashMap::new();
        responses.insert("0x1".to_string(), Some(block1));

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1)];
        let result = ethereum_ipc
            .get_execution_payloads(&block_numbers)
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert!(result[0].is_some());
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_invalid_block_data() {
        let mut responses = HashMap::new();
        // None simulates invalid/malformed block data
        responses.insert("0x1".to_string(), None);

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1)];
        let result = ethereum_ipc
            .get_execution_payloads(&block_numbers)
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert!(result[0].is_none());
    }

    #[tokio::test]
    async fn test_ethereum_ipc_batch_payloads_mixed_success_and_errors() {
        let mut responses = HashMap::new();

        // Block 0x1: Success
        let block1 = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            12345,
        );
        responses.insert("0x1".to_string(), Some(block1));

        // Block 0x2: No response (simulates JSON-RPC error)

        // Block 0x3: Success
        let block3 = create_test_block(
            3,
            "0x2222222222222222222222222222222222222222222222222222222222222222",
            0xc8,
            26000,
        );
        responses.insert("0x3".to_string(), Some(block3));

        // Block 0x4: Block not found
        responses.insert("0x4".to_string(), None);

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![
            BlockNumberOrTag::Number(1),
            BlockNumberOrTag::Number(2),
            BlockNumberOrTag::Number(3),
            BlockNumberOrTag::Number(4),
        ];
        let payloads = assert_ok!(
            ethereum_ipc.get_execution_payloads(&block_numbers).await,
            "the batch should succeed even though some requests failed"
        );
        assert_eq!(payloads.len(), 4);

        assert_eq!(
            assert_some!(payloads[0].as_ref(), "block 1 should succeed").execution_block_number(),
            1
        );
        assert_none!(
            payloads[1].as_ref(),
            "block 2 request failed with no response"
        );
        assert_eq!(
            assert_some!(payloads[2].as_ref(), "block 3 should succeed").execution_block_number(),
            3
        );
        assert_none!(payloads[3].as_ref(), "block 4 was not found");
    }

    #[rstest]
    #[case::v1(Some(v1_fields()))]
    #[case::legacy(None)]
    #[tokio::test]
    async fn batch_rebuilds_the_variant_each_response_carried(
        #[case] fields: Option<ArcHeaderFieldsV1>,
    ) {
        let block = self_consistent_block(
            1,
            B256::ZERO,
            0x64,
            12345,
            fields,
            vec![sample_transaction()],
        );
        let block_hash = block.header.hash;
        let responses = HashMap::from([("0x1".to_string(), Some(block))]);

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let result = assert_ok!(
            ethereum_ipc
                .get_execution_payloads(&[BlockNumberOrTag::Number(1)])
                .await
        );

        let payload = assert_some!(result[0].as_ref());
        assert_eq!(payload.fields(), fields);
        assert_eq!(payload.block_hash(), block_hash);
    }

    #[tokio::test]
    async fn batch_drops_only_the_entry_that_fails_verification() {
        let responses = HashMap::from([
            (
                "0x1".to_string(),
                Some(with_tampered_hash(self_consistent_block(
                    1,
                    B256::ZERO,
                    0x64,
                    12345,
                    None,
                    vec![],
                ))),
            ),
            (
                "0x2".to_string(),
                Some(self_consistent_block(
                    2,
                    B256::repeat_byte(0x11),
                    0xc8,
                    26000,
                    None,
                    vec![],
                )),
            ),
        ]);

        let (socket_path, _handle) = start_mock_ipc_server(responses).await.unwrap();
        let ethereum_ipc = EthereumIPC::new(&socket_path).await.unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1), BlockNumberOrTag::Number(2)];
        let result = assert_ok!(ethereum_ipc.get_execution_payloads(&block_numbers).await);

        assert_none!(
            result[0].as_ref(),
            "block 1 reports a hash that is not its own"
        );
        assert_eq!(
            assert_some!(result[1].as_ref(), "block 2 is untouched by block 1").gas_used(),
            26000
        );
    }
}

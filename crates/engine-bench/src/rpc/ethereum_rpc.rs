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

//! Minimal `eth_*` client covering only what the benchmark reads from a remote
//! node: single blocks, and batched full blocks converted to execution payloads.
//!
//! Deliberately not an `EthereumAPI` implementation. The remaining trait methods
//! query Arc contracts, which would drag ABI decoding and contract addresses
//! into this crate for code the benchmark never calls.

use std::collections::HashSet;
use std::time::Duration;

use alloy_rpc_types::BlockNumberOrTag;
use arc_consensus_types::payload::ArcPayload;
use arc_eth_engine::payload_from_rpc_block;
use arc_eth_engine::{json_structures::ExecutionBlock, rpc_block::RpcBlock};
use eyre::Context;
use reqwest::{Client, Url};
use serde::de::DeserializeOwned;
use serde_json::{from_value, json, Value};
use tracing::debug;

use crate::rpc::request_builder::RpcRequestBuilder;

/// RPC client for the Ethereum JSON-RPC server.
pub struct EthereumRPC {
    client: Client,
    url: Url,
    default_timeout: Duration,
    batch_request_timeout: Duration,
}

impl EthereumRPC {
    /// Create a new `EthereumRPC` struct given the URL and request timeouts.
    pub fn new_with_timeouts(
        url: Url,
        default_timeout: Duration,
        batch_request_timeout: Duration,
    ) -> eyre::Result<Self> {
        Ok(Self {
            client: Client::builder().build()?,
            url,
            default_timeout,
            batch_request_timeout,
        })
    }

    /// Building an RPC request to the Ethereum server.
    /// - method: The method to call.
    pub fn build_rpc_request<'a, 'b>(&'a self, method: &'b str) -> RpcRequestBuilder<'a>
    where
        'b: 'a,
    {
        RpcRequestBuilder::new(&self.client, &self.url, method)
    }

    /// Send an RPC request to the Ethereum server.
    /// - method: The method to call.
    /// - params: The parameters to pass to the method.
    /// - timeout: The timeout for the request.
    pub async fn rpc_request<D: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> eyre::Result<D> {
        self.build_rpc_request(method)
            .params(params)
            .timeout(timeout)
            .send()
            .await
    }

    /// Get a block by its number or tag.
    pub async fn get_block_by_number(
        &self,
        block_number: BlockNumberOrTag,
    ) -> eyre::Result<Option<ExecutionBlock>> {
        let return_full_transaction_objects = false;
        let params = json!([block_number, return_full_transaction_objects]);
        self.rpc_request("eth_getBlockByNumber", params, self.default_timeout)
            .await
    }

    /// Get a batch of full execution payloads.
    pub async fn get_execution_payloads(
        &self,
        block_numbers: &[BlockNumberOrTag],
    ) -> eyre::Result<Vec<Option<ArcPayload>>> {
        if block_numbers.is_empty() {
            return Ok(vec![]);
        }
        debug!("EthereumRPC: get_execution_payloads for block_numbers={block_numbers:?}");

        // Build JSON-RPC batch request for full blocks with transactions
        let return_full_transaction_objects = true;
        let batch_requests = block_numbers
            .iter()
            .enumerate()
            .map(|(id, block_number)| {
                json!({
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": [block_number, return_full_transaction_objects],
                    "id": id
                })
            })
            .collect::<Vec<_>>();

        // Send batch request
        let response = self
            .client
            .post(self.url.clone())
            .json(&batch_requests)
            .timeout(self.batch_request_timeout)
            .send()
            .await
            .wrap_err("Failed to send RPC batch request")?;

        let batch_responses: Vec<Value> = response
            .json()
            .await
            .wrap_err("Failed to parse batch response")?;

        // Parse results maintaining order and convert to execution payloads
        let mut results = vec![None; block_numbers.len()];
        let mut processed_ids = HashSet::new();

        for response in batch_responses {
            let (Some(id), Some(result)) = (
                response.get("id").and_then(|v| v.as_u64()),
                response.get("result"),
            ) else {
                if let Some(error) = response.get("error") {
                    debug!("RPC batch response error: {}", error);
                }
                continue;
            };

            #[allow(clippy::cast_possible_truncation)] // bounded by block_numbers.len() below
            let id = id as usize;
            if id >= block_numbers.len() {
                debug!(
                    "Invalid response ID {} for batch of size {}",
                    id,
                    block_numbers.len()
                );
                continue;
            }

            processed_ids.insert(id);

            if result.is_null() {
                debug!(id=%id, block_number=%block_numbers[id], "No block found for request");
                continue;
            }

            // Parse as full block with transactions
            match from_value::<RpcBlock>(result.clone()) {
                Ok(block) => {
                    let Some(payload) = payload_from_rpc_block(block) else {
                        debug!(id=%id, "Dropped RPC block: inconsistent header or hash mismatch");
                        continue;
                    };

                    // Unreachable: results is sized from block_numbers and id was
                    // bounds-checked above.
                    let entry = results
                        .get_mut(id)
                        .ok_or_else(|| eyre::eyre!("result slot {id} missing"))?;
                    *entry = Some(payload);
                }
                Err(e) => {
                    debug!(id=%id, error=%e, "Failed to parse block for request");
                }
            }
        }

        for (idx, block_number) in block_numbers.iter().enumerate() {
            if !processed_ids.contains(&idx) {
                debug!(idx=%idx, block_number=%block_number, "No response received for request");
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
fn test_client(url: reqwest::Url) -> eyre::Result<EthereumRPC> {
    EthereumRPC::new_with_timeouts(url, Duration::from_secs(1), Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{
        Block as ConsensusBlock, BlockBody, Header as ConsensusHeader, TxEnvelope,
    };
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{address, bytes, TxKind, B256};
    use alloy_rpc_types_eth::{Block, Header};
    use arc_consensus_types::header::ArcHeader;
    use arc_consensus_types::SystemTx;
    use arc_shared::assertions::{assert_none, assert_ok, assert_some};
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn create_test_block(
        number: u64,
        parent_hash: &str,
        timestamp: u64,
        gas_used: u64,
    ) -> serde_json::Value {
        create_test_block_over::<TxEnvelope>(number, parent_hash, timestamp, gas_used, &[])
    }

    /// A block whose reported hash commits to `transactions`. The reply carries no transactions;
    /// the caller adds them in the shape the test needs.
    fn create_test_block_over<T: Encodable2718 + Clone>(
        number: u64,
        parent_hash: &str,
        timestamp: u64,
        gas_used: u64,
        transactions: &[T],
    ) -> serde_json::Value {
        let inner = ConsensusHeader {
            number,
            timestamp,
            parent_hash: parent_hash.parse::<B256>().unwrap(),
            gas_used,
            ..Default::default()
        };
        // `get_execution_payloads` verifies the reported hash, so report the one this header and
        // body hash to.
        let consensus = ConsensusBlock::<T, ArcHeader> {
            header: ArcHeader::legacy(inner.clone()),
            body: BlockBody {
                transactions: transactions.to_vec(),
                ommers: vec![],
                withdrawals: None,
            },
        };
        let hash = ArcPayload::from_block_unchecked(B256::ZERO, &consensus)
            .canonical_block_hash()
            .expect("a Legacy payload rebuilds its header");
        let header = Header {
            hash,
            inner,
            ..Default::default()
        };
        let block: Block<()> = Block {
            header,
            ..Default::default()
        };
        serde_json::to_value(block).unwrap()
    }
    #[tokio::test]
    async fn test_ethereum_rpc_batch_payloads_success() {
        let server = MockServer::start().await;

        let block1 = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            12345,
        );
        let block2 = create_test_block(
            2,
            "0x1234567890123456789012345678901234567890123456789012345678901234",
            0xc8,
            26000,
        );

        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": ["0x1", true],
                    "id": 0
                },
                {
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": ["0x2", true],
                    "id": 1
                }
            ])))
            // Reverse order to test matching by ID
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": block2
                },
                {
                    "jsonrpc": "2.0",
                    "id": 0,
                    "result": block1
                }
            ])))
            .mount(&server)
            .await;

        let url = Url::parse(&server.uri()).unwrap();
        let ethereum_rpc = test_client(url).unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1), BlockNumberOrTag::Number(2)];
        let result = assert_ok!(ethereum_rpc.get_execution_payloads(&block_numbers).await);

        assert_eq!(result.len(), 2);
        let payload1 = assert_some!(result[0].as_ref());
        let payload2 = assert_some!(result[1].as_ref());

        assert_eq!(payload1.execution_block_number(), 1);
        assert_eq!(payload1.gas_used(), 12345);
        assert_eq!(payload2.execution_block_number(), 2);
        assert_eq!(payload2.gas_used(), 26000);
    }

    #[tokio::test]
    async fn test_ethereum_rpc_batch_payload_preserves_system_transaction_bytes() {
        let server = MockServer::start().await;
        let transaction = SystemTx {
            chain_id: 1337,
            nonce: 9,
            gas_limit: 10_000_000,
            from: address!("fffffffffffffffffffffffffffffffffffffffe"),
            to: TxKind::Call(address!("0000000000000000000000000000000000000004")),
            data: bytes!("616476616e63652065706f6368"),
        };
        let expected = transaction.encoded_2718();
        let mut block = create_test_block_over(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            0,
            std::slice::from_ref(&transaction),
        );
        let mut rpc_transaction = serde_json::to_value(transaction).unwrap();
        rpc_transaction["type"] = json!("0x77");
        rpc_transaction["hash"] = json!(format!("{:#x}", alloy_primitives::keccak256(&expected)));
        block["transactions"] = json!([rpc_transaction]);

        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "jsonrpc": "2.0",
                "id": 0,
                "result": block
            }])))
            .mount(&server)
            .await;

        let ethereum_rpc = test_client(Url::parse(&server.uri()).unwrap()).unwrap();
        let payloads = ethereum_rpc
            .get_execution_payloads(&[BlockNumberOrTag::Number(1)])
            .await
            .unwrap();

        assert_eq!(
            payloads[0].as_ref().unwrap().transactions()[0].as_ref(),
            expected
        );
    }

    #[tokio::test]
    async fn test_ethereum_rpc_batch_payloads_partial_failure() {
        let server = MockServer::start().await;

        let block1 = create_test_block(
            5,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            33344,
        );

        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": ["0x1", true],
                    "id": 0
                },
                {
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": ["0x999", true],
                    "id": 1
                }
            ])))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "id": 0,
                    "result": block1
                },
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": null
                }
            ])))
            .mount(&server)
            .await;

        let url = Url::parse(&server.uri()).unwrap();
        let ethereum_rpc = test_client(url).unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1), BlockNumberOrTag::Number(0x999)];
        let result = assert_ok!(ethereum_rpc.get_execution_payloads(&block_numbers).await);

        assert_eq!(result.len(), 2);
        let payload = assert_some!(result[0].as_ref());

        assert_eq!(payload.execution_block_number(), 5);
        assert_eq!(payload.gas_used(), 33344);

        assert_none!(result[1].as_ref());
    }

    #[tokio::test]
    async fn test_ethereum_rpc_batch_payloads_response_length_validation() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": ["0x1", true],
                    "id": 0
                }
            ])))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "id": 10, // Invalid ID - too large
                    "result": {
                        "number": "0x1",
                        "hash": "0x1234567890123456789012345678901234567890123456789012345678901234"
                    }
                }
            ])))
            .mount(&server)
            .await;

        let url = Url::parse(&server.uri()).unwrap();
        let ethereum_rpc = test_client(url).unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1)];
        let result = ethereum_rpc
            .get_execution_payloads(&block_numbers)
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert!(result[0].is_none());
    }

    #[tokio::test]
    async fn test_ethereum_rpc_batch_payloads_invalid_block_data() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": ["0x1", true],
                    "id": 0
                }
            ])))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "id": 0,
                    "result": {
                        "number": "0x1",
                        "hash": "invalid_hash",
                        "parentHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
                        "timestamp": "0x64"
                        // Missing many required fields
                    }
                }
            ])))
            .mount(&server)
            .await;

        let url = Url::parse(&server.uri()).unwrap();
        let ethereum_rpc = test_client(url).unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1)];
        let result = ethereum_rpc
            .get_execution_payloads(&block_numbers)
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert!(result[0].is_none());
    }

    #[tokio::test]
    async fn test_ethereum_rpc_batch_payloads_network_error() {
        // Use invalid URL to trigger network error
        let url = Url::parse("http://invalid-host:8545").unwrap();
        let ethereum_rpc = test_client(url).unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1)];
        let result = ethereum_rpc.get_execution_payloads(&block_numbers).await;

        assert!(result.is_err());
        let error_msg = result.unwrap_err().to_string();
        assert!(error_msg.contains("Failed to send RPC batch request"));
    }

    #[tokio::test]
    async fn test_ethereum_rpc_batch_payloads_out_of_range_id() {
        let server = MockServer::start().await;

        let valid_block = create_test_block(
            1,
            "0x0000000000000000000000000000000000000000000000000000000000000000",
            0x64,
            0,
        );

        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_json(json!([
                {
                    "jsonrpc": "2.0",
                    "method": "eth_getBlockByNumber",
                    "params": ["0x1", true],
                    "id": 0
                }
            ])))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "jsonrpc": "2.0",
                "id": 10, // Out of range
                "result": valid_block
            }
            ])))
            .mount(&server)
            .await;

        let url = Url::parse(&server.uri()).unwrap();
        let ethereum_rpc = test_client(url).unwrap();

        let block_numbers = vec![BlockNumberOrTag::Number(1)];
        let result = ethereum_rpc
            .get_execution_payloads(&block_numbers)
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert!(result[0].is_none()); // id was out of range
    }
}

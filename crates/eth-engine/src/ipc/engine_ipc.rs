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

use alloy_rpc_types_engine::{
    ForkchoiceState, ForkchoiceUpdated, PayloadId as AlloyPayloadId, PayloadStatus,
};
use async_trait::async_trait;
use backon::{Backoff, BackoffBuilder};
use jsonrpsee::core::traits::ToRpcParams;
use jsonrpsee::rpc_params;
use serde::de::DeserializeOwned;
use std::time::Duration;

use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_consensus_types::{BlockHash, Bytes, B256};

use crate::capabilities::EngineCapabilities;
use crate::constants::*;
use crate::engine::EngineAPI;
use crate::ipc::ipc_builder::Ipc;
use crate::json_structures::GetPayloadResponse;
use crate::retry::{timeout_operation, NoRetry};

/// Engine API client for connecting to Engine IPC via Unix Domain Socket.
pub struct EngineIPC {
    ipc: Ipc,
}

impl std::fmt::Display for EngineIPC {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EngineIPC:{}", self.ipc.socket_path())
    }
}

impl EngineIPC {
    /// Create a new `EngineIPC` struct given the IPC socket path.
    pub async fn new(socket_path: &str) -> eyre::Result<Self> {
        Self::new_with_timeout(socket_path, IPC_CLIENT_TIMEOUT).await
    }

    /// Create a new `EngineIPC` struct with custom timeout.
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

    /// Send an RPC request to the Engine RPC endpoint via IPC.
    pub async fn rpc_request<D: DeserializeOwned>(
        &self,
        method: &str,
        params: impl ToRpcParams + Clone + Send,
        timeout: Duration,
        retry_policy: impl Backoff,
    ) -> eyre::Result<D> {
        self.ipc
            .rpc_request(method, params, timeout, retry_policy)
            .await
    }

    /// Retrying Engine API call whose caller-supplied `timeout` covers the
    /// complete retry sequence. The same duration is also the per-attempt
    /// timeout: a hung first attempt consumes the budget, while fast
    /// failures may still retry in whatever time remains.
    async fn retrying_engine_call<D: DeserializeOwned>(
        &self,
        method: &'static str,
        params: impl ToRpcParams + Clone + Send,
        timeout: Duration,
    ) -> eyre::Result<D> {
        timeout_operation(
            timeout,
            method,
            self.rpc_request(method, params, timeout, ENGINE_API_RETRY_IPC.build()),
        )
        .await
    }
}

#[async_trait]
impl EngineAPI for EngineIPC {
    /// Exchange capabilities with the Engine RPC endpoint.
    ///
    /// Handshake retries are not operation-capped: the EL may still be
    /// starting, and a 1s overall budget would abort before it is reachable.
    async fn exchange_capabilities(&self) -> eyre::Result<EngineCapabilities> {
        let capabilities: std::collections::HashSet<String> = self
            .rpc_request(
                ENGINE_EXCHANGE_CAPABILITIES,
                rpc_params![NODE_CAPABILITIES],
                ENGINE_EXCHANGE_CAPABILITIES_TIMEOUT,
                ENGINE_EXCHANGE_CAPABILITIES_RETRY_IPC.build(),
            )
            .await?;

        Ok(EngineCapabilities::from_capabilities(&capabilities))
    }

    /// Notify that a fork choice has been updated, to set the head of the chain
    /// - head_block_hash: The block hash of the head of the chain
    /// - maybe_payload_attributes: Optional payload attributes for the next block
    async fn forkchoice_updated(
        &self,
        head_block_hash: BlockHash,
        maybe_payload_attributes: Option<ArcPayloadAttributes>,
        timeout: Duration,
    ) -> eyre::Result<ForkchoiceUpdated> {
        let forkchoice_state = ForkchoiceState {
            head_block_hash,
            safe_block_hash: head_block_hash,
            finalized_block_hash: head_block_hash,
        };

        // payloadAttributes stays in the params array. None is JSON null, not a missing slot.
        self.retrying_engine_call(
            ENGINE_FORKCHOICE_UPDATED_V3,
            rpc_params![forkchoice_state, maybe_payload_attributes],
            timeout,
        )
        .await
    }

    /// Get a payload by its ID.
    /// Uses V5 (Osaka) when `use_v5` is true, otherwise V4.
    async fn get_payload(
        &self,
        payload_id: AlloyPayloadId,
        use_v5: bool,
        timeout: Duration,
    ) -> eyre::Result<ArcPayload> {
        let method = if use_v5 {
            ENGINE_GET_PAYLOAD_V5
        } else {
            ENGINE_GET_PAYLOAD_V4
        };
        // No retry: if reth has discarded the payload, repeating this call
        // cannot help. The caller starts a fresh build instead.
        let GetPayloadResponse { execution_payload } = self
            .rpc_request(method, rpc_params![payload_id], timeout, NoRetry)
            .await?;
        Ok(execution_payload)
    }

    /// Notify that a new payload has been created.
    /// - execution_payload: The execution payload to be included in the next block.
    /// - versioned_hashes: The versioned hashes of the blobs in the execution payload.
    /// - parent_block_hash: The hash of the parent block.
    async fn new_payload(
        &self,
        execution_payload: &ArcPayload,
        versioned_hashes: Vec<B256>,
        parent_block_hash: BlockHash,
        timeout: Duration,
    ) -> eyre::Result<PayloadStatus> {
        let empty_execution_requests: Vec<Bytes> = Vec::new();
        let params = rpc_params![
            execution_payload,
            versioned_hashes,
            parent_block_hash,
            empty_execution_requests
        ];

        self.retrying_engine_call(ENGINE_NEW_PAYLOAD_V4, params, timeout)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use tokio::time::Instant;

    /// Bind a silent IPC server at `path`. Accepts one connection and holds it
    /// open until the returned sender is dropped, then drops the stream.
    async fn start_silent_ipc_server(path: &str) -> tokio::sync::oneshot::Sender<()> {
        use tokio::net::UnixListener;
        let listener = UnixListener::bind(path).expect("bind silent IPC socket");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _ = rx.await;
                drop(stream);
            }
        });
        tx
    }

    fn test_payload() -> ArcPayload {
        ArcPayload::Legacy(ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::ZERO,
                    fee_recipient: alloy_primitives::Address::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: alloy_primitives::Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: 0,
                    gas_limit: 0,
                    gas_used: 0,
                    timestamp: 0,
                    extra_data: alloy_primitives::Bytes::default(),
                    base_fee_per_gas: alloy_primitives::U256::from(1u64),
                    block_hash: B256::ZERO,
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        })
    }

    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    struct ForkchoiceRecorder {
        socket_path: String,
        params: oneshot::Receiver<Value>,
        _temp_dir: tempfile::TempDir,
        _server: JoinHandle<()>,
    }

    async fn start_forkchoice_recorder() -> ForkchoiceRecorder {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let socket_path = temp_dir.path().join("engine.sock");
        let socket_path = socket_path.to_string_lossy().to_string();
        let listener = UnixListener::bind(&socket_path).expect("bind ipc socket");
        let (tx, rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let _ = serve_forkchoice(stream, tx).await;
        });

        ForkchoiceRecorder {
            socket_path,
            params: rx,
            _temp_dir: temp_dir,
            _server: server,
        }
    }

    async fn serve_forkchoice(
        stream: UnixStream,
        params_tx: oneshot::Sender<Value>,
    ) -> std::io::Result<()> {
        let (mut reader, mut writer) = stream.into_split();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let request = loop {
            let n = reader.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
            let Ok(text) = std::str::from_utf8(&buf) else {
                continue;
            };
            if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
                break value;
            }
        };

        if let Some(params) = request.get("params").cloned() {
            let _ = params_tx.send(params);
        }

        let head = "0x1111111111111111111111111111111111111111111111111111111111111111";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request.get("id").cloned().unwrap_or(Value::Null),
            "result": {
                "payloadStatus": {
                    "status": "VALID",
                    "latestValidHash": head
                },
                "payloadId": null
            }
        });
        let bytes = format!("{response}\n");
        writer.write_all(bytes.as_bytes()).await?;
        writer.flush().await
    }

    #[tokio::test]
    async fn forkchoice_updated_sends_a_null_attributes_slot() {
        let recorder = start_forkchoice_recorder().await;
        let ipc = EngineIPC::new(&recorder.socket_path)
            .await
            .expect("connect to the recorder");
        let head = B256::repeat_byte(0x11);

        EngineAPI::forkchoice_updated(&ipc, head, None, Duration::from_secs(2))
            .await
            .expect("forkchoice update round-trips");

        let params = recorder.params.await.expect("the recorder saw one request");
        let slots = params
            .as_array()
            .expect("forkchoice params are a JSON array");

        assert_eq!(slots.len(), 2, "both forkchoice slots are on the wire");
        assert!(slots[1].is_null(), "absent attributes are JSON null");
        assert_eq!(
            slots[0]["headBlockHash"],
            format!("{head:#x}"),
            "the head hash is the first slot"
        );
    }

    #[tokio::test]
    async fn test_new_with_invalid_socket() {
        let result = EngineIPC::new("/nonexistent/socket").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn new_payload_returns_within_caller_timeout_when_el_hangs() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let sock = tmp
            .path()
            .join("engine.sock")
            .to_string_lossy()
            .into_owned();
        let _keep_open = start_silent_ipc_server(&sock).await;

        let ipc = EngineIPC::new(&sock)
            .await
            .expect("should connect to silent IPC server");

        let budget = Duration::from_millis(200);
        let start = Instant::now();
        let result = ipc
            .new_payload(&test_payload(), Vec::new(), B256::ZERO, budget)
            .await;
        let elapsed = start.elapsed();

        let err = result.expect_err("hanging EL must not succeed");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("timed out"),
            "error should mention timeout: {msg}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "retry sequence must be bound by the caller timeout, not the full retry budget; elapsed={elapsed:?}"
        );
    }
}

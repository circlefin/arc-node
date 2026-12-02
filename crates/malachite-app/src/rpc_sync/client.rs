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

//! RPC Client for fetching blocks from remote endpoints
//!
//! This client fetches commit certificates and execution payloads
//! from trusted RPC endpoints. It is used by the network actor to
//! fulfill block requests from malachite's sync actor.
//!
//! Note: Validator sets are not fetched here, consensus uses its own
//! validator set state to verify signatures.

use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use bytes::Bytes;
use eyre::Context;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use ssz::Encode;
use tracing::debug;
use url::Url;

use malachitebft_core_types::utils::height::HeightRangeExt;
use malachitebft_core_types::CommitCertificate;

use arc_consensus_types::commit_http::HttpCommitCertificate;
use arc_consensus_types::{ArcContext, Height};
use arc_eth_engine::payload_from_rpc_block;
use arc_eth_engine::rpc_block::RpcBlock;

use crate::hardcoded_config::value_sync;
use crate::utils::body_cap::read_body_limited;
use crate::utils::pretty::Pretty;

/// JSON-RPC batch body cap for `arc_getCertificate`.
/// Same ceiling as [`value_sync::MAX_RESPONSE_SIZE`]. The assert rejects a cap that does not fit `usize`.
#[allow(clippy::cast_possible_truncation)]
const MAX_CERTIFICATE_BATCH_BODY_BYTES: usize = {
    let bytes = value_sync::MAX_RESPONSE_SIZE.as_u64();
    assert!(bytes <= usize::MAX as u64);
    bytes as usize
};

/// Maximum JSON-RPC batch body for `eth_getBlockByNumber` responses.
/// Matches the execution node's default `--rpc.max-response-size` (160 MiB).
const MAX_BLOCK_BATCH_BODY_BYTES: usize = 160 * 1024 * 1024;

/// A decided block fetched over RPC sync.
#[derive(Debug, Clone)]
pub struct SyncedBlock {
    pub certificate: CommitCertificate<ArcContext>,
    pub value_bytes: Bytes,
}

/// RPC client for fetching blocks
#[derive(Clone)]
pub struct RpcSyncClient {
    client: Client,
}

impl Default for RpcSyncClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcSyncClient {
    /// Create a new RPC sync client with connection pooling
    pub fn new() -> Self {
        let client = Client::builder()
            .pool_max_idle_per_host(10)
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(60))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("Failed to build HTTP client");

        Self { client }
    }

    /// Fetch a batch of blocks from a specific endpoint.
    /// The caller, malachite sync actor, handles peer selection and retry logic.
    pub async fn fetch_blocks_batch(
        &self,
        endpoint: &Url,
        range: &RangeInclusive<Height>,
    ) -> eyre::Result<Vec<SyncedBlock>> {
        self.fetch_blocks_batch_impl(endpoint, range).await
    }

    async fn fetch_blocks_batch_impl(
        &self,
        endpoint: &Url,
        range: &RangeInclusive<Height>,
    ) -> eyre::Result<Vec<SyncedBlock>> {
        let mut blocks = Vec::with_capacity(range.len());

        // Build batch requests for certificates and payloads only
        // Note: Validator sets are NOT needed - consensus has its own validator set state
        let mut cert_requests = Vec::with_capacity(range.len());
        let mut block_requests = Vec::with_capacity(range.len());

        for height in range.clone().iter_heights() {
            let height_hex = format!("0x{:x}", height.as_u64());

            cert_requests.push(json!({
                "jsonrpc": "2.0",
                "method": "arc_getCertificate",
                "params": [height.as_u64()],
                "id": height.as_u64()
            }));

            block_requests.push(json!({
                "jsonrpc": "2.0",
                "method": "eth_getBlockByNumber",
                "params": [height_hex, true],
                "id": height.as_u64()
            }));
        }

        // Send both batch requests in parallel
        let start = Instant::now();

        let (cert_result, payload_result) = tokio::join!(
            self.send_batch_request::<HttpCommitCertificate>(
                endpoint,
                &cert_requests,
                MAX_CERTIFICATE_BATCH_BODY_BYTES,
            ),
            self.send_batch_request::<RpcBlock>(
                endpoint,
                &block_requests,
                MAX_BLOCK_BATCH_BODY_BYTES,
            ),
        );

        let elapsed = start.elapsed();

        let cert_responses = cert_result.wrap_err("Failed to fetch certificates")?;
        let block_responses = payload_result.wrap_err("Failed to fetch blocks")?;

        debug!(
            %endpoint,
            range = %Pretty(range),
            ?elapsed,
            certs = cert_responses.len(),
            blocks = block_responses.len(),
            "Fetched batch",
        );

        // Verify we got exactly what we asked for (zip silently drops extras)
        let expected_count = range.len();
        let (cert_count, block_count) = (cert_responses.len(), block_responses.len());
        if cert_count != expected_count || block_count != expected_count {
            return Err(eyre::eyre!(
                "Response count mismatch: expected {expected_count}, got {cert_count} certificates and {block_count} blocks",
            ));
        }

        // Parse responses and build blocks, verifying heights match exactly what we requested
        for ((height, rpc_cert), block) in range
            .clone()
            .iter_heights()
            .zip(cert_responses)
            .zip(block_responses)
        {
            let cert_height = Height::new(rpc_cert.height);
            let block_height = Height::new(block.number());

            // Verify both certificate and block match the expected height
            if cert_height != height {
                return Err(eyre::eyre!(
                    "Certificate height mismatch: expected {}, got {}",
                    height,
                    cert_height
                ));
            }

            if block_height != height {
                return Err(eyre::eyre!(
                    "Block height mismatch: expected {}, got {}",
                    height,
                    block_height
                ));
            }

            let certificate = rpc_cert
                .try_into_commit_certificate()
                .wrap_err_with(|| format!("Failed to convert certificate at height {height}"))?;

            let payload = payload_from_rpc_block(block)
                .ok_or_else(|| eyre::eyre!("Invalid block at height {height}"))?;

            let block_hash = payload.block_hash();
            if certificate.value_id.block_hash() != block_hash {
                return Err(eyre::eyre!(
                    "Certificate value does not match block hash at height {height}: certificate {}, block {block_hash}",
                    certificate.value_id.block_hash()
                ));
            }

            // TODO(PayloadHardfork): Switch on a runtime-activated hardfork flag.
            #[cfg(not(feature = "payload-v1"))]
            let value_bytes = Bytes::from(payload.try_as_legacy()?.as_ssz_bytes());
            #[cfg(feature = "payload-v1")]
            let value_bytes = Bytes::from(payload.as_ssz_bytes());

            blocks.push(SyncedBlock {
                certificate,
                value_bytes,
            });
        }

        Ok(blocks)
    }

    async fn send_batch_request<V>(
        &self,
        endpoint: &Url,
        requests: &[Value],
        max_body_bytes: usize,
    ) -> eyre::Result<Vec<V>>
    where
        V: for<'de> Deserialize<'de>,
    {
        let response = self
            .client
            .post(endpoint.clone())
            .json(requests)
            .send()
            .await
            .wrap_err("Failed to send batch request")?
            .error_for_status()
            .wrap_err("RPC endpoint returned an error status")?;

        let body = read_body_limited(response, max_body_bytes)
            .await
            .wrap_err("Failed to read batch response body")?
            .ok_or_else(|| {
                eyre::eyre!("RPC batch response body exceeds maximum {max_body_bytes} bytes")
            })?;

        let mut responses: Vec<json_rpc::Response<V>> =
            serde_json::from_slice(&body).wrap_err("Failed to parse batch response")?;

        // Sort by id to restore original request order, since the
        // JSON-RPC spec does not guarantee batch response ordering.
        responses.sort_by_key(|r| r.id);

        responses
            .into_iter()
            .map(|r| match (r.result, r.error) {
                (Some(result), _) => Ok(result),
                (_, Some(error)) => Err(eyre::eyre!("JSON-RPC error: {error}")),
                (None, None) => Err(eyre::eyre!(
                    "JSON-RPC response (id={}) has neither result nor error",
                    r.id
                )),
            })
            .collect()
    }
}

mod json_rpc {
    use serde::Deserialize;
    use serde_json::Value;

    /// A JSON-RPC error object returned when the server reports a failure.
    #[derive(Debug, Deserialize)]
    pub struct Error {
        pub code: i64,
        pub message: String,
        #[serde(default)]
        pub data: Option<Value>,
    }

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "code {}: {}", self.code, self.message)?;
            if let Some(data) = &self.data {
                write!(f, " (data: {data})")?;
            }
            Ok(())
        }
    }

    /// Raw JSON-RPC response with the `id` field preserved so that
    /// batch responses can be re-ordered to match the original request
    /// order (the JSON-RPC spec does not guarantee ordering).
    #[derive(Deserialize)]
    #[serde(bound(deserialize = "V: Deserialize<'de>"))]
    pub struct Response<V> {
        pub id: u64,
        pub result: Option<V>,
        pub error: Option<Error>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use arc_consensus_types::commit_http::HttpCommitCertificate;
    #[cfg(feature = "payload-v1")]
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    #[cfg(feature = "payload-v1")]
    use arc_consensus_types::payload::{ArcPayload, ArcPayloadVersion};
    use arc_consensus_types::rpc_header::ArcRpcBlock;
    use arc_consensus_types::B256;
    #[cfg(feature = "payload-v1")]
    use arc_eth_engine::mocks::eth_blocks::sample_transaction;
    use arc_eth_engine::mocks::eth_blocks::{self_consistent_block, v1_fields, with_tampered_hash};
    use arc_shared::assertions::{assert_err, assert_ok};
    #[cfg(feature = "payload-v1")]
    use rstest::rstest;
    #[cfg(feature = "payload-v1")]
    use ssz::Decode;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const HEIGHT: u64 = 7;

    async fn endpoint_serving(block: ArcRpcBlock) -> MockServer {
        let certified_hash = block.header.hash;
        endpoint_certifying(block, certified_hash).await
    }

    /// Serves `block` alongside a certificate for `certified_hash`, which a test can set apart
    /// from the block's own hash.
    async fn endpoint_certifying(block: ArcRpcBlock, certified_hash: B256) -> MockServer {
        let certificate = HttpCommitCertificate {
            height: HEIGHT,
            round: 0,
            block_hash: certified_hash.into(),
            signatures: vec![],
        };
        let server = MockServer::start().await;

        for (method, result) in [
            ("arc_getCertificate", json!(certificate)),
            ("eth_getBlockByNumber", json!(block)),
        ] {
            Mock::given(body_string_contains(method))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                    "jsonrpc": "2.0",
                    "id": HEIGHT,
                    "result": result,
                }])))
                .mount(&server)
                .await;
        }

        server
    }

    async fn fetch_one(block: ArcRpcBlock) -> eyre::Result<Vec<SyncedBlock>> {
        fetch_from(endpoint_serving(block).await).await
    }

    async fn fetch_from(server: MockServer) -> eyre::Result<Vec<SyncedBlock>> {
        let endpoint = assert_ok!(Url::parse(&server.uri()));
        let height = Height::new(HEIGHT);

        RpcSyncClient::new()
            .fetch_blocks_batch(&endpoint, &(height..=height))
            .await
    }

    fn legacy_block() -> ArcRpcBlock {
        self_consistent_block(
            HEIGHT,
            B256::repeat_byte(0x22),
            1_700_000_000,
            21_000,
            None,
            vec![],
        )
    }

    #[tokio::test]
    async fn fetch_blocks_batch_rejects_certificate_value_mismatching_block_hash() {
        let server = endpoint_certifying(legacy_block(), B256::repeat_byte(0x11)).await;

        let err = assert_err!(fetch_from(server).await);

        let message = format!("{err:#}");
        assert!(
            message.contains("Certificate value does not match block hash"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn fetch_blocks_batch_accepts_certificate_matching_block_hash() {
        let block = legacy_block();
        let served_hash = block.header.hash;

        let blocks = assert_ok!(fetch_one(block).await);

        let [synced] = blocks.as_slice() else {
            panic!("one height requested, so one block back");
        };
        assert_eq!(synced.certificate.height, Height::new(HEIGHT));
        assert_eq!(synced.certificate.value_id.block_hash(), served_hash);
    }

    #[cfg(feature = "payload-v1")]
    #[rstest]
    #[case::legacy(None, ArcPayloadVersion::Legacy)]
    #[case::v1(Some(v1_fields()), ArcPayloadVersion::V1)]
    #[tokio::test]
    async fn a_synced_block_keeps_the_variant_the_endpoint_served(
        #[case] fields: Option<ArcHeaderFieldsV1>,
        #[case] expected: ArcPayloadVersion,
    ) {
        let block = self_consistent_block(
            HEIGHT,
            B256::repeat_byte(0x22),
            1_700_000_000,
            21_000,
            fields,
            vec![sample_transaction()],
        );
        let served_hash = block.header.hash;

        let synced = assert_ok!(fetch_one(block).await);

        let [synced] = synced.as_slice() else {
            panic!("one height requested, so one block back");
        };
        assert_eq!(synced.value_bytes.first(), Some(&expected.as_byte()));

        let payload = assert_ok!(ArcPayload::from_ssz_bytes(&synced.value_bytes));
        assert_eq!(payload.ssz_version(), expected);
        assert_eq!(assert_ok!(payload.canonical_block_hash()), served_hash);
    }

    #[tokio::test]
    async fn a_block_reporting_a_hash_it_does_not_produce_fails_the_range() {
        let block = with_tampered_hash(self_consistent_block(
            HEIGHT,
            B256::repeat_byte(0x22),
            1_700_000_000,
            21_000,
            Some(v1_fields()),
            vec![],
        ));

        let error = assert_err!(fetch_one(block).await);

        assert!(error.to_string().contains(&HEIGHT.to_string()), "{error}");
    }

    #[tokio::test]
    async fn send_batch_request_accepts_a_body_under_the_cap() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"[{"jsonrpc":"2.0","id":1,"result":{"ok":true}}]"#),
            )
            .mount(&server)
            .await;

        let client = RpcSyncClient::new();
        let endpoint: Url = server.uri().parse().expect("mock URL");
        let results: Vec<Value> = client
            .send_batch_request(
                &endpoint,
                &[json!({"jsonrpc":"2.0","method":"test","id":1})],
                1024,
            )
            .await
            .expect("under-cap body must decode");
        assert_eq!(results, vec![json!({"ok": true})]);
    }

    #[tokio::test]
    async fn send_batch_request_rejects_a_body_over_the_cap() {
        let server = MockServer::start().await;
        // Content-Length must match the body; hyper panics on a mismatch.
        // Use a small cap so the fixture stays tiny.
        const CAP: usize = 16;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; CAP + 1]))
            .mount(&server)
            .await;

        let client = RpcSyncClient::new();
        let endpoint: Url = server.uri().parse().expect("mock URL");
        let error = client
            .send_batch_request::<Value>(
                &endpoint,
                &[json!({"jsonrpc":"2.0","method":"test","id":1})],
                CAP,
            )
            .await
            .expect_err("over-cap body must fail before decode");
        let message = format!("{error:#}");
        assert!(
            message.contains(&CAP.to_string()),
            "error must name the body cap: {message}"
        );
        assert!(
            message.contains("exceeds maximum"),
            "error must say the body exceeded the cap: {message}"
        );
    }
}

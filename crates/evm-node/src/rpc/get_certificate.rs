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

//! getCertificate RPC API implementation

use crate::rpc::common::{codes, invalid_params};
pub use arc_consensus_types::commit_http::HttpCommitCertificate as RpcCommitCertificate;
use async_trait::async_trait;
use backon::{ExponentialBuilder, Retryable};
use jsonrpsee::{
    core::RpcResult,
    types::{ErrorCode, ErrorObjectOwned},
};
use reqwest::StatusCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::error;

/// Default maximum retry attempts for upstream certificate HTTP fetches.
const HTTP_MAX_RETRIES: usize = 3;

/// Maximum `GET /commit` requests in flight, and idle connections kept, to the
/// consensus layer. Well below its HTTP server's connection cap, which `/health` shares.
const MAX_CONCURRENT_FETCHES: usize = 64;

/// Maximum HTTP body for a single `GET /commit` certificate response (16 MiB).
const MAX_CERTIFICATE_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Core logic for the `arc_getCertificate` method: validates params, performs fetch, maps errors.
pub async fn rpc_get_certificate(
    source: &dyn CertificateSource,
    height: u64,
) -> RpcResult<RpcCommitCertificate> {
    if height < 1 {
        return Err(invalid_params(format!(
            "height must be >= 1, got {}",
            height
        )));
    }
    match source.fetch(height).await {
        Ok(Some(cert)) => Ok(cert),
        Ok(None) | Err(FetchError::NotFound) => Err(ErrorObjectOwned::owned(
            codes::NOT_FOUND,
            "Certificate not found",
            None::<()>,
        )),
        Err(FetchError::Timeout) => Err(ErrorObjectOwned::owned(
            ErrorCode::InternalError.code(),
            "Timeout fetching certificate",
            None::<()>,
        )),
        Err(FetchError::Connect) => Err(ErrorObjectOwned::owned(
            codes::UPSTREAM_UNREACHABLE,
            "Upstream certificate server unreachable",
            None::<()>,
        )),
        Err(FetchError::Network(status)) => Err(ErrorObjectOwned::owned(
            ErrorCode::InternalError.code(),
            format!("Upstream HTTP error: {status}"),
            None::<()>,
        )),
        Err(FetchError::Decode(e)) => Err(ErrorObjectOwned::owned(
            ErrorCode::InternalError.code(),
            format!("Failed to decode upstream response: {e}"),
            None::<()>,
        )),
        Err(FetchError::TooLarge { max_bytes }) => Err(ErrorObjectOwned::owned(
            ErrorCode::InternalError.code(),
            format!("Upstream certificate response body exceeds maximum {max_bytes} bytes"),
            None::<()>,
        )),
    }
}

#[async_trait]
pub trait CertificateSource: Send + Sync {
    async fn fetch(&self, height: u64) -> Result<Option<RpcCommitCertificate>, FetchError>;
}

#[derive(thiserror::Error, Debug)]
pub enum FetchError {
    #[error("not found")]
    NotFound,
    #[error("timeout")]
    Timeout,
    #[error("connect error")]
    Connect,
    #[error("network status {0}")]
    Network(StatusCode),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("response body exceeds maximum {max_bytes} bytes")]
    TooLarge { max_bytes: usize },
}

#[derive(Clone)]
pub struct HttpCertificateSource {
    client: reqwest::Client,
    base_url: String,
    max_retries: usize,
    /// One permit per request in flight to the consensus layer.
    fetch_slots: Arc<Semaphore>,
}

impl HttpCertificateSource {
    pub fn new(base_url: impl Into<String>) -> eyre::Result<Self> {
        Self::with_max_concurrent_fetches(base_url, MAX_CONCURRENT_FETCHES)
    }

    fn with_max_concurrent_fetches(
        base_url: impl Into<String>,
        max_concurrent_fetches: usize,
    ) -> eyre::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .pool_max_idle_per_host(max_concurrent_fetches)
            .build()
            .map_err(|e| eyre::eyre!("Failed to build HTTP client: {}", e))?;
        Ok(Self {
            client,
            base_url: base_url.into(),
            max_retries: HTTP_MAX_RETRIES,
            fetch_slots: Arc::new(Semaphore::new(max_concurrent_fetches)),
        })
    }
}

#[async_trait]
impl CertificateSource for HttpCertificateSource {
    async fn fetch(&self, height: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
        let url = format!(
            "{}/commit?height={}",
            self.base_url.trim_end_matches('/'),
            height
        );
        let builder = ExponentialBuilder::default()
            .with_min_delay(Duration::from_millis(50))
            .with_max_delay(Duration::from_secs(5))
            .with_max_times(self.max_retries);
        let operation = || async {
            // Held until the body is read, and released between retries.
            let _slot = self
                .fetch_slots
                .acquire()
                .await
                .expect("the fetch semaphore is never closed");
            let resp = match self.client.get(&url).send().await {
                Ok(r) => r,
                Err(e) if e.is_timeout() => {
                    error!(height=?height, "Timeout fetching certificate");
                    return Err(FetchError::Timeout);
                }
                Err(e) if e.is_connect() => {
                    error!(height=?height, "Connect error fetching certificate");
                    return Err(FetchError::Connect);
                }
                Err(e) => {
                    error!(height=%height, error=?e, "General network error fetching certificate");
                    return Err(FetchError::Network(StatusCode::INTERNAL_SERVER_ERROR));
                }
            };
            let status = resp.status();
            if status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                error!(height=%height, status=?status, "Upstream non-success status");
                return Err(FetchError::Network(status));
            }
            let bytes = read_body_limited(resp, MAX_CERTIFICATE_BODY_BYTES).await?;
            let cert = serde_json::from_slice::<RpcCommitCertificate>(&bytes)
                .map_err(|e| FetchError::Decode(e.to_string()))?;
            Ok(Some(cert))
        };
        operation
            .retry(builder)
            .sleep(tokio::time::sleep)
            .when(|e: &FetchError| {
                matches!(
                    e,
                    FetchError::Timeout | FetchError::Connect | FetchError::Network(_)
                )
            })
            .await
    }
}

/// Read a response body with a hard byte cap. Rejects by `Content-Length` or
/// when streaming past `max_bytes` (exactly `max_bytes` is accepted).
async fn read_body_limited(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, FetchError> {
    if response
        .content_length()
        .is_some_and(|n| n > max_bytes as u64)
    {
        return Err(FetchError::TooLarge { max_bytes });
    }

    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| FetchError::Decode(e.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(FetchError::TooLarge { max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{
        arc::{ArcApiImpl, ArcApiServer},
        common::codes::{NOT_FOUND, UPSTREAM_UNREACHABLE},
        get_certificate::{CertificateSource, RpcCommitCertificate},
    };
    use arc_consensus_types::{BlockHash, ValueId};
    use async_trait::async_trait;
    use jsonrpsee::types::ErrorCode;
    use reqwest::StatusCode;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    struct MockCertSource;
    #[async_trait]
    impl CertificateSource for MockCertSource {
        async fn fetch(&self, h: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
            Ok(Some(RpcCommitCertificate {
                height: h,
                round: 3,
                block_hash: ValueId::new(BlockHash::ZERO),
                signatures: vec![],
            }))
        }
    }

    #[tokio::test]
    async fn rejects_invalid_height() {
        let api = ArcApiImpl::new(MockCertSource);
        let err = ArcApiServer::get_certificate(&api, 0.into())
            .await
            .unwrap_err();
        assert!(err.message().contains("height must be"));
    }

    #[tokio::test]
    async fn not_found_maps_to_error() {
        struct EmptySource;
        #[async_trait]
        impl CertificateSource for EmptySource {
            async fn fetch(&self, _h: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
                Ok(None)
            }
        }
        let api = ArcApiImpl::new(EmptySource);
        let err = ArcApiServer::get_certificate(&api, 5.into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), NOT_FOUND);
    }
    struct ConnectFail;
    #[async_trait]
    impl CertificateSource for ConnectFail {
        async fn fetch(&self, _h: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
            Err(FetchError::Connect)
        }
    }

    #[tokio::test]
    async fn connect_failure_maps_to_custom_code() {
        let api = ArcApiImpl::new(ConnectFail);
        let err = ArcApiServer::get_certificate(&api, 10.into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), UPSTREAM_UNREACHABLE);
        assert!(err.message().contains("unreachable"));
    }

    #[tokio::test]
    async fn returns_real_cert_from_source() {
        let api = ArcApiImpl::new(MockCertSource);
        let cert = ArcApiServer::get_certificate(&api, 7.into()).await.unwrap();
        assert_eq!(cert.height, 7);
        assert_eq!(cert.round, 3);
    }
    struct TimeoutSource;
    #[async_trait]
    impl CertificateSource for TimeoutSource {
        async fn fetch(&self, _h: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
            Err(FetchError::Timeout)
        }
    }

    #[tokio::test]
    async fn timeout_maps_to_internal_error() {
        let api = ArcApiImpl::new(TimeoutSource);
        let err = ArcApiServer::get_certificate(&api, 9.into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InternalError.code());
        assert!(err.message().contains("Timeout"));
    }

    struct DecodeFailSource;
    #[async_trait]
    impl CertificateSource for DecodeFailSource {
        async fn fetch(&self, _h: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
            Err(FetchError::Decode("boom".into()))
        }
    }

    #[tokio::test]
    async fn decode_error_maps_to_internal_error() {
        let api = ArcApiImpl::new(DecodeFailSource);
        let err = ArcApiServer::get_certificate(&api, 11.into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InternalError.code());
        assert!(err.message().contains("Failed to decode"));
    }

    struct NetworkFailSource;
    #[async_trait]
    impl CertificateSource for NetworkFailSource {
        async fn fetch(&self, _h: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
            Err(FetchError::Network(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }

    #[tokio::test]
    async fn network_status_maps_to_internal_error() {
        let api = ArcApiImpl::new(NetworkFailSource);
        let err = ArcApiServer::get_certificate(&api, 13.into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InternalError.code());
        assert!(err.message().contains("Upstream HTTP error"));
        assert!(err.message().contains("500"));
    }

    struct TooLargeSource;
    #[async_trait]
    impl CertificateSource for TooLargeSource {
        async fn fetch(&self, _h: u64) -> Result<Option<RpcCommitCertificate>, FetchError> {
            Err(FetchError::TooLarge {
                max_bytes: MAX_CERTIFICATE_BODY_BYTES,
            })
        }
    }

    #[tokio::test]
    async fn too_large_maps_to_internal_error() {
        let api = ArcApiImpl::new(TooLargeSource);
        let err = ArcApiServer::get_certificate(&api, 15.into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InternalError.code());
        assert!(err.message().contains("exceeds maximum"));
        assert!(err
            .message()
            .contains(&MAX_CERTIFICATE_BODY_BYTES.to_string()));
    }

    #[tokio::test]
    async fn read_body_limited_rejects_a_body_over_the_cap() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // Content-Length must match the body; hyper panics on a mismatch.
        // Use a small cap so the fixture stays tiny.
        const CAP: usize = 16;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; CAP + 1]))
            .mount(&server)
            .await;

        let response = reqwest::get(server.uri()).await.expect("GET");
        let error = read_body_limited(response, CAP)
            .await
            .expect_err("over-cap body must fail before decode");
        assert!(
            matches!(error, FetchError::TooLarge { max_bytes: CAP }),
            "expected TooLarge, got {error:?}"
        );
    }

    /// Serve one HTTP/1.1 chunked body with no `Content-Length`.
    async fn chunked_body_url(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            loop {
                let mut chunk = [0u8; 256];
                let n = socket.read(&mut chunk).await.expect("read request");
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                body.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write header");
            socket.write_all(&body).await.expect("write body");
            socket
                .write_all(b"\r\n0\r\n\r\n")
                .await
                .expect("write trailer");
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn read_body_limited_rejects_a_chunked_body_over_the_cap() {
        const CAP: usize = 16;
        let url = chunked_body_url(vec![0u8; CAP + 1]).await;
        let response = reqwest::get(&url).await.expect("GET");
        assert!(
            response.content_length().is_none(),
            "a chunked body must not take the Content-Length path"
        );
        let error = read_body_limited(response, CAP)
            .await
            .expect_err("chunked body over the cap");
        assert!(
            matches!(error, FetchError::TooLarge { max_bytes: CAP }),
            "expected TooLarge, got {error:?}"
        );
    }

    /// Serve keep-alive HTTP/1.1 requests, answering each with 404 once
    /// `release` is set. Returns the URL and the count of requests received.
    async fn held_response_server(release: watch::Receiver<bool>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let received = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&received);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let counter = Arc::clone(&counter);
                let mut release = release.clone();
                tokio::spawn(async move {
                    let mut pending = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let n = match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        pending.extend_from_slice(&chunk[..n]);
                        while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                            pending.drain(..end);
                            pending.drain(..4);
                            counter.fetch_add(1, Ordering::SeqCst);
                            if release.wait_for(|released| *released).await.is_err() {
                                return;
                            }
                            let response = b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
                            if socket.write_all(response).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (url, received)
    }

    #[tokio::test]
    async fn fetches_in_flight_never_exceed_the_cap_and_queued_fetches_complete() {
        const CAP: usize = 4;
        const CALLS: u64 = 10;
        let (release, release_rx) = watch::channel(false);
        let (url, received) = held_response_server(release_rx).await;
        let source =
            HttpCertificateSource::with_max_concurrent_fetches(url, CAP).expect("build client");

        let calls: Vec<_> = (1..=CALLS)
            .map(|height| {
                let source = source.clone();
                tokio::spawn(async move { source.fetch(height).await })
            })
            .collect();

        tokio::time::timeout(Duration::from_secs(5), async {
            while received.load(Ordering::SeqCst) < CAP {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first fetches reach the server");
        // Without the cap every call is already in flight; give stragglers time to show.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(received.load(Ordering::SeqCst), CAP);

        release.send(true).expect("server is listening");
        let expected = calls.len();
        for call in calls {
            let result = call.await.expect("fetch task");
            assert!(
                matches!(result, Ok(None)),
                "expected not found, got {result:?}"
            );
        }
        assert_eq!(received.load(Ordering::SeqCst), expected);
    }

    #[tokio::test]
    async fn read_body_limited_accepts_a_chunked_body_exactly_at_the_cap() {
        const CAP: usize = 16;
        let payload = vec![7u8; CAP];
        let url = chunked_body_url(payload.clone()).await;
        let response = reqwest::get(&url).await.expect("GET");
        assert!(response.content_length().is_none());
        let body = read_body_limited(response, CAP)
            .await
            .expect("a body of exactly max_bytes is accepted");
        assert_eq!(body, payload);
    }
}

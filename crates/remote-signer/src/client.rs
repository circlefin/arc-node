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

//! gRPC client for external signing service
//!
//! This client provides a fully asynchronous interface for remote signing operations.
//! It acts as the transport layer between the provider and the gRPC service.
//!
//! ## Data Format Convention
//!
//! All data is transmitted as raw bytes:
//!
//! ### Outgoing (to gRPC service):
//! - Messages: Raw bytes
//!
//! ### Incoming (from gRPC service):
//! - Public keys: Raw 32 bytes (Ed25519)
//! - Signatures: Raw 64 bytes (Ed25519)
//!
//! ### Client Interface (to provider):
//! - `get_public_key()`: Returns raw 32-byte Ed25519 public key
//! - `sign_message()`: Returns raw 64-byte Ed25519 signature

use std::{future::Future, time::Duration};

use backon::RetryableWithContext;
use tokio::fs;
use tonic::transport::{Certificate, ClientTlsConfig};
use tonic::{transport::Channel, Request};
use tracing::{debug, error, trace, warn};

use crate::metrics::RemoteSigningMetrics;
use arc_consensus_types::signing::SigningMetadata;

use arc_consensus_types::config::SignerProtocolVersion;

use crate::{
    config::{RemoteSigningConfig, RetryConfig},
    error::RemoteSigningError,
    metadata::{check_message, to_proto},
};

use crate::proto::{v1 as proto, v2 as proto_v2};
use proto::signer_service_client::SignerServiceClient;
use proto_v2::signer_service_client::SignerServiceClient as SignerServiceClientV2;

/// The `INTERNAL` detail the signer uses for an ambiguous watermark write, which
/// the contract says to answer by resending the identical candidate.
///
/// Matching on the message text is unpleasant, but the contract expresses this
/// case only in the message: all three `INTERNAL` variants share one code, and
/// the other two ("state corrupt", "repository failure") must not be retried.
///
/// The authoritative wording is in the `Sign` RPC comment in
/// `proto/arc/signer/v2/signer.proto`. Re-syncing that file against upstream must
/// check this string, because a reworded message silently turns a retryable
/// indeterminate write into a permanent failure.
const WATERMARK_INDETERMINATE_DETAIL: &str = "watermark result indeterminate";

/// Log a signer that does not serve v2, from either the startup probe or the sign
/// path. At runtime it means a signer that was serving v2 has stopped, which is the
/// more alarming of the two, so both deserve the same detail.
fn log_v2_unsupported(error: &RemoteSigningError, endpoint: &str) {
    error!(
        %error,
        %endpoint,
        "Refusing to act as a validator. Point the node at a v2-capable signer, or \
         set --signing.protocol-version=v1."
    );
}

/// gRPC client for external signing service
///
/// Holds the connected channel rather than a service client, because v1 and v2
/// share one connection and each request already takes a client by value. Building
/// the versioned client per call is just a channel clone.
#[derive(Clone)]
pub struct RemoteSignerClient {
    /// The connected gRPC channel
    channel: Channel,
    /// Configuration
    config: RemoteSigningConfig,
    /// Metrics
    metrics: RemoteSigningMetrics,
}

/// Ed25519 public key size in bytes
const ED25519_PUBLIC_KEY_SIZE_BYTES: usize = 32;

/// Ed25519 signature size in bytes
const ED25519_SIGNATURE_SIZE_BYTES: usize = 64;

/// Interval between HTTP/2 keepalive pings on the signer connection.
///
/// Keepalive lets tonic detect a dead connection (e.g. a killed or partitioned
/// signer) and reconnect proactively rather than only on the next request,
/// speeding recovery after a signer blip. Kept short so a downed signer is
/// noticed within seconds.
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);

/// How long to wait for a keepalive ping ack before treating the connection as
/// dead and tearing it down. Shorter than the interval so a stalled connection
/// is reaped before the next ping is due.
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(2);

impl RemoteSignerClient {
    async fn retry_with_policy<T, Ctx, Fut, FutureFn, Notify>(
        task: FutureFn,
        context: Ctx,
        retry_config: RetryConfig,
        notify: Notify,
    ) -> (Ctx, Result<T, RemoteSigningError>)
    where
        Fut: Future<Output = (Ctx, Result<T, RemoteSigningError>)>,
        FutureFn: FnMut(Ctx) -> Fut,
        Notify: FnMut(&RemoteSigningError, Duration),
    {
        task.retry(retry_config)
            .context(context)
            .when(RemoteSigningError::is_retryable)
            .notify(notify)
            .await
    }

    /// Create a new remote signer client
    pub async fn new(config: RemoteSigningConfig) -> Result<Self, RemoteSigningError> {
        let transport_endpoint = config
            .validate_and_resolve_endpoint()
            .map_err(RemoteSigningError::Configuration)?;

        let mut channel_builder = Channel::from_shared(transport_endpoint.to_string())
            .map_err(|e| RemoteSigningError::Configuration(format!("Invalid endpoint: {e}")))?
            .timeout(config.timeout)
            .http2_keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT)
            .keep_alive_while_idle(true);

        // Configure TLS if enabled and certificate path is provided
        if config.enable_tls
            && let Some(cert_path) = &config.tls_cert_path
        {
            let cert = fs::read(cert_path).await.map_err(|e| {
                RemoteSigningError::Configuration(format!(
                    "Failed to read TLS certificate from {cert_path}: {e}"
                ))
            })?;

            let tls_config = ClientTlsConfig::new().ca_certificate(Certificate::from_pem(cert));
            channel_builder = channel_builder.tls_config(tls_config)?;
        }

        let channel = channel_builder.connect().await?;

        Ok(Self {
            channel,
            config,
            metrics: RemoteSigningMetrics::new(),
        })
    }

    fn client_v1(&self) -> SignerServiceClient<Channel> {
        SignerServiceClient::new(self.channel.clone())
    }

    fn client_v2(&self) -> SignerServiceClientV2<Channel> {
        SignerServiceClientV2::new(self.channel.clone())
    }

    /// Sign a message once, without retries (best-effort telemetry path).
    #[tracing::instrument(name = "remote_signer", skip_all, fields(kind = metadata.kind_label()))]
    pub async fn sign_message_once(
        &self,
        message: &[u8],
        metadata: SigningMetadata,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        match self.config.protocol_version {
            SignerProtocolVersion::V1 => {
                let mut client = self.client_v1();
                Self::sign_message_once_internal(&mut client, &self.config, &self.metrics, message)
                    .await
            }
            SignerProtocolVersion::V2 => {
                let mut client = self.client_v2();
                Self::sign_message_v2_once(
                    &mut client,
                    &self.config,
                    &self.metrics,
                    message,
                    metadata,
                )
                .await
            }
        }
    }

    /// Sign a message, carrying its watermark metadata when the node is configured
    /// for v2.
    ///
    /// Under [`SignerProtocolVersion::V1`] the metadata is recorded for metrics
    /// and dropped, because the v1 request has nowhere to put it. Under `V2` it is
    /// sent, and a failed v2 request is never retried against v1: falling back
    /// would sign outside the watermark, which is the exact thing the watermark
    /// exists to prevent.
    #[tracing::instrument(name = "remote_signer", skip_all, fields(kind = metadata.kind_label()))]
    pub async fn sign_message(
        &self,
        message: &[u8],
        metadata: SigningMetadata,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        let start = std::time::Instant::now();

        self.metrics.inc_sign_requests();
        self.metrics.inc_sign_requests_by_kind(&metadata);

        let health_guard = self.metrics.signer_health_guard();

        let result = match self.config.protocol_version {
            SignerProtocolVersion::V1 => {
                Self::sign_message_with_retry(
                    self.client_v1(),
                    &self.config,
                    &self.metrics,
                    message,
                )
                .await
            }
            SignerProtocolVersion::V2 => {
                Self::sign_message_v2_with_retry(
                    self.client_v2(),
                    &self.config,
                    &self.metrics,
                    message,
                    metadata,
                )
                .await
            }
        };

        if let Err(error) = &result {
            self.metrics.record_watermark_outcome(error);
        }

        // A watermark answer is the signer working correctly, so it must not be
        // recorded as a health failure — that would page on a healthy validator.
        let health_verdict = match &result {
            Ok(_) => true,
            Err(error) => error.is_watermark(),
        };
        health_guard.complete(health_verdict);

        let signature = result?;

        self.metrics
            .observe_sign_request_latency_total(start.elapsed());

        Ok(signature)
    }

    /// Get the public key from the external signing service.
    ///
    /// Returns the public key as a raw 32-byte Ed25519 key.
    ///
    /// A node configured for v2 asks v2 for the key, so a signer that does not
    /// serve v2 is caught here at startup with `UNIMPLEMENTED` rather than at the
    /// first vote.
    #[tracing::instrument(name = "remote_signer", skip_all)]
    pub async fn get_public_key(&self) -> Result<Vec<u8>, RemoteSigningError> {
        let result = match self.config.protocol_version {
            SignerProtocolVersion::V1 => {
                Self::get_public_key_with_retry(self.client_v1(), &self.config).await
            }
            SignerProtocolVersion::V2 => {
                Self::get_public_key_v2_with_retry(self.client_v2(), &self.config).await
            }
        };
        self.metrics.set_signer_healthy(result.is_ok());
        result
    }

    /// Fetch the public key, retrying transient failures.
    ///
    /// The fetch happens once at startup on a cold cache, when the signer may be
    /// reachable but not yet ready to serve (e.g. just restarted, returning
    /// `Unavailable`). Retrying transient errors lets the node come up cleanly
    /// instead of failing startup on a brief signer blip; permanent errors
    /// (configuration, authentication, malformed responses) fail fast.
    async fn get_public_key_with_retry(
        grpc_client: SignerServiceClient<Channel>,
        config: &RemoteSigningConfig,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        let task = |mut client: SignerServiceClient<Channel>| async {
            let result = Self::get_public_key_once(&mut client, config).await;
            (client, result)
        };

        let mut attempt = 0u32;

        let (_client, result) =
            Self::retry_with_policy(task, grpc_client, config.retry_config, |error, backoff| {
                // Bounded by config.retry_config.max_retries
                #[allow(clippy::arithmetic_side_effects)]
                {
                    attempt += 1;
                }

                warn!(
                    %attempt, max_retries = %config.retry_config.max_retries,
                    "Failed to get public key, retrying in {backoff:?}: {error}"
                );
            })
            .await;

        match result {
            Ok(public_key) => Ok(public_key),

            // The retry budget was exhausted on transient failures.
            Err(e) if e.is_retryable() => {
                error!("Failed to get public key after {attempt} transient retries: {e}");

                Err(RemoteSigningError::RetryExhausted {
                    retries: config.retry_config.max_retries,
                })
            }

            // A permanent error stops the retry loop early; surface it as-is so the
            // caller sees the real cause rather than a misleading RetryExhausted.
            Err(e) => {
                error!("Failed to get public key with a non-retryable error: {e}");
                Err(e)
            }
        }
    }

    /// Get the public key once (without retry)
    async fn get_public_key_once(
        grpc_client: &mut SignerServiceClient<Channel>,
        config: &RemoteSigningConfig,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        debug!(
            endpoint = %config.transport_endpoint(),
            "Requesting public key from remote signer"
        );

        let request = Request::new(proto::PublicKeyRequest {});

        let start = std::time::Instant::now();
        let response = grpc_client
            .public_key(request)
            .await
            .map_err(|e| RemoteSigningError::Status(Box::new(e)))?;
        let duration = start.elapsed();

        let public_key = response.into_inner().public_key;

        // Validate Ed25519 public key length
        if public_key.len() != ED25519_PUBLIC_KEY_SIZE_BYTES {
            return Err(RemoteSigningError::InvalidResponse(format!(
                "Invalid public key length: expected {} bytes, got {}",
                ED25519_PUBLIC_KEY_SIZE_BYTES,
                public_key.len()
            )));
        }

        debug!(
            endpoint = %config.transport_endpoint(),
            duration = ?duration,
            key_len = public_key.len(),
            "Successfully retrieved public key from remote signer"
        );

        Ok(public_key)
    }

    /// Internal async method to sign a message with retry
    async fn sign_message_with_retry(
        grpc_client: SignerServiceClient<Channel>,
        config: &RemoteSigningConfig,
        metrics: &RemoteSigningMetrics,
        message: &[u8],
    ) -> Result<Vec<u8>, RemoteSigningError> {
        let task = |mut client: SignerServiceClient<Channel>| async {
            let result =
                Self::sign_message_once_internal(&mut client, config, metrics, message).await;
            (client, result)
        };

        let mut attempt = 0u32;

        let (_client, result) =
            Self::retry_with_policy(task, grpc_client, config.retry_config, |error, backoff| {
                // Bounded by config.retry_config.max_retries
                #[allow(clippy::arithmetic_side_effects)]
                {
                    attempt += 1;
                }
                metrics.inc_sign_request_retries();

                warn!(
                    %attempt, max_retries = %config.retry_config.max_retries,
                    "Failed to sign message, retrying in {backoff:?}: {error}"
                );
            })
            .await;

        match result {
            Ok(signature) => Ok(signature),

            // The retry budget was exhausted on transient failures.
            Err(e) if e.is_retryable() => {
                error!("Failed to sign message after {attempt} transient retries: {e}");

                Err(RemoteSigningError::RetryExhausted {
                    retries: config.retry_config.max_retries,
                })
            }

            // A permanent error stops the retry loop early; surface it as-is so the
            // caller sees the real cause rather than a misleading RetryExhausted.
            Err(e) => {
                error!("Failed to sign message with a non-retryable error: {e}");
                Err(e)
            }
        }
    }

    /// Fetch the public key over v2, retrying transient failures.
    ///
    /// Mirrors [`Self::get_public_key_with_retry`] but maps the v2 contract codes,
    /// so a signer without v2 surfaces as
    /// [`RemoteSigningError::V2Unsupported`] instead of a bare `Unimplemented`
    /// status.
    async fn get_public_key_v2_with_retry(
        grpc_client: SignerServiceClientV2<Channel>,
        config: &RemoteSigningConfig,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        let task = |mut client: SignerServiceClientV2<Channel>| async {
            let result = Self::get_public_key_v2_once(&mut client, config).await;
            (client, result)
        };

        let mut attempt = 0u32;

        let (_client, result) =
            Self::retry_with_policy(task, grpc_client, config.retry_config, |error, backoff| {
                // Bounded by config.retry_config.max_retries
                #[allow(clippy::arithmetic_side_effects)]
                {
                    attempt += 1;
                }

                warn!(
                    %attempt, max_retries = %config.retry_config.max_retries,
                    "Failed to get public key over v2, retrying in {backoff:?}: {error}"
                );
            })
            .await;

        match result {
            Ok(public_key) => Ok(public_key),

            Err(e) if e.is_retryable() => {
                error!("Failed to get public key over v2 after {attempt} transient retries: {e}");

                Err(RemoteSigningError::RetryExhausted {
                    retries: config.retry_config.max_retries,
                })
            }

            Err(e @ RemoteSigningError::V2Unsupported(_)) => {
                log_v2_unsupported(&e, &config.transport_endpoint());
                Err(e)
            }

            Err(e) => {
                error!("Failed to get public key over v2 with a non-retryable error: {e}");
                Err(e)
            }
        }
    }

    /// Get the public key once over v2 (without retry).
    async fn get_public_key_v2_once(
        grpc_client: &mut SignerServiceClientV2<Channel>,
        config: &RemoteSigningConfig,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        debug!(
            endpoint = %config.transport_endpoint(),
            "Requesting public key from remote signer over v2"
        );

        let start = std::time::Instant::now();
        let response = grpc_client
            .public_key(Request::new(proto_v2::PublicKeyRequest {}))
            .await
            .map_err(RemoteSigningError::from_v2_status)?;
        let duration = start.elapsed();

        let public_key = response.into_inner().public_key;

        if public_key.len() != ED25519_PUBLIC_KEY_SIZE_BYTES {
            return Err(RemoteSigningError::InvalidResponse(format!(
                "Invalid public key length: expected {} bytes, got {}",
                ED25519_PUBLIC_KEY_SIZE_BYTES,
                public_key.len()
            )));
        }

        debug!(
            endpoint = %config.transport_endpoint(),
            duration = ?duration,
            key_len = public_key.len(),
            "Successfully retrieved public key from remote signer over v2"
        );

        Ok(public_key)
    }

    /// Sign a message over v2 with retry.
    ///
    /// `message` and `metadata` are captured by the retry closure, so every
    /// attempt resends a byte-identical candidate. The contract requires that for
    /// the ambiguous-write case: a rebuilt candidate could differ and would then
    /// read as an equivocation.
    async fn sign_message_v2_with_retry(
        grpc_client: SignerServiceClientV2<Channel>,
        config: &RemoteSigningConfig,
        metrics: &RemoteSigningMetrics,
        message: &[u8],
        metadata: SigningMetadata,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        let task = |mut client: SignerServiceClientV2<Channel>| async {
            let result =
                Self::sign_message_v2_once(&mut client, config, metrics, message, metadata).await;
            (client, result)
        };

        let mut attempt = 0u32;

        let (_client, result) =
            Self::retry_with_policy(task, grpc_client, config.retry_config, |error, backoff| {
                // Bounded by config.retry_config.max_retries
                #[allow(clippy::arithmetic_side_effects)]
                {
                    attempt += 1;
                }
                metrics.inc_sign_request_retries();

                warn!(
                    %attempt, max_retries = %config.retry_config.max_retries,
                    kind = metadata.kind_label(),
                    "Failed to sign message over v2, retrying in {backoff:?}: {error}"
                );
            })
            .await;

        match result {
            Ok(signature) => Ok(signature),

            // Specific variants first, then the retryable predicate: the guard must
            // not be able to capture a variant handled below it.
            Err(RemoteSigningError::WatermarkIndeterminate(detail)) => {
                let tuple = metadata.tuple();
                error!(
                    %detail,
                    kind = metadata.kind_label(),
                    height = ?tuple.map(|t| t.height()),
                    round = ?tuple.map(|t| t.round()),
                    retries = %attempt,
                    "Signer could not confirm the watermark result. Whether the watermark \
                     advanced for this height and round is unknown; only a byte-identical \
                     candidate may be sent again."
                );

                Err(RemoteSigningError::WatermarkUnconfirmed {
                    retries: config.retry_config.max_retries,
                    detail,
                })
            }

            Err(RemoteSigningError::WatermarkStale(detail)) => {
                let tuple = metadata.tuple();
                warn!(
                    %detail,
                    kind = metadata.kind_label(),
                    height = ?tuple.map(|t| t.height()),
                    round = ?tuple.map(|t| t.round()),
                    "Signer refused a stale request: it has already advanced past this \
                     height and round, and no longer holds the message signed there. \
                     Common after a failover promotion, though the signer cannot \
                     distinguish that from an equivocation below the watermark."
                );

                Err(RemoteSigningError::WatermarkStale(detail))
            }

            Err(RemoteSigningError::WatermarkViolation(detail)) => {
                let tuple = metadata.tuple();
                error!(
                    %detail,
                    kind = metadata.kind_label(),
                    height = ?tuple.map(|t| t.height()),
                    round = ?tuple.map(|t| t.round()),
                    "Signer refused a conflicting request: it holds a different message for \
                     this height and round, or the request breaks the vote order. Signing \
                     would have equivocated or contradicted an earlier vote."
                );

                Err(RemoteSigningError::WatermarkViolation(detail))
            }

            Err(RemoteSigningError::OtherReplicaSigned(detail)) => {
                let tuple = metadata.tuple();
                warn!(
                    %detail,
                    kind = metadata.kind_label(),
                    height = ?tuple.map(|t| t.height()),
                    round = ?tuple.map(|t| t.round()),
                    "Signer refused the request: another node already signed at this height \
                     or above. \
                     Expected after a failover promotion."
                );

                Err(RemoteSigningError::OtherReplicaSigned(detail))
            }

            Err(e @ RemoteSigningError::V2Unsupported(_)) => {
                log_v2_unsupported(&e, &config.transport_endpoint());
                Err(e)
            }

            Err(e) if e.is_retryable() => {
                error!(
                    kind = metadata.kind_label(),
                    "Failed to sign message over v2 after {attempt} transient retries: {e}"
                );

                Err(RemoteSigningError::RetryExhausted {
                    retries: config.retry_config.max_retries,
                })
            }

            Err(e) => {
                error!(
                    kind = metadata.kind_label(),
                    "Failed to sign message over v2 with a non-retryable error: {e}"
                );
                Err(e)
            }
        }
    }

    /// Sign a message once over v2 (without retry).
    async fn sign_message_v2_once(
        grpc_client: &mut SignerServiceClientV2<Channel>,
        config: &RemoteSigningConfig,
        metrics: &RemoteSigningMetrics,
        message: &[u8],
        metadata: SigningMetadata,
    ) -> Result<Vec<u8>, RemoteSigningError> {
        trace!(
            endpoint = %config.transport_endpoint(),
            message_len = message.len(),
            kind = metadata.kind_label(),
            "Requesting watermarked signature from remote signer"
        );

        check_message(message, metadata)?;

        // `validate_and_resolve_endpoint` guarantees a name under v2; a config built
        // around it still fails closed.
        let replica_name = config.replica_name.as_ref().ok_or_else(|| {
            RemoteSigningError::Configuration("protocol version v2 requires a replica name".into())
        })?;

        let request = Request::new(proto_v2::SignRequest {
            message: message.to_vec(),
            metadata: Some(to_proto(metadata)),
            replica_name: replica_name.to_string(),
        });

        let start = std::time::Instant::now();
        let result = grpc_client
            .sign(request)
            .await
            .inspect_err(|status| {
                // A watermark answer is not a signer error; counting it as one
                // would make the error rate track failover activity.
                if !matches!(
                    status.code(),
                    tonic::Code::FailedPrecondition
                        | tonic::Code::OutOfRange
                        | tonic::Code::Aborted
                ) {
                    metrics.inc_sign_request_errors();
                }
            })
            .map_err(Self::map_v2_sign_status);
        let duration = start.elapsed();

        metrics.observe_sign_request_latency_single(duration);

        let signature = result?.into_inner().signature;

        if signature.len() != ED25519_SIGNATURE_SIZE_BYTES {
            return Err(RemoteSigningError::InvalidResponse(format!(
                "Invalid signature length: expected {} bytes, got {}",
                ED25519_SIGNATURE_SIZE_BYTES,
                signature.len()
            )));
        }

        trace!(
            endpoint = %config.transport_endpoint(),
            duration = ?duration,
            kind = metadata.kind_label(),
            message_len = message.len(),
            signature_len = signature.len(),
            "Received watermarked signature from remote signer"
        );

        Ok(signature)
    }

    /// Map a v2 `Sign` status, treating an ambiguous watermark write as retryable.
    ///
    /// The contract answers an indeterminate write with `INTERNAL` and asks for
    /// the identical candidate to be resent. `INTERNAL` is otherwise permanent
    /// (state corrupt, repository failure), so only the documented detail is
    /// promoted to a retryable error.
    fn map_v2_sign_status(status: tonic::Status) -> RemoteSigningError {
        if status.code() == tonic::Code::Internal
            && status.message().contains(WATERMARK_INDETERMINATE_DETAIL)
        {
            return RemoteSigningError::WatermarkIndeterminate(status.message().to_string());
        }

        RemoteSigningError::from_v2_status(status)
    }

    /// Sign a message once (without retry).
    async fn sign_message_once_internal(
        grpc_client: &mut SignerServiceClient<Channel>,
        config: &RemoteSigningConfig,
        metrics: &RemoteSigningMetrics,
        message: &[u8],
    ) -> Result<Vec<u8>, RemoteSigningError> {
        trace!(
            endpoint = %config.transport_endpoint(),
            message_len = message.len(),
            "Requesting signature from remote signer"
        );

        let request = Request::new(proto::SignRequest {
            message: message.to_vec(),
        });

        let start = std::time::Instant::now();
        let result = grpc_client
            .sign(request)
            .await
            .inspect_err(|_| {
                metrics.inc_sign_request_errors();
            })
            .map_err(|e| RemoteSigningError::Status(Box::new(e)));
        let duration = start.elapsed();

        metrics.observe_sign_request_latency_single(duration);

        let signature = result?.into_inner().signature;

        // Validate Ed25519 signature length (raw bytes, no hex decoding needed)
        if signature.len() != ED25519_SIGNATURE_SIZE_BYTES {
            return Err(RemoteSigningError::InvalidResponse(format!(
                "Invalid signature length: expected {} bytes, got {}",
                ED25519_SIGNATURE_SIZE_BYTES,
                signature.len()
            )));
        }

        trace!(
            endpoint = %config.transport_endpoint(),
            duration = ?duration,
            message_len = message.len(),
            signature_len = signature.len(),
            "Successfully signed message with remote signer"
        );

        Ok(signature)
    }

    /// Get the configuration
    pub fn config(&self) -> &RemoteSigningConfig {
        &self.config
    }

    /// Get the metrics
    pub fn metrics(&self) -> &RemoteSigningMetrics {
        &self.metrics
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use super::*;

    #[test]
    fn only_the_indeterminate_internal_detail_is_promoted_to_retryable() {
        // All three watermark INTERNAL cases share one gRPC code, so the detail
        // string is the only discriminator the contract gives us. This pins the
        // mapping only; drift in the signer's wording is invisible here and is
        // caught by re-syncing the pinned proto.
        let indeterminate = RemoteSignerClient::map_v2_sign_status(tonic::Status::new(
            tonic::Code::Internal,
            "watermark result indeterminate; retry the exact same request",
        ));
        assert!(matches!(
            indeterminate,
            RemoteSigningError::WatermarkIndeterminate(_)
        ));
        assert!(indeterminate.is_retryable());

        for detail in [
            "watermark state corrupt; operator action required",
            "watermark repository failure",
        ] {
            let err = RemoteSignerClient::map_v2_sign_status(tonic::Status::new(
                tonic::Code::Internal,
                detail,
            ));
            assert!(
                matches!(err, RemoteSigningError::Status(_)),
                "{detail} must not be promoted"
            );
            assert!(!err.is_retryable(), "{detail} must not be retried");
        }
    }

    #[test]
    fn sign_status_mapping_keeps_the_watermark_codes_distinct() {
        let violation = RemoteSignerClient::map_v2_sign_status(tonic::Status::new(
            tonic::Code::FailedPrecondition,
            "watermark violation",
        ));
        let stale = RemoteSignerClient::map_v2_sign_status(tonic::Status::new(
            tonic::Code::OutOfRange,
            "watermark stale",
        ));
        let other_replica = RemoteSignerClient::map_v2_sign_status(tonic::Status::new(
            tonic::Code::Aborted,
            "other node signed",
        ));

        assert!(matches!(
            violation,
            RemoteSigningError::WatermarkViolation(_)
        ));
        assert!(matches!(stale, RemoteSigningError::WatermarkStale(_)));
        assert!(matches!(
            other_replica,
            RemoteSigningError::OtherReplicaSigned(_)
        ));
    }

    #[tokio::test]
    async fn client_rejects_plaintext_non_loopback_endpoint() {
        let config = RemoteSigningConfig::new("http://signer:10340".to_string());

        assert!(matches!(
            RemoteSignerClient::new(config).await,
            Err(RemoteSigningError::Configuration(_))
        ));
    }

    #[tokio::test]
    async fn permanent_error_stops_retry_after_first_attempt() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let task_attempts = Arc::clone(&attempts);
        let task = move |context| {
            let attempts = Arc::clone(&task_attempts);
            async move {
                attempts.fetch_add(1, Ordering::Relaxed);
                (
                    context,
                    Err::<(), _>(RemoteSigningError::Authentication("denied".to_string())),
                )
            }
        };

        let (_context, result) = RemoteSignerClient::retry_with_policy(
            task,
            (),
            RetryConfig::new(3, Duration::ZERO, Duration::from_millis(1)),
            |_, _| {},
        )
        .await;

        assert!(matches!(
            result,
            Err(RemoteSigningError::Authentication(message)) if message == "denied"
        ));
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }
}

#[cfg(all(test, feature = "integration-remote-signer"))]
mod integration_tests {
    use super::*;
    use crate::RetryConfig;
    use std::time::Duration;

    #[tokio::test]
    async fn client_creation_success() {
        let config = RemoteSigningConfig::default();
        let result = RemoteSignerClient::new(config.clone()).await;

        assert!(
            result.is_ok(),
            "Client creation should succeed in integration tests. \
             Please ensure the remote signer service is running at {}",
            config.transport_endpoint()
        );
    }

    #[tokio::test]
    async fn client_creation_failure() {
        let config = RemoteSigningConfig::new("http://localhost:9999".to_string());
        let result = RemoteSignerClient::new(config).await;

        // With lazy connection, client creation may succeed but operations will fail
        if let Ok(client) = result {
            // Try to get public key - this should fail
            let public_key_result = client.get_public_key().await;
            assert!(
                public_key_result.is_err(),
                "Public key retrieval should fail with bad endpoint"
            );
        }
    }

    #[tokio::test]
    async fn public_key_retrieval() {
        let config = RemoteSigningConfig::default();
        let client = RemoteSignerClient::new(config)
            .await
            .expect("Failed to create client");

        let public_key_result = client.get_public_key().await;

        match public_key_result {
            Ok(public_key) => {
                assert!(!public_key.is_empty(), "Public key should not be empty");
                // Should always be 32 raw bytes
                assert_eq!(
                    public_key.len(),
                    ED25519_PUBLIC_KEY_SIZE_BYTES,
                    "Public key should be exactly {} bytes, got {}",
                    ED25519_PUBLIC_KEY_SIZE_BYTES,
                    public_key.len()
                );
            }
            Err(e) => {
                panic!("Failed to retrieve public key in integration test: {e:?}");
            }
        }
    }

    #[tokio::test]
    async fn message_signing() {
        let config = RemoteSigningConfig::default();
        let client = RemoteSignerClient::new(config)
            .await
            .expect("Failed to create client");

        let message = b"test message to sign";
        let sign_result = client
            .sign_message(message, SigningMetadata::ValidatorProof)
            .await;

        match sign_result {
            Ok(signature) => {
                assert!(!signature.is_empty(), "Signature should not be empty");
                // Should always be 64 raw bytes
                assert_eq!(
                    signature.len(),
                    ED25519_SIGNATURE_SIZE_BYTES,
                    "Signature should be exactly {} bytes, got {}",
                    ED25519_SIGNATURE_SIZE_BYTES,
                    signature.len()
                );
            }
            Err(e) => {
                panic!("Failed to sign message in integration test: {e:?}");
            }
        }
    }

    #[tokio::test]
    async fn retry_behavior() {
        // Test with a config that will fail (bad endpoint)
        let config = RemoteSigningConfig::new("http://localhost:9999".to_string())
            .with_retry_config(RetryConfig::new(
                2,                          // max_retries
                Duration::from_millis(10),  // short initial backoff for testing
                Duration::from_millis(100), // short max backoff
            ));

        let result = RemoteSignerClient::new(config).await;

        // With lazy connection, client creation may succeed but operations will fail
        if let Ok(client) = result {
            // Try to sign a message - this should fail with retry exhaustion
            let sign_result = client
                .sign_message(b"test", SigningMetadata::ValidatorProof)
                .await;
            assert!(
                sign_result.is_err(),
                "Signing should fail with bad endpoint"
            );

            if let Err(RemoteSigningError::RetryExhausted { retries }) = sign_result {
                assert_eq!(retries, 2, "Should have exhausted exactly 2 retries");
            }
        }
    }
}

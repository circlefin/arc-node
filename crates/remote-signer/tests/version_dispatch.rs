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

//! Which `arc.signer` service a configured client actually talks to.
//!
//! The property that matters most: **a client configured for v2 must never issue an
//! `arc.signer.v1` RPC, including after a v2 request fails.** Falling back would
//! sign outside the equivocation watermark, which is the point of the feature, and
//! the contract states it ("Version 2 does not call version 1 after a failure"). It
//! was previously asserted only in doc comments.
//!
//! Both services are registered on one in-process server, mirroring the real
//! signer, and each records which one was reached.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_consensus_types::config::SignerProtocolVersion;
use arc_consensus_types::signing::{
    telemetry_sign_bytes, PublicKey, SigningMetadata, WatermarkTuple,
};
use arc_consensus_types::B256;
use arc_remote_signer::proto::{v1, v2};
use arc_remote_signer::{
    RemoteSignerClient, RemoteSigningConfig, RemoteSigningError, RemoteSigningProvider, RetryConfig,
};
use tokio::net::TcpListener;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

const SIGNATURE: [u8; 64] = [7u8; 64];
const PUBLIC_KEY: [u8; 32] = [
    0x22, 0xfa, 0xef, 0x22, 0x56, 0x05, 0xe0, 0x8a, 0xbb, 0x38, 0x0a, 0x5d, 0xa3, 0x98, 0xb6, 0x09,
    0xb6, 0x64, 0x1c, 0xd7, 0xd1, 0xe4, 0xd7, 0x18, 0xcc, 0x0f, 0xe6, 0xec, 0xd8, 0xa2, 0xa0, 0x94,
];
const OTHER_PUBLIC_KEY: [u8; 32] = [
    0x78, 0x4a, 0xd3, 0xae, 0x1b, 0xba, 0xc7, 0x1f, 0xf3, 0x93, 0x11, 0xbc, 0xa0, 0xde, 0x25, 0x17,
    0xcd, 0xfa, 0x72, 0x78, 0x57, 0xc5, 0xa2, 0xa5, 0xcb, 0xf3, 0x95, 0xd9, 0xaf, 0x3a, 0xf4, 0x3a,
];
const REPLICA_NAME: &str = "validator-0-a";

/// How the v2 `Sign` handler should answer.
#[derive(Clone, Copy)]
enum V2Outcome {
    Sign,
    Fail(tonic::Code, &'static str),
}

#[derive(Default)]
struct Calls {
    v1_sign: AtomicUsize,
    v1_public_key: AtomicUsize,
    v2_sign: AtomicUsize,
    v2_public_key: AtomicUsize,
    last_v2_metadata: Mutex<Option<v2::SigningMetadata>>,
    last_replica_name: Mutex<Option<String>>,
}

impl Calls {
    fn v1_total(&self) -> usize {
        self.v1_sign
            .load(Ordering::SeqCst)
            .saturating_add(self.v1_public_key.load(Ordering::SeqCst))
    }

    fn v2_metadata(&self) -> v2::SigningMetadata {
        self.last_v2_metadata
            .lock()
            .expect("metadata mutex is never poisoned")
            .expect("v2 requires metadata to be present")
    }

    fn replica_name(&self) -> String {
        self.last_replica_name
            .lock()
            .expect("replica name mutex is never poisoned")
            .clone()
            .expect("a v2 Sign was received")
    }
}

struct V1Service {
    calls: Arc<Calls>,
    public_key: Vec<u8>,
}

#[tonic::async_trait]
impl v1::signer_service_server::SignerService for V1Service {
    async fn public_key(
        &self,
        _request: Request<v1::PublicKeyRequest>,
    ) -> Result<Response<v1::PublicKeyResponse>, Status> {
        self.calls.v1_public_key.fetch_add(1, Ordering::SeqCst);
        Ok(Response::new(v1::PublicKeyResponse {
            public_key: self.public_key.clone(),
        }))
    }

    async fn sign(
        &self,
        _request: Request<v1::SignRequest>,
    ) -> Result<Response<v1::SignResponse>, Status> {
        self.calls.v1_sign.fetch_add(1, Ordering::SeqCst);
        Ok(Response::new(v1::SignResponse {
            signature: SIGNATURE.to_vec(),
        }))
    }
}

struct V2Service {
    calls: Arc<Calls>,
    outcome: V2Outcome,
    public_key: Vec<u8>,
}

#[tonic::async_trait]
impl v2::signer_service_server::SignerService for V2Service {
    async fn public_key(
        &self,
        _request: Request<v2::PublicKeyRequest>,
    ) -> Result<Response<v2::PublicKeyResponse>, Status> {
        self.calls.v2_public_key.fetch_add(1, Ordering::SeqCst);
        Ok(Response::new(v2::PublicKeyResponse {
            public_key: self.public_key.clone(),
            attestation_document: Vec::new(),
        }))
    }

    async fn sign(
        &self,
        request: Request<v2::SignRequest>,
    ) -> Result<Response<v2::SignResponse>, Status> {
        self.calls.v2_sign.fetch_add(1, Ordering::SeqCst);
        let request = request.into_inner();
        *self
            .calls
            .last_v2_metadata
            .lock()
            .expect("metadata mutex is never poisoned") = request.metadata;
        *self
            .calls
            .last_replica_name
            .lock()
            .expect("replica name mutex is never poisoned") = Some(request.replica_name);

        match self.outcome {
            V2Outcome::Sign => Ok(Response::new(v2::SignResponse {
                signature: SIGNATURE.to_vec(),
            })),
            V2Outcome::Fail(code, message) => Err(Status::new(code, message)),
        }
    }
}

/// Serve v1 always, and v2 only when `serve_v2` — so an absent v2 produces a real
/// `UNIMPLEMENTED` from tonic rather than a hand-written one.
async fn spawn_signer(serve_v2: bool, outcome: V2Outcome) -> (SocketAddr, Arc<Calls>) {
    spawn_signer_with_public_key(PUBLIC_KEY.to_vec(), serve_v2, outcome).await
}

async fn spawn_signer_with_public_key(
    public_key: Vec<u8>,
    serve_v2: bool,
    outcome: V2Outcome,
) -> (SocketAddr, Arc<Calls>) {
    let calls = Arc::new(Calls::default());

    // Hold the bound listener and hand it to the server, rather than reserving a
    // port and releasing it: releasing leaves a window where another test's server
    // can take the address, which surfaces as a baffling call-count mismatch.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let addr = listener.local_addr().expect("listener has an address");
    let incoming = futures::stream::unfold(listener, |listener| async move {
        let accepted: Result<tokio::net::TcpStream, std::io::Error> =
            listener.accept().await.map(|(stream, _)| stream);
        Some((accepted, listener))
    });

    let v1_service = v1::signer_service_server::SignerServiceServer::new(V1Service {
        calls: Arc::clone(&calls),
        public_key: public_key.clone(),
    });
    let v2_service = v2::signer_service_server::SignerServiceServer::new(V2Service {
        calls: Arc::clone(&calls),
        outcome,
        public_key,
    });

    tokio::spawn(async move {
        let builder = Server::builder().add_service(v1_service);

        let result = if serve_v2 {
            builder
                .add_service(v2_service)
                .serve_with_incoming(incoming)
                .await
        } else {
            builder.serve_with_incoming(incoming).await
        };

        // Surfacing this points at the cause; swallowing it would leave a client
        // error as the only symptom.
        if let Err(e) = result {
            panic!("signer stub stopped serving: {e}");
        }
    });

    (addr, calls)
}

fn config(addr: SocketAddr, version: SignerProtocolVersion) -> RemoteSigningConfig {
    RemoteSigningConfig {
        endpoint: format!("http://{addr}"),
        protocol_version: version,
        // One attempt plus two retries, so budget exhaustion is quick.
        retry_config: RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(5)),
        replica_name: Some(REPLICA_NAME.parse().expect("valid replica name")),
        ..RemoteSigningConfig::default()
    }
}

fn pinned_config(
    addr: SocketAddr,
    version: SignerProtocolVersion,
    expected_public_key: [u8; 32],
) -> RemoteSigningConfig {
    config(addr, version).with_expected_public_key(
        PublicKey::from_bytes(expected_public_key).expect("valid test public key"),
    )
}

async fn client(addr: SocketAddr, version: SignerProtocolVersion) -> RemoteSignerClient {
    RemoteSignerClient::new(config(addr, version))
        .await
        .expect("client connects to the stub")
}

fn prevote(height: u64, round: i64) -> SigningMetadata {
    SigningMetadata::Prevote(WatermarkTuple::new(height, round).expect("valid tuple"))
}

#[tokio::test]
async fn v2_client_reaches_v2_with_the_expected_tuple() {
    let (addr, calls) = spawn_signer(true, V2Outcome::Sign).await;

    client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect("v2 signs");

    assert_eq!(calls.v2_sign.load(Ordering::SeqCst), 1);
    assert_eq!(calls.v1_total(), 0, "a v2 client must not touch v1");

    let metadata = calls.v2_metadata();
    assert_eq!(metadata.kind, v2::MessageKind::Prevote as i32);
    assert_eq!(metadata.height, Some(11));
    assert_eq!(metadata.round, Some(0), "round 0 is present, not absent");
    assert_eq!(
        calls.replica_name(),
        REPLICA_NAME,
        "the signer keys the owner check on this name"
    );
}

/// The signer refuses every `Sign` without a replica name, so a v2 client without
/// one must not start.
#[tokio::test]
async fn a_v2_client_without_a_replica_name_does_not_start() {
    let (addr, calls) = spawn_signer(true, V2Outcome::Sign).await;

    let error = RemoteSignerClient::new(RemoteSigningConfig {
        replica_name: None,
        ..config(addr, SignerProtocolVersion::V2)
    })
    .await
    .err()
    .expect("v2 requires a replica name");

    assert!(
        matches!(error, RemoteSigningError::Configuration(_)),
        "got {error}"
    );
    assert_eq!(calls.v2_sign.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn v1_client_reaches_v1() {
    let (addr, calls) = spawn_signer(true, V2Outcome::Sign).await;

    client(addr, SignerProtocolVersion::V1)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect("v1 signs");

    assert_eq!(calls.v1_sign.load(Ordering::SeqCst), 1);
    assert_eq!(calls.v2_sign.load(Ordering::SeqCst), 0);
}

/// The safety property, across every way a v2 `Sign` can fail.
#[tokio::test]
async fn a_failed_v2_request_never_falls_back_to_v1() {
    for (code, message) in [
        (tonic::Code::FailedPrecondition, "watermark violation"),
        (tonic::Code::OutOfRange, "watermark stale"),
        (tonic::Code::Aborted, "other node signed"),
        (
            tonic::Code::Internal,
            "watermark result indeterminate; retry the exact same request",
        ),
        (
            tonic::Code::Internal,
            "watermark state corrupt; operator action required",
        ),
        (tonic::Code::InvalidArgument, "invalid watermark candidate"),
    ] {
        let (addr, calls) = spawn_signer(true, V2Outcome::Fail(code, message)).await;

        client(addr, SignerProtocolVersion::V2)
            .await
            .sign_message(b"preimage", prevote(11, 0))
            .await
            .expect_err("the signer refused");

        assert!(calls.v2_sign.load(Ordering::SeqCst) >= 1, "{message}");
        assert_eq!(
            calls.v1_total(),
            0,
            "{message}: falling back to v1 would sign outside the watermark"
        );
    }
}

#[tokio::test]
async fn watermark_codes_surface_as_their_own_variants() {
    let (addr, _) = spawn_signer(
        true,
        V2Outcome::Fail(tonic::Code::FailedPrecondition, "watermark violation"),
    )
    .await;
    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect_err("refused");
    assert!(
        matches!(error, RemoteSigningError::WatermarkViolation(_)),
        "got {error}"
    );

    let (addr, _) = spawn_signer(
        true,
        V2Outcome::Fail(tonic::Code::OutOfRange, "watermark stale"),
    )
    .await;
    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect_err("refused");
    assert!(
        matches!(error, RemoteSigningError::WatermarkStale(_)),
        "got {error}"
    );

    let (addr, _) = spawn_signer(
        true,
        V2Outcome::Fail(tonic::Code::Aborted, "other node signed"),
    )
    .await;
    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect_err("refused");
    assert!(
        matches!(error, RemoteSigningError::OtherReplicaSigned(_)),
        "got {error}"
    );

    let (addr, _) = spawn_signer(
        true,
        V2Outcome::Fail(tonic::Code::InvalidArgument, "invalid watermark candidate"),
    )
    .await;
    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect_err("refused");
    assert!(
        matches!(error, RemoteSigningError::InvalidMetadata(_)),
        "got {error}"
    );
}

/// `ABORTED` is retryable in generic gRPC usage, but here it means another node owns
/// the height, and the signer answers every resend identically. Retrying would spend
/// the budget and surface as `RetryExhausted`, losing that fact.
#[tokio::test]
async fn other_replica_signed_is_answered_once_and_not_retried() {
    let (addr, calls) = spawn_signer(
        true,
        V2Outcome::Fail(tonic::Code::Aborted, "other node signed"),
    )
    .await;

    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect_err("another node owns the height");

    assert!(
        matches!(error, RemoteSigningError::OtherReplicaSigned(_)),
        "expected OtherReplicaSigned, got {error}"
    );
    assert_eq!(
        calls.v2_sign.load(Ordering::SeqCst),
        1,
        "must not be retried"
    );
}

/// Exhausting the budget on an indeterminate write must not read as "the signer was
/// unreachable": the watermark may have advanced, so only a byte-identical candidate
/// is safe to resend. This is the arm-ordering bug that is invisible in review.
#[tokio::test]
async fn exhausting_the_budget_on_indeterminate_yields_unconfirmed() {
    let (addr, calls) = spawn_signer(
        true,
        V2Outcome::Fail(
            tonic::Code::Internal,
            "watermark result indeterminate; retry the exact same request",
        ),
    )
    .await;

    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect_err("the budget runs out");

    assert!(
        matches!(error, RemoteSigningError::WatermarkUnconfirmed { .. }),
        "expected WatermarkUnconfirmed, got {error}"
    );
    assert!(
        calls.v2_sign.load(Ordering::SeqCst) > 1,
        "an indeterminate write must be retried"
    );
    assert_eq!(calls.v1_total(), 0);
}

#[tokio::test]
async fn a_signer_without_v2_surfaces_as_v2_unsupported() {
    let (addr, calls) = spawn_signer(false, V2Outcome::Sign).await;

    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .get_public_key()
        .await
        .expect_err("v2 is not served");

    assert!(
        matches!(error, RemoteSigningError::V2Unsupported(_)),
        "expected V2Unsupported, got {error}"
    );
    assert_eq!(
        calls.v1_public_key.load(Ordering::SeqCst),
        0,
        "the startup probe must not silently use v1"
    );
}

/// The runtime half of the same failure. `UNIMPLEMENTED` at startup means a
/// misconfigured node; on `Sign` it means a signer that was serving v2 has stopped —
/// the contract registers v2 only after the durable repository is constructed, so a
/// signer restart during a storage outage produces exactly this on a live validator.
#[tokio::test]
async fn a_signer_that_stops_serving_v2_surfaces_as_v2_unsupported_when_signing() {
    let (addr, calls) = spawn_signer(false, V2Outcome::Sign).await;

    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message(b"preimage", prevote(11, 0))
        .await
        .expect_err("v2 is not served");

    assert!(
        matches!(error, RemoteSigningError::V2Unsupported(_)),
        "got {error}"
    );
    assert_eq!(
        calls.v1_sign.load(Ordering::SeqCst),
        0,
        "must not fall back to v1"
    );
}

/// The telemetry door: this path used to be pinned to v1 regardless of
/// configuration, making it a second unwatermarked route into the signer.
#[tokio::test]
async fn the_no_retry_path_also_honours_the_configured_version() {
    let (addr, calls) = spawn_signer(true, V2Outcome::Sign).await;

    client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message_once(
            &telemetry_sign_bytes(&[0xab; 32]),
            SigningMetadata::Telemetry,
        )
        .await
        .expect("v2 signs telemetry");

    assert_eq!(calls.v2_sign.load(Ordering::SeqCst), 1);
    assert_eq!(
        calls.v1_total(),
        0,
        "telemetry must not reach v1 under a v2 configuration"
    );

    let metadata = calls.v2_metadata();
    assert_eq!(metadata.kind, v2::MessageKind::Telemetry as i32);
    assert_eq!(metadata.height, None, "telemetry is not watermarked");
    assert_eq!(metadata.round, None, "telemetry is not watermarked");
    assert_eq!(calls.replica_name(), REPLICA_NAME);
}

#[tokio::test]
async fn provider_starts_with_the_expected_public_key() {
    let (addr, calls) = spawn_signer(true, V2Outcome::Sign).await;

    let provider =
        RemoteSigningProvider::new(pinned_config(addr, SignerProtocolVersion::V2, PUBLIC_KEY))
            .await
            .expect("the signer returns the pinned identity");

    assert_eq!(
        provider
            .public_key()
            .await
            .expect("the validated identity is cached")
            .as_bytes(),
        &PUBLIC_KEY
    );
    assert_eq!(
        calls.v2_public_key.load(Ordering::SeqCst),
        1,
        "provider construction validates and caches the identity"
    );
}

#[tokio::test]
async fn provider_starts_without_an_expected_public_key() {
    let (addr, calls) = spawn_signer(false, V2Outcome::Sign).await;

    let provider = RemoteSigningProvider::new(config(addr, SignerProtocolVersion::V1))
        .await
        .expect("an unpinned signer remains supported");

    assert_eq!(
        provider
            .public_key()
            .await
            .expect("the reported identity is cached")
            .as_bytes(),
        &PUBLIC_KEY
    );
    assert_eq!(calls.v1_public_key.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn provider_rejects_a_different_public_key_during_startup() {
    let (addr, calls) = spawn_signer(false, V2Outcome::Sign).await;

    let error = match RemoteSigningProvider::new(pinned_config(
        addr,
        SignerProtocolVersion::V1,
        OTHER_PUBLIC_KEY,
    ))
    .await
    {
        Ok(_) => panic!("a signer with a different identity must be rejected"),
        Err(error) => error,
    };

    assert!(matches!(
        &error,
        RemoteSigningError::PublicKeyMismatch { expected, actual }
            if *expected == B256::from(OTHER_PUBLIC_KEY)
                && *actual == B256::from(PUBLIC_KEY)
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "Remote signer public key mismatch: expected {}, got {}",
            B256::from(OTHER_PUBLIC_KEY),
            B256::from(PUBLIC_KEY)
        )
    );
    assert_eq!(calls.v1_public_key.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn provider_rejects_a_malformed_public_key_during_startup() {
    let mut malformed_public_key = [0x01; 32];
    malformed_public_key[31] = 0x00;
    let (addr, _) =
        spawn_signer_with_public_key(malformed_public_key.to_vec(), false, V2Outcome::Sign).await;

    let error = match RemoteSigningProvider::new(pinned_config(
        addr,
        SignerProtocolVersion::V1,
        PUBLIC_KEY,
    ))
    .await
    {
        Ok(_) => panic!("a malformed signer identity must be rejected"),
        Err(error) => error,
    };

    assert!(matches!(error, RemoteSigningError::InvalidResponse(_)));
}

/// The signer refuses telemetry that is not the domain tag and a 32-byte digest. The
/// client refuses it first, so the defect surfaces without a round trip.
#[tokio::test]
async fn malformed_telemetry_never_reaches_the_signer() {
    let (addr, calls) = spawn_signer(true, V2Outcome::Sign).await;

    let error = client(addr, SignerProtocolVersion::V2)
        .await
        .sign_message_once(b"telemetry digest", SigningMetadata::Telemetry)
        .await
        .expect_err("not telemetry-shaped");

    assert!(
        matches!(error, RemoteSigningError::InvalidMetadata(_)),
        "got {error}"
    );
    assert_eq!(calls.v2_sign.load(Ordering::SeqCst), 0);
    assert_eq!(calls.v1_total(), 0);
}

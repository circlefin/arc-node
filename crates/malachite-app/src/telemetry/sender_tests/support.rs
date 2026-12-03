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

use super::*;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::prelude::{Engine as _, BASE64_STANDARD};
use bytesize::ByteSize;
use rand::rngs::{OsRng, StdRng};
use rand::{RngCore, SeedableRng};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use arc_consensus_db::{DbMetrics, DbUpgrade};
use arc_signer::local::{LocalSigningProvider, PrivateKey};
use arc_signer::{ArcSigningProvider, PublicKey};

use crate::metrics::AppMetrics;
use crate::telemetry::bundle::{RecordCategory, SignedTelemetryBundle, TelemetryBundle};
use crate::telemetry::collector::{ApiRecordKind, DbBatch, GapReason, HeightWindow};
use crate::telemetry::{
    build_config_snapshot, build_telemetry_http_client, TelemetryConfigSnapshot, TelemetryHttpRole,
};

/// A collector that serves a configurable height window and one commit
/// record per height, so the delivery loop can be driven without an engine.
pub(crate) struct StubCollector {
    pub(crate) window: Mutex<Option<HeightWindow>>,
    /// When set, `db_batch` reports the range as unreadable through this height.
    pub(crate) unreadable_through: Mutex<Option<Height>>,
    pub(crate) api_records_available: Mutex<bool>,
    pub(crate) api_records: AtomicU64,
    pub(crate) in_valset: Mutex<bool>,
    /// When set, [`TelemetryCollect::in_current_valset`] returns
    /// [`CollectError::ApiUnavailable`].
    pub(crate) valset_check_error: Mutex<bool>,
    pub(crate) commit_padding_bytes: Mutex<usize>,
    pub(crate) api_record_padding_bytes: Mutex<usize>,
}

impl StubCollector {
    pub(crate) fn new(earliest: u64, head: u64) -> Arc<Self> {
        Arc::new(Self {
            window: Mutex::new(Some(HeightWindow {
                earliest: Height::new(earliest),
                head: Height::new(head),
            })),
            unreadable_through: Mutex::new(None),
            api_records_available: Mutex::new(true),
            api_records: AtomicU64::new(0),
            in_valset: Mutex::new(true),
            valset_check_error: Mutex::new(false),
            commit_padding_bytes: Mutex::new(0),
            api_record_padding_bytes: Mutex::new(0),
        })
    }

    pub(crate) fn set_window(&self, earliest: u64, head: u64) {
        *self.window.lock().expect("lock") = Some(HeightWindow {
            earliest: Height::new(earliest),
            head: Height::new(head),
        });
    }
}

#[async_trait]
impl TelemetryCollect for Arc<StubCollector> {
    async fn height_window(&self) -> Result<Option<HeightWindow>, CollectError> {
        Ok(*self.window.lock().expect("lock"))
    }

    async fn db_batch(&self, from: Height, count: u64) -> Result<DbBatch, CollectError> {
        if let Some(through) = *self.unreadable_through.lock().expect("lock") {
            return Ok(DbBatch::Skip {
                through,
                reason: GapReason::Unreadable,
            });
        }

        let padding = *self.commit_padding_bytes.lock().expect("lock");
        let records = (0..count)
            .map(|offset| {
                let height = from.as_u64() + offset;
                // High-entropy padding so zstd cannot collapse the body under the cap.
                let pad = incompressible_pad(padding, height);
                TelemetryRecord::new(
                    RecordCategory::Commit,
                    height,
                    &json!({ "height": height, "pad": pad }),
                )
                .expect("json is encodable")
            })
            .collect();

        Ok(DbBatch::Ready {
            db_records: records,
            covered_through: Height::new(from.as_u64() + count - 1),
        })
    }

    async fn api_record(
        &self,
        kind: ApiRecordKind,
        height: Height,
    ) -> Result<TelemetryRecord, CollectError> {
        self.api_records.fetch_add(1, Ordering::SeqCst);
        if !*self.api_records_available.lock().expect("lock") {
            return Err(CollectError::ApiUnavailable);
        }
        let padding = *self.api_record_padding_bytes.lock().expect("lock");
        // Mix the kind in: all four API records share a height, and kind 0 must
        // not reduce to the bare height, which `db_batch` already uses for H.
        let pad = incompressible_pad(
            padding,
            height.as_u64() ^ (kind as u64).wrapping_add(1).rotate_left(32),
        );
        Ok(TelemetryRecord::new(
            kind.category(),
            height.as_u64(),
            &json!({ "kind": kind.as_str(), "pad": pad }),
        )
        .expect("json is encodable"))
    }

    async fn in_current_valset(&self, _address: Address) -> Result<bool, CollectError> {
        if *self.valset_check_error.lock().expect("lock") {
            return Err(CollectError::ApiUnavailable);
        }
        Ok(*self.in_valset.lock().expect("lock"))
    }
}

fn incompressible_pad(len: usize, seq: u64) -> String {
    // Seeded random bytes (base64-encoded) so zstd cannot collapse the pad the
    // way a linear printable mix would — that under-estimated wire size in
    // oversize tests. `len` is pre-base64 byte count (~4/3·len on the wire).
    // `seq` must differ across records in one compressed envelope (DB heights,
    // and API kinds at the same height) so pads stay distinct under zstd.
    let mut bytes = vec![0u8; len];
    StdRng::seed_from_u64(0x7E1E_7E71 ^ seq).fill_bytes(&mut bytes);
    BASE64_STANDARD.encode(bytes)
}

/// API records disabled; config omitted unless tests pass a snapshot.
pub(crate) fn test_config() -> TelemetryConfig {
    TelemetryConfig {
        enabled: true,
        endpoint: None,
        db_poll_interval: Duration::from_millis(50),
        api_poll_interval: Duration::ZERO,
        max_heights_per_bundle: 10,
        max_bundle_bytes: TelemetryConfig::DEFAULT_MAX_BUNDLE_BYTES,
        request_timeout: Duration::from_secs(5),
        backoff_initial: Duration::from_secs(1),
        backoff_max: Duration::from_secs(60),
    }
}

pub(crate) fn test_config_snapshot() -> TelemetryConfigSnapshot {
    build_config_snapshot(&arc_consensus_types::Config::default())
}

pub(crate) const ALWAYS_DUE: Duration = Duration::from_nanos(1);

pub(crate) struct Harness {
    pub(crate) sender: TelemetrySender<Arc<StubCollector>>,
    pub(crate) collector: Arc<StubCollector>,
    pub(crate) store: Store,
    pub(crate) metrics: AppMetrics,
    pub(crate) public_key: PublicKey,
    pub(crate) _temp: tempfile::TempDir,
}

pub(crate) async fn harness(server: &MockServer, config: TelemetryConfig) -> Harness {
    harness_with_window(server, config, 1, 5, None).await
}

pub(crate) async fn harness_with_window(
    server: &MockServer,
    config: TelemetryConfig,
    earliest: u64,
    head: u64,
    config_snapshot: Option<TelemetryConfigSnapshot>,
) -> Harness {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(
        temp.path().join("db"),
        DbMetrics::default(),
        DbUpgrade::Skip,
        ByteSize::mib(64),
    )
    .await
    .expect("store opens");

    let provider = LocalSigningProvider::new(PrivateKey::generate(OsRng));
    let public_key = provider.public_key();
    let signer = TelemetryBundleSigner::new(ArcSigningProvider::Local(provider));
    let collector = StubCollector::new(earliest, head);
    let metrics = AppMetrics::default();
    let sender = TelemetrySender::new(
        SenderDeps {
            config,
            transport: Transport {
                endpoint: format!("{}/v1/telemetry", server.uri()),
                client: build_telemetry_http_client(
                    Duration::from_secs(5),
                    "arc-node-consensus-test",
                    false,
                    TelemetryHttpRole::Ingest,
                )
                .expect("ingest test client builds"),
            },
            store: store.clone(),
            signer,
            metrics: metrics.clone(),
            identity: SenderIdentity {
                consensus_address: Address::new([0x11; 20]),
                chain_id: 1337,
            },
            config_snapshot,
        },
        Arc::clone(&collector),
    );

    Harness {
        sender,
        collector,
        store,
        metrics,
        public_key,
        _temp: temp,
    }
}

pub(crate) async fn mock_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/telemetry"))
        .and(header("content-encoding", "zstd"))
        .respond_with(ResponseTemplate::new(200))
        .mount(server)
        .await;
}

pub(crate) struct DecodedBody {
    pub(crate) signed: SignedTelemetryBundle,
    pub(crate) bundle: TelemetryBundle,
}

pub(crate) fn decode_body(request: &Request) -> DecodedBody {
    let json = zstd::decode_all(request.body.as_slice()).expect("body is zstd");
    let signed: SignedTelemetryBundle =
        serde_json::from_slice(&json).expect("body is a signed envelope");
    let bundle = signed
        .decode_bundle()
        .expect("bundle field is base64(JSON)");
    DecodedBody { signed, bundle }
}

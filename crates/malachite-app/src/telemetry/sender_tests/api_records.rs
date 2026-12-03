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

use std::sync::atomic::Ordering;
use std::time::Duration;

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::metrics::TelemetryFailureStage;
use crate::telemetry::bundle::RecordCategory;

fn api_record_count(b: &TelemetryBundle) -> usize {
    b.records
        .iter()
        .filter(|r| {
            matches!(
                r.category,
                RecordCategory::ConsensusState
                    | RecordCategory::NetworkState
                    | RecordCategory::Status
                    | RecordCategory::Metrics
            )
        })
        .count()
}

/// API records are captured once per interval: present on the first send,
/// omitted while the interval has not elapsed, then recaptured when due again.
#[tokio::test]
async fn api_records_follow_their_own_interval() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.api_poll_interval = Duration::from_secs(3600);
    let mut h = harness(&server, config).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    h.collector.set_window(1, 7);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);

    let requests = server.received_requests().await.unwrap();
    let first = decode_body(&requests[0]).bundle;
    let second = decode_body(&requests[1]).bundle;

    assert_eq!(
        api_record_count(&first),
        4,
        "the first sending tick carries all API records"
    );
    assert_eq!(
        api_record_count(&second),
        0,
        "an hour-long interval has not elapsed, so no API record is recaptured"
    );
    assert_eq!(
        h.collector.api_records.load(Ordering::SeqCst),
        4,
        "API collectors are polled once per interval, not once per tick"
    );

    // Interval already elapsed (`ALWAYS_DUE`): a fresh capture on each send.
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.api_poll_interval = ALWAYS_DUE;
    let mut h = harness(&server, config).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    h.collector.set_window(1, 7);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        h.collector.api_records.load(Ordering::SeqCst),
        8,
        "once the interval elapses, API records are recaptured"
    );
    assert_eq!(
        api_record_count(&decode_body(&requests[1]).bundle),
        4,
        "the recaptured API records must be on the wire, not only polled"
    );
}

/// A zero `api_poll_interval` means API records are off.
#[tokio::test]
async fn a_zero_interval_disables_api_records() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);
    h.sender.tick().await;
    h.collector.set_window(1, 7);
    h.sender.tick().await;

    assert_eq!(h.collector.api_records.load(Ordering::SeqCst), 0);

    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .flat_map(|r| decode_body(r).bundle.records)
            .all(|r| !matches!(
                r.category,
                RecordCategory::ConsensusState
                    | RecordCategory::NetworkState
                    | RecordCategory::Status
                    | RecordCategory::Metrics
            )),
        "no API record may be sent when api_poll_interval is zero"
    );
}

/// An API/config-only bundle still gets sent, and still must not move the
/// cursor, because it covers no stored height.
#[tokio::test]
async fn an_api_config_only_bundle_does_not_advance_the_cursor() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.api_poll_interval = ALWAYS_DUE;
    let mut h = harness(&server, config).await;

    h.sender.tick().await; // initialize at height 5; head does not move

    assert_eq!(
        h.sender.tick().await,
        TickOutcome::Sent,
        "an API/config-only bundle is still worth sending"
    );
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(5)),
        "API/config-only delivery must not advance the delivery cursor"
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let bundle = decode_body(&requests[0]).bundle;
    assert!(
        bundle
            .records
            .iter()
            .all(|r| r.category.is_api_record() || r.category.is_snapshot()),
        "the bundle must contain only API/config records when no per-height DB heights are pending"
    );
}

/// Unavailable API records are skipped independently; the interval still advances
/// so a missing actor cannot become a hot loop.
#[tokio::test]
async fn unavailable_api_records_are_skipped_without_failing_the_tick() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.api_poll_interval = ALWAYS_DUE;
    let mut h = harness(&server, config).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);
    *h.collector.api_records_available.lock().unwrap() = false;

    assert_eq!(
        h.sender.tick().await,
        TickOutcome::Sent,
        "per-height records still send when every API record is unavailable"
    );

    let requests = server.received_requests().await.unwrap();
    assert!(
        decode_body(&requests[0])
            .bundle
            .records
            .iter()
            .all(|r| !(r.category.is_api_record() || r.category.is_snapshot())),
        "unavailable API records must not appear in the bundle"
    );
    assert!(
        h.metrics
            .telemetry()
            .get_bundles_failed_count(TelemetryFailureStage::Api)
            >= 4,
        "each skipped API record is counted"
    );
}

#[tokio::test]
async fn config_snapshot_is_sent_once_per_process() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h =
        harness_with_window(&server, test_config(), 1, 5, Some(test_config_snapshot())).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    h.collector.set_window(1, 7);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);

    let configs: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .flat_map(|r| decode_body(r).bundle.records)
        .filter(|r| r.category == RecordCategory::Config)
        .collect();
    assert_eq!(configs.len(), 1, "config only in the first accepted bundle");
}

#[tokio::test]
async fn config_snapshot_retries_until_ingest_accepts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/telemetry"))
        .and(header("content-encoding", "zstd"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mock_ok(&server).await;

    let mut h =
        harness_with_window(&server, test_config(), 1, 5, Some(test_config_snapshot())).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);
    assert_eq!(h.sender.tick().await, TickOutcome::Failed);

    h.collector.set_window(1, 7);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(decode_body(&requests[0])
        .bundle
        .records
        .iter()
        .any(|r| r.category == RecordCategory::Config));
    assert!(decode_body(&requests[1])
        .bundle
        .records
        .iter()
        .any(|r| r.category == RecordCategory::Config));

    h.collector.set_window(1, 8);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert!(decode_body(&server.received_requests().await.unwrap()[2])
        .bundle
        .records
        .iter()
        .all(|r| r.category != RecordCategory::Config));
}

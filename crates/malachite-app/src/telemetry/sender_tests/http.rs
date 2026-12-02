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

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::metrics::TelemetryFailureStage;
use crate::telemetry::bundle::RecordCategory;

/// Only HTTP 200 advances the cursor; 202 and 5xx leave it alone for replay.
#[tokio::test]
async fn non_200_responses_leave_the_cursor_alone() {
    for status in [202u16, 500] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let mut h = harness(&server, test_config()).await;

        h.sender.tick().await; // initialize at height 5
        h.collector.set_window(1, 9);

        assert_eq!(
            h.sender.tick().await,
            TickOutcome::Failed,
            "status {status} must not be treated as acknowledgement"
        );
        assert_eq!(
            h.store.get_telemetry_cursor().await.unwrap(),
            Some(Height::new(5)),
            "status {status}: rejected bundle must be replayed, so the cursor cannot advance"
        );
        assert_eq!(
            h.metrics
                .telemetry()
                .get_bundles_failed_count(TelemetryFailureStage::Status),
            1,
            "status {status}: rejected status is attributed to the status stage"
        );
        assert_eq!(h.metrics.telemetry().get_bundles_sent_count(), 0);
    }
}

/// Redirects must not be followed: a 302 must not advance the cursor even if a
/// follow-on hop would return 200 (ADR-0008 / HTTPS config checks).
#[tokio::test]
async fn a_302_response_does_not_advance_the_cursor() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/telemetry"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/v1/telemetry-ok"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/telemetry-ok"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await;
    h.collector.set_window(1, 9);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(5)),
        "a redirect must not be treated as an acknowledgement"
    );
    assert_eq!(
        h.metrics
            .telemetry()
            .get_bundles_failed_count(TelemetryFailureStage::Status),
        1
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "the client must not follow the redirect to a second URL"
    );
    assert_eq!(requests[0].url.path(), "/v1/telemetry");
}

/// Retriable failure re-POSTs the sealed body (ADR-0008). Head advances 7→8
/// after the failure so a rebuild would include height 8 / a second API poll.
#[tokio::test]
async fn a_failed_send_replays_the_same_sealed_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mock_ok(&server).await;

    let mut config = test_config();
    config.api_poll_interval = ALWAYS_DUE;
    let mut h = harness(&server, config).await;
    h.sender.tick().await; // initialize at height 5
    h.collector.set_window(1, 7);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_eq!(h.collector.api_records.load(Ordering::SeqCst), 4);

    // Head moves while the sealed body is outstanding — replay must still
    // carry the original heights and API record set, not a fresh capture.
    h.collector.set_window(1, 8);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.collector.api_records.load(Ordering::SeqCst),
        4,
        "retriable failure must re-POST the sealed body without recapturing API records"
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].body, requests[1].body,
        "retriable failure re-POSTs the same sealed octets (ADR-0008)"
    );

    let first = decode_body(&requests[0]);
    let second = decode_body(&requests[1]);
    let commit_heights = |b: &TelemetryBundle| -> Vec<u64> {
        b.records
            .iter()
            .filter(|r| r.category == RecordCategory::Commit)
            .map(|r| r.height)
            .collect()
    };
    let api_count = |b: &TelemetryBundle| {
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
    };

    assert_eq!(
        commit_heights(&first.bundle),
        vec![6, 7],
        "sealed range is fixed at first sign"
    );
    assert_eq!(
        commit_heights(&second.bundle),
        vec![6, 7],
        "replay must not pick up height 8 added after the seal"
    );
    assert_eq!(first.signed.signature, second.signed.signature);
    assert_eq!(
        first.bundle.signed_at_unix, second.bundle.signed_at_unix,
        "signed_at_unix is fixed for the sealed body lifetime"
    );
    assert_eq!(api_count(&first.bundle), 4);
    assert_eq!(api_count(&second.bundle), 4);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(7)),
        "cursor advances only after 200, and only over the sealed range"
    );
}

#[tokio::test]
async fn a_transport_error_is_a_failure_not_a_panic() {
    let server = MockServer::start().await;
    let mut h = harness(&server, test_config()).await;
    h.sender.tick().await;
    h.collector.set_window(1, 9);
    h.sender.transport.endpoint = "http://127.0.0.1:1/v1/telemetry".to_string();

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(5))
    );
}

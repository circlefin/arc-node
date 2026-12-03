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

use std::time::Duration;

use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::metrics::TelemetryFailureStage;

#[tokio::test]
async fn rate_limited_response_respects_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "12"))
        .mount(&server)
        .await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_eq!(
        h.sender.current_backoff(),
        Some(Duration::from_secs(12)),
        "429 should honor clamped Retry-After"
    );
}

#[tokio::test]
async fn payload_too_large_is_terminal_client_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(413))
        .mount(&server)
        .await;

    let mut h = harness(&server, test_config()).await;
    h.sender.tick().await;
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_eq!(
        h.metrics
            .telemetry()
            .get_bundles_failed_count(TelemetryFailureStage::Status),
        1
    );
    assert_eq!(
        h.sender.current_backoff(),
        Some(Duration::from_secs(60)),
        "413 uses terminal 4xx max backoff"
    );
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(5)),
        "413 must not advance the cursor"
    );

    // Discarded sealed body: the next tick builds and signs again (not a re-POST).
    h.collector.set_window(1, 7);
    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_ne!(
        requests[0].body, requests[1].body,
        "terminal 4xx must discard the sealed body so the next tick re-signs"
    );
}

#[tokio::test]
async fn request_timeout_408_is_retriable_and_keeps_the_sealed_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(408))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mock_ok(&server).await;

    let mut h = harness(&server, test_config()).await;
    h.sender.tick().await;
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_ne!(
        h.sender.current_backoff(),
        Some(Duration::from_secs(60)),
        "408 must not use terminal max backoff"
    );
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(5)),
        "408 must not advance the cursor"
    );
    let signs_after_408 = h.sender.signer().sign_call_count();

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.sender.signer().sign_call_count(),
        signs_after_408,
        "408 must re-POST the same sealed body without re-signing"
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].body, requests[1].body,
        "408 must re-POST the same sealed body"
    );
}

/// Sender backoff grows across retriable failures; `tick()` does not clear it;
/// `delay_after_outcome(Sent|Idle|Skipped)` does.
#[tokio::test]
async fn failures_back_off_until_a_non_failed_outcome_resets() {
    let poll = Duration::from_millis(50);

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    mock_ok(&server).await;

    let mut h = harness(&server, test_config()).await;
    h.sender.tick().await;
    h.collector.set_window(1, 20);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    let first = h
        .sender
        .current_backoff()
        .expect("failure schedules backoff");
    assert!(
        first >= Duration::from_secs(1) && first < Duration::from_secs(2),
        "first backoff is jittered around the initial delay, got {first:?}"
    );

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    let second = h
        .sender
        .current_backoff()
        .expect("failure schedules backoff");
    assert!(
        second >= Duration::from_secs(2) && second < Duration::from_secs(4),
        "second backoff is jittered around 2s, got {second:?}"
    );

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.sender.current_backoff(),
        Some(second),
        "tick() does not clear the delay; run() resets it on a Sent outcome"
    );
    assert_eq!(
        h.sender.delay_after_outcome_for_test(TickOutcome::Sent),
        poll,
        "Sent must return the configured db_poll_interval"
    );
    assert_eq!(
        h.sender.current_backoff(),
        None,
        "Sent must clear backoff so the sender is not pinned at backoff_max"
    );

    // Fresh harness with perpetual 5xx so Idle/Skipped reset can be checked
    // without fighting an already-mounted mock_ok.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let mut h = harness(&server, test_config()).await;
    h.sender.tick().await;
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert!(h.sender.current_backoff().is_some());
    assert_eq!(
        h.sender.delay_after_outcome_for_test(TickOutcome::Idle),
        poll
    );
    assert_eq!(h.sender.current_backoff(), None);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_eq!(
        h.sender.delay_after_outcome_for_test(TickOutcome::Skipped),
        poll
    );
    assert_eq!(h.sender.current_backoff(), None);
}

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

/// Short pause-delay knobs; with `api_poll_interval == 0` ValSet re-check falls
/// back to `backoff_max` (same 50 ms).
fn pause_test_config() -> TelemetryConfig {
    let mut config = test_config();
    config.backoff_initial = Duration::from_millis(50);
    config.backoff_max = Duration::from_millis(50);
    config.api_poll_interval = Duration::ZERO;
    config
}

/// Past `backoff_max` after a successful probe (`pause_test_config` cadence).
fn await_valset_recheck() -> impl std::future::Future<Output = ()> {
    tokio::time::sleep(Duration::from_millis(100))
}

#[tokio::test]
async fn leaving_the_valset_pauses_without_posting() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, pause_test_config()).await;

    h.sender.tick().await; // init + successful membership probe
    await_valset_recheck().await;
    h.collector.set_window(1, 6);
    *h.collector.in_valset.lock().unwrap() = false;

    assert_eq!(h.sender.tick().await, TickOutcome::Paused);
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "paused sender must not POST"
    );
    let delay = h.sender.delay_after_outcome_for_test(TickOutcome::Paused);
    assert!(
        delay >= Duration::from_millis(50) && delay < Duration::from_millis(100),
        "pause re-check uses jittered backoff_max, got {delay:?}"
    );
}

#[tokio::test]
async fn rejoining_the_valset_discards_paused_backlog_and_resumes_from_current_height() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, pause_test_config()).await;

    h.sender.tick().await; // init at 5
    await_valset_recheck().await;
    *h.collector.in_valset.lock().unwrap() = false;
    assert_eq!(h.sender.tick().await, TickOutcome::Paused);

    // Heights 6..=10 arrived while paused — must be discarded on resume.
    *h.collector.in_valset.lock().unwrap() = true;
    h.collector.set_window(1, 10);
    assert_eq!(h.sender.tick().await, TickOutcome::Idle);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(10)),
        "ADR-0008: resume jumps the cursor to the rejoin height; no backlog drain"
    );
    assert_eq!(
        h.metrics.telemetry().get_gap_skipped_heights_count(),
        5,
        "discarded paused-window heights 6..=10 must increment the gap loss signal"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "paused-window heights must not be POSTed after rejoin"
    );

    h.collector.set_window(1, 11);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(11)),
        "delivery continues from the first height after rejoin"
    );
}

#[tokio::test]
async fn forbidden_response_enters_pause_and_discards_sealed_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Paused);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(5)),
        "403 must not advance the cursor"
    );
    assert_eq!(
        h.metrics
            .telemetry()
            .get_bundles_failed_count(TelemetryFailureStage::Status),
        1,
        "403 pause must increment the Status failure metric"
    );

    h.collector.set_window(1, 7);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(7)),
        "403 pause must not discard backlog; delivery advances the cursor"
    );
}

#[tokio::test]
async fn valset_membership_probe_error_fails_open_and_still_delivers() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, pause_test_config()).await;

    h.sender.tick().await; // init; membership probe succeeds (in-set)
    h.collector.set_window(1, 6);
    // Force a re-check this tick, then make it fail.
    await_valset_recheck().await;
    *h.collector.valset_check_error.lock().unwrap() = true;
    *h.collector.in_valset.lock().unwrap() = false;

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(6)),
        "unreadable membership must not block DB delivery while not paused"
    );
}

#[tokio::test]
async fn valset_probe_error_suppresses_recheck_until_interval() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    // Long API interval owns ValSet cadence (not backoff_max).
    config.api_poll_interval = Duration::from_secs(60);
    config.backoff_max = Duration::from_millis(50);
    let mut h = harness(&server, config).await;

    // The only probe in this test is the failing one, so nothing else can stamp
    // the cadence — a missing Err-arm stamp would re-probe on the next tick.
    *h.collector.valset_check_error.lock().unwrap() = true;
    h.sender.tick().await; // init cursor at 5; membership probe returns Err
    h.collector.set_window(1, 6);

    *h.collector.valset_check_error.lock().unwrap() = false;
    *h.collector.in_valset.lock().unwrap() = false;
    assert_eq!(
        h.sender.tick().await,
        TickOutcome::Sent,
        "failed probe must stamp last_check, so departure is not observed until api_poll_interval elapses"
    );
}

#[tokio::test]
async fn failure_after_pause_falls_back_to_db_poll_interval() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = pause_test_config();
    config.db_poll_interval = Duration::from_millis(50);
    let db_poll = config.db_poll_interval;
    let mut h = harness(&server, config).await;

    let pause_delay = h.sender.delay_after_outcome_for_test(TickOutcome::Paused);
    assert!(
        pause_delay >= Duration::from_millis(50) && pause_delay < Duration::from_millis(100),
        "pause uses jittered backoff_max, got {pause_delay:?}"
    );
    assert_eq!(
        h.sender.delay_after_outcome_for_test(TickOutcome::Failed),
        db_poll,
        "after pause, Failed must not inherit ~backoff_max via current()"
    );
}

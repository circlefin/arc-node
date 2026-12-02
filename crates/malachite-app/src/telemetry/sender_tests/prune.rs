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

use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn pruned_heights_are_skipped_with_the_cursor_jumping_forward() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await; // initialize at height 5
    h.collector.set_window(50, 52);

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);

    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(52)),
        "the sender catches up instead of wedging below the retained window"
    );

    let requests = server.received_requests().await.unwrap();
    let heights: Vec<u64> = decode_body(&requests[0])
        .bundle
        .records
        .iter()
        .map(|r| r.height)
        .collect();
    assert_eq!(
        heights,
        vec![50, 51, 52],
        "sending resumes at the earliest retained height"
    );

    assert_eq!(h.metrics.telemetry().get_gap_skipped_heights_count(), 44);
}

/// The skip must be durable even when the send that followed it failed,
/// otherwise the sender re-reports the same gap on every tick.

#[tokio::test]
async fn the_skip_is_persisted_even_when_the_send_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await; // initialize at height 5
    h.collector.set_window(50, 52);

    assert_eq!(h.sender.tick().await, TickOutcome::Failed);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(49)),
        "the skip is committed; only the unsent range is replayed"
    );
}

#[tokio::test]
async fn an_unreadable_span_counts_every_skipped_height() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await; // initialize at height 5
                           // Head is past `through` so cursor==9 cannot be mistaken for "jump to head".
    h.collector.set_window(1, 12);
    *h.collector.unreadable_through.lock().unwrap() = Some(Height::new(9));

    assert_eq!(h.sender.tick().await, TickOutcome::Skipped);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(9)),
        "cursor advances to through (9), not the window head (12)"
    );
    assert_eq!(
        h.metrics.telemetry().get_gap_skipped_heights_count(),
        4,
        "heights 6..=9 are four skipped heights from a cursor at 5"
    );
}

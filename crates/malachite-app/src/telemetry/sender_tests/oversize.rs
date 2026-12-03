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

use wiremock::MockServer;

#[tokio::test]
async fn oversize_multi_height_window_shrinks_until_a_single_height_is_dropped() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.max_bundle_bytes = 100;
    let mut h = harness(&server, config).await;
    *h.collector.commit_padding_bytes.lock().unwrap() = 4_000;

    h.sender.tick().await; // init at 5
    let signs_after_init = h.sender.signer().sign_call_count();
    h.collector.set_window(1, 8);

    assert_eq!(h.sender.tick().await, TickOutcome::Skipped);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(6)),
        "shrinks 6..=8 down to height 6, then drops that oversize height"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "oversize heights must not be POSTed"
    );
    assert_eq!(h.metrics.telemetry().get_oversize_height_skipped_count(), 1);
    assert_eq!(
        h.metrics.telemetry().get_gap_skipped_heights_count(),
        1,
        "ADR-0008: oversize drop must also increment the gap loss signal"
    );
    assert_eq!(
        h.sender.signer().sign_call_count(),
        signs_after_init,
        "oversize fit probes must not call the consensus signer"
    );
}

#[tokio::test]
async fn oversize_single_height_is_dropped_and_cursor_advances() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.max_bundle_bytes = 200;
    let mut h = harness(&server, config).await;
    *h.collector.commit_padding_bytes.lock().unwrap() = 4_000;

    h.sender.tick().await; // init at 5
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Skipped);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(6)),
        "ADR-0008: oversize single height must not stall the cursor"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "oversize height must not be POSTed"
    );
    assert_eq!(h.metrics.telemetry().get_oversize_height_skipped_count(), 1);
    assert_eq!(
        h.metrics.telemetry().get_gap_skipped_heights_count(),
        1,
        "ADR-0008: oversize drop must also increment the gap loss signal"
    );
}

#[tokio::test]
async fn oversize_api_is_deferred_before_db_is_dropped() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.api_poll_interval = ALWAYS_DUE;
    config.max_bundle_bytes = 500;
    let mut h = harness(&server, config).await;
    *h.collector.api_record_padding_bytes.lock().unwrap() = 4_000;

    h.sender.tick().await; // init at 5
    h.collector.set_window(1, 6);

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(6)),
        "ADR-0008: defer API records before dropping DB heights"
    );
    assert_eq!(
        h.metrics.telemetry().get_oversize_height_skipped_count(),
        0,
        "DB heights must not be dropped when API records alone caused oversize"
    );
    assert_eq!(
        h.metrics
            .telemetry()
            .get_oversize_api_records_deferred_count(),
        4,
        "all four API records must be counted when deferred"
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = decode_body(&requests[0]);
    assert!(
        !body.bundle.records.iter().any(|r| matches!(
            r.category,
            RecordCategory::ConsensusState
                | RecordCategory::NetworkState
                | RecordCategory::Status
                | RecordCategory::Metrics
        )),
        "oversized API records must not be POSTed when deferred"
    );
}

#[tokio::test]
async fn oversize_api_config_only_branch_defers_without_posting() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.api_poll_interval = ALWAYS_DUE;
    config.max_bundle_bytes = 500;
    let mut h = harness(&server, config).await;
    *h.collector.api_record_padding_bytes.lock().unwrap() = 4_000;

    h.sender.tick().await; // init at 5 — caught up, no DB records next
    assert_eq!(h.sender.tick().await, TickOutcome::Idle);
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "oversize API/config-only tick must not POST"
    );
    assert_eq!(
        h.metrics
            .telemetry()
            .get_oversize_api_records_deferred_count(),
        4,
        "API/config-only oversize must count the four API categories"
    );
}

#[tokio::test]
async fn oversize_config_alone_counts_once_then_is_abandoned() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.api_poll_interval = Duration::ZERO;
    config.max_bundle_bytes = 1;
    let mut h = harness_with_window(&server, config, 1, 5, Some(test_config_snapshot())).await;

    h.sender.tick().await; // init
    assert_eq!(h.sender.tick().await, TickOutcome::Idle);
    assert_eq!(
        h.metrics.telemetry().get_oversize_config_abandoned_count(),
        1,
        "never-fitting config is the permanent-loss signal, not a deferral"
    );
    assert_eq!(
        h.metrics
            .telemetry()
            .get_oversize_api_records_deferred_count(),
        0,
        "abandoned config-alone must not increment the API-deferral counter"
    );
    // Second attempt must not hot-loop the counter.
    assert_eq!(h.sender.tick().await, TickOutcome::Idle);
    assert_eq!(
        h.metrics.telemetry().get_oversize_config_abandoned_count(),
        1,
        "abandoned config must not re-increment every tick"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "never-fitting config must not POST"
    );
}

#[tokio::test]
async fn config_survives_api_caused_oversize_and_is_posted_later() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    // Due on the first collection, then stamped on defer so the retry tick is
    // config-only (API padding must not ride again).
    config.api_poll_interval = Duration::from_secs(60);
    // Cap must admit config + a small DB commit, but reject padded API records.
    config.max_bundle_bytes = 8_000;
    let mut h = harness_with_window(&server, config, 1, 5, Some(test_config_snapshot())).await;
    // Seeded incompressible pad: four API categories must exceed `max_bundle_bytes` after zstd.
    *h.collector.api_record_padding_bytes.lock().unwrap() = 50_000;

    h.sender.tick().await; // init at 5 — caught up, no DB on the next tick

    // API/config-only: API + config share an oversize body. Defer clears the
    // candidate but must keep `config_snapshot` because API was also present.
    assert_eq!(h.sender.tick().await, TickOutcome::Idle);
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "oversize API+config must not POST"
    );

    // API is no longer due, so config is probed alone (with DB) and now fits.
    h.collector.set_window(1, 6);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);

    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().any(|r| {
            decode_body(r)
                .bundle
                .records
                .iter()
                .any(|rec| matches!(rec.category, RecordCategory::Config))
        }),
        "ADR-0008: config must be retried until ingest accepts it, not dropped because API records caused the oversize"
    );
}

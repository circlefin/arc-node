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

use wiremock::MockServer;

use crate::telemetry::bundle::RecordCategory;

#[tokio::test]
async fn first_tick_initializes_the_cursor_at_the_head_without_sending() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    assert_eq!(h.sender.tick().await, TickOutcome::Idle);

    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(5)),
        "the cursor anchors at the current head, so history is not backfilled"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "the initializing tick sends nothing"
    );
}

#[tokio::test]
async fn nothing_is_sent_before_the_node_decides_a_height() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;
    *h.collector.window.lock().unwrap() = None;

    assert_eq!(h.sender.tick().await, TickOutcome::Idle);
    assert_eq!(h.store.get_telemetry_cursor().await.unwrap(), None);
}

#[tokio::test]
async fn new_heights_are_sent_and_advance_the_cursor() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await; // initialize at height 5
    h.collector.set_window(1, 8);

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);

    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(8))
    );

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);

    let signed = decode_body(&requests[0]);
    assert_eq!(signed.bundle.height, 8, "the bundle anchors at the head");
    assert_eq!(signed.bundle.chain_id, 1337);
    assert_eq!(signed.bundle.schema_version, TELEMETRY_SCHEMA_VERSION);
    assert!(
        signed.bundle.signed_at_unix > 0,
        "bundle must carry signed_at_unix at send time"
    );
    let bundle_json = serde_json::to_string(&signed.bundle).unwrap();
    assert!(
        !bundle_json.contains("\"node_id\""),
        "V1 must not ship node_id: {bundle_json}"
    );
    assert!(
        bundle_json.contains("\"signed_at_unix\""),
        "bundle wire JSON must include signed_at_unix: {bundle_json}"
    );
    assert!(
        bundle_json.contains("\"payload\""),
        "records must use ADR payload field name: {bundle_json}"
    );
    assert!(
        !bundle_json.contains("\"record\":"),
        "records must not use legacy record field name: {bundle_json}"
    );

    let commit_heights: Vec<u64> = signed
        .bundle
        .records
        .iter()
        .filter(|r| r.category == RecordCategory::Commit)
        .map(|r| r.height)
        .collect();
    assert_eq!(
        commit_heights,
        vec![6, 7, 8],
        "only heights after the cursor are sent"
    );

    assert_eq!(h.metrics.telemetry().get_bundles_sent_count(), 1);
}

/// End-to-end: a real bundle, signed on its way out, recovered from the wire
/// and verified against the node's key.
#[tokio::test]
async fn the_bundle_signature_verifies_against_the_node_key() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await;
    h.collector.set_window(1, 6);
    assert_eq!(h.sender.tick().await, TickOutcome::Sent);

    let requests = server.received_requests().await.unwrap();
    let decoded = decode_body(&requests[0]);

    let signature = decoded
        .signed
        .decode_signature()
        .expect("signature decodes");
    let digest = decoded.bundle.digest().unwrap();

    assert!(
        h.sender
            .signer()
            .verify(&digest, &signature, &h.public_key)
            .await
            .unwrap(),
        "the ingest service must be able to verify the bundle it received"
    );
}

#[tokio::test]
async fn nothing_new_means_nothing_sent() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut h = harness(&server, test_config()).await;

    h.sender.tick().await; // initialize at height 5
    assert_eq!(
        h.sender.tick().await,
        TickOutcome::Idle,
        "the head has not moved"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_bundle_covers_at_most_max_heights_per_bundle() {
    let server = MockServer::start().await;
    mock_ok(&server).await;
    let mut config = test_config();
    config.max_heights_per_bundle = 3;
    let mut h = harness(&server, config).await;

    h.sender.tick().await; // initialize at height 5
    h.collector.set_window(1, 100);

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(8)),
        "the cursor advances by at most the batch size"
    );

    assert_eq!(h.sender.tick().await, TickOutcome::Sent);
    assert_eq!(
        h.store.get_telemetry_cursor().await.unwrap(),
        Some(Height::new(11)),
        "the next tick continues where the last one stopped"
    );
}

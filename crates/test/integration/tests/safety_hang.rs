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

//! A safety hang must halt the node, not crash it: a crash makes the supervisor
//! restart a node the engine has refused to run.

use std::time::Duration;

use arc_node_consensus::utils::HaltAndWait;
use arc_test_framework::events::ArcEvent;
use arc_test_framework::node::TestNodeConfig;
use arc_test_framework::params::TestParams;
use arc_test_framework::{NodeHandle, NodeId, NodeRunner};
use arc_test_integration::ArcNodeRunner;

/// The `LOCAL_DEV` genesis registers exactly five validators (see `basic.rs`),
/// so all five must run for consensus to make progress.
const VALIDATORS: usize = 5;

#[tokio::test]
async fn safety_hang_halts_the_node() {
    let nodes: Vec<_> = (0..VALIDATORS)
        .map(|id| TestNodeConfig {
            id: NodeId::new(id),
            voting_power: 1,
        })
        .collect();

    // Same scheme as the framework: derived from the process id, one process per test.
    let test_id = std::process::id() as usize % 65536;
    let runner = ArcNodeRunner::new(test_id, &nodes, TestParams::default());

    let mut handles = Vec::new();
    for node in &nodes {
        handles.push(runner.spawn(node.id).await.expect("spawn node"));
    }

    // Inject only once consensus is running, not while startup is still in flight.
    let mut events = handles[0].subscribe();
    tokio::time::timeout(Duration::from_secs(60), async {
        while !matches!(events.recv().await, Ok(ArcEvent::ConsensusDecided { .. })) {}
    })
    .await
    .expect("node should decide a block before the failure is injected");

    let outcome = handles[0]
        .inject_safety_failure("simulated safety failure")
        .await
        .expect("application task should finish after a safety failure");

    let err = outcome.expect_err("a safety hang must not be a clean exit");
    let halt = err
        .downcast_ref::<HaltAndWait>()
        .unwrap_or_else(|| panic!("expected HaltAndWait, got: {err:#}"));
    assert!(halt.reason.contains("simulated safety failure"));
}

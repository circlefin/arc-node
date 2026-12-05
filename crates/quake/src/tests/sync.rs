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

//! Sync speed test: measures how fast a non-validator catches up.
//!
//! ```text
//! # Using defaults:
//! ./quake test sync:speed
//!
//! # With custom parameters:
//! ./quake test sync:speed \
//!   --set node=full-p2p \        # node to measure (default: full-p2p)
//!   --set reference=validator1 \  # reference node (default: validator1)
//!   --set min_bps=7 \            # minimum avg blocks/s to pass (default: 7)
//!   --set timeout_s=180 \        # max measurement duration; 0 = wait until caught up (default: 180)
//!   --set downtime_s=120         # seconds to keep node down before measuring, if not already down (default: 120)
//! ```
//!
//! Catch-up stability test:
//!
//! ```text
//! # Using a node from the standard localdev manifest:
//! ./quake test sync:catch_up --set node=full1
//!
//! The node must be in the manifest; the default exists only in examples.
//!
//! # With custom parameters:
//! ./quake test sync:catch_up \
//!   --set node=full1 \
//!   --set reference=validator1 \
//!   --set downtime_s=120 \
//!   --set min_gap=32 \
//!   --set max_block_delta=3 \
//!   --set stability_s=30 \
//!   --set timeout_s=300
//! ```

use std::time::Duration;

use color_eyre::eyre::ensure;
use tracing::info;

use super::{quake_test, RpcClientFactory, TestParams, TestResult};
use crate::testnet::Testnet;

const DEFAULT_MIN_BPS: f64 = 7.0;
const DEFAULT_TIMEOUT_SECS: u64 = 180;
const DEFAULT_DOWNTIME_SECS: u64 = 120;
const DEFAULT_CATCH_UP_TIMEOUT_SECS: u64 = 300;
const DEFAULT_MIN_GAP: u64 = 32;
const DEFAULT_MAX_BLOCK_DELTA: u64 = 3;
const DEFAULT_STABILITY_SECS: u64 = 30;
const CONVERGENCE_TIMEOUT_SECS: u64 = 60;
const STABILITY_SAMPLE_INTERVAL_SECS: u64 = 2;

#[quake_test(group = "sync", name = "speed")]
fn speed_test<'a>(
    testnet: &'a Testnet,
    _factory: &'a RpcClientFactory,
    params: &'a TestParams,
) -> TestResult<'a> {
    Box::pin(async move {
        let node = params.get_or("node", "full-p2p");
        let reference = params.get_or("reference", "validator1");
        let min_bps: f64 = params
            .get_or("min_bps", &DEFAULT_MIN_BPS.to_string())
            .parse()
            .unwrap_or(DEFAULT_MIN_BPS);
        let timeout_s: u64 = params
            .get_or("timeout_s", &DEFAULT_TIMEOUT_SECS.to_string())
            .parse()
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        let downtime_s: u64 = params
            .get_or("downtime_s", &DEFAULT_DOWNTIME_SECS.to_string())
            .parse()
            .unwrap_or(DEFAULT_DOWNTIME_SECS);

        let node_url = match testnet.nodes_metadata.execution_http_url(&node) {
            Some(url) => url,
            None => {
                info!("Skipping: node '{node}' not in manifest");
                return Ok(());
            }
        };
        let ref_url = match testnet.nodes_metadata.execution_http_url(&reference) {
            Some(url) => url,
            None => {
                info!("Skipping: reference node '{reference}' not in manifest");
                return Ok(());
            }
        };

        info!("Measuring sync speed: {node} -> {reference} (min {min_bps:.1} blk/s, timeout {timeout_s}s)");

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;

        // If the node is already running, stop it, let validators advance for `downtime_s`,
        // then restart so the node has a gap to catchup and measure.
        if arc_checks::poll_height(&http, &node_url).await.is_some() {
            info!("{node} is already up — stopping it for {downtime_s}s to build a gap");
            testnet.stop(vec![node.clone()]).await?;
            info!("Waiting {downtime_s}s for the network to advance...");
            tokio::time::sleep(Duration::from_secs(downtime_s)).await;
            info!("Starting {node}");
            testnet.start(vec![node.clone()], false).await?;
        }

        let config = arc_checks::SyncSpeedConfig {
            node_name: node.clone(),
            node_url,
            reference_name: reference.clone(),
            reference_url: ref_url,
            max_duration: if timeout_s == 0 {
                Duration::MAX
            } else {
                Duration::from_secs(timeout_s)
            },
        };

        let result = arc_checks::collect_sync_speed(config).await?;

        info!("{result}");

        let report = arc_checks::check_sync_speed(&result, min_bps);
        for check in &report.checks {
            info!(
                "  {} {}",
                if check.passed { "pass" } else { "FAIL" },
                check.message
            );
        }
        ensure!(
            report.passed(),
            "Sync speed check failed for {node} (avg {:.1} blk/s < {min_bps:.1} required)",
            result.avg_bps,
        );

        info!("[DONE] sync:speed passed");
        Ok(())
    })
}

#[quake_test(group = "sync", name = "catch_up")]
fn catch_up_test<'a>(
    testnet: &'a Testnet,
    _factory: &'a RpcClientFactory,
    params: &'a TestParams,
) -> TestResult<'a> {
    Box::pin(async move {
        let node = params.get_or("node", "full-p2p");
        let reference = params.get_or("reference", "validator1");
        let downtime_s: u64 = params
            .get_or("downtime_s", &DEFAULT_DOWNTIME_SECS.to_string())
            .parse()
            .unwrap_or(DEFAULT_DOWNTIME_SECS);
        let min_gap: u64 = params
            .get_or("min_gap", &DEFAULT_MIN_GAP.to_string())
            .parse()
            .unwrap_or(DEFAULT_MIN_GAP);
        let max_block_delta: u64 = params
            .get_or("max_block_delta", &DEFAULT_MAX_BLOCK_DELTA.to_string())
            .parse()
            .unwrap_or(DEFAULT_MAX_BLOCK_DELTA);
        let stability_s: u64 = params
            .get_or("stability_s", &DEFAULT_STABILITY_SECS.to_string())
            .parse()
            .unwrap_or(DEFAULT_STABILITY_SECS);
        let timeout_s: u64 = params
            .get_or("timeout_s", &DEFAULT_CATCH_UP_TIMEOUT_SECS.to_string())
            .parse()
            .unwrap_or(DEFAULT_CATCH_UP_TIMEOUT_SECS);

        let node_url = match testnet.nodes_metadata.execution_http_url(&node) {
            Some(url) => url,
            None => {
                info!("Skipping: node '{node}' not in manifest");
                return Ok(());
            }
        };
        let ref_url = match testnet.nodes_metadata.execution_http_url(&reference) {
            Some(url) => url,
            None => {
                info!("Skipping: reference node '{reference}' not in manifest");
                return Ok(());
            }
        };

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;

        let node_start_height = arc_checks::poll_height(&http, &node_url).await;
        let Some(node_start_height) = node_start_height else {
            info!(
                "Skipping: node '{node}' is not running; a running node is \
                 required to build a controlled gap"
            );
            return Ok(());
        };

        info!("Stopping {node} at block {node_start_height} for {downtime_s}s");
        testnet.stop(vec![node.clone()]).await?;
        tokio::time::sleep(Duration::from_secs(downtime_s)).await;

        // Poll the reference height while the node is down, then restart
        // before validating so early returns do not leave it stopped.
        let reference_height = arc_checks::poll_height(&http, &ref_url).await;

        info!("Starting {node} to catch up");
        testnet.start(vec![node.clone()], false).await?;

        let reference_height = reference_height.ok_or_else(|| {
            color_eyre::eyre::eyre!("Failed to get reference node '{reference}' height")
        })?;
        let induced_gap = reference_height.saturating_sub(node_start_height);
        ensure!(
            induced_gap > min_gap,
            "Network did not advance enough to test catch-up: reference \
             {reference} is at {reference_height}, {node} stopped at \
             {node_start_height}, gap {induced_gap} must exceed {min_gap}"
        );

        info!("Built a {induced_gap}-block gap; {node} is catching up");

        let max_duration = if timeout_s == 0 {
            Duration::MAX
        } else {
            Duration::from_secs(timeout_s)
        };
        let config = arc_checks::SyncSpeedConfig {
            node_name: node.clone(),
            node_url: node_url.clone(),
            reference_name: reference.clone(),
            reference_url: ref_url.clone(),
            max_duration,
        };
        let result = arc_checks::collect_sync_speed(config).await?;

        info!("{result}");
        ensure!(
            result.caught_up,
            "{node} did not reach fixed target {} within the catch-up window; \
             final height was {}",
            result.target_height,
            result.final_height
        );

        let convergence_deadline =
            tokio::time::Instant::now() + Duration::from_secs(CONVERGENCE_TIMEOUT_SECS);
        let (node_height, reference_height) = loop {
            let node_height = arc_checks::poll_height(&http, &node_url).await;
            let reference_height = arc_checks::poll_height(&http, &ref_url).await;

            let heights = (node_height, reference_height);
            if let (Some(node_height), Some(reference_height)) = heights {
                if arc_checks::within_delta(node_height, reference_height, max_block_delta) {
                    break (node_height, reference_height);
                }
                info!(
                    "Waiting for live-tip convergence: {node}={node_height}, \
                     {reference}={reference_height}"
                );
            } else {
                info!("Waiting for node and reference RPCs to respond");
            }

            ensure!(
                tokio::time::Instant::now() < convergence_deadline,
                "{node} did not converge within {CONVERGENCE_TIMEOUT_SECS}s"
            );
            let interval = Duration::from_secs(STABILITY_SAMPLE_INTERVAL_SECS);
            tokio::time::sleep(interval).await;
        };
        info!(
            "Reached live tip: {node}={node_height}, \
             {reference}={reference_height}"
        );

        info!("Checking catch-up stability for {stability_s}s");
        let stability_deadline = tokio::time::Instant::now() + Duration::from_secs(stability_s);
        loop {
            let node_height = arc_checks::poll_height(&http, &node_url)
                .await
                .ok_or_else(|| {
                    color_eyre::eyre::eyre!(
                        "Failed to get node '{node}' height during stability \
                         window"
                    )
                })?;
            let reference_height =
                arc_checks::poll_height(&http, &ref_url)
                    .await
                    .ok_or_else(|| {
                        color_eyre::eyre::eyre!(
                            "Failed to get reference node '{reference}' height \
                         during stability window"
                        )
                    })?;
            ensure!(
                arc_checks::within_delta(node_height, reference_height, max_block_delta,),
                "Catch-up stability failed: {node}={node_height}, \
                 {reference}={reference_height}, maximum delta is \
                 {max_block_delta}"
            );

            let now = tokio::time::Instant::now();
            if now >= stability_deadline {
                break;
            }
            let remaining = stability_deadline.duration_since(now);
            let interval = Duration::from_secs(STABILITY_SAMPLE_INTERVAL_SECS);
            tokio::time::sleep(interval.min(remaining)).await;
        }

        info!("[DONE] sync:catch_up passed");
        Ok(())
    })
}

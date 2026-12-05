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

//! Restart behaviour once the execution layer has expired genesis.
//!
//! Nothing but startup asks the EL for block 0, so the failure surfaces on the
//! next restart rather than when the jar is deleted. That is why this test
//! restarts the node first and checks for the error second.
//!
//! Requires a manifest that shrinks the Transactions static files far enough for
//! body history to expire during the run: `scenarios/examples/pruned-genesis.toml`.
//!
//! ```text
//! quake test prune:genesis_expiry
//! quake test prune:genesis_expiry --set node=follower reference=validator1
//! ```

use std::time::Duration;

use color_eyre::eyre::{bail, Result, WrapErr};
use serde_json::json;
use tracing::info;
use url::Url;

use super::{quake_test, RpcClientFactory, TestParams, TestResult};
use crate::testnet::Testnet;

/// Tip the chain must pass before the genesis Transactions jar is deleted.
///
/// The pruner deletes every jar whose last block is at or below
/// `tip - bodies.distance`. With 100-block jars and `bodies.distance = 100` the
/// `0..99` jar goes at tip 199; the rest is margin for the 5-block pruner
/// interval.
const EXPIRY_HEIGHT: u64 = 220;

/// Budget for the chain to reach [`EXPIRY_HEIGHT`] (~110s at 0.5s blocks).
const HEIGHT_TIMEOUT: Duration = Duration::from_secs(600);

/// Budget for the restarted EL to start answering RPC again.
const EL_READY_TIMEOUT: Duration = Duration::from_secs(120);

/// Budget for the node to come back and rejoin the tip after the restart. The
/// CL gives up on chain-identity resolution after 30s, so this is generous
/// enough to distinguish a real failure from a slow start.
const RESTART_TIMEOUT: Duration = Duration::from_secs(180);

const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// JSON-RPC code reth returns for a block below the prune horizon. Named after
/// EIP-4444 rather than defined by it.
const PRUNED_HISTORY_CODE: i64 = 4444;

/// Default-excluded: needs the static-file jar sizes from `pruned-genesis.toml`.
/// A manifest without the node it targets skips silently, which would read as
/// coverage it is not providing; one with the node but not the jar sizes fails on
/// the unexpired history after minutes of waiting.
#[quake_test(group = "prune", name = "genesis_expiry", default_exclude = true)]
fn genesis_expiry_test<'a>(
    testnet: &'a Testnet,
    factory: &'a RpcClientFactory,
    params: &'a TestParams,
) -> TestResult<'a> {
    Box::pin(async move {
        let node = params.get_or("node", "follower");
        let reference = params.get_or("reference", "validator1");

        let (Some(node_url), Some(reference_url)) = (
            testnet.nodes_metadata.execution_http_url(&node),
            testnet.nodes_metadata.execution_http_url(&reference),
        ) else {
            info!("Skipping: {node} or {reference} not in manifest");
            return Ok(());
        };

        info!("Waiting for {node} to reach height {EXPIRY_HEIGHT}");
        testnet
            .wait(EXPIRY_HEIGHT, std::slice::from_ref(&node), HEIGHT_TIMEOUT)
            .await
            .wrap_err_with(|| format!("{node} did not reach height {EXPIRY_HEIGHT}"))?;

        info!("Restarting {node}");
        testnet.stop(vec![node.clone()]).await?;
        testnet.start(vec![node.clone()], false).await?;

        confirm_genesis_expired(factory, &node, &node_url).await?;

        let tip = factory
            .create(reference_url)
            .get_latest_block_number_with_retries(3)
            .await
            .wrap_err_with(|| format!("Failed to read the tip from {reference}"))?;

        info!("Waiting for {node} to rejoin the chain at block {tip}");
        testnet
            .wait(tip, std::slice::from_ref(&node), RESTART_TIMEOUT)
            .await
            .wrap_err_with(|| {
                format!(
                    "{node} did not rejoin the chain after restarting against an EL that had \
                     expired genesis — check its CL log for a failure to resolve chain identity"
                )
            })?;

        info!("[DONE] prune:genesis_expiry passed");
        Ok(())
    })
}

/// Wait for the restarted EL to answer, and require that it has stopped serving
/// block 0. Without this the test would pass on a node that never expired
/// anything.
async fn confirm_genesis_expired(factory: &RpcClientFactory, node: &str, url: &Url) -> Result<()> {
    let client = factory.create(url.clone());
    let deadline = tokio::time::Instant::now() + EL_READY_TIMEOUT;

    loop {
        // Read the JSON-RPC error code rather than the rendered message, so an
        // unrelated failure cannot be mistaken for expired history.
        let response = client
            .send_raw("eth_getBlockByNumber", &json!(["0x0", false]), 0)
            .await;

        match response {
            Ok(body) => match &body.error {
                Some(err) if err.code == PRUNED_HISTORY_CODE => {
                    info!(
                        "{node} has expired genesis: eth_getBlockByNumber(0) -> {}",
                        err.message
                    );
                    return Ok(());
                }
                Some(err) if tokio::time::Instant::now() >= deadline => {
                    bail!("{node} failed block 0 with an unexpected error: {err:?}")
                }
                Some(_) => tokio::time::sleep(POLL_INTERVAL).await,
                None if body.result.is_null() => {
                    bail!("{node} reports no block 0 at all rather than expired history")
                }
                None => bail!(
                    "{node} still serves block 0 at height {EXPIRY_HEIGHT}; history never expired"
                ),
            },
            // The EL is still coming up after the restart.
            Err(err) if tokio::time::Instant::now() >= deadline => bail!(
                "{node} did not serve RPC within {EL_READY_TIMEOUT:?} of the restart: {err:#}"
            ),
            Err(_) => tokio::time::sleep(POLL_INTERVAL).await,
        }
    }
}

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

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use color_eyre::eyre::{bail, eyre, Context, Result};
use tracing::{debug, info};
use url::Url;

use super::{
    in_parallel, quake_test, CheckResult, RpcClientFactory, TestOutcome, TestParams, TestResult,
};
use crate::testnet::Testnet;

/// Test that all nodes have at least one peer
/// DISABLED: Known issue with EL peer connectivity in quake
#[quake_test(group = "net", name = "el_peer_counts", disabled = true)]
fn el_peer_counts_test<'a>(
    testnet: &'a Testnet,
    factory: &'a RpcClientFactory,
    _params: &'a TestParams,
) -> TestResult<'a> {
    Box::pin(async move {
        debug!("Testing peer counts...");

        let node_urls = testnet.nodes_metadata.all_execution_urls();
        let results = in_parallel(&node_urls, factory, |client| async move {
            client.get_peers().await
        })
        .await;

        let mut outcome = TestOutcome::new();

        for (name, url, result) in results {
            match result {
                Ok(peers) => {
                    let peer_count = peers.len();
                    if peer_count > 0 {
                        outcome.add_check(CheckResult::success(
                            name,
                            format!("{} ({} peers)", url, peer_count),
                        ));
                    } else {
                        outcome.add_check(CheckResult::failure(
                            name,
                            format!("{} - No peers connected", url),
                        ));
                    }
                }
                Err(e) => {
                    outcome.add_check(CheckResult::failure(
                        name,
                        format!("{} - Error: {}", url, e),
                    ));
                }
            }
        }

        outcome
            .auto_summary("All nodes have peers", "{} node(s) have no peers")
            .into_result()
    })
}

/// Test that persistent peers defined in the manifest are actually connected
#[quake_test(group = "net", name = "cl_persistent_peers")]
fn cl_persistent_peers_test<'a>(
    testnet: &'a Testnet,
    factory: &'a RpcClientFactory,
    _params: &'a TestParams,
) -> TestResult<'a> {
    Box::pin(async move {
        debug!("Testing persistent peer connections...");

        // Persistent peers can take several seconds to (re)dial each other after
        // startup — especially a validator that starts late (h100 manifests) and
        // must rejoin the mesh — so poll until every declared connection is up
        // rather than failing on a single snapshot.
        let deadline = tokio::time::Instant::now() + PERSISTENT_PEERS_TIMEOUT;
        let mut outcome = evaluate_persistent_peers(testnet, factory).await;
        while !outcome.is_success() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(PERSISTENT_PEERS_POLL_INTERVAL).await;
            debug!("Persistent peers not yet fully connected, retrying...");
            outcome = evaluate_persistent_peers(testnet, factory).await;
        }

        if outcome.checks.is_empty() {
            println!("⚠ No nodes with persistent peers defined in manifest");
            return Ok(());
        }

        outcome
            .auto_summary(
                "All persistent peer connections verified",
                "{} node(s) have disconnected persistent peers",
            )
            .into_result()
    })
}

/// Maximum time to wait for all configured persistent-peer connections to
/// establish before failing the check.
const PERSISTENT_PEERS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Delay between persistent-peer connectivity polls.
const PERSISTENT_PEERS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Take one snapshot of persistent-peer connectivity: for every node that
/// declares persistent peers, verify each declared peer is currently connected
/// (present in the node's `admin_peers` list).
async fn evaluate_persistent_peers(testnet: &Testnet, factory: &RpcClientFactory) -> TestOutcome {
    let mut outcome = TestOutcome::new();

    for (node_name, node_config) in testnet.manifest.nodes.iter() {
        if let Some(persistent_peer_names) = &node_config.cl_persistent_peers {
            if persistent_peer_names.is_empty() {
                continue;
            }

            // Get the node metadata
            let node_metadata = match testnet.nodes_metadata.get(node_name) {
                Some(metadata) => metadata,
                None => {
                    outcome.add_check(CheckResult::failure(
                        node_name,
                        "Node metadata not found".to_string(),
                    ));
                    continue;
                }
            };

            // Get the peers connected to this node
            let client = factory.create(node_metadata.execution.http_url.clone());

            let peers = match client.get_peers().await {
                Ok(peers) => peers,
                Err(e) => {
                    outcome.add_check(CheckResult::failure(
                        node_name,
                        format!("Error fetching peers: {}", e),
                    ));
                    continue;
                }
            };

            // Check if all persistent peers are connected
            let missing_peers: Vec<_> = persistent_peer_names
                .iter()
                .filter(|persistent_peer_name| {
                    // Check if this peer name appears in any connected peer
                    !peers.iter().any(|peer| {
                        // Match by checking if the persistent peer name is in the enode
                        testnet
                            .nodes_metadata
                            .get(persistent_peer_name)
                            .map(|peer_meta| {
                                if let Ok(url) = reqwest::Url::parse(&peer.enode) {
                                    if let Some(host) = url.host_str() {
                                        // Check if the host is in the private IPs of the peer
                                        let ips = peer_meta.execution.private_ip_addresses();
                                        return ips.contains(&host.to_string());
                                    }
                                }
                                false
                            })
                            .unwrap_or(false)
                    })
                })
                .cloned()
                .collect();

            if missing_peers.is_empty() {
                outcome.add_check(CheckResult::success(
                    node_name,
                    format!(
                        "All {} persistent peers connected",
                        persistent_peer_names.len()
                    ),
                ));
            } else {
                outcome.add_check(CheckResult::failure(
                    node_name,
                    format!("Missing persistent peers: {}", missing_peers.join(", ")),
                ));
            }
        }
    }

    outcome
}

const DEFAULT_PEER_STABILITY_SETTLE_S: u64 = 60;
const DEFAULT_PEER_STABILITY_DURATION_S: u64 = 300;

/// Delay between `/network-state` samples during the peer stability window.
const PEER_STABILITY_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Every consensus node keeps each configured CL persistent peer connected for a whole
/// observation window, and logs no validator proof rejection while the test runs.
///
/// Waits up to `settle_s` (default 60) for every link to come up, then samples each node's
/// `/network-state` every second for `duration_s` (default 300). A single sample with a
/// missing link fails the node.
///
/// Default-excluded: it observes for minutes, and reads CL log files from the testnet
/// directory, so it needs a local testnet.
#[quake_test(group = "net", name = "cl_peer_stability", default_exclude = true)]
fn cl_peer_stability_test<'a>(
    testnet: &'a Testnet,
    _factory: &'a RpcClientFactory,
    params: &'a TestParams,
) -> TestResult<'a> {
    Box::pin(async move {
        if !testnet.is_local() {
            bail!("net:cl_peer_stability reads consensus log files and needs a local testnet");
        }
        let settle = Duration::from_secs(seconds_param(
            params,
            "settle_s",
            DEFAULT_PEER_STABILITY_SETTLE_S,
        )?);
        let duration = Duration::from_secs(seconds_param(
            params,
            "duration_s",
            DEFAULT_PEER_STABILITY_DURATION_S,
        )?);

        let urls = testnet
            .nodes_metadata
            .all_consensus_enabled_rpc_urls()
            .into_iter()
            .map(|(name, url)| Ok((name, url.join("/network-state")?)))
            .collect::<Result<Vec<(String, Url)>>>()?;
        if urls.is_empty() {
            bail!("No consensus RPC endpoints in this testnet");
        }
        let logs = urls
            .iter()
            .map(|(name, _)| {
                let metadata = testnet
                    .nodes_metadata
                    .get(name)
                    .ok_or_else(|| eyre!("no metadata for node {name}"))?;
                let path = testnet
                    .dir
                    .join("logs")
                    .join(format!("{}.log", metadata.consensus.name));
                Ok((name.clone(), path))
            })
            .collect::<Result<Vec<(String, PathBuf)>>>()?;

        let log_starts: Vec<_> = logs
            .iter()
            .map(|(name, path)| (name, path, std::fs::metadata(path).map(|m| m.len())))
            .collect();

        info!(
            "Waiting up to {}s for all CL persistent peers to connect...",
            settle.as_secs()
        );
        wait_for_peer_links(&urls, settle).await?;

        info!(
            "Observing CL persistent peers for {}s...",
            duration.as_secs()
        );
        let mut stability = arc_checks::PeerStability::new(urls.iter().map(|(n, _)| n.clone()));
        let deadline = tokio::time::Instant::now() + duration;
        while tokio::time::Instant::now() < deadline {
            for (node, body) in arc_checks::fetch_all_text(&urls).await {
                stability.record(&node, &body);
            }
            tokio::time::sleep(PEER_STABILITY_SAMPLE_INTERVAL).await;
        }

        let appended_logs: Vec<(String, Result<String, String>)> = log_starts
            .into_iter()
            .map(|(name, path, start)| {
                let text = start
                    .and_then(|start| read_from(path, start))
                    .map_err(|e| format!("{}: {e}", path.display()));
                (name.clone(), text)
            })
            .collect();

        let mut outcome = TestOutcome::new();
        let reports = [
            stability.report(),
            arc_checks::check_validator_proof_rejections(&appended_logs),
        ];
        for check in reports.into_iter().flat_map(|r| r.checks) {
            outcome.add_check(check.into());
        }

        outcome
            .auto_summary(
                "Every CL persistent peer stayed connected and no node rejected a validator proof",
                "{} check(s) failed",
            )
            .into_result()
    })
}

fn seconds_param(params: &TestParams, key: &str, default: u64) -> Result<u64> {
    params
        .get_or(key, &default.to_string())
        .parse()
        .wrap_err_with(|| format!("invalid {key}: expected a number of seconds"))
}

/// Poll every node's `/network-state` until all of its persistent peers are connected.
async fn wait_for_peer_links(urls: &[(String, Url)], timeout: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mut snapshot = arc_checks::PeerStability::new(urls.iter().map(|(n, _)| n.clone()));
        for (node, body) in arc_checks::fetch_all_text(urls).await {
            snapshot.record(&node, &body);
        }
        let report = snapshot.report();
        if report.passed() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            for check in report.checks.iter().filter(|c| !c.passed) {
                println!("  {}: {}", check.name, check.message);
            }
            bail!(
                "CL persistent peers did not all connect within {}s",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(PEER_STABILITY_SAMPLE_INTERVAL).await;
    }
}

/// Read a log file from byte offset `start` to its end.
fn read_from(path: &Path, start: u64) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn params(pairs: &[(&str, &str)]) -> TestParams {
        TestParams::from(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn seconds_param_uses_default_when_unset() {
        assert_eq!(seconds_param(&params(&[]), "duration_s", 300).unwrap(), 300);
    }

    #[test]
    fn seconds_param_reads_set_value() {
        let p = params(&[("duration_s", "45")]);
        assert_eq!(seconds_param(&p, "duration_s", 300).unwrap(), 45);
    }

    #[test]
    fn seconds_param_rejects_non_numeric_value() {
        let p = params(&[("duration_s", "5m")]);
        let err = seconds_param(&p, "duration_s", 300).unwrap_err();
        assert!(err.to_string().contains("invalid duration_s"), "{err}");
    }

    #[test]
    fn read_from_returns_only_bytes_after_offset() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"before\n").unwrap();
        let start = file.as_file().metadata().unwrap().len();
        file.write_all(b"after\n").unwrap();
        assert_eq!(read_from(file.path(), start).unwrap(), "after\n");
    }

    #[test]
    fn read_from_missing_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_from(&dir.path().join("absent.log"), 0).is_err());
    }
}

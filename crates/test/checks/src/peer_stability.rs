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

//! Check that consensus nodes keep their persistent peers connected across an observation
//! window, from repeated samples of each node's CL `/network-state` endpoint.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::types::{CheckResult, Report};

/// Message a consensus node logs when it rejects a peer's validator proof and closes every
/// connection to that peer.
pub const VALIDATOR_PROOF_REJECTION: &str = "Rejecting validator proof";

#[derive(Deserialize)]
struct NetworkState {
    local_node: LocalNode,
    peers: Vec<ConnectedPeer>,
    persistent_peer_addrs: Vec<String>,
}

#[derive(Deserialize)]
struct LocalNode {
    peer_id: String,
}

#[derive(Deserialize)]
struct ConnectedPeer {
    peer_id: String,
}

/// One node's persistent-peer links at a single sample.
#[derive(Debug, PartialEq)]
pub struct LinkSample {
    /// The sampled node's own peer id.
    pub peer_id: String,
    /// Configured persistent peers that are not connected, by peer id.
    pub missing: Vec<String>,
}

/// Parse a `/network-state` response into the node's missing persistent-peer links.
///
/// Expected links come from the configured `persistent_peer_addrs`, which stay fixed for the
/// node's lifetime, rather than from `persistent_peer_ids`, which drops a peer on disconnect.
pub fn parse_link_sample(raw: &str) -> Result<LinkSample, String> {
    let state: NetworkState =
        serde_json::from_str(raw).map_err(|e| format!("unreadable network state: {e}"))?;

    let mut missing = Vec::new();
    for addr in &state.persistent_peer_addrs {
        let peer_id = addr
            .rsplit_once("/p2p/")
            .map(|(_, id)| id)
            .ok_or_else(|| format!("persistent peer address {addr} has no /p2p/ peer id"))?;
        if !state.peers.iter().any(|p| p.peer_id == peer_id) {
            missing.push(peer_id.to_string());
        }
    }

    Ok(LinkSample {
        peer_id: state.local_node.peer_id,
        missing,
    })
}

#[derive(Default)]
struct NodeLinks {
    samples: u32,
    unreadable: u32,
    first_unreadable: Option<String>,
    missing: BTreeMap<String, u32>,
}

/// Accumulates `/network-state` samples per node over an observation window.
pub struct PeerStability {
    nodes: BTreeMap<String, NodeLinks>,
    names_by_peer_id: BTreeMap<String, String>,
}

impl PeerStability {
    /// Track the given nodes. A node that is never sampled fails the report.
    pub fn new(nodes: impl IntoIterator<Item = String>) -> Self {
        Self {
            nodes: nodes
                .into_iter()
                .map(|name| (name, NodeLinks::default()))
                .collect(),
            names_by_peer_id: BTreeMap::new(),
        }
    }

    /// Record one `/network-state` response for `node`. An empty body is an unreachable node.
    pub fn record(&mut self, node: &str, raw: &str) {
        let links = self.nodes.entry(node.to_string()).or_default();
        links.samples += 1;
        match parse_link_sample(raw) {
            Ok(sample) => {
                for peer_id in sample.missing {
                    *links.missing.entry(peer_id).or_default() += 1;
                }
                self.names_by_peer_id
                    .insert(sample.peer_id, node.to_string());
            }
            Err(e) => {
                links.unreadable += 1;
                links.first_unreadable.get_or_insert(e);
            }
        }
    }

    /// One check per node: passes only if every sample was readable and showed every
    /// persistent peer connected.
    pub fn report(&self) -> Report {
        Report {
            checks: self
                .nodes
                .iter()
                .map(|(name, links)| self.check_node(name, links))
                .collect(),
        }
    }

    fn check_node(&self, name: &str, links: &NodeLinks) -> CheckResult {
        let mut problems = Vec::new();
        if links.samples == 0 {
            problems.push("never sampled".to_string());
        }
        if let Some(first) = &links.first_unreadable {
            problems.push(format!(
                "unreadable in {}/{} samples ({first})",
                links.unreadable, links.samples
            ));
        }
        for (peer_id, count) in &links.missing {
            let peer = self.names_by_peer_id.get(peer_id).unwrap_or(peer_id);
            problems.push(format!(
                "{peer} disconnected in {count}/{} samples",
                links.samples
            ));
        }

        CheckResult {
            name: name.to_string(),
            passed: problems.is_empty(),
            message: if problems.is_empty() {
                format!(
                    "all persistent peers connected in {} samples",
                    links.samples
                )
            } else {
                problems.join("; ")
            },
        }
    }
}

/// Check each node's consensus log output for validator proof rejections. `Err` is a log that
/// could not be read, which fails the node rather than passing it unchecked.
pub fn check_validator_proof_rejections(logs: &[(String, Result<String, String>)]) -> Report {
    Report {
        checks: logs
            .iter()
            .map(|(name, log)| match log {
                Ok(text) => {
                    let rejections = text
                        .lines()
                        .filter(|line| line.contains(VALIDATOR_PROOF_REJECTION))
                        .count();
                    CheckResult {
                        name: name.clone(),
                        passed: rejections == 0,
                        message: format!("{rejections} validator proof rejection(s) logged"),
                    }
                }
                Err(e) => CheckResult {
                    name: name.clone(),
                    passed: false,
                    message: format!("unreadable log: {e}"),
                },
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = "12D3KooWV1";
    const V2: &str = "12D3KooWV2";
    const V3: &str = "12D3KooWV3";

    fn state(own: &str, persistent: &[&str], connected: &[&str]) -> String {
        serde_json::json!({
            "local_node": { "moniker": "ignored", "peer_id": own },
            "peers": connected
                .iter()
                .map(|id| serde_json::json!({ "peer_id": id, "moniker": "ignored" }))
                .collect::<Vec<_>>(),
            "persistent_peer_ids": [],
            "persistent_peer_addrs": persistent
                .iter()
                .map(|id| format!("/ip4/172.21.1.1/tcp/27000/p2p/{id}"))
                .collect::<Vec<_>>(),
        })
        .to_string()
    }

    fn outcomes(report: &Report) -> Vec<(&str, bool, &str)> {
        report
            .checks
            .iter()
            .map(|c| (c.name.as_str(), c.passed, c.message.as_str()))
            .collect()
    }

    #[test]
    fn sample_lists_only_disconnected_persistent_peers() {
        let sample = parse_link_sample(&state(V1, &[V2, V3], &[V3, "12D3KooWOther"])).unwrap();
        assert_eq!(
            sample,
            LinkSample {
                peer_id: V1.to_string(),
                missing: vec![V2.to_string()],
            }
        );
    }

    #[test]
    fn sample_without_persistent_peers_has_no_missing_links() {
        let sample = parse_link_sample(&state(V1, &[], &[])).unwrap();
        assert!(sample.missing.is_empty());
    }

    #[test]
    fn persistent_peer_address_without_peer_id_is_unreadable() {
        let raw = serde_json::json!({
            "local_node": { "peer_id": V1 },
            "peers": [],
            "persistent_peer_addrs": ["/ip4/172.21.1.1/tcp/27000"],
        })
        .to_string();
        let err = parse_link_sample(&raw).unwrap_err();
        assert!(err.contains("has no /p2p/ peer id"), "{err}");
    }

    #[test]
    fn stable_links_pass() {
        let mut stability = PeerStability::new([String::from("validator1")]);
        for _ in 0..3 {
            stability.record("validator1", &state(V1, &[V2], &[V2]));
        }
        assert_eq!(
            outcomes(&stability.report()),
            [(
                "validator1",
                true,
                "all persistent peers connected in 3 samples"
            )]
        );
    }

    #[test]
    fn one_missed_sample_fails_and_names_the_peer() {
        let mut stability =
            PeerStability::new([String::from("validator1"), String::from("validator2")]);
        stability.record("validator2", &state(V2, &[V1], &[V1]));
        stability.record("validator1", &state(V1, &[V2], &[V2]));
        stability.record("validator1", &state(V1, &[V2], &[]));
        stability.record("validator1", &state(V1, &[V2], &[V2]));
        assert_eq!(
            outcomes(&stability.report()),
            [
                (
                    "validator1",
                    false,
                    "validator2 disconnected in 1/3 samples"
                ),
                (
                    "validator2",
                    true,
                    "all persistent peers connected in 1 samples"
                ),
            ]
        );
    }

    #[test]
    fn peer_never_seen_as_a_node_is_named_by_peer_id() {
        let mut stability = PeerStability::new([String::from("validator1")]);
        stability.record("validator1", &state(V1, &[V3], &[]));
        assert_eq!(
            outcomes(&stability.report()),
            [(
                "validator1",
                false,
                "12D3KooWV3 disconnected in 1/1 samples"
            )]
        );
    }

    #[test]
    fn unreachable_sample_fails() {
        let mut stability = PeerStability::new([String::from("validator1")]);
        stability.record("validator1", &state(V1, &[V2], &[V2]));
        stability.record("validator1", "");
        let report = stability.report();
        assert!(!report.checks[0].passed);
        assert!(
            report.checks[0]
                .message
                .starts_with("unreadable in 1/2 samples"),
            "{}",
            report.checks[0].message
        );
    }

    #[test]
    fn node_never_sampled_fails() {
        let stability = PeerStability::new([String::from("validator1")]);
        assert_eq!(
            outcomes(&stability.report()),
            [("validator1", false, "never sampled")]
        );
    }

    #[test]
    fn rejection_lines_fail_and_are_counted() {
        let log = "INFO peer connected\n\
                   WARN Rejecting validator proof, closing connection peer=12D3KooWV2 reason=\"duplicate validator proof\"\n\
                   WARN Rejecting validator proof, closing connection peer=12D3KooWV3 reason=\"duplicate validator proof\"\n";
        let report = check_validator_proof_rejections(&[
            (
                "validator1".to_string(),
                Ok("INFO peer connected\n".to_string()),
            ),
            ("validator3".to_string(), Ok(log.to_string())),
        ]);
        assert_eq!(
            outcomes(&report),
            [
                ("validator1", true, "0 validator proof rejection(s) logged"),
                ("validator3", false, "2 validator proof rejection(s) logged"),
            ]
        );
    }

    #[test]
    fn unreadable_log_fails() {
        let report = check_validator_proof_rejections(&[(
            "validator1".to_string(),
            Err("No such file or directory".to_string()),
        )]);
        assert_eq!(
            outcomes(&report),
            [(
                "validator1",
                false,
                "unreadable log: No such file or directory"
            )]
        );
    }
}

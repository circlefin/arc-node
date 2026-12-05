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

//! Call-home telemetry (ADR-0008).
//!
//! Validators periodically push signed, per-height consensus diagnostics to an
//! operator-configured HTTPS ingest endpoint. Bundles carry the same shapes as
//! the local CL RPC routes (`/commit`, `/proposal-monitor`,
//! `/misbehavior-evidence`, `/invalid-payloads`, `/consensus-state`,
//! `/network-state`, `/status`, `/metrics`) plus a once-per-process config
//! snapshot. That includes P2P listen addresses and peer multiaddrs (as on
//! `/network-state` and in the config snapshot). The `invalid-payloads` record
//! may include full `ExecutionPayloadV3` transaction and withdrawal bytes from
//! rejected proposals (ops-sensitive; disclosed only when telemetry is enabled).
//! Secrets such as remote-signer endpoints and the telemetry ingest URL are
//! omitted (see [`build_config_snapshot`]).
//!
//! Off by default. Nothing here runs unless `telemetry.enabled` is set on a
//! validator node (`--validator`). Full / RPC / follow nodes skip spawn even
//! when telemetry is enabled.
//!
//! ## Shape
//!
//! - [`bundle`] — the wire envelope, JSON octets, and the signed digest
//! - [`signing`] — the only place a key is touched
//! - [`collector`] — reading per-height DB records and API records off the node
//! - [`records`] — telemetry-side record types (`commit`, `invalid-payloads`, …)
//! - [`sender`] — the delivery loop: cursor, batching, backoff, HTTP
//! - [`backoff`] — retry schedule (`backon` exponential, rebuild on success)
//!
//! ## Guarantees
//!
//! Delivery is at-least-once: the persisted cursor advances only on `200 OK`.
//! Telemetry never blocks or fails consensus — every failure path logs, counts a
//! metric, and retries.

mod backoff;
mod bundle;
mod collector;
mod records;
mod sender;
mod signing;

use std::net::SocketAddr;

use eyre::Context;
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::Client;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use arc_consensus_db::Store;
use arc_consensus_types::{Config, SigningConfig, TelemetryConfig};
use arc_signer::ArcSigningProvider;

use crate::metrics::AppMetrics;
use crate::request::TxAppReq;
use crate::rpc::types::{TxConsensusReq, TxNetworkReq};
use crate::state::StatusSnapshot;

use collector::NodeCollector;
use records::TelemetrySigningMode;
use sender::{SenderDeps, TelemetrySender, Transport};
use signing::TelemetryBundleSigner;

pub(crate) use records::TelemetryConfigSnapshot;
pub(crate) use sender::SenderIdentity;

/// Everything the sender reads off the running node.
pub(crate) struct TelemetryDeps {
    pub store: Store,
    pub metrics: AppMetrics,
    pub tx_consensus_req: TxConsensusReq,
    pub tx_network_req: TxNetworkReq,
    pub tx_app_req: TxAppReq,
    /// Consensus `StatusSnapshot` watch (ValSet membership).
    pub status_rx: watch::Receiver<StatusSnapshot>,
    pub metrics_listen_addr: SocketAddr,
    pub config_snapshot: TelemetryConfigSnapshot,
    pub identity: SenderIdentity,
}

/// Build a config snapshot for the once-per-process `config` record.
///
/// Secrets stay out: remote-signer endpoints/TLS and the telemetry ingest URL
/// are not included (`signing_mode` is local/remote only).
pub(crate) fn build_config_snapshot(config: &Config) -> TelemetryConfigSnapshot {
    let signing_mode = match config.signing {
        SigningConfig::Local => TelemetrySigningMode::Local,
        SigningConfig::Remote(_) => TelemetrySigningMode::Remote,
    };

    TelemetryConfigSnapshot {
        moniker: config.moniker.clone(),
        prune: config.prune.clone(),
        signing_mode,
        execution: config.execution.clone(),
        consensus: config.consensus.clone(),
        value_sync: config.value_sync,
        runtime: config.runtime,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TelemetryHttpRole {
    /// Ingest POST: no idle pool so unused response bodies can be dropped
    /// without draining them for keep-alive reuse.
    Ingest,
    /// Loopback metrics scrape: default idle pool.
    MetricsScrape,
}

impl TelemetryHttpRole {
    const fn label(self) -> &'static str {
        match self {
            Self::Ingest => "ingest",
            Self::MetricsScrape => "metrics scrape",
        }
    }

    const fn pool_max_idle_per_host(self) -> Option<usize> {
        match self {
            Self::Ingest => Some(0),
            Self::MetricsScrape => None,
        }
    }
}

pub(crate) fn build_telemetry_http_client(
    timeout: std::time::Duration,
    user_agent: &str,
    https_only: bool,
    role: TelemetryHttpRole,
) -> eyre::Result<Client> {
    let mut builder = Client::builder()
        .timeout(timeout)
        .redirect(RedirectPolicy::none())
        .user_agent(user_agent);
    if https_only {
        builder = builder.https_only(true);
    }
    if let Some(max_idle) = role.pool_max_idle_per_host() {
        builder = builder.pool_max_idle_per_host(max_idle);
    }
    builder
        .build()
        .wrap_err_with(|| format!("failed to build {} telemetry HTTP client", role.label()))
}

/// Local metrics scrape URL. Always targets loopback even when the server binds
/// `0.0.0.0`, so the scrape stays on-host.
pub(crate) fn metrics_scrape_url(listen_addr: SocketAddr) -> String {
    format!("http://127.0.0.1:{}/metrics", listen_addr.port())
}

pub(crate) use arc_consensus_types::redact_endpoint_for_log;

/// Spawn the telemetry sender when enabled on a validator node; discard any
/// stale cursor when disabled or when the node is not a validator.
pub(crate) async fn spawn(
    config: &TelemetryConfig,
    provider: Option<&ArcSigningProvider>,
    deps: TelemetryDeps,
    cancel: CancellationToken,
) -> eyre::Result<Option<JoinHandle<()>>> {
    if !config.enabled {
        discard_cursor(&deps.store).await;
        return Ok(None);
    }

    // Only a validator has a signer, and a bundle is signed. Full / RPC / follow nodes are never in
    // the ValSet either; spawning would pause forever with a misleading "left the ValSet" log.
    // Call-home is validator-only (ADR-0008).
    let Some(provider) = provider else {
        info!(
            consensus_address = %deps.identity.consensus_address,
            "Telemetry is enabled but this node is not a validator; not starting sender"
        );
        discard_cursor(&deps.store).await;
        return Ok(None);
    };

    let endpoint = config
        .resolve_endpoint(deps.identity.chain_id)
        .wrap_err("telemetry is enabled but no ingest endpoint is available")?;

    let signer = TelemetryBundleSigner::new(provider.clone());
    let user_agent = format!("arc-node/{}", arc_version::SHORT_VERSION);

    // Ingest: never follow redirects (ADR-0008 cursor advances only on direct
    // 200). https_only when the endpoint is HTTPS. Idle pool disabled so unused
    // ingest bodies can be dropped without draining for keep-alive.
    // Scrape: plain HTTP to loopback — must not inherit https_only from ingest.
    // Client build failures are hard errors: enabled telemetry with a broken
    // HTTP stack is a process misconfiguration, not a soft skip.
    let ingest_client = build_telemetry_http_client(
        config.request_timeout,
        &user_agent,
        endpoint.starts_with("https://"),
        TelemetryHttpRole::Ingest,
    )?;
    let scrape_client = build_telemetry_http_client(
        config.request_timeout,
        &user_agent,
        false,
        TelemetryHttpRole::MetricsScrape,
    )?;

    let collector = NodeCollector::from_deps(&deps, scrape_client);
    info!(
        consensus_address = %deps.identity.consensus_address,
        chain_id = deps.identity.chain_id,
        endpoint = %redact_endpoint_for_log(&endpoint),
        "Enabling call-home telemetry"
    );

    let sender = TelemetrySender::new(
        SenderDeps {
            config: config.clone(),
            transport: Transport {
                endpoint,
                client: ingest_client,
            },
            store: deps.store,
            signer,
            metrics: deps.metrics,
            identity: deps.identity,
            config_snapshot: Some(deps.config_snapshot),
        },
        collector,
    );

    Ok(Some(tokio::spawn(sender.run(cancel))))
}

/// Best-effort clear of a leftover cursor; failures must not block startup.
async fn discard_cursor(store: &Store) {
    match store.get_telemetry_cursor().await {
        Ok(None) => {}
        Ok(Some(cursor)) => {
            info!(%cursor, "Telemetry is disabled; discarding the stored telemetry cursor");
            if let Err(e) = store.clear_telemetry_cursor().await {
                warn!(error = %e, "Failed to discard the telemetry cursor");
            }
        }
        Err(e) => warn!(error = %e, "Failed to read the telemetry cursor"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Only a validator has a signer, so a node without one must not start the sender even with
    // telemetry enabled. Before, such a node signed every bundle with a throwaway key that changed
    // on each boot, which no receiver can attribute.
    #[tokio::test]
    async fn does_not_start_the_sender_without_a_signer() {
        use arc_consensus_db::{DbUpgrade, Store};
        use arc_consensus_types::signing::PrivateKey;
        use arc_consensus_types::{Address, Height, Validator, ValidatorSet};
        use bytesize::ByteSize;
        use malachitebft_core_types::Round;

        use crate::metrics::DbMetrics;
        use crate::state::StatusSnapshot;
        use crate::utils::sync_state::SyncState;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path().join("db"),
            DbMetrics::default(),
            DbUpgrade::Skip,
            ByteSize::mib(64),
        )
        .await
        .unwrap();

        let key = PrivateKey::from([7u8; 32]);
        let public_key = key.public_key();
        let address = Address::from_public_key(&public_key);
        let (_status_tx, status_rx) = watch::channel(StatusSnapshot {
            height: Height::new(1),
            round: Round::new(0),
            proposer: None,
            address,
            public_key,
            previous_block: None,
            validator_set: ValidatorSet::new(vec![Validator::new(public_key, 1)]),
            sync_state: SyncState::InSync,
            sync_catch_up_threshold: Duration::from_millis(1500),
            block_schedule: None,
        });

        let (tx_consensus_req, _rx1) = tokio::sync::mpsc::channel(1);
        let (tx_network_req, _rx2) = tokio::sync::mpsc::channel(1);
        let (tx_app_req, _rx3) = tokio::sync::mpsc::channel(1);

        let config = TelemetryConfig {
            enabled: true,
            ..TelemetryConfig::default()
        };

        let handle = spawn(
            &config,
            None,
            TelemetryDeps {
                store,
                metrics: AppMetrics::default(),
                tx_consensus_req,
                tx_network_req,
                tx_app_req,
                status_rx,
                metrics_listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 29001),
                config_snapshot: build_config_snapshot(&Config::default()),
                identity: SenderIdentity {
                    consensus_address: address,
                    chain_id: 1337,
                },
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(handle.is_none());
    }

    #[test]
    fn metrics_scrape_url_always_uses_loopback() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 29000);
        assert_eq!(metrics_scrape_url(addr), "http://127.0.0.1:29000/metrics");
    }

    #[test]
    fn redact_endpoint_strips_userinfo_and_query() {
        // Re-export from arc-consensus-types; keep a smoke test at the call site.
        assert_eq!(
            redact_endpoint_for_log("https://user:secret@ingest.example/v1?token=abc#frag"),
            "https://ingest.example/v1"
        );
    }

    #[test]
    fn config_snapshot_includes_consensus_and_signing_mode() {
        let mut config = Config {
            moniker: "validator-0".to_string(),
            ..Config::default()
        };
        config.consensus.p2p.persistent_peers_only = true;

        let snapshot = build_config_snapshot(&config);
        assert_eq!(snapshot.moniker, "validator-0");
        assert_eq!(snapshot.signing_mode, TelemetrySigningMode::Local);
        assert_eq!(snapshot.prune, config.prune);
        assert_eq!(snapshot.execution, config.execution);
        assert_eq!(snapshot.consensus, config.consensus);
        assert_eq!(snapshot.value_sync, config.value_sync);
        assert_eq!(snapshot.runtime, config.runtime);
        assert!(snapshot.consensus.p2p.persistent_peers_only);
    }

    /// Metrics scrape uses a separate client without `https_only`, so loopback
    /// HTTP works even when the ingest endpoint is HTTPS.
    #[tokio::test]
    async fn metrics_scrape_client_fetches_loopback_while_ingest_is_https() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/metrics"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# TYPE up gauge\n"))
            .mount(&server)
            .await;

        let scrape_client = build_telemetry_http_client(
            Duration::from_secs(5),
            "arc-telemetry-test",
            false,
            TelemetryHttpRole::MetricsScrape,
        )
        .expect("scrape client builds");

        let ingest_client = build_telemetry_http_client(
            Duration::from_secs(5),
            "arc-telemetry-test",
            true,
            TelemetryHttpRole::Ingest,
        )
        .expect("ingest client builds");

        let scrape_url = format!("{}/metrics", server.uri());
        let body = scrape_client
            .get(&scrape_url)
            .send()
            .await
            .expect("loopback scrape succeeds")
            .text()
            .await
            .expect("body reads");
        assert!(body.contains("up"));

        assert!(
            ingest_client.get(&scrape_url).send().await.is_err(),
            "https_only ingest client must not fetch plain HTTP"
        );
    }
}

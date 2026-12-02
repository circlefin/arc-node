// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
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

//! Node lifecycle management and identity configuration.
//!
//! This module defines the [`App`] struct which orchestrates the startup and shutdown
//! of a consensus node, including:
//!
//! - Loading and configuring node identity (P2P keys and consensus signing)
//! - Opening the persistent store
//! - Starting the consensus engine
//! - Connecting to the execution layer
//! - Spawning the RPC and metrics servers
//! - Handling graceful shutdown on SIGTERM
//!
//! The module also defines identity types ([`P2pIdentity`], [`ConsensusIdentity`],
//! [`NodeIdentity`]) that encapsulate the cryptographic keys and addresses used
//! for network communication and block signing.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_rpc_types_eth::BlockId;
use bytesize::ByteSize;
use eyre::Context;
use rand::rngs::OsRng;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use malachitebft_app_channel::app::events::TxEvent;
use malachitebft_app_channel::app::metrics::SharedRegistry;
use malachitebft_app_channel::app::types::Keypair;
use malachitebft_app_channel::{
    Channels, ConsensusContext, EngineHandle, NetworkContext, NetworkIdentity, RequestContext,
    SyncContext, WalContext,
};

use malachitebft_app_channel::app::config::{GossipSubConfig, PubSubProtocol};

use arc_consensus_types::codec::{network::NetCodec, wal::WalCodec};
use arc_consensus_types::signing::{ArcVerifier, PublicKey};
use arc_consensus_types::{Address, ArcContext, ChainId, Config, ConsensusSpec, SigningConfig};
use arc_eth_engine::engine::Engine;
use arc_eth_engine::genesis::resolve_genesis_block;
use arc_eth_engine::json_structures::ExecutionBlock;
use arc_node_consensus_cli::metrics;
use arc_signer::local::PrivateKey;
use arc_signer::remote::{RemoteSigningError, SignerFailureClass};
use arc_signer::ArcSigningProvider;

use crate::env_config::EnvConfig;
use crate::hardcoded_config::{GossipLoad, GossipMeshParams};
use crate::metrics::{
    AppMetrics, DbMetrics, HttpServer, ProcessMetrics, ValidatorSetMetrics, WsSubscriptionMetrics,
};
use crate::request::AppRequest;
use crate::state::State;
use crate::store::Store;
use crate::utils::HaltAndWait;

pub use crate::config::StartConfig;
use crate::utils::pretty::Pretty;

const APP_REQUEST_CHANNEL_SIZE: usize = 64;
/// At most 5 different clients sending requests concurrently
/// Note that ConsensusRequest::dump_state blocks until the response is sent back
const CONSENSUS_REQUEST_CHANNEL_SIZE: usize = 5;

/// Overall budget for connecting to the execution engine and resolving chain
/// identity at startup. Exceeding it means the EL is unreachable.
const STARTUP_ENGINE_RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);

/// Delay between chain-identity resolution attempts. Each attempt rebuilds the
/// engine connection.
const STARTUP_ENGINE_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Marker attached to a startup failure when the execution engine stays unreachable
/// past the resolution deadline. It distinguishes a transient, restart-recoverable
/// condition from an unrecoverable one (corrupt store, bad genesis/keys): the
/// former exits non-zero so the orchestrator restarts the node, the latter parks
/// for manual intervention.
#[derive(Debug, thiserror::Error)]
#[error("execution engine unreachable during startup")]
struct ExecutionEngineUnreachable;

/// Marker attached to a startup failure when the validator's configured fee
/// recipient is on the NativeCoinControl native-coin blocklist. A blocklisted
/// beneficiary makes every block build fail, and `--suggested-fee-recipient` is
/// fixed for the process lifetime, so the node exits cleanly at startup rather
/// than crash-looping on every proposer turn.
#[derive(Debug, thiserror::Error)]
#[error("fee recipient {address} is blocklisted")]
struct FeeRecipientBlocklisted {
    address: arc_consensus_types::Address,
}

/// Marker attached to a startup failure when the fee-recipient blocklist query
/// could not be completed (the execution layer failed to serve the
/// `isBlocklisted` call). A failed read is not evidence of blocklisting, so this
/// is kept distinct from [`FeeRecipientBlocklisted`] and from
/// [`ExecutionEngineUnreachable`].
#[derive(Debug, thiserror::Error)]
#[error("could not verify fee recipient blocklist status")]
struct FeeRecipientBlocklistCheckFailed;

/// Main application struct implementing the consensus node functionality
pub struct App {
    /// The configuration for the node
    config: Config,
    /// The home directory for the node
    home_dir: PathBuf,
    /// The path to the private key file
    private_key_file: PathBuf,
    /// The configuration for the start
    start_config: StartConfig,
    /// Metrics registry
    registry: SharedRegistry,
}

/// Handle for the application.
pub struct Handle {
    pub app: JoinHandle<eyre::Result<()>>,
    pub rpc: Option<JoinHandle<()>>,
    pub engine: EngineHandle,
    pub store: Store,
    pub store_monitor: JoinHandle<()>,
    pub tx_event: TxEvent<ArcContext>,
    pub cancel_token: CancellationToken,
    /// Set before the Node actor is stopped so the application loop treats the resulting
    /// consensus-channel close as a clean shutdown rather than an error.
    graceful_shutdown: CancellationToken,
    /// Fires when the EL IPC watchdog triggered shutdown (as opposed to SIGTERM or normal halt).
    el_watchdog_triggered: oneshot::Receiver<()>,
    /// Call-home telemetry sender; cancelled with `cancel_token` on shutdown.
    telemetry: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Kept alive to prevent the app request channel from closing when RPC is disabled.
    _tx_app_req: mpsc::Sender<AppRequest>,
}

#[derive(Clone)]
pub struct P2pIdentity {
    pub keypair: Keypair,
}

impl P2pIdentity {
    pub fn new(private_key: &PrivateKey) -> Self {
        let keypair = Keypair::ed25519_from_bytes(private_key.inner().to_bytes())
            .expect("valid ed25519 key bytes");
        Self { keypair }
    }
}

#[derive(Clone)]
pub struct ConsensusIdentity {
    address: Address,
    public_key: PublicKey,
    /// `None` on a node that does not sign. Verification never needs it — that is [`ArcVerifier`],
    /// which holds no key — so a non-validator carries no signer at all.
    signing_provider: Option<ArcSigningProvider>,
}

impl ConsensusIdentity {
    /// A validator, which signs votes and proposals with `signing_provider`.
    pub fn validator(
        address: Address,
        public_key: PublicKey,
        signing_provider: ArcSigningProvider,
    ) -> Self {
        Self {
            address,
            public_key,
            signing_provider: Some(signing_provider),
        }
    }

    /// A node that follows the chain and never signs.
    ///
    /// It still needs an address and a public key to identify itself, but no signer: it verifies
    /// through [`ArcVerifier`], and consensus gets `signer: None`, so signing is unreachable rather
    /// than merely unused.
    pub fn full_node(address: Address, public_key: PublicKey) -> Self {
        Self {
            address,
            public_key,
            signing_provider: None,
        }
    }

    pub fn address(&self) -> Address {
        self.address
    }

    pub fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    pub fn signing_provider(&self) -> Option<&ArcSigningProvider> {
        self.signing_provider.as_ref()
    }
}

impl From<ConsensusIdentity> for ConsensusContext<ArcContext> {
    fn from(identity: ConsensusIdentity) -> Self {
        match identity.signing_provider {
            Some(provider) => ConsensusContext::new_validator(
                identity.address,
                Box::new(ArcVerifier),
                Box::new(provider),
            ),
            None => ConsensusContext::new_full_node(identity.address, Box::new(ArcVerifier)),
        }
    }
}

#[derive(Clone)]
pub struct NodeIdentity {
    pub moniker: String,
    pub p2p: P2pIdentity,
    pub consensus: ConsensusIdentity,
}

impl NodeIdentity {
    pub fn new(moniker: String, p2p: P2pIdentity, consensus: ConsensusIdentity) -> Self {
        Self {
            moniker,
            p2p,
            consensus,
        }
    }
}

/// Validate that `parallel_requests * batch_size` does not overflow `usize`.
///
/// This product bounds the consensus input buffer (`max_pending_proposals`),
/// which computes it with `checked_mul().expect(..)` and would panic on
/// overflow. Env overrides can push these counts arbitrarily high, so validate
/// the effective product here and fail startup with a clear, actionable error.
fn check_pending_proposals_bound(parallel_requests: usize, batch_size: usize) -> eyre::Result<()> {
    parallel_requests.checked_mul(batch_size).ok_or_else(|| {
        eyre::eyre!(
            "value_sync parallel_requests ({parallel_requests}) * batch_size ({batch_size}) \
             overflows usize; reduce ARC_SYNC_PARALLEL_REQUESTS and/or ARC_SYNC_BATCH_SIZE"
        )
    })?;
    Ok(())
}

impl App {
    pub fn new(
        mut config: Config,
        home_dir: PathBuf,
        private_key_file: PathBuf,
        start_config: StartConfig,
    ) -> Self {
        Self::prepare_config(&mut config, &start_config);

        let registry = SharedRegistry::global().with_moniker(&config.moniker);

        Self {
            config,
            home_dir,
            private_key_file,
            start_config,
            registry,
        }
    }

    /// Apply CLI gossipsub overrides on top of the existing config.
    ///
    /// For the CLI path this re-applies overrides that `build_consensus_config` already set,
    /// which is harmless (idempotent). The method must exist because the config-file path
    /// loads a `Config` from disk and still needs CLI flags merged in.
    fn prepare_config(config: &mut Config, start_config: &StartConfig) {
        if !start_config.persistent_peers.is_empty() {
            config.consensus.p2p.persistent_peers = start_config.persistent_peers.clone();
        }
        if start_config.persistent_peers_only {
            config.consensus.p2p.persistent_peers_only = true;
        }

        let overrides = &start_config.gossipsub_overrides;
        if let PubSubProtocol::GossipSub(ref gs) = config.consensus.p2p.protocol {
            let needs_override = overrides.explicit_peering
                || overrides.mesh_prioritization
                || overrides.load != GossipLoad::Average;

            if needs_override {
                // Average preserves existing mesh sizes so only peering/prioritization flags
                // take effect; Low/High replace mesh sizes with canonical values.
                let p = if overrides.load != GossipLoad::Average {
                    overrides.load.mesh_params()
                } else {
                    GossipMeshParams {
                        mesh_n: gs.mesh_n(),
                        mesh_n_high: gs.mesh_n_high(),
                        mesh_n_low: gs.mesh_n_low(),
                        mesh_outbound_min: gs.mesh_outbound_min(),
                    }
                };

                config.consensus.p2p.protocol = PubSubProtocol::GossipSub(GossipSubConfig::new(
                    p.mesh_n,
                    p.mesh_n_high,
                    p.mesh_n_low,
                    p.mesh_outbound_min,
                    overrides.mesh_prioritization || gs.enable_peer_scoring(),
                    overrides.explicit_peering || gs.enable_explicit_peering(),
                    gs.enable_flood_publish(),
                ));
            }
        }
    }

    fn load_private_key(&self) -> eyre::Result<PrivateKey> {
        let private_key = std::fs::read_to_string(&self.private_key_file)?;
        serde_json::from_str(&private_key).map_err(|e| e.into())
    }

    async fn setup_node_identity(&self) -> eyre::Result<NodeIdentity> {
        // In RPC sync mode, use ephemeral keys since we don't sign anything
        // and don't participate in P2P networking
        if self.start_config.is_rpc_sync_mode() {
            return Ok(self.setup_ephemeral_identity());
        }

        let p2p_identity = self.p2p_identity()?;

        let consensus_identity = if self.start_config.validator {
            self.consensus_identity().await?
        } else {
            self.ephemeral_consensus_identity()
        };

        Ok(NodeIdentity::new(
            self.config.moniker.clone(),
            p2p_identity,
            consensus_identity,
        ))
    }

    /// Generate ephemeral identity for RPC sync mode
    ///
    /// In RPC sync mode, we don't need real keys because:
    /// - No P2P: We fetch blocks via HTTP RPC, not libp2p
    /// - No signing: We're not a validator, so we never sign proposals/votes
    /// - Verification only: The signing provider is only used to verify
    ///   signatures from validators (using their public keys, not ours)
    fn setup_ephemeral_identity(&self) -> NodeIdentity {
        // Generate random private key for P2P identity
        // (not actually used since we don't connect to P2P network)
        let p2p_key = PrivateKey::generate(OsRng);
        let p2p_identity = P2pIdentity::new(&p2p_key);

        // An ephemeral consensus key, for the address and public key that identify this node. It
        // signs nothing: the identity carries no signer, so consensus gets `signer: None`.
        let public_key = PrivateKey::generate(OsRng).public_key();
        let address = Address::from_public_key(&public_key);

        info!(
            %address,
            "Using ephemeral identity for RPC sync mode (no signing will occur)"
        );

        let consensus_identity = ConsensusIdentity::full_node(address, public_key);

        NodeIdentity::new(
            self.config.moniker.clone(),
            p2p_identity,
            consensus_identity,
        )
    }

    /// Generate an ephemeral consensus identity for full nodes.
    ///
    /// Full nodes participate in gossip but do not sign votes or proposals,
    /// so they do not need a persistent consensus key.
    fn ephemeral_consensus_identity(&self) -> ConsensusIdentity {
        let public_key = PrivateKey::generate(OsRng).public_key();
        let address = Address::from_public_key(&public_key);

        info!(
            %address,
            "Using ephemeral consensus identity for full node (no signing will occur)"
        );

        ConsensusIdentity::full_node(address, public_key)
    }

    fn p2p_identity(&self) -> eyre::Result<P2pIdentity> {
        let private_key = self.load_private_key()?;
        Ok(P2pIdentity::new(&private_key))
    }

    async fn consensus_identity(&self) -> eyre::Result<ConsensusIdentity> {
        use arc_signer::local::LocalSigningProvider;
        use arc_signer::remote::{RemoteSigningConfig, RemoteSigningProvider};

        match &self.config.signing {
            SigningConfig::Local => {
                info!("Using local signing provider");

                let private_key = self.load_private_key()?;
                let local_provider = LocalSigningProvider::new(private_key);
                let public_key = local_provider.public_key();
                let address = Address::from_public_key(&public_key);

                info!(%address, public_key = %Pretty(&public_key), "Loaded local signer identity");

                Ok(ConsensusIdentity::validator(
                    address,
                    public_key,
                    ArcSigningProvider::Local(local_provider),
                ))
            }
            SigningConfig::Remote(cfg) => {
                info!(endpoint = %cfg.transport_endpoint(), "Using remote signing provider");

                let config = RemoteSigningConfig::from(cfg.clone());
                let plaintext_non_loopback = config.is_plaintext_non_loopback();
                let remote_provider =
                    RemoteSigningProvider::new(config).await.wrap_err_with(|| {
                        if plaintext_non_loopback && !cfg.allow_insecure_http {
                            "Failed to create remote signing provider. To use TLS, set \
                             --signing.tls-cert-path. To keep plaintext HTTP, pass \
                             --signing.allow-insecure-http"
                        } else {
                            "Failed to create remote signing provider"
                        }
                    })?;

                if plaintext_non_loopback && cfg.allow_insecure_http {
                    warn!(
                        endpoint = %cfg.transport_endpoint(),
                        "--signing.allow-insecure-http is set: signing traffic to the remote \
                         signer is not encrypted"
                    );
                }

                self.registry.with_prefix("arc_remote_signer", |registry| {
                    remote_provider.metrics().register(registry);
                });

                // `new` already fetched and checked the key, so this reads the cache.
                let public_key = remote_provider
                    .public_key()
                    .await
                    .wrap_err("Failed to get public key from remote signer")?;

                let address = Address::from_public_key(&public_key);

                info!(%address, public_key = %Pretty(&public_key), "Loaded remote signer identity");

                Ok(ConsensusIdentity::validator(
                    address,
                    public_key,
                    ArcSigningProvider::Remote(remote_provider),
                ))
            }
        }
    }

    fn setup_metrics(&self) -> (AppMetrics, DbMetrics, ProcessMetrics) {
        let app_metrics = AppMetrics::register(&self.registry);
        let db_metrics = DbMetrics::register(&self.registry);
        let process_metrics = ProcessMetrics::register(&self.registry);

        // Wire the global recorder for `arc_validator_set_skipped_total` so the counter
        // emitted from `EthereumIPC::get_signing_validator_set` (which decodes with
        // `abi_decode_validator_set` and records each skipped key) lands on the consensus
        // `/metrics` endpoint.
        ValidatorSetMetrics::register(&self.registry).install_global();

        // Same for `arc_rpc_sync_ws_stale_total`, incremented when a follow-mode WebSocket
        // subscription goes stale and the outer backoff loop reconnects.
        WsSubscriptionMetrics::register(&self.registry).install_global();

        (app_metrics, db_metrics, process_metrics)
    }

    fn spawn_metrics_server(&self, process_metrics: ProcessMetrics, app_metrics: &AppMetrics) {
        if self.config.metrics.enabled {
            tokio::spawn(metrics::serve(
                self.config.metrics.listen_addr,
                app_metrics.http_open_connections(HttpServer::Metrics),
            ));

            tokio::spawn(async move {
                loop {
                    process_metrics.update_all_metrics();
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            });
        }
    }

    async fn open_store(
        &self,
        db_metrics: DbMetrics,
        cache_size: ByteSize,
    ) -> eyre::Result<(Store, JoinHandle<()>)> {
        let db_path = self.home_dir.join("store.db");

        info!(path = %db_path.display(), "Opening database");

        let store = Store::open(
            &db_path,
            db_metrics,
            self.start_config.db_upgrade(),
            cache_size,
        )
        .await
        .wrap_err(format!("Failed to open database at {}", db_path.display()))?;

        info!("Database opened");

        let store_monitor = store.spawn_monitor(Duration::from_secs(30));

        Ok((store, store_monitor))
    }

    fn override_config_from_env(&mut self, env_config: &EnvConfig) -> eyre::Result<()> {
        // Record every override that actually takes effect, keyed by the env var
        // an operator sets, so a stale or forgotten variable is visible at startup.
        let mut applied: Vec<String> = Vec::new();

        // Apply an optional override to a config field and record it under its env
        // var name. `$fmt` is the value formatter: `{:?}` for durations, `{}` for
        // byte sizes and counts.
        macro_rules! apply {
            ($src:expr => $dst:expr, $var:literal, $fmt:literal) => {
                if let Some(v) = $src {
                    $dst = v;
                    applied.push(format!(concat!($var, "=", $fmt), v));
                }
            };
        }

        let value_sync_max_response_size = env_config.value_sync_max_response_size;
        let value_sync = &mut self.config.value_sync;
        apply!(env_config.status_update_interval => value_sync.status_update_interval, "ARC_SYNC_STATUS_UPDATE_INTERVAL", "{:?}");
        apply!(env_config.value_sync_request_timeout => value_sync.request_timeout, "ARC_SYNC_REQUEST_TIMEOUT", "{:?}");
        apply!(env_config.value_sync_max_request_size => value_sync.max_request_size, "ARC_SYNC_MAX_REQUEST_SIZE", "{}");
        apply!(value_sync_max_response_size => value_sync.max_response_size, "ARC_SYNC_MAX_RESPONSE_SIZE", "{}");
        apply!(env_config.value_sync_parallel_requests => value_sync.parallel_requests, "ARC_SYNC_PARALLEL_REQUESTS", "{}");
        apply!(env_config.value_sync_inactive_threshold => value_sync.inactive_threshold, "ARC_SYNC_INACTIVE_THRESHOLD", "{:?}");
        apply!(env_config.value_sync_batch_size => value_sync.batch_size, "ARC_SYNC_BATCH_SIZE", "{}");
        apply!(env_config.value_sync_inbound_request_rate_limit_window => value_sync.inbound_request_rate_limit_window, "ARC_SYNC_INBOUND_RATE_LIMIT_WINDOW", "{:?}");
        apply!(env_config.value_sync_max_inbound_requests_per_window => value_sync.max_inbound_requests_per_window, "ARC_SYNC_MAX_INBOUND_REQUESTS_PER_WINDOW", "{}");
        apply!(env_config.value_sync_max_concurrent_inbound_requests => value_sync.max_concurrent_inbound_requests, "ARC_SYNC_MAX_CONCURRENT_INBOUND_REQUESTS", "{}");
        apply!(env_config.value_sync_max_pending_inbound_requests => value_sync.max_pending_inbound_requests, "ARC_SYNC_MAX_PENDING_INBOUND_REQUESTS", "{}");

        check_pending_proposals_bound(value_sync.parallel_requests, value_sync.batch_size)?;

        let consensus = &mut self.config.consensus;
        if let Some(max_response_size) = value_sync_max_response_size {
            consensus.p2p.rpc_max_size = max_response_size;
        }
        apply!(env_config.queue_capacity => consensus.queue_capacity, "ARC_CONSENSUS_QUEUE_CAPACITY", "{}");
        apply!(env_config.queue_per_height_capacity => consensus.queue_per_height_capacity, "ARC_CONSENSUS_QUEUE_PER_HEIGHT_CAPACITY", "{}");
        apply!(env_config.ephemeral_connection_timeout => consensus.p2p.discovery.ephemeral_connection_timeout, "ARC_DISCOVERY_EPHEMERAL_CONNECTION_TIMEOUT", "{:?}");

        // Only applies under remote signing; inside the branch `apply!` handles it.
        if let SigningConfig::Remote(ref mut cfg) = self.config.signing {
            apply!(env_config.remote_signing_timeout => cfg.timeout, "ARC_REMOTE_SIGNING_TIMEOUT", "{:?}");
        }

        if !applied.is_empty() {
            info!(overrides = ?applied, "Applied environment variable overrides to consensus config");
        }

        Ok(())
    }

    /// Must run after `resolve_chain_identity` and before the engine is started,
    /// so the overrides are observed when `self.config` is cloned into the engine.
    fn apply_chain_specific_config(&mut self, chain_id: ChainId) {
        let protocol_names = crate::hardcoded_config::consensus::p2p::protocol_names(chain_id);
        info!(
            ?chain_id,
            consensus = %protocol_names.consensus,
            sync = %protocol_names.sync,
            "Applying chain-specific libp2p protocol names",
        );
        self.config.consensus.p2p.protocol_names = protocol_names;
    }

    /// Checks whether the validator configured fee recipient is on the
    /// NativeCoinControl native-coin blocklist.
    /// If it is, returns an error, because the node should not start.
    async fn check_fee_recipient_not_blocklisted(&self, engine: &Engine) -> eyre::Result<()> {
        if !self.start_config.validator {
            return Ok(());
        }

        let fee_recipient = self
            .start_config
            .suggested_fee_recipient
            .ok_or_else(|| eyre::eyre!("a validator must have --suggested-fee-recipient set"))?;

        let is_blocklisted = engine
            .eth
            .is_address_blocklisted(fee_recipient, BlockId::latest())
            .await
            .map_err(|e| {
                eyre::Report::new(FeeRecipientBlocklistCheckFailed).wrap_err(format!(
                    "could not verify whether fee recipient \
                     {fee_recipient} is blocklisted; the execution-layer query on \
                     the NativeCoinControl native-coin (USDC) blocklist failed: {e:#}"
                ))
            })?;

        if is_blocklisted {
            return Err(eyre::Report::new(FeeRecipientBlocklisted {
                address: fee_recipient,
            })
            .wrap_err(format!(
                "fee recipient {fee_recipient} is blocklisted on the ARC \
                 NativeCoinControl native-coin (USDC) blocklist. \
                 A validator cannot propose blocks while its fee recipient is blocklisted. \
                 Set --suggested-fee-recipient to a non-blocklisted address, then restart."
            )));
        }

        Ok(())
    }

    fn apply_state_overrides(&self, state: &mut State) {
        if let Some(suggested_fee_recipient) = self.start_config.suggested_fee_recipient {
            state.set_suggested_fee_recipient(suggested_fee_recipient);
        }
    }

    #[cfg_attr(not(feature = "byzantine"), allow(unused_variables))]
    async fn start_consensus_engine(
        &self,
        ctx: ArcContext,
        identity: NodeIdentity,
        chain_id: ChainId,
    ) -> eyre::Result<(Channels<ArcContext>, EngineHandle)> {
        let wal_path = self.home_dir.join("wal").join("consensus.wal");

        if self.start_config.is_rpc_sync_mode() {
            // Use EngineBuilder with custom Network and Sync actors for RPC sync mode
            // Streaming will start when Sync actor receives first StartedHeight from Consensus
            self.start_rpc_sync_engine(ctx, identity, wal_path).await
        } else {
            let network_identity = if self.start_config.validator {
                self.create_network_identity_with_proof(&identity)
                    .await
                    .wrap_err("Failed to create network identity with validator proof")?
            } else {
                NetworkIdentity::new(identity.moniker.clone(), identity.p2p.keypair.clone(), None)
            };

            #[cfg(feature = "byzantine")]
            if let Some(byz_cfg) =
                permitted_byzantine_config(chain_id, self.config.byzantine.as_ref())?.cloned()
            {
                return self
                    .start_byzantine_engine(ctx, identity, network_identity, wal_path, byz_cfg)
                    .await;
            }

            let (channels, engine_handle) = malachitebft_app_channel::start_engine(
                ctx,
                self.config.clone(),
                WalContext::new(wal_path, WalCodec),
                NetworkContext::new(network_identity, NetCodec),
                ConsensusContext::from(identity.consensus),
                SyncContext::new(NetCodec),
                RequestContext::new(CONSENSUS_REQUEST_CHANNEL_SIZE),
            )
            .await
            .wrap_err("Failed to start consensus engine")?;

            Ok((channels, engine_handle))
        }
    }

    /// Start the consensus engine with Byzantine behavior enabled.
    ///
    /// Uses the `with_byzantine_network` builder method on `app-channel` to
    /// spawn the real network actor and wrap it with a `ByzantineNetworkProxy`
    /// that intercepts votes and proposals per [`ByzantineConfig`]. State-
    /// machine-layer attacks (`ignore_locks`, `force_precommit_nil`) are
    /// handled inside `ArcContext::new_prevote` / `new_precommit` when
    /// `ArcContext.byzantine` is set.
    #[cfg(feature = "byzantine")]
    async fn start_byzantine_engine(
        &self,
        ctx: ArcContext,
        identity: NodeIdentity,
        network_identity: NetworkIdentity,
        wal_path: std::path::PathBuf,
        byz_cfg: arc_consensus_types::config::ByzantineConfig,
    ) -> eyre::Result<(Channels<ArcContext>, EngineHandle)> {
        use arc_consensus_types::{Value, ValueId};
        use malachitebft_app_channel::{ByzantineContext, EngineBuilder};

        warn!(
            ?byz_cfg,
            "BYZANTINE: Starting node with Byzantine behavior enabled"
        );

        let address = identity.consensus.address();
        // Byzantine behaviour means producing signed messages, which needs a validator's signer.
        let signing_provider = identity
            .consensus
            .signing_provider()
            .cloned()
            .ok_or_else(|| eyre::eyre!("Byzantine mode requires a validator signing key"))?;

        // Conflicting value factory: flip the last byte of the block hash.
        let conflicting_value_fn: malachitebft_engine_byzantine::ConflictingValueFn<ArcContext> =
            Box::new(|original: &Value| {
                let mut hash = original.id().block_hash();
                let bytes = hash.as_mut_slice();
                bytes[31] ^= 0xFF;
                Value::new(hash)
            });

        // Conflicting vote value factory: flip the last byte of the id bytes;
        // nil votes are replaced with a zero id that still differs after flip.
        let conflicting_vote_value_fn: malachitebft_engine_byzantine::ConflictingVoteValueFn<
            ArcContext,
        > = Box::new(|original: Option<&ValueId>| match original {
            Some(id) => {
                let mut hash = id.block_hash();
                let bytes = hash.as_mut_slice();
                bytes[31] ^= 0xFF;
                ValueId::new(hash)
            }
            None => ValueId::new(Default::default()),
        });

        let (channels, engine_handle) = EngineBuilder::new(ctx, self.config.clone())
            .with_default_wal(WalContext::new(wal_path, WalCodec))
            .with_byzantine_network(ByzantineContext {
                identity: network_identity,
                codec: NetCodec,
                config: byz_cfg,
                signer: Box::new(signing_provider),
                address,
                conflicting_value_fn: Some(conflicting_value_fn),
                conflicting_vote_value_fn: Some(conflicting_vote_value_fn),
            })
            .await
            .wrap_err("Failed to install Byzantine network proxy")?
            .with_default_consensus(ConsensusContext::from(identity.consensus))
            .with_default_sync(SyncContext::new(NetCodec))
            .with_default_request(RequestContext::new(CONSENSUS_REQUEST_CHANNEL_SIZE))
            .build()
            .await
            .wrap_err("Failed to start Byzantine consensus engine")?;

        Ok((channels, engine_handle))
    }

    /// Create a NetworkIdentity with a signed validator proof.
    ///
    /// The validator proof binds the consensus public key to the libp2p peer ID,
    /// proving that the validator controls both keys.
    async fn create_network_identity_with_proof(
        &self,
        identity: &NodeIdentity,
    ) -> eyre::Result<NetworkIdentity> {
        let public_key_bytes = identity.consensus.public_key().as_bytes().to_vec();
        let peer_id_bytes = identity.p2p.keypair.public().to_peer_id().to_bytes();
        let address = identity.consensus.address().to_string();

        // Only a validator gets here, and a validator identity always carries a signer.
        let signing_provider = identity
            .consensus
            .signing_provider()
            .ok_or_else(|| eyre::eyre!("a validator must have a signing provider"))?;

        let proof_bytes = crate::validator_proof::create_validator_proof(
            signing_provider,
            public_key_bytes,
            peer_id_bytes,
            &address,
        )
        .await?;

        Ok(NetworkIdentity::new_validator(
            identity.moniker.clone(),
            identity.p2p.keypair.clone(),
            address,
            proof_bytes,
        ))
    }

    /// Start the consensus engine with RPC sync mode
    ///
    /// Uses custom Network and default Sync actors:
    /// - Network actor manages WebSocket subscriptions and handles fetch requests
    /// - Sync actor coordinates sync state
    async fn start_rpc_sync_engine(
        &self,
        ctx: ArcContext,
        identity: NodeIdentity,
        wal_path: std::path::PathBuf,
    ) -> eyre::Result<(Channels<ArcContext>, EngineHandle)> {
        use malachitebft_app_channel::EngineBuilder;

        info!("Starting consensus engine with RPC sync mode");

        // Spawn Network actor - manages WebSocket subscriptions and RPC fetching
        let (network_ref, network_tx) = crate::rpc_sync::spawn_rpc_network_actor(
            self.start_config.rpc_sync_endpoints.clone(),
            self.start_config.rpc_sync_stale_timeout,
        )
        .await?;

        // Build engine with custom network actor and default sync actor
        // The network actor handles WebSocket subscriptions and sends `NetworkEvent::Status`
        // It fetches blocks and certificates via RPC, sends `NetworkEvent::SyncResponse`
        let (channels, engine_handle) = EngineBuilder::new(ctx, self.config.clone())
            .with_default_wal(WalContext::new(wal_path, WalCodec))
            .with_custom_network(network_ref, network_tx)
            .with_default_sync(SyncContext::new(NetCodec))
            .with_default_consensus(ConsensusContext::from(identity.consensus))
            .with_default_request(RequestContext::new(CONSENSUS_REQUEST_CHANNEL_SIZE))
            .build()
            .await
            .wrap_err("Failed to start consensus engine with RPC sync")?;

        Ok((channels, engine_handle))
    }

    fn start_rpc_server(
        &self,
        channels: &Channels<ArcContext>,
        metrics: AppMetrics,
    ) -> (
        mpsc::Sender<AppRequest>,
        mpsc::Receiver<AppRequest>,
        Option<JoinHandle<()>>,
    ) {
        let (tx_rpc_req, rx_app_req) = mpsc::channel(APP_REQUEST_CHANNEL_SIZE);

        let rpc_handle = if self.config.rpc.enabled {
            let join_handle = tokio::spawn({
                let listen_addr = self.config.rpc.listen_addr;
                let admin_enabled = self.config.rpc.admin;
                let request_handle = channels.requests.clone();
                let net_request_handle = channels.net_requests.clone();
                let metrics = metrics.clone();
                crate::rpc::serve_with_metrics(
                    listen_addr,
                    request_handle,
                    tx_rpc_req.clone(),
                    net_request_handle,
                    admin_enabled,
                    metrics,
                )
            });
            Some(join_handle)
        } else {
            None
        };

        (tx_rpc_req, rx_app_req, rpc_handle)
    }

    async fn connect_to_execution_engine(&self) -> eyre::Result<Engine> {
        match self.start_config.engine_config() {
            Some(engine_config) => engine_config
                .connect()
                .await
                .wrap_err("Failed to connect to execution engine"),
            None => Err(eyre::eyre!(
                "No engine configuration provided. Both --eth-socket and \
                 --execution-socket are required to reach the execution layer."
            )),
        }
    }

    #[tracing::instrument(name = "node", skip_all, fields(moniker = %self.config.moniker))]
    pub async fn start(&mut self) -> eyre::Result<Handle> {
        // Read environment-based configuration once at startup
        let env_config = EnvConfig::from_env()?;

        // Apply config overrides from environment variables
        self.override_config_from_env(&env_config)?;

        // Setup node identity, uses ephemeral keys in follow mode (RPC sync mode))
        let identity = self.setup_node_identity().await?;

        let consensus_address = identity.consensus.address();
        let telemetry_signing_provider = identity.consensus.signing_provider().cloned();

        // Setup metrics
        let (app_metrics, db_metrics, process_metrics) = self.setup_metrics();

        // Connect to the execution engine and resolve consensus spec and genesis
        // hash. The EL may be restarting underneath us, so retry with a fresh
        // connection until it serves or the startup deadline elapses.
        let (engine, chain_id, genesis_block) = connect_and_resolve_chain_identity(
            || self.connect_to_execution_engine(),
            STARTUP_ENGINE_RESOLVE_TIMEOUT,
            STARTUP_ENGINE_RECONNECT_BACKOFF,
            env_config.genesis_file_path.as_deref(),
        )
        .await
        .wrap_err("Failed to resolve chain identity from execution engine")?;

        ensure_payload_v1_permitted(cfg!(feature = "payload-v1"), chain_id)?;
        self.apply_chain_specific_config(chain_id);
        self.check_fee_recipient_not_blocklisted(&engine).await?;

        let consensus_spec = ConsensusSpec::from(chain_id);

        // Resolve default follow endpoints when --follow is used without explicit endpoints
        self.start_config
            .resolve_default_rpc_sync_endpoints(chain_id.as_u64())
            .wrap_err("Failed to resolve default follow endpoints")?;

        // Configure Engine API version selection (V4 vs V5) based on the chainspec.
        // When ARC_GENESIS_FILE_PATH is set, parse the same genesis.json the EL uses
        // so that patched hardfork timestamps (e.g. nightly-upgrade) are picked up
        // correctly. Otherwise fall back to the static chainspec for the chain ID.
        if let Some(ref genesis_path) = env_config.genesis_file_path {
            engine
                .set_osaka_from_genesis_file(genesis_path)
                .wrap_err("Failed to configure Osaka activation from genesis file")?;
        } else {
            engine.set_osaka_from_chain_id(chain_id.as_u64());
        }

        info!(
            %chain_id,
            genesis_hash = %genesis_block.block_hash,
            genesis_timestamp = genesis_block.timestamp,
            "Resolved chain identity"
        );

        // Build the consensus context. When the byzantine feature is enabled
        // and the config opts in, attach a `ByzantineState` bundle so
        // `ArcContext::new_prevote` / `new_precommit` can intercept votes.
        #[cfg(feature = "byzantine")]
        let ctx = {
            let ctx = ArcContext::new();
            match permitted_byzantine_config(chain_id, self.config.byzantine.as_ref())? {
                Some(byz) => {
                    use arc_consensus_types::context::ByzantineState;
                    use std::sync::Arc;
                    let state = Arc::new(ByzantineState::new(
                        byz.ignore_locks.clone(),
                        byz.force_precommit_nil.clone(),
                        identity.consensus.address(),
                        byz.seed,
                    ));
                    ctx.with_byzantine(state)
                }
                None => ctx,
            }
        };
        #[cfg(not(feature = "byzantine"))]
        let ctx = ArcContext::new();

        // Open the store only after the execution engine is reachable: a startup failure
        // before this point must not leave the store without a quick-repair commit, which
        // would force a full database repair on the next start.
        let (store, store_monitor) = self
            .open_store(db_metrics, env_config.db_cache_size)
            .await?;

        // Initialize the application state with the resolved spec and genesis block
        // `ArcContext` is not `Copy` when the `byzantine` feature is enabled.
        #[allow(clippy::clone_on_copy)]
        let mut state = State::builder(ctx.clone())
            .identity(identity.consensus.clone())
            .store(store.clone())
            .config(self.config.clone())
            .env_config(env_config)
            .spec(consensus_spec)
            .genesis_block(genesis_block)
            .metrics(app_metrics)
            .build();

        // Apply any state overrides from the start configuration (e.g. suggested fee recipient)
        self.apply_state_overrides(&mut state);

        // Spawn the metrics server
        self.spawn_metrics_server(process_metrics, state.metrics());

        let telemetry_metrics = state.metrics().clone();

        // Start the consensus engine
        let (channels, engine_handle) =
            self.start_consensus_engine(ctx, identity, chain_id).await?;

        // Start the application RPC server
        let (tx_app_req, rx_app_req, rpc_handle) =
            self.start_rpc_server(&channels, state.metrics().clone());

        let tx_event = channels.events.clone();
        let cancel_token = CancellationToken::new();
        let graceful_shutdown = CancellationToken::new();

        // Watchdog: on unexpected EL IPC close, signal the run loop and cancel the app task;
        // the run loop performs the bounded Node stop and the process exit.
        let engine_for_watchdog = engine.clone();
        let (el_watchdog_tx, el_watchdog_rx) = oneshot::channel::<()>();
        tokio::spawn({
            let cancel_token = cancel_token.clone();
            async move {
                tokio::select! {
                    _ = engine_for_watchdog.wait_for_disconnect() => {
                        error!("EL IPC connection closed; shutting down");
                        // Signal before cancelling so the run loop observes the trigger before
                        // the app task exits, eliminating a try_recv race.
                        el_watchdog_tx.send(()).ok();
                        cancel_token.cancel();
                    }
                    _ = cancel_token.cancelled() => {}
                }
            }
        });

        // Shared volatile consensus snapshot: app publishes on every consensus
        // tick; RPC GetStatus and telemetry ValSet membership both subscribe.
        let (status_tx, status_rx) = watch::channel(state.status_snapshot());

        // Start call-home telemetry. Off unless configured; validator-only.
        // Shares the app cancellation token so it stops with the rest of the node.
        let telemetry = Arc::new(Mutex::new(
            crate::telemetry::spawn(
                &self.config.telemetry,
                telemetry_signing_provider.as_ref(),
                crate::telemetry::TelemetryDeps {
                    store: store.clone(),
                    metrics: telemetry_metrics,
                    tx_consensus_req: channels.requests.clone(),
                    tx_network_req: channels.net_requests.clone(),
                    tx_app_req: tx_app_req.clone(),
                    status_rx: status_rx.clone(),
                    metrics_listen_addr: self.config.metrics.listen_addr,
                    config_snapshot: crate::telemetry::build_config_snapshot(&self.config),
                    identity: crate::telemetry::SenderIdentity {
                        consensus_address,
                        chain_id: chain_id.as_u64(),
                    },
                },
                cancel_token.clone(),
            )
            .await?,
        ));

        // Start the application task
        let safety_hang = engine_handle.safety_hang.clone();
        let app_handle = tokio::spawn({
            let cancel_token = cancel_token.clone();
            let graceful_shutdown = graceful_shutdown.clone();
            crate::app::run(
                state,
                channels,
                engine,
                rx_app_req,
                status_tx,
                cancel_token,
                graceful_shutdown,
                safety_hang,
            )
        });

        // Start the pprof server if enabled
        if let Some(pprof_bind_address) = self.start_config.pprof_bind_address {
            spawn_pprof_server(pprof_bind_address, self.start_config.pprof_heap_prof);
        }

        Ok(Handle {
            app: app_handle,
            rpc: rpc_handle,
            engine: engine_handle,
            store_monitor,
            tx_event,
            store,
            cancel_token,
            graceful_shutdown,
            el_watchdog_triggered: el_watchdog_rx,
            telemetry: Arc::clone(&telemetry),
            _tx_app_req: tx_app_req,
        })
    }

    pub async fn run(mut self) -> eyre::Result<()> {
        if self.start_config.is_rpc_sync_mode() {
            info!("Running in RPC sync mode");
        }

        // Start the application
        let mut handles = match self.start().await {
            Ok(handles) => handles,
            Err(e) => return Err(handle_startup_failure(e).await),
        };

        // Wait for whichever comes first: the application finishing, or SIGTERM. Both
        // shutdown paths tear down and exit from here, on the task the runtime is driving,
        // so the teardown completes before the process exits.
        let result = match await_shutdown_trigger(&mut handles.app, wait_for_termination()).await {
            ShutdownTrigger::Sigterm => {
                warn!("Received SIGTERM, shutting down...");
                force_exit_on_repeat_sigterm();

                sigterm_teardown(
                    handles.engine.actor.stop_and_wait(
                        Some("Received SIGTERM signal".to_string()),
                        Some(NODE_STOP_TIMEOUT),
                    ),
                    &mut handles.app,
                    &handles.cancel_token,
                    &handles.graceful_shutdown,
                    || handles.store.savepoint(),
                    take_telemetry_handle(&handles.telemetry),
                )
                .await;
                std::process::exit(SIGTERM_EXIT_CODE);
            }
            ShutdownTrigger::AppFinished(result) => result,
        };

        // EL IPC closed: stop the Node actor with a bounded timeout, then exit non-zero so
        // the orchestrator restarts the container.
        if handles.el_watchdog_triggered.try_recv().is_ok() {
            stop_node_and_teardown(
                handles.engine.actor.stop_and_wait(
                    Some("EL IPC connection closed".to_string()),
                    Some(NODE_STOP_TIMEOUT),
                ),
                &handles.cancel_token,
                &handles.graceful_shutdown,
            )
            .await;
            drain_before_exit(
                || handles.store.savepoint(),
                take_telemetry_handle(&handles.telemetry),
            )
            .await;
            std::process::exit(EL_IPC_SHUTDOWN_EXIT_CODE);
        }

        if let Err(e) = &result {
            // The application halted deliberately (reached a configured height, hit
            // a chain anomaly such as a Valid->Invalid verdict flip, or the engine
            // hung on a safety failure): stop the consensus engine and wait
            // indefinitely for a termination signal.
            if let Some(halt) = e.downcast_ref::<HaltAndWait>() {
                warn!(reason = %halt.reason, "Node halted, stopping consensus...");

                // Stop the consensus engine
                handles
                    .engine
                    .actor
                    .stop_and_wait(Some(format!("Node halted: {}", halt.reason)), None)
                    .await?;

                // Create a database savepoint ensuring no repair is needed on restart
                handles.store.savepoint();

                info!("Node stopped, waiting for termination signal...");
                wait_for_termination().await;
                std::process::exit(SIGTERM_EXIT_CODE);
            }
        }

        result
    }
}

/// Exit code for an EL IPC-triggered shutdown. Non-zero so the orchestrator restarts the
/// container.
const EL_IPC_SHUTDOWN_EXIT_CODE: i32 = 1;

/// Exit code for a SIGTERM-triggered shutdown that completed, matching the execution layer.
const SIGTERM_EXIT_CODE: i32 = 0;

/// Exit code when a repeat SIGTERM cuts the shutdown short: 143 = 128 + SIGTERM (15), the
/// conventional exit status for a process terminated by SIGTERM.
const FORCED_SIGTERM_EXIT_CODE: i32 = 143;

/// Grace period for in-flight tasks to finish after teardown, before the process exits.
const SHUTDOWN_DRAIN_DELAY: Duration = Duration::from_millis(500);

/// Bounded wait for the consensus Node actor to stop during shutdown.
const NODE_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounded wait for the telemetry sender task after cancellation.
const TELEMETRY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Stops the Node, waits for the application loop to return, then persists the savepoint and
/// drains. The caller exits the process afterwards.
async fn sigterm_teardown<E: std::fmt::Display>(
    stop_node: impl std::future::Future<Output = Result<(), E>>,
    app: &mut JoinHandle<eyre::Result<()>>,
    cancel_token: &CancellationToken,
    graceful_shutdown: &CancellationToken,
    savepoint: impl FnOnce(),
    telemetry: Option<JoinHandle<()>>,
) {
    stop_node_and_teardown(stop_node, cancel_token, graceful_shutdown).await;
    // The application loop logs its own outcome.
    let _ = app.await;
    drain_before_exit(savepoint, telemetry).await;
}

/// Take the telemetry join handle for shutdown (at most once).
fn take_telemetry_handle(telemetry: &Arc<Mutex<Option<JoinHandle<()>>>>) -> Option<JoinHandle<()>> {
    telemetry.lock().ok()?.take()
}

/// Wait for the telemetry sender to exit after its cancellation token fires.
async fn await_telemetry_shutdown(telemetry: Option<JoinHandle<()>>) {
    let Some(handle) = telemetry else {
        return;
    };

    match tokio::time::timeout(TELEMETRY_SHUTDOWN_TIMEOUT, handle).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!(error = ?e, "telemetry sender task panicked during shutdown"),
        Err(_) => warn!(
            timeout_secs = TELEMETRY_SHUTDOWN_TIMEOUT.as_secs(),
            "telemetry sender did not finish within shutdown timeout"
        ),
    }
}

/// Stops the consensus Node actor, then cancels the application loop. The loop returns after
/// its current message, or once its shutdown grace runs out.
///
/// Marks the shutdown as graceful before stopping the Node so the application treats the
/// consensus channel closing as a clean exit. Awaiting the Node stop first lets ractor
/// hard-kill the children (consensus, host, network, wal, sync) in order, so in-flight
/// effects never fail on a torn-down sibling. Teardown proceeds even when the Node stop
/// fails, so a stalled child cannot block shutdown.
async fn stop_node_and_teardown<E: std::fmt::Display>(
    stop_node: impl std::future::Future<Output = Result<(), E>>,
    cancel_token: &CancellationToken,
    graceful_shutdown: &CancellationToken,
) {
    graceful_shutdown.cancel();

    if let Err(e) = stop_node.await {
        warn!(%e, "Failed to stop the node gracefully");
    }

    cancel_token.cancel();
}

/// Persists a database savepoint, then gives in-flight tasks a brief moment to finish
/// before the caller exits the process.
///
/// The savepoint runs through a callback to keep this decoupled from the store. Callers
/// invoke [`std::process::exit`] afterwards; the explicit exit bounds shutdown time even
/// if a `Drop` implementation stalls during teardown.
async fn drain_before_exit(savepoint: impl FnOnce(), telemetry: Option<JoinHandle<()>>) {
    savepoint();

    await_telemetry_shutdown(telemetry).await;

    info!("Waiting for all tasks to finish...");
    tokio::time::sleep(SHUTDOWN_DRAIN_DELAY).await;
    info!("Shutdown complete, exiting");
}

/// Returns the Byzantine configuration to apply, rejecting active fault injection on
/// chains not designated for development.
///
/// `Ok(None)` covers both an absent flag and a configuration whose triggers are all
/// inert. Both fault-injection entry points derive their configuration from this
/// function — the `ByzantineState` attached to [`ArcContext`] and the Byzantine network
/// proxy in `start_byzantine_engine` — so neither can be reached with an unchecked
/// value, independently of the order in which they run.
#[cfg(feature = "byzantine")]
fn permitted_byzantine_config(
    chain_id: ChainId,
    byzantine: Option<&arc_consensus_types::ByzantineConfig>,
) -> eyre::Result<Option<&arc_consensus_types::ByzantineConfig>> {
    let Some(byzantine) = byzantine.filter(|byz| byz.is_active()) else {
        return Ok(None);
    };

    match chain_id {
        ChainId::Localdev | ChainId::Devnet => Ok(Some(byzantine)),
        ChainId::Mainnet | ChainId::Testnet => eyre::bail!(
            "Active Byzantine configuration is not permitted on chain {chain_id}; \
             fault injection is restricted to chains {} and {}",
            ChainId::Localdev,
            ChainId::Devnet,
        ),
    }
}

/// Refuses to run a `payload-v1` build on a chain not designated for development.
///
/// No production chain schedules the V1 header yet, so such a node forks itself off the network.
fn ensure_payload_v1_permitted(payload_v1: bool, chain_id: ChainId) -> eyre::Result<()> {
    if !payload_v1 {
        return Ok(());
    }
    match chain_id {
        ChainId::Localdev | ChainId::Devnet => Ok(()),
        ChainId::Mainnet | ChainId::Testnet => eyre::bail!(
            "This build has the payload-v1 feature, which is not permitted on chain {chain_id}; \
             V1 headers are restricted to chains {} and {}",
            ChainId::Localdev,
            ChainId::Devnet,
        ),
    }
}

/// Query the execution engine for the chain ID and genesis block.
///
/// Used during node startup to compute the initial network ID and to configure the
/// consensus state with the genesis block's hash and timestamp.
///
/// `genesis_file` is the EL's own genesis JSON, used to recover genesis when the EL
/// has pruned it. See [`resolve_genesis_block`].
async fn resolve_chain_identity(
    engine: &Engine,
    genesis_file: Option<&str>,
) -> eyre::Result<(ChainId, ExecutionBlock)> {
    let eth_chain_id = engine
        .eth
        .get_chain_id()
        .await
        .wrap_err("Failed to get chain ID from execution engine")?;

    let chain_id: ChainId = eth_chain_id
        .parse()
        .wrap_err("Invalid chain ID from execution engine")?;

    let genesis_block = resolve_genesis_block(engine.eth.as_ref(), chain_id.as_u64(), genesis_file)
        .await
        .wrap_err("Failed to resolve the genesis block")?;

    Ok((chain_id, genesis_block))
}

/// Connect to the execution engine and resolve chain identity, retrying with a fresh
/// connection until the engine serves or `deadline` elapses.
///
/// Each attempt rebuilds the connection via `connect` to cover the case where
/// the EL is restarting and the IPC socket is not yet available.
async fn connect_and_resolve_chain_identity<C, F>(
    connect: C,
    deadline: Duration,
    backoff: Duration,
    genesis_file: Option<&str>,
) -> eyre::Result<(Engine, ChainId, ExecutionBlock)>
where
    C: Fn() -> F,
    F: std::future::Future<Output = eyre::Result<Engine>>,
{
    // Kept across attempts so the deadline error can name the last real failure.
    let mut last_error: Option<eyre::Report> = None;

    let resolved = tokio::time::timeout(deadline, async {
        loop {
            let engine = connect().await?;
            match resolve_chain_identity(&engine, genesis_file).await {
                Ok((chain_id, genesis_block)) => {
                    return Ok::<_, eyre::Report>((engine, chain_id, genesis_block));
                }
                // A genesis the node cannot rebuild is a configuration error, not a
                // slow EL. Returning it unmarked stops the node for an operator
                // instead of letting the orchestrator restart it every 30s.
                Err(e) if arc_eth_engine::genesis::is_recovery_failure(&e) => return Err(e),
                Err(e) => {
                    warn!("Failed to resolve chain identity, retrying: {e:?}");
                    last_error = Some(e);
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    })
    .await;

    match resolved {
        Ok(result) => result,
        Err(_) => {
            let marked = eyre::Report::new(ExecutionEngineUnreachable);
            let reported = match last_error {
                Some(cause) => marked.wrap_err(format!("last attempt failed: {cause:#}")),
                None => marked,
            };
            Err(reported.wrap_err(format!("execution engine unreachable after {deadline:?}")))
        }
    }
}

/// Whether a startup error was caused by the execution engine being unreachable
/// past the resolution deadline (a transient, restart-recoverable condition). Walks
/// the error chain so the marker is found beneath the context layers added on the
/// way up through `start`/`run`.
fn is_execution_engine_unreachable(err: &eyre::Report) -> bool {
    err.chain()
        .any(|cause| cause.is::<ExecutionEngineUnreachable>())
}

/// Whether a startup error was caused by the configured fee recipient being on
/// the native-coin blocklist. Walks the error chain since the marker sits beneath
/// the context layers added on the way up through `start`/`run`.
fn is_fee_recipient_blocklisted(err: &eyre::Report) -> bool {
    err.chain()
        .any(|cause| cause.is::<FeeRecipientBlocklisted>())
}

/// Whether a startup error was caused by the fee-recipient blocklist query
/// failing to complete, as opposed to confirming a blocklisted address.
fn is_fee_recipient_blocklist_check_failed(err: &eyre::Report) -> bool {
    err.chain()
        .any(|cause| cause.is::<FeeRecipientBlocklistCheckFailed>())
}

/// What ended the application's run, and so which shutdown the caller performs.
enum ShutdownTrigger {
    /// The application loop returned on its own.
    AppFinished(eyre::Result<()>),
    /// SIGTERM arrived while the application loop was still running.
    Sigterm,
}

/// Resolves as soon as either the application loop finishes or SIGTERM arrives.
///
/// SIGTERM is polled first so an operator-initiated stop still owns the exit code when the
/// loop finishes in the same moment. That precedence extends to the EL-IPC and
/// halt-and-wait exits a finished result would otherwise select: an operator who asked the
/// node to stop gets a clean exit rather than the EL-IPC restart status.
///
/// A loop that panicked is reported as [`ShutdownTrigger::AppFinished`] carrying the join
/// failure, so every outcome of the join reaches the caller's shutdown handling.
async fn await_shutdown_trigger(
    app: impl std::future::Future<Output = Result<eyre::Result<()>, tokio::task::JoinError>>,
    sigterm: impl std::future::Future<Output = ()>,
) -> ShutdownTrigger {
    tokio::select! {
        biased;

        () = sigterm => ShutdownTrigger::Sigterm,
        joined = app => ShutdownTrigger::AppFinished(joined.unwrap_or_else(|e| Err(e.into()))),
    }
}

/// Exits on the next SIGTERM, keeping the process interruptible while a shutdown is
/// already under way.
///
/// The stream is registered after the first signal was delivered, so it observes only
/// later ones.
fn force_exit_on_repeat_sigterm() {
    tokio::spawn(async {
        wait_for_termination().await;
        warn!("Received second SIGTERM, forcing exit");
        std::process::exit(FORCED_SIGTERM_EXIT_CODE);
    });
}

/// Logs a startup failure and returns the error for the caller to exit with, or parks
/// until SIGTERM and exits when the failure calls for parking.
async fn handle_startup_failure(error: eyre::Report) -> eyre::Report {
    let startup_error = error.wrap_err("Node failed to start");
    error!("{startup_error:?}");

    if is_execution_engine_unreachable(&startup_error) {
        error!("Execution engine unreachable during startup. Exiting...");
        return startup_error;
    }

    if is_fee_recipient_blocklisted(&startup_error)
        || is_fee_recipient_blocklist_check_failed(&startup_error)
    {
        error!("Fee-recipient startup guard failed; exiting non-zero");
        return startup_error;
    }

    let class = signer_startup_failure_class(&startup_error);

    match class {
        Some(SignerFailureClass::Watermark) => error!(
            "Remote signer gave a watermark answer at startup, which signs \
             nothing watermarked. Treating as a defect: exiting rather than \
             parking."
        ),
        Some(SignerFailureClass::Transient) => error!(
            "Transient remote-signer failure at startup; exiting non-zero so \
             the supervisor can restart the node"
        ),
        Some(SignerFailureClass::Permanent) | None => {
            error!("Manual intervention required! Waiting for termination signal (SIGTERM)...")
        }
    }

    match startup_action(class) {
        StartupAction::Exit => startup_error,
        StartupAction::Park => {
            wait_for_termination().await;
            std::process::exit(SIGTERM_EXIT_CODE);
        }
    }
}

/// The action class of the most proximate [`RemoteSigningError`] in the chain, or
/// `None` when the startup failure did not come from the signer.
///
/// Walks the chain because the error is wrapped on the way up through
/// `consensus_identity` and `run`.
fn signer_startup_failure_class(error: &eyre::Report) -> Option<SignerFailureClass> {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<RemoteSigningError>())
        .map(RemoteSigningError::classify)
        .next()
}

/// What a startup failure should make the process do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupAction {
    /// Exit non-zero so the supervisor restarts the node.
    Exit,
    /// Stay alive until SIGTERM, so no liveness policy restarts us.
    Park,
}

/// Decide exit-vs-park for a startup failure class.
///
/// Exhaustive over [`SignerFailureClass`] on purpose: a chain of `if`s would send
/// an unrecognized class to the `else`, and here that is *park* — a node taken
/// offline with no supervisor restart, which is the worst default available.
///
/// Takes the class rather than the error so the caller classifies once and drives
/// both the log and the action from the same value: a new class then cannot acquire
/// an action without also acquiring a message.
fn startup_action(class: Option<SignerFailureClass>) -> StartupAction {
    match class {
        // Startup signs nothing watermarked, so a watermark answer here is a defect
        // rather than a failover condition. Exit so it is loud.
        Some(SignerFailureClass::Watermark) => StartupAction::Exit,

        // Recoverable: exit non-zero so the supervisor restarts us, mirroring the EL
        // IPC watchdog, rather than parking alive-but-idle where a process-liveness
        // restart policy never fires.
        Some(SignerFailureClass::Transient) => StartupAction::Exit,

        // Permanent signer errors and every non-signer startup failure park:
        // restart-looping on those is futile.
        Some(SignerFailureClass::Permanent) | None => StartupAction::Park,
    }
}

/// Wait for a termination signal (SIGTERM on Unix)
async fn wait_for_termination() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("inside Tokio runtime");
        sigterm.recv().await;
    }

    #[cfg(not(unix))]
    {
        // On non-Unix systems, we simply wait indefinitely
        futures::future::pending::<()>().await;
    }
}

#[cfg(feature = "pprof")]
fn spawn_pprof_server(bind_address: std::net::SocketAddr, heap_prof: bool) {
    if heap_prof {
        // SAFETY: writing a bool to a well-known jemalloc mallctl key.
        if let Err(e) = unsafe { tikv_jemalloc_ctl::raw::write(b"prof.active\0", true) } {
            tracing::error!(error = %e, "failed to activate jemalloc heap profiling; /debug/pprof/allocs will return empty profiles");
        } else {
            tracing::info!("jemalloc heap profiling activated");
        }
    }

    tokio::spawn(async move {
        if let Err(e) =
            pprof_hyper_server::serve(bind_address, pprof_hyper_server::Config::default()).await
        {
            tracing::error!(error = %e, "pprof server failed to start");
        }
    });
}

#[cfg(not(feature = "pprof"))]
fn spawn_pprof_server(_bind_address: std::net::SocketAddr, _heap_prof: bool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_signer::local::LocalSigningProvider;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use arc_eth_engine::errors::EngineApiRpcError;
    use arc_eth_engine::mocks::{MockEngineAPI, MockEthereumAPI};
    use arc_shared::chain_ids::{LOCALDEV_CHAIN_ID, TESTNET_CHAIN_ID};
    use eyre::Report;
    use tempfile::tempdir;

    /// Minimal genesis block for mock execution engines.
    fn mock_genesis_block() -> ExecutionBlock {
        ExecutionBlock {
            block_hash: Default::default(),
            block_number: 0,
            parent_hash: Default::default(),
            timestamp: 0,
        }
    }

    fn app_for_blocklist_check(start_config: StartConfig) -> App {
        App::new(
            Config {
                moniker: "test-node".into(),
                ..Default::default()
            },
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/unused.key"),
            start_config,
        )
    }

    #[tokio::test]
    async fn blocklisted_fee_recipient_is_rejected() {
        let fee_recipient = Address::new([1_u8; 20]);
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted()
            .withf(move |address, block| *address == fee_recipient && *block == BlockId::latest())
            .returning(|_, _| Ok(true));
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let app = app_for_blocklist_check(StartConfig {
            validator: true,
            suggested_fee_recipient: Some(fee_recipient),
            ..Default::default()
        });

        let err = app
            .check_fee_recipient_not_blocklisted(&engine)
            .await
            .expect_err("blocklisted fee recipient must be rejected");

        assert!(is_fee_recipient_blocklisted(&err));
        assert!(!is_execution_engine_unreachable(&err));
        let message = format!("{err:#}");
        assert!(message.contains(&fee_recipient.to_string()));
        assert!(message.contains("native-coin"));
        assert!(message.contains("--suggested-fee-recipient"));
    }

    #[tokio::test]
    async fn non_blocklisted_fee_recipient_is_accepted() {
        let fee_recipient = Address::new([2_u8; 20]);
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted()
            .withf(move |address, block| *address == fee_recipient && *block == BlockId::latest())
            .returning(|_, _| Ok(false));
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let app = app_for_blocklist_check(StartConfig {
            validator: true,
            suggested_fee_recipient: Some(fee_recipient),
            ..Default::default()
        });

        assert!(app
            .check_fee_recipient_not_blocklisted(&engine)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn non_validator_skips_fee_recipient_blocklist_check() {
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted().times(0);
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let app = app_for_blocklist_check(StartConfig {
            validator: false,
            suggested_fee_recipient: Some(Address::new([3_u8; 20])),
            ..Default::default()
        });

        assert!(app
            .check_fee_recipient_not_blocklisted(&engine)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn fee_recipient_blocklist_query_failure_is_classified() {
        let fee_recipient = Address::new([4_u8; 20]);
        let mut eth = MockEthereumAPI::new();
        eth.expect_is_address_blocklisted()
            .withf(move |address, block| *address == fee_recipient && *block == BlockId::latest())
            .returning(|_, _| Err(eyre::eyre!("eth_call failed")));
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));
        let app = app_for_blocklist_check(StartConfig {
            validator: true,
            suggested_fee_recipient: Some(fee_recipient),
            ..Default::default()
        });

        let err = app
            .check_fee_recipient_not_blocklisted(&engine)
            .await
            .expect_err("query failure must fail startup");

        assert!(is_fee_recipient_blocklist_check_failed(&err));
        assert!(!is_fee_recipient_blocklisted(&err));
        assert!(!is_execution_engine_unreachable(&err));
        assert!(format!("{err:#}").contains("eth_call failed"));
    }

    #[test]
    fn fee_recipient_startup_errors_are_classified_by_marker() {
        let address = Address::new([1_u8; 20]);
        let blocklisted =
            eyre::Report::new(FeeRecipientBlocklisted { address }).wrap_err("Node failed to start");
        assert!(is_fee_recipient_blocklisted(&blocklisted));
        assert!(!is_fee_recipient_blocklist_check_failed(&blocklisted));
        assert!(!is_execution_engine_unreachable(&blocklisted));

        let check_failed =
            eyre::Report::new(FeeRecipientBlocklistCheckFailed).wrap_err("Node failed to start");
        assert!(is_fee_recipient_blocklist_check_failed(&check_failed));
        assert!(!is_fee_recipient_blocklisted(&check_failed));
        assert!(!is_execution_engine_unreachable(&check_failed));

        let other = eyre::eyre!("some error").wrap_err("Node failed to start");
        assert!(!is_fee_recipient_blocklisted(&other));
        assert!(!is_fee_recipient_blocklist_check_failed(&other));
    }

    #[test]
    fn check_pending_proposals_bound_accepts_normal_values() {
        assert!(check_pending_proposals_bound(5, 10).is_ok());
        assert!(check_pending_proposals_bound(1, 1).is_ok());
    }

    #[test]
    fn value_sync_max_response_size_override_updates_transport_limit() {
        let mut app = test_app(PathBuf::from("unused.key"), false);
        let max_response_size = ByteSize::mib(20);
        let env_config = EnvConfig {
            value_sync_max_response_size: Some(max_response_size),
            ..Default::default()
        };

        app.override_config_from_env(&env_config).unwrap();

        assert_eq!(app.config.value_sync.max_response_size, max_response_size);
        assert_eq!(app.config.consensus.p2p.rpc_max_size, max_response_size);
    }

    #[test]
    fn value_sync_inbound_limit_overrides_update_value_sync_config() {
        let mut app = test_app(PathBuf::from("unused.key"), false);
        let env_config = EnvConfig {
            value_sync_inbound_request_rate_limit_window: Some(Duration::from_secs(30)),
            value_sync_max_inbound_requests_per_window: Some(500),
            value_sync_max_concurrent_inbound_requests: Some(8),
            value_sync_max_pending_inbound_requests: Some(256),
            ..Default::default()
        };

        app.override_config_from_env(&env_config).unwrap();

        let value_sync = &app.config.value_sync;
        assert_eq!(
            value_sync.inbound_request_rate_limit_window,
            Duration::from_secs(30)
        );
        assert_eq!(value_sync.max_inbound_requests_per_window, 500);
        assert_eq!(value_sync.max_concurrent_inbound_requests, 8);
        assert_eq!(value_sync.max_pending_inbound_requests, 256);
    }

    mod payload_v1_chain_guard {
        use super::*;

        #[test]
        fn payload_v1_build_is_refused_on_production_chains() {
            for chain_id in [ChainId::Mainnet, ChainId::Testnet] {
                let msg = ensure_payload_v1_permitted(true, chain_id)
                    .expect_err("a payload-v1 build must be refused")
                    .to_string();
                assert!(msg.contains("not permitted"), "unexpected error: {msg}");
                assert!(
                    msg.contains(&chain_id.to_string()),
                    "error must name the refused chain: {msg}"
                );
            }
        }

        #[test]
        fn payload_v1_build_runs_on_development_chains() {
            for chain_id in [ChainId::Localdev, ChainId::Devnet] {
                ensure_payload_v1_permitted(true, chain_id)
                    .expect("development chains permit payload-v1");
            }
        }

        #[test]
        fn build_without_payload_v1_runs_on_every_chain() {
            for chain_id in [
                ChainId::Mainnet,
                ChainId::Testnet,
                ChainId::Devnet,
                ChainId::Localdev,
            ] {
                ensure_payload_v1_permitted(false, chain_id)
                    .expect("a build without payload-v1 runs anywhere");
            }
        }
    }

    #[cfg(feature = "byzantine")]
    mod byzantine_chain_guard {
        use super::*;
        use arc_consensus_types::{ByzantineConfig, ByzantineTrigger};

        fn active_config() -> ByzantineConfig {
            ByzantineConfig::new(Some(42)).with_drop_votes(ByzantineTrigger::Always)
        }

        #[test]
        fn active_config_is_rejected_on_production_chains() {
            for chain_id in [ChainId::Mainnet, ChainId::Testnet] {
                let err = permitted_byzantine_config(chain_id, Some(&active_config()))
                    .expect_err("active fault injection must be rejected");
                let msg = err.to_string();
                assert!(msg.contains("not permitted"), "unexpected error: {msg}");
                assert!(
                    msg.contains(&chain_id.to_string()),
                    "error must name the rejected chain: {msg}"
                );
            }
        }

        #[test]
        fn active_config_is_applied_on_development_chains() {
            let active = active_config();

            for chain_id in [ChainId::Localdev, ChainId::Devnet] {
                let permitted = permitted_byzantine_config(chain_id, Some(&active))
                    .expect("development chains permit fault injection");
                assert_eq!(permitted, Some(&active));
            }
        }

        /// The engine builder receives the node's real signing provider, so the chain
        /// check has to reject before `start_consensus_engine` reaches it.
        #[tokio::test]
        async fn start_consensus_engine_rejects_active_config_on_production_chains() {
            let dir = tempdir().unwrap();
            let (key_path, _) = write_key_file(dir.path());

            let mut app = test_app(key_path, false);
            app.config.byzantine = Some(active_config());
            let identity = app.setup_node_identity().await.unwrap();

            let Err(err) = app
                .start_consensus_engine(ArcContext::new(), identity, ChainId::Mainnet)
                .await
            else {
                panic!("active fault injection must be rejected before the engine starts");
            };

            assert!(
                err.to_string().contains("not permitted"),
                "unexpected error: {err}"
            );
        }

        #[test]
        fn inert_config_is_not_applied_on_any_chain() {
            let inert = ByzantineConfig::new(None);
            assert!(!inert.is_active());

            for chain_id in [
                ChainId::Mainnet,
                ChainId::Testnet,
                ChainId::Devnet,
                ChainId::Localdev,
            ] {
                assert_eq!(
                    permitted_byzantine_config(chain_id, Some(&inert)).expect("inert is accepted"),
                    None
                );
                assert_eq!(
                    permitted_byzantine_config(chain_id, None).expect("absent is accepted"),
                    None
                );
            }
        }
    }

    #[tokio::test]
    async fn stop_node_and_teardown_stops_node_before_tearing_down_app() {
        let cancel_token = CancellationToken::new();
        let graceful_shutdown = CancellationToken::new();

        let stop_node = {
            let cancel_token = cancel_token.clone();
            let graceful_shutdown = graceful_shutdown.clone();
            async move {
                // The shutdown is marked graceful and the application loop is still live
                // while the Node is being stopped.
                assert!(graceful_shutdown.is_cancelled());
                assert!(!cancel_token.is_cancelled());
                Ok::<(), std::convert::Infallible>(())
            }
        };

        stop_node_and_teardown(stop_node, &cancel_token, &graceful_shutdown).await;

        assert!(graceful_shutdown.is_cancelled());
        assert!(cancel_token.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn drain_before_exit_persists_savepoint_then_drains() {
        let saved = std::cell::Cell::new(false);

        drain_before_exit(|| saved.set(true), None).await;

        assert!(saved.get());
    }

    #[tokio::test]
    async fn stop_node_and_teardown_tears_down_when_node_stop_fails() {
        let cancel_token = CancellationToken::new();
        let graceful_shutdown = CancellationToken::new();

        let stop_node = async { Err::<(), &str>("node stop timed out") };

        stop_node_and_teardown(stop_node, &cancel_token, &graceful_shutdown).await;

        assert!(graceful_shutdown.is_cancelled());
        assert!(cancel_token.is_cancelled());
    }

    #[tokio::test]
    async fn sigterm_ends_the_wait_while_the_application_is_still_running() {
        let app = std::future::pending::<Result<eyre::Result<()>, tokio::task::JoinError>>();

        let trigger = await_shutdown_trigger(app, std::future::ready(())).await;

        assert!(matches!(trigger, ShutdownTrigger::Sigterm));
    }

    /// Both sources are ready at once, pinning which one owns the exit code.
    #[tokio::test]
    async fn sigterm_owns_the_shutdown_when_the_application_finishes_at_the_same_moment() {
        let app = std::future::ready(Ok(Ok(())));

        let trigger = await_shutdown_trigger(app, std::future::ready(())).await;

        assert!(matches!(trigger, ShutdownTrigger::Sigterm));
    }

    #[tokio::test]
    async fn a_finished_application_reports_a_clean_run() {
        let app = std::future::ready(Ok(Ok(())));

        let trigger = await_shutdown_trigger(app, std::future::pending()).await;

        let ShutdownTrigger::AppFinished(result) = trigger else {
            panic!("expected the application result to be reported");
        };
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_finished_application_reports_its_own_failure() {
        let app = std::future::ready(Ok(Err(eyre::eyre!("halted at height 42"))));

        let trigger = await_shutdown_trigger(app, std::future::pending()).await;

        let ShutdownTrigger::AppFinished(result) = trigger else {
            panic!("expected the application result to be reported");
        };
        assert_eq!(result.unwrap_err().to_string(), "halted at height 42");
    }

    #[tokio::test]
    async fn a_panicking_application_reports_the_join_failure_as_its_result() {
        let app: JoinHandle<eyre::Result<()>> =
            tokio::spawn(async { panic!("application task panicked") });

        let trigger = await_shutdown_trigger(app, std::future::pending()).await;

        let ShutdownTrigger::AppFinished(result) = trigger else {
            panic!("expected the join failure to be reported as the application result");
        };
        assert!(result.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn sigterm_teardown_savepoints_only_after_the_application_loop_returns() {
        let cancel_token = CancellationToken::new();
        let loop_returned = Arc::new(AtomicBool::new(false));
        let mut app: JoinHandle<eyre::Result<()>> = tokio::spawn({
            let cancel_token = cancel_token.clone();
            let loop_returned = Arc::clone(&loop_returned);
            async move {
                cancel_token.cancelled().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                loop_returned.store(true, Ordering::SeqCst);
                Ok(())
            }
        });
        let savepoint_saw_loop_returned = std::cell::Cell::new(None);

        sigterm_teardown(
            std::future::ready(Ok::<(), String>(())),
            &mut app,
            &cancel_token,
            &CancellationToken::new(),
            || savepoint_saw_loop_returned.set(Some(loop_returned.load(Ordering::SeqCst))),
            None,
        )
        .await;

        assert_eq!(
            savepoint_saw_loop_returned.get(),
            Some(true),
            "the savepoint must run only after the application loop returns"
        );
    }

    #[test]
    fn check_pending_proposals_bound_rejects_overflow() {
        let err = check_pending_proposals_bound(usize::MAX, 2).unwrap_err();
        assert!(err.to_string().contains("overflows usize"));
    }

    #[test]
    fn transient_signer_startup_error_exits_through_wrap_chain() {
        // Mirrors the real startup chain: a transient RemoteSigningError wrapped by
        // consensus_identity and again by run().
        let err = eyre::Report::new(RemoteSigningError::ServiceUnavailable("down".into()))
            .wrap_err("Failed to create remote signing provider")
            .wrap_err("Node failed to start");
        assert_eq!(
            startup_action(signer_startup_failure_class(&err)),
            StartupAction::Exit
        );
    }

    #[test]
    fn retry_exhausted_signer_startup_error_exits() {
        // The real public-key fetch path exhausts retries on a transient gRPC
        // status and surfaces RetryExhausted, which must still trigger a restart
        // rather than parking for manual intervention.
        let err = eyre::Report::new(RemoteSigningError::RetryExhausted { retries: 3 })
            .wrap_err("Failed to get public key from remote signer")
            .wrap_err("Node failed to start");
        assert_eq!(
            startup_action(signer_startup_failure_class(&err)),
            StartupAction::Exit
        );
    }

    #[test]
    fn permanent_signer_startup_error_parks() {
        let err = eyre::Report::new(RemoteSigningError::Configuration("bad endpoint".into()))
            .wrap_err("Node failed to start");
        assert_eq!(
            startup_action(signer_startup_failure_class(&err)),
            StartupAction::Park
        );
    }

    #[test]
    fn non_signer_startup_error_parks() {
        // The fall-through case: nothing about the signer, so a human decides.
        let err = eyre::eyre!("some unrelated startup failure").wrap_err("Node failed to start");
        assert_eq!(
            startup_action(signer_startup_failure_class(&err)),
            StartupAction::Park
        );
    }

    #[test]
    fn watermark_startup_error_exits_rather_than_parking() {
        // Startup signs nothing watermarked, so a watermark answer here is a defect.
        // Exiting keeps it visible; parking would leave a process that passes every
        // liveness check while doing nothing.
        for err in [
            RemoteSigningError::WatermarkStale("below watermark".into()),
            RemoteSigningError::WatermarkViolation("conflicting message".into()),
            RemoteSigningError::OtherReplicaSigned("other node signed".into()),
        ] {
            let report = eyre::Report::new(err).wrap_err("Node failed to start");

            assert_eq!(
                signer_startup_failure_class(&report),
                Some(SignerFailureClass::Watermark)
            );
            assert_eq!(
                startup_action(signer_startup_failure_class(&report)),
                StartupAction::Exit
            );
        }
    }

    #[test]
    fn missing_v2_startup_error_exits_so_the_supervisor_retries() {
        // A signer registers v2 only after its durable repository is constructed, so
        // UNIMPLEMENTED can mean "not yet". Restart-looping fails closed throughout
        // and recovers unattended once the signer registers v2; parking would leave
        // the node idle after the signer became healthy.
        let report = eyre::Report::new(RemoteSigningError::V2Unsupported(
            "unknown service arc.signer.v2.SignerService".into(),
        ))
        .wrap_err("Node failed to start");

        assert_eq!(
            signer_startup_failure_class(&report),
            Some(SignerFailureClass::Transient)
        );
        assert_eq!(
            startup_action(signer_startup_failure_class(&report)),
            StartupAction::Exit
        );
    }

    #[test]
    fn signer_killed_mid_call_at_startup_exits() {
        // A connection lost mid-call arrives as Unknown, not as a transport error.
        let status = tonic::Status::new(tonic::Code::Unknown, "transport error");
        let report = eyre::Report::new(RemoteSigningError::Status(Box::new(status)))
            .wrap_err("Failed to get public key from remote signer")
            .wrap_err("Node failed to start");

        assert_eq!(
            signer_startup_failure_class(&report),
            Some(SignerFailureClass::Transient)
        );
        assert_eq!(
            startup_action(signer_startup_failure_class(&report)),
            StartupAction::Exit
        );
    }

    #[test]
    fn non_signer_startup_error_has_no_failure_class() {
        let err = eyre::eyre!("some unrelated startup failure").wrap_err("Node failed to start");
        assert_eq!(signer_startup_failure_class(&err), None);
    }

    #[tokio::test]
    async fn start_requires_execution_engine() {
        let tmp = tempfile::tempdir().unwrap();
        let start_config = StartConfig {
            rpc_sync_enabled: true,
            rpc_sync_endpoints: vec!["http://unused:8545".parse().unwrap()],
            ..Default::default()
        };
        let mut app = App::new(
            Config::default(),
            tmp.path().to_path_buf(),
            tmp.path().join("unused.key"),
            start_config,
        );
        match app.start().await {
            Err(err) => assert!(
                format!("{err:?}").contains("engine"),
                "unexpected error: {err:?}"
            ),
            Ok(_) => panic!("should fail without execution engine"),
        }
    }

    fn write_key_file(dir: &std::path::Path) -> (PathBuf, PrivateKey) {
        let key = PrivateKey::generate(OsRng);
        let path = dir.join("priv_validator_key.json");
        let json = serde_json::to_string(&key).expect("serialize key");
        std::fs::write(&path, json).expect("write key file");
        (path, key)
    }

    fn test_app(private_key_file: PathBuf, validator: bool) -> App {
        let config = Config {
            moniker: "test-node".to_string(),
            ..Default::default()
        };
        let start_config = StartConfig {
            validator,
            ..Default::default()
        };
        App::new(
            config,
            PathBuf::from("/tmp"),
            private_key_file,
            start_config,
        )
    }

    #[tokio::test]
    async fn full_node_uses_ephemeral_consensus_identity() {
        let dir = tempdir().unwrap();
        let (key_path, original_key) = write_key_file(dir.path());

        let app = test_app(key_path, false);
        let identity = app.setup_node_identity().await.unwrap();

        // P2P identity uses the key from file
        let expected_keypair =
            Keypair::ed25519_from_bytes(original_key.inner().to_bytes()).unwrap();
        assert_eq!(
            identity.p2p.keypair.public().to_peer_id(),
            expected_keypair.public().to_peer_id(),
        );

        // Consensus identity is ephemeral (address differs from the file key)
        let file_provider = LocalSigningProvider::new(original_key);
        let file_address = Address::from_public_key(&file_provider.public_key());
        assert_ne!(identity.consensus.address(), file_address);
    }

    // A node that does not validate carries no signer, so consensus cannot ask it to sign. Without
    // this, the node holds a throwaway key and signing stays merely unused rather than unreachable.
    #[tokio::test]
    async fn a_full_node_carries_no_signer() {
        let dir = tempdir().unwrap();
        let (key_path, _) = write_key_file(dir.path());
        let app = test_app(key_path, false);

        let identity = app.setup_node_identity().await.unwrap();

        assert!(identity.consensus.signing_provider().is_none());
        assert!(ConsensusContext::from(identity.consensus).signer.is_none());
    }

    #[tokio::test]
    async fn a_validator_carries_a_signer() {
        let dir = tempdir().unwrap();
        let (key_path, _) = write_key_file(dir.path());
        let app = test_app(key_path, true);

        let identity = app.setup_node_identity().await.unwrap();

        assert!(identity.consensus.signing_provider().is_some());
        assert!(ConsensusContext::from(identity.consensus).signer.is_some());
    }

    #[tokio::test]
    async fn validator_loads_consensus_identity_from_key_file() {
        let dir = tempdir().unwrap();
        let (key_path, original_key) = write_key_file(dir.path());
        let app = test_app(key_path, true);
        let identity = app.setup_node_identity().await.unwrap();

        // Both P2P and consensus derive from the same key file
        let file_provider = LocalSigningProvider::new(original_key);
        let file_address = Address::from_public_key(&file_provider.public_key());
        assert_eq!(identity.consensus.address(), file_address);
    }

    #[test]
    fn ephemeral_consensus_identity_generates_valid_identity() {
        let dir = tempdir().unwrap();
        let (key_path, _) = write_key_file(dir.path());

        let app = test_app(key_path, false);
        let id1 = app.ephemeral_consensus_identity();
        let id2 = app.ephemeral_consensus_identity();

        // Each call produces a different address
        assert_ne!(id1.address(), id2.address());
    }

    #[tokio::test]
    async fn resolve_chain_identity_returns_chain_and_genesis() {
        let mut eth = MockEthereumAPI::new();
        eth.expect_get_chain_id()
            .returning(|| Ok("0x539".to_string()));
        eth.expect_get_genesis_block()
            .returning(|| Ok(mock_genesis_block()));
        let engine = Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth));

        let (chain_id, genesis) = resolve_chain_identity(&engine, None).await.unwrap();

        assert_eq!(chain_id, ChainId::Localdev); // 0x539 == 1337
        assert_eq!(genesis.block_number, 0);
    }

    /// An EL on `chain_id` that answers block 0 the way a pruned reth does, with
    /// the same nesting the IPC client produces.
    fn el_with_pruned_genesis(chain_id: u64) -> Engine {
        let mut eth = MockEthereumAPI::new();
        eth.expect_get_chain_id()
            .returning(move || Ok(format!("0x{chain_id:x}")));
        eth.expect_get_genesis_block().returning(|| {
            Err(Report::new(EngineApiRpcError::new(
                4444,
                "pruned history unavailable",
                None,
            ))
            .wrap_err("EthereumIPC get_genesis_block call failed"))
        });
        Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth))
    }

    /// An EL that has pruned genesis must not stop the node from starting. The
    /// recovery itself is covered in `arc_eth_engine::genesis`; this pins that
    /// startup routes through it rather than propagating the RPC error.
    #[tokio::test]
    async fn resolve_chain_identity_tolerates_an_el_that_pruned_genesis() {
        let engine = el_with_pruned_genesis(TESTNET_CHAIN_ID);

        let (chain_id, genesis) = resolve_chain_identity(&engine, None)
            .await
            .expect("a pruned genesis must not stop chain identity from resolving");

        assert_eq!(chain_id, ChainId::Testnet);
        assert_eq!(genesis.block_number, 0);
    }

    /// Pins that the configured path is threaded through from startup. Without it
    /// recovery would still succeed, from the chainspec compiled in for the same
    /// chain ID, and a generated chain would start on a hash no peer shares.
    #[tokio::test]
    async fn resolve_chain_identity_recovers_from_the_configured_genesis_file() {
        let genesis_timestamp = 0x2a;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            serde_json::json!({
                "config": { "chainId": LOCALDEV_CHAIN_ID },
                "timestamp": format!("0x{genesis_timestamp:x}"),
            })
            .to_string(),
        )
        .unwrap();

        let (_, genesis) = resolve_chain_identity(
            &el_with_pruned_genesis(LOCALDEV_CHAIN_ID),
            file.path().to_str(),
        )
        .await
        .expect("genesis file must be used to recover chain identity");

        assert_eq!(genesis.timestamp, genesis_timestamp);
    }

    /// A genesis file that cannot be read is a configuration error, so the retry
    /// loop must give up at once and leave off the marker that tells `run` the
    /// failure is transient. Otherwise the orchestrator restarts the node forever.
    #[tokio::test(start_paused = true)]
    async fn resolve_with_reconnect_gives_up_on_an_unusable_genesis_file() {
        let err = connect_and_resolve_chain_identity(
            || async { Ok(el_with_pruned_genesis(LOCALDEV_CHAIN_ID)) },
            Duration::from_secs(30),
            Duration::from_secs(1),
            Some("/nonexistent/genesis.json"),
        )
        .await
        .err()
        .expect("an unreadable genesis file must fail startup");

        assert!(
            !is_execution_engine_unreachable(&err),
            "a config error must not be reported as a transient EL failure: {err:?}"
        );
        assert!(
            format!("{err:#}").contains("/nonexistent/genesis.json"),
            "{err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_with_reconnect_recovers_after_transient_el_failures() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let connect_calls = Arc::new(AtomicUsize::new(0));

        let connect = {
            let attempts = attempts.clone();
            let connect_calls = connect_calls.clone();
            move || {
                connect_calls.fetch_add(1, Ordering::SeqCst);
                let attempts = attempts.clone();
                async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    let mut eth = MockEthereumAPI::new();
                    if n < 2 {
                        // Held connection is to a terminating reth: reset before it
                        // answers.
                        eth.expect_get_chain_id().returning(|| {
                            Err(eyre::eyre!("Connection reset by peer (os error 104)"))
                        });
                    } else {
                        eth.expect_get_chain_id()
                            .returning(|| Ok("0x539".to_string()));
                        eth.expect_get_genesis_block()
                            .returning(|| Ok(mock_genesis_block()));
                    }
                    Ok(Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth)))
                }
            }
        };

        let (_engine, chain_id, genesis) = connect_and_resolve_chain_identity(
            connect,
            Duration::from_secs(30),
            Duration::from_millis(10),
            None,
        )
        .await
        .expect("should resolve once the replacement EL serves");

        assert_eq!(chain_id, ChainId::Localdev);
        assert_eq!(genesis.block_number, 0);
        assert!(
            connect_calls.load(Ordering::SeqCst) >= 3,
            "each retry must rebuild the connection (reconnect), got {}",
            connect_calls.load(Ordering::SeqCst)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_with_reconnect_errors_when_el_unreachable_past_deadline() {
        let connect = || async {
            let mut eth = MockEthereumAPI::new();
            eth.expect_get_chain_id()
                .returning(|| Err(eyre::eyre!("Connection reset by peer (os error 104)")));
            Ok(Engine::new(Box::new(MockEngineAPI::new()), Box::new(eth)))
        };

        let err = connect_and_resolve_chain_identity(
            connect,
            Duration::from_secs(30),
            Duration::from_secs(1),
            None,
        )
        .await
        .err()
        .expect("should error when the EL never serves");

        assert!(
            is_execution_engine_unreachable(&err),
            "deadline error must carry the ExecutionEngineUnreachable marker: {err:?}"
        );
    }

    #[test]
    fn is_execution_engine_unreachable_classifies_marker() {
        // Marker wrapped in the same context layers `run()` observes (resolve, then
        // start).
        let tagged = eyre::Report::new(ExecutionEngineUnreachable)
            .wrap_err("Failed to resolve chain identity from execution engine")
            .wrap_err("Node failed to start");
        assert!(is_execution_engine_unreachable(&tagged));

        // An unrecoverable startup error (e.g. corrupt store) carries no marker.
        let other = eyre::eyre!("corrupt store").wrap_err("Node failed to start");
        assert!(!is_execution_engine_unreachable(&other));
    }
}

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

//! The Application (or Node) definition. The Node trait implements the Consensus context and the
//! cryptographic library used for signing.

use std::net::SocketAddr;
use std::time::Duration;

use arc_consensus_types::rpc_sync::SyncEndpointUrl;
use backon::{BackoffBuilder, Retryable};
use eyre::eyre;
use tracing::{info, warn};

use malachitebft_app_channel::app::consensus::Multiaddr;

use arc_consensus_db::DbUpgrade;
use arc_consensus_types::Address;
use arc_shared::chain_ids::{LOCALDEV_CHAIN_ID, TESTNET_CHAIN_ID};

use crate::hardcoded_config::GossipSubOverrides;
use arc_eth_engine::{engine::Engine, INITIAL_RETRY_DELAY};

pub struct EthIpcConfig<'a> {
    pub eth_socket: &'a str,
    pub execution_socket: &'a str,
}

impl EthIpcConfig<'_> {
    pub async fn connect(self) -> eyre::Result<Engine> {
        // Retry indefinitely with a constant delay of `INITIAL_RETRY_DELAY`
        // seconds
        let retry_policy = backon::ConstantBuilder::new()
            .with_delay(INITIAL_RETRY_DELAY)
            .without_max_times()
            .build();

        let Self {
            eth_socket,
            execution_socket,
        } = self;

        (|| Engine::new_ipc(execution_socket, eth_socket))
            .retry(retry_policy)
            .notify(|e, dur| {
                warn!("Failed to connect to Ethereum node via IPC: {e}, retrying in {dur:?}...")
            })
            .await
    }
}

/// Configuration parameters for the start.
#[derive(Clone)]
pub struct StartConfig {
    /// The persistent peers to connect to on startup
    pub persistent_peers: Vec<Multiaddr>,

    /// Only allow connections to/from persistent peers
    pub persistent_peers_only: bool,

    /// GossipSub overrides from CLI flags
    pub gossipsub_overrides: GossipSubOverrides,

    /// The Ethereum IPC socket
    pub eth_socket: Option<String>,
    /// The execution socket
    pub execution_socket: Option<String>,

    /// The bind address for the pprof server
    pub pprof_bind_address: Option<SocketAddr>,
    /// Whether to activate jemalloc heap profiling
    pub pprof_heap_prof: bool,
    /// The address to receive the fees and rewards from the execution layer
    pub suggested_fee_recipient: Option<Address>,
    /// Don't convert existing records to a newer format on startup (see
    /// [`DbUpgrade::Skip`])
    pub skip_db_upgrade: bool,

    /// Run as a validator (load consensus key, sign validator proof)
    pub validator: bool,

    /// Enable RPC sync mode, a.k.a. follow (fetch blocks via HTTP RPC instead of P2P)
    pub rpc_sync_enabled: bool,
    /// RPC endpoints to fetch blocks from (only used in RPC sync mode)
    pub rpc_sync_endpoints: Vec<SyncEndpointUrl>,
    /// Staleness bound for the `newHeads` WebSocket subscription. If no header arrives within
    /// this interval, the subscription is declared stale and the outer backoff loop reconnects.
    pub rpc_sync_stale_timeout: Duration,
}

/// Written by hand rather than derived: the derive would leave
/// `rpc_sync_stale_timeout` at zero, which declares every subscription stale on
/// the first `recv`.
impl Default for StartConfig {
    fn default() -> Self {
        Self {
            persistent_peers: Vec::new(),
            persistent_peers_only: false,
            gossipsub_overrides: GossipSubOverrides::default(),
            eth_socket: None,
            execution_socket: None,
            pprof_bind_address: None,
            pprof_heap_prof: false,
            suggested_fee_recipient: None,
            skip_db_upgrade: false,
            validator: false,
            rpc_sync_enabled: false,
            rpc_sync_endpoints: Vec::new(),
            rpc_sync_stale_timeout: Self::DEFAULT_RPC_SYNC_STALE_TIMEOUT,
        }
    }
}

impl StartConfig {
    /// Default staleness bound for the `newHeads` WebSocket subscription. Chosen well above
    /// devnet/testnet block times (~0.5s) while still detecting a stale upstream within 30s,
    /// letting the existing backoff loop recover without operator intervention.
    pub const DEFAULT_RPC_SYNC_STALE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Check if RPC sync mode is enabled
    pub fn is_rpc_sync_mode(&self) -> bool {
        self.rpc_sync_enabled
    }

    /// Populate `rpc_sync_endpoints` with chain-specific defaults when the user
    /// enabled `--follow` without explicit `--follow.endpoint` arguments.
    pub fn resolve_default_rpc_sync_endpoints(&mut self, chain_id: u64) -> eyre::Result<()> {
        if !self.rpc_sync_enabled || !self.rpc_sync_endpoints.is_empty() {
            return Ok(());
        }

        let url = default_rpc_sync_endpoint(chain_id)?;
        self.rpc_sync_endpoints.push(url);
        Ok(())
    }

    /// Both sockets are required: a half-configured pair cannot reach the
    /// execution layer, so it is treated as no engine configuration at all.
    pub fn engine_config(&'_ self) -> Option<EthIpcConfig<'_>> {
        let eth_socket = self.eth_socket.as_deref()?;
        let execution_socket = self.execution_socket.as_deref()?;

        Some(EthIpcConfig {
            eth_socket,
            execution_socket,
        })
    }

    pub fn db_upgrade(&self) -> DbUpgrade {
        if self.skip_db_upgrade {
            DbUpgrade::Skip
        } else {
            DbUpgrade::Perform
        }
    }
}

/// Returns the default RPC sync endpoint for the given chain ID.
fn default_rpc_sync_endpoint(chain_id: u64) -> eyre::Result<SyncEndpointUrl> {
    let url = match chain_id {
        TESTNET_CHAIN_ID => "https://rpc.testnet.arc.io/",
        LOCALDEV_CHAIN_ID => "http://localhost:8545",
        _ => {
            return Err(eyre!(
                "No default follow endpoint for chain ID {chain_id}. \
                 Use --follow.endpoint to specify one explicitly."
            ))
        }
    };

    info!("Using default follow endpoint for chain {chain_id}: {url}");
    url.parse()
        .map_err(|e| eyre!("Failed to parse default follow endpoint: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_rpc_sync_endpoint_testnet() {
        let endpoint = default_rpc_sync_endpoint(TESTNET_CHAIN_ID).unwrap();
        assert_eq!(endpoint.http().as_str(), "https://rpc.testnet.arc.io/");
    }

    #[test]
    fn default_rpc_sync_endpoint_localdev() {
        let endpoint = default_rpc_sync_endpoint(LOCALDEV_CHAIN_ID).unwrap();
        assert_eq!(endpoint.http().as_str(), "http://localhost:8545/");
    }

    #[test]
    fn default_rpc_sync_endpoint_unsupported_chain() {
        let result = default_rpc_sync_endpoint(999);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("No default follow endpoint"));
    }

    /// A zero timeout declares the subscription stale on the first `recv`, so an
    /// in-process caller that builds a config from `Default` must get the real bound.
    #[test]
    fn default_carries_the_documented_stale_timeout() {
        assert_eq!(
            StartConfig::default().rpc_sync_stale_timeout,
            StartConfig::DEFAULT_RPC_SYNC_STALE_TIMEOUT
        );
    }

    #[test]
    fn resolve_defaults_populates_empty_endpoints() {
        let mut config = StartConfig {
            rpc_sync_enabled: true,
            ..Default::default()
        };

        config
            .resolve_default_rpc_sync_endpoints(TESTNET_CHAIN_ID)
            .unwrap();
        assert_eq!(config.rpc_sync_endpoints.len(), 1);
        assert_eq!(
            config.rpc_sync_endpoints[0].http().as_str(),
            "https://rpc.testnet.arc.io/"
        );
    }

    #[test]
    fn resolve_defaults_preserves_explicit_endpoints() {
        let explicit: SyncEndpointUrl = "http://my-validator:8545".parse().unwrap();
        let mut config = StartConfig {
            rpc_sync_enabled: true,
            rpc_sync_endpoints: vec![explicit.clone()],
            ..Default::default()
        };

        config
            .resolve_default_rpc_sync_endpoints(TESTNET_CHAIN_ID)
            .unwrap();
        assert_eq!(config.rpc_sync_endpoints.len(), 1);
        assert_eq!(config.rpc_sync_endpoints[0], explicit);
    }

    #[test]
    fn resolve_defaults_noop_when_disabled() {
        let mut config = StartConfig {
            rpc_sync_enabled: false,
            ..Default::default()
        };

        config
            .resolve_default_rpc_sync_endpoints(TESTNET_CHAIN_ID)
            .unwrap();
        assert!(config.rpc_sync_endpoints.is_empty());
    }

    #[test]
    fn resolve_defaults_errors_on_unsupported_chain() {
        let mut config = StartConfig {
            rpc_sync_enabled: true,
            ..Default::default()
        };

        let result = config.resolve_default_rpc_sync_endpoints(999);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("No default follow endpoint"));
    }

    #[test]
    fn engine_config_requires_both_ipc_sockets() {
        const RETH: &str = "/tmp/reth.ipc";
        const AUTH: &str = "/tmp/auth.ipc";

        let cases = [
            (Some(RETH), Some(AUTH), true),
            (Some(RETH), None, false),
            (None, Some(AUTH), false),
            (None, None, false),
        ];

        for (eth_socket, execution_socket, expected_some) in cases {
            let config = StartConfig {
                eth_socket: eth_socket.map(str::to_owned),
                execution_socket: execution_socket.map(str::to_owned),
                ..Default::default()
            };

            let engine = config.engine_config();
            assert_eq!(
                engine.is_some(),
                expected_some,
                "eth_socket={eth_socket:?}, execution_socket={execution_socket:?}"
            );

            if let Some(engine) = engine {
                assert_eq!(engine.eth_socket, RETH);
                assert_eq!(engine.execution_socket, AUTH);
            }
        }
    }
}

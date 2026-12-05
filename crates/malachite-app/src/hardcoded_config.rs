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

//! Hardcoded configuration values that must be consistent across all nodes.

use std::time::Duration;

use arc_consensus_types::config::DEFAULT_REMOTE_SIGNING_TIMEOUT;
use arc_consensus_types::signing::PublicKey;
use arc_consensus_types::{
    tls_transport_endpoint, ChainId, ConsensusConfig, RemoteSigningConfig, ReplicaName,
    RetryConfig, SignerProtocolVersion, ValueSyncConfig,
};
use arc_node_consensus_cli::config::ScoringStrategy;
use malachitebft_app_channel::app::config::{
    BootstrapProtocol, DiscoveryConfig, GossipSubConfig, P2pConfig, ProtocolNames,
    PubSubMaxSizePerTopic, PubSubProtocol, Selector, ValuePayload,
};
use malachitebft_app_channel::app::net::Multiaddr;

/// Hardcoded consensus parameters that must be consistent across all nodes.
pub mod consensus {
    use super::*;

    /// Message types required by consensus to deliver the value being proposed.
    ///
    /// Default: `ValuePayload::PartsOnly`
    pub const VALUE_PAYLOAD: ValuePayload = ValuePayload::ProposalAndParts;

    /// Capacity of the consensus message queue, in heights.
    ///
    /// Default: `10`
    pub const QUEUE_CAPACITY: usize = 16;

    /// Maximum number of buffered inputs per height in the gossip input queue.
    ///
    /// Default: `500`
    pub const QUEUE_PER_HEIGHT_CAPACITY: usize = 500;

    /// Chain-specific libp2p protocol names.
    pub mod p2p {
        use bytesize::ByteSize;

        use super::*;

        /// Maximum application payload on the proposal-parts GossipSub topic.
        ///
        /// This accommodates a 128 KiB proposal chunk and its versioned stream envelope.
        pub const PROPOSAL_PARTS_MAX_SIZE: ByteSize = ByteSize::kib(130);

        /// Maximum size of an inbound GossipSub RPC frame, on every topic, and the
        /// Broadcast transport's buffer size for the sync Status channel.
        ///
        /// GossipSub checks this limit before it decodes a frame. Per-topic limits apply
        /// only after decode. The largest valid frames are approximately 130 KiB: a proposal
        /// part at [`PROPOSAL_PARTS_MAX_SIZE`], and a liveness round certificate with
        /// `MAX_SIGNATURES_PER_CERTIFICATE` signatures. This value gives approximately 2x headroom.
        ///
        /// Malachite's startup check compares the signed message size with this value, but
        /// receivers compare the full RPC frame, which is a few bytes larger. Keep a margin above
        /// the largest signed message.
        ///
        /// Default: `4 MiB`
        pub const PUBSUB_MAX_SIZE: ByteSize = ByteSize::kib(256);

        const _: () = assert!(PROPOSAL_PARTS_MAX_SIZE.as_u64() < PUBSUB_MAX_SIZE.as_u64());

        pub(crate) fn protocol_names_malachite_defaults() -> ProtocolNames {
            ProtocolNames {
                consensus: "/malachitebft-core-consensus/v1beta1".to_string(),
                discovery_kad: "/malachitebft-discovery/kad/v1beta1".to_string(),
                discovery_regres: "/malachitebft-discovery/reqres/v1beta1".to_string(),
                sync: "/malachitebft-sync/v1beta1".to_string(),
                validator_proof: "/malachitebft-validator-proof/v1".to_string(),
            }
        }

        fn protocol_names_arc_v1() -> ProtocolNames {
            ProtocolNames {
                consensus: "/arc/consensus/v1".to_string(),
                discovery_kad: "/arc/discovery/kad/v1".to_string(),
                discovery_regres: "/arc/discovery/req-res/v1".to_string(),
                sync: "/arc/sync/v1".to_string(),
                validator_proof: "/arc/validator-proof/v1".to_string(),
            }
        }

        /// Chain-specific libp2p protocol names.
        ///
        /// Mainnet uses Arc-branded names; Testnet, Devnet, and Localdev
        /// keep the Malachite defaults to avoid breaking the wire protocol
        /// on already-running networks (including CI upgrade scenarios).
        pub fn protocol_names(chain_id: ChainId) -> ProtocolNames {
            match chain_id {
                ChainId::Mainnet => protocol_names_arc_v1(),
                ChainId::Localdev => protocol_names_malachite_defaults(),
                ChainId::Testnet => protocol_names_malachite_defaults(),
                ChainId::Devnet => protocol_names_malachite_defaults(),
            }
        }
    }
}

/// Hardcoded discovery parameters.
pub mod discovery {
    use super::*;

    /// Bootstrap protocol for discovery.
    /// "full" bootstrap is faster for small (< 1000) networks.
    /// Kademlia bootstrap is slower but can scale to large (> 1000) nodes network.
    ///
    /// Default: `BootstrapProtocol::Kademlia`
    pub const BOOTSTRAP_PROTOCOL: BootstrapProtocol = BootstrapProtocol::Full;

    /// Peer selector for discovery.
    /// For Arc, we use random selector with full bootstrap.
    ///
    /// Default: `Selector::Kademlia`
    pub const SELECTOR: Selector = Selector::Random;

    /// Default: `Duration::from_secs(60)`
    pub const EPHEMERAL_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
}

/// Hardcoded remote signing parameters.
pub mod remote_signing {
    use super::*;

    /// Timeout for remote signing requests.
    ///
    /// Single source of truth shared with the [`RemoteSigningConfig`] serde
    /// default so the CLI-built config and a deserialized config cannot drift.
    pub const TIMEOUT: Duration = DEFAULT_REMOTE_SIGNING_TIMEOUT;
}

/// Hardcoded sync parameters.
pub mod value_sync {
    use bytesize::ByteSize;

    use super::*;

    /// Interval at which to update other peers of our status
    /// Default: `Duration::from_secs(10)`
    ///
    /// Note: Setting this to 0 means "update status on every block".
    pub const STATUS_UPDATE_INTERVAL: Duration = Duration::from_secs(0);

    /// Timeout duration for sync requests
    /// Default: `Duration::from_secs(10)`
    pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// Maximum size of a request
    /// Default: `1 MiB`
    pub const MAX_REQUEST_SIZE: ByteSize = ByteSize::mib(1);

    /// Maximum size of a ValueSync response and P2P RPC transport message
    /// Default: `16 MiB`
    pub const MAX_RESPONSE_SIZE: ByteSize = ByteSize::mib(16);

    /// Maximum number of parallel requests to send
    /// Default: `5`
    pub const PARALLEL_REQUESTS: usize = 5;

    /// Threshold for considering a peer inactive
    /// Default: `Duration::from_secs(60)` (1 minute)
    pub const INACTIVE_THRESHOLD: Duration = Duration::from_secs(60);

    /// Maximum number of decided values to request in a single batch
    /// Default: `5`
    pub const BATCH_SIZE: usize = 5;

    /// Rolling window for each peer's inbound request rate.
    pub const INBOUND_REQUEST_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);

    /// Maximum inbound requests accepted from one peer during a rate-limit window.
    pub const MAX_INBOUND_REQUESTS_PER_WINDOW: u32 = 1000;

    /// Maximum inbound requests that value sync waits for at the same time. The app also
    /// runs at most this many `GetDecidedValues` reads at the same time.
    pub const MAX_CONCURRENT_INBOUND_REQUESTS: usize = 4;

    /// Maximum inbound requests waiting for the host connector.
    ///
    /// Sized for one block's worth of requests from peers following the tip, which
    /// all ask for a new height at the same time.
    pub const MAX_PENDING_INBOUND_REQUESTS: usize = 128;
}

/// Gossipsub network load profile.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum GossipLoad {
    /// Fewer mesh peers, lower bandwidth (mesh_n=3)
    Low,
    /// Balanced for typical deployments (mesh_n=6)
    #[default]
    Average,
    /// More mesh peers, higher bandwidth (mesh_n=10)
    High,
}

impl GossipLoad {
    /// Parse from an optional CLI string. Unrecognized or missing values default to `Average`.
    pub fn from_str_opt(s: Option<&str>) -> Self {
        match s {
            Some("low") => Self::Low,
            Some("high") => Self::High,
            _ => Self::Average,
        }
    }

    /// Canonical mesh parameters for this load profile.
    pub fn mesh_params(&self) -> GossipMeshParams {
        match self {
            Self::Low => GossipMeshParams {
                mesh_n: 3,
                mesh_n_high: 4,
                mesh_n_low: 1,
                mesh_outbound_min: 1,
            },
            Self::Average => GossipMeshParams {
                mesh_n: 6,
                mesh_n_high: 12,
                mesh_n_low: 4,
                mesh_outbound_min: 2,
            },
            Self::High => GossipMeshParams {
                mesh_n: 10,
                mesh_n_high: 15,
                mesh_n_low: 5,
                mesh_outbound_min: 3,
            },
        }
    }
}

/// Named gossipsub mesh sizing parameters.
#[derive(Clone, Debug)]
pub struct GossipMeshParams {
    pub mesh_n: usize,
    pub mesh_n_high: usize,
    pub mesh_n_low: usize,
    pub mesh_outbound_min: usize,
}

/// CLI provided gossipsub overrides.
#[derive(Clone, Debug, Default)]
pub struct GossipSubOverrides {
    pub explicit_peering: bool,
    pub mesh_prioritization: bool,
    pub load: GossipLoad,
}

/// Build a consensus configuration with hardcoded parameters.
#[allow(clippy::too_many_arguments)]
pub fn build_consensus_config(
    listen_addr: Multiaddr,
    persistent_peers: Vec<Multiaddr>,
    persistent_peers_only: bool,
    discovery_enabled: bool,
    num_outbound_peers: usize,
    num_inbound_peers: usize,
    consensus_enabled: bool,
    gossipsub_overrides: GossipSubOverrides,
) -> ConsensusConfig {
    ConsensusConfig {
        enabled: consensus_enabled,
        value_payload: consensus::VALUE_PAYLOAD,
        queue_capacity: consensus::QUEUE_CAPACITY,
        queue_per_height_capacity: consensus::QUEUE_PER_HEIGHT_CAPACITY,
        p2p: P2pConfig {
            listen_addr,
            persistent_peers,
            persistent_peers_only,
            rpc_max_size: value_sync::MAX_RESPONSE_SIZE,
            protocol: PubSubProtocol::GossipSub(generate_p2p_gossip_config(gossipsub_overrides)),
            pubsub_max_size: consensus::p2p::PUBSUB_MAX_SIZE,
            pubsub_max_size_per_topic: PubSubMaxSizePerTopic {
                proposal_parts: Some(consensus::p2p::PROPOSAL_PARTS_MAX_SIZE),
                ..Default::default()
            },
            discovery: DiscoveryConfig {
                enabled: discovery_enabled,
                bootstrap_protocol: discovery::BOOTSTRAP_PROTOCOL,
                selector: discovery::SELECTOR,
                num_outbound_peers,
                num_inbound_peers,
                ephemeral_connection_timeout: discovery::EPHEMERAL_CONNECTION_TIMEOUT,
                ..Default::default()
            },
            ..Default::default()
        },
    }
}

fn generate_p2p_gossip_config(overrides: GossipSubOverrides) -> GossipSubConfig {
    let p = overrides.load.mesh_params();

    GossipSubConfig::new(
        p.mesh_n,
        p.mesh_n_high,
        p.mesh_n_low,
        p.mesh_outbound_min,
        overrides.mesh_prioritization,
        overrides.explicit_peering,
        true, // flood_publish
    )
}

/// Build a value sync configuration with hardcoded parameters.
pub fn build_value_sync_config(enabled: bool) -> ValueSyncConfig {
    ValueSyncConfig {
        enabled,
        status_update_interval: value_sync::STATUS_UPDATE_INTERVAL,
        request_timeout: value_sync::REQUEST_TIMEOUT,
        max_request_size: value_sync::MAX_REQUEST_SIZE,
        max_response_size: value_sync::MAX_RESPONSE_SIZE,
        parallel_requests: value_sync::PARALLEL_REQUESTS,
        scoring_strategy: ScoringStrategy::Ema,
        inactive_threshold: value_sync::INACTIVE_THRESHOLD,
        batch_size: value_sync::BATCH_SIZE,
        inbound_request_rate_limit_window: value_sync::INBOUND_REQUEST_RATE_LIMIT_WINDOW,
        max_inbound_requests_per_window: value_sync::MAX_INBOUND_REQUESTS_PER_WINDOW,
        max_concurrent_inbound_requests: value_sync::MAX_CONCURRENT_INBOUND_REQUESTS,
        max_pending_inbound_requests: value_sync::MAX_PENDING_INBOUND_REQUESTS,
    }
}

/// Build a remote signing configuration with hardcoded parameters.
pub fn build_remote_signing_config(
    endpoint: String,
    expected_public_key: Option<PublicKey>,
    tls_cert_path: Option<String>,
    allow_insecure_http: bool,
    protocol_version: SignerProtocolVersion,
    replica_name: Option<ReplicaName>,
) -> RemoteSigningConfig {
    let enable_tls = tls_cert_path.is_some();
    // tonic keys TLS off the URL scheme; keep http:// and TLS cannot coexist.
    let endpoint = tls_transport_endpoint(&endpoint, enable_tls);
    RemoteSigningConfig {
        endpoint,
        expected_public_key,
        timeout: remote_signing::TIMEOUT,
        retry: RetryConfig::default(),
        enable_tls,
        tls_cert_path,
        allow_insecure_http,
        protocol_version,
        replica_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_node_consensus_cli::cmd::start::parse_remote_signer_public_key;

    fn expected_public_key() -> PublicKey {
        parse_remote_signer_public_key(
            "0x22faef225605e08abb380a5da398b609b6641cd7d1e4d718cc0fe6ecd8a2a094",
        )
        .expect("valid test public key")
    }

    #[test]
    fn generate_gossipsub_config_uses_defaults() {
        let config = GossipSubConfig::default();

        assert_eq!(config.mesh_n(), 6);
        assert_eq!(config.mesh_n_low(), 4);
        assert_eq!(config.mesh_n_high(), 12);
        assert_eq!(config.mesh_outbound_min(), 2);
    }

    fn default_overrides() -> GossipSubOverrides {
        GossipSubOverrides::default()
    }

    #[test]
    fn build_consensus_config_sets_hardcoded_values() {
        let listen_addr: Multiaddr = "/ip4/127.0.0.1/tcp/27000".parse().unwrap();
        let peer1: Multiaddr = "/ip4/127.0.0.1/tcp/27001".parse().unwrap();
        let peer2: Multiaddr = "/ip4/127.0.0.1/tcp/27002".parse().unwrap();
        let persistent_peers = vec![peer1.clone(), peer2.clone()];

        let config = build_consensus_config(
            listen_addr.clone(),
            persistent_peers.clone(),
            false, // persistent_peers_only
            false,
            20,
            20,
            true, // consensus enabled
            default_overrides(),
        );

        assert!(config.enabled);
        assert_eq!(config.value_payload, consensus::VALUE_PAYLOAD);
        assert_eq!(config.queue_capacity, consensus::QUEUE_CAPACITY);
        assert_eq!(
            config.queue_per_height_capacity,
            consensus::QUEUE_PER_HEIGHT_CAPACITY
        );
        assert_eq!(config.p2p.listen_addr, listen_addr);
        assert_eq!(config.p2p.persistent_peers, persistent_peers);
        assert_eq!(config.p2p.pubsub_max_size, consensus::p2p::PUBSUB_MAX_SIZE);
        assert_eq!(
            config.p2p.pubsub_max_size_per_topic.proposal_parts,
            Some(consensus::p2p::PROPOSAL_PARTS_MAX_SIZE)
        );
        assert_eq!(config.p2p.pubsub_max_size_per_topic.consensus, None);
        assert_eq!(config.p2p.pubsub_max_size_per_topic.liveness, None);
        assert_eq!(config.p2p.rpc_max_size, value_sync::MAX_RESPONSE_SIZE);
    }

    #[test]
    fn build_consensus_config_with_discovery_enabled() {
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/27000".parse().unwrap();

        let config = build_consensus_config(
            listen_addr,
            vec![],
            false, // persistent_peers_only
            true,  // discovery enabled
            30,
            40,
            true, // consensus enabled
            default_overrides(),
        );

        assert!(config.p2p.discovery.enabled);
        assert_eq!(config.p2p.discovery.num_outbound_peers, 30);
        assert_eq!(config.p2p.discovery.num_inbound_peers, 40);
        assert_eq!(
            config.p2p.discovery.bootstrap_protocol,
            discovery::BOOTSTRAP_PROTOCOL
        );
        assert_eq!(config.p2p.discovery.selector, discovery::SELECTOR);
        assert_eq!(
            config.p2p.discovery.ephemeral_connection_timeout,
            discovery::EPHEMERAL_CONNECTION_TIMEOUT
        );
    }

    #[test]
    fn build_consensus_config_with_discovery_disabled() {
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/27000".parse().unwrap();

        let config = build_consensus_config(
            listen_addr,
            vec![],
            false, // persistent_peers_only
            false, // discovery disabled
            20,
            20,
            true, // consensus enabled
            default_overrides(),
        );

        assert!(!config.p2p.discovery.enabled);
    }

    #[test]
    fn build_consensus_config_supports_tcp_multiaddr() {
        let listen_addr: Multiaddr = "/ip4/172.19.0.5/tcp/27000".parse().unwrap();

        let config = build_consensus_config(
            listen_addr.clone(),
            vec![],
            false,
            false,
            20,
            20,
            true,
            default_overrides(),
        );

        assert_eq!(config.p2p.listen_addr, listen_addr);
    }

    #[test]
    fn build_consensus_config_supports_quic_multiaddr() {
        let listen_addr: Multiaddr = "/ip4/127.0.0.1/udp/27000/quic-v1".parse().unwrap();

        let config = build_consensus_config(
            listen_addr.clone(),
            vec![],
            false,
            false,
            20,
            20,
            true,
            default_overrides(),
        );

        assert_eq!(config.p2p.listen_addr, listen_addr);
    }

    #[test]
    fn build_consensus_config_uses_gossipsub_protocol() {
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/27000".parse().unwrap();

        let config = build_consensus_config(
            listen_addr,
            vec![],
            false,
            false,
            20,
            20,
            true,
            default_overrides(),
        );

        // Verify it's using GossipSub protocol
        matches!(config.p2p.protocol, PubSubProtocol::GossipSub(_));
    }

    #[test]
    fn build_consensus_config_disabled() {
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/27000".parse().unwrap();

        let config = build_consensus_config(
            listen_addr,
            vec![],
            false,
            false,
            20,
            20,
            false,
            default_overrides(),
        );

        assert!(!config.enabled);
    }

    #[test]
    fn build_consensus_config_with_gossipsub_overrides() {
        let listen_addr: Multiaddr = "/ip4/0.0.0.0/tcp/27000".parse().unwrap();

        let overrides = GossipSubOverrides {
            explicit_peering: true,
            mesh_prioritization: true,
            load: GossipLoad::High,
        };

        let config =
            build_consensus_config(listen_addr, vec![], false, false, 20, 20, true, overrides);

        if let PubSubProtocol::GossipSub(gs) = config.p2p.protocol {
            assert!(gs.enable_explicit_peering());
            assert!(gs.enable_peer_scoring());
            assert_eq!(gs.mesh_n(), 10);
            assert_eq!(gs.mesh_n_high(), 15);
            assert_eq!(gs.mesh_n_low(), 5);
            assert_eq!(gs.mesh_outbound_min(), 3);
        } else {
            panic!("Expected GossipSub protocol");
        }
    }

    #[test]
    fn build_value_sync_config_enabled() {
        let config = build_value_sync_config(true);

        assert!(config.enabled);
        assert_eq!(config.request_timeout, value_sync::REQUEST_TIMEOUT);
        assert_eq!(config.max_response_size, value_sync::MAX_RESPONSE_SIZE);
        assert_eq!(config.batch_size, value_sync::BATCH_SIZE);
        assert_eq!(
            config.inbound_request_rate_limit_window,
            value_sync::INBOUND_REQUEST_RATE_LIMIT_WINDOW
        );
        assert_eq!(
            config.max_inbound_requests_per_window,
            value_sync::MAX_INBOUND_REQUESTS_PER_WINDOW
        );
        assert_eq!(config.max_concurrent_inbound_requests, 4);
        assert_eq!(
            config.max_pending_inbound_requests,
            value_sync::MAX_PENDING_INBOUND_REQUESTS
        );
    }

    #[test]
    fn build_value_sync_config_disabled() {
        let config = build_value_sync_config(false);

        assert!(!config.enabled);
    }

    #[test]
    fn build_remote_signing_config_without_tls() {
        let endpoint = "http://localhost:10340".to_string();
        let config = build_remote_signing_config(
            endpoint.clone(),
            None,
            None,
            false,
            SignerProtocolVersion::V1,
            None,
        );

        assert_eq!(config.endpoint, endpoint);
        assert_eq!(config.expected_public_key, None);
        assert_eq!(config.timeout, remote_signing::TIMEOUT);
        assert!(!config.enable_tls);
        assert_eq!(config.tls_cert_path, None);
    }

    #[test]
    fn build_remote_signing_config_carries_expected_public_key() {
        let config = build_remote_signing_config(
            "http://signer:10340".to_string(),
            Some(expected_public_key()),
            None,
            false,
            SignerProtocolVersion::V1,
            None,
        );

        assert_eq!(config.expected_public_key, Some(expected_public_key()));
    }

    #[test]
    fn build_remote_signing_config_with_tls_cert() {
        let endpoint = "https://signer:10340".to_string();
        let cert_path = "/path/to/cert.pem".to_string();
        let config = build_remote_signing_config(
            endpoint.clone(),
            None,
            Some(cert_path.clone()),
            false,
            SignerProtocolVersion::V1,
            None,
        );

        assert_eq!(config.endpoint, endpoint);
        assert_eq!(config.timeout, remote_signing::TIMEOUT);
        assert!(config.enable_tls); // Auto-enabled when cert path provided
        assert_eq!(config.tls_cert_path, Some(cert_path));
    }

    #[test]
    fn build_remote_signing_config_upgrades_http_when_tls_enabled() {
        let config = build_remote_signing_config(
            "http://signer:10340".to_string(),
            None,
            Some("/path/to/cert.pem".to_string()),
            false,
            SignerProtocolVersion::V1,
            None,
        );

        assert_eq!(config.endpoint, "https://signer:10340");
        assert!(config.enable_tls);
    }

    #[test]
    fn build_remote_signing_config_upgrades_mixed_case_http_when_tls_enabled() {
        let config = build_remote_signing_config(
            "HTTP://signer:10340".to_string(),
            None,
            Some("/path/to/cert.pem".to_string()),
            false,
            SignerProtocolVersion::V1,
            None,
        );

        assert_eq!(config.endpoint, "https://signer:10340");
        assert!(config.enable_tls);
    }

    #[test]
    fn build_remote_signing_config_uses_hardcoded_timeout() {
        let config = build_remote_signing_config(
            "http://localhost:10340".to_string(),
            None,
            None,
            false,
            SignerProtocolVersion::V1,
            None,
        );

        assert_eq!(config.timeout, DEFAULT_REMOTE_SIGNING_TIMEOUT);
        assert_eq!(config.timeout, remote_signing::TIMEOUT);
    }

    #[test]
    fn build_remote_signing_config_carries_the_protocol_version() {
        for version in [SignerProtocolVersion::V1, SignerProtocolVersion::V2] {
            let config = build_remote_signing_config(
                "http://localhost:10340".to_string(),
                None,
                None,
                false,
                version,
                None,
            );

            assert_eq!(config.protocol_version, version);
        }
    }

    #[test]
    fn build_remote_signing_config_carries_the_replica_name() {
        let name: ReplicaName = "validator-0-a".parse().expect("valid name");
        let config = build_remote_signing_config(
            "http://signer:10340".to_string(),
            None,
            None,
            false,
            SignerProtocolVersion::V2,
            Some(name.clone()),
        );

        assert_eq!(config.replica_name, Some(name));
    }

    #[test]
    fn build_remote_signing_config_uses_default_retry() {
        let config = build_remote_signing_config(
            "http://localhost:10340".to_string(),
            None,
            None,
            false,
            SignerProtocolVersion::V1,
            None,
        );

        assert_eq!(config.retry, RetryConfig::default());
    }

    #[test]
    fn build_remote_signing_config_carries_insecure_http_override() {
        let config = build_remote_signing_config(
            "http://signer:10340".to_string(),
            None,
            None,
            true,
            SignerProtocolVersion::V1,
            None,
        );

        assert!(config.allow_insecure_http);
    }

    #[test]
    fn constants_have_expected_values() {
        // Verify consensus constants
        assert_eq!(consensus::VALUE_PAYLOAD, ValuePayload::ProposalAndParts);
        assert_eq!(consensus::QUEUE_CAPACITY, 16);
        assert_eq!(consensus::QUEUE_PER_HEIGHT_CAPACITY, 500);

        // Verify discovery constants
        assert_eq!(discovery::BOOTSTRAP_PROTOCOL, BootstrapProtocol::Full);
        assert_eq!(discovery::SELECTOR, Selector::Random);
        assert_eq!(
            discovery::EPHEMERAL_CONNECTION_TIMEOUT,
            Duration::from_secs(5)
        );

        // Verify remote signing constants
        assert_eq!(DEFAULT_REMOTE_SIGNING_TIMEOUT, Duration::from_secs(2));
        assert_eq!(remote_signing::TIMEOUT, DEFAULT_REMOTE_SIGNING_TIMEOUT);
    }

    fn expected_arc_v1_names() -> ProtocolNames {
        ProtocolNames {
            consensus: "/arc/consensus/v1".to_string(),
            discovery_kad: "/arc/discovery/kad/v1".to_string(),
            discovery_regres: "/arc/discovery/req-res/v1".to_string(),
            sync: "/arc/sync/v1".to_string(),
            validator_proof: "/arc/validator-proof/v1".to_string(),
        }
    }

    #[test]
    fn protocol_names_mainnet_uses_arc_brand() {
        assert_eq!(
            consensus::p2p::protocol_names(ChainId::Mainnet),
            expected_arc_v1_names(),
        );
    }

    #[test]
    fn protocol_names_non_mainnet_uses_malachite_defaults() {
        for chain_id in [ChainId::Testnet, ChainId::Devnet, ChainId::Localdev] {
            assert_eq!(
                consensus::p2p::protocol_names(chain_id),
                ProtocolNames::default(),
                "expected Malachite defaults for {chain_id:?}",
            );
        }
    }

    // Tripwire: our inlined Malachite defaults must match upstream. If Malachite
    // bumps its defaults, this fails and forces a conscious decision about whether
    // non-mainnet chains follow the bump or stay pinned to the inlined strings.
    #[test]
    fn inlined_malachite_defaults_match_upstream() {
        assert_eq!(
            consensus::p2p::protocol_names_malachite_defaults(),
            ProtocolNames::default(),
        );
    }

    mod pubsub_frame_size {
        use arc_consensus_types::codec::proto::MAX_SIGNATURES_PER_CERTIFICATE;
        use arc_consensus_types::codec::{network::NetCodec, Codec};
        use arc_consensus_types::signing::Signature;
        use arc_consensus_types::{Address, BlockHash, Height, ValueId};
        use bytes::Bytes;
        use libp2p_gossipsub::{RawMessage, TopicHash};
        use malachitebft_app_channel::app::consensus::LivenessMsg;
        use malachitebft_core_types::{
            NilOrVal, Round, RoundCertificate, RoundCertificateType, RoundSignature, VoteType,
        };
        use malachitebft_network::Keypair;

        use super::*;

        fn config() -> ConsensusConfig {
            build_consensus_config(
                "/ip4/127.0.0.1/tcp/27000".parse().unwrap(),
                vec![],
                false,
                false,
                20,
                20,
                true,
                default_overrides(),
            )
        }

        /// Length of the GossipSub RPC frame that carries one signed message with `data`.
        /// This is the length that GossipSub compares with `pubsub_max_size` before decode.
        fn rpc_frame_len(topic: &str, data: Bytes) -> u64 {
            // Arc nodes use ed25519 network keys. GossipSub derives an ed25519 public key
            // from the peer ID, so the message carries no separate `key` field.
            let keypair = Keypair::generate_ed25519();
            let message = RawMessage {
                source: Some(keypair.public().to_peer_id()),
                data: data.to_vec(),
                sequence_number: Some(u64::MAX),
                topic: TopicHash::from_raw(topic),
                signature: Some(keypair.sign(&[]).unwrap()),
                key: None,
                validated: true,
            };
            let message_len = u64::try_from(message.raw_protobuf_len()).unwrap();

            // `RPC { publish: [message] }`: a 1-byte field tag, a varint length, the message.
            let varint_len = u64::from(message_len.checked_ilog2().unwrap_or(0) / 7 + 1);
            1 + varint_len + message_len
        }

        #[test]
        fn pubsub_max_size_fits_proposal_part_at_topic_limit() {
            let config = config();
            let topic_limit = config.p2p.pubsub_max_size_per_topic.proposal_parts.unwrap();
            let payload_size = usize::try_from(topic_limit.as_u64()).unwrap();

            let frame_len = rpc_frame_len(
                &config.p2p.channel_names.proposal_parts,
                Bytes::from(vec![0xff; payload_size]),
            );

            assert!(
                frame_len <= config.p2p.pubsub_max_size.as_u64(),
                "proposal-parts frame is {frame_len} bytes, above pubsub_max_size of {}",
                config.p2p.pubsub_max_size,
            );
        }

        #[test]
        fn pubsub_max_size_fits_largest_liveness_certificate() {
            let config = config();

            // A precommit certificate with a value ID on every signature is the largest
            // shape. Height and round take their widest varint encoding.
            let signatures = (0..MAX_SIGNATURES_PER_CERTIFICATE)
                .map(|i| {
                    let mut address = [0xff; 20];
                    address[..8].copy_from_slice(&u64::try_from(i).unwrap().to_be_bytes());
                    RoundSignature::new(
                        VoteType::Precommit,
                        NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0xff))),
                        Address::new(address),
                        Signature::test(),
                    )
                })
                .collect();
            let certificate = RoundCertificate {
                height: Height::new(u64::MAX),
                round: Round::new(u32::MAX - 1),
                cert_type: RoundCertificateType::Precommit,
                round_signatures: signatures,
            };
            let data = NetCodec
                .encode(&LivenessMsg::SkipRoundCertificate(certificate))
                .unwrap();

            let frame_len = rpc_frame_len(&config.p2p.channel_names.liveness, data);

            assert!(
                frame_len <= config.p2p.pubsub_max_size.as_u64(),
                "liveness frame is {frame_len} bytes, above pubsub_max_size of {}",
                config.p2p.pubsub_max_size,
            );
        }
    }
}

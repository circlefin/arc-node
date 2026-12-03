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

use eyre::bail;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;

use malachitebft_core_types::Height as _;

pub use malachitebft_app::config::{
    ConsensusConfig, LogFormat, LogLevel, LoggingConfig, MetricsConfig, NodeConfig, RuntimeConfig,
    ValueSyncConfig,
};
#[cfg(feature = "byzantine")]
pub use malachitebft_engine_byzantine::{ByzantineConfig, Trigger as ByzantineTrigger};

pub use crate::telemetry_config::{redact_endpoint_for_log, TelemetryConfig};

use crate::signing::PublicKey;
use crate::Height;

/// Base port for consensus (p2p) communication. Actual port is base port + node index.
pub const CONSENSUS_BASE_PORT: usize = 27000;

/// Base port for metrics endpoint. Actual port is base port + node index.
pub const METRICS_BASE_PORT: usize = 29000;

/// Base port for RPC server. Actual port is base port + node index.
pub const RPC_BASE_PORT: usize = 31000;

/// Malachite configuration options
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// A custom human-readable name for this node
    pub moniker: String,

    /// Log configuration options
    pub logging: LoggingConfig,

    /// Consensus configuration options
    pub consensus: ConsensusConfig,

    /// ValueSync configuration options
    pub value_sync: ValueSyncConfig,

    /// Metrics configuration options
    pub metrics: MetricsConfig,

    /// Runtime configuration options
    pub runtime: RuntimeConfig,

    /// Pruning configuration
    pub prune: PruningConfig,

    /// RPC config
    pub rpc: RpcConfig,

    /// Execution-layer config
    pub execution: ExecutionConfig,

    /// Signing config
    pub signing: SigningConfig,

    /// Call-home telemetry config (ADR-0008)
    pub telemetry: TelemetryConfig,

    /// Byzantine behavior configuration (testnet only).
    /// When present and active, the node exhibits configurable Byzantine faults.
    #[cfg(feature = "byzantine")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byzantine: Option<ByzantineConfig>,
}

impl Config {
    pub fn validate(&self) -> eyre::Result<()> {
        if self.value_sync.enabled && self.value_sync.batch_size == 0 {
            bail!("when value_sync is enabled, batch_size must be greater than 0");
        }
        if self.execution.pipeline_sync {
            if !self.value_sync.enabled {
                bail!(
                    "execution.pipeline_sync requires value_sync.enabled \
                     so the sync actor can probe peer tips. \
                     Enable value sync or disable pipeline_sync"
                );
            }
            if !self.prune.enabled() {
                bail!(
                    "execution.pipeline_sync requires CL certificate pruning \
                     (prune.certificates_distance > 0 or prune.certificates_before > 0). \
                     Archive nodes cannot skip certificate history; \
                     disable pipeline_sync or enable pruning"
                );
            }
            if self.execution.pipeline_sync_min_gap == 0 {
                bail!(
                    "execution.pipeline_sync_min_gap must be greater than 0 \
                     when pipeline_sync is enabled"
                );
            }
            if self.execution.pipeline_sync_peer_probe_timeout.is_zero() {
                bail!(
                    "execution.pipeline_sync_peer_probe_timeout must be greater than 0 \
                     when pipeline_sync is enabled"
                );
            }
            if self.execution.pipeline_sync_max_passes == 0 {
                bail!(
                    "execution.pipeline_sync_max_passes must be greater than 0 \
                     when pipeline_sync is enabled"
                );
            }
        }
        self.telemetry.validate()?;

        #[cfg(feature = "byzantine")]
        if let Some(ref byz) = self.byzantine {
            byz.validate()?;
        }
        Ok(())
    }
}

impl NodeConfig for Config {
    fn moniker(&self) -> &str {
        &self.moniker
    }

    fn consensus(&self) -> &ConsensusConfig {
        &self.consensus
    }

    fn consensus_mut(&mut self) -> &mut ConsensusConfig {
        &mut self.consensus
    }

    fn value_sync(&self) -> &ValueSyncConfig {
        &self.value_sync
    }

    fn value_sync_mut(&mut self) -> &mut ValueSyncConfig {
        &mut self.value_sync
    }
}

/// Pruning configuration for consensus-layer data (commit certificates).
///
/// Historical blocks are always retrieved from EL — these settings only govern
/// how many commit certificates the CL stores locally.
///
/// Default: No pruning, run as archive node.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PruningConfig {
    /// Keep certificates from `current_height - certificates_distance` through
    /// `current_height`, inclusive. When the chain is long enough that window is
    /// `certificates_distance + 1` heights, because the cutoff height is kept.
    ///
    /// Certificates at heights strictly below
    /// `current_height - certificates_distance` are pruned.
    /// Mutually exclusive with `certificates_before`.
    /// Setting this to 0 disables distance-based pruning.
    #[serde(default)]
    pub certificates_distance: u64,

    /// Prune certificates at heights strictly below this value, but only once the
    /// committed height passes it — inert (prunes nothing) until reached, so it never
    /// drops the node's own tip when set above the current height.
    ///
    /// Mutually exclusive with `certificates_distance`.
    /// Setting this to 0 disables height-based pruning.
    #[serde(default)]
    pub certificates_before: Height,
}

impl PruningConfig {
    /// Returns true if pruning is enabled, false otherwise.
    pub fn enabled(&self) -> bool {
        self.certificates_distance > 0 || self.certificates_before > Height::ZERO
    }

    /// Calculates the effective minimum certificates height to keep based on the
    /// current height.
    ///
    /// The absolute `certificates_before` floor is inert until the committed height
    /// passes it: below that, nothing is pruned, so a node never drops certificates
    /// at or above heights it has not reached (its own tip included). The distance
    /// path gets the same safety from `saturating_sub`.
    pub fn effective_certificates_min_height(&self, current_height: Height) -> Height {
        if self.certificates_before > Height::ZERO {
            // Inert until reached: retain the floor only once the chain commits past it.
            if current_height > self.certificates_before {
                self.certificates_before
            } else {
                Height::ZERO
            }
        } else if self.certificates_distance > 0 {
            current_height.saturating_sub(self.certificates_distance)
        } else {
            Height::ZERO
        }
    }
}

/// RPC server configuration options.
///
/// Default: RPC disabled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcConfig {
    /// Enable the RPC server.
    pub enabled: bool,

    /// Address to bind the RPC server to
    pub listen_addr: SocketAddr,

    /// Enable the admin routes (e.g. persistent-peer add/remove).
    ///
    /// Disabled by default: these routes mutate node state and must not be
    /// reachable in the default configuration. Enable only on internal,
    /// trusted interfaces.
    pub admin: bool,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_addr: format!("127.0.0.1:{RPC_BASE_PORT}")
                .parse()
                .expect("valid socket address"),
            admin: false,
        }
    }
}

/// Execution-layer tuning parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecutionConfig {
    /// Enable EL pipeline-sync for fast catch-up to the chain tip during
    /// startup. When enabled, at consensus startup the CL polls the consensus
    /// sync actor for the tips advertised by its libp2p peers (via their
    /// `Status` broadcasts), corroborates across peers, and — if the local EL
    /// is far enough behind — drives the EL into Reth's staged pipeline sync
    /// with a single Engine API `forkchoice_updated`. The EL downloads blocks
    /// over devp2p from its `--trusted-peers` and executes them in staged
    /// batches, avoiding the in-memory accumulation of per-block live-sync
    /// replay.
    ///
    /// Requires value-sync to be enabled (so the sync actor is running), the
    /// EL to have devp2p peers to backfill (via `--trusted-peers`), and CL
    /// certificate pruning (`--full`, `--minimal`, or `--prune.certificates.*`).
    /// Rejected at start on archive nodes (the skipped certificate range is
    /// never backfilled).
    ///
    /// A drive waits until the EL Finish stage / `latest` reaches the target;
    /// there is no wall-clock abort. If the drive never starts — no peer tip,
    /// gap below the minimum, or a rejected forkchoice status — consensus
    /// starts at the current EL height. A drive that fails after the EL
    /// accepted the forkchoice, or after the forkchoice call never returned a
    /// status, is fatal, because the EL may still be executing toward that
    /// target. Default: off.
    #[serde(default)]
    pub pipeline_sync: bool,

    /// Minimum local-EL-to-network-tip gap (in blocks) below which pipeline
    /// sync is skipped and consensus starts at the current EL height. Only used
    /// when `pipeline_sync` is enabled.
    #[serde(default = "ExecutionConfig::default_pipeline_sync_min_gap")]
    pub pipeline_sync_min_gap: u64,

    /// Upper bound, per pass, on the loop polling the consensus sync actor for a
    /// tip advertised by a libp2p peer. If the window elapses without one, that
    /// pass drives nothing and consensus starts at the current EL height (or at
    /// the tip an earlier pass drove to). Only used when `pipeline_sync` is
    /// enabled.
    ///
    /// Bounds only peer probing; once a drive is kicked off the CL polls the EL
    /// until Finish / `latest` reaches the target.
    #[serde(
        with = "humantime_serde",
        default = "ExecutionConfig::default_pipeline_sync_peer_probe_timeout"
    )]
    pub pipeline_sync_peer_probe_timeout: Duration,

    /// Maximum number of back-to-back pipeline-sync passes before starting
    /// consensus at the driven tip. Each pass re-probes the (now higher) tip
    /// and drives the EL again, shrinking the gap that accrued during the
    /// previous pass. 1 = single pass (original behavior). Only used when
    /// `pipeline_sync` is enabled.
    #[serde(default = "ExecutionConfig::default_pipeline_sync_max_passes")]
    pub pipeline_sync_max_passes: u64,
}

impl ExecutionConfig {
    pub const DEFAULT_PIPELINE_SYNC_MIN_GAP: u64 = 256;

    pub const DEFAULT_PIPELINE_SYNC_PEER_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

    pub const DEFAULT_PIPELINE_SYNC_MAX_PASSES: u64 = 2;

    /// Humantime-formatted form of [`Self::DEFAULT_PIPELINE_SYNC_PEER_PROBE_TIMEOUT`].
    ///
    /// Kept as a separate `&'static str` so it can be referenced directly from
    /// clap's `default_value` attribute (which requires an `OsStr`-convertible
    /// expression, not a `Duration`). The
    /// `pipeline_sync_default_timeout_string_matches_const` test in
    /// `crates/malachite-cli` asserts the two stay in sync.
    pub const DEFAULT_PIPELINE_SYNC_PEER_PROBE_TIMEOUT_STR: &'static str = "30s";

    const fn default_pipeline_sync_min_gap() -> u64 {
        Self::DEFAULT_PIPELINE_SYNC_MIN_GAP
    }

    const fn default_pipeline_sync_peer_probe_timeout() -> Duration {
        Self::DEFAULT_PIPELINE_SYNC_PEER_PROBE_TIMEOUT
    }

    const fn default_pipeline_sync_max_passes() -> u64 {
        Self::DEFAULT_PIPELINE_SYNC_MAX_PASSES
    }
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            pipeline_sync: false,
            pipeline_sync_min_gap: Self::default_pipeline_sync_min_gap(),
            pipeline_sync_peer_probe_timeout: Self::default_pipeline_sync_peer_probe_timeout(),
            pipeline_sync_max_passes: Self::default_pipeline_sync_max_passes(),
        }
    }
}

// Built once at startup, so the size of the `Remote` variant has no cost.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SigningConfig {
    #[default]
    Local,
    Remote(RemoteSigningConfig),
}

/// Which `arc.signer` service version the node signs against.
///
/// Migration control for ADR-0007. `V2` opts into equivocation watermarking and
/// requires a signer that serves `arc.signer.v2`; the node refuses to validate if
/// it does not.
///
/// The two must never be active for the same validator key at the same time: a v1
/// request carries no metadata and so bypasses the watermark entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignerProtocolVersion {
    #[default]
    V1,
    V2,
}

impl SignerProtocolVersion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "v1",
            Self::V2 => "v2",
        }
    }
}

impl std::fmt::Display for SignerProtocolVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SignerProtocolVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "v1" => Ok(Self::V1),
            "v2" => Ok(Self::V2),
            other => Err(format!("expected \"v1\" or \"v2\", got \"{other}\"")),
        }
    }
}

/// The stable name a node declares to a v2 signer as its node identity (ADR-0007).
///
/// The signer records it as the owner of the highest signed height and refuses a
/// different name at or below that height (`OtherReplicaSigned`), so it must be
/// unique per node and stable across restarts. The rules mirror the signer's own:
/// 1 to 255 bytes of printable ASCII, space excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ReplicaName(String);

impl ReplicaName {
    /// Longest name the signer accepts, in bytes.
    pub const MAX_LEN: usize = 255;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ReplicaName {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if name.is_empty() || name.len() > Self::MAX_LEN {
            return Err(format!(
                "replica name must be 1 to {} bytes, got {}",
                Self::MAX_LEN,
                name.len()
            ));
        }

        if let Some(c) = name.chars().find(|c| !matches!(c, '!'..='~')) {
            return Err(format!(
                "replica name must be printable ASCII without spaces, got {c:?}"
            ));
        }

        Ok(Self(name))
    }
}

impl std::str::FromStr for ReplicaName {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s.to_string())
    }
}

impl From<ReplicaName> for String {
    fn from(name: ReplicaName) -> Self {
        name.0
    }
}

impl std::fmt::Display for ReplicaName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Configuration for the consensus remote signing client
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteSigningConfig {
    pub endpoint: String,
    /// Reviewed Ed25519 public key that the remote signer must return, when pinned.
    #[serde(default)]
    pub expected_public_key: Option<PublicKey>,
    #[serde(with = "humantime_serde", default = "default_remote_signing_timeout")]
    pub timeout: Duration,
    #[serde(default)]
    pub retry: RetryConfig,
    #[serde(default)]
    pub enable_tls: bool,
    #[serde(default)]
    pub tls_cert_path: Option<String>,
    #[serde(default)]
    pub allow_insecure_http: bool,
    #[serde(default)]
    pub protocol_version: SignerProtocolVersion,
    /// Required by [`SignerProtocolVersion::V2`]; unused by v1.
    #[serde(default)]
    pub replica_name: Option<ReplicaName>,
}

/// Default timeout for remote signing requests.
///
/// Bounded to fit within a consensus round (propose timeout defaults to 3s): a
/// single signing attempt must not block the consensus loop for tens of seconds
/// when the signer is hung or partitioned. The proposer abstains and rotates to
/// the next round rather than stalling.
pub const DEFAULT_REMOTE_SIGNING_TIMEOUT: Duration = Duration::from_secs(2);

fn default_remote_signing_timeout() -> Duration {
    DEFAULT_REMOTE_SIGNING_TIMEOUT
}

impl Default for RemoteSigningConfig {
    fn default() -> Self {
        Self {
            endpoint: "http://127.0.0.1:10340".to_string(),
            expected_public_key: None,
            timeout: default_remote_signing_timeout(),
            retry: RetryConfig::default(),
            enable_tls: false,
            tls_cert_path: None,
            allow_insecure_http: false,
            protocol_version: SignerProtocolVersion::default(),
            replica_name: None,
        }
    }
}

/// Endpoint tonic should dial: `http://` becomes `https://` when TLS is on.
///
/// Scheme comparison is case-insensitive (RFC 3986). Tonic picks TLS from the
/// scheme, so an `http://` URL stays plaintext even after a CA is loaded.
pub fn tls_transport_endpoint(endpoint: &str, enable_tls: bool) -> String {
    const HTTP_SCHEME: &str = "http://";
    if enable_tls
        && endpoint.len() >= HTTP_SCHEME.len()
        && endpoint[..HTTP_SCHEME.len()].eq_ignore_ascii_case(HTTP_SCHEME)
    {
        format!("https://{}", &endpoint[HTTP_SCHEME.len()..])
    } else {
        endpoint.to_string()
    }
}

impl RemoteSigningConfig {
    /// Endpoint tonic actually dials when this config is used as-is.
    pub fn transport_endpoint(&self) -> String {
        tls_transport_endpoint(&self.endpoint, self.enable_tls)
    }
}

/// Retry configuration for gRPC calls
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetryConfig {
    pub max_retries: usize,
    #[serde(with = "humantime_serde")]
    pub initial_backoff: Duration,
    #[serde(with = "humantime_serde")]
    pub max_backoff: Duration,
    pub backoff_multiplier: f32,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(5),
            backoff_multiplier: 2.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod replica_name {
        use super::*;

        #[test]
        fn accepts_the_signer_alphabet_at_both_length_limits() {
            for name in ["a", "validator-0.backup_A", "!~", &"x".repeat(255)] {
                let parsed: ReplicaName = name.parse().expect(name);
                assert_eq!(parsed.as_str(), name);
            }
        }

        #[test]
        fn rejects_what_the_signer_rejects() {
            // Space is below '!' and excluded by the signer's `^[!-~]+$`; a name the
            // signer refuses would fail every Sign with INVALID_ARGUMENT at runtime.
            for name in [
                "",
                &"x".repeat(256),
                "validator 0",
                "tab\there",
                "del\u{7f}",
                "café",
            ] {
                assert!(name.parse::<ReplicaName>().is_err(), "{name:?}");
            }
        }

        #[test]
        fn serde_applies_the_same_rules() {
            let name: ReplicaName = serde_json::from_str("\"node-a\"").expect("valid");
            assert_eq!(
                serde_json::to_string(&name).expect("serializes"),
                "\"node-a\""
            );

            assert!(serde_json::from_str::<ReplicaName>("\"node a\"").is_err());
        }
    }

    mod tls_transport_endpoint {
        use super::*;

        #[test]
        fn upgrades_http_when_tls_enabled() {
            assert_eq!(
                tls_transport_endpoint("http://signer:10340", true),
                "https://signer:10340"
            );
            assert_eq!(
                tls_transport_endpoint("HTTP://signer:10340", true),
                "https://signer:10340"
            );
            assert_eq!(
                tls_transport_endpoint("Http://signer:10340", true),
                "https://signer:10340"
            );
            assert_eq!(
                tls_transport_endpoint("https://signer:10340", true),
                "https://signer:10340"
            );
            assert_eq!(
                tls_transport_endpoint("HTTPS://signer:10340", true),
                "HTTPS://signer:10340"
            );
            assert_eq!(
                tls_transport_endpoint("http://signer:10340", false),
                "http://signer:10340"
            );
        }
    }

    mod signer_protocol_version {
        use crate::config::{RemoteSigningConfig, SignerProtocolVersion};

        #[test]
        fn defaults_to_v1() {
            // An existing config must keep its current behavior: opting into the
            // watermark is explicit.
            assert_eq!(
                RemoteSigningConfig::default().protocol_version,
                SignerProtocolVersion::V1
            );
        }

        #[test]
        fn deserializes_from_its_lowercase_name() {
            let parsed: RemoteSigningConfig = serde_json::from_str(
                r#"{"endpoint": "http://signer:10340", "protocol_version": "v2"}"#,
            )
            .expect("valid config");

            assert_eq!(parsed.protocol_version, SignerProtocolVersion::V2);
        }

        /// The respawn path formats the flag with `Display` and the child parses it
        /// with `FromStr`; if those disagree the flag silently resets to v1 on
        /// restart, which is the failure the reconstruction list exists to prevent.
        #[test]
        fn display_and_from_str_round_trip() {
            for version in [SignerProtocolVersion::V1, SignerProtocolVersion::V2] {
                let rendered = version.to_string();

                assert_eq!(
                    rendered.parse::<SignerProtocolVersion>().expect("parses"),
                    version,
                    "{rendered} must survive a respawn"
                );
            }
        }

        #[test]
        fn from_str_agrees_with_serde() {
            // A config file and the CLI flag must mean the same thing.
            for version in [SignerProtocolVersion::V1, SignerProtocolVersion::V2] {
                let via_serde: SignerProtocolVersion =
                    serde_json::from_str(&format!("\"{version}\"")).expect("valid");

                assert_eq!(via_serde, version);
            }
        }

        #[test]
        fn from_str_rejects_anything_else() {
            for bad in ["v3", "V1", "", "1"] {
                assert!(
                    bad.parse::<SignerProtocolVersion>().is_err(),
                    "{bad} must not parse"
                );
            }
        }

        #[test]
        fn omitted_field_parses_as_v1() {
            let parsed: RemoteSigningConfig =
                serde_json::from_str(r#"{"endpoint": "http://signer:10340"}"#)
                    .expect("valid config");

            assert_eq!(parsed.protocol_version, SignerProtocolVersion::V1);
        }

        #[test]
        fn expected_public_key_is_optional() {
            let parsed: RemoteSigningConfig =
                serde_json::from_str(r#"{"endpoint": "http://signer:10340"}"#)
                    .expect("legacy remote signing config remains valid");

            assert_eq!(parsed.expected_public_key, None);
        }
    }

    mod remote_signing_config {
        use super::RemoteSigningConfig;

        #[test]
        fn insecure_http_override_defaults_to_false() {
            let parsed: RemoteSigningConfig =
                serde_json::from_str(r#"{"endpoint": "http://signer:10340"}"#)
                    .expect("valid config");

            assert!(!parsed.allow_insecure_http);
        }

        #[test]
        fn insecure_http_override_deserializes() {
            let parsed: RemoteSigningConfig = serde_json::from_str(
                r#"{"endpoint": "http://signer:10340", "allow_insecure_http": true}"#,
            )
            .expect("valid config");

            assert!(parsed.allow_insecure_http);
        }
    }

    mod pruning {
        use super::Config;
        use crate::config::PruningConfig;
        use crate::Height;

        #[test]
        fn effective_certificates_min_height_both() {
            let config = PruningConfig {
                certificates_distance: 100,
                certificates_before: Height::new(50),
            };

            assert_eq!(
                config.effective_certificates_min_height(Height::new(200)),
                Height::new(50)
            );
            assert_eq!(
                config.effective_certificates_min_height(Height::new(120)),
                Height::new(50)
            );
            assert_eq!(
                config.effective_certificates_min_height(Height::new(80)),
                Height::new(50)
            );
            // current == floor is still inert (>, not >=); at/below the floor prunes nothing.
            assert_eq!(
                config.effective_certificates_min_height(Height::new(50)),
                Height::new(0)
            );
            assert_eq!(
                config.effective_certificates_min_height(Height::new(10)),
                Height::new(0)
            );
            assert_eq!(
                config.effective_certificates_min_height(Height::new(0)),
                Height::new(0)
            );
        }

        #[test]
        fn effective_certificates_min_height_min_height_only() {
            let config_no_interval = PruningConfig {
                certificates_distance: 0,
                certificates_before: Height::new(50),
            };

            assert_eq!(
                config_no_interval.effective_certificates_min_height(Height::new(200)),
                Height::new(50)
            );
            assert_eq!(
                config_no_interval.effective_certificates_min_height(Height::new(120)),
                Height::new(50)
            );
            assert_eq!(
                config_no_interval.effective_certificates_min_height(Height::new(80)),
                Height::new(50)
            );
            // current == floor is still inert (>, not >=); at/below the floor prunes nothing.
            assert_eq!(
                config_no_interval.effective_certificates_min_height(Height::new(50)),
                Height::new(0)
            );
            assert_eq!(
                config_no_interval.effective_certificates_min_height(Height::new(10)),
                Height::new(0)
            );
            assert_eq!(
                config_no_interval.effective_certificates_min_height(Height::new(0)),
                Height::new(0)
            );
        }

        #[test]
        fn effective_certificates_min_height_distance_only() {
            let config_no_min_height = PruningConfig {
                certificates_distance: 100,
                certificates_before: Height::new(0),
            };

            assert_eq!(
                config_no_min_height.effective_certificates_min_height(Height::new(200)),
                Height::new(100)
            );
            assert_eq!(
                config_no_min_height.effective_certificates_min_height(Height::new(120)),
                Height::new(20)
            );
            assert_eq!(
                config_no_min_height.effective_certificates_min_height(Height::new(80)),
                Height::new(0)
            );
            assert_eq!(
                config_no_min_height.effective_certificates_min_height(Height::new(50)),
                Height::new(0)
            );
            assert_eq!(
                config_no_min_height.effective_certificates_min_height(Height::new(10)),
                Height::new(0)
            );
            assert_eq!(
                config_no_min_height.effective_certificates_min_height(Height::new(0)),
                Height::new(0)
            );
        }

        #[test]
        fn effective_certificates_min_height_before_unreached_is_inert() {
            // A floor above the current height must prune nothing: the node has no
            // historical certs below a height it has not reached, so retaining `before`
            // would drop its own tip.
            let config = PruningConfig {
                certificates_distance: 0,
                certificates_before: Height::new(939),
            };

            for current in [0u64, 1, 100, 140, 938, 939] {
                assert_eq!(
                    config.effective_certificates_min_height(Height::new(current)),
                    Height::new(0),
                    "floor 939 must be inert at height {current} (<= floor)"
                );
            }
        }

        #[test]
        fn effective_certificates_min_height_before_reached_prunes_below() {
            // Once the committed height passes the floor, retain the floor and prune
            // everything below it.
            let config = PruningConfig {
                certificates_distance: 0,
                certificates_before: Height::new(939),
            };

            for current in [940u64, 1_000, 10_000] {
                assert_eq!(
                    config.effective_certificates_min_height(Height::new(current)),
                    Height::new(939),
                    "floor 939 must be active at height {current} (> floor)"
                );
            }
        }

        #[test]
        fn config_validates_batch_size() {
            let mut config = Config::default();
            assert!(config.validate().is_ok());

            config.value_sync.batch_size = 10;
            assert!(config.validate().is_ok());

            config.value_sync.batch_size = 1;
            assert!(config.validate().is_ok());

            config.value_sync.batch_size = 0;
            assert!(config.validate().is_err());

            config.value_sync.enabled = false;
            assert!(config.validate().is_ok());
        }

        #[test]
        fn config_default_has_pipeline_sync_off() {
            let config = Config::default();
            assert!(!config.execution.pipeline_sync);
            assert_eq!(
                config.execution.pipeline_sync_min_gap,
                crate::config::ExecutionConfig::DEFAULT_PIPELINE_SYNC_MIN_GAP,
            );
            assert_eq!(
                config.execution.pipeline_sync_peer_probe_timeout,
                crate::config::ExecutionConfig::DEFAULT_PIPELINE_SYNC_PEER_PROBE_TIMEOUT,
            );
            assert_eq!(
                config.execution.pipeline_sync_max_passes,
                crate::config::ExecutionConfig::DEFAULT_PIPELINE_SYNC_MAX_PASSES,
            );
        }

        #[test]
        fn config_rejects_pipeline_sync_on_archive() {
            let mut config = Config::default();
            config.execution.pipeline_sync = true;
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("pipeline_sync requires CL certificate pruning"));

            config.execution.pipeline_sync = false;
            assert!(config.validate().is_ok());
        }

        #[test]
        fn config_accepts_pipeline_sync_with_certificates_distance() {
            let mut config = Config::default();
            config.execution.pipeline_sync = true;
            config.prune.certificates_distance = 1000;
            assert!(config.validate().is_ok());
        }

        #[test]
        fn config_rejects_pipeline_sync_without_value_sync() {
            let mut config = Config::default();
            config.execution.pipeline_sync = true;
            config.prune.certificates_distance = 1000;
            config.value_sync.enabled = false;
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("pipeline_sync requires value_sync.enabled"));

            config.value_sync.enabled = true;
            assert!(config.validate().is_ok());
        }

        #[test]
        fn config_rejects_zero_pipeline_sync_max_passes_when_enabled() {
            let mut config = Config::default();
            config.execution.pipeline_sync = true;
            config.prune.certificates_distance = 1000;
            config.execution.pipeline_sync_max_passes = 0;
            assert!(config.validate().is_err());

            // Disabling the feature removes the constraint.
            config.execution.pipeline_sync = false;
            assert!(config.validate().is_ok());
        }

        #[test]
        fn config_rejects_zero_pipeline_sync_min_gap_when_enabled() {
            let mut config = Config::default();
            config.execution.pipeline_sync = true;
            config.prune.certificates_distance = 1000;
            config.execution.pipeline_sync_min_gap = 0;
            assert!(config.validate().is_err());

            // Disabling the feature removes the constraint.
            config.execution.pipeline_sync = false;
            assert!(config.validate().is_ok());
        }

        #[test]
        fn config_rejects_zero_pipeline_sync_peer_probe_timeout_when_enabled() {
            let mut config = Config::default();
            config.execution.pipeline_sync = true;
            config.prune.certificates_distance = 1000;
            config.execution.pipeline_sync_peer_probe_timeout = std::time::Duration::ZERO;
            assert!(config.validate().is_err());

            config.execution.pipeline_sync = false;
            assert!(config.validate().is_ok());
        }

        #[cfg(feature = "byzantine")]
        #[test]
        fn config_rejects_invalid_byzantine_config() {
            use crate::config::{ByzantineConfig, ByzantineTrigger};

            let mut config = Config::default();
            assert!(config.validate().is_ok());

            // Mutually-exclusive triggers must be rejected. Without the
            // Config::validate() call in start(), an ad-hoc
            // `--byzantine=<JSON>` would reach the engine with this combo.
            config.byzantine = Some(
                ByzantineConfig::new(Some(42))
                    .with_drop_votes(ByzantineTrigger::Always)
                    .with_equivocate_votes(ByzantineTrigger::Always),
            );
            let err = config
                .validate()
                .expect_err("drop_votes + equivocate_votes must be rejected");
            assert!(
                format!("{err:#}").contains("drop_votes and equivocate_votes cannot both be set"),
                "unexpected error: {err:#}"
            );
        }
    }
}

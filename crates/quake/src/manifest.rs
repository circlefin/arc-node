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
use alloy_primitives::Address;
use std::collections::HashSet;
use std::path::Path;

use color_eyre::eyre::{bail, Context, Result};
use indexmap::{IndexMap, IndexSet};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use tracing::warn;

use arc_node_consensus_cli::cmd::start::StartCmd;

use crate::infra;
use crate::latency;
use crate::manifest::raw::RawManifest;
use crate::node::NodeName;
use crate::node::SubnetName;
use crate::testnet;

mod flags;
mod generate;
mod raw;
mod subnets;

/// Minimum EBS root volume size in GiB — matches the AWS lower bound and the CLI `range(8..)` constraint.
pub const MIN_DISK_GB: u32 = 8;

/// EBS volume types accepted by Quake's Terraform.
const SUPPORTED_VOLUME_TYPES: &[&str] = &["gp2", "gp3", "io1", "io2", "st1", "sc1"];

/// Volume types that accept user-provisioned IOPS.
const IOPS_SUPPORTING_VOLUME_TYPES: &[&str] = &["gp3", "io1", "io2"];

/// AWS-side absolute bounds on provisioned IOPS (loosest of gp3/io1/io2 ranges).
/// AWS will reject finer-grained violations (volume-size ratio, per-type maxima) at apply time.
const MIN_VOLUME_IOPS: u32 = 100;
const MAX_VOLUME_IOPS: u32 = 256_000;

pub(crate) fn validate_node_volume(volume_type: Option<&str>, iops: Option<u32>) -> Result<()> {
    if let Some(vt) = volume_type {
        if !SUPPORTED_VOLUME_TYPES.contains(&vt) {
            bail!("node_volume_type must be one of {SUPPORTED_VOLUME_TYPES:?} (got {vt:?})");
        }
    }
    if let Some(iops) = iops {
        let vt = volume_type.unwrap_or("gp3");
        if !IOPS_SUPPORTING_VOLUME_TYPES.contains(&vt) {
            bail!(
                "node_volume_iops is only valid with volume types {IOPS_SUPPORTING_VOLUME_TYPES:?} (got {vt:?})"
            );
        }
        if !(MIN_VOLUME_IOPS..=MAX_VOLUME_IOPS).contains(&iops) {
            bail!(
                "node_volume_iops must be between {MIN_VOLUME_IOPS} and {MAX_VOLUME_IOPS} (got {iops})"
            );
        }
    }
    Ok(())
}

fn validate_consensus_params(cp: &ConsensusParamsOverride) -> Result<()> {
    use arc_consensus_types::bounds;
    use std::time::Duration;

    let checks: &[(&str, Option<u64>, &bounds::Bounds)] = &[
        (
            "timeout_propose_ms",
            cp.timeout_propose_ms,
            &bounds::timeout_propose,
        ),
        (
            "timeout_propose_delta_ms",
            cp.timeout_propose_delta_ms,
            &bounds::timeout_delta,
        ),
        (
            "timeout_prevote_ms",
            cp.timeout_prevote_ms,
            &bounds::timeout_prevote,
        ),
        (
            "timeout_prevote_delta_ms",
            cp.timeout_prevote_delta_ms,
            &bounds::timeout_delta,
        ),
        (
            "timeout_precommit_ms",
            cp.timeout_precommit_ms,
            &bounds::timeout_precommit,
        ),
        (
            "timeout_precommit_delta_ms",
            cp.timeout_precommit_delta_ms,
            &bounds::timeout_delta,
        ),
        (
            "timeout_rebroadcast_ms",
            cp.timeout_rebroadcast_ms,
            &bounds::timeout_rebroadcast,
        ),
        (
            "target_block_time_ms",
            cp.target_block_time_ms,
            &bounds::target_block_time,
        ),
    ];

    for (name, value, bound) in checks {
        if let Some(ms) = value {
            let dur = Duration::from_millis(*ms);
            if !bound.range.contains(&dur) {
                bail!(
                    "consensus_params.{name} = {ms}ms is out of bounds [{:?}..={:?}]",
                    bound.range.start(),
                    bound.range.end(),
                );
            }
        }
    }
    Ok(())
}

fn validate_resource_limits(
    el_cpu_limit: Option<f64>,
    el_memory_limit_gb: Option<f64>,
    cl_cpu_limit: Option<f64>,
    cl_memory_limit_gb: Option<f64>,
) -> Result<()> {
    for (name, value) in [
        ("el_cpu_limit", el_cpu_limit),
        ("cl_cpu_limit", cl_cpu_limit),
        ("el_memory_limit_gb", el_memory_limit_gb),
        ("cl_memory_limit_gb", cl_memory_limit_gb),
    ] {
        if let Some(v) = value {
            if !v.is_finite() || v <= 0.0 {
                bail!("{name} must be a positive finite number (got {v})");
            }
        }
    }
    Ok(())
}

pub(crate) use generate::generate_manifests;
pub(crate) use raw::is_validator;
pub(crate) use raw::ConsensusParamsOverride;
pub(crate) use subnets::Subnets;

/// Structure for deserializing arc-remote-signer keys from JSON file.
#[derive(Deserialize)]
struct ArcRemoteSignerKeysFile {
    keys: Vec<String>,
}

/// Predefined public keys for arc-remote-signer service, embedded from JSON file at compile time.
///
/// These public keys correspond to the following KMS keys in the dev AWS account:
/// - dev/arc/remote-signer/1
/// - dev/arc/remote-signer/2
/// - dev/arc/remote-signer/3
static PREDEFINED_ARC_REMOTE_SIGNER_PUBLIC_KEYS: Lazy<Vec<String>> = Lazy::new(|| {
    const JSON_CONTENT: &str = include_str!("../../../tests/helpers/arc-remote-signer-keys.json");
    let parsed: ArcRemoteSignerKeysFile = serde_json::from_str(JSON_CONTENT)
        .expect("Failed to parse embedded arc-remote-signer-keys.json");
    parsed.keys
});

/// Get an arc-remote-signer public key by key ID.
pub(crate) fn get_predefined_public_key(key_id: RemoteKeyId) -> &'static str {
    &PREDEFINED_ARC_REMOTE_SIGNER_PUBLIC_KEYS[key_id.get() - 1]
}

/// Maximum number of nodes that can use remote signing service.
/// This must match the number of keys in tests/helpers/arc-remote-signer-keys.json.
const MAX_REMOTE_SIGNERS: usize = 3;

/// Default subnet name
pub(crate) const DEFAULT_SUBNET_NAME: &str = "default";

pub(crate) fn default_subnet_singleton() -> Vec<String> {
    vec![DEFAULT_SUBNET_NAME.to_string()]
}

/// Identifier of a predefined signing key for remote signer.
/// Valid values are in the range [1, MAX_REMOTE_SIGNERS].
pub type RemoteKeyId = deranged::RangedUsize<1, MAX_REMOTE_SIGNERS>;

// EL default values passed to cli (overridden by the manifest config)
const EL_DEFAULT_TXPOOL_NOLOCALS: bool = true;
const EL_DEFAULT_BUILDER_DEADLINE: u64 = 1;
const EL_DEFAULT_GPO_MAXPRICE: u64 = 5_000_000_000;
const EL_DEFAULT_HTTP_ENABLE: bool = true;
const EL_DEFAULT_LOG_LEVEL: &str = "debug";
const EL_DEFAULT_RPC_TXFEECAP: u64 = 1000;
const EL_DEFAULT_WS_ENABLE: bool = true;
const EL_DEFAULT_RPC_API: &[&str] = &[
    "admin", "net", "eth", "web3", "debug", "txpool", "trace", "reth",
];
const EL_DEFAULT_ENABLE_ARC_RPC: bool = true;
const EL_DEFAULT_ARC_BUILDER_DEADLINE_MS: u64 = 100;

fn default_rpc_api() -> Vec<String> {
    EL_DEFAULT_RPC_API.iter().map(|s| s.to_string()).collect()
}

/// Execution layer (Reth) transaction pool configuration overrides.
///
/// Reth caps each sub-pool on two independent dimensions — `count` and
/// `size in megabytes` — and treats either as binding. Quake exposes both:
/// the `*_max_count` fields cap transaction count and the `*_max_size` fields
/// cap the cumulative wire size in MB. Either limit alone leaves the pool
/// subject to the other's default (10 000 txs and 20 MB respectively in Reth
/// v1.11), so high-throughput saturation experiments typically need to lift
/// both.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElTxpoolConfig {
    pub pending_max_count: Option<u64>,
    pub pending_max_size: Option<u64>,
    pub basefee_max_count: Option<u64>,
    pub basefee_max_size: Option<u64>,
    pub queued_max_count: Option<u64>,
    pub queued_max_size: Option<u64>,
    pub blobpool_max_count: Option<u64>,
    pub blobpool_max_size: Option<u64>,
    pub max_account_slots: Option<u64>,
    pub lifetime: Option<u64>,
    pub max_batch_size: Option<u64>,
    pub nolocals: bool,
}

impl Default for ElTxpoolConfig {
    fn default() -> Self {
        Self {
            pending_max_count: None,
            pending_max_size: None,
            basefee_max_count: None,
            basefee_max_size: None,
            queued_max_count: None,
            queued_max_size: None,
            blobpool_max_count: None,
            blobpool_max_size: None,
            max_account_slots: None,
            lifetime: None,
            max_batch_size: None,
            nolocals: EL_DEFAULT_TXPOOL_NOLOCALS,
        }
    }
}

/// Execution layer (Reth) payload builder configuration overrides.
///
/// Fields mirror reth's `PayloadBuilderArgs` (`reth-node-core`) and correspond
/// to `--builder.*` CLI flags. Durations are expressed as whole seconds.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElBuilderConfig {
    pub interval: Option<u64>,
    pub deadline: u64,
    pub max_tasks: Option<u64>,
}

impl Default for ElBuilderConfig {
    fn default() -> Self {
        Self {
            interval: None,
            deadline: EL_DEFAULT_BUILDER_DEADLINE,
            max_tasks: None,
        }
    }
}

/// Execution layer (Reth) engine configuration overrides.
///
/// Fields mirror reth's `EngineArgs` (`reth-node-core`) and correspond to
/// `--engine.*` CLI flags.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ElEngineConfig {
    pub disable_state_cache: Option<bool>,
    pub cross_block_cache_size: Option<u64>,
    /// Unset emits no flag, so arc-node-execution's defaults
    /// (`ARC_DEFAULT_NODE_FLAGS`) apply.
    pub persistence_threshold: Option<u64>,
    pub memory_block_buffer_target: Option<u64>,
    /// `Option` so the unset default emits no flag, and
    /// arc-node-execution's own default of 16 (`ARC_DEFAULT_NODE_FLAGS`)
    /// applies; a bare `u64` default of 0 would violate reth's
    /// `> persistence_threshold`.
    pub persistence_backpressure_threshold: Option<u64>,
    pub state_root_fallback: Option<bool>,
    pub share_sparse_trie_with_payload_builder: Option<bool>,
}

/// Execution layer (Reth) storage configuration overrides.
///
/// Fields mirror reth's storage CLI flags and correspond to `--storage.*` flags.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ElStorageConfig {
    pub v2: Option<bool>,
}

/// Execution layer (Reth) static file configuration overrides.
///
/// Fields mirror reth's `StaticFilesArgs` and correspond to `--static-files.*`
/// CLI flags.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ElStaticFilesConfig {
    pub blocks_per_file: ElBlocksPerFileConfig,
}

/// Number of blocks each static file jar holds, per segment.
///
/// Jars are the unit of history expiry, so a segment only loses data once the
/// prune horizon clears a jar boundary. At reth's 500k default that never happens
/// inside a test run. See `scenarios/examples/pruned-genesis.toml`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ElBlocksPerFileConfig {
    pub headers: Option<u64>,
    pub transactions: Option<u64>,
    pub receipts: Option<u64>,
    pub transaction_senders: Option<u64>,
    pub account_change_sets: Option<u64>,
    pub storage_change_sets: Option<u64>,
}

/// Execution layer (Reth) gas price oracle configuration overrides.
///
/// Fields correspond to `--gpo.*` CLI flags.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElGpoConfig {
    pub maxprice: u64,
}

impl Default for ElGpoConfig {
    fn default() -> Self {
        Self {
            maxprice: EL_DEFAULT_GPO_MAXPRICE,
        }
    }
}

/// Execution layer (Reth) HTTP-RPC server configuration overrides.
///
/// Fields correspond to `--http` and `--http.*` CLI flags.
/// `enable = true` maps to `--http`; `api` maps to `--http.api`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElHttpConfig {
    pub enable: bool,
    pub api: Vec<String>,
}

impl Default for ElHttpConfig {
    fn default() -> Self {
        Self {
            enable: EL_DEFAULT_HTTP_ENABLE,
            api: default_rpc_api(),
        }
    }
}

/// Execution layer (Reth) log configuration overrides.
///
/// `level` maps to reth's `-v`/`-vv`/... verbosity flags.
/// Valid values: `"error"`, `"warning"`, `"info"`, `"debug"`, `"trace"`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElLogConfig {
    pub level: String,
}

impl Default for ElLogConfig {
    fn default() -> Self {
        Self {
            level: EL_DEFAULT_LOG_LEVEL.to_string(),
        }
    }
}

/// Execution layer (Reth) RPC server configuration overrides.
///
/// Fields correspond to `--rpc.*` CLI flags.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElRpcConfig {
    pub txfeecap: u64,
}

impl Default for ElRpcConfig {
    fn default() -> Self {
        Self {
            txfeecap: EL_DEFAULT_RPC_TXFEECAP,
        }
    }
}

/// Execution layer (Reth) WebSocket-RPC server configuration overrides.
///
/// Fields correspond to `--ws` and `--ws.*` CLI flags.
/// `enable = true` maps to `--ws`; `api` maps to `--ws.api`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElWsConfig {
    pub enable: bool,
    pub api: Vec<String>,
}

impl Default for ElWsConfig {
    fn default() -> Self {
        Self {
            enable: EL_DEFAULT_WS_ENABLE,
            api: default_rpc_api(),
        }
    }
}

/// Execution layer Arc-specific payload builder overrides.
///
/// Fields correspond to `--arc.builder.*` CLI flags.
/// Durations are in milliseconds.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElArcBuilderConfig {
    /// Payload builder loop deadline in milliseconds.
    /// Maps to `--arc.builder.deadline`.
    pub deadline: u64,
    /// Wait for the in-flight payload build instead of racing an empty block.
    /// Maps to `--arc.builder.wait-for-payload`.
    #[serde(rename = "wait-for-payload", skip_serializing_if = "Option::is_none")]
    pub wait_for_payload: Option<bool>,
}

impl Default for ElArcBuilderConfig {
    fn default() -> Self {
        Self {
            deadline: EL_DEFAULT_ARC_BUILDER_DEADLINE_MS,
            wait_for_payload: None,
        }
    }
}

/// Execution layer transaction-relay configuration overrides.
///
/// Maps to `--arc.tx.relays`: upstream RPC URLs raw-tx submission is
/// relayed to, in priority order, with failover. Empty disables relaying.
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElRelayConfig {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
}

/// Execution layer Arc-specific configuration overrides.
///
/// Groups overrides for `--arc.*` CLI flags.
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElArcConfig {
    /// When true, passes `--arc.expose-pending-txs` to disable the pending-tx
    /// RPC filter. Default false (hidden); flip only on trusted/internal nodes.
    #[serde(default)]
    pub expose_pending_txs: bool,
    pub builder: ElArcBuilderConfig,
    pub tx: ElRelayConfig,
}

/// Execution layer (Reth) pruning configuration for an individual data segment.
///
/// Each segment (sender-recovery, transaction-lookup, receipts, etc.) can be
/// pruned fully or kept for a given number of recent blocks (`distance`).
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ElPruneSegmentConfig {
    pub full: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance: Option<u64>,
}

/// Pruning preset that maps to the `--full` or `--minimal` CLI flag.
///
/// Use this instead of spelling out every `prune.*` segment when one of the
/// built-in presets is sufficient.  Per-segment `prune.*` overrides can be
/// combined with a preset — reth applies the preset first, then individual
/// segment flags take precedence.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ElPruningPreset {
    Full,
    Minimal,
}

impl std::fmt::Display for ElPruningPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(f, "--full"),
            Self::Minimal => write!(f, "--minimal"),
        }
    }
}

/// CL pruning preset — emitted as `--full` or `--minimal` on the CL binary.
/// Mutually exclusive with explicit `cl.config.prune_certificates_distance` /
/// `cl.config.prune_certificates_before` values.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClPruningPreset {
    Full,
    Minimal,
}

impl std::fmt::Display for ClPruningPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(f, "--full"),
            Self::Minimal => write!(f, "--minimal"),
        }
    }
}

/// Execution layer (Reth) pruning configuration overrides.
///
/// Fields correspond to `--prune.*` CLI flags. Segment names use kebab-case
/// to match reth's CLI format (e.g. `sender-recovery`, `account-history`).
///
/// Set `preset` to `"full"` or `"minimal"` as a shorthand for the built-in
/// pruning profiles.  Per-segment fields can override individual segments.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct ElPruneConfig {
    #[serde(default)]
    pub preset: Option<ElPruningPreset>,
    pub sender_recovery: ElPruneSegmentConfig,
    pub transaction_lookup: ElPruneSegmentConfig,
    pub receipts: ElPruneSegmentConfig,
    pub bodies: ElPruneSegmentConfig,
    pub account_history: ElPruneSegmentConfig,
    pub storage_history: ElPruneSegmentConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_interval: Option<u64>,
}

/// Execution layer (Reth) configuration overrides for a node.
///
/// Groups typed overrides for reth CLI flags by subsystem. The struct
/// serializes to a nested TOML table compatible with the `el.config`
/// manifest syntax. Keys map directly to reth CLI flags after flattening
/// (e.g. `txpool.pending_max_count = 10000` → `--txpool.pending-max-count=10000`).
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ElConfigOverride {
    pub txpool: ElTxpoolConfig,
    pub builder: ElBuilderConfig,
    pub engine: ElEngineConfig,
    pub enable_arc_rpc: bool,
    pub disable_discovery: bool,
    pub gpo: ElGpoConfig,
    pub http: ElHttpConfig,
    pub log: ElLogConfig,
    pub rpc: ElRpcConfig,
    pub ws: ElWsConfig,
    /// Unset uses full mesh; `[]` uses no peers; a list uses only those peers.
    pub trusted_peers: Option<Vec<String>>,
    pub trusted_only: bool,
    pub tx_propagation_policy: Option<String>,
    pub arc: ElArcConfig,
    pub prune: ElPruneConfig,
    pub storage: ElStorageConfig,
    pub static_files: ElStaticFilesConfig,
}

impl Default for ElConfigOverride {
    fn default() -> Self {
        Self {
            txpool: ElTxpoolConfig::default(),
            builder: ElBuilderConfig::default(),
            engine: ElEngineConfig::default(),
            enable_arc_rpc: EL_DEFAULT_ENABLE_ARC_RPC,
            disable_discovery: bool::default(),
            gpo: ElGpoConfig::default(),
            http: ElHttpConfig::default(),
            log: ElLogConfig::default(),
            rpc: ElRpcConfig::default(),
            ws: ElWsConfig::default(),
            trusted_peers: None,
            trusted_only: bool::default(),
            tx_propagation_policy: Option::default(),
            arc: ElArcConfig::default(),
            prune: ElPruneConfig::default(),
            storage: ElStorageConfig::default(),
            static_files: ElStaticFilesConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Manifest {
    #[allow(dead_code)]
    pub name: Option<String>,
    #[allow(dead_code)]
    pub description: Option<String>,
    pub latency_emulation: bool,
    pub monitoring_bind_host: Option<String>,
    /// Subnets derived from the manifest
    pub subnets: Subnets,
    /// Docker images for the consensus and execution layers, and their upgrade versions
    pub images: DockerImages,
    /// Map of node name to node metadata
    pub nodes: IndexMap<String, Node>,
    /// Custom node groups from the manifest, preserved in the order they are
    /// defined in the manifest.
    pub node_groups: IndexMap<String, Vec<String>>,
    /// Execution layer initial hardfork name for the network (e.g. "zero8", "zero9")
    pub el_init_hardfork: Option<String>,
    /// EC2 instance type for validator/full nodes (remote only).
    pub node_size: Option<String>,
    /// EC2 instance type for the Control Center (remote only).
    pub cc_size: Option<String>,
    /// Root EBS volume size for nodes in GiB (remote only).
    pub node_disk_gb: Option<u32>,
    /// Root EBS volume size for the Control Center in GiB (remote only).
    pub cc_disk_gb: Option<u32>,
    /// Initial balance for each prefunded account, in whole token units (e.g. 1_000_000 = 1M USDC).
    /// Defaults to 1_000_000 when unset.
    pub extra_account_balance_usdc: Option<u64>,
    /// ProtocolConfig blockGasLimit and genesis header gas limit.
    /// Defaults to 30_000_000 when unset.
    pub block_gas_limit: Option<u64>,
    /// Per-field overrides for `ProtocolConfig.consensusParams` in the genesis.
    /// Declare as `[consensus_params]` in the manifest TOML; omitted fields keep defaults.
    pub consensus_params: Option<ConsensusParamsOverride>,
    /// Root EBS volume type for nodes (e.g. "gp3", "io2") (remote only).
    pub node_volume_type: Option<String>,
    /// Provisioned IOPS for the node root EBS volume (remote only).
    /// Only meaningful for `gp3`, `io1`, and `io2` volume types.
    pub node_volume_iops: Option<u32>,
    /// Place the node data directory on local instance-store NVMe instead of the root EBS
    /// volume (remote only). Requires an instance type with local NVMe; a no-op otherwise.
    pub node_data_on_instance_store: bool,
    /// CPU limit for the EL container (Docker `cpus`). Whole or fractional CPUs.
    pub el_cpu_limit: Option<f64>,
    /// Memory limit for the EL container, in GiB. Fractional values are allowed (e.g. 2.5).
    pub el_memory_limit_gb: Option<f64>,
    /// CPU limit for the CL container (Docker `cpus`). Whole or fractional CPUs.
    pub cl_cpu_limit: Option<f64>,
    /// Memory limit for the CL container, in GiB. Fractional values are allowed (e.g. 1.5).
    pub cl_memory_limit_gb: Option<f64>,
}

impl Manifest {
    #[cfg(test)]
    pub fn new(
        name: Option<String>,
        nodes: &IndexMap<NodeName, Node>,
        node_subnets: &IndexMap<NodeName, Vec<SubnetName>>,
    ) -> Self {
        Self {
            name,
            latency_emulation: true,
            nodes: nodes.clone(),
            subnets: Subnets::new(node_subnets),
            ..Default::default()
        }
    }
}

/// GossipSub configuration for a consensus layer node.
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq)]
pub struct ClGossipSubConfig {
    /// Enable explicit peering for persistent peers
    #[serde(default)]
    pub explicit_peering: bool,

    /// Enable mesh peer scoring / prioritization
    #[serde(default)]
    pub mesh_prioritization: bool,

    /// Network load profile: "low", "average", "high".
    /// When None, defaults to "average".
    #[serde(default)]
    pub load: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Node {
    /// The type of the node
    pub node_type: NodeType,

    /// Consensus layer configuration. Maps directly to `arc-node-consensus start`
    /// CLI flags via [`StartCmd`].
    pub cl_config: StartCmd,

    /// Execution layer (Reth) CLI flags for this node
    pub el_config: ElConfigOverride,

    /// Effective consensus layer image for this node (inline override, else the
    /// node-group override), or `None` to use the global image. Mixed-version networks.
    pub image_cl: Option<String>,

    /// Effective execution layer image for this node. See `image_cl`.
    pub image_el: Option<String>,

    /// The height to start the node at
    pub start_at: Option<u64>,

    /// Data-center region for latency emulation
    pub region: Option<String>,

    /// Persistent peers for the node
    pub cl_persistent_peers: Option<Vec<String>>,

    /// Only allow connections to/from persistent peers on the consensus layer
    pub cl_persistent_peers_only: bool,

    /// GossipSub configuration overrides
    pub cl_gossipsub: ClGossipSubConfig,

    /// Execution layer trusted peer node or group names, resolved to enodes.
    /// Unset uses full mesh; `[]` uses no peers; a list uses only those peers.
    pub el_trusted_peers: Option<Vec<String>>,

    /// Use the remote signing service for this node
    /// using the predefined key with the corresponding index.
    pub remote_signer: Option<RemoteKeyId>,

    /// Enable follow mode (fetch blocks via RPC instead of P2P consensus)
    pub follow: bool,

    /// Node names to fetch blocks from in follow mode
    pub follow_endpoints: Vec<String>,

    /// Start the EL with `--consensus-ipcpath` and point the CL's `--eth-socket` at it,
    /// instead of sharing `--ipcpath` with other IPC clients
    pub consensus_ipc: bool,

    /// Voting power for this validator in the genesis validator set.
    /// Only meaningful for validator nodes. When set, all validators must specify it.
    pub cl_voting_power: Option<u64>,

    /// CL pruning preset — emitted as `--full` or `--minimal` on the CL binary.
    /// Mutually exclusive with explicit `cl.config.prune_certificates_distance` /
    /// `cl.config.prune_certificates_before` values.
    pub cl_prune_preset: Option<ClPruningPreset>,

    /// Address to receive transaction fees and block rewards (--suggested-fee-recipient).
    pub cl_suggested_fee_recipient: Option<Address>,

    /// Mark this node as external (operated by a third party).
    /// External validators are expected to be multi-hop in mesh health checks
    /// rather than fully-connected. Also applies to their dedicated sentries.
    pub external: bool,

    /// Consensus layer upgrade image for this node or `None` to use the global
    /// `image_cl_upgrade`.
    pub image_cl_upgrade: Option<String>,

    /// Execution layer upgrade image for this node or `None` to use the global
    /// `image_el_upgrade`.
    pub image_el_upgrade: Option<String>,

    /// Environment variables for the execution layer (Reth) container, merged
    /// from the global `el.env` table and this node's `el.env` overrides.
    pub el_env: IndexMap<String, String>,

    /// Environment variables for the consensus layer (Malachite) container, merged
    /// from the global `cl.env` table and this node's `cl.env` overrides.
    pub cl_env: IndexMap<String, String>,
}

impl Node {
    pub fn with_node_type(mut self, node_type: NodeType) -> Self {
        self.node_type = node_type;
        self
    }

    pub fn with_cl_persistent_peers(mut self, cl_persistent_peers: Vec<String>) -> Self {
        self.cl_persistent_peers = Some(cl_persistent_peers);
        self
    }

    pub fn with_el_trusted_peers(mut self, el_trusted_peers: Vec<String>) -> Self {
        self.el_trusted_peers = Some(el_trusted_peers);
        self
    }

    pub fn follow(&self) -> bool {
        self.follow
    }

    /// Whether this node takes part in consensus. A node stays out of consensus
    /// when it sets `cl.config.no_consensus`, or when it is a follow node, which
    /// copies finished blocks over RPC from its `follow_endpoints` instead. The
    /// node binary applies the same rule at startup, so quake's start order and
    /// reports match what the node actually does.
    pub fn consensus_enabled(&self) -> bool {
        !self.cl_config.no_consensus && !self.follow
    }

    pub fn follow_endpoints(&self) -> &[String] {
        &self.follow_endpoints
    }

    /// `true` if the node is configured to prune the Malachite CL store (used e.g. for
    /// `quake report` store appendix defaults).
    pub fn cl_store_pruning_configured(&self) -> bool {
        if self.cl_prune_preset.is_some() {
            return true;
        }
        let cmd = &self.cl_config;
        cmd.full
            || cmd.minimal
            || cmd.prune_certificates_distance > 0
            || cmd.prune_certificates_before > 0
    }

    /// Returns the execution layer (Reth) CLI flags for this node, defined in the
    /// manifest file with the `el_config` key.
    /// If not defined, returns an empty vector.
    ///
    /// Pruning preset resolution:
    /// Explicit `el.config.prune.preset` → emitted as `--full` / `--minimal`.
    /// No explicit preset → no preset flag emitted (archive / default).
    ///
    /// Per-segment `prune.*` overrides are always emitted alongside the preset;
    /// reth applies them after the preset so they take precedence.
    pub(crate) fn el_cli_flags(&self) -> Result<Vec<String>> {
        let el_table = toml::Table::try_from(self.el_config.clone())
            .context("Failed to serialize node EL config")?;
        let cli_flags = flags::el_config_to_cli_flags(&el_table);
        let mut cli_flags = flags::filter_reserved_flags(cli_flags);
        cli_flags.retain(|f| !f.starts_with("--prune.preset"));

        if let Some(preset) = self.el_config.prune.preset {
            cli_flags.push(preset.to_string());
        }

        Ok(cli_flags)
    }

    /// Effective `(cl, el)` images for this node: its per-node override for each
    /// layer, else the given global image. Single source of the override-else-global
    /// rule, shared by local and remote resolution so the two cannot drift.
    pub fn effective_images(&self, global_cl: &str, global_el: &str) -> (String, String) {
        (
            self.image_cl
                .clone()
                .unwrap_or_else(|| global_cl.to_string()),
            self.image_el
                .clone()
                .unwrap_or_else(|| global_el.to_string()),
        )
    }

    /// Resolve the upgrade images for `perturb upgrade`: this node's
    /// per-node/per-group override for each layer, else the given global
    /// upgrade image. Returns `Some((cl, el))` when both resolve and `None`
    /// when neither does; a partial pair is rejected so a node never renders
    /// one upgrade container without the other.
    pub fn resolve_upgrade_images(
        &self,
        name: &str,
        global_cl_upgrade: Option<&str>,
        global_el_upgrade: Option<&str>,
    ) -> Result<Option<(String, String)>> {
        let cl = self
            .image_cl_upgrade
            .clone()
            .or_else(|| global_cl_upgrade.map(str::to_string));
        let el = self
            .image_el_upgrade
            .clone()
            .or_else(|| global_el_upgrade.map(str::to_string));
        match (cl, el) {
            (Some(cl), Some(el)) => Ok(Some((cl, el))),
            (None, None) => Ok(None),
            (Some(_), None) => bail!(
                "node '{name}': an upgrade image is set for the consensus layer \
                 but not the execution layer; set image_cl_upgrade and \
                 image_el_upgrade together or neither"
            ),
            (None, Some(_)) => bail!(
                "node '{name}': an upgrade image is set for the execution layer \
                 but not the consensus layer; set image_cl_upgrade and \
                 image_el_upgrade together or neither"
            ),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Clone, Default)]
pub enum NodeType {
    #[default]
    Validator,
    NonValidator,
}

impl Manifest {
    pub fn from_file(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read manifest file: {}", path.display()))?;
        let content = substitute_env_vars(&content)
            .context("Failed to substitute environment variables in manifest")?;
        Self::from_string(&content)
    }

    pub(crate) fn from_string(content: &str) -> Result<Self> {
        let raw: RawManifest = toml::from_str(content).wrap_err("Failed to parse manifest")?;
        let manifest = Manifest::try_from(raw)?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn into_file(self, path: &Path) -> Result<()> {
        let raw_manifest = RawManifest::try_from(self)?;
        std::fs::write(
            path,
            toml::to_string(&raw_manifest).context("Failed to serialize manifest")?,
        )?;
        Ok(())
    }

    /// Per-node upgrade images need the `_u` compose services that only local
    /// infrastructure generates; reject them for remote testnets, mirroring the
    /// global-image guard in [`DockerImages::to_remote`]. A `[group_images.*]`
    /// entry is flattened into these per-node fields during the
    /// `RawManifest` -> `Manifest` conversion, so both sources are caught.
    pub(crate) fn ensure_no_remote_per_node_upgrade(&self) -> Result<()> {
        if let Some((name, _)) = self
            .nodes
            .iter()
            .find(|(_, n)| n.image_cl_upgrade.is_some() || n.image_el_upgrade.is_some())
        {
            bail!(
                "Per-node upgrade images are not supported in remote \
                 infrastructure (node '{name}', set via a [nodes.{name}] \
                 upgrade override or a [group_images.<group>] entry)"
            );
        }
        Ok(())
    }

    /// Returns the names of the validators as defined in the manifest.
    /// e.g., in the manifest:
    /// ```toml
    /// [nodes.validator-blue]
    /// [nodes.validator42]
    /// [nodes.full1]
    /// ```
    /// this method will return `["validator-blue", "validator42"]`.
    pub(crate) fn validator_names(&self) -> Vec<NodeName> {
        self.nodes
            .iter()
            .filter(|(_, node)| node.node_type == NodeType::Validator)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Build the runtime node-group map, including predefined groups
    /// (ALL_NODES, ALL_VALIDATORS, ALL_NON_VALIDATORS).
    pub(crate) fn runtime_node_groups(&self) -> IndexMap<String, Vec<String>> {
        let node_names = self.nodes.keys().cloned().collect::<Vec<_>>();
        raw::build_node_groups(&node_names, &self.node_groups)
    }

    /// Resolve Quake load/spam target selectors to explicit node names.
    ///
    /// A selector is one `--targets` value supplied by the user to commands
    /// such as `quake load` or `quake spam`. Each selector must be
    /// either:
    /// - an exact node name from the manifest, such as `validator1`
    /// - an exact node-group name, such as `ALL_VALIDATORS` or `TRUSTED`
    ///
    /// The returned vector contains only concrete node names. Group selectors
    /// are expanded, duplicate nodes are removed while preserving the first-seen
    /// order, and wildcard selectors like `val*` are rejected.
    pub(crate) fn resolve_node_selectors(&self, selectors: &[String]) -> Result<Vec<NodeName>> {
        let node_groups = self.runtime_node_groups();
        let mut resolved = IndexSet::new();

        for selector in selectors {
            if selector.contains('*') {
                // TODO: support wildcards.
                bail!("Wildcard selectors are not supported for load/spam targets: '{selector}'");
            }

            if let Some(group) = node_groups.get(selector) {
                resolved.extend(group.iter().cloned());
                continue;
            }

            if self.nodes.contains_key(selector) {
                resolved.insert(selector.clone());
                continue;
            }

            bail!("Unknown node or node group '{selector}'");
        }

        Ok(resolved.into_iter().collect())
    }

    /// Resolve node selectors if selectors is Some, or default to all nodes if None.
    pub(crate) fn resolve_optional_node_selectors(
        &self,
        selectors: Option<&[String]>,
    ) -> Result<Vec<NodeName>> {
        let node_names = match selectors {
            None => self.nodes.keys().cloned().collect(),
            Some(sel) => self.resolve_node_selectors(sel)?,
        };
        if node_names.is_empty() {
            bail!("Target selector resolved to zero nodes");
        }
        Ok(node_names)
    }

    /// Collects explicit voting powers from validators, or `None` if none are set.
    pub(crate) fn validator_voting_powers(&self) -> Option<Vec<u64>> {
        let powers: Vec<u64> = self
            .nodes
            .iter()
            .filter(|(_, node)| node.node_type == NodeType::Validator)
            .filter_map(|(_, node)| node.cl_voting_power)
            .collect();

        if powers.is_empty() {
            return None;
        }

        Some(powers)
    }

    pub fn validate(&self) -> Result<()> {
        if self.nodes.is_empty() {
            bail!("At least one node must be defined");
        }

        if let Some(gb) = self.node_disk_gb {
            if gb < MIN_DISK_GB {
                bail!("node_disk_gb must be at least {MIN_DISK_GB} (got {gb})");
            }
        }
        if let Some(gb) = self.cc_disk_gb {
            if gb < MIN_DISK_GB {
                bail!("cc_disk_gb must be at least {MIN_DISK_GB} (got {gb})");
            }
        }
        if let Some(cp) = &self.consensus_params {
            validate_consensus_params(cp)?;
        }
        validate_node_volume(self.node_volume_type.as_deref(), self.node_volume_iops)?;
        validate_resource_limits(
            self.el_cpu_limit,
            self.el_memory_limit_gb,
            self.cl_cpu_limit,
            self.cl_memory_limit_gb,
        )?;

        // Check starting heights
        for (node_name, node) in self.nodes.iter() {
            if let Some(start_at) = node.start_at {
                if start_at == 0 {
                    bail!("Start height cannot be 0 for node '{node_name}'")
                }
            }
        }

        // Check that node regions are valid
        for (node_name, node) in self.nodes.iter() {
            if let Some(region) = node.region.as_ref() {
                if !latency::Region::is_valid(region) {
                    bail!("Invalid region '{}' for node '{}'", region, node_name)
                }
            }
        }

        // Check that we have enough predefined keys for remote signers.
        let remote_signer_count = self
            .nodes
            .values()
            .filter(|node| node.remote_signer.is_some())
            .count();

        if remote_signer_count > MAX_REMOTE_SIGNERS {
            bail!(
                "At most {MAX_REMOTE_SIGNERS} nodes can use the remote signing service, \
                but {remote_signer_count} nodes have it enabled"
            );
        }

        // Check that remote signer key IDs are unique
        let mut used_key_ids = HashSet::new();
        for (node_name, node) in self.nodes.iter() {
            if let Some(key_id) = node.remote_signer {
                if used_key_ids.contains(&key_id) {
                    bail!("Duplicate remote_signer key ID {key_id} for node '{node_name}'");
                }
                used_key_ids.insert(key_id);
            }
        }

        // Emit warning if full node is configured with remote signer,
        // as this could be a misconfiguration.
        // We do not emit an error here in order to allow for setting up a full node
        // intended to become a validator later with the remote signer.
        for (node_name, node) in self.nodes.iter() {
            if node.remote_signer.is_some() && node.node_type != NodeType::Validator {
                warn!("Node '{node_name}' is a full node and does not require remote signer");
                warn!("This could be a misconfiguration, unless the node is intended to become a validator later");
            }
        }

        // Check cl_voting_power: if any validator specifies it, all validators must
        let total_validators = self
            .nodes
            .values()
            .filter(|n| n.node_type == NodeType::Validator)
            .count();
        let validators_with_power = self
            .nodes
            .values()
            .filter(|n| n.node_type == NodeType::Validator && n.cl_voting_power.is_some())
            .count();
        if validators_with_power > 0 && validators_with_power != total_validators {
            bail!(
                "cl_voting_power must be specified for all validators or none; \
                 {validators_with_power} of {total_validators} validators have it set"
            );
        }
        for (node_name, node) in self.nodes.iter() {
            if node.node_type == NodeType::Validator {
                if let Some(0) = node.cl_voting_power {
                    bail!("cl_voting_power must be greater than 0 for validator '{node_name}'");
                }
            }
        }

        // Check that node names in follow_endpoints exist in the manifest
        for (node_name, node) in self.nodes.iter() {
            if node.follow {
                self.contain_nodes(&node.follow_endpoints)
                    .with_context(|| format!("Node '{node_name}' has invalid follow_endpoints"))?;
            }
        }

        // Follow mode pulls blocks over RPC to follow_endpoints. Quake remote resolves those
        // URLs from shared subnets only — no shared subnet means RPC cannot be reached on
        // the private network.
        if !self.subnets.is_empty() {
            for (node_name, node) in self.nodes.iter() {
                if !node.follow {
                    continue;
                }
                for ep in &node.follow_endpoints {
                    if self.subnets.shared_subnets(node_name, ep).is_empty() {
                        warn!(
                            "Node '{node_name}' follows '{ep}' over RPC but they share no subnet — \
                             Quake remote cannot route RPC between them on private networks"
                        );
                    }
                }
            }
        }

        // Check that all persistent peers reference valid node names
        for (node_name, node) in self.nodes.iter() {
            if let Some(peers) = &node.cl_persistent_peers {
                for peer in peers {
                    if !self.nodes.contains_key(peer) {
                        bail!(
                            "Node '{node_name}' has invalid persistent peer '{peer}': \
                            no node with that name exists in the manifest"
                        );
                    }
                }
            }
        }

        // Check that all el_trusted_peers reference valid node names
        for (node_name, node) in self.nodes.iter() {
            if let Some(peers) = &node.el_trusted_peers {
                for peer in peers {
                    if !self.nodes.contains_key(peer) {
                        bail!(
                            "Node '{node_name}' has invalid el_trusted_peers entry '{peer}': \
                            no node with that name exists in the manifest"
                        );
                    }
                }
            }
        }

        // CL persistent peers are resolved to private IPs on shared subnets.
        // Without a shared subnet, Quake would generate an unreachable peer.
        if !self.subnets.is_empty() {
            for (node_name, node) in self.nodes.iter() {
                if let Some(peers) = &node.cl_persistent_peers {
                    for peer in peers {
                        if self.subnets.shared_subnets(node_name, peer).is_empty() {
                            bail!(
                                "Node '{node_name}' has persistent peer '{peer}' but they share \
                                 no subnet. Add a shared subnet or remove the peer."
                            );
                        }
                    }
                }
            }
        }

        // Check that all subnets are connected through bridge nodes.
        self.subnets.validate_topology()?;

        // Validate per-node byzantine configuration.
        #[cfg(feature = "byzantine")]
        for (node_name, node) in self.nodes.iter() {
            let byz = node.cl_config.byzantine.as_ref();
            if let Some(byz) = byz {
                byz.validate().with_context(|| {
                    format!("Invalid byzantine configuration for node '{node_name}'")
                })?;
            }
        }

        Ok(())
    }

    /// Returns the number of validator nodes in the manifest
    pub fn num_validators(&self) -> usize {
        self.nodes
            .values()
            .filter(|node| node.node_type == NodeType::Validator)
            .count()
    }

    /// Returns a mapping from node index (1-based) to predefined signing key for nodes using remote signer
    /// in the order they appear in the manifest.
    ///
    /// # Panics
    /// Panics if there are more nodes with remote signer enabled than predefined keys.
    /// This should not happen if the manifest has been validated before calling this method.
    pub fn public_key_overrides(&self) -> IndexMap<usize, String> {
        let mut overrides = IndexMap::new();

        for (i, node) in self.nodes.values().enumerate() {
            if let Some(key_id) = node.remote_signer {
                overrides.insert(i + 1, get_predefined_public_key(key_id).to_string());
            }
        }

        overrides
    }

    /// Return true iff all given node names exist in the manifest
    pub fn contain_nodes(&self, node_names: &[String]) -> Result<()> {
        for node_name in node_names {
            if !self.nodes.contains_key(node_name) {
                bail!("Node {node_name} not found");
            }
        }
        Ok(())
    }

    /// Build a map from each subnet to a list of nodes in that subnet.
    ///
    /// This is used by Terraform in remote mode to create separate subnets for
    /// each logical network and place nodes in the appropriate subnets.
    pub fn build_network_topology(&self) -> IndexMap<SubnetName, Vec<NodeName>> {
        let mut topology: IndexMap<SubnetName, Vec<NodeName>> = IndexMap::new();
        for (node_name, _) in self.nodes.iter() {
            for subnet in self.subnets.subnets_of(node_name) {
                topology.entry(subnet).or_default().push(node_name.clone());
            }
        }
        topology
    }
}

/// Replaces `${VAR_NAME}` patterns in `content` with values from the environment
/// (including `.env` files discovered by `dotenvy`).
///
/// Only `[A-Za-z_][A-Za-z0-9_]*` names are valid inside `${…}`. Any `${` sequence
/// that doesn't match (e.g. `${}`, `${1FOO}`, `${UN-CLOSED}`) is treated as a
/// malformed placeholder and returns an error.
fn substitute_env_vars(content: &str) -> Result<String> {
    use regex::Regex;
    use std::sync::OnceLock;

    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());

    static MALFORMED_RE: OnceLock<Regex> = OnceLock::new();
    let malformed_re = MALFORMED_RE
        .get_or_init(|| Regex::new(r"\$\{[^}]*\}|\$\{[^}]*$").expect("static regex pattern"));

    // Detect malformed placeholders: any `${…}` that the valid regex doesn't match.
    for m in malformed_re.find_iter(content) {
        if !re.is_match(m.as_str()) {
            bail!(
                "Malformed placeholder '{}' — variable names must match \
                 [A-Za-z_][A-Za-z0-9_]* (e.g. ${{IMAGE_REGISTRY_URL}})",
                m.as_str()
            );
        }
    }

    let mut err = None;
    let result = re.replace_all(content, |caps: &regex::Captures<'_>| {
        if err.is_some() {
            return String::new();
        }
        let full_match = &caps[0];
        let var_name = &caps[1];
        match dotenvy::var(var_name) {
            Ok(value) => value,
            Err(_) => {
                err = Some(color_eyre::eyre::eyre!(
                    "Environment variable '{var_name}' not found (referenced as {full_match})"
                ));
                String::new()
            }
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(result.into_owned()),
    }
}

/// Docker image overrides from the manifest file. All fields are optional.
/// Absent fields use infrastructure-specific defaults when resolved via
/// [`to_local`](Self::to_local) or [`to_remote`](Self::to_remote).
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
pub(crate) struct DockerImages {
    /// Consensus layer image: either unqualified (`arc_consensus:latest`) for local builds
    /// or a full registry path (`ghcr.io/org/repo/arc-consensus:tag`) for remote pulls.
    pub cl: Option<String>,
    /// Execution layer image: same format as `cl`.
    pub el: Option<String>,
    /// Consensus layer upgrade image: used by `quake upgrade` to replace running CL containers.
    pub cl_upgrade: Option<String>,
    /// Execution layer upgrade image: used by `quake upgrade` to replace running EL containers.
    pub el_upgrade: Option<String>,
}

/// Per-node or per-node-group image override for mixed-version networks,
/// covering both the base (`image_cl`/`image_el`) and upgrade
/// (`image_cl_upgrade`/`image_el_upgrade`) images. Absent fields fall back to
/// the global manifest images.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
pub(crate) struct ImageOverride {
    pub image_cl: Option<String>,
    pub image_el: Option<String>,
    pub image_cl_upgrade: Option<String>,
    pub image_el_upgrade: Option<String>,
}

impl DockerImages {
    /// Resolve an explicit image or substitute env vars in a default pattern.
    fn resolve_image(explicit: &Option<String>, default: &str) -> Result<String> {
        match explicit {
            Some(img) => Ok(img.clone()),
            None => substitute_env_vars(default),
        }
    }

    /// Resolve images for local infrastructure, filling in defaults for absent fields.
    pub fn to_local(&self) -> Result<testnet::DockerImages> {
        Ok(testnet::DockerImages {
            cl: Self::resolve_image(&self.cl, infra::local::DEFAULT_IMAGE_CL)?,
            el: Self::resolve_image(&self.el, infra::local::DEFAULT_IMAGE_EL)?,
            cl_upgrade: self.cl_upgrade.clone(),
            el_upgrade: self.el_upgrade.clone(),
        })
    }

    /// Resolve images for remote infrastructure, filling in defaults for absent fields.
    /// Returns an error if any resolved image does not use the `ghcr.io/` registry.
    pub fn to_remote(&self) -> Result<testnet::DockerImages> {
        if self.cl_upgrade.is_some() || self.el_upgrade.is_some() {
            bail!("Upgrading containers is currently not supported in remote infrastructure");
        }

        let images = testnet::DockerImages {
            cl: Self::resolve_image(&self.cl, infra::remote::DEFAULT_IMAGE_CL)?,
            el: Self::resolve_image(&self.el, infra::remote::DEFAULT_IMAGE_EL)?,
            cl_upgrade: None,
            el_upgrade: None,
        };

        for img in [&images.cl, &images.el] {
            if !img.starts_with("ghcr.io/") {
                bail!("Image {img} must start with 'ghcr.io/' for remote mode");
            }
        }

        Ok(images)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deranged::RangedUsize;
    use malachitebft_config::LogLevel;
    use std::env;

    // Check number of nodes, names, types, and order of declaration in the manifest
    fn validate_nodes(
        nodes: &IndexMap<String, Node>,
        expected_node_names: Vec<&'static str>,
        expected_types: Vec<NodeType>,
    ) {
        assert_eq!(nodes.len(), expected_node_names.len());
        nodes.iter().enumerate().for_each(|(i, (name, node))| {
            assert_eq!(name, expected_node_names[i]);
            assert_eq!(node.node_type, expected_types[i]);
        });
    }

    #[test]
    fn test_load_no_nodes() {
        let str = r#"
        name = "testnet"
        description = "test"
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err(), "Expected error because there are no nodes");
    }

    #[test]
    fn test_load_simple_manifest() {
        let str = r#"
        name = "testnet"
        description = "test"
        [nodes.validator1]
        [nodes.validator2]
        [nodes.full1]
        [nodes.full2]
        [nodes.validator3]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // Check first-level keys
        assert_eq!(manifest.name, Some("testnet".to_string()));
        assert_eq!(manifest.description, Some("test".to_string()));

        let expected_node_names = vec!["validator1", "validator2", "full1", "full2", "validator3"];
        let expected_types = vec![
            NodeType::Validator,
            NodeType::Validator,
            NodeType::NonValidator,
            NodeType::NonValidator,
            NodeType::Validator,
        ];
        validate_nodes(&manifest.nodes, expected_node_names, expected_types);

        // Check that latency emulation is enabled by default
        assert!(manifest.latency_emulation);
        assert!(manifest.nodes["validator1"].region.is_none());
        assert!(manifest.nodes["validator2"].region.is_none());
    }

    #[test]
    fn test_load_manifest_with_config() {
        let str = r#"
        name = "testnet"
        description = "test"
        cl.config.log_level = "warn"
        [nodes.validator1]
        cl.config.log_level = "info"
        [nodes.validator2]
        cl.config.discovery_num_outbound_peers = 42
        [nodes.validator3]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // Check top-level keys
        assert_eq!(manifest.name, Some("testnet".to_string()));
        assert_eq!(manifest.description, Some("test".to_string()));

        let expected_node_names = vec!["validator1", "validator2", "validator3"];
        let expected_types = vec![
            NodeType::Validator,
            NodeType::Validator,
            NodeType::Validator,
        ];
        validate_nodes(&manifest.nodes, expected_node_names, expected_types);

        // Node-level config overrides the global default; unset fields fall back to global.
        let v1 = &manifest.nodes["validator1"].cl_config;
        assert_eq!(v1.log_level, Some(LogLevel::Info));

        let v2 = &manifest.nodes["validator2"].cl_config;
        assert_eq!(v2.log_level, Some(LogLevel::Warn));
        assert_eq!(v2.discovery_num_outbound_peers, 42);

        let v3 = &manifest.nodes["validator3"].cl_config;
        assert_eq!(v3.log_level, Some(LogLevel::Warn));
    }

    #[test]
    fn test_load_invalid_global_cl_config() {
        let str = r#"
        cl.config.foo = 1
        [nodes.validator1]
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err(), "Expected global CL config to be invalid");
    }

    #[test]
    fn test_load_invalid_node_config() {
        let str = r#"
        [nodes.validator1]
        cl.config.foo = 1
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err(), "Expected node config to be invalid");
    }

    #[test]
    fn test_rejects_pre_v0_5_0_cl_image() {
        // Pre-v0.5.0 CL releases need a config.toml that Quake no longer
        // generates, so pinning one must fail at manifest load.
        let str = r#"
        image_cl = "arc_consensus:v0.4.0"
        [nodes.validator1]
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        assert!(
            err.to_string().contains("predates v0.5.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_rejects_pre_v0_5_0_cl_upgrade_image() {
        let str = r#"
        image_cl = "arc_consensus:latest"
        image_cl_upgrade = "arc_consensus:v0.4.0"
        [nodes.validator1]
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        assert!(
            err.to_string().contains("predates v0.5.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_per_node_image_override() {
        let str = r#"
        image_cl = "arc_consensus:latest"
        image_el = "arc_execution:latest"
        [nodes.validator1]
        image_cl = "arc_consensus:0.5.0"
        image_el = "arc_execution:0.5.0"
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(
            manifest.nodes["validator1"].image_cl,
            Some("arc_consensus:0.5.0".to_string())
        );
        assert_eq!(
            manifest.nodes["validator1"].image_el,
            Some("arc_execution:0.5.0".to_string())
        );
        // No override stays None; the global image is applied later (nodes.rs).
        assert!(manifest.nodes["validator2"].image_cl.is_none());
        assert!(manifest.nodes["validator2"].image_el.is_none());
    }

    #[test]
    fn test_group_image_override_applies_to_members_only() {
        let str = r#"
        [node_groups]
        OLDIES = ["validator1"]
        [group_images.OLDIES]
        image_cl = "arc_consensus:0.5.0"
        image_el = "arc_execution:0.5.0"
        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(
            manifest.nodes["validator1"].image_cl,
            Some("arc_consensus:0.5.0".to_string())
        );
        assert_eq!(
            manifest.nodes["validator1"].image_el,
            Some("arc_execution:0.5.0".to_string())
        );
        assert!(manifest.nodes["validator2"].image_cl.is_none());
    }

    #[test]
    fn test_per_node_image_overrides_group() {
        let str = r#"
        [node_groups]
        OLDIES = ["validator1"]
        [group_images.OLDIES]
        image_cl = "arc_consensus:0.5.0"
        [nodes.validator1]
        image_cl = "arc_consensus:0.6.0"
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        // The inline node override wins over the group override.
        assert_eq!(
            manifest.nodes["validator1"].image_cl,
            Some("arc_consensus:0.6.0".to_string())
        );
    }

    #[test]
    fn test_rejects_ambiguous_group_images() {
        let str = r#"
        [node_groups]
        A = ["validator1"]
        B = ["validator1"]
        [group_images.A]
        image_cl = "arc_consensus:0.5.0"
        [group_images.B]
        image_cl = "arc_consensus:0.6.0"
        [nodes.validator1]
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        assert!(
            err.to_string().contains("from groups"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_rejects_unknown_group_images_key() {
        let str = r#"
        [group_images.NOPE]
        image_cl = "arc_consensus:0.5.0"
        [nodes.validator1]
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        assert!(
            err.to_string().contains("unknown node group"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_rejects_pre_v0_5_0_per_node_cl_image() {
        let str = r#"
        [nodes.validator1]
        image_cl = "arc_consensus:v0.4.0"
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        assert!(
            err.to_string().contains("predates v0.5.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_rejects_pre_v0_5_0_per_node_cl_upgrade_image() {
        let str = r#"
        [nodes.validator1]
        image_cl_upgrade = "arc_consensus:v0.4.0"
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        assert!(
            err.to_string().contains("predates v0.5.0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_per_node_upgrade_image_override() {
        let str = r#"
        image_cl_upgrade = "arc_consensus:global"
        image_el_upgrade = "arc_execution:global"
        [nodes.validator1]
        image_cl_upgrade = "arc_consensus:v1"
        image_el_upgrade = "arc_execution:v1"
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert_eq!(
            manifest.nodes["validator1"].image_cl_upgrade,
            Some("arc_consensus:v1".to_string())
        );
        assert_eq!(
            manifest.nodes["validator1"].image_el_upgrade,
            Some("arc_execution:v1".to_string())
        );

        // No override stays None; the global upgrade image is applied later
        // (nodes.rs).
        assert!(manifest.nodes["validator2"].image_cl_upgrade.is_none());
        assert!(manifest.nodes["validator2"].image_el_upgrade.is_none());
    }

    #[test]
    fn test_group_upgrade_image_override_applies_to_members() {
        let str = r#"
        [node_groups]
        OLDIES = ["validator1"]
        [group_images.OLDIES]
        image_cl_upgrade = "arc_consensus:0.6.0"
        image_el_upgrade = "arc_execution:0.6.0"
        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(
            manifest.nodes["validator1"].image_cl_upgrade,
            Some("arc_consensus:0.6.0".to_string())
        );
        assert_eq!(
            manifest.nodes["validator1"].image_el_upgrade,
            Some("arc_execution:0.6.0".to_string())
        );
        assert!(manifest.nodes["validator2"].image_cl_upgrade.is_none());
    }

    #[test]
    fn test_per_node_upgrade_overrides_group() {
        let str = r#"
        [node_groups]
        OLDIES = ["validator1"]
        [group_images.OLDIES]
        image_cl_upgrade = "arc_consensus:0.6.0"
        image_el_upgrade = "arc_execution:0.6.0"
        [nodes.validator1]
        image_cl_upgrade = "arc_consensus:0.7.0"
        image_el_upgrade = "arc_execution:0.7.0"
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        // The inline node override wins over the group override.
        assert_eq!(
            manifest.nodes["validator1"].image_cl_upgrade,
            Some("arc_consensus:0.7.0".to_string())
        );
        assert_eq!(
            manifest.nodes["validator1"].image_el_upgrade,
            Some("arc_execution:0.7.0".to_string())
        );
    }

    #[test]
    fn test_resolve_upgrade_images_rejects_partial() {
        // A CL upgrade image with no EL upgrade (and no global EL fallback) is a
        // partial pair and must be rejected.
        let node = Node {
            image_cl_upgrade: Some("arc_consensus:v1".to_string()),
            ..Node::default()
        };
        let err = node
            .resolve_upgrade_images("validator1", None, None)
            .unwrap_err();
        assert!(
            err.to_string().contains("execution layer"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_group_partial_upgrade_pair_rejected() {
        // A group that sets only image_cl_upgrade flattens to a member with a
        // CL upgrade and no EL upgrade. from_string does not reject this — the
        // partial pair is caught by resolve_upgrade_images at node build.
        let str = r#"
        [node_groups]
        OLDIES = ["validator1"]
        [group_images.OLDIES]
        image_cl_upgrade = "arc_consensus:0.6.0"
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(
            manifest.nodes["validator1"].image_cl_upgrade,
            Some("arc_consensus:0.6.0".to_string())
        );
        assert!(manifest.nodes["validator1"].image_el_upgrade.is_none());

        let err = manifest.nodes["validator1"]
            .resolve_upgrade_images("validator1", None, None)
            .unwrap_err();
        assert!(
            err.to_string().contains("execution layer"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_resolve_upgrade_images_fills_from_global() {
        // Overriding only CL is coherent when the global supplies EL.
        let node = Node {
            image_cl_upgrade: Some("arc_consensus:v1".to_string()),
            ..Node::default()
        };
        let (cl, el) = node
            .resolve_upgrade_images("validator1", None, Some("arc_execution:global"))
            .unwrap()
            .expect("both layers resolve");
        assert_eq!(cl, "arc_consensus:v1");
        assert_eq!(el, "arc_execution:global");
    }

    #[test]
    fn test_resolve_upgrade_images_none_when_unset() {
        let node = Node::default();
        assert!(node
            .resolve_upgrade_images("v", None, None)
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_per_node_upgrade_rejected_for_remote() {
        let str = r#"
        [nodes.validator1]
        image_cl_upgrade = "arc_consensus:v1"
        image_el_upgrade = "arc_execution:v1"
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        let err = manifest.ensure_no_remote_per_node_upgrade().unwrap_err();
        assert!(
            err.to_string().contains("remote infrastructure"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_group_upgrade_rejected_for_remote() {
        // A group-sourced upgrade image is flattened into the member's
        // per-node fields, so the remote guard must reject it too.
        let str = r#"
        [node_groups]
        OLDIES = ["validator1"]
        [group_images.OLDIES]
        image_cl_upgrade = "arc_consensus:v1"
        image_el_upgrade = "arc_execution:v1"
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        let err = manifest.ensure_no_remote_per_node_upgrade().unwrap_err();
        assert!(
            err.to_string().contains("remote infrastructure"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_manifest_without_latency_emulation() {
        let str = r#"
        latency_emulation = false
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert!(!manifest.latency_emulation);
    }

    #[test]
    fn test_load_manifest_with_regions() {
        let str = r#"
        [nodes.validator1]
        region = "eu-central-1"
        [nodes.validator2]
        [nodes.full1]
        region = "eu-west-2"
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(
            manifest.nodes["validator1"].region,
            Some("eu-central-1".to_string())
        );
        assert!(manifest.nodes["validator2"].region.is_none());
        assert_eq!(
            manifest.nodes["full1"].region,
            Some("eu-west-2".to_string())
        );
    }

    #[test]
    fn test_load_manifest_with_invalid_region() {
        let str = r#"
        [nodes.validator1]
        region = "InvalidRegion"
        "#;
        let result = Manifest::from_string(str);
        println!("{:?}", result);
        assert!(
            result.is_err(),
            "Expected error because of an invalid region"
        );
    }

    #[test]
    fn test_load_manifest_with_top_level_settings() {
        let str = r#"
        image_cl = "arc_consensus:latest"
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert!(manifest.images.cl.is_some());
        assert_eq!(manifest.images.cl, Some("arc_consensus:latest".to_string()));
    }

    #[test]
    fn test_node_types() {
        let str = r#"
        [nodes.validator0]
        [nodes.non_validator0]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(manifest.nodes.len(), 2);
        assert_eq!(manifest.nodes["validator0"].node_type, NodeType::Validator);
        assert_eq!(
            manifest.nodes["non_validator0"].node_type,
            NodeType::NonValidator
        );
    }

    #[test]
    fn test_node_with_empty_config_uses_global() {
        let str = r#"
        [cl.config]
        no_consensus = true

        [nodes.validator-0]
        cl.config = {}  # explicitly empty
    "#;
        let result = Manifest::from_string(str).unwrap();
        // Verify the node inherited the global config.
        let cfg = &result.nodes["validator-0"].cl_config;
        assert!(cfg.no_consensus);
    }

    #[test]
    fn test_validate_max_remote_signers() {
        let str = r#"
        [nodes.validator1]
        remote_signer = 1
        [nodes.validator2]
        remote_signer = 2
        [nodes.validator3]
        remote_signer = 3
        [nodes.validator4]
        remote_signer = 4
        "#;
        let result = Manifest::from_string(str);

        assert!(result.is_err());
        let err = format!("{:#}", result.unwrap_err());
        // The error message comes from deranged crate when value is out of range
        assert!(err.contains("expected an integer in the valid range"));
    }

    #[test]
    fn test_validate_duplicate_key_ids() {
        let str = r#"
        [nodes.validator1]
        remote_signer = 1
        [nodes.validator2]
        remote_signer = 2
        [nodes.validator3]
        remote_signer = 2
        "#;
        let result = Manifest::from_string(str);

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Duplicate remote_signer key ID 2 for node 'validator3'"));
    }

    #[test]
    fn test_validate_invalid_persistent_peer() {
        let str = r#"
        [nodes.validator1]
        cl_persistent_peers = ["validator2", "nonexistent"]
        [nodes.validator2]
        "#;
        let result = Manifest::from_string(str);

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("invalid persistent peer 'nonexistent'"));
    }

    #[test]
    fn test_validate_persistent_peer_requires_shared_subnet() {
        let str = r#"
        [nodes.validator1]
        subnets = ["A"]
        cl_persistent_peers = ["validator2"]
        [nodes.validator2]
        subnets = ["B"]
        [nodes.bridge]
        subnets = ["A", "B"]
        "#;
        let result = Manifest::from_string(str);

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("share no subnet"));
    }

    #[test]
    fn test_validate_invalid_el_trusted_peers() {
        let str = r#"
        [nodes.validator1.el.config]
        trusted_peers = ["validator2", "nonexistent"]
        [nodes.validator2]
        "#;
        let result = Manifest::from_string(str);

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("invalid el_trusted_peers entry 'nonexistent'"));
    }

    #[test]
    fn test_el_cli_flags_forward_trusted_only_but_not_trusted_peers() {
        let str = r#"
        [nodes.validator1.el.config]
        trusted_peers = ["validator2"]
        trusted_only = true
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        let node = &manifest.nodes["validator1"];

        assert_eq!(node.el_trusted_peers, Some(vec!["validator2".to_string()]));

        let flags = node.el_cli_flags().unwrap();
        assert!(
            flags.iter().any(|flag| flag == "--trusted-only"),
            "trusted_only=true should be forwarded as --trusted-only: {flags:?}"
        );
        assert!(
            !flags.iter().any(|flag| flag.starts_with("--trusted-peers")),
            "trusted_peers is generated by Quake setup and should not be forwarded directly: {flags:?}"
        );
    }

    #[test]
    fn test_validate_valid_cl_persistent_peers() {
        let str = r#"
        [nodes.validator1]
        cl_persistent_peers = ["validator2", "validator3"]
        [nodes.validator2]
        cl_persistent_peers = ["validator1"]
        [nodes.validator3]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert_eq!(
            manifest.nodes["validator1"].cl_persistent_peers,
            Some(vec!["validator2".to_string(), "validator3".to_string()])
        );
        assert_eq!(
            manifest.nodes["validator2"].cl_persistent_peers,
            Some(vec!["validator1".to_string()])
        );
        assert_eq!(manifest.nodes["validator3"].cl_persistent_peers, None);
    }

    #[test]
    fn test_validate_exactly_three_remote_signers() {
        let str = r#"
        [nodes.validator1]
        remote_signer = 1
        [nodes.validator2]
        remote_signer = 2
        [nodes.validator3]
        remote_signer = 3
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        let overrides = manifest.public_key_overrides();
        assert_eq!(overrides.len(), 3);
    }

    #[test]
    fn test_public_key_overrides_sparse_nodes() {
        let str = r#"
        [nodes.validator1]
        [nodes.validator2]
        remote_signer = 1
        [nodes.validator3]
        remote_signer = 2
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // Should only have entries for nodes with remote_signer enabled
        let overrides = manifest.public_key_overrides();
        assert_eq!(overrides.len(), 2);
        assert!(overrides.contains_key(&2));
        assert!(overrides.contains_key(&3));
        assert!(!overrides.contains_key(&1));
    }

    #[test]
    fn test_public_key_overrides_correct_key_assignment() {
        let str = r#"
        [nodes.validator1]
        [nodes.validator2]
        [nodes.validator3]
        remote_signer = 1
        [nodes.validator4]
        remote_signer = 2
        [nodes.validator5]
        remote_signer = 3
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        let overrides = manifest.public_key_overrides();
        assert_eq!(overrides.len(), 3);
        assert_eq!(
            overrides.get(&3).unwrap(),
            "0x22faef225605e08abb380a5da398b609b6641cd7d1e4d718cc0fe6ecd8a2a094"
        );
        assert_eq!(
            overrides.get(&4).unwrap(),
            "0x784ad3ae1bbac71ff39311bca0de2517cdfa727857c5a2a5cbf395d9af3af43a"
        );
        assert_eq!(
            overrides.get(&5).unwrap(),
            "0x65957d56ed7cdd8e9f55e2f4cc2905fe337ac7f05d74f2f17280a7489ee24413"
        );
    }

    #[test]
    fn test_validate_full_node_can_use_remote_signer() {
        let str = r#"
            [nodes.full1]
            remote_signer = 1
            "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert_eq!(
            manifest.nodes["full1"].remote_signer,
            Some(RangedUsize::new_static::<1>())
        );
        assert!(manifest.public_key_overrides().contains_key(&1));
    }

    #[test]
    fn test_el_config_inherits_defaults() {
        // Manifest with no EL config should inherit all defaults
        let str = r#"
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // Check defaults are applied.
        // (just checking a subset of them here).
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--http".to_string()));
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--ws".to_string()));
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("disable-discovery")));
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--txpool.nolocals".to_string()));
    }

    #[test]
    fn test_persistence_backpressure_threshold_override() {
        // Set: emits the reth flag. Unset: omits it so
        // arc-node-execution's default 16 applies.
        let set = r#"
        [nodes.validator1]
        el.config.engine.persistence_backpressure_threshold = 100000
        "#;
        let flags = Manifest::from_string(set).unwrap().nodes["validator1"]
            .el_cli_flags()
            .unwrap();
        assert!(flags.contains(&"--engine.persistence-backpressure-threshold=100000".to_string()));

        let unset = r#"
        [nodes.validator1]
        "#;
        let flags = Manifest::from_string(unset).unwrap().nodes["validator1"]
            .el_cli_flags()
            .unwrap();
        assert!(!flags
            .iter()
            .any(|f| f.contains("persistence-backpressure-threshold")));
    }

    #[test]
    fn test_el_config_global_overrides_defaults() {
        // Manifest global EL config should override specific defaults
        let str = r#"
        [el.config]
        disable_discovery = false
        txpool.nolocals = false
        engine.persistence_threshold = 10
        rpc.txfeecap = 500

        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // Boolean overrides: false means flag is omitted
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("disable-discovery")));
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("txpool.nolocals")));
        assert!(!manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("disable-discovery")));
        assert!(!manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("txpool.nolocals")));

        // Value overrides: new values replace defaults
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--engine.persistence-threshold=10".to_string()));
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--engine.persistence-threshold=0".to_string()));
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--rpc.txfeecap=500".to_string()));
        assert!(manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--engine.persistence-threshold=10".to_string()));
        assert!(!manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--engine.persistence-threshold=0".to_string()));
        assert!(manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--rpc.txfeecap=500".to_string()));

        // Defaults that weren't overridden should still be present
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--http".to_string()));
        assert!(manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--http".to_string()));
    }

    #[test]
    fn test_el_config_txpool_subpool_size_flags() {
        // Setting `txpool.*_max_size` in the manifest must emit the corresponding
        // `--txpool.*-max-size=N` Reth CLI flag for every node. Reth caps each
        // sub-pool on both count and size in MB independently, so the size
        // dimension must be tunable from the manifest just like count.
        let str = r#"
        [el.config.txpool]
        pending_max_size = 200
        basefee_max_size = 100
        queued_max_size = 150
        blobpool_max_size = 50
        blobpool_max_count = 75

        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        for node_name in ["validator1", "validator2"] {
            let flags = manifest.nodes[node_name].el_cli_flags().unwrap();
            assert!(
                flags.contains(&"--txpool.pending-max-size=200".to_string()),
                "{node_name} missing pending-max-size flag: {flags:?}"
            );
            assert!(
                flags.contains(&"--txpool.basefee-max-size=100".to_string()),
                "{node_name} missing basefee-max-size flag: {flags:?}"
            );
            assert!(
                flags.contains(&"--txpool.queued-max-size=150".to_string()),
                "{node_name} missing queued-max-size flag: {flags:?}"
            );
            assert!(
                flags.contains(&"--txpool.blobpool-max-size=50".to_string()),
                "{node_name} missing blobpool-max-size flag: {flags:?}"
            );
            assert!(
                flags.contains(&"--txpool.blobpool-max-count=75".to_string()),
                "{node_name} missing blobpool-max-count flag: {flags:?}"
            );
        }
    }

    #[test]
    fn test_el_config_engine_share_sparse_trie_with_payload_builder() {
        // `share_sparse_trie_with_payload_builder = true` must emit the bare
        // `--engine.share-sparse-trie-with-payload-builder` flag, which reth
        // parses as a presence flag. `false` or absent must emit nothing,
        // since the flag defaults to false in reth.
        let flag = "--engine.share-sparse-trie-with-payload-builder".to_string();

        let enabled = r#"
        [el.config.engine]
        share_sparse_trie_with_payload_builder = true

        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(enabled).unwrap();
        for node in ["validator1", "validator2"] {
            let flags = manifest.nodes[node].el_cli_flags().unwrap();
            assert!(
                flags.contains(&flag),
                "{node}: true must emit the bare flag, got: {flags:?}"
            );
        }

        let disabled = r#"
        [el.config.engine]
        share_sparse_trie_with_payload_builder = false

        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(disabled).unwrap();
        for node in ["validator1", "validator2"] {
            let flags = manifest.nodes[node].el_cli_flags().unwrap();
            assert!(
                !flags.iter().any(|f| f.contains("share-sparse-trie")),
                "{node}: false must emit no flag, got: {flags:?}"
            );
        }

        let unset = r#"
        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(unset).unwrap();
        for node in ["validator1", "validator2"] {
            let flags = manifest.nodes[node].el_cli_flags().unwrap();
            assert!(
                !flags.iter().any(|f| f.contains("share-sparse-trie")),
                "{node}: absent must emit no flag, got: {flags:?}"
            );
        }
    }

    #[test]
    fn test_el_config_per_node_overrides_all() {
        // Per-node EL config should override both defaults and manifest global
        // (for both boolean and value flags)
        let str = r#"
        [el.config]
        disable_discovery = false
        builder.deadline = 10

        [nodes.validator1]
        el.config.engine.persistence_threshold = 1
        el.config.builder.deadline = 5

        [nodes.validator-blue]
        el.config.disable_discovery = true

        [nodes.validator3]
        [nodes.validator4]
        el.config.http.enable = false
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // validator1: inherits global bool override (no disable-discovery),
        // overrides engine.persistence-threshold (default) and builder.deadline (global)
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("disable-discovery")));
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--engine.persistence-threshold=1".to_string()));
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--builder.deadline=5".to_string()));
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--builder.deadline=10".to_string()));

        // validator-blue: overrides the global boolean back to true
        assert!(manifest.nodes["validator-blue"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--disable-discovery".to_string()));

        // validator3: inherits global overrides (no disable-discovery, deadline=10)
        assert!(!manifest.nodes["validator3"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("disable-discovery")));
        assert!(manifest.nodes["validator3"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--builder.deadline=10".to_string()));

        // validator4: disables http (overrides default http.enable=true)
        assert!(!manifest.nodes["validator4"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f == "--http"));

        // check that all nodes inherit the defaults
        // checking only txpool.nolocals here as an example.
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--txpool.nolocals".to_string()));
        assert!(manifest.nodes["validator-blue"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--txpool.nolocals".to_string()));
        assert!(manifest.nodes["validator3"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--txpool.nolocals".to_string()));
        assert!(manifest.nodes["validator4"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--txpool.nolocals".to_string()));
    }

    #[test]
    fn test_el_config_per_node_only_overrides_defaults() {
        // Per-node EL config should override defaults directly if there is no
        // global EL config.
        let str = r#"
        [nodes.validator1]
        el.config.engine.persistence_threshold = 1

        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // validator1: overrides engine.persistence-threshold, but inherits
        // other defaults
        // (just checking a subset of the defaults here).
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--engine.persistence-threshold=1".to_string()));
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--engine.persistence-threshold=0".to_string()));
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--http".to_string()));
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("disable-discovery")));

        // validator2: inherits all defaults unchanged
        // (just checking a subset of them here). Persistence flags are left
        // to arc-node-execution's defaults.
        assert!(!manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(
                |f| f.contains("persistence-threshold") || f.contains("memory-block-buffer-target")
            ));
        assert!(manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--http".to_string()));
    }

    #[test]
    fn test_el_config_array_values() {
        // Array values should be joined with commas
        let str = r#"
        [el.config]
        http.api = ["admin", "debug"]

        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // Array is joined as comma-separated value
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--http.api=admin,debug".to_string()));
        // Default array is overridden
        // the default array is
        // http.api = ["admin", "net", "eth", "web3", "debug", "txpool", "trace", "reth"]
        // so this check confirms that no flag contains both "eth" and "http.api".
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("eth") && f.contains("http.api")));
    }

    #[test]
    fn test_el_pruning_no_preset_without_explicit_config() {
        let str = r#"
        [nodes.val1]
        [nodes.full1]
        [nodes.sentry]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // Without explicit preset, no preset flag is emitted for any node type.
        for name in &["val1", "full1", "sentry"] {
            let flags = manifest.nodes[*name].el_cli_flags().unwrap();
            assert!(
                !flags.contains(&"--full".to_string()),
                "{name}: unexpected --full"
            );
            assert!(
                !flags.contains(&"--minimal".to_string()),
                "{name}: unexpected --minimal"
            );
        }
    }

    #[test]
    fn test_el_pruning_explicit_preset_full() {
        let str = r#"
        [nodes.sentry]
        el.config.prune.preset = "full"
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        manifest.validate().unwrap();

        let flags = manifest.nodes["sentry"].el_cli_flags().unwrap();
        assert!(
            flags.contains(&"--full".to_string()),
            "explicit preset = full should emit --full, got: {flags:?}",
        );
        assert!(!flags.contains(&"--minimal".to_string()));
        assert!(
            !flags.iter().any(|f| f.contains("prune.preset")),
            "preset field must not leak as a CLI flag, got: {flags:?}",
        );
    }

    #[test]
    fn test_el_pruning_explicit_preset_minimal() {
        let str = r#"
        [nodes.sentry]
        el.config.prune.preset = "minimal"
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        manifest.validate().unwrap();

        let flags = manifest.nodes["sentry"].el_cli_flags().unwrap();
        assert!(
            flags.contains(&"--minimal".to_string()),
            "explicit preset = minimal should emit --minimal, got: {flags:?}",
        );
        assert!(!flags.contains(&"--full".to_string()));
    }

    #[test]
    fn test_el_pruning_preset_with_segment_overrides() {
        let str = r#"
        [nodes.sentry]
        el.config.prune.preset = "full"
        el.config.prune.bodies.distance = 100
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        manifest.validate().unwrap();

        let flags = manifest.nodes["sentry"].el_cli_flags().unwrap();
        assert!(
            flags.contains(&"--full".to_string()),
            "preset should be emitted alongside segment overrides, got: {flags:?}",
        );
        assert!(
            flags.iter().any(|f| f.contains("prune.bodies.distance")),
            "segment override should be emitted, got: {flags:?}",
        );
    }

    #[test]
    fn test_el_pruning_preset_roundtrip() {
        let toml_str = r#"
        image_cl = "arc_consensus:latest"
        el.config.prune.preset = "minimal"
        el.config.prune.bodies.distance = 100

        [nodes.val1]
        [nodes.sentry]
        el.config.prune.preset = "full"
        "#;

        let manifest1 = Manifest::from_string(toml_str).unwrap();
        assert_eq!(
            manifest1.nodes["val1"].el_config.prune.preset,
            Some(ElPruningPreset::Minimal),
        );
        assert_eq!(
            manifest1.nodes["sentry"].el_config.prune.preset,
            Some(ElPruningPreset::Full),
        );

        // Serialize back and re-parse
        let raw = crate::manifest::raw::RawManifest::try_from(manifest1).unwrap();
        let serialized = toml::to_string(&raw).unwrap();
        let manifest2 = Manifest::from_string(&serialized).unwrap();

        assert_eq!(
            manifest2.nodes["val1"].el_config.prune.preset,
            Some(ElPruningPreset::Minimal),
            "preset must survive round-trip for val1",
        );
        assert_eq!(
            manifest2.nodes["sentry"].el_config.prune.preset,
            Some(ElPruningPreset::Full),
            "preset must survive round-trip for sentry",
        );
        assert_eq!(
            manifest2.nodes["val1"].el_config.prune.bodies.distance,
            Some(100),
            "bodies.distance must survive round-trip",
        );
    }

    #[test]
    fn test_arc_builder_deadline() {
        // Global arc.builder.deadline applies to all nodes
        let str = r#"
        el.config.arc.builder.deadline = 300

        [nodes.validator1]
        [nodes.validator2]
        el.config.arc.builder.deadline = 500
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // validator1 inherits global
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--arc.builder.deadline=300".to_string()));

        // validator2 overrides with per-node value
        assert!(manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--arc.builder.deadline=500".to_string()));
        assert!(!manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--arc.builder.deadline=300".to_string()));
    }

    #[test]
    fn test_arc_builder_deadline_default_when_unset() {
        let str = r#"
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--arc.builder.deadline=100".to_string()));
    }

    #[test]
    fn test_rpc_forwarder_is_rejected() {
        let str = r#"
        [nodes.validator1]
        el.config.rpc.forwarder = "http://sentry:8545"
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("forwarder") || msg.contains("unknown field"),
            "rpc.forwarder should be rejected, got: {msg}"
        );
    }

    #[test]
    fn test_arc_tx_relays_set_in_priority_order() {
        let str = r#"
        [nodes.full1]
        el.config.arc.tx.relays = ["http://validator1_el:8545", "http://validator2_el:8545"]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert!(manifest.nodes["full1"].el_cli_flags().unwrap().contains(
            &"--arc.tx.relays=http://validator1_el:8545,http://validator2_el:8545".to_string()
        ));
    }

    #[test]
    fn test_arc_tx_relays_omitted_when_unset() {
        let str = r#"
        [nodes.full1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert!(!manifest.nodes["full1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("arc.tx.relays")));
    }

    #[test]
    fn test_arc_builder_wait_for_payload() {
        let str = r#"
        el.config.arc.builder.wait-for-payload = false

        [nodes.validator1]
        [nodes.validator2]
        el.config.arc.builder.wait-for-payload = true
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        // validator1 inherits global (false)
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--arc.builder.wait-for-payload=false".to_string()));

        // validator2 overrides with per-node value (true)
        assert!(manifest.nodes["validator2"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--arc.builder.wait-for-payload=true".to_string()));
    }

    #[test]
    fn test_arc_expose_pending_txs_parses_and_emits_flag() {
        let str = r#"
        [nodes.validator1]
        el.config.arc.expose_pending_txs = true
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert!(
            manifest.nodes["validator1"]
                .el_config
                .arc
                .expose_pending_txs
        );
        assert!(manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .contains(&"--arc.expose-pending-txs".to_string()));
    }

    #[test]
    fn test_arc_expose_pending_txs_omitted_when_unset() {
        let str = r#"
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert!(
            !manifest.nodes["validator1"]
                .el_config
                .arc
                .expose_pending_txs
        );
        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("expose-pending-txs")));
    }

    #[test]
    fn test_arc_hide_pending_txs_stale_field_rejected() {
        let str = r#"
        [nodes.validator1]
        el.config.arc.hide_pending_txs = true
        "#;
        let err = Manifest::from_string(str).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("hide_pending_txs") || msg.contains("unknown field"),
            "stale field should trigger deny_unknown_fields error, got: {msg}"
        );
    }

    #[test]
    fn test_arc_builder_wait_for_payload_omitted_when_unset() {
        let str = r#"
        [nodes.validator1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert!(!manifest.nodes["validator1"]
            .el_cli_flags()
            .unwrap()
            .iter()
            .any(|f| f.contains("wait-for-payload")));
    }

    #[test]
    fn test_node_groups() {
        let str = r#"
        [node_groups]
        FULL_NODES = ["full1", "full2"]
        TRUSTED = ["ALL_VALIDATORS", "FULL_NODES", "other_node"]

        [nodes.validator1]
        cl_persistent_peers = ["TRUSTED"]
        [nodes.validator2]
        [nodes.validator3]
        [nodes.validator4]
        [nodes.full1]
        cl_persistent_peers = ["ALL_NON_VALIDATORS"]
        [nodes.full2]
        cl_persistent_peers = ["ALL_VALIDATORS"]
        [nodes.sentry]
        cl_persistent_peers = ["ALL_NODES"]
        [nodes.other_node]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        assert_eq!(manifest.nodes.len(), 8);
        assert_eq!(
            manifest.nodes["validator1"].cl_persistent_peers,
            Some(vec![
                "validator2".to_string(),
                "validator3".to_string(),
                "validator4".to_string(),
                "full1".to_string(),
                "full2".to_string(),
                "other_node".to_string(),
            ])
        );
        assert_eq!(
            manifest.nodes["full1"].cl_persistent_peers,
            Some(vec![
                "full2".to_string(),
                "sentry".to_string(),
                "other_node".to_string(),
            ])
        );
        assert_eq!(
            manifest.nodes["full2"].cl_persistent_peers,
            Some(vec![
                "validator1".to_string(),
                "validator2".to_string(),
                "validator3".to_string(),
                "validator4".to_string(),
            ])
        );
        assert_eq!(
            manifest.nodes["sentry"].cl_persistent_peers,
            Some(vec![
                "validator1".to_string(),
                "validator2".to_string(),
                "validator3".to_string(),
                "validator4".to_string(),
                "full1".to_string(),
                "full2".to_string(),
                "other_node".to_string(),
            ])
        );
    }

    #[test]
    fn test_runtime_node_groups_include_predefined_and_custom() {
        let str = r#"
        [node_groups]
        FULL_NODES = ["full1", "full2"]
        TRUSTED = ["ALL_VALIDATORS", "FULL_NODES", "other_node"]

        [nodes.validator1]
        [nodes.validator2]
        [nodes.full1]
        [nodes.full2]
        [nodes.other_node]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        let runtime_groups = manifest.runtime_node_groups();

        assert_eq!(
            runtime_groups["ALL_NODES"],
            vec![
                "validator1".to_string(),
                "validator2".to_string(),
                "full1".to_string(),
                "full2".to_string(),
                "other_node".to_string(),
            ]
        );
        assert_eq!(
            runtime_groups["ALL_VALIDATORS"],
            vec!["validator1".to_string(), "validator2".to_string(),]
        );
        assert_eq!(
            runtime_groups["ALL_NON_VALIDATORS"],
            vec![
                "full1".to_string(),
                "full2".to_string(),
                "other_node".to_string(),
            ]
        );
        assert_eq!(
            runtime_groups["FULL_NODES"],
            vec!["full1".to_string(), "full2".to_string(),]
        );
        assert_eq!(
            runtime_groups["TRUSTED"],
            vec![
                "validator1".to_string(),
                "validator2".to_string(),
                "full1".to_string(),
                "full2".to_string(),
                "other_node".to_string(),
            ]
        );
    }

    // Test deduplication across the final list of nodes after resolving groups.
    #[test]
    fn test_resolve_node_selectors_dedupes_after_expansion() {
        let str = r#"
        [node_groups]
        FULL_NODES = ["full1", "full2"]
        TRUSTED = ["ALL_VALIDATORS", "FULL_NODES", "other_node"]

        [nodes.validator1]
        [nodes.validator2]
        [nodes.full1]
        [nodes.full2]
        [nodes.sentry]
        [nodes.other_node]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        let selectors = vec![
            "TRUSTED".to_string(),
            "full1".to_string(),
            "ALL_NON_VALIDATORS".to_string(),
        ];

        assert_eq!(
            manifest.resolve_node_selectors(&selectors).unwrap(),
            vec![
                "validator1".to_string(),
                "validator2".to_string(),
                "full1".to_string(),
                "full2".to_string(),
                "other_node".to_string(),
                "sentry".to_string(),
            ]
        );
    }

    #[test]
    fn test_node_group_forward_reference_rejected() {
        let str = r#"
        [node_groups]
        TRUSTED = ["FULL_NODES", "validator1"]
        FULL_NODES = ["full1", "full2"]

        [nodes.validator1]
        [nodes.full1]
        [nodes.full2]
        "#;

        let err = Manifest::from_string(str).unwrap_err();
        assert!(
            err.to_string().contains("invalid node name 'FULL_NODES'"),
            "forward references to later-defined groups should be rejected: {err}"
        );
    }

    #[test]
    fn test_resolve_node_selectors_rejects_unknown_names_and_wildcards() {
        let str = r#"
        [nodes.validator1]
        [nodes.validator2]
        "#;
        let manifest = Manifest::from_string(str).unwrap();

        let unknown = manifest
            .resolve_node_selectors(&["missing".to_string()])
            .unwrap_err();
        assert!(unknown.to_string().contains("Unknown node or node group"));

        let wildcard = manifest
            .resolve_node_selectors(&["val*".to_string()])
            .unwrap_err();
        assert!(wildcard
            .to_string()
            .contains("Wildcard selectors are not supported"));
    }

    #[test]
    fn test_node_group_with_non_existing_node() {
        let str = r#"
        [node_groups]
        INVALID = ["invalid", "ALL_NODES"]
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err());
    }

    // Test deduplication within a group definition
    #[test]
    fn test_node_group_with_repeated_elements() {
        let str = r#"
        [node_groups]
        GROUP_A = ["a", "b"]
        GROUP_B = ["GROUP_A", "a", "c"]
        [nodes.a]
        [nodes.b]
        [nodes.c]
        [nodes.d]
        cl_persistent_peers = ["GROUP_B"]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(
            manifest.nodes["d"].cl_persistent_peers,
            Some(vec!["a".to_string(), "b".to_string(), "c".to_string(),])
        );
    }

    #[test]
    fn test_node_with_group_name() {
        let str = r#"
        [node_groups]
        GROUP_A = ["a", "b"]
        [nodes.GROUP_A]
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err());

        // predefined group names should also not be allowed as node name
        let str = r#"
        [nodes.ALL_NODES]
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err());
    }

    #[test]
    fn test_reserved_node_group_names_are_rejected() {
        struct Case {
            group_name: &'static str,
        }

        let cases = [
            Case {
                group_name: raw::NODE_GROUP_ALL,
            },
            Case {
                group_name: raw::NODE_GROUP_VALIDATORS,
            },
            Case {
                group_name: raw::NODE_GROUP_NON_VALIDATORS,
            },
        ];

        for case in cases {
            let toml = format!(
                r#"
                [node_groups]
                {group_name} = ["full1"]

                [nodes.validator1]
                [nodes.full1]
                "#,
                group_name = case.group_name,
            );

            let err = Manifest::from_string(&toml).unwrap_err();
            assert!(
                err.to_string().contains("reserved built-in group name"),
                "group '{}' should be rejected: {err}",
                case.group_name,
            );
        }
    }

    #[test]
    fn test_load_multiple_subnets() {
        let str = r#"
        [nodes.validator1]
        subnets = ["A"]
        [nodes.validator2]
        subnets = ["A", "default"]
        [nodes.validator3]
        subnets = ["default"]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn test_load_multiple_subnets_chained() {
        let str = r#"
        [nodes.validator1]
        subnets = ["A"]
        [nodes.validator2]
        subnets = ["A", "B"]
        [nodes.validator3]
        subnets = ["B", "C"]
        [nodes.validator4]
        subnets = ["C", "default"]
        [nodes.validator5]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn test_load_disconnected_subnets() {
        let str = r#"
        [nodes.validator1]
        subnets = ["A"]
        [nodes.validator2]
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err());
    }

    #[test]
    fn test_load_disconnected_multi_subnets() {
        let str = r#"
        [nodes.validator1]
        subnets = ["A", "C"]
        [nodes.validator2]
        subnets = ["B", "default"]
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err());
    }

    #[test]
    fn test_max_remote_signers_matches_json_keys() {
        // Ensure MAX_REMOTE_SIGNERS is synchronized with the number of keys
        // in tests/helpers/arc-remote-signer-keys.json
        assert_eq!(
            MAX_REMOTE_SIGNERS,
            PREDEFINED_ARC_REMOTE_SIGNER_PUBLIC_KEYS.len(),
            "MAX_REMOTE_SIGNERS ({}) must match the number of keys in arc-remote-signer-keys.json ({})",
            MAX_REMOTE_SIGNERS,
            PREDEFINED_ARC_REMOTE_SIGNER_PUBLIC_KEYS.len()
        );
    }

    #[test]
    fn test_voting_power_all_validators_specified() {
        let str = r#"
        [nodes.validator1]
        cl_voting_power = 2000
        [nodes.validator2]
        cl_voting_power = 1000
        [nodes.full1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(manifest.validator_voting_powers(), Some(vec![2000, 1000]));
    }

    #[test]
    fn test_voting_power_none_specified() {
        let str = r#"
        [nodes.validator1]
        [nodes.validator2]
        [nodes.full1]
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(manifest.validator_voting_powers(), None);
    }

    #[test]
    fn test_voting_power_partial_is_error() {
        let str = r#"
        [nodes.validator1]
        cl_voting_power = 2000
        [nodes.validator2]
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("cl_voting_power must be specified for all validators or none"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_voting_power_zero_is_error() {
        let str = r#"
        [nodes.validator1]
        cl_voting_power = 2000
        [nodes.validator2]
        cl_voting_power = 0
        "#;
        let result = Manifest::from_string(str);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("cl_voting_power must be greater than 0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_voting_power_on_non_validator_ignored() {
        let str = r#"
        [nodes.validator1]
        [nodes.full1]
        cl_voting_power = 9999
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        assert_eq!(manifest.validator_voting_powers(), None);
        assert_eq!(manifest.nodes["full1"].cl_voting_power, Some(9999));
    }

    #[test]
    fn test_voting_power_roundtrip() {
        let str = r#"
        image_cl = "arc_consensus:latest"
        [nodes.validator1]
        cl_voting_power = 2000
        [nodes.validator2]
        cl_voting_power = 1000
        "#;
        let manifest = Manifest::from_string(str).unwrap();
        let raw = RawManifest::try_from(manifest.clone()).unwrap();
        let toml_str = toml::to_string(&raw).unwrap();
        let manifest2 = Manifest::from_string(&toml_str).unwrap();
        assert_eq!(
            manifest.validator_voting_powers(),
            manifest2.validator_voting_powers()
        );
    }

    #[test]
    fn test_scenario_toml_files_are_valid() {
        unsafe { env::set_var("IMAGE_REGISTRY_URL", "ghcr.io/test-org/test-repo") };
        unsafe { env::set_var("QUAKE_IMAGE_TAG", "quake-deadbeef-dev") };
        let scenarios_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios");
        let toml_files: Vec<_> = [
            scenarios_dir.as_path(),
            scenarios_dir.join("examples").as_path(),
        ]
        .iter()
        .flat_map(|dir| {
            std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("Failed to read directory {}: {}", dir.display(), e))
                .filter_map(|entry| {
                    let path = entry.expect("Failed to read directory entry").path();
                    (path.is_file() && path.extension().is_some_and(|ext| ext == "toml"))
                        .then_some(path)
                })
        })
        .collect();

        assert!(
            !toml_files.is_empty(),
            "No TOML files found in scenarios directories"
        );

        for path in &toml_files {
            Manifest::from_file(path).unwrap_or_else(|e| {
                panic!("Failed to create Manifest from {}: {}", path.display(), e)
            });
        }

        let upgrade = Manifest::from_file(&scenarios_dir.join("examples/5nodes_upgrade.toml"))
            .expect("5nodes_upgrade.toml should load");
        assert_eq!(upgrade.el_init_hardfork.as_deref(), Some("zero6"));
        assert_eq!(
            upgrade.images.cl.as_deref(),
            Some("ghcr.io/test-org/test-repo/arc-consensus:latest")
        );
        assert_eq!(
            upgrade.images.el.as_deref(),
            Some("ghcr.io/test-org/test-repo/arc-execution:latest")
        );
        assert_eq!(
            upgrade.images.cl_upgrade.as_deref(),
            Some("arc_consensus:latest")
        );
        assert_eq!(
            upgrade.images.el_upgrade.as_deref(),
            Some("arc_execution:latest")
        );
        assert_eq!(
            upgrade.nodes["validator1"].image_cl_upgrade.as_deref(),
            Some("ghcr.io/test-org/test-repo/arc-consensus:latest")
        );
        assert_eq!(
            upgrade.nodes["validator1"].image_el_upgrade.as_deref(),
            Some("ghcr.io/test-org/test-repo/arc-execution:latest")
        );
        assert!(upgrade.nodes["validator2"].image_cl_upgrade.is_none());

        unsafe { env::remove_var("IMAGE_REGISTRY_URL") };
        unsafe { env::remove_var("QUAKE_IMAGE_TAG") };
    }

    /// The GHCR variant must resolve both node images to `ghcr.io` refs so Quake
    /// pulls them and builds none (the all-remote case that leaves arc_builders.yaml
    /// with no services), and it must stay in step with the base scenario it mirrors.
    #[test]
    fn localdev_ghcr_scenario_pulls_all_images() {
        unsafe { env::set_var("IMAGE_REGISTRY_URL", "ghcr.io/test-org/test-repo") };
        unsafe { env::set_var("QUAKE_IMAGE_TAG", "quake-deadbeef-dev") };
        let scenarios = Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios");
        let manifest = Manifest::from_file(&scenarios.join("localdev-ghcr.toml"))
            .expect("localdev-ghcr.toml should load");

        let cl = manifest.images.cl.clone().expect("cl image override");
        let el = manifest.images.el.clone().expect("el image override");
        assert_eq!(
            cl,
            "ghcr.io/test-org/test-repo/arc-consensus:quake-deadbeef-dev"
        );
        assert_eq!(
            el,
            "ghcr.io/test-org/test-repo/arc-execution:quake-deadbeef-dev"
        );

        // The ghcr variant must stay in step with the base scenario except for the
        // pulled image refs. Neutralize those, then compare the whole structure so a
        // drifted fee recipient, node set, or config flag fails with a readable diff.
        let base = Manifest::from_file(&scenarios.join("localdev.toml"))
            .expect("base localdev.toml should load");
        let mut normalized = manifest.clone();
        normalized.images.cl = base.images.cl.clone();
        normalized.images.el = base.images.el.clone();
        assert_eq!(normalized, base);

        unsafe { env::remove_var("IMAGE_REGISTRY_URL") };
        unsafe { env::remove_var("QUAKE_IMAGE_TAG") };
    }

    #[test]
    fn test_substitute_env_vars_replaces_known_vars() {
        unsafe { env::set_var("QUAKE_TEST_REGISTRY", "ghcr.io/test-org/repo") };
        let input = r#"image_cl="${QUAKE_TEST_REGISTRY}/consensus:abc""#;
        let result = substitute_env_vars(input).unwrap();
        assert_eq!(result, r#"image_cl="ghcr.io/test-org/repo/consensus:abc""#);
        unsafe { env::remove_var("QUAKE_TEST_REGISTRY") };
    }

    #[test]
    fn test_substitute_env_vars_multiple_vars() {
        unsafe {
            env::set_var("QUAKE_TEST_A", "alpha");
            env::set_var("QUAKE_TEST_B", "beta");
        }
        let input = "${QUAKE_TEST_A}-${QUAKE_TEST_B}";
        let result = substitute_env_vars(input).unwrap();
        assert_eq!(result, "alpha-beta");
        unsafe {
            env::remove_var("QUAKE_TEST_A");
            env::remove_var("QUAKE_TEST_B");
        }
    }

    #[test]
    fn test_substitute_env_vars_no_vars() {
        let input = "image_cl=\"ghcr.io/org/repo:tag\"";
        let result = substitute_env_vars(input).unwrap();
        assert_eq!(result, input);
    }

    #[test]
    fn test_substitute_env_vars_missing_var_returns_error() {
        let input = r#"image="${QUAKE_TEST_NONEXISTENT_VAR_12345}/foo""#;
        let result = substitute_env_vars(input);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("QUAKE_TEST_NONEXISTENT_VAR_12345"),
            "Error should mention the missing variable name, got: {msg}"
        );
    }

    #[test]
    fn test_substitute_env_vars_malformed_empty_braces() {
        let result = substitute_env_vars("image=${}");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Malformed placeholder"),);
    }

    #[test]
    fn test_substitute_env_vars_malformed_hyphen_in_name() {
        let result = substitute_env_vars("image=${IMAGE-REGISTRY}/foo");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Malformed placeholder"),);
    }

    #[test]
    fn test_substitute_env_vars_malformed_leading_digit() {
        let result = substitute_env_vars("image=${1FOO}/bar");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Malformed placeholder"),);
    }

    #[test]
    fn test_substitute_env_vars_malformed_unclosed() {
        let result = substitute_env_vars("image=${UNCLOSED");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Malformed placeholder"),);
    }

    #[test]
    fn validate_node_volume_accepts_supported_types() {
        for vt in SUPPORTED_VOLUME_TYPES {
            assert!(validate_node_volume(Some(vt), None).is_ok(), "type {vt}");
        }
    }

    #[test]
    fn validate_node_volume_rejects_unknown_type() {
        let err = validate_node_volume(Some("nvme"), None).unwrap_err();
        assert!(err.to_string().contains("node_volume_type must be one of"));
    }

    #[test]
    fn validate_node_volume_rejects_iops_on_non_iops_type() {
        let err = validate_node_volume(Some("st1"), Some(3000)).unwrap_err();
        assert!(err
            .to_string()
            .contains("node_volume_iops is only valid with"));
    }

    #[test]
    fn validate_node_volume_accepts_iops_on_supported_types() {
        for vt in IOPS_SUPPORTING_VOLUME_TYPES {
            assert!(
                validate_node_volume(Some(vt), Some(3000)).is_ok(),
                "type {vt}"
            );
        }
    }

    #[test]
    fn validate_node_volume_iops_assumes_default_type_when_omitted() {
        // Default Terraform type is gp3, which supports IOPS.
        assert!(validate_node_volume(None, Some(3000)).is_ok());
    }

    #[test]
    fn validate_node_volume_rejects_iops_below_minimum() {
        let err = validate_node_volume(Some("gp3"), Some(50)).unwrap_err();
        assert!(err.to_string().contains("node_volume_iops must be between"));
    }

    #[test]
    fn validate_node_volume_rejects_iops_above_maximum() {
        let err = validate_node_volume(Some("io2"), Some(300_000)).unwrap_err();
        assert!(err.to_string().contains("node_volume_iops must be between"));
    }

    #[test]
    fn validate_node_volume_accepts_no_overrides() {
        assert!(validate_node_volume(None, None).is_ok());
    }

    #[test]
    fn validate_resource_limits_accepts_no_overrides() {
        assert!(validate_resource_limits(None, None, None, None).is_ok());
    }

    #[test]
    fn validate_resource_limits_accepts_positive_values() {
        assert!(validate_resource_limits(Some(8.0), Some(27.0), Some(8.0), Some(5.0)).is_ok());
        assert!(validate_resource_limits(Some(0.5), Some(2.5), None, None).is_ok());
    }

    #[test]
    fn validate_resource_limits_rejects_zero_cpu() {
        let err = validate_resource_limits(Some(0.0), None, None, None).unwrap_err();
        assert!(err.to_string().contains("el_cpu_limit"));
    }

    #[test]
    fn validate_resource_limits_rejects_negative_cpu() {
        let err = validate_resource_limits(None, None, Some(-1.0), None).unwrap_err();
        assert!(err.to_string().contains("cl_cpu_limit"));
    }

    #[test]
    fn validate_resource_limits_rejects_nan_cpu() {
        let err = validate_resource_limits(Some(f64::NAN), None, None, None).unwrap_err();
        assert!(err.to_string().contains("el_cpu_limit"));
    }

    #[test]
    fn validate_resource_limits_rejects_zero_memory() {
        let err = validate_resource_limits(None, Some(0.0), None, None).unwrap_err();
        assert!(err.to_string().contains("el_memory_limit_gb"));
        let err = validate_resource_limits(None, None, None, Some(0.0)).unwrap_err();
        assert!(err.to_string().contains("cl_memory_limit_gb"));
    }

    #[test]
    fn validate_resource_limits_rejects_negative_memory() {
        let err = validate_resource_limits(None, Some(-2.0), None, None).unwrap_err();
        assert!(err.to_string().contains("el_memory_limit_gb"));
    }

    #[test]
    fn validate_consensus_params_accepts_values_within_bounds() {
        use arc_consensus_types::bounds;
        let cp = ConsensusParamsOverride {
            timeout_propose_ms: Some(bounds::timeout_propose.default.as_millis() as u64),
            timeout_propose_delta_ms: Some(bounds::timeout_delta.default.as_millis() as u64),
            timeout_prevote_ms: Some(bounds::timeout_prevote.default.as_millis() as u64),
            timeout_prevote_delta_ms: Some(bounds::timeout_delta.default.as_millis() as u64),
            timeout_precommit_ms: Some(bounds::timeout_precommit.default.as_millis() as u64),
            timeout_precommit_delta_ms: Some(bounds::timeout_delta.default.as_millis() as u64),
            timeout_rebroadcast_ms: Some(bounds::timeout_rebroadcast.default.as_millis() as u64),
            target_block_time_ms: Some(bounds::target_block_time.default.as_millis() as u64),
        };
        assert!(validate_consensus_params(&cp).is_ok());
    }

    #[test]
    fn validate_consensus_params_accepts_boundary_values() {
        use arc_consensus_types::bounds;
        // Each field at its minimum bound
        let cp_min = ConsensusParamsOverride {
            timeout_propose_ms: Some(bounds::timeout_propose.range.start().as_millis() as u64),
            timeout_propose_delta_ms: Some(bounds::timeout_delta.range.start().as_millis() as u64),
            timeout_prevote_ms: Some(bounds::timeout_prevote.range.start().as_millis() as u64),
            timeout_prevote_delta_ms: Some(bounds::timeout_delta.range.start().as_millis() as u64),
            timeout_precommit_ms: Some(bounds::timeout_precommit.range.start().as_millis() as u64),
            timeout_precommit_delta_ms: Some(bounds::timeout_delta.range.start().as_millis() as u64),
            timeout_rebroadcast_ms: Some(
                bounds::timeout_rebroadcast.range.start().as_millis() as u64
            ),
            target_block_time_ms: Some(bounds::target_block_time.range.start().as_millis() as u64),
        };
        assert!(validate_consensus_params(&cp_min).is_ok());
        // Each field at its maximum bound
        let cp_max = ConsensusParamsOverride {
            timeout_propose_ms: Some(bounds::timeout_propose.range.end().as_millis() as u64),
            timeout_propose_delta_ms: Some(bounds::timeout_delta.range.end().as_millis() as u64),
            timeout_prevote_ms: Some(bounds::timeout_prevote.range.end().as_millis() as u64),
            timeout_prevote_delta_ms: Some(bounds::timeout_delta.range.end().as_millis() as u64),
            timeout_precommit_ms: Some(bounds::timeout_precommit.range.end().as_millis() as u64),
            timeout_precommit_delta_ms: Some(bounds::timeout_delta.range.end().as_millis() as u64),
            timeout_rebroadcast_ms: Some(bounds::timeout_rebroadcast.range.end().as_millis() as u64),
            target_block_time_ms: Some(bounds::target_block_time.range.end().as_millis() as u64),
        };
        assert!(validate_consensus_params(&cp_max).is_ok());
    }

    #[test]
    fn validate_consensus_params_rejects_below_minimum() {
        use arc_consensus_types::bounds;
        // target_block_time_ms is excluded: its minimum is 0ms, which has no representable u64 below it.
        macro_rules! check {
            ($field:ident, $bound:expr) => {
                let ms = $bound.range.start().as_millis() as u64 - 1;
                let cp = ConsensusParamsOverride {
                    $field: Some(ms),
                    ..Default::default()
                };
                let err = validate_consensus_params(&cp).unwrap_err();
                assert!(
                    err.to_string().contains(stringify!($field)),
                    "expected error to mention {}, got: {err}",
                    stringify!($field)
                );
            };
        }
        check!(timeout_propose_ms, bounds::timeout_propose);
        check!(timeout_propose_delta_ms, bounds::timeout_delta);
        check!(timeout_prevote_ms, bounds::timeout_prevote);
        check!(timeout_prevote_delta_ms, bounds::timeout_delta);
        check!(timeout_precommit_ms, bounds::timeout_precommit);
        check!(timeout_precommit_delta_ms, bounds::timeout_delta);
        check!(timeout_rebroadcast_ms, bounds::timeout_rebroadcast);
    }

    #[test]
    fn validate_consensus_params_rejects_above_maximum() {
        use arc_consensus_types::bounds;
        macro_rules! check {
            ($field:ident, $bound:expr) => {
                let ms = $bound.range.end().as_millis() as u64 + 1;
                let cp = ConsensusParamsOverride {
                    $field: Some(ms),
                    ..Default::default()
                };
                let err = validate_consensus_params(&cp).unwrap_err();
                assert!(
                    err.to_string().contains(stringify!($field)),
                    "expected error to mention {}, got: {err}",
                    stringify!($field)
                );
            };
        }
        check!(timeout_propose_ms, bounds::timeout_propose);
        check!(timeout_propose_delta_ms, bounds::timeout_delta);
        check!(timeout_prevote_ms, bounds::timeout_prevote);
        check!(timeout_prevote_delta_ms, bounds::timeout_delta);
        check!(timeout_precommit_ms, bounds::timeout_precommit);
        check!(timeout_precommit_delta_ms, bounds::timeout_delta);
        check!(timeout_rebroadcast_ms, bounds::timeout_rebroadcast);
        check!(target_block_time_ms, bounds::target_block_time);
    }

    #[test]
    fn validate_consensus_params_accepts_none_fields() {
        // Omitted fields are not validated — only Some values are checked.
        assert!(validate_consensus_params(&ConsensusParamsOverride::default()).is_ok());
    }

    /// The pipeline-sync A/B example scenario must load and wire the pipeline
    /// flags onto the pipeline node while leaving the baseline node with pipeline
    /// sync off. Both full nodes join at the same height so the sync-speed
    /// comparison is apples-to-apples. Guards against the example drifting from
    /// the StartCmd field names.
    #[test]
    fn pipeline_sync_example_scenario_wires_flags() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("scenarios")
            .join("examples")
            .join("pipeline-sync.toml");
        let manifest = Manifest::from_file(&path).expect("pipeline-sync.toml should load");

        let pipeline_node = &manifest.nodes["full-pipeline"];
        let pipeline = &pipeline_node.cl_config;
        assert!(
            pipeline.pipeline_sync,
            "pipeline node must enable pipeline sync"
        );
        assert_eq!(pipeline.pipeline_sync_min_gap, 32);
        assert_eq!(
            pipeline.pipeline_sync_peer_probe_timeout,
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            pipeline_node.start_at,
            Some(50),
            "pipeline node must join the established network at height 50"
        );
        assert_eq!(pipeline_node.node_type, NodeType::NonValidator);

        let baseline_node = &manifest.nodes["full-baseline"];
        assert!(
            !baseline_node.cl_config.pipeline_sync,
            "baseline node must keep pipeline sync off (control arm)"
        );
        assert_eq!(
            baseline_node.start_at,
            Some(50),
            "baseline node must join at the same height as the pipeline node"
        );
        assert_eq!(baseline_node.node_type, NodeType::NonValidator);

        // Follow (RPC-sync) node: pipeline sync must also engage here, and it
        // MUST have explicit EL trusted peers (validators) — follow nodes
        // otherwise get no devp2p peers, so pipeline-sync EL backfill would stall.
        let follow_node = &manifest.nodes["follow"];
        assert!(follow_node.follow, "follow node must run in follow mode");
        assert!(
            follow_node.cl_config.pipeline_sync,
            "follow node must enable pipeline sync"
        );
        assert_eq!(
            follow_node.start_at,
            Some(50),
            "follow node must join at the same height as the other full nodes"
        );
        assert_eq!(
            follow_node.el_trusted_peers,
            Some(vec![
                "validator1".to_string(),
                "validator2".to_string(),
                "validator3".to_string(),
                "validator4".to_string(),
            ]),
            "follow node must peer its EL with the validators for pipeline-sync backfill"
        );
        assert_eq!(
            follow_node.cl_prune_preset,
            Some(ClPruningPreset::Full),
            "follow node must prune certificates so pipeline sync is effective"
        );

        assert_eq!(
            pipeline_node.cl_prune_preset,
            Some(ClPruningPreset::Full),
            "pipeline node must prune certificates so pipeline sync is effective"
        );
    }
}

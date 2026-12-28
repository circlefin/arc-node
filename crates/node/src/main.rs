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

//! Arc Network - A custom Reth node implementation
//!
//! This example demonstrates how to create a custom blockchain node using Reth
//! with custom EVM configuration, precompiles, and transaction pool.

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Profiling configuration for jemalloc.
#[cfg(feature = "pprof")]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "malloc_conf")]
pub static malloc_conf: &[u8] = b"prof:true,prof_active:false,lg_prof_sample:19\0";

use arc_evm::evm::MAX_TRACE_BYTES_DEFAULT;
use arc_evm_node::node::{ArcNode, ArcRpcConfig};
use std::num::NonZeroUsize;

use arc_evm_node::{
    ArcRpcLimits, CallManyLimits, ARC_RPC_MAX_BATCH_ENTRIES_DEFAULT,
    ARC_RPC_MAX_CALL_MANY_CALLS_DEFAULT, ARC_RPC_MAX_CALL_MANY_STATE_OVERRIDES_DEFAULT,
};
use arc_execution_config::addresses_denylist::{
    AddressesDenylistConfig, DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
};
use arc_execution_config::chainspec::{ArcChainSpec, ArcChainSpecParser};
use arc_execution_config::defaults;
use arc_execution_config::follow;
use arc_execution_validation::{
    probe_denylist_availability, DenylistAvailability, DenylistStorageReader,
};
use arc_node_execution::patch_node_command_defaults;
use clap::{Args, Command, CommandFactory, FromArgMatches, Parser};
use directories::BaseDirs;
use reth_chainspec::EthChainSpec;
use reth_cli_runner::{CliRunner, CliRunnerConfig};
use reth_ethereum::cli::interface::{Cli as RethCli, Commands};
use reth_ethereum::cli::parse_duration_from_secs_or_ms;
use reth_ethereum::provider::{StateProvider, StateProviderFactory};
use reth_node_core::version::default_extra_data_bytes;
use reth_rpc_builder::config::RethRpcServerConfig;
use reth_rpc_server_types::{RethRpcModule, RpcModuleSelection};
use reth_tasks::{RayonConfig, RuntimeBuildError, RuntimeConfig};
use std::time::Duration;
use tracing::info;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use reth_node_core::args::DefaultPruningValues;
use reth_prune_types::{PruneMode, PruneModes};

use arc_execution_txpool::{InvalidTxListConfig, ARC_INVALID_TX_LIST_DEFAULT_CAP};
use arc_node_execution::ArcConsensus;
use arc_node_execution::ArcEvmConfig;
use arc_node_execution::ArcEvmFactory;
use reth_db::DatabaseEnv;
use reth_node_builder::NodeBuilder;
use reth_node_builder::WithLaunchContext;

/// Arc Network node CLI with custom version handling
#[derive(Debug, Parser)]
#[command(
    name = "arc-node-execution",
    version = arc_version::SHORT_VERSION,
    long_version = arc_version::LONG_VERSION,
    about = "Arc execution layer",
    disable_help_subcommand = true
)]
struct ArcCli {
    #[command(flatten)]
    inner: RethCli<ArcChainSpecParser, ArcExtraCli>,
}

impl ArcCli {
    /// Validate Arc-specific CLI constraints.
    fn validate(&self) -> Result<(), &'static str> {
        if let Commands::Node(ref node_cmd) = self.inner.command {
            // Reject --builder.extradata if user explicitly set it.
            // Arc uses the extra_data field to store the next block's base fee.
            if node_cmd.builder.extra_data != default_extra_data_bytes() {
                return Err("--builder.extradata is not supported");
            }

            // The middleware intercepts pending-block and pool-based queries in both
            // single and batch paths. Enforce `--rpc.pending-block=none` so reth
            // replaces pending data with finalized data for all other queries.
            if compute_filter_pending_txs(&node_cmd.ext)
                && node_cmd.rpc.rpc_pending_block
                    != reth_rpc_eth_types::builder::config::PendingBlockKind::None
            {
                return Err(
                    "--rpc.pending-block must be 'none' when the pending-tx filter is active; \
                     pass --arc.expose-pending-txs to opt out of hiding or set --rpc.pending-block=none",
                );
            }

            // An IPC server replaces any socket at its path, so a shared path would take over
            // the public or Engine API socket.
            if let Some(consensus_ipcpath) = node_cmd.ext.consensus_ipcpath.as_deref() {
                let consensus_ipcpath = Path::new(consensus_ipcpath);
                if consensus_ipcpath == Path::new(&node_cmd.rpc.ipcpath) {
                    return Err("--consensus-ipcpath must differ from --ipcpath");
                }
                if consensus_ipcpath == Path::new(&node_cmd.rpc.auth_ipc_path) {
                    return Err("--consensus-ipcpath must differ from --auth-ipc.path");
                }
            }
        }
        Ok(())
    }
}

fn arc_components(spec: Arc<ArcChainSpec>) -> (ArcEvmConfig, Arc<ArcConsensus<ArcChainSpec>>) {
    let evm = ArcEvmConfig::new(spec.clone(), ArcEvmFactory::new(spec.clone()));
    let consensus = Arc::new(ArcConsensus::new(spec));

    (evm, consensus)
}

/// Configure the node builder to follow a trusted node for consensus.
fn follow_url_for_consensus(
    builder: &mut WithLaunchContext<NodeBuilder<DatabaseEnv, ArcChainSpec>>,
    follow_url: &str,
) -> eyre::Result<()> {
    let chain_id = builder.config().chain.chain().id();

    let url = if follow_url.is_empty() || follow_url == "auto" {
        follow::ws_url_for_chain_id(chain_id)?
    } else {
        follow_url.to_string()
    };

    info!("🔗 Following trusted node: {}", url);

    // Configure the builder to use the follow URL for consensus (get the latest block and subscribe for new blocks)
    //
    // "Runs a fake consensus client using blocks fetched from an RPC endpoint.
    // Supports both HTTP and WebSocket endpoints - WebSocket endpoints will use
    // subscriptions, while HTTP endpoints will poll for new blocks"
    builder.config_mut().debug.rpc_consensus_url = Some(url);

    // Configure trusted peers (needed to backfill the missing blocks via devp2p)
    if let Ok(trusted_peers) = follow::trusted_peers_for_chain_id(chain_id) {
        if !trusted_peers.is_empty() {
            info!(
                "🤝 Configuring {} trusted peers for chain {}",
                trusted_peers.len(),
                chain_id
            );
            builder.config_mut().network.trusted_peers = trusted_peers;
        }
    }

    Ok(())
}

#[derive(Debug, Args)]
struct ArcExtraCli {
    /// Enable custom ARC RPC namespace (certificates etc.).
    #[arg(long = "enable-arc-rpc", default_value_t = false)]
    enable_arc_rpc: bool,
    /// Upstream malachite-app base URL used by ARC RPC (e.g. http://127.0.0.1:31000).
    #[arg(
        long = "arc-rpc-upstream-url",
        value_name = "URL",
        env = "ARC_RPC_UPSTREAM_URL"
    )]
    arc_rpc_upstream_url: Option<String>,

    /// Run an RPC node (unsafe - no verification).
    ///
    /// Use without a value (--unsafe-follow) to automatically use the preconfigured trusted node or
    /// provide the WebSocket URL of the trusted node (e.g., ws://trusted-node:8546).
    #[arg(
        long = "unsafe-follow",
        value_name = "URL",
        env = "ARC_UNSAFE_FOLLOW_URL",
        default_missing_value = "auto",
        num_args = 0..=1
    )]
    unsafe_follow_url: Option<String>,

    /// Enable the invalid transaction list.
    ///
    /// When enabled, problematic transactions that cause builder panics or errors
    /// are cached and rejected on subsequent submissions. A builder panic flushes
    /// all currently-pending transactions into the list; resubmit them after
    /// investigating the panic.
    #[arg(
        long = "invalid-tx-list-enable",
        default_value_t = true,
        // Flag is true by default; `Set` action lets `--invalid-tx-list-enable=false` opt out.
        action = clap::ArgAction::Set,
        help_heading = "Invalid tx list"
    )]
    invalid_tx_list_enable: bool,

    /// Maximum capacity of the invalid tx list LRU cache.
    ///
    /// Only relevant when --invalid-tx-list-enable is true.
    /// A value of 0 disables storage (all inserts are ignored, but counted in metrics).
    #[arg(
        long = "invalid-tx-list-cap",
        default_value_t = ARC_INVALID_TX_LIST_DEFAULT_CAP,
        value_name = "CAPACITY",
        help_heading = "Invalid tx list"
    )]
    invalid_tx_list_cap: u32,

    /// Maximum number of entries permitted in a JSON-RPC batch request.
    ///
    /// Batches with more entries are rejected before any per-entry handler runs.
    /// Must be >= 1.
    #[arg(
        long = "arc.rpc.max-batch-entries",
        default_value_t = ARC_RPC_MAX_BATCH_ENTRIES_DEFAULT,
        value_parser = parse_positive_count,
        value_name = "COUNT",
        help_heading = "Arc RPC limits"
    )]
    arc_rpc_max_batch_entries: NonZeroUsize,

    /// Maximum number of `eth_callMany` calls permitted in one JSON-RPC request.
    ///
    /// The budget covers every bundle and, in a JSON-RPC batch, every entry, so
    /// batching cannot multiply it. Every `eth_callMany` costs at least one, because
    /// it opens a database read transaction even when it executes nothing. A request
    /// above the budget is rejected before any call executes, and a batch is
    /// rejected as a whole. Must be >= 1.
    #[arg(
        long = "arc.rpc.max-call-many-calls",
        default_value_t = ARC_RPC_MAX_CALL_MANY_CALLS_DEFAULT,
        value_parser = parse_positive_count,
        value_name = "COUNT",
        help_heading = "Arc RPC limits"
    )]
    arc_rpc_max_call_many_calls: NonZeroUsize,

    /// Maximum number of accounts a single `eth_callMany` request may override.
    ///
    /// Applying an override reads each account from state — the same cold read that
    /// makes the calls expensive on an archive node. Unlike the call budget this
    /// applies to each `eth_callMany` separately, not to a batch total. A request
    /// above the limit is rejected before any call executes. Must be >= 1.
    #[arg(
        long = "arc.rpc.max-call-many-state-overrides",
        default_value_t = ARC_RPC_MAX_CALL_MANY_STATE_OVERRIDES_DEFAULT,
        value_parser = parse_positive_count,
        value_name = "COUNT",
        help_heading = "Arc RPC limits"
    )]
    arc_rpc_max_call_many_state_overrides: NonZeroUsize,

    /// Maximum calldata bytes an RPC tracer may record while tracing one transaction.
    ///
    /// Tracers copy the calldata of every call a transaction makes, including internal
    /// calls, so this bounds their memory per transaction. Covers every RPC that executes
    /// with an inspector (`debug_trace*`, `trace_*`, `ots_*`, `eth_createAccessList`).
    /// A transaction past the limit fails with an error instead of returning a partial
    /// trace. Block execution is unaffected. Must be >= 1.
    #[arg(
        long = "arc.rpc.max-trace-bytes",
        default_value_t = MAX_TRACE_BYTES_DEFAULT,
        value_parser = parse_positive_count,
        value_name = "BYTES",
        help_heading = "Arc RPC limits"
    )]
    arc_rpc_max_trace_bytes: NonZeroUsize,

    /// Maximum duration for the custom payload builder's transaction selection loop, in milliseconds.
    ///
    /// When unset, Reth's `builder.deadline` (seconds) is adopted as the maximum loop duration.
    #[arg(
        long = "arc.builder.deadline",
        value_name = "MS",
        env = "ARC_BUILDER_DEADLINE_MS",
        help_heading = "Payload builder deadline"
    )]
    payload_builder_deadline_ms: Option<u64>,

    /// Wait for the in-flight payload build instead of racing an
    /// empty block when `engine_getPayload` arrives early.
    #[arg(
        long = "arc.builder.wait-for-payload",
        default_value_t = true,
        // because the flag is true by default, we need `Set` action so that we can
        // do `--arc.builder.wait-for-payload=false` in the CLI.
        action = clap::ArgAction::Set,
        env = "ARC_BUILDER_WAIT_FOR_PAYLOAD",
        help_heading = "Payload builder"
    )]
    wait_for_payload: bool,

    /// Comma-separated addresses to exclude from denylist checks (e.g. for ops recovery).
    #[arg(
        long = "arc.denylist.addresses-exclusions",
        value_name = "ADDRESSES",
        value_delimiter = ',',
        help_heading = "Arc denylist"
    )]
    arc_denylist_addresses_exclusions: Vec<String>,

    /// Refuse to start when the denylist contract is unavailable — not deployed at the configured
    /// address, or its storage cannot be read. Off by default, where an unavailable denylist only
    /// warns. An empty but reachable denylist is a normal state and never blocks startup.
    #[arg(
        long = "arc.denylist.strict",
        default_value_t = false,
        help_heading = "Arc denylist"
    )]
    arc_denylist_strict: bool,

    /// Expose pending-tx RPCs on externally-reachable sockets.
    ///
    /// Off by default: the middleware blocks `eth_subscribe("newPendingTransactions")`,
    /// `eth_newPendingTransactionFilter`, `eth_pendingTransactions`, and returns null for
    /// `eth_getBlockByNumber("pending")`. `eth_getTransactionBySenderAndNonce`
    /// still answers mined transactions; pool-sourced results are removed.
    /// Set this flag on trusted / internal nodes where exposing pending-tx state
    /// is desired (e.g. debugging).
    #[arg(
        long = "arc.expose-pending-txs",
        default_value_t = false,
        help_heading = "Arc RPC"
    )]
    arc_expose_pending_txs: bool,

    /// Convenience flag for externally-exposed RPC nodes.
    ///
    /// Forces hiding of pending-tx RPCs. Conflicts with
    /// `--arc.expose-pending-txs`, and warns at startup if `--http.api` or
    /// `--ws.api` exposes namespaces outside `{eth, net, web3, rpc}`.
    #[arg(
        long = "public-api",
        default_value_t = false,
        conflicts_with = "arc_expose_pending_txs",
        help_heading = "Arc RPC"
    )]
    public_api: bool,

    /// Accept pre-EIP-155 (replay-unprotected) transactions over JSON-RPC.
    ///
    /// Defaults to false, matching Geth: raw transaction submission RPCs reject
    /// transactions whose signature does not encode a chain ID, returning the
    /// standard error "only replay-protected (EIP-155) transactions allowed over RPC".
    /// Affects the RPC submission path only — transactions received from
    /// peers or included in blocks by other validators are still accepted
    /// by the txpool and execution layers.
    ///
    /// Enable on nodes that need to relay legacy deployer transactions
    /// (Nick's-method singletons such as CreateX, ERC-2470, ERC-1820).
    #[arg(
        long = "arc.rpc.allow-unprotected-txs",
        default_value_t = false,
        help_heading = "Arc RPC"
    )]
    arc_rpc_allow_unprotected_txs: bool,

    /// Comma-separated upstream RPC URLs for transaction relay, in priority order.
    ///
    /// Follow nodes relay raw-transaction submission (`eth_sendRawTransaction`
    /// and `eth_sendRawTransactionSync`) to these upstreams with failover.
    /// Conflicts with Reth's `--rpc.forwarder`.
    #[arg(
        long = "arc.tx.relays",
        env = "ARC_TX_RELAYS",
        value_delimiter = ',',
        value_name = "URLS",
        conflicts_with = "rpc_forwarder",
        help_heading = "Arc RPC"
    )]
    arc_tx_relays: Vec<String>,

    /// Transaction relay timeout: `10s`, `500ms`, or a bare number of seconds.
    ///
    /// Bounds each relay attempt; when it elapses the relay advances to the next
    /// upstream.
    #[arg(
        long = "arc.tx.relays.timeout",
        env = "ARC_TX_RELAYS_TIMEOUT",
        value_parser = parse_duration_from_secs_or_ms,
        value_name = "DURATION",
        default_value = "10s",
        help_heading = "Arc RPC"
    )]
    arc_tx_relays_timeout: std::time::Duration,

    /// IPC path of a second RPC server reserved for `arc-node-consensus`.
    ///
    /// The server runs its own `eth` API instance, with its own blocking-IO permits and
    /// state cache sized by `--rpc.max-blocking-io-requests` and `--rpc-cache.*`, so calls on
    /// the other transports cannot use up its permits. It serves only `eth_chainId`,
    /// `eth_getBlockByNumber`, and `eth_call`. Point the consensus `--eth-socket` at this path.
    /// Must differ from `--ipcpath` and `--auth-ipc.path`.
    /// Unset by default, in which case consensus uses `--ipcpath`.
    #[arg(
        long = "consensus-ipcpath",
        value_name = "PATH",
        value_parser = clap::builder::NonEmptyStringValueParser::new(),
        help_heading = "RPC"
    )]
    consensus_ipcpath: Option<String>,

    /// Interval in seconds between transaction rebroadcast rounds.
    ///
    /// Pending transactions are periodically re-announced to all peers to recover
    /// from missed gossip. Set to 0 to disable.
    #[arg(
        long = "txpool.rebroadcast-interval",
        value_name = "SECONDS",
        default_value_t = 60,
        help_heading = "Transaction pool"
    )]
    txpool_rebroadcast_interval: u64,

    /// Profiling server bind address.
    #[arg(
        long = "pprof.addr",
        value_name = "ADDR",
        default_value = "0.0.0.0:6061",
        help_heading = "Profiling"
    )]
    pprof_addr: String,

    /// Activate jemalloc heap profiling at startup.
    ///
    /// When built with the `pprof` feature, heap profiling infrastructure is
    /// always available but inactive by default. This flag activates it so
    /// that the `/debug/pprof/allocs` endpoint returns meaningful data.
    #[arg(
        long = "pprof.heap-prof",
        default_value_t = false,
        help_heading = "Profiling"
    )]
    pprof_heap_prof: bool,
}

/// Build [`AddressesDenylistConfig`] for the chain being run.
///
/// The contract address and storage slot come from the chain spec, not from CLI flags: the
/// denylist is a protocol requirement, so it is not operator-configurable. Only the
/// ops-recovery exclusions remain operator-supplied.
fn build_addresses_denylist_config(
    chain_spec: &ArcChainSpec,
    ext: &ArcExtraCli,
) -> eyre::Result<AddressesDenylistConfig> {
    use alloy_primitives::Address;

    let addresses_exclusions: Vec<Address> = ext
        .arc_denylist_addresses_exclusions
        .iter()
        .map(|s| s.trim().parse::<Address>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| eyre::eyre!("invalid --arc.denylist.addresses-exclusions: {}", e))?;

    // No denylist-free node: an unrecognised chain spec is refused rather than run unchecked.
    let contract_address = chain_spec.denylist_address().ok_or_else(|| {
        eyre::eyre!(
            "no Arc denylist is defined for chain id {}; refusing to start without denylist checks",
            chain_spec.chain().id()
        )
    })?;

    Ok(AddressesDenylistConfig::new(
        contract_address,
        DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
        addresses_exclusions,
    ))
}

/// Emits the startup denylist diagnostic and returns the probe outcome.
///
/// The denylist is always enabled; this logs the contract address, storage slot and an
/// `ok`/`failed` summary at INFO so an honest operator can confirm the wiring from logs. A failed
/// diagnosis is additionally surfaced as a WARN so it stands out.
fn report_denylist_status<P: DenylistStorageReader + ?Sized>(
    provider: &P,
    config: &AddressesDenylistConfig,
) -> DenylistAvailability {
    let probe = probe_denylist_availability(provider, config);
    info!(
        enabled = true,
        contract_address = %config.contract_address(),
        storage_slot = %config.storage_slot(),
        diagnosis = probe.availability.diagnosis(),
        "Arc denylist status"
    );
    if !probe.availability.is_available() {
        match &probe.error {
            Some(err) => tracing::warn!(
                contract_address = %config.contract_address(),
                reason = probe.availability.reason(),
                %err,
                "Arc denylist is not available"
            ),
            None => tracing::warn!(
                contract_address = %config.contract_address(),
                reason = probe.availability.reason(),
                "Arc denylist is not available"
            ),
        }
    }
    probe.availability
}

/// Maps a startup probe outcome and the `--arc.denylist.strict` flag to a startup result.
///
/// In strict mode an unavailable denylist aborts startup; otherwise it is a non-fatal warning
/// (already emitted by [`report_denylist_status`]). An empty but reachable denylist is available
/// and never fails.
fn enforce_denylist_strict(availability: DenylistAvailability, strict: bool) -> eyre::Result<()> {
    if strict && !availability.is_available() {
        eyre::bail!(
            "Arc denylist is unavailable ({}); refusing to start because --arc.denylist.strict is set",
            availability.reason()
        );
    }
    Ok(())
}

/// Validates `--arc.tx.relays` and returns the upstream URLs in priority order.
///
/// An empty list disables relaying. A non-empty list must contain only valid
/// URLs; any unparseable entry is a startup error.
fn build_tx_relays(ext: &ArcExtraCli) -> eyre::Result<Vec<String>> {
    ext.arc_tx_relays
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            let url = url::Url::parse(s)
                .map_err(|e| eyre::eyre!("invalid --arc.tx.relays entry {s:?}: {e}"))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(eyre::eyre!(
                    "invalid --arc.tx.relays entry {s:?}: transaction relay upstreams must use HTTP or HTTPS"
                ));
            }
            Ok(s.to_string())
        })
        .collect()
}

/// Namespaces considered safe on a `--public-api` node.
///
/// Excludes anything that exposes pending / mempool state, admin controls,
/// tracing, MEV endpoints, or implementation-specific internals.
const PUBLIC_API_SAFE_MODULES: [RethRpcModule; 4] = [
    RethRpcModule::Eth,
    RethRpcModule::Net,
    RethRpcModule::Web3,
    RethRpcModule::Rpc,
];

/// Returns the modules in `selection` that are not in `PUBLIC_API_SAFE_MODULES`.
/// `RethRpcModule::Other(_)` is always considered unsafe.
pub(crate) fn unsafe_public_api_modules(selection: &RpcModuleSelection) -> Vec<RethRpcModule> {
    let safe: HashSet<RethRpcModule> = PUBLIC_API_SAFE_MODULES.into_iter().collect();
    selection
        .to_selection()
        .into_iter()
        .filter(|m| !safe.contains(m))
        .collect()
}

/// Emits a `warn!` if `selection` contains modules outside the safe set.
/// `None` is safe: Reth's default is `Standard` = {eth, net, web3}, a subset of our safe set.
fn warn_if_public_api_unsafe(selection: Option<&RpcModuleSelection>, socket_flag: &str) {
    let Some(sel) = selection else { return };
    let unsafe_modules = unsafe_public_api_modules(sel);
    if !unsafe_modules.is_empty() {
        let names: Vec<String> = unsafe_modules.iter().map(|m| m.to_string()).collect();
        tracing::warn!(
            "--public-api set but {socket_flag} exposes sensitive namespaces: {names:?}. \
             Consider dropping them or removing --public-api to acknowledge the risk."
        );
    }
}

/// Computes whether the pending-tx RPC filter should be active for this run.
/// `--public-api` wins; clap enforces it can't coexist with `--arc.expose-pending-txs`.
fn compute_filter_pending_txs(ext: &ArcExtraCli) -> bool {
    ext.public_api || !ext.arc_expose_pending_txs
}

/// Parses an RPC count limit, rejecting `0` so the cap is never silently disabled.
fn parse_positive_count(s: &str) -> Result<NonZeroUsize, String> {
    let n: usize = s.parse().map_err(|_| format!("invalid number: {s}"))?;
    NonZeroUsize::new(n).ok_or_else(|| "must be >= 1".to_string())
}

/// Distance retained by every `--full` node, roughly 33 hours at 0.5 s/block.
const PRESETS_PRUNE_FULL_DISTANCE: u64 = 237_600;
/// Distance retained by every `--minimal` node, roughly 1.4 hours at 0.5 s/block.
/// Bodies have a floor of 64 but use this distance to match `download --minimal`.
/// When upgrading Reth, check that its minimal download still selects this
/// distance for transactions and changesets (as of Reth v2.3.0).
const PRESETS_PRUNE_MINIMAL_DISTANCE: u64 = 10_064;
/// Minimal receipts distance, matching reth's `MINIMUM_DISTANCE` floor.
const PRESETS_PRUNE_MINIMAL_RECEIPTS_DISTANCE: u64 = 64;
/// Arc's minimal transaction lookup distance.
const PRESETS_PRUNE_MINIMAL_TX_LOOKUP_DISTANCE: u64 = 64;
const FLAG_FULL: &str = "--full";
const FLAG_MINIMAL: &str = "--minimal";
const FLAG_BLOCK_INTERVAL: &str = "--prune.block-interval=128";
const FLAG_DATADIR: &str = "--datadir";

/// Returns the top-level subcommand name in `args`, or `None` when argv carries no
/// subcommand or does not parse.
///
/// Delegates to clap rather than scanning argv so that a global flag's value
/// (e.g. `--log.file.directory /x node`) is never mistaken for the subcommand.
fn detect_subcommand(cmd: &Command, args: &[std::ffi::OsString]) -> Option<String> {
    cmd.clone()
        .try_get_matches_from(args)
        .ok()
        .and_then(|m| m.subcommand_name().map(str::to_owned))
}

/// Produces Arc's pruning defaults for reth's `--full` and `--minimal` presets,
/// which are read through `DefaultPruningValues::get_global()`.
/// The caller must register them before clap parses either preset flag.
fn arc_pruning_defaults() -> DefaultPruningValues {
    DefaultPruningValues::default()
        .with_full_prune_modes(PruneModes {
            sender_recovery: Some(PruneMode::Full),
            transaction_lookup: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
            receipts: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
            account_history: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
            storage_history: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
            bodies_history: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
            receipts_log_filter: Default::default(),
        })
        .with_full_bodies_history_use_pre_merge(false)
        .with_minimal_prune_modes(PruneModes {
            sender_recovery: Some(PruneMode::Full),
            transaction_lookup: Some(PruneMode::Distance(
                PRESETS_PRUNE_MINIMAL_TX_LOOKUP_DISTANCE,
            )),
            receipts: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_RECEIPTS_DISTANCE)),
            account_history: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_DISTANCE)),
            storage_history: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_DISTANCE)),
            bodies_history: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_DISTANCE)),
            receipts_log_filter: Default::default(),
        })
}

/// Registers Arc-specific `DefaultPruningValues` with Reth's global static, then injects
/// Arc defaults into argv:
/// - `--prune.block-interval=128` whenever `--full` or `--minimal` is present
/// - `--datadir=~/.arc/execution` unless the user already supplied `--datadir`
///
/// `cmd` is the same clap command used for the real parse, inspected only to resolve
/// the subcommand both injections key off.
fn init_arc_pruning<I, S>(cmd: &Command, argv: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    // Register Arc-specific pruning defaults. This must happen before clap parses --full /
    // --minimal, so that DefaultPruningValues::get_global() returns our values.
    let _ = arc_pruning_defaults().try_init();

    // Collect argv so we can inspect it before rewriting.
    let mut args: Vec<std::ffi::OsString> = argv.into_iter().map(Into::into).collect();

    // Both injections below key off the same resolved subcommand, so they cannot drift.
    let subcommand = detect_subcommand(cmd, &args);

    // Inject --prune.block-interval=128 for `node` when --full or --minimal is
    // present, unless already supplied. Other subcommands (e.g. `download`) reuse
    // --full/--minimal with a different meaning and reject --prune.block-interval.
    let has_node_subcommand = subcommand.as_deref() == Some("node");
    let has_preset = args
        .iter()
        .any(|a| matches!(a.to_str(), Some(FLAG_FULL) | Some(FLAG_MINIMAL)));
    let has_explicit_block_interval = args.iter().any(|a| {
        a.to_str()
            .is_some_and(|s| s.starts_with("--prune.block-interval"))
    });
    if has_node_subcommand && has_preset && !has_explicit_block_interval {
        args.push(std::ffi::OsString::from(FLAG_BLOCK_INTERVAL));
    }

    // Inject --datadir=~/.arc/execution unless the user already supplied --datadir.
    // Only inject for subcommands that accept --datadir; skip the ones that don't.
    const SUBCOMMANDS_WITH_DATADIR: &[&str] = &[
        // Keep in sync with Reth subcommands that accept --datadir (as of Reth v1.11.3).
        // When upgrading Reth, check for new subcommands and update this list.
        "node",
        "init",
        "init-state",
        "import",
        "import-era",
        "export-era",
        "db",
        "download",
        "stage",
        "prune",
        "re-execute",
    ];
    let has_datadir_subcommand = subcommand
        .as_deref()
        .is_some_and(|s| SUBCOMMANDS_WITH_DATADIR.contains(&s));
    let has_explicit_datadir = args.iter().any(|a| {
        a.to_str()
            .is_some_and(|s| s == FLAG_DATADIR || s.starts_with("--datadir="))
    });
    if has_datadir_subcommand && !has_explicit_datadir {
        if let Some(home) = BaseDirs::new().map(|d| d.home_dir().to_path_buf()) {
            let datadir = home.join(".arc").join("execution");
            args.push(std::ffi::OsString::from(format!(
                "--datadir={}",
                datadir.display()
            )));
        }
    }

    args
}

/// Upper bound on the engine flush at shutdown. With reth's 5s runtime teardown on top, the
/// orchestrator must allow 25s before SIGKILL.
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

/// Builds the CLI runner: reth's default runtime sizing plus Arc's shutdown budget.
fn cli_runner(
    command: &Commands<ArcChainSpecParser, ArcExtraCli>,
) -> Result<CliRunner, RuntimeBuildError> {
    // Mirrors the runtime config reth's `CliApp::run_with_components` derives when no runner is
    // supplied; re-check it on every reth upgrade.
    let runtime_config = match command {
        Commands::Node(node_cmd) => {
            let config = RuntimeConfig::default().with_rayon(RayonConfig {
                reserved_cpu_cores: node_cmd.engine.reserved_cpu_cores,
                proof_storage_worker_threads: node_cmd.engine.storage_worker_count,
                proof_account_worker_threads: node_cmd.engine.account_worker_count,
                prewarming_threads: node_cmd.engine.prewarming_threads,
                ..Default::default()
            });
            match node_cmd.engine.cpu_cores {
                Some(cpu_cores) => config.with_cpu_cores(cpu_cores),
                None => config,
            }
        }
        _ => RuntimeConfig::default(),
    };
    Ok(
        CliRunner::try_with_runtime_config(runtime_config)?.with_config(
            CliRunnerConfig::new().with_graceful_shutdown_timeout(GRACEFUL_SHUTDOWN_TIMEOUT),
        ),
    )
}

fn main() {
    // Initialize Arc Network defaults (download URLs, etc.) before parsing CLI
    defaults::init_defaults();

    let patched_cmd = patch_node_command_defaults(ArcCli::command());
    let argv = init_arc_pruning(&patched_cmd, std::env::args_os());
    let cli =
        ArcCli::from_arg_matches(&patched_cmd.get_matches_from(argv)).unwrap_or_else(|e| e.exit());
    if let Err(err) = cli.validate() {
        eprintln!("Error: {err}");
        std::process::exit(1);
    }
    let runner = cli_runner(&cli.inner.command).unwrap_or_else(|err| {
        eprintln!("Error: {err}");
        std::process::exit(1);
    });

    if let Err(err) = cli.inner.with_runner_and_components::<ArcNode>(
        runner,
        arc_components,
        |mut builder: WithLaunchContext<NodeBuilder<DatabaseEnv, ArcChainSpec>>,
         ext: ArcExtraCli| async move {
            builder.config().chain.ensure_header_version_permitted()?;

            // Resolved from the chain spec, so this must happen after the spec is parsed.
            let addresses_denylist_config =
                build_addresses_denylist_config(builder.config().chain.as_ref(), &ext)?;
            // Kept for the post-launch startup diagnostic; the original is moved into the node.
            let denylist_status_config = addresses_denylist_config.clone();
            let arc_rpc_cfg =
                ArcRpcConfig::new(ext.enable_arc_rpc, ext.arc_rpc_upstream_url.clone());
            let invalid_tx_list_cfg =
                InvalidTxListConfig::new(ext.invalid_tx_list_enable, ext.invalid_tx_list_cap);
            let payload_builder_deadline_ms = ext.payload_builder_deadline_ms;

            if ext.public_api {
                let rpc = &builder.config().rpc;
                warn_if_public_api_unsafe(rpc.http_api.as_ref(), "--http.api");
                warn_if_public_api_unsafe(rpc.ws_api.as_ref(), "--ws.api");
            }

            // Run an RPC node if enabled (unsafe - no verification)
            if let Some(ref unsafe_follow_url) = ext.unsafe_follow_url {
                follow_url_for_consensus(&mut builder, unsafe_follow_url)?;
            }

            // Log version information when node is actually starting
            info!(
                version = arc_version::GIT_VERSION,
                commit = arc_version::GIT_COMMIT_HASH,
                "Arc Execution EL starting"
            );

            // Register version information in metrics
            arc_node_execution::metrics::register_version_info();

            let wait_for_payload = ext.wait_for_payload;
            let filter_pending_txs = compute_filter_pending_txs(&ext);
            let allow_unprotected_txs = ext.arc_rpc_allow_unprotected_txs;
            let rpc_limits = ArcRpcLimits {
                max_response_body_size: builder.config().rpc.rpc_max_response_size_bytes() as usize,
                max_batch_entries: ext.arc_rpc_max_batch_entries,
                call_many: CallManyLimits {
                    max_calls: ext.arc_rpc_max_call_many_calls,
                    max_state_overrides: ext.arc_rpc_max_call_many_state_overrides,
                },
            };
            let tx_relays = build_tx_relays(&ext)?;
            let tx_relay_timeout = ext.arc_tx_relays_timeout;
            let rebroadcast_interval =
                std::time::Duration::from_secs(ext.txpool_rebroadcast_interval);

            // Pay revm's lazy KZG trusted-setup init (~2 s) at startup, not inside the first block
            // that touches precompile 0x0a. The warm-up runs concurrently with launch and is not
            // awaited, so it does not add ~2 s to every EL start. The remaining risk is small:
            // - c-kzg (with `std`) caches the setup in a `std::sync::OnceLock`. A 0x0a call that
            //   arrives during the warm-up waits only for the rest of it and does not start a
            //   second init, so this is never slower than no warm-up.
            // - The cache stays cold only until the warm-up ends, about 2 s after the process
            //   starts. Launch overlaps part of that, so the Engine API sees a cold cache for at
            //   most the rest.
            // - In a coordinated restart the CL also restarts and catches up first. Blocks it
            //   executes during catch-up are already decided, so a delay there costs no round.
            // - A round fails only if the proposer or more than 1/3 of voting power is still
            //   cold, and then the cost is one missed round with no safety impact.
            let kzg_warmup = tokio::task::spawn_blocking(arc_node_execution::warm_kzg_settings);

            let handle = builder
                .node(
                    ArcNode::new(
                        arc_rpc_cfg,
                        invalid_tx_list_cfg,
                        addresses_denylist_config,
                        payload_builder_deadline_ms,
                        wait_for_payload,
                        filter_pending_txs,
                        allow_unprotected_txs,
                        rpc_limits,
                        rebroadcast_interval,
                        tx_relays,
                        tx_relay_timeout,
                    )
                    .with_max_trace_bytes(ext.arc_rpc_max_trace_bytes)
                    .with_consensus_ipcpath(ext.consensus_ipcpath.clone()),
                )
                .launch_with_debug_capabilities()
                .await?;

            // Launch returns after the RPC servers, including the Engine API, have started.
            // Until the warm-up ends, a block that calls 0x0a waits for it.
            if !kzg_warmup.is_finished() {
                info!("KZG trusted setup still loading after Engine API start");
            }
            tokio::spawn(async move {
                if let Err(err) = kzg_warmup.await {
                    tracing::error!(%err, "KZG warm-up failed");
                }
            });

            // Report denylist status at startup so operators can confirm the wiring from logs.
            // With --arc.denylist.strict, an unavailable denylist aborts startup.
            match handle.node.provider.latest() {
                Ok(state) => {
                    let state: &dyn StateProvider = &*state;
                    let availability = report_denylist_status(state, &denylist_status_config);
                    enforce_denylist_strict(availability, ext.arc_denylist_strict)?;
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "could not read state to report Arc denylist status at startup"
                    );
                    // An unreadable state is an unavailable denylist under strict mode.
                    enforce_denylist_strict(
                        DenylistAvailability::StorageUnreadable,
                        ext.arc_denylist_strict,
                    )?;
                }
            }

            spawn_pprof_server(ext.pprof_addr.parse()?, ext.pprof_heap_prof);

            handle.node_exit_future.await
        },
    ) {
        eprintln!("Error: {err:?}");
        std::process::exit(1);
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
            tracing::error!(
                error = %e,
                "pprof server failed to start"
            );
        }
    });
}

#[cfg(not(feature = "pprof"))]
fn spawn_pprof_server(_bind_address: std::net::SocketAddr, _heap_prof: bool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{address, Address, B256};

    /// Parse CLI args with `patch_node_command_defaults` applied (mirrors production).
    fn parse_with_arc_defaults<I>(argv: I) -> ArcCli
    where
        I: IntoIterator<Item = &'static str>,
    {
        let patched = patch_node_command_defaults(ArcCli::command());
        ArcCli::from_arg_matches(&patched.get_matches_from(argv)).unwrap()
    }

    /// Run argv through Arc's injection, against the same patched command
    /// production parses with.
    fn for_args<I>(argv: I) -> Vec<String>
    where
        I: IntoIterator<Item = &'static str>,
    {
        let patched = patch_node_command_defaults(ArcCli::command());
        init_arc_pruning(&patched, argv)
            .iter()
            .map(|s| s.to_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn test_extradata_default_is_allowed() {
        let cli = parse_with_arc_defaults(["arc-node-execution", "node"]);
        assert!(cli.validate().is_ok());
    }

    #[test]
    fn test_persistence_backpressure_threshold_default_is_sixteen() {
        let cli = parse_with_arc_defaults(["arc-node-execution", "node"]);
        let Commands::Node(node_cmd) = cli.inner.command else {
            panic!("expected node command");
        };

        assert_eq!(node_cmd.engine.persistence_backpressure_threshold, Some(16));
    }

    #[test]
    fn test_db_read_transaction_timeout_default_is_sixty() {
        let cli = parse_with_arc_defaults(["arc-node-execution", "node"]);
        let Commands::Node(node_cmd) = cli.inner.command else {
            panic!("expected node command");
        };

        assert_eq!(node_cmd.db.read_transaction_timeout, Some(60));
    }

    #[test]
    fn test_db_read_transaction_timeout_explicit_zero_wins() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--db.read-transaction-timeout",
            "0",
        ]);
        let Commands::Node(node_cmd) = cli.inner.command else {
            panic!("expected node command");
        };

        assert_eq!(node_cmd.db.read_transaction_timeout, Some(0));
    }

    #[test]
    fn test_transactions_backup_disabled_by_default() {
        let cli = parse_with_arc_defaults(["arc-node-execution", "node"]);
        let Commands::Node(node_cmd) = cli.inner.command else {
            panic!("expected node command");
        };

        assert!(node_cmd.txpool.disable_transactions_backup);
    }

    #[test]
    fn test_explicit_transactions_backup_path_keeps_backup_disabled() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--txpool.transactions-backup",
            "/tmp/txs.rlp",
        ]);
        let Commands::Node(node_cmd) = cli.inner.command else {
            panic!("expected node command");
        };

        assert_eq!(
            node_cmd.txpool.transactions_backup_path,
            Some(std::path::PathBuf::from("/tmp/txs.rlp"))
        );
        assert!(node_cmd.txpool.disable_transactions_backup);
    }

    #[test]
    fn test_extradata_custom_is_rejected() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--builder.extradata",
            "custom",
        ]);
        assert_eq!(cli.validate(), Err("--builder.extradata is not supported"));
    }

    #[test]
    fn test_validate_rejects_filter_with_pending_block_full() {
        let cli =
            parse_with_arc_defaults(["arc-node-execution", "node", "--rpc.pending-block=full"]);
        assert!(
            cli.validate()
                .unwrap_err()
                .contains("--rpc.pending-block must be 'none'"),
            "default filter + --rpc.pending-block=full must be rejected"
        );
    }

    #[test]
    fn test_validate_allows_expose_with_pending_block_full() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--arc.expose-pending-txs",
            "--rpc.pending-block=full",
        ]);
        assert!(
            cli.validate().is_ok(),
            "--arc.expose-pending-txs + --rpc.pending-block=full must be allowed"
        );
    }

    #[test]
    fn test_validate_rejects_public_api_with_pending_block_full() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--public-api",
            "--rpc.pending-block=full",
        ]);
        assert!(
            cli.validate()
                .unwrap_err()
                .contains("--rpc.pending-block must be 'none'"),
            "--public-api + --rpc.pending-block=full must be rejected"
        );
    }

    #[test]
    fn test_validate_allows_distinct_consensus_ipcpath() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--ipcpath=/tmp/arc/reth.ipc",
            "--auth-ipc",
            "--auth-ipc.path=/tmp/arc/auth.ipc",
            "--consensus-ipcpath=/tmp/arc/consensus.ipc",
        ]);
        assert_eq!(cli.validate(), Ok(()));
    }

    #[test]
    fn test_validate_rejects_consensus_ipcpath_equal_to_ipcpath() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--ipcpath=/tmp/arc/reth.ipc",
            "--consensus-ipcpath=/tmp/arc//reth.ipc",
        ]);
        assert_eq!(
            cli.validate(),
            Err("--consensus-ipcpath must differ from --ipcpath")
        );
    }

    #[test]
    fn test_validate_rejects_consensus_ipcpath_equal_to_auth_ipc_path() {
        let cli = parse_with_arc_defaults([
            "arc-node-execution",
            "node",
            "--auth-ipc",
            "--auth-ipc.path=/tmp/arc/auth.ipc",
            "--consensus-ipcpath=/tmp/arc/auth.ipc",
        ]);
        assert_eq!(
            cli.validate(),
            Err("--consensus-ipcpath must differ from --auth-ipc.path")
        );
    }

    #[test]
    fn test_consensus_ipcpath_defaults_unset() {
        assert_eq!(ext_from_args([]).consensus_ipcpath, None);
    }

    #[test]
    fn test_consensus_ipcpath_parses() {
        assert_eq!(
            ext_from_args(["--consensus-ipcpath", "/tmp/arc/consensus.ipc"]).consensus_ipcpath,
            Some("/tmp/arc/consensus.ipc".to_owned())
        );
    }

    #[test]
    fn test_consensus_ipcpath_empty_rejected() {
        let result = ArcCli::try_parse_from(["arc-node-execution", "node", "--consensus-ipcpath="]);
        assert!(result.is_err_and(|err| err.kind() == clap::error::ErrorKind::InvalidValue));
    }

    #[test]
    fn test_pending_block_default_is_none() {
        let patched = patch_node_command_defaults(ArcCli::command());
        let cli =
            ArcCli::from_arg_matches(&patched.get_matches_from(["arc-node-execution", "node"]))
                .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(
                node_cmd.rpc.rpc_pending_block,
                reth_rpc_eth_types::builder::config::PendingBlockKind::None,
                "Arc default for --rpc.pending-block should be none"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_invalid_tx_list_flags_default_values() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(node_cmd.ext.invalid_tx_list_enable);
            assert_eq!(node_cmd.ext.invalid_tx_list_cap, 100_000);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_invalid_tx_list_flag_explicit_disable() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--invalid-tx-list-enable=false",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(!node_cmd.ext.invalid_tx_list_enable);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_invalid_tx_list_flags_custom_values() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--invalid-tx-list-enable=false",
            "--invalid-tx-list-cap",
            "50000",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(!node_cmd.ext.invalid_tx_list_enable);
            assert_eq!(node_cmd.ext.invalid_tx_list_cap, 50000);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_invalid_tx_list_cap_invalid_value_rejected() {
        let result = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--invalid-tx-list-cap",
            "notanumber",
        ]);
        assert!(result.is_err_and(|err| err.to_string().contains("invalid value")));
    }

    #[test]
    fn test_invalid_tx_list_cap_overflow_rejected() {
        let result = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--invalid-tx-list-cap",
            &u128::MAX.to_string(),
        ]);
        assert!(result.is_err_and(|err| err.to_string().contains("invalid value")));
    }

    #[test]
    fn test_arc_rpc_max_batch_entries_default() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(
                node_cmd.ext.arc_rpc_max_batch_entries,
                ARC_RPC_MAX_BATCH_ENTRIES_DEFAULT
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_batch_entries_custom() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-batch-entries",
            "250",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.arc_rpc_max_batch_entries.get(), 250);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_batch_entries_zero_rejected() {
        let result = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-batch-entries",
            "0",
        ]);
        assert!(
            result.is_err_and(|err| err.to_string().contains("must be >= 1")),
            "0 should be rejected with the must-be->=1 message"
        );
    }

    #[test]
    fn test_arc_rpc_max_call_many_calls_default() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(
                node_cmd.ext.arc_rpc_max_call_many_calls,
                ARC_RPC_MAX_CALL_MANY_CALLS_DEFAULT
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_call_many_calls_custom() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-call-many-calls",
            "25",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.arc_rpc_max_call_many_calls.get(), 25);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_call_many_calls_zero_rejected() {
        let result = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-call-many-calls",
            "0",
        ]);
        assert!(
            result.is_err_and(|err| err.to_string().contains("must be >= 1")),
            "0 should be rejected with the must-be->=1 message"
        );
    }

    #[test]
    fn test_arc_rpc_max_call_many_state_overrides_default() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(
                node_cmd.ext.arc_rpc_max_call_many_state_overrides,
                ARC_RPC_MAX_CALL_MANY_STATE_OVERRIDES_DEFAULT
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_call_many_state_overrides_custom() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-call-many-state-overrides",
            "7",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.arc_rpc_max_call_many_state_overrides.get(), 7);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_call_many_state_overrides_zero_rejected() {
        let result = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-call-many-state-overrides",
            "0",
        ]);
        assert!(
            result.is_err_and(|err| err.to_string().contains("must be >= 1")),
            "0 should be rejected with the must-be->=1 message"
        );
    }

    #[test]
    fn test_arc_rpc_max_trace_bytes_default() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.arc_rpc_max_trace_bytes.get(), 64 * 1024 * 1024);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_trace_bytes_custom() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-trace-bytes",
            "268435456",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.arc_rpc_max_trace_bytes.get(), 268_435_456);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_max_trace_bytes_zero_rejected() {
        let result = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.max-trace-bytes",
            "0",
        ]);
        assert!(
            result.is_err_and(|err| err.to_string().contains("must be >= 1")),
            "0 should be rejected with the must-be->=1 message"
        );
    }

    #[test]
    fn test_arc_builder_deadline_default_unset() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(node_cmd.ext.payload_builder_deadline_ms.is_none());
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_builder_deadline_custom_value() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.builder.deadline",
            "900",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.payload_builder_deadline_ms, Some(900));
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_wait_for_payload_default_is_true() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(node_cmd.ext.wait_for_payload);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_wait_for_payload_disabled() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.builder.wait-for-payload=false",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(!node_cmd.ext.wait_for_payload);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_allow_unprotected_txs_default_is_false() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(
                !node_cmd.ext.arc_rpc_allow_unprotected_txs,
                "default must reject pre-EIP-155 txs over RPC"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_rpc_allow_unprotected_txs_explicit() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.rpc.allow-unprotected-txs",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(node_cmd.ext.arc_rpc_allow_unprotected_txs);
        } else {
            panic!("Expected Node command");
        }
    }

    fn tx_relays_from_args(args: &[&str]) -> eyre::Result<Vec<String>> {
        let mut argv = vec!["arc-node-execution", "node"];
        argv.extend_from_slice(args);
        let cli = ArcCli::try_parse_from(argv).unwrap();
        match &cli.inner.command {
            Commands::Node(cmd) => build_tx_relays(&cmd.ext),
            _ => panic!("Expected Node command"),
        }
    }

    #[test]
    fn test_build_tx_relays_default_empty() {
        assert!(tx_relays_from_args(&[]).unwrap().is_empty());
    }

    #[test]
    fn test_build_tx_relays_parses_csv_in_order() {
        let relays =
            tx_relays_from_args(&["--arc.tx.relays", "http://a:8545,https://b.example"]).unwrap();
        assert_eq!(
            relays,
            vec!["http://a:8545".to_string(), "https://b.example".to_string()]
        );
    }

    #[test]
    fn test_build_tx_relays_trims_and_skips_blank_entries() {
        let relays = tx_relays_from_args(&["--arc.tx.relays", " http://a:8545 , "]).unwrap();
        assert_eq!(relays, vec!["http://a:8545".to_string()]);
    }

    #[test]
    fn test_build_tx_relays_rejects_invalid_url() {
        let err = tx_relays_from_args(&["--arc.tx.relays", "not-a-url"]).unwrap_err();
        assert!(err.to_string().contains("invalid --arc.tx.relays entry"));
    }

    #[test]
    fn test_build_tx_relays_rejects_non_http_urls() {
        for relay in [
            "file:///tmp/upstream",
            "ftp://relay.example",
            "ws://relay.example",
            "wss://relay.example",
        ] {
            let err = tx_relays_from_args(&["--arc.tx.relays", relay])
                .expect_err("transaction relay upstreams must use HTTP or HTTPS");
            assert!(
                err.to_string().contains("must use HTTP or HTTPS"),
                "unexpected error for {relay}: {err}"
            );
        }
    }

    #[test]
    fn test_tx_relays_conflicts_with_forwarder() {
        let result = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--arc.tx.relays",
            "http://a:8545",
            "--rpc.forwarder",
            "http://b:8545",
        ]);
        assert!(
            result.is_err(),
            "--arc.tx.relays must conflict with --rpc.forwarder"
        );
    }

    fn tx_relay_timeout_from_args(args: &[&str]) -> std::time::Duration {
        let mut argv = vec!["arc-node-execution", "node"];
        argv.extend_from_slice(args);
        let cli = ArcCli::try_parse_from(argv).unwrap();
        match &cli.inner.command {
            Commands::Node(cmd) => cmd.ext.arc_tx_relays_timeout,
            _ => panic!("Expected Node command"),
        }
    }

    #[test]
    fn test_tx_relay_timeout_default_matches_const() {
        assert_eq!(
            tx_relay_timeout_from_args(&[]),
            arc_evm_node::DEFAULT_TX_RELAY_TIMEOUT
        );
    }

    #[test]
    fn test_tx_relay_timeout_parses_suffixed_durations() {
        assert_eq!(
            tx_relay_timeout_from_args(&["--arc.tx.relays.timeout", "500ms"]),
            std::time::Duration::from_millis(500)
        );
        assert_eq!(
            tx_relay_timeout_from_args(&["--arc.tx.relays.timeout", "15s"]),
            std::time::Duration::from_secs(15)
        );
    }

    #[test]
    fn test_tx_relay_timeout_bare_number_is_seconds() {
        assert_eq!(
            tx_relay_timeout_from_args(&["--arc.tx.relays.timeout", "15"]),
            std::time::Duration::from_secs(15)
        );
    }

    fn ext_from_args<'a>(args: impl IntoIterator<Item = &'a str>) -> ArcExtraCli {
        let cli = ArcCli::try_parse_from(
            ["arc-node-execution", "node"]
                .into_iter()
                .chain(args)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        match cli.inner.command {
            Commands::Node(cmd) => cmd.ext,
            _ => panic!("Expected Node command"),
        }
    }

    /// The denylist must not be operator-configurable: disabling it or repointing it at a
    /// different list has to require a source change and rebuild, not a CLI flag.
    #[test]
    fn test_arc_denylist_configuration_flags_are_rejected() {
        for flag in [
            "--arc.denylist.enabled",
            "--arc.denylist.address",
            "--arc.denylist.storage-slot",
        ] {
            assert!(
                ArcCli::try_parse_from(["arc-node-execution", "node", flag]).is_err(),
                "{flag} must not be accepted"
            );
        }
    }

    #[test]
    fn test_arc_denylist_exclusions_flag_defaults_empty() {
        assert!(ext_from_args([])
            .arc_denylist_addresses_exclusions
            .is_empty());
    }

    #[test]
    fn test_arc_denylist_strict_flag_defaults_false() {
        assert!(!ext_from_args([]).arc_denylist_strict);
    }

    #[test]
    fn test_arc_denylist_strict_flag_can_be_set() {
        assert!(ext_from_args(["--arc.denylist.strict"]).arc_denylist_strict);
    }

    #[test]
    fn enforce_denylist_strict_aborts_when_unavailable_and_strict() {
        assert!(enforce_denylist_strict(DenylistAvailability::ContractMissing, true).is_err());
        assert!(enforce_denylist_strict(DenylistAvailability::StorageUnreadable, true).is_err());
    }

    #[test]
    fn enforce_denylist_strict_allows_available_and_non_strict() {
        assert!(enforce_denylist_strict(DenylistAvailability::Available, true).is_ok());
        assert!(enforce_denylist_strict(DenylistAvailability::ContractMissing, false).is_ok());
        assert!(enforce_denylist_strict(DenylistAvailability::StorageUnreadable, false).is_ok());
    }

    /// Fake denylist reader driving `report_denylist_status` without a live provider.
    struct FakeReader {
        has_code: bool,
        storage_read_fails: bool,
    }

    impl DenylistStorageReader for FakeReader {
        fn read_storage(
            &self,
            _address: Address,
            _slot: alloy_primitives::StorageKey,
        ) -> Result<Option<B256>, arc_execution_validation::DenylistError> {
            if self.storage_read_fails {
                return Err(arc_execution_validation::DenylistError::StorageReadFailed(
                    reth_ethereum::provider::ProviderError::UnsupportedProvider,
                ));
            }
            Ok(None)
        }

        fn is_deployed_at(
            &self,
            _address: Address,
        ) -> Result<bool, arc_execution_validation::DenylistError> {
            Ok(self.has_code)
        }
    }

    fn localdev_denylist_config() -> AddressesDenylistConfig {
        AddressesDenylistConfig::new(
            address!("0x36059b615370eB999e8eC0c9401835B407834221"),
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        )
    }

    #[tracing_test::traced_test]
    #[test]
    fn startup_log_reports_ok_when_available() {
        let reader = FakeReader {
            has_code: true,
            storage_read_fails: false,
        };
        let availability = report_denylist_status(&reader, &localdev_denylist_config());
        assert_eq!(availability, DenylistAvailability::Available);
        // One contiguous substring pins the message, field order, and single-line co-location.
        assert!(logs_contain(
            "Arc denylist status enabled=true \
             contract_address=0x36059b615370eB999e8eC0c9401835B407834221 \
             storage_slot=0x1d7e1388d3ae56f3d9c18b1ce8d2b3b1a238a0edf682d2053af5d8a1d2f12f00 \
             diagnosis=\"ok\""
        ));
        assert!(!logs_contain("Arc denylist is not available"));
    }

    #[tracing_test::traced_test]
    #[test]
    fn startup_log_warns_when_contract_missing() {
        let reader = FakeReader {
            has_code: false,
            storage_read_fails: false,
        };
        let availability = report_denylist_status(&reader, &localdev_denylist_config());
        assert_eq!(availability, DenylistAvailability::ContractMissing);
        // Contiguous substrings pin both the INFO line and the WARN line, in field order.
        assert!(logs_contain(
            "Arc denylist status enabled=true \
             contract_address=0x36059b615370eB999e8eC0c9401835B407834221 \
             storage_slot=0x1d7e1388d3ae56f3d9c18b1ce8d2b3b1a238a0edf682d2053af5d8a1d2f12f00 \
             diagnosis=\"failed\""
        ));
        assert!(logs_contain(
            "Arc denylist is not available \
             contract_address=0x36059b615370eB999e8eC0c9401835B407834221 \
             reason=\"no contract code at the configured denylist address\""
        ));
    }

    #[tracing_test::traced_test]
    #[test]
    fn startup_log_warns_with_error_when_storage_unreadable() {
        let reader = FakeReader {
            has_code: true,
            storage_read_fails: true,
        };
        let availability = report_denylist_status(&reader, &localdev_denylist_config());
        assert_eq!(availability, DenylistAvailability::StorageUnreadable);
        assert!(logs_contain(
            "Arc denylist status enabled=true \
             contract_address=0x36059b615370eB999e8eC0c9401835B407834221 \
             storage_slot=0x1d7e1388d3ae56f3d9c18b1ce8d2b3b1a238a0edf682d2053af5d8a1d2f12f00 \
             diagnosis=\"failed\""
        ));
        // The WARN line must carry the underlying read error, not only the reason.
        assert!(logs_contain(
            "Arc denylist is not available \
             contract_address=0x36059b615370eB999e8eC0c9401835B407834221 \
             reason=\"denylist contract could not be read\" \
             err=Storage read failed: this provider does not support this request"
        ));
    }

    #[test]
    fn strict_abort_message_is_exact() {
        let err = enforce_denylist_strict(DenylistAvailability::ContractMissing, true).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Arc denylist is unavailable (no contract code at the configured denylist address); \
             refusing to start because --arc.denylist.strict is set"
        );
    }

    #[test]
    fn test_build_addresses_denylist_config_uses_chain_spec_address() {
        use arc_execution_config::chainspec::{DEVNET, LOCAL_DEV, MAINNET, TESTNET};

        for spec in [&*LOCAL_DEV, &*DEVNET, &*TESTNET, &*MAINNET] {
            let cfg = build_addresses_denylist_config(spec, &ext_from_args([])).unwrap();
            assert_eq!(cfg.contract_address(), spec.denylist_address().unwrap());
            assert_eq!(cfg.storage_slot(), DEFAULT_DENYLIST_ERC7201_BASE_SLOT);
            assert!(cfg.addresses_exclusions().is_empty());
        }
    }

    #[test]
    fn test_build_addresses_denylist_config_applies_exclusions() {
        use arc_execution_config::chainspec::MAINNET;

        let ext = ext_from_args([
            "--arc.denylist.addresses-exclusions",
            "0x3600000000000000000000000000000000000001,0x3600000000000000000000000000000000000002",
        ]);
        let cfg = build_addresses_denylist_config(&MAINNET, &ext).unwrap();

        // Exclusions are ops recovery only; they must not move the contract address.
        assert_eq!(cfg.contract_address(), MAINNET.denylist_address().unwrap());
        assert_eq!(
            cfg.addresses_exclusions(),
            &[
                address!("0x3600000000000000000000000000000000000001"),
                address!("0x3600000000000000000000000000000000000002"),
            ]
        );
    }

    #[test]
    fn test_build_addresses_denylist_config_rejects_unknown_chain() {
        use alloy_genesis::Genesis;
        use arc_execution_config::chainspec::ArcChainSpec;
        use reth_chainspec::ChainSpec;

        let mut genesis: Genesis =
            serde_json::from_str(include_str!("../../../assets/localdev/genesis.json")).unwrap();
        genesis.config.chain_id = 999999;
        let spec = ArcChainSpec::new(ChainSpec::from_genesis(genesis));

        let err = build_addresses_denylist_config(&spec, &ext_from_args([])).unwrap_err();
        assert!(
            err.to_string()
                .contains("no Arc denylist is defined for chain id 999999"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_build_addresses_denylist_config_invalid_exclusion_rejected() {
        use arc_execution_config::chainspec::MAINNET;

        let ext = ext_from_args(["--arc.denylist.addresses-exclusions", "not-an-address"]);
        let err = build_addresses_denylist_config(&MAINNET, &ext).unwrap_err();
        assert!(err
            .to_string()
            .contains("invalid --arc.denylist.addresses-exclusions"));
    }

    #[test]
    fn test_arc_expose_pending_txs_default_is_false() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(
                !node_cmd.ext.arc_expose_pending_txs,
                "Default: --arc.expose-pending-txs should be false (pending txs hidden by default)"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_arc_expose_pending_txs_when_set() {
        let cli =
            ArcCli::try_parse_from(["arc-node-execution", "node", "--arc.expose-pending-txs"])
                .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(
                node_cmd.ext.arc_expose_pending_txs,
                "--arc.expose-pending-txs should flip the flag"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_public_api_default_is_false() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(
                !node_cmd.ext.public_api,
                "Default: --public-api should be false"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_public_api_when_set() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node", "--public-api"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(node_cmd.ext.public_api, "--public-api should flip the flag");
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_public_api_conflicts_with_expose_pending_txs() {
        use clap::error::ErrorKind;

        let err = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--public-api",
            "--arc.expose-pending-txs",
        ])
        .unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::ArgumentConflict,
            "clap should reject --public-api + --arc.expose-pending-txs as a conflict"
        );
    }

    #[test]
    fn test_public_api_enables_filter() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node", "--public-api"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(
                compute_filter_pending_txs(&node_cmd.ext),
                "--public-api alone must enable the filter"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_compute_filter_pending_txs_default_hides() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(
                compute_filter_pending_txs(&node_cmd.ext),
                "default config must keep the filter on"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_compute_filter_pending_txs_expose_disables() {
        let cli =
            ArcCli::try_parse_from(["arc-node-execution", "node", "--arc.expose-pending-txs"])
                .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(
                !compute_filter_pending_txs(&node_cmd.ext),
                "--arc.expose-pending-txs must disable the filter"
            );
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_pprof_heap_prof_default_is_false() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(!node_cmd.ext.pprof_heap_prof);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_pprof_heap_prof_when_set() {
        let cli =
            ArcCli::try_parse_from(["arc-node-execution", "node", "--pprof.heap-prof"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert!(node_cmd.ext.pprof_heap_prof);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn full_preset_is_exact() {
        let defaults = arc_pruning_defaults();

        assert_eq!(
            defaults.full_prune_modes,
            PruneModes {
                sender_recovery: Some(PruneMode::Full),
                transaction_lookup: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
                receipts: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
                account_history: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
                storage_history: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
                bodies_history: Some(PruneMode::Distance(PRESETS_PRUNE_FULL_DISTANCE)),
                receipts_log_filter: Default::default(),
            }
        );
        assert!(!defaults.full_bodies_history_use_pre_merge);
    }

    #[test]
    fn minimal_preset_is_exact() {
        let defaults = arc_pruning_defaults();

        assert_eq!(
            defaults.minimal_prune_modes,
            PruneModes {
                sender_recovery: Some(PruneMode::Full),
                transaction_lookup: Some(PruneMode::Distance(
                    PRESETS_PRUNE_MINIMAL_TX_LOOKUP_DISTANCE
                )),
                receipts: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_RECEIPTS_DISTANCE)),
                account_history: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_DISTANCE)),
                storage_history: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_DISTANCE)),
                bodies_history: Some(PruneMode::Distance(PRESETS_PRUNE_MINIMAL_DISTANCE)),
                receipts_log_filter: Default::default(),
            }
        );
    }

    /// --full gets --prune.block-interval=128 injected.
    #[test]
    fn test_full_preset_argv_translation() {
        let translated = for_args(["arc-node", "node", "--full"]);
        assert!(
            translated.contains(&"--full".to_owned()),
            "must retain --full"
        );
        assert!(
            translated.iter().any(|s| s == FLAG_BLOCK_INTERVAL),
            "must inject --prune.block-interval"
        );
    }

    /// --minimal gets --prune.block-interval=128 injected.
    #[test]
    fn test_minimal_preset_argv_translation() {
        let translated = for_args(["arc-node", "node", "--minimal"]);
        assert!(
            translated.contains(&"--minimal".to_owned()),
            "must retain --minimal"
        );
        assert!(
            translated.iter().any(|s| s == FLAG_BLOCK_INTERVAL),
            "must inject --prune.block-interval"
        );
    }

    /// Explicit --prune.block-interval overrides the injected default.
    #[test]
    fn test_full_preset_explicit_block_interval_overrides() {
        let translated = for_args(["arc-node", "node", "--full", "--prune.block-interval=1000"]);
        assert!(
            translated.contains(&"--full".to_owned()),
            "must retain --full"
        );
        assert!(
            translated.contains(&"--prune.block-interval=1000".to_owned()),
            "must keep user-supplied block interval"
        );
        assert!(
            !translated.contains(&FLAG_BLOCK_INTERVAL.to_owned()),
            "must not inject default block interval when user supplied one"
        );
    }

    /// `download --full` must not get --prune.block-interval injected; the flag
    /// is a restore profile there, not a node pruning preset.
    #[test]
    fn test_download_full_does_not_inject_block_interval() {
        let translated = for_args(["arc-node", "download", "--full"]);
        assert!(
            translated.contains(&"--full".to_owned()),
            "must retain --full"
        );
        assert!(
            !translated.iter().any(|s| s == FLAG_BLOCK_INTERVAL),
            "must not inject --prune.block-interval on download"
        );
    }

    /// `download --minimal` must not get --prune.block-interval injected either.
    #[test]
    fn test_download_minimal_does_not_inject_block_interval() {
        let translated = for_args(["arc-node", "download", "--minimal"]);
        assert!(
            translated.contains(&"--minimal".to_owned()),
            "must retain --minimal"
        );
        assert!(
            !translated.iter().any(|s| s == FLAG_BLOCK_INTERVAL),
            "must not inject --prune.block-interval on download"
        );
    }

    /// Unrelated args are passed through and --datadir is injected.
    #[test]
    fn test_arc_pruning_init_injects_datadir() {
        let translated = for_args(["arc-node", "node", "--http"]);
        assert!(translated.contains(&"arc-node".to_owned()));
        assert!(translated.contains(&"--http".to_owned()));
        assert!(
            translated.iter().any(|s| s.starts_with("--datadir=")),
            "must inject --datadir"
        );
        assert!(
            translated.iter().any(|s| s.contains(".arc/execution")),
            "--datadir must point to ~/.arc/execution"
        );
    }

    /// Explicit --datadir is not overridden.
    #[test]
    fn test_arc_pruning_explicit_datadir_not_overridden() {
        let translated = for_args(["arc-node", "node", "--datadir=/custom/path"]);
        assert!(translated.contains(&"--datadir=/custom/path".to_owned()));
        assert_eq!(
            translated
                .iter()
                .filter(|s| s.starts_with("--datadir"))
                .count(),
            1,
            "must not inject a second --datadir"
        );
    }

    /// Subcommands that don't accept --datadir must not receive the injected flag.
    #[test]
    fn test_arc_pruning_no_datadir_for_p2p() {
        let translated = for_args(["arc-node", "p2p"]);
        assert!(
            !translated.iter().any(|s| s.starts_with("--datadir")),
            "p2p must not receive --datadir"
        );
    }

    #[test]
    fn test_arc_pruning_no_datadir_for_config() {
        let translated = for_args(["arc-node", "config"]);
        assert!(
            !translated.iter().any(|s| s.starts_with("--datadir")),
            "config must not receive --datadir"
        );
    }

    #[test]
    fn test_arc_pruning_no_datadir_for_dump_genesis() {
        let translated = for_args(["arc-node", "dump-genesis"]);
        assert!(
            !translated.iter().any(|s| s.starts_with("--datadir")),
            "dump-genesis must not receive --datadir"
        );
    }

    /// A valueless global flag before the subcommand must not suppress the injection.
    #[test]
    fn test_global_flag_before_node_still_injects_block_interval() {
        let translated = for_args(["arc-node", "-vvv", "node", "--full"]);
        assert!(
            translated.iter().any(|s| s == FLAG_BLOCK_INTERVAL),
            "must inject --prune.block-interval"
        );
    }

    /// Same when the global flag consumes the token after it.
    #[test]
    fn test_valued_global_flag_before_node_still_injects_block_interval() {
        let translated = for_args(["arc-node", "--log.file.directory", "/x", "node", "--full"]);
        assert!(
            translated.iter().any(|s| s == FLAG_BLOCK_INTERVAL),
            "must inject --prune.block-interval"
        );
    }

    /// Explicit --prune.block-interval still wins when a global flag precedes the subcommand.
    #[test]
    fn test_explicit_block_interval_overrides_after_global_flag() {
        let translated = for_args([
            "arc-node",
            "--log.file.directory",
            "/x",
            "node",
            "--prune.block-interval=1000",
        ]);
        assert!(
            translated.contains(&"--prune.block-interval=1000".to_owned()),
            "must keep user-supplied block interval"
        );
        assert!(
            !translated.contains(&FLAG_BLOCK_INTERVAL.to_owned()),
            "must not inject default block interval when user supplied one"
        );
    }

    /// A global flag's value is not the subcommand: `dump-genesis` is the value of
    /// `--log.file.directory`, and `node` is the real subcommand.
    #[test]
    fn test_global_flag_value_is_not_read_as_subcommand() {
        let translated = for_args([
            "arc-node",
            "--log.file.directory",
            "dump-genesis",
            "node",
            "--full",
        ]);
        assert!(
            translated.iter().any(|s| s == FLAG_BLOCK_INTERVAL),
            "must resolve `node` past the flag value and inject --prune.block-interval"
        );
        assert!(
            translated.iter().any(|s| s.starts_with("--datadir")),
            "must resolve `node` past the flag value and inject --datadir"
        );
    }

    /// Pins `detect_subcommand`'s contract, so a `None` from a failed parse cannot be
    /// mistaken for a correctly excluded subcommand.
    #[test]
    fn test_detect_subcommand_contract() {
        let cmd = patch_node_command_defaults(ArcCli::command());
        let detect = |argv: &[&str]| {
            let args: Vec<std::ffi::OsString> = argv.iter().map(std::ffi::OsString::from).collect();
            detect_subcommand(&cmd, &args)
        };
        assert_eq!(detect(&["arc-node", "node"]).as_deref(), Some("node"));
        assert_eq!(
            detect(&["arc-node", "--log.file.directory", "dump-genesis", "node"]).as_deref(),
            Some("node"),
            "a flag's value must not be read as the subcommand"
        );
        assert_eq!(
            detect(&["arc-node", "dump-genesis"]).as_deref(),
            Some("dump-genesis")
        );
        assert_eq!(detect(&["arc-node"]), None, "no subcommand");
        assert_eq!(
            detect(&["arc-node", "--not-a-flag"]),
            None,
            "unparseable argv"
        );
    }

    #[test]
    fn test_txpool_rebroadcast_interval_default() {
        let cli = ArcCli::try_parse_from(["arc-node-execution", "node"]).unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.txpool_rebroadcast_interval, 60);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_txpool_rebroadcast_interval_custom() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--txpool.rebroadcast-interval",
            "120",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.txpool_rebroadcast_interval, 120);
        } else {
            panic!("Expected Node command");
        }
    }

    #[test]
    fn test_txpool_rebroadcast_interval_zero_disables() {
        let cli = ArcCli::try_parse_from([
            "arc-node-execution",
            "node",
            "--txpool.rebroadcast-interval",
            "0",
        ])
        .unwrap();
        if let Commands::Node(node_cmd) = cli.inner.command {
            assert_eq!(node_cmd.ext.txpool_rebroadcast_interval, 0);
        } else {
            panic!("Expected Node command");
        }
    }
}

#[cfg(test)]
mod public_api_tests {
    use super::*;

    #[test]
    fn unsafe_modules_empty_when_selection_is_subset_of_safe() {
        let sel = RpcModuleSelection::try_from_selection(["eth", "net", "web3", "rpc"]).unwrap();
        let unsafe_ = unsafe_public_api_modules(&sel);
        assert!(unsafe_.is_empty(), "eth/net/web3/rpc are all safe");
    }

    #[test]
    fn unsafe_modules_lists_sensitive_namespaces() {
        let sel = RpcModuleSelection::try_from_selection([
            "eth", "net", "web3", "txpool", "debug", "trace", "admin",
        ])
        .unwrap();
        let unsafe_: HashSet<_> = unsafe_public_api_modules(&sel).into_iter().collect();
        assert_eq!(
            unsafe_,
            HashSet::from([
                RethRpcModule::Txpool,
                RethRpcModule::Debug,
                RethRpcModule::Trace,
                RethRpcModule::Admin,
            ])
        );
    }

    #[test]
    fn unsafe_modules_treats_other_as_unsafe() {
        let sel = RpcModuleSelection::try_from_selection(["eth", "custom"]).unwrap();
        let unsafe_ = unsafe_public_api_modules(&sel);
        assert_eq!(unsafe_.len(), 1);
        assert!(matches!(unsafe_[0], RethRpcModule::Other(_)));
    }

    #[test]
    fn unsafe_modules_handles_all_selection() {
        let sel = RpcModuleSelection::All;
        let unsafe_ = unsafe_public_api_modules(&sel);
        assert!(!unsafe_.is_empty());
        assert!(!unsafe_.contains(&RethRpcModule::Eth));
        assert!(!unsafe_.contains(&RethRpcModule::Rpc));
    }

    #[tracing_test::traced_test]
    #[test]
    fn warn_if_public_api_unsafe_none_is_silent() {
        warn_if_public_api_unsafe(None, "--http.api");
        assert!(!logs_contain("sensitive namespaces"));
    }

    #[tracing_test::traced_test]
    #[test]
    fn warn_if_public_api_unsafe_safe_selection_is_silent() {
        let sel = RpcModuleSelection::try_from_selection(["eth", "net", "web3"]).unwrap();
        warn_if_public_api_unsafe(Some(&sel), "--http.api");
        assert!(!logs_contain("sensitive namespaces"));
    }

    #[tracing_test::traced_test]
    #[test]
    fn warn_if_public_api_unsafe_unsafe_selection_warns() {
        let sel = RpcModuleSelection::try_from_selection(["eth", "txpool", "debug"]).unwrap();
        warn_if_public_api_unsafe(Some(&sel), "--ws.api");
        assert!(logs_contain("sensitive namespaces"));
        assert!(logs_contain("--ws.api"));
        assert!(logs_contain("txpool"));
        assert!(logs_contain("debug"));
    }
}

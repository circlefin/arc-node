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

//! Setup configuration for Arc e2e tests.

use arc_consensus_types::header::ArcHeaderVersion;
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_evm_node::node::{ArcNode, ArcRpcConfig};
use arc_execution_config::addresses_denylist::{
    AddressesDenylistConfig, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, DENYLIST_ADDRESS_LOCALDEV,
};
use arc_execution_config::chainspec::{set_forced_header_version, ArcChainSpec, LOCAL_DEV};
use arc_execution_txpool::InvalidTxListConfig;
use reth_chainspec::EthChainSpec;
use reth_e2e_test_utils::NodeHelperType;
use reth_ethereum_engine_primitives::EthPayloadAttributes;
use reth_node_builder::{EngineNodeLauncher, Node, NodeBuilder, NodeConfig, NodeHandle};
use reth_node_core::args::{DiscoveryArgs, NetworkArgs, RpcServerArgs};
use reth_provider::providers::BlockchainProvider;
use reth_rpc_server_types::RpcModuleSelection;
use reth_tasks::Runtime;
use std::{num::NonZeroUsize, sync::Arc};

/// Setup configuration for Arc e2e tests.
///
/// Creates a single-node environment using the Arc chain spec and node configuration.
pub struct ArcSetup {
    chain_spec: Arc<ArcChainSpec>,
    forced_header_version: Option<ArcHeaderVersion>,
    addresses_denylist_config: Option<AddressesDenylistConfig>,
    invalid_tx_list_config: Option<InvalidTxListConfig>,
    rpc_gas_cap: Option<u64>,
    share_sparse_trie: bool,
    parallel_state_root: bool,
    persistence_threshold: Option<u64>,
    memory_block_buffer_target: Option<u64>,
    arc_rpc_config: Option<ArcRpcConfig>,
    filter_pending_txs: bool,
    max_trace_bytes: Option<NonZeroUsize>,
}

impl Default for ArcSetup {
    fn default() -> Self {
        Self::new()
    }
}

impl ArcSetup {
    /// Creates a new setup with default configuration.
    ///
    /// Uses the LOCAL_DEV chain spec which has all Arc hardforks active at block 0.
    pub fn new() -> Self {
        Self {
            chain_spec: LOCAL_DEV.clone(),
            forced_header_version: None,
            addresses_denylist_config: None,
            invalid_tx_list_config: None,
            rpc_gas_cap: None,
            share_sparse_trie: false,
            parallel_state_root: true,
            persistence_threshold: None,
            memory_block_buffer_target: None,
            arc_rpc_config: None,
            filter_pending_txs: true,
            max_trace_bytes: None,
        }
    }

    /// Sets a custom chain spec.
    pub fn with_chain_spec(mut self, chain_spec: Arc<ArcChainSpec>) -> Self {
        self.chain_spec = chain_spec;
        self
    }

    /// Forces the block producer to stamp `version` on every header it assembles, or the default
    /// Legacy header when `None`.
    ///
    /// [`ArcTestNode::start`][crate::ArcTestNode::start] carries `version` over to the node, which
    /// checks every payload it produces against it.
    pub fn with_forced_header_version(mut self, version: Option<ArcHeaderVersion>) -> Self {
        self.forced_header_version = version;
        self
    }

    /// The header version the producer is forced to stamp, if any.
    pub const fn forced_header_version(&self) -> Option<ArcHeaderVersion> {
        self.forced_header_version
    }

    /// Sets a custom addresses denylist config for Engine API / newPayload validation tests.
    pub fn with_addresses_denylist_config(
        mut self,
        addresses_denylist_config: AddressesDenylistConfig,
    ) -> Self {
        self.addresses_denylist_config = Some(addresses_denylist_config);
        self
    }

    /// Sets a custom invalid tx list config for testing invalid transaction caching.
    pub fn with_invalid_tx_list_config(
        mut self,
        invalid_tx_list_config: InvalidTxListConfig,
    ) -> Self {
        self.invalid_tx_list_config = Some(invalid_tx_list_config);
        self
    }

    /// Overrides Reth's `--rpc.gascap` (per-request gas budget on `eth_call`,
    /// `eth_estimateGas`, and the trace/debug call variants). When unset the
    /// node uses Reth's stock default.
    pub fn with_rpc_gas_cap(mut self, rpc_gas_cap: u64) -> Self {
        self.rpc_gas_cap = Some(rpc_gas_cap);
        self
    }

    /// Enables Reth's shared sparse-trie payload-builder path
    /// (`--engine.share-sparse-trie-with-payload-builder`) for this node.
    ///
    /// Sharing is off by default. Turning this on shares the engine's sparse-trie
    /// task with the payload builder, so the build path reuses the precomputed root.
    /// Enable it only in tests that specifically exercise that path.
    pub fn with_share_sparse_trie(mut self, enabled: bool) -> Self {
        self.share_sparse_trie = enabled;
        self
    }

    /// Controls Reth's parallel state-root task. Enabled by default.
    pub fn with_parallel_state_root(mut self, enabled: bool) -> Self {
        self.parallel_state_root = enabled;
        self
    }

    /// Overrides the number of in-memory canonical blocks required to trigger persistence.
    pub fn with_persistence_threshold(mut self, blocks: u64) -> Self {
        self.persistence_threshold = Some(blocks);
        self
    }

    /// Overrides the number of recent canonical blocks retained in memory.
    pub fn with_memory_block_buffer_target(mut self, blocks: u64) -> Self {
        self.memory_block_buffer_target = Some(blocks);
        self
    }

    /// Overrides the node's default-off `arc` namespace configuration.
    pub fn with_arc_rpc_config(mut self, arc_rpc_config: ArcRpcConfig) -> Self {
        self.arc_rpc_config = Some(arc_rpc_config);
        self
    }

    /// Disables the pending-tx RPC filter (`--arc.expose-pending-txs`).
    ///
    /// Pool-only `eth_getTransactionBySenderAndNonce` answers, pending-block
    /// queries, and pending-tx subscriptions/filters are forwarded to Reth.
    pub fn with_expose_pending_txs(mut self) -> Self {
        self.filter_pending_txs = false;
        self
    }

    /// Overrides the per-transaction RPC tracer input cap (`--arc.rpc.max-trace-bytes`).
    pub fn with_max_trace_bytes(mut self, max_trace_bytes: NonZeroUsize) -> Self {
        self.max_trace_bytes = Some(max_trace_bytes);
        self
    }

    /// Launches the configured single-node test environment.
    pub async fn launch(
        self,
    ) -> eyre::Result<(NodeHelperType<ArcNode>, reth_e2e_test_utils::wallet::Wallet)> {
        eyre::ensure!(
            !self.share_sparse_trie || self.parallel_state_root,
            "sparse-trie sharing requires the parallel state-root task"
        );

        let denylist_config = self.addresses_denylist_config.clone().unwrap_or_else(|| {
            AddressesDenylistConfig::new(
                DENYLIST_ADDRESS_LOCALDEV,
                DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
                Vec::new(),
            )
        });
        let mut arc_node = ArcNode::with_denylist_config(denylist_config);
        if let Some(cfg) = self.invalid_tx_list_config {
            arc_node.invalid_tx_list_cfg = cfg;
        }
        if let Some(cfg) = self.arc_rpc_config {
            arc_node.rpc_cfg = cfg;
        }
        arc_node.filter_pending_txs = self.filter_pending_txs;
        if let Some(max_trace_bytes) = self.max_trace_bytes {
            arc_node = arc_node.with_max_trace_bytes(max_trace_bytes);
        }

        // Applied at launch, not in the builder, so a later `with_chain_spec` cannot drop it.
        let chain_spec = set_forced_header_version(&self.chain_spec, self.forced_header_version);

        Self::launch_node(
            chain_spec,
            arc_node,
            self.rpc_gas_cap,
            self.share_sparse_trie,
            self.parallel_state_root,
            self.persistence_threshold,
            self.memory_block_buffer_target,
        )
        .await
    }

    /// Launches a single Arc test node with the given chain spec and node configuration.
    async fn launch_node(
        chain_spec: Arc<ArcChainSpec>,
        arc_node: ArcNode,
        rpc_gas_cap: Option<u64>,
        share_sparse_trie: bool,
        parallel_state_root: bool,
        persistence_threshold: Option<u64>,
        memory_block_buffer_target: Option<u64>,
    ) -> eyre::Result<(NodeHelperType<ArcNode>, reth_e2e_test_utils::wallet::Wallet)> {
        let attributes_generator = |_timestamp: u64| -> ArcPayloadAttributes {
            ArcPayloadAttributes::with_placeholder_proposer(EthPayloadAttributes::default())
        };

        let runtime = Runtime::test();
        let network_config = NetworkArgs {
            discovery: DiscoveryArgs {
                disable_discovery: true,
                ..DiscoveryArgs::default()
            },
            ..NetworkArgs::default()
        };
        // Enable the parallel state-root task by default. Reth 2.2 sizes its proof/trie workers
        // to the host's core count. Targeted tests can still disable it to cover the sequential
        // path.
        let tree_config = reth_node_api::TreeConfig::default()
            .with_cross_block_cache_size(1024 * 1024)
            .with_has_enough_parallelism(parallel_state_root)
            .with_share_sparse_trie_with_payload_builder(share_sparse_trie);
        let tree_config = match persistence_threshold {
            Some(blocks) => tree_config.with_persistence_threshold(blocks),
            None => tree_config,
        };
        let tree_config = match memory_block_buffer_target {
            Some(blocks) => tree_config.with_memory_block_buffer_target(blocks),
            None => tree_config,
        };
        let mut rpc_args = RpcServerArgs::default()
            .with_unused_ports()
            .with_http()
            .with_http_api(RpcModuleSelection::All);
        if let Some(cap) = rpc_gas_cap {
            rpc_args.rpc_gas_cap = cap;
        }
        let node_config = NodeConfig::new(chain_spec.clone())
            .with_network(network_config)
            .with_unused_ports()
            .with_rpc(rpc_args);

        let NodeHandle {
            node,
            node_exit_future,
        } = NodeBuilder::new(node_config)
            .testing_node(runtime)
            .with_types_and_provider::<ArcNode, BlockchainProvider<_>>()
            .with_components(arc_node.components_builder())
            .with_add_ons(arc_node.add_ons())
            .launch_with_fn(|builder| {
                let launcher = EngineNodeLauncher::new(
                    builder.task_executor().clone(),
                    builder.config().datadir(),
                    tree_config,
                );
                builder.launch_with(launcher)
            })
            .await?;

        tokio::spawn(async move {
            node_exit_future.await.expect("node exited unexpectedly");
        });

        let node: NodeHelperType<ArcNode> =
            reth_e2e_test_utils::node::NodeTestContext::new(node, attributes_generator).await?;
        let genesis_number = chain_spec.genesis_header().inner().number;
        let genesis = node.block_hash(genesis_number);
        node.update_forkchoice(genesis, genesis).await?;

        // Generate 10 wallets to match localdev genesis allocations.
        // Index 7 is the operator (minter role on NativeFiatToken).
        let wallet =
            reth_e2e_test_utils::wallet::Wallet::new(10).with_chain_id(chain_spec.chain().id());

        Ok((node, wallet))
    }
}

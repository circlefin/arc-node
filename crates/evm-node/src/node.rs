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

//! Arc Node types config.
//! Fork from <https://github.com/paradigmxyz/reth/blob/v1.7.0/crates/ethereum/node/src/node.rs>
//! Reference to EthereumNode and add our customization
//! - inject the EVM customization in ArcExecutorBuilder
//! - inject our consensus ArcConsensus in ArcConsensusBuilder
//! - inject ArcEngineValidatorBuilder in ArcEngineValidatorBuilder

use crate::arc_engine_api::ArcEngineApiBuilder;
use crate::payload::ArcLocalPayloadAttributesBuilder;
use arc_consensus_types::payload::ArcExecutionData;
use arc_evm::evm::MAX_TRACE_BYTES_DEFAULT;
use arc_evm::{ArcEvmConfig, ArcEvmFactory};
use arc_execution_validation::ArcConsensus;
use reth_chainspec::{ChainSpecProvider, EthereumHardforks, Hardforks};
use reth_engine_primitives::{ConsensusEngineHandle, EngineTypes};
use reth_ethereum_engine_primitives::EthPayloadTypes;
use reth_evm::{
    ConfigureEvm, EvmFactory, EvmFactoryFor, NextBlockEnvAttributes, SenderRecoveryCache,
};
use reth_network::{primitives::BasicNetworkPrimitives, NetworkHandle, PeersInfo};
use reth_node_api::{
    AddOnsContext, FullNodeComponents, HeaderTy, NodeAddOns, PayloadAttributesBuilder,
    PrimitivesTy, TxTy,
};
use reth_node_builder::{
    components::{
        BasicPayloadServiceBuilder, ComponentsBuilder, ConsensusBuilder, ExecutorBuilder,
        NetworkBuilder,
    },
    node::{FullNodeTypes, NodeTypes},
    rpc::{
        BasicEngineApiBuilder, BasicEngineValidatorBuilder, EngineApiBuilder, EngineValidatorAddOn,
        EngineValidatorBuilder, EthApiBuilder, EthApiCtx, PayloadValidatorBuilder, RethRpcAddOns,
        RpcAddOns, RpcHandle,
    },
    BuilderContext, DebugNode, Node, NodeAdapter, NodeConfig,
};
use reth_payload_primitives::PayloadTypes;
use reth_provider::{providers::ProviderFactoryBuilder, EthStorage};
use reth_rpc::{eth::core::EthApi, ValidationApi};
use reth_rpc_api::servers::{BlockSubmissionValidationApiServer, EthApiServer};
use reth_rpc_builder::{
    config::RethRpcServerConfig, middleware::RethRpcMiddleware, TransportRpcModules,
};
use reth_rpc_eth_api::{
    helpers::config::{EthConfigApiServer, EthConfigHandler},
    RpcConvert, RpcTypes, SignableTxRequest,
};
use reth_rpc_eth_types::{error::FromEvmError, EthApiError, EthStateCache};
use reth_rpc_server_types::RethRpcModule;
use reth_tracing::tracing::{error, info, warn};
use reth_transaction_pool::{
    blobstore::BlobStore, EthPoolTransaction, Pool, PoolPooledTx, TransactionOrdering,
    TransactionValidator,
};
use revm::context::TxEnv;
use std::{default::Default, marker::PhantomData, num::NonZeroUsize, sync::Arc};

use arc_consensus_types::header::ArcHeader;
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_consensus_types::rpc_header::ArcRpcBlock;
use arc_execution_config::addresses_denylist::AddressesDenylistConfig;
use arc_execution_config::chainspec::{ArcChainSpec, HeaderVersionProvider};
use arc_execution_payload::{
    payload::ArcNetworkPayloadBuilderBuilder, ArcBuiltPayload, ArcEngineTypes,
};
use arc_execution_txpool::{ArcPoolBuilder, InvalidTxList, InvalidTxListConfig};
use arc_primitives::{ArcBlock, ArcPrimitives, ArcTxEnvelope};
use eyre::WrapErr;

// FIXME use the ethereum chain spec temporary, we need to define Arc chain spec
// original traits for ChainSpec in this file `Hardforks + EthereumHardforks + EthExecutorSpec`

use crate::rpc::pending_env::ArcPendingEnvBuilder;
use crate::rpc::simulate::{ArcSimulate, ArcSimulateApiServer, ETH_SIMULATE_V1};
use crate::rpc_middleware::{ArcRpcLayer, ArcRpcLimits, DEFAULT_TX_RELAY_TIMEOUT};
use crate::rpc_types::{arc_rpc_converter, ArcRpcConverter, ArcRpcTransaction, ArcRpcTypes};
use crate::ArcEngineValidator;

/// RPC methods that Arc serves only over IPC, never on public RPC transports.
const IPC_ONLY_RPC_METHODS: [&str; 10] = [
    "eth_callBundle",
    "eth_sendBundle",
    "eth_cancelBundle",
    "eth_sendPrivateTransaction",
    "eth_sendPrivateRawTransaction",
    "eth_cancelPrivateTransaction",
    // Unbounded target count per request.
    "eth_getMultiProof",
    // Removes every pooled transaction.
    "debug_clearTxpool",
    // `traceChain` traces an unbounded block range per subscription.
    "debug_subscribe",
    "debug_unsubscribe",
];

fn remove_ipc_only_rpc_methods(modules: &mut TransportRpcModules) {
    modules.remove_http_methods(IPC_ONLY_RPC_METHODS);
    modules.remove_ws_methods(IPC_ONLY_RPC_METHODS);
}

/// RPC methods the consensus client's `EthereumAPI` (`arc-eth-engine`) sends on its
/// `--eth-socket`. The consensus IPC server serves only these; extend both together.
const CONSENSUS_IPC_METHODS: [&str; 3] = ["eth_chainId", "eth_getBlockByNumber", "eth_call"];

/// Removes every method outside [`CONSENSUS_IPC_METHODS`] from `module`.
///
/// Fails when `module` lacks one of them, so a method renamed upstream stops the node at startup
/// instead of failing consensus calls later.
fn retain_consensus_ipc_methods<Context: Send + Sync + 'static>(
    module: &mut jsonrpsee::RpcModule<Context>,
) -> eyre::Result<()> {
    let served: Vec<&'static str> = module.method_names().collect();
    if let Some(missing) = CONSENSUS_IPC_METHODS
        .iter()
        .find(|method| !served.contains(method))
    {
        eyre::bail!("consensus IPC module does not serve `{missing}`");
    }
    for method in served {
        if !CONSENSUS_IPC_METHODS.contains(&method) {
            module.remove_method(method);
        }
    }
    Ok(())
}

/// Starts the consensus IPC server at `path`.
///
/// The server runs its own `EthApi`, sized like the public one by `--rpc.max-blocking-io-requests`
/// and `--rpc-cache.*`, so consensus calls never wait for permits public RPC holds. Its state cache
/// fills on demand; entries are keyed by block hash, so they stay correct across reorgs.
async fn launch_consensus_ipc<N, EthB>(
    path: String,
    node: &N,
    config: &NodeConfig<<N::Types as NodeTypes>::ChainSpec>,
    engine_handle: ConsensusEngineHandle<<N::Types as NodeTypes>::Payload>,
    sender_recovery_cache: Option<SenderRecoveryCache>,
) -> eyre::Result<()>
where
    N: FullNodeComponents,
    EthB: EthApiBuilder<N>,
{
    let eth_config = config.rpc.eth_config();
    let max_blocking_io_requests = eth_config.max_blocking_io_requests;
    let cache = EthStateCache::spawn_with(
        node.provider().clone(),
        eth_config.cache,
        node.task_executor().clone(),
    );
    let eth_api = EthB::default()
        .build_eth_api(EthApiCtx {
            components: node,
            config: eth_config,
            cache,
            sender_recovery_cache,
            engine_handle,
        })
        .await?;

    let mut module = eth_api.into_rpc();
    retain_consensus_ipc_methods(&mut module)?;

    let server_handle = config
        .rpc
        .ipc_server_builder()
        .build(path.clone())
        .start(module)
        .await
        .wrap_err("failed to start the consensus IPC server")?;
    info!(
        %path,
        max_blocking_io_requests,
        "Consensus IPC server started"
    );

    // The server stops once its handle is dropped, so the task keeps it alive.
    node.task_executor()
        .spawn_critical_task("consensus IPC server", server_handle.stopped());
    Ok(())
}

fn register_arc_rpc_namespace<F>(
    modules: &mut TransportRpcModules,
    cfg: &ArcRpcConfig,
    build: F,
) -> eyre::Result<()>
where
    F: FnOnce(
        Option<String>,
    ) -> eyre::Result<jsonrpsee::RpcModule<crate::rpc::arc::DefaultArcApiImpl>>,
{
    if !cfg.enabled {
        return Ok(());
    }
    let arc_module =
        build(cfg.upstream_url.clone()).wrap_err("failed to build `arc` RPC namespace")?;
    modules.merge_configured(arc_module)?;
    Ok(())
}

/// Type configuration for a regular Arc node.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ArcNode {
    pub rpc_cfg: ArcRpcConfig,
    pub invalid_tx_list_cfg: InvalidTxListConfig,
    pub addresses_denylist_config: AddressesDenylistConfig,
    /// Custom payload builder loop time limit in milliseconds. When set, used instead of Reth's builder.deadline.
    pub payload_builder_deadline_ms: Option<u64>,
    /// When true, `on_missing_payload` waits for the in-flight build instead of
    /// racing an empty block.
    pub wait_for_payload: bool,
    /// When true (default), pending-tx RPCs are restricted
    /// (`eth_subscribe("newPendingTransactions")`, `eth_newPendingTransactionFilter`,
    /// `eth_pendingTransactions`, `eth_getBlockByNumber("pending")`). `eth_getTransactionBySenderAndNonce`
    /// is forwarded, then pending answers are removed
    /// so committed sender+nonce lookups still succeed.
    /// When false, all requests are forwarded.
    /// CLI users opt out of the default via `--arc.expose-pending-txs`.
    /// `--public-api` also forces this to `true` (and conflicts with `--arc.expose-pending-txs`).
    pub filter_pending_txs: bool,
    /// When true, raw transaction submission RPCs accept pre-EIP-155
    /// (replay-unprotected) transactions. Defaults to false, matching Geth.
    /// P2P-received transactions and transactions included in blocks by other
    /// validators are unaffected.
    pub allow_unprotected_txs: bool,
    /// Size and work limits the Arc RPC middleware applies to each request.
    pub rpc_limits: ArcRpcLimits,
    /// Interval between tx rebroadcast rounds. Zero disables rebroadcast.
    pub rebroadcast_interval: std::time::Duration,
    /// Upstream RPC URLs for transaction relay, in priority order. Empty disables relaying.
    pub tx_relays: Vec<String>,
    /// Connection timeout for relays, and request timeout for async relayed submissions.
    pub tx_relay_timeout: std::time::Duration,
    /// Per-transaction cap on call input bytes passed to an RPC tracer.
    pub max_trace_bytes: NonZeroUsize,
    /// IPC path of the consensus-only RPC server. `None` starts no such server.
    pub consensus_ipcpath: Option<String>,
}

impl ArcNode {
    /// Node with default settings and an explicitly supplied denylist config.
    pub fn with_denylist_config(addresses_denylist_config: AddressesDenylistConfig) -> Self {
        Self {
            rpc_cfg: ArcRpcConfig::default(),
            invalid_tx_list_cfg: InvalidTxListConfig::default(),
            addresses_denylist_config,
            payload_builder_deadline_ms: None,
            wait_for_payload: true,
            filter_pending_txs: true,
            allow_unprotected_txs: false,
            rpc_limits: ArcRpcLimits::default(),
            rebroadcast_interval: crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL,
            tx_relays: Vec::new(),
            tx_relay_timeout: DEFAULT_TX_RELAY_TIMEOUT,
            max_trace_bytes: MAX_TRACE_BYTES_DEFAULT,
            consensus_ipcpath: None,
        }
    }

    /// Creates a new `ArcNode`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rpc_cfg: ArcRpcConfig,
        invalid_tx_list_cfg: InvalidTxListConfig,
        addresses_denylist_config: AddressesDenylistConfig,
        payload_builder_deadline_ms: Option<u64>,
        wait_for_payload: bool,
        filter_pending_txs: bool,
        allow_unprotected_txs: bool,
        rpc_limits: ArcRpcLimits,
        rebroadcast_interval: std::time::Duration,
        tx_relays: Vec<String>,
        tx_relay_timeout: std::time::Duration,
    ) -> Self {
        Self {
            rpc_cfg,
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
            max_trace_bytes: MAX_TRACE_BYTES_DEFAULT,
            consensus_ipcpath: None,
        }
    }

    /// Sets the per-transaction cap on call input bytes passed to an RPC tracer.
    pub fn with_max_trace_bytes(mut self, max_trace_bytes: NonZeroUsize) -> Self {
        self.max_trace_bytes = max_trace_bytes;
        self
    }

    /// Sets the IPC path of the consensus-only RPC server.
    pub fn with_consensus_ipcpath(mut self, consensus_ipcpath: Option<String>) -> Self {
        self.consensus_ipcpath = consensus_ipcpath;
        self
    }

    /// Returns a [`ComponentsBuilder`] configured for a regular Arc node.
    pub fn components<Node>(
        invalid_tx_list_cfg: &InvalidTxListConfig,
        addresses_denylist_config: &AddressesDenylistConfig,
        payload_builder_deadline_ms: Option<u64>,
        wait_for_payload: bool,
        rebroadcast_interval: std::time::Duration,
        max_trace_bytes: NonZeroUsize,
    ) -> ComponentsBuilder<
        Node,
        ArcPoolBuilder,
        BasicPayloadServiceBuilder<ArcNetworkPayloadBuilderBuilder>,
        ArcNetworkBuilder,
        ArcExecutorBuilder,
        ArcConsensusBuilder,
    >
    where
        Node: FullNodeTypes<Types: NodeTypes<ChainSpec = ArcChainSpec, Primitives = ArcPrimitives>>,
        <Node::Types as NodeTypes>::Payload:
            PayloadTypes<BuiltPayload = ArcBuiltPayload, PayloadAttributes = ArcPayloadAttributes>,
    {
        let invalid_tx_list_opt = if invalid_tx_list_cfg.enabled {
            info!(
                capacity = invalid_tx_list_cfg.capacity,
                "Invalid tx list is enabled; initializing"
            );
            Some(InvalidTxList::new(invalid_tx_list_cfg.capacity))
        } else {
            info!("Invalid tx list is disabled");
            None
        };

        let pb_builder = ArcNetworkPayloadBuilderBuilder::new(
            invalid_tx_list_opt.clone(),
            payload_builder_deadline_ms,
            wait_for_payload,
        );
        ComponentsBuilder::default()
            .node_types::<Node>()
            .pool(ArcPoolBuilder::new(
                invalid_tx_list_opt,
                addresses_denylist_config.clone(),
            ))
            .executor(ArcExecutorBuilder::new(max_trace_bytes))
            .payload(BasicPayloadServiceBuilder::new(pb_builder))
            .network(ArcNetworkBuilder::default().with_rebroadcast_interval(rebroadcast_interval))
            .consensus(ArcConsensusBuilder::default())
    }

    /// Instantiates the [`ProviderFactoryBuilder`] for an Arc node.
    pub fn provider_factory_builder() -> ProviderFactoryBuilder<Self> {
        ProviderFactoryBuilder::default()
    }
}

impl NodeTypes for ArcNode {
    type Primitives = ArcPrimitives;
    type ChainSpec = ArcChainSpec;
    type Storage = EthStorage<ArcTxEnvelope, ArcHeader>;
    type Payload = ArcEngineTypes;
}

/// Builds [`EthApi`] for Arc.
#[derive(Debug)]
pub struct ArcEthApiBuilder<NetworkT = ArcRpcTypes>(PhantomData<NetworkT>);

impl<NetworkT> Default for ArcEthApiBuilder<NetworkT> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<N, NetworkT> EthApiBuilder<N> for ArcEthApiBuilder<NetworkT>
where
    N: FullNodeComponents<
        Types: NodeTypes<ChainSpec = ArcChainSpec, Primitives = ArcPrimitives>,
        Evm: ConfigureEvm<NextBlockEnvCtx = NextBlockEnvAttributes>,
    >,
    NetworkT: RpcTypes<TransactionRequest: SignableTxRequest<TxTy<N::Types>>>,
    ArcRpcConverter<N, NetworkT>: RpcConvert<
        Primitives = PrimitivesTy<N::Types>,
        Error = EthApiError,
        Network = NetworkT,
        Evm = N::Evm,
    >,
    EthApiError: FromEvmError<N::Evm>,
{
    type EthApi = EthApi<N, ArcRpcConverter<N, NetworkT>>;

    async fn build_eth_api(self, ctx: EthApiCtx<'_, N>) -> eyre::Result<Self::EthApi> {
        let converter = arc_rpc_converter::<N, NetworkT>(ctx.components.provider().chain_spec());
        Ok(ctx
            .eth_api_builder()
            .with_rpc_converter(converter)
            .with_pending_env_builder(ArcPendingEnvBuilder)
            .build())
    }
}

/// Configuration for the ARC RPC namespace.
#[derive(Debug, Clone, Default)]
pub struct ArcRpcConfig {
    /// Whether the ARC namespace is enabled.
    pub enabled: bool,
    /// Optional upstream `malachite-app` RPC URL.
    pub upstream_url: Option<String>,
}

impl ArcRpcConfig {
    pub fn new(enabled: bool, upstream_url: Option<String>) -> Self {
        Self {
            enabled,
            upstream_url,
        }
    }
}

/// The `ArcEngineApiBuilder` the default Arc node config uses.
type ArcEngineApiBuilderDefault = ArcEngineApiBuilder<ArcEngineValidatorBuilder>;

/// Add-ons for Arc
#[derive(Debug)]
pub struct ArcAddOns<
    N: FullNodeComponents,
    EthB: EthApiBuilder<N>,
    PVB,
    EB = BasicEngineApiBuilder<PVB>,
    EVB = BasicEngineValidatorBuilder<PVB>,
    RpcMiddleware = ArcRpcLayer,
> {
    inner: RpcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>,
    arc_rpc: ArcRpcConfig,
    consensus_ipcpath: Option<String>,
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> ArcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents,
    EthB: EthApiBuilder<N>,
{
    /// Creates a new instance from the inner `RpcAddOns`.
    pub fn new(
        inner: RpcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>,
        arc_rpc: ArcRpcConfig,
    ) -> Self {
        Self {
            inner,
            arc_rpc,
            consensus_ipcpath: None,
        }
    }
}

impl<N> Default
    for ArcAddOns<N, ArcEthApiBuilder, ArcEngineValidatorBuilder, ArcEngineApiBuilderDefault>
where
    N: FullNodeComponents<
        Types: NodeTypes<
            ChainSpec = ArcChainSpec,
            Payload: EngineTypes<ExecutionData = ArcExecutionData>
                         + PayloadTypes<PayloadAttributes = ArcPayloadAttributes>,
            Primitives = ArcPrimitives,
        >,
    >,
    ArcEthApiBuilder: EthApiBuilder<N>,
{
    fn default() -> Self {
        let addons = RpcAddOns::new(
            ArcEthApiBuilder::default(),
            ArcEngineValidatorBuilder::default(),
            ArcEngineApiBuilder {
                payload_validator_builder: ArcEngineValidatorBuilder::default(),
            },
            BasicEngineValidatorBuilder::default(),
            Default::default(),
            Default::default(),
        );
        Self::new(addons, ArcRpcConfig::default())
    }
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> ArcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents,
    EthB: EthApiBuilder<N>,
{
    /// Replace the engine API builder.
    pub fn with_engine_api<T>(
        self,
        engine_api_builder: T,
    ) -> ArcAddOns<N, EthB, PVB, T, EVB, RpcMiddleware>
    where
        T: Send,
    {
        ArcAddOns::new(self.inner.with_engine_api(engine_api_builder), self.arc_rpc)
            .with_consensus_ipcpath(self.consensus_ipcpath)
    }

    /// Replace the payload validator builder.
    pub fn with_payload_validator<V, T>(
        self,
        payload_validator_builder: T,
    ) -> ArcAddOns<N, EthB, T, EB, EVB, RpcMiddleware> {
        ArcAddOns::new(
            self.inner.with_payload_validator(payload_validator_builder),
            self.arc_rpc,
        )
        .with_consensus_ipcpath(self.consensus_ipcpath)
    }

    /// Sets rpc middleware
    pub fn with_rpc_middleware<T>(self, rpc_middleware: T) -> ArcAddOns<N, EthB, PVB, EB, EVB, T>
    where
        T: Send,
    {
        ArcAddOns::new(self.inner.with_rpc_middleware(rpc_middleware), self.arc_rpc)
            .with_consensus_ipcpath(self.consensus_ipcpath)
    }

    /// Sets the tokio runtime for the RPC servers.
    ///
    /// Caution: This runtime must not be created from within asynchronous context.
    pub fn with_tokio_runtime(self, tokio_runtime: Option<tokio::runtime::Handle>) -> Self {
        Self::new(self.inner.with_tokio_runtime(tokio_runtime), self.arc_rpc)
            .with_consensus_ipcpath(self.consensus_ipcpath)
    }

    /// Replace entire ARC RPC config.
    pub fn with_arc_rpc_config(mut self, cfg: ArcRpcConfig) -> Self {
        self.arc_rpc = cfg;
        self
    }

    /// Sets the IPC path of the consensus-only RPC server. `None` starts no such server.
    pub fn with_consensus_ipcpath(mut self, path: Option<String>) -> Self {
        self.consensus_ipcpath = path;
        self
    }
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> NodeAddOns<N>
    for ArcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents<
        Types: NodeTypes<
            ChainSpec = ArcChainSpec,
            Primitives = ArcPrimitives,
            Payload: EngineTypes<ExecutionData = ArcExecutionData>,
        >,
        Evm: ConfigureEvm<NextBlockEnvCtx = NextBlockEnvAttributes>,
    >,
    EthB: EthApiBuilder<N>,
    PVB: Send,
    EB: EngineApiBuilder<N>,
    EVB: EngineValidatorBuilder<N>,
    EthApiError: FromEvmError<N::Evm>,
    EvmFactoryFor<N::Evm>: EvmFactory<Tx = TxEnv>,
    RpcMiddleware: RethRpcMiddleware,
{
    type Handle = RpcHandle<N, EthB::EthApi>;

    async fn launch_add_ons(
        self,
        ctx: reth_node_api::AddOnsContext<'_, N>,
    ) -> eyre::Result<Self::Handle> {
        // `ValidationApi` re-executes flashbots submissions as stock `ExecutionData` payloads, so it
        // is parametrized on the stock payload type, not Arc's `ArcExecutionData` carrier. The Arc
        // validator serves it through its `Into<ArcExecutionData>` (Legacy) conversion.
        let validation_api = ValidationApi::<_, _, EthPayloadTypes>::new(
            ctx.node.provider().clone(),
            Arc::new(ctx.node.consensus().clone()),
            ctx.node.evm_config().clone(),
            ctx.config.rpc.flashbots_config(),
            ctx.node.task_executor().clone(),
            Arc::new(ArcEngineValidator::new(ctx.config.chain.clone())),
            ctx.sender_recovery_cache.clone(),
        );

        let eth_config =
            EthConfigHandler::new(ctx.node.provider().clone(), ctx.node.evm_config().clone());

        let node = ctx.node.clone();
        let config = ctx.config;
        let engine_handle = ctx.beacon_engine_handle.clone();
        let sender_recovery_cache = ctx.sender_recovery_cache.clone();
        let Self {
            inner,
            arc_rpc,
            consensus_ipcpath,
        } = self;

        let handle = inner
            .launch_add_ons_with(ctx, move |container| {
                container.modules.merge_if_module_configured(
                    RethRpcModule::Flashbots,
                    validation_api.into_rpc(),
                )?;

                container
                    .modules
                    .merge_if_module_configured(RethRpcModule::Eth, eth_config.into_rpc())?;
                container
                    .modules
                    .remove_method_from_configured(ETH_SIMULATE_V1);
                container.modules.merge_if_module_configured(
                    RethRpcModule::Eth,
                    ArcSimulate::new(container.registry.eth_api().clone()).into_rpc(),
                )?;
                // Reth includes these in the eth namespace. Remove them from externally
                // reachable transports while retaining trusted local IPC access.
                remove_ipc_only_rpc_methods(container.modules);
                register_arc_rpc_namespace(
                    container.modules,
                    &arc_rpc,
                    crate::rpc::arc::build_arc_rpc_module,
                )?;

                Ok(())
            })
            .await?;

        if let Some(path) = consensus_ipcpath {
            launch_consensus_ipc::<N, EthB>(
                path,
                &node,
                config,
                engine_handle,
                sender_recovery_cache,
            )
            .await?;
        }

        Ok(handle)
    }
}

impl<N, EthB, PVB, EB, EVB> RethRpcAddOns<N> for ArcAddOns<N, EthB, PVB, EB, EVB>
where
    N: FullNodeComponents<
        Types: NodeTypes<
            ChainSpec = ArcChainSpec,
            Primitives = ArcPrimitives,
            Payload: EngineTypes<ExecutionData = ArcExecutionData>,
        >,
        Evm: ConfigureEvm<NextBlockEnvCtx = NextBlockEnvAttributes>,
    >,
    EthB: EthApiBuilder<N>,
    PVB: PayloadValidatorBuilder<N>,
    EB: EngineApiBuilder<N>,
    EVB: EngineValidatorBuilder<N>,
    EthApiError: FromEvmError<N::Evm>,
    EvmFactoryFor<N::Evm>: EvmFactory<Tx = TxEnv>,
{
    type EthApi = EthB::EthApi;

    fn hooks_mut(&mut self) -> &mut reth_node_builder::rpc::RpcHooks<N, Self::EthApi> {
        self.inner.hooks_mut()
    }
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> EngineValidatorAddOn<N>
    for ArcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents<
        Types: NodeTypes<
            ChainSpec = ArcChainSpec,
            Primitives = ArcPrimitives,
            Payload: EngineTypes<ExecutionData = ArcExecutionData>,
        >,
        Evm: ConfigureEvm<NextBlockEnvCtx = NextBlockEnvAttributes>,
    >,
    EthB: EthApiBuilder<N>,
    PVB: Send,
    EB: EngineApiBuilder<N>,
    EVB: EngineValidatorBuilder<N>,
    EthApiError: FromEvmError<N::Evm>,
    EvmFactoryFor<N::Evm>: EvmFactory<Tx = TxEnv>,
    RpcMiddleware: Send,
{
    type ValidatorBuilder = EVB;

    fn engine_validator_builder(&self) -> Self::ValidatorBuilder {
        self.inner.engine_validator_builder()
    }
}

impl<N> Node<N> for ArcNode
where
    N: FullNodeTypes<Types = Self>,
{
    type ComponentsBuilder = ComponentsBuilder<
        N,
        ArcPoolBuilder,
        BasicPayloadServiceBuilder<ArcNetworkPayloadBuilderBuilder>,
        ArcNetworkBuilder,
        ArcExecutorBuilder,
        ArcConsensusBuilder,
    >;

    type AddOns = ArcAddOns<
        NodeAdapter<N>,
        ArcEthApiBuilder,
        ArcEngineValidatorBuilder,
        ArcEngineApiBuilderDefault,
        BasicEngineValidatorBuilder<ArcEngineValidatorBuilder>,
        ArcRpcLayer,
    >;

    fn components_builder(&self) -> Self::ComponentsBuilder {
        Self::components(
            &self.invalid_tx_list_cfg,
            &self.addresses_denylist_config,
            self.payload_builder_deadline_ms,
            self.wait_for_payload,
            self.rebroadcast_interval,
            self.max_trace_bytes,
        )
    }

    fn add_ons(&self) -> Self::AddOns {
        ArcAddOns::default()
            .with_arc_rpc_config(self.rpc_cfg.clone())
            .with_consensus_ipcpath(self.consensus_ipcpath.clone())
            .with_rpc_middleware(ArcRpcLayer::new(
                self.filter_pending_txs,
                self.allow_unprotected_txs,
                self.rpc_limits,
                self.tx_relays.clone(),
                self.tx_relay_timeout,
            ))
    }
}

impl<N: FullNodeComponents<Types = Self>> DebugNode<N> for ArcNode {
    type RpcBlock = ArcRpcBlock<ArcRpcTransaction>;

    fn rpc_to_primitive_block(rpc_block: Self::RpcBlock) -> ArcBlock {
        // The header variant follows the Arc fields the response carried, so a V1 block imported
        // over `eth_` stays V1.
        //
        // This reth trait method is infallible, so an inconsistent header (version and Arc fields
        // disagree) can only be logged and degraded to Legacy. Nothing downstream compares the
        // served hash, because reth reseals the block with `SealedBlock::new_unhashed` and
        // recomputes it. The import then fails as a layout mismatch on a V1 chain, or stalls the
        // follower on a Legacy one, so this log line is the only record of the cause.
        rpc_block
            .into_consensus_block()
            .convert_transactions()
            .map_header(|header| {
                let block_number = header.inner().inner.number;
                let (arc_header, error) = header.into_arc_header_degrading();
                if let Some(reason) = error {
                    error!(
                        block_number,
                        reason = %reason,
                        "eth_ block carries an inconsistent Arc header; degrading to Legacy, which \
                         cannot import as the block the peer served"
                    );
                }
                arc_header
            })
    }

    fn local_payload_attributes_builder(
        chain_spec: &Self::ChainSpec,
    ) -> impl PayloadAttributesBuilder<<Self::Payload as PayloadTypes>::PayloadAttributes, HeaderTy<Self>>
    {
        ArcLocalPayloadAttributesBuilder::new(Arc::new(chain_spec.clone()))
    }
}

/// A regular Arc evm and executor builder.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ArcExecutorBuilder {
    /// Per-transaction cap on call input bytes passed to an RPC tracer.
    max_trace_bytes: NonZeroUsize,
}

impl ArcExecutorBuilder {
    /// Creates an executor builder with the given trace input cap.
    pub fn new(max_trace_bytes: NonZeroUsize) -> Self {
        Self { max_trace_bytes }
    }
}

impl<Types, Node> ExecutorBuilder<Node> for ArcExecutorBuilder
where
    Types: NodeTypes<ChainSpec = ArcChainSpec, Primitives = ArcPrimitives>,
    Node: FullNodeTypes<Types = Types>,
{
    type EVM = ArcEvmConfig;

    async fn build_evm(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::EVM> {
        let chain_spec = ctx.chain_spec().clone();
        let evm_factory =
            ArcEvmFactory::new(chain_spec.clone()).with_max_trace_bytes(self.max_trace_bytes);
        Ok(ArcEvmConfig::new(chain_spec, evm_factory))
    }
}

/// Arc network builder with optional tx rebroadcast.
#[derive(Debug, Clone, Copy)]
pub struct ArcNetworkBuilder {
    rebroadcast_interval: std::time::Duration,
}

impl Default for ArcNetworkBuilder {
    fn default() -> Self {
        Self {
            rebroadcast_interval: crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL,
        }
    }
}

impl ArcNetworkBuilder {
    pub fn with_rebroadcast_interval(mut self, interval: std::time::Duration) -> Self {
        self.rebroadcast_interval = interval;
        self
    }
}

impl<Node, V, T, S> NetworkBuilder<Node, Pool<V, T, S>> for ArcNetworkBuilder
where
    Node: FullNodeTypes<Types: NodeTypes<ChainSpec: Hardforks>>,
    V: TransactionValidator<Transaction: EthPoolTransaction<Consensus = TxTy<Node::Types>>>
        + 'static,
    T: TransactionOrdering<Transaction = V::Transaction>,
    S: BlobStore + Clone,
{
    type Network = NetworkHandle<
        BasicNetworkPrimitives<PrimitivesTy<Node::Types>, PoolPooledTx<Pool<V, T, S>>>,
    >;

    async fn build_network(
        self,
        ctx: &BuilderContext<Node>,
        pool: Pool<V, T, S>,
    ) -> eyre::Result<Self::Network> {
        let network = ctx.network_builder().await?;
        let rebroadcast_pool = if self.rebroadcast_interval.is_zero() {
            None
        } else {
            Some(pool.clone())
        };
        let handle = ctx.start_network(network, pool);
        info!(target: "reth::cli", enode=%handle.local_node_record(), "P2P networking initialized");

        if let Some(pool) = rebroadcast_pool {
            if let Some(txns_handle) = handle.transactions_handle().await {
                let rebroadcaster = crate::rebroadcast::TxRebroadcaster::new(
                    pool,
                    txns_handle,
                    self.rebroadcast_interval,
                );
                ctx.task_executor()
                    .spawn_task(Box::pin(rebroadcaster.run()));
                info!(
                    target: "arc::txpool::rebroadcast",
                    interval_secs = self.rebroadcast_interval.as_secs(),
                    "Transaction rebroadcast task started"
                );
            } else {
                warn!(
                    target: "arc::txpool::rebroadcast",
                    "Transaction rebroadcast disabled: no transactions handle available"
                );
            }
        }

        Ok(handle)
    }
}

/// A basic Arc consensus builder.
#[derive(Debug, Default, Clone, Copy)]
pub struct ArcConsensusBuilder {
    // TODO add closure to modify consensus
}

impl<Node> ConsensusBuilder<Node> for ArcConsensusBuilder
where
    Node: FullNodeTypes<Types: NodeTypes<ChainSpec = ArcChainSpec, Primitives = ArcPrimitives>>,
{
    type Consensus = Arc<ArcConsensus<<Node::Types as NodeTypes>::ChainSpec>>;

    async fn build_consensus(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::Consensus> {
        Ok(Arc::new(ArcConsensus::new(ctx.chain_spec())))
    }
}

/// Builder for [`ArcEngineValidator`].
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct ArcEngineValidatorBuilder;

impl<Node, Types> PayloadValidatorBuilder<Node> for ArcEngineValidatorBuilder
where
    Types: NodeTypes<
        ChainSpec: Hardforks + EthereumHardforks + HeaderVersionProvider + Clone + 'static,
        Payload: EngineTypes<ExecutionData = ArcExecutionData>
                     + PayloadTypes<PayloadAttributes = ArcPayloadAttributes>,
        Primitives = ArcPrimitives,
    >,
    Node: FullNodeComponents<Types = Types>,
{
    type Validator = ArcEngineValidator<Types::ChainSpec>;

    async fn build(self, ctx: &AddOnsContext<'_, Node>) -> eyre::Result<Self::Validator> {
        Ok(ArcEngineValidator::new(ctx.config.chain.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_execution_config::addresses_denylist::{
        DEFAULT_DENYLIST_ERC7201_BASE_SLOT, DENYLIST_ADDRESS_LOCALDEV,
    };
    use jsonrpsee::RpcModule;

    fn module_with_ipc_only_methods() -> RpcModule<()> {
        const SUBSCRIPTION_METHODS: [&str; 2] = ["debug_subscribe", "debug_unsubscribe"];
        let mut module = RpcModule::new(());
        for method in IPC_ONLY_RPC_METHODS
            .into_iter()
            .filter(|method| !SUBSCRIPTION_METHODS.contains(method))
        {
            module
                .register_method(method, |_, _, _| "ipc-only")
                .unwrap();
        }
        module
            .register_subscription(
                "debug_subscribe",
                "debug_subscription",
                "debug_unsubscribe",
                |_, _, _, _| async {},
            )
            .unwrap();
        module
            .register_method("eth_blockNumber", |_, _, _| "0x1")
            .unwrap();
        module
    }

    fn empty_transport_modules() -> TransportRpcModules {
        let module = RpcModule::new(());
        TransportRpcModules::default()
            .with_http(module.clone())
            .with_ws(module.clone())
            .with_ipc(module)
    }

    fn http_has_method(modules: &TransportRpcModules, method: &str) -> bool {
        modules
            .http_methods(|name| name == method)
            .unwrap()
            .method_names()
            .next()
            .is_some()
    }

    #[test]
    fn removes_ipc_only_rpc_methods_from_public_transports_only() {
        let module = module_with_ipc_only_methods();
        let mut modules = TransportRpcModules::default()
            .with_http(module.clone())
            .with_ws(module.clone())
            .with_ipc(module);

        remove_ipc_only_rpc_methods(&mut modules);

        for method in IPC_ONLY_RPC_METHODS {
            assert!(modules
                .http_methods(|name| name == method)
                .unwrap()
                .method_names()
                .next()
                .is_none());
            assert!(modules
                .ws_methods(|name| name == method)
                .unwrap()
                .method_names()
                .next()
                .is_none());
            assert!(modules
                .ipc_methods(|name| name == method)
                .unwrap()
                .method_names()
                .next()
                .is_some());
        }

        assert!(modules
            .http_methods(|name| name == "eth_blockNumber")
            .unwrap()
            .method_names()
            .next()
            .is_some());
        assert!(modules
            .ws_methods(|name| name == "eth_blockNumber")
            .unwrap()
            .method_names()
            .next()
            .is_some());
        assert!(modules
            .ipc_methods(|name| name == "eth_blockNumber")
            .unwrap()
            .method_names()
            .next()
            .is_some());
    }

    fn module_with_methods(methods: &[&'static str]) -> RpcModule<()> {
        let mut module = RpcModule::new(());
        for method in methods {
            module.register_method(method, |_, _, _| "ok").unwrap();
        }
        module
    }

    #[test]
    fn retain_consensus_ipc_methods_keeps_only_consensus_methods() {
        let mut module = module_with_methods(&[
            "eth_chainId",
            "eth_getBlockByNumber",
            "eth_call",
            "eth_callMany",
            "eth_getLogs",
            "eth_sendRawTransaction",
        ]);

        retain_consensus_ipc_methods(&mut module).unwrap();

        let mut served: Vec<_> = module.method_names().collect();
        served.sort_unstable();
        let mut expected = CONSENSUS_IPC_METHODS.to_vec();
        expected.sort_unstable();
        assert_eq!(served, expected);
    }

    #[test]
    fn retain_consensus_ipc_methods_rejects_module_missing_a_consensus_method() {
        let mut module = module_with_methods(&["eth_chainId", "eth_getBlockByNumber"]);

        let err = retain_consensus_ipc_methods(&mut module).unwrap_err();

        assert_eq!(
            err.to_string(),
            "consensus IPC module does not serve `eth_call`"
        );
    }

    /// Sends one JSON-RPC request over the IPC socket at `path` and returns the response.
    async fn ipc_request(path: &std::path::Path, method: &str) -> serde_json::Value {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
        let request =
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": []});
        stream
            .write_all(request.to_string().as_bytes())
            .await
            .unwrap();
        let mut response = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let read = stream.read(&mut buf).await.unwrap();
            assert!(read > 0, "IPC connection closed before a response");
            response.extend_from_slice(&buf[..read]);
            if let Ok(value) = serde_json::from_slice(&response) {
                return value;
            }
        }
    }

    #[tokio::test]
    async fn consensus_ipc_server_serves_only_consensus_methods() {
        let dir = tempfile::tempdir().unwrap();
        let consensus_ipcpath = dir.path().join("consensus.ipc");

        let mut config = NodeConfig::new(arc_execution_config::chainspec::LOCAL_DEV.clone())
            .with_unused_ports()
            .set_dev(true);
        config.rpc.ipcdisable = true;
        let node = ArcNode::with_denylist_config(AddressesDenylistConfig::new(
            DENYLIST_ADDRESS_LOCALDEV,
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        ))
        .with_consensus_ipcpath(Some(consensus_ipcpath.to_string_lossy().to_string()));
        let _node = reth_node_builder::NodeBuilder::new(config)
            .testing_node(reth_tasks::TaskExecutor::test())
            .node(node)
            .launch()
            .await
            .unwrap();

        let response = ipc_request(&consensus_ipcpath, "eth_chainId").await;
        assert_eq!(response["result"], "0x539", "{response}");

        let response = ipc_request(&consensus_ipcpath, "eth_blockNumber").await;
        assert_eq!(response["error"]["code"], -32601, "{response}");
    }

    #[test]
    fn register_arc_rpc_namespace_skips_build_when_disabled() {
        let mut modules = empty_transport_modules();
        let cfg = ArcRpcConfig::default();
        register_arc_rpc_namespace(&mut modules, &cfg, |_| {
            panic!("builder must not run when the namespace is disabled")
        })
        .unwrap();
        assert!(!http_has_method(&modules, "arc_getVersion"));
        assert!(!http_has_method(&modules, "arc_getCertificate"));
    }

    #[test]
    fn register_arc_rpc_namespace_merges_methods_when_enabled() {
        let mut modules = empty_transport_modules();
        let cfg = ArcRpcConfig::new(true, Some("http://127.0.0.1:1".into()));
        register_arc_rpc_namespace(&mut modules, &cfg, crate::rpc::arc::build_arc_rpc_module)
            .unwrap();
        assert!(http_has_method(&modules, "arc_getVersion"));
        assert!(http_has_method(&modules, "arc_getCertificate"));
    }

    #[test]
    fn register_arc_rpc_namespace_wraps_build_error_without_upstream_url() {
        let mut modules = empty_transport_modules();
        let cfg = ArcRpcConfig::new(
            true,
            Some("http://alice:s3cret@malachite.example:31000/rpc".into()),
        );
        let err = register_arc_rpc_namespace(&mut modules, &cfg, |_| {
            Err(eyre::eyre!("client build failed"))
        })
        .expect_err("build failure must abort registration");
        let msg = format!("{err:#}");
        assert!(msg.contains("failed to build `arc` RPC namespace"), "{msg}");
        assert!(
            !["upstream=", "malachite.example", "alice", "s3cret"]
                .iter()
                .any(|s| msg.contains(s)),
            "{msg}"
        );
        assert!(msg.contains("client build failed"), "{msg}");
    }

    #[test]
    fn arc_eth_api_builder_supports_arc_rpc_types() {
        let _ = ArcEthApiBuilder::<ArcRpcTypes>::default();
    }

    #[test]
    fn arc_rpc_config_construction() {
        let disabled = ArcRpcConfig::default();
        assert!(!disabled.enabled);
        assert!(disabled.upstream_url.is_none());

        let enabled = ArcRpcConfig::new(true, Some("http://example".into()));
        assert!(enabled.enabled);
        assert_eq!(enabled.upstream_url.as_deref(), Some("http://example"));
    }

    #[test]
    fn invalid_tx_list_config_default() {
        let cfg = InvalidTxListConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.capacity, 100_000);
    }

    #[test]
    fn invalid_tx_list_config_custom() {
        let cfg = InvalidTxListConfig::new(true, 50_000);
        assert!(cfg.enabled);
        assert_eq!(cfg.capacity, 50_000);
    }

    #[test]
    fn arc_node_construction_with_invalid_tx_list() {
        let rpc_cfg = ArcRpcConfig::default();
        let invalid_tx_list_cfg = InvalidTxListConfig::new(true, 25_000);
        let node = ArcNode::new(
            rpc_cfg,
            invalid_tx_list_cfg,
            AddressesDenylistConfig::new(
                DENYLIST_ADDRESS_LOCALDEV,
                DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
                Vec::new(),
            ),
            None,
            true,
            true,
            false,
            ArcRpcLimits::default(),
            crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL,
            Vec::new(),
            DEFAULT_TX_RELAY_TIMEOUT,
        );

        assert!(!node.rpc_cfg.enabled);
        assert!(node.invalid_tx_list_cfg.enabled);
        assert_eq!(node.invalid_tx_list_cfg.capacity, 25_000);
        assert_eq!(
            node.addresses_denylist_config.contract_address(),
            DENYLIST_ADDRESS_LOCALDEV
        );
    }

    #[test]
    fn arc_node_construction_with_addresses_denylist_config() {
        use alloy_primitives::{address, b256};
        let addresses_cfg = AddressesDenylistConfig::new(
            address!("0x3600000000000000000000000000000000000001"),
            b256!("0x0000000000000000000000000000000000000000000000000000000000000001"),
            Vec::new(),
        );
        let node = ArcNode::new(
            ArcRpcConfig::default(),
            InvalidTxListConfig::default(),
            addresses_cfg.clone(),
            None,
            true,
            true,
            false,
            ArcRpcLimits::default(),
            crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL,
            Vec::new(),
            DEFAULT_TX_RELAY_TIMEOUT,
        );
        assert_eq!(
            node.addresses_denylist_config.contract_address(),
            address!("0x3600000000000000000000000000000000000001")
        );
    }

    #[test]
    fn arc_node_default_has_pending_txs_filter_enabled() {
        let node = ArcNode::with_denylist_config(AddressesDenylistConfig::new(
            DENYLIST_ADDRESS_LOCALDEV,
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        ));
        assert!(
            node.filter_pending_txs,
            "Default ArcNode should have pending txs filter enabled"
        );
    }

    #[test]
    fn arc_node_construction_with_pending_tx_filter_disabled() {
        let node = ArcNode::new(
            ArcRpcConfig::default(),
            InvalidTxListConfig::default(),
            AddressesDenylistConfig::new(
                DENYLIST_ADDRESS_LOCALDEV,
                DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
                Vec::new(),
            ),
            None,
            true,
            false,
            false,
            ArcRpcLimits::default(),
            crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL,
            Vec::new(),
            DEFAULT_TX_RELAY_TIMEOUT,
        );
        assert!(!node.filter_pending_txs);
    }

    #[test]
    fn arc_node_default_wait_for_payload_enabled() {
        let node = ArcNode::with_denylist_config(AddressesDenylistConfig::new(
            DENYLIST_ADDRESS_LOCALDEV,
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        ));
        assert!(
            node.wait_for_payload,
            "Default ArcNode should have wait_for_payload enabled"
        );
    }

    #[test]
    fn arc_node_construction_with_wait_for_payload_disabled() {
        let node = ArcNode::new(
            ArcRpcConfig::default(),
            InvalidTxListConfig::default(),
            AddressesDenylistConfig::new(
                DENYLIST_ADDRESS_LOCALDEV,
                DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
                Vec::new(),
            ),
            None,
            false,
            false,
            false,
            ArcRpcLimits::default(),
            crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL,
            Vec::new(),
            DEFAULT_TX_RELAY_TIMEOUT,
        );
        assert!(!node.wait_for_payload);
    }

    #[test]
    fn arc_node_default_rebroadcast_interval() {
        let node = ArcNode::with_denylist_config(AddressesDenylistConfig::new(
            DENYLIST_ADDRESS_LOCALDEV,
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        ));
        assert_eq!(
            node.rebroadcast_interval,
            crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL
        );
    }

    #[test]
    fn arc_node_construction_with_rebroadcast_disabled() {
        let node = ArcNode::new(
            ArcRpcConfig::default(),
            InvalidTxListConfig::default(),
            AddressesDenylistConfig::new(
                DENYLIST_ADDRESS_LOCALDEV,
                DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
                Vec::new(),
            ),
            None,
            true,
            true,
            false,
            ArcRpcLimits::default(),
            std::time::Duration::ZERO,
            Vec::new(),
            DEFAULT_TX_RELAY_TIMEOUT,
        );
        assert!(node.rebroadcast_interval.is_zero());
    }

    #[test]
    fn arc_network_builder_default_interval() {
        let builder = ArcNetworkBuilder::default();
        assert_eq!(
            builder.rebroadcast_interval,
            crate::rebroadcast::DEFAULT_REBROADCAST_INTERVAL
        );
    }

    #[test]
    fn arc_network_builder_with_zero_disables() {
        let builder =
            ArcNetworkBuilder::default().with_rebroadcast_interval(std::time::Duration::ZERO);
        assert!(builder.rebroadcast_interval.is_zero());
    }
}

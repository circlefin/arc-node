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

//! Engine-API override for `engine_newPayloadV4`.
//!
//! The stock method is replaced *in place* on the engine module Reth produces (same JSON-RPC name,
//! no `arc_` namespace) by composing Reth's engine API rather than forking it. The override
//! accepts an [`ArcPayload`], so a V1 payload keeps its Arc header fields through to validation.
//! A Legacy payload serializes as the bare `ExecutionPayloadV3`, so its params are unchanged.
//!
//! Reusing the stock method name keeps the stock capability list correct.

use std::marker::PhantomData;

use alloy_eips::eip4844::{BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1};
use alloy_eips::eip7685::RequestsOrHash;
use alloy_primitives::{BlockHash, Bytes, B128, B256, U64};
use alloy_rpc_types_engine::{
    BogotaPayloadFields, CancunPayloadFields, ClientCode, ClientVersionV1, ExecutionData,
    ExecutionPayload, ExecutionPayloadBodiesV1, ExecutionPayloadBodiesV2, ExecutionPayloadInputV2,
    ExecutionPayloadSidecar, ExecutionPayloadV1, ExecutionPayloadV3, ExecutionPayloadV4,
    ForkchoiceState, ForkchoiceUpdated, ForkchoiceUpdatedResponseV2, PayloadId, PayloadStatus,
    PayloadStatusV2, PraguePayloadFields,
};
use arc_consensus_types::header::ArcHeaderFieldsV1;
use arc_consensus_types::payload::{ArcExecutionData, ArcPayload};
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_execution_config::chainspec::ArcChainSpec;
use async_trait::async_trait;
use jsonrpsee::core::RpcResult;
use jsonrpsee::proc_macros::rpc;
use jsonrpsee::RpcModule;
use reth_chainspec::EthereumHardforks;
use reth_engine_primitives::EngineTypes;
use reth_node_api::{AddOnsContext, EngineApiValidator, FullNodeComponents};
use reth_node_builder::node::NodeTypes;
use reth_node_builder::rpc::{EngineApiBuilder, PayloadValidatorBuilder};
use reth_payload_builder::PayloadStore;
use reth_payload_primitives::PayloadTypes;
use reth_provider::{BalProvider, BlockReader, HeaderProvider, StateProviderFactory};
use reth_rpc_api::{EngineApiServer, IntoEngineApiRpcModule};
use reth_rpc_engine_api::capabilities::EngineCapabilities;
use reth_rpc_engine_api::{EngineApi as RethEngineApi, EngineApiError};
use reth_transaction_pool::TransactionPool;
use tracing::{debug, trace};

/// Stock new-payload method name, overridden in place to preserve Arc V1 payload fields.
const ENGINE_NEW_PAYLOAD_V4: &str = "engine_newPayloadV4";

/// Builds Arc's engine API: Reth's stock [`EngineApi`][RethEngineApi], wrapped so it speaks Arc's
/// [`ArcExecutionData`] carrier, with `engine_newPayloadV4` overridden in place on the module it
/// produces.
///
/// Reth's `BasicEngineApiBuilder` is pinned to the stock `ExecutionData` carrier, so it cannot build
/// over [`ArcExecutionData`]. This builder constructs the Reth [`EngineApi`][RethEngineApi] directly
/// and wraps it in [`ArcBaseEngineApi`].
#[derive(Debug, Default, Clone)]
pub struct ArcEngineApiBuilder<PVB> {
    /// Builds the payload validator the engine API validates ingested payloads with.
    pub payload_validator_builder: PVB,
}

impl<N, PVB> EngineApiBuilder<N> for ArcEngineApiBuilder<PVB>
where
    N: FullNodeComponents,
    N::Types: NodeTypes<ChainSpec = ArcChainSpec>,
    <N::Types as NodeTypes>::Payload: PayloadTypes<ExecutionData = ArcExecutionData>
        + EngineTypes<PayloadAttributes = ArcPayloadAttributes>,
    PVB: PayloadValidatorBuilder<N>,
    PVB::Validator: EngineApiValidator<<N::Types as NodeTypes>::Payload>,
{
    type EngineApi = ArcEngineApi<
        ArcBaseEngineApi<
            N::Provider,
            <N::Types as NodeTypes>::Payload,
            N::Pool,
            PVB::Validator,
            ArcChainSpec,
        >,
        <N::Types as NodeTypes>::Payload,
    >;

    async fn build_engine_api(self, ctx: &AddOnsContext<'_, N>) -> eyre::Result<Self::EngineApi> {
        let engine_validator = self.payload_validator_builder.build(ctx).await?;
        // Arc is a Reth-based execution client, so it reports the Reth client code with Arc's own
        // name and build metadata. This surfaces only through `engine_getClientVersionV1`, whose
        // `commit` is `GIT_SHORT_HASH`: the first four bytes (8 hex characters) of the commit hash.
        let client = ClientVersionV1 {
            code: ClientCode::RH,
            name: "arc-node".to_string(),
            version: arc_version::VERSION.to_string(),
            commit: arc_version::GIT_SHORT_HASH.to_string(),
        };

        let engine = RethEngineApi::new(
            ctx.node.provider().clone(),
            ctx.config.chain.clone(),
            ctx.beacon_engine_handle.clone(),
            PayloadStore::new(ctx.node.payload_builder_handle().clone()),
            ctx.node.pool().clone(),
            ctx.node.task_executor().clone(),
            client,
            EngineCapabilities::default(),
            engine_validator,
            ctx.config.engine.accept_execution_requests_hash,
            ctx.node.network().clone(),
        );

        Ok(ArcEngineApi {
            engine: ArcBaseEngineApi::new(engine),
            _engine_types: PhantomData,
        })
    }
}

/// Reth's stock [`EngineApi`][RethEngineApi] re-exposed as an [`EngineApiServer`] over Arc's
/// [`ArcExecutionData`] carrier.
///
/// Reth's own `EngineApiServer` impl is pinned to the stock `ExecutionData` carrier, so it does not
/// cover Arc's engine types. This wrapper delegates every method to Reth's public
/// [`EngineApi`][RethEngineApi]. Its `engine_newPayloadV*` params carry no Arc fields, so they build
/// a Legacy [`ArcExecutionData`]. V1 ingress arrives through the `engine_newPayloadV4` override
/// instead, via `ArcNewPayload`.
pub struct ArcBaseEngineApi<Provider, PayloadT: PayloadTypes, Pool, Validator, ChainSpec> {
    inner: RethEngineApi<Provider, PayloadT, Pool, Validator, ChainSpec>,
}

impl<Provider, PayloadT: PayloadTypes, Pool, Validator, ChainSpec>
    ArcBaseEngineApi<Provider, PayloadT, Pool, Validator, ChainSpec>
{
    /// Wraps a Reth [`EngineApi`][RethEngineApi].
    pub const fn new(inner: RethEngineApi<Provider, PayloadT, Pool, Validator, ChainSpec>) -> Self {
        Self { inner }
    }
}

impl<Provider, PayloadT: PayloadTypes, Pool, Validator, ChainSpec> Clone
    for ArcBaseEngineApi<Provider, PayloadT, Pool, Validator, ChainSpec>
{
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

/// Submits a fully-formed [`ArcExecutionData`] (Legacy or V1) straight to the engine.
///
/// The `engine_newPayloadV4` override uses this to pass the Arc header fields that the stock
/// `ExecutionPayloadV3` JSON-RPC param cannot carry.
#[async_trait]
pub(crate) trait ArcNewPayload {
    /// Whether this node accepts `executionRequests` as a bare hash. The `engine_newPayloadV4`
    /// override reads it to apply `ensure_requests_hash_accepted`.
    fn accepts_execution_requests_hash(&self) -> bool;

    /// Submits an [`ArcExecutionData`] to the engine's `newPayloadV4` path and returns its status.
    async fn arc_new_payload_v4(&self, data: ArcExecutionData) -> RpcResult<PayloadStatus>;
}

#[async_trait]
impl<Provider, PayloadT, Pool, Validator, ChainSpec> ArcNewPayload
    for ArcBaseEngineApi<Provider, PayloadT, Pool, Validator, ChainSpec>
where
    Provider: HeaderProvider + BlockReader + StateProviderFactory + BalProvider + 'static,
    PayloadT: EngineTypes<ExecutionData = ArcExecutionData>,
    Pool: TransactionPool + 'static,
    Validator: EngineApiValidator<PayloadT>,
    ChainSpec: EthereumHardforks + Send + Sync + 'static,
{
    fn accepts_execution_requests_hash(&self) -> bool {
        self.inner.accept_execution_requests_hash()
    }

    async fn arc_new_payload_v4(&self, data: ArcExecutionData) -> RpcResult<PayloadStatus> {
        Ok(self.inner.new_payload_v4_metered(data).await?)
    }
}

/// Rejects an `engine_newPayloadV*` call that supplies `executionRequests` as a bare hash on a node
/// not configured to accept one.
///
/// A hash summarizes the requests list without proving what it summarizes, so accepting one is a
/// debugging affordance, not a consensus-safe default. Reth applies this guard inside its own
/// `newPayloadV4`/`V5` handlers. The [`ENGINE_NEW_PAYLOAD_V4`] override replaces only V4, so it
/// re-applies the guard; V5 stays on `ArcBaseEngineApi::new_payload_v5`, which applies it too.
fn ensure_requests_hash_accepted(requests: &RequestsOrHash, accepted: bool) -> RpcResult<()> {
    if requests.is_hash() && !accepted {
        return Err(EngineApiError::UnexpectedRequestsHash.into());
    }
    Ok(())
}

// Each `engine_newPayload` version declares its fork's fields in the sidecar. The engine tree reads
// the sidecar, not the method the call arrived on, so a handler that assembles the wrong shape
// validates the block under the wrong fork's rules while still answering the right method.

/// The carrier for a pre-Cancun `engine_newPayload`: no sidecar fields at all.
fn legacy_carrier(payload: ExecutionPayload) -> ArcExecutionData {
    ArcExecutionData::legacy(ExecutionData {
        payload,
        sidecar: ExecutionPayloadSidecar::none(),
    })
}

/// The carrier for `engine_newPayloadV3`: Cancun fields only.
fn legacy_carrier_with_cancun(
    payload: ExecutionPayload,
    versioned_hashes: Vec<B256>,
    parent_beacon_block_root: B256,
) -> ArcExecutionData {
    ArcExecutionData::legacy(ExecutionData {
        payload,
        sidecar: ExecutionPayloadSidecar::v3(CancunPayloadFields {
            versioned_hashes,
            parent_beacon_block_root,
        }),
    })
}

/// The carrier for `engine_newPayloadV4` and `V5`: Cancun and Prague fields. `arc_fields` is `None`
/// for the stock trait methods and `Some` for the V1-carrying override.
fn carrier_with_prague(
    payload: ExecutionPayload,
    versioned_hashes: Vec<B256>,
    parent_beacon_block_root: B256,
    requests: RequestsOrHash,
    arc_fields: Option<ArcHeaderFieldsV1>,
) -> ArcExecutionData {
    let inner = ExecutionData {
        payload,
        sidecar: ExecutionPayloadSidecar::v4(
            CancunPayloadFields {
                versioned_hashes,
                parent_beacon_block_root,
            },
            PraguePayloadFields { requests },
        ),
    };
    ArcExecutionData::new(inner, arc_fields)
}

// Mirrors Reth's own `EngineApiServer` impl, but converts each stock `ExecutionPayloadV*` param into
// a Legacy `ArcExecutionData` before delegating to the matching public `EngineApi` method. Every
// non-`newPayload` method is a straight delegation.
#[async_trait]
impl<Provider, PayloadT, Pool, Validator, ChainSpec> EngineApiServer<PayloadT>
    for ArcBaseEngineApi<Provider, PayloadT, Pool, Validator, ChainSpec>
where
    Provider: HeaderProvider + BlockReader + StateProviderFactory + BalProvider + 'static,
    PayloadT: EngineTypes<ExecutionData = ArcExecutionData>,
    Pool: TransactionPool + 'static,
    Validator: EngineApiValidator<PayloadT>,
    ChainSpec: EthereumHardforks + Send + Sync + 'static,
{
    async fn new_payload_v1(&self, payload: ExecutionPayloadV1) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV1");
        let data = legacy_carrier(payload.into());
        Ok(self.inner.new_payload_v1_metered(data).await?)
    }

    async fn new_payload_v2(&self, payload: ExecutionPayloadInputV2) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV2");
        let data = legacy_carrier(payload.into_payload());
        Ok(self.inner.new_payload_v2_metered(data).await?)
    }

    async fn new_payload_v3(
        &self,
        payload: ExecutionPayloadV3,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
    ) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV3");
        let data =
            legacy_carrier_with_cancun(payload.into(), versioned_hashes, parent_beacon_block_root);
        Ok(self.inner.new_payload_v3_metered(data).await?)
    }

    async fn new_payload_v4(
        &self,
        payload: ExecutionPayloadV3,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        requests: RequestsOrHash,
    ) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV4");
        ensure_requests_hash_accepted(&requests, self.accepts_execution_requests_hash())?;
        let data = carrier_with_prague(
            payload.into(),
            versioned_hashes,
            parent_beacon_block_root,
            requests,
            None,
        );
        Ok(self.inner.new_payload_v4_metered(data).await?)
    }

    async fn new_payload_v5(
        &self,
        payload: ExecutionPayloadV4,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        requests: RequestsOrHash,
    ) -> RpcResult<PayloadStatus> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV5");
        ensure_requests_hash_accepted(&requests, self.accepts_execution_requests_hash())?;
        let data = carrier_with_prague(
            payload.into(),
            versioned_hashes,
            parent_beacon_block_root,
            requests,
            None,
        );
        Ok(self.inner.new_payload_v5_metered(data).await?)
    }

    async fn new_payload_v6(
        &self,
        payload: ExecutionPayloadV4,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        execution_requests: RequestsOrHash,
        inclusion_list_transactions: Vec<Bytes>,
    ) -> RpcResult<PayloadStatusV2> {
        trace!(target: "rpc::engine", "Serving engine_newPayloadV6");
        ensure_requests_hash_accepted(&execution_requests, self.accepts_execution_requests_hash())?;
        let data = ArcExecutionData::legacy(ExecutionData {
            payload: payload.into(),
            sidecar: ExecutionPayloadSidecar::v6(
                CancunPayloadFields {
                    versioned_hashes,
                    parent_beacon_block_root,
                },
                PraguePayloadFields {
                    requests: execution_requests,
                },
                BogotaPayloadFields {
                    inclusion_list_transactions,
                },
            ),
        });
        Ok(self.inner.new_payload_v6_metered(data).await?)
    }

    async fn fork_choice_updated_v1(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<PayloadT::PayloadAttributes>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV1");
        Ok(self
            .inner
            .fork_choice_updated_v1_metered(fork_choice_state, payload_attributes)
            .await?)
    }

    async fn fork_choice_updated_v2(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<PayloadT::PayloadAttributes>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV2");
        Ok(self
            .inner
            .fork_choice_updated_v2_metered(fork_choice_state, payload_attributes)
            .await?)
    }

    async fn fork_choice_updated_v3(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<PayloadT::PayloadAttributes>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV3");
        Ok(self
            .inner
            .fork_choice_updated_v3_metered(fork_choice_state, payload_attributes)
            .await?)
    }

    async fn fork_choice_updated_v4(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<PayloadT::PayloadAttributes>,
        custody_columns: Option<B128>,
    ) -> RpcResult<ForkchoiceUpdated> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV4");
        Ok(self
            .inner
            .fork_choice_updated_v4_metered(fork_choice_state, payload_attributes, custody_columns)
            .await?)
    }

    async fn fork_choice_updated_v5(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<PayloadT::PayloadAttributes>,
        custody_columns: Option<B128>,
    ) -> RpcResult<ForkchoiceUpdatedResponseV2> {
        trace!(target: "rpc::engine", "Serving engine_forkchoiceUpdatedV5");
        Ok(self
            .inner
            .fork_choice_updated_v5_metered(fork_choice_state, payload_attributes, custody_columns)
            .await?)
    }

    async fn get_payload_v1(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<PayloadT::ExecutionPayloadEnvelopeV1> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV1");
        Ok(self.inner.get_payload_v1_metered(payload_id).await?)
    }

    async fn get_payload_v2(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<PayloadT::ExecutionPayloadEnvelopeV2> {
        debug!(target: "rpc::engine", id = %payload_id, "Serving engine_getPayloadV2");
        Ok(self.inner.get_payload_v2_metered(payload_id).await?)
    }

    async fn get_payload_v3(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<PayloadT::ExecutionPayloadEnvelopeV3> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV3");
        Ok(self.inner.get_payload_v3_metered(payload_id).await?)
    }

    async fn get_payload_v4(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<PayloadT::ExecutionPayloadEnvelopeV4> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV4");
        Ok(self.inner.get_payload_v4_metered(payload_id).await?)
    }

    async fn get_payload_v5(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<PayloadT::ExecutionPayloadEnvelopeV5> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV5");
        Ok(self.inner.get_payload_v5_metered(payload_id).await?)
    }

    async fn get_payload_v6(
        &self,
        payload_id: PayloadId,
    ) -> RpcResult<PayloadT::ExecutionPayloadEnvelopeV6> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadV6");
        Ok(self.inner.get_payload_v6_metered(payload_id).await?)
    }

    async fn get_payload_bodies_by_hash_v1(
        &self,
        block_hashes: Vec<BlockHash>,
    ) -> RpcResult<ExecutionPayloadBodiesV1> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadBodiesByHashV1");
        Ok(self
            .inner
            .get_payload_bodies_by_hash_v1_metered(block_hashes)
            .await?)
    }

    async fn get_payload_bodies_by_hash_v2(
        &self,
        block_hashes: Vec<BlockHash>,
    ) -> RpcResult<ExecutionPayloadBodiesV2> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadBodiesByHashV2");
        Ok(self
            .inner
            .get_payload_bodies_by_hash_v2_metered(block_hashes)
            .await?)
    }

    async fn get_payload_bodies_by_range_v1(
        &self,
        start: U64,
        count: U64,
    ) -> RpcResult<ExecutionPayloadBodiesV1> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadBodiesByRangeV1");
        Ok(self
            .inner
            .get_payload_bodies_by_range_v1_metered(start.to(), count.to())
            .await?)
    }

    async fn get_payload_bodies_by_range_v2(
        &self,
        start: U64,
        count: U64,
    ) -> RpcResult<ExecutionPayloadBodiesV2> {
        trace!(target: "rpc::engine", "Serving engine_getPayloadBodiesByRangeV2");
        Ok(self
            .inner
            .get_payload_bodies_by_range_v2_metered(start.to(), count.to())
            .await?)
    }

    async fn get_inclusion_list_v1(&self) -> RpcResult<Vec<Bytes>> {
        trace!(target: "rpc::engine", "Serving engine_getInclusionListV1");
        Ok(self.inner.get_inclusion_list_v1_metered()?)
    }

    async fn get_client_version_v1(
        &self,
        client: ClientVersionV1,
    ) -> RpcResult<Vec<ClientVersionV1>> {
        trace!(target: "rpc::engine", "Serving engine_getClientVersionV1");
        Ok(self.inner.get_client_version_v1(client)?)
    }

    async fn exchange_capabilities(&self, capabilities: Vec<String>) -> RpcResult<Vec<String>> {
        trace!(target: "rpc::engine", "Serving engine_exchangeCapabilities");
        let el_caps = self.inner.capabilities();
        el_caps.log_capability_mismatches(&capabilities);
        Ok(el_caps.list())
    }

    async fn get_blobs_v1(
        &self,
        versioned_hashes: Vec<B256>,
    ) -> RpcResult<Vec<Option<BlobAndProofV1>>> {
        trace!(target: "rpc::engine", "Serving engine_getBlobsV1");
        Ok(self.inner.get_blobs_v1_metered(versioned_hashes)?)
    }

    async fn get_blobs_v2(
        &self,
        versioned_hashes: Vec<B256>,
    ) -> RpcResult<Option<Vec<BlobAndProofV2>>> {
        trace!(target: "rpc::engine", "Serving engine_getBlobsV2");
        Ok(self.inner.get_blobs_v2_metered(versioned_hashes)?)
    }

    async fn get_blobs_v3(
        &self,
        versioned_hashes: Vec<B256>,
    ) -> RpcResult<Option<Vec<Option<BlobAndProofV2>>>> {
        trace!(target: "rpc::engine", "Serving engine_getBlobsV3");
        Ok(self.inner.get_blobs_v3_metered(versioned_hashes)?)
    }

    async fn get_blobs_v4(
        &self,
        versioned_hashes: Vec<B256>,
        indices_bitarray: B128,
    ) -> RpcResult<Option<Vec<Option<BlobCellsAndProofsV1>>>> {
        trace!(target: "rpc::engine", "Serving engine_getBlobsV4");
        Ok(self
            .inner
            .get_blobs_v4_metered(versioned_hashes, indices_bitarray)?)
    }

    async fn has_blobs(&self, versioned_hashes: Vec<B256>) -> RpcResult<Vec<bool>> {
        trace!(target: "rpc::engine", "Serving engine_hasBlobs");
        Ok(self.inner.has_blobs_metered(versioned_hashes)?)
    }
}

/// The stock engine API with `engine_newPayloadV4` overridden.
///
/// `E` is the inner (stock) engine API; `EngineT` ties the JSON-RPC payload-attributes type so the
/// stock methods' params decode correctly.
#[derive(Debug, Clone)]
pub struct ArcEngineApi<E, EngineT> {
    engine: E,
    _engine_types: PhantomData<EngineT>,
}

impl<E, EngineT> IntoEngineApiRpcModule for ArcEngineApi<E, EngineT>
where
    EngineT: EngineTypes<PayloadAttributes = ArcPayloadAttributes>,
    E: EngineApiServer<EngineT> + ArcNewPayload + Clone,
{
    fn into_rpc_module(self) -> RpcModule<()> {
        // Start from the stock engine methods, then swap in the override over the same engine.
        let mut module = self.engine.clone().into_rpc();

        module
            .remove_method(ENGINE_NEW_PAYLOAD_V4)
            .expect("stock engine_newPayloadV4 must exist to override");
        module
            .merge(ArcNewPayloadV4ApiServer::into_rpc(self))
            .expect("engine_newPayloadV4 re-registration must succeed");

        // Dropping the context type is safe: each registered method holds its own `Arc` to the engine.
        module.remove_context()
    }
}

/// The [`ENGINE_NEW_PAYLOAD_V4`] override: the stock signature with an [`ArcPayload`] in place of
/// the `ExecutionPayloadV3`.
///
/// A [`Legacy`][ArcPayload::Legacy] payload serializes as the bare `ExecutionPayloadV3` object, so
/// the params a consensus layer sends are unchanged. A [`V1`][ArcPayload::V1] payload carries its
/// [`fields`][ArcPayload::fields] through to the validator.
#[rpc(server, namespace = "engine")]
#[async_trait]
pub trait ArcNewPayloadV4Api {
    #[method(name = "newPayloadV4")]
    async fn new_payload_v4(
        &self,
        payload: ArcPayload,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        execution_requests: RequestsOrHash,
    ) -> RpcResult<PayloadStatus>;
}

#[async_trait]
impl<E, EngineT> ArcNewPayloadV4ApiServer for ArcEngineApi<E, EngineT>
where
    EngineT: Send + Sync + 'static,
    E: ArcNewPayload + Send + Sync + 'static,
{
    async fn new_payload_v4(
        &self,
        payload: ArcPayload,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        execution_requests: RequestsOrHash,
    ) -> RpcResult<PayloadStatus> {
        // Submits via `arc_new_payload_v4`, not the base method, so the base trace never fires here.
        trace!(target: "rpc::engine", "Serving engine_newPayloadV4");
        ensure_requests_hash_accepted(
            &execution_requests,
            self.engine.accepts_execution_requests_hash(),
        )?;

        // Rebuild the stock carrier from the inner payload and the sidecar the CL sent, keeping the
        // Arc fields so a V1 payload retains them. The validator re-derives and checks the
        // self-reported hash.
        let (inner_payload, arc_fields) = payload.into_parts();
        let arc_data = carrier_with_prague(
            ExecutionPayload::V3(inner_payload),
            versioned_hashes,
            parent_beacon_block_root,
            execution_requests,
            arc_fields,
        );

        self.engine.arc_new_payload_v4(arc_data).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, Bloom, Bytes, U256};
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2};
    use arc_consensus_types::header::EncryptedApsStateRoot;
    use arc_consensus_types::payload::ArcPayloadV1;
    use claims::{assert_err, assert_ok};
    use jsonrpsee::types::{ErrorCode, ErrorObjectOwned};
    use std::sync::Arc;

    fn test_execution_payload(block_height: u64) -> ExecutionPayloadV3 {
        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::ZERO,
                    fee_recipient: Address::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: block_height,
                    gas_limit: 30_000_000,
                    gas_used: 0,
                    timestamp: 0,
                    extra_data: Bytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::ZERO,
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        }
    }

    /// Arc fields whose members are distinct and nonzero, so preservation tests fail if any one is
    /// dropped.
    fn test_arc_fields(block_height: u64) -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: block_height,
            fork_id: 7,
            timestamp_nanos: 1_700_000_000_123_456_789,
            proposer: Address::repeat_byte(0x3c).into(),
            encrypted_aps_state_root: EncryptedApsStateRoot::repeat_byte(0x5a),
            next_block_validator_set_hash: B256::repeat_byte(0xab),
        }
    }

    /// A pre-fork consensus layer sends a bare `ExecutionPayloadV3`, so a Legacy payload must
    /// serialize to exactly that, with no version key or Arc fields added.
    #[test]
    fn legacy_payload_serializes_to_bare_execution_payload_v3() {
        let inner = test_execution_payload(1);

        assert_eq!(
            assert_ok!(serde_json::to_vec(&ArcPayload::Legacy(inner.clone()))),
            assert_ok!(serde_json::to_vec(&inner)),
        );
    }

    // These pin the requests-hash decision. That the registered handler still calls it is proved by
    // `a_requests_hash_is_rejected_by_the_served_new_payload_v4` in
    // `crates/execution-e2e/tests/e2e/new_payload_params.rs`.

    #[test]
    fn a_requests_list_is_accepted_whatever_the_node_configured() {
        let requests = RequestsOrHash::Requests(Default::default());

        assert_ok!(ensure_requests_hash_accepted(&requests, false));
        assert_ok!(ensure_requests_hash_accepted(&requests, true));
    }

    #[test]
    fn a_requests_hash_is_rejected_unless_the_node_opted_in() {
        let requests = RequestsOrHash::Hash(B256::ZERO);

        let error = assert_err!(ensure_requests_hash_accepted(&requests, false));
        let reth_error = ErrorObjectOwned::from(EngineApiError::UnexpectedRequestsHash);
        assert_eq!(
            (error.code(), error.message()),
            (reth_error.code(), reth_error.message()),
            "a rejected requests hash must surface reth's own error, so a consensus layer reads \
             the same verdict from Arc as from stock reth"
        );

        assert_ok!(ensure_requests_hash_accepted(&requests, true));
    }

    #[test]
    fn the_pre_cancun_carrier_declares_no_sidecar_fields() {
        let carrier = legacy_carrier(ExecutionPayload::V3(test_execution_payload(1)));

        assert!(carrier.arc_fields().is_none());
        assert!(carrier.inner().sidecar.cancun().is_none());
        assert!(carrier.inner().sidecar.prague().is_none());
    }

    #[test]
    fn the_cancun_carrier_declares_cancun_fields_only() {
        let root = B256::repeat_byte(0x11);
        let hashes = vec![B256::repeat_byte(0x22)];

        let carrier = legacy_carrier_with_cancun(
            ExecutionPayload::V3(test_execution_payload(1)),
            hashes.clone(),
            root,
        );

        assert!(carrier.arc_fields().is_none());
        assert_eq!(
            carrier.inner().sidecar.parent_beacon_block_root(),
            Some(root)
        );
        assert_eq!(
            carrier.inner().sidecar.versioned_hashes(),
            Some(hashes).as_ref()
        );
        assert!(carrier.inner().sidecar.prague().is_none());
    }

    #[test]
    fn the_prague_carrier_declares_both_cancun_and_prague_fields() {
        let root = B256::repeat_byte(0x11);

        let carrier = carrier_with_prague(
            ExecutionPayload::V3(test_execution_payload(1)),
            vec![],
            root,
            requests(),
            None,
        );

        assert!(carrier.arc_fields().is_none());
        assert_eq!(
            carrier.inner().sidecar.parent_beacon_block_root(),
            Some(root)
        );
        assert!(carrier.inner().sidecar.prague().is_some());
    }

    #[test]
    fn the_new_payload_v4_carrier_preserves_arc_v1_fields() {
        let fields = test_arc_fields(1);
        let payload = ArcPayload::V1(ArcPayloadV1::new(test_execution_payload(1), fields));
        let (inner_payload, arc_fields) = payload.into_parts();

        let carrier = carrier_with_prague(
            ExecutionPayload::V3(inner_payload),
            vec![],
            B256::ZERO,
            requests(),
            arc_fields,
        );

        assert_eq!(carrier.arc_fields(), Some(fields));
    }

    // The harness drops the engine receiver, so a call that reaches the inner engine fails while one
    // served from the provider or a local field succeeds.

    use arc_primitives::ArcPrimitives;
    use reth_provider::test_utils::MockEthProvider;
    use reth_rpc_engine_api::{UNKNOWN_PAYLOAD_CODE, UNSUPPORTED_FORK_CODE};

    type HarnessEngine = ArcBaseEngineApi<
        Arc<MockEthProvider<ArcPrimitives>>,
        arc_execution_payload::engine::ArcEngineTypes,
        reth_transaction_pool::noop::NoopTransactionPool,
        crate::engine::ArcEngineValidator,
        reth_chainspec::ChainSpec,
    >;

    /// An `ArcBaseEngineApi` over a real inner reth engine wired to noop components, every fork
    /// active at genesis.
    ///
    /// Genesis activation, not scheduled timestamps: reth gates some handlers on wall-clock time,
    /// which would tie the test's verdicts to the date it runs.
    fn harness_engine() -> HarnessEngine {
        harness_engine_with(
            reth_chainspec::ChainSpecBuilder::mainnet()
                .amsterdam_activated()
                .build(),
        )
    }

    /// Like [`harness_engine`], but over `chain_spec`, so a test can place a payload version inside
    /// its valid fork window. Reth gates each `engine_newPayloadVN` to a fork range, so no single
    /// spec makes every version reach the engine.
    fn harness_engine_with(chain_spec: reth_chainspec::ChainSpec) -> HarnessEngine {
        let chain_spec = Arc::new(chain_spec);
        let provider = Arc::new(MockEthProvider::<ArcPrimitives>::new());
        let (to_engine, engine_rx) = tokio::sync::mpsc::unbounded_channel();
        // Dropped so a delegated engine send fails fast instead of awaiting a response.
        drop(engine_rx);

        let inner = RethEngineApi::new(
            provider,
            chain_spec.clone(),
            reth_engine_primitives::ConsensusEngineHandle::new(to_engine),
            PayloadStore::new(reth_payload_builder::PayloadBuilderHandle::<
                arc_execution_payload::engine::ArcEngineTypes,
            >::noop()),
            reth_transaction_pool::noop::NoopTransactionPool::default(),
            reth_tasks::Runtime::test(),
            ClientVersionV1 {
                code: ClientCode::RH,
                name: "arc-node".to_string(),
                version: "test".to_string(),
                commit: "test".to_string(),
            },
            EngineCapabilities::default(),
            crate::engine::ArcEngineValidator::new(chain_spec),
            false,
            reth_network_api::noop::NoopNetwork::default(),
        );
        ArcBaseEngineApi::new(inner)
    }

    fn v1_payload() -> ExecutionPayloadV1 {
        test_execution_payload(1).payload_inner.payload_inner
    }

    fn v4_payload() -> ExecutionPayloadV4 {
        ExecutionPayloadV4 {
            payload_inner: test_execution_payload(1),
            block_access_list: Bytes::new(),
            slot_number: 1,
        }
    }

    fn requests() -> RequestsOrHash {
        RequestsOrHash::Requests(Default::default())
    }

    #[track_caller]
    fn assert_reached_payload_store<T: std::fmt::Debug>(result: RpcResult<T>) {
        let err = assert_err!(result);
        assert_eq!(
            err.code(),
            UNKNOWN_PAYLOAD_CODE,
            "expected the noop payload store's verdict, got {err:?}"
        );
    }

    /// Asserts the call reached the inner engine and failed on the dropped channel, not on a
    /// pre-engine rejection. Reth maps a closed engine channel to `INTERNAL_ERROR_CODE`; a version
    /// rejection such as `UnsupportedFork` carries a different code.
    #[track_caller]
    fn assert_reached_engine<T: std::fmt::Debug>(result: RpcResult<T>) {
        let err = assert_err!(result);
        assert_eq!(
            err.code(),
            ErrorCode::InternalError.code(),
            "expected the dropped engine channel's verdict, not a pre-engine rejection, got {err:?}"
        );
    }

    #[tokio::test]
    async fn no_payload_or_forkchoice_call_is_answered_without_the_inner_engine() {
        let api = harness_engine();
        assert!(!api.accepts_execution_requests_hash());

        // V1, V3, V5, and every forkchoice call sit in the all-forks (Amsterdam) window, so they
        // clear reth's version gate and fail only on the dropped engine channel. V5 needs Amsterdam
        // specifically: reth requires the block access list present from Amsterdam on, and
        // `v4_payload()` carries one.
        assert_reached_engine(api.new_payload_v1(v1_payload()).await);
        assert_reached_engine(
            api.new_payload_v3(test_execution_payload(1), vec![], B256::ZERO)
                .await,
        );
        assert_reached_engine(
            api.new_payload_v5(v4_payload(), vec![], B256::ZERO, requests())
                .await,
        );

        let state = ForkchoiceState::default();
        assert_reached_engine(api.fork_choice_updated_v1(state, None).await);
        assert_reached_engine(api.fork_choice_updated_v2(state, None).await);
        assert_reached_engine(api.fork_choice_updated_v3(state, None).await);
        assert_reached_engine(api.fork_choice_updated_v4(state, None, None).await);
        assert_reached_engine(api.fork_choice_updated_v5(state, None, None).await);
        // V6 needs Bogota, which no Arc network schedules, so reth's version gate answers it.
        let v6 = api
            .new_payload_v6(v4_payload(), vec![], B256::ZERO, requests(), vec![])
            .await;
        assert_eq!(
            v6.expect_err("V6 has no Bogota spec to reach the engine")
                .code(),
            UNSUPPORTED_FORK_CODE,
        );

        // reth rejects (V4, Payload) with UnsupportedFork once Amsterdam is active, so the two V4
        // delegations this override adds reach the engine only on an Osaka (pre-Amsterdam) spec.
        let osaka = harness_engine_with(
            reth_chainspec::ChainSpecBuilder::mainnet()
                .osaka_activated()
                .build(),
        );
        let carrier = carrier_with_prague(
            ExecutionPayload::V3(test_execution_payload(1)),
            vec![],
            B256::ZERO,
            requests(),
            None,
        );
        assert_reached_engine(osaka.arc_new_payload_v4(carrier).await);
        assert_reached_engine(
            osaka
                .new_payload_v4(test_execution_payload(1), vec![], B256::ZERO, requests())
                .await,
        );

        // newPayloadV2 is valid only pre-Cancun and requires withdrawals once Shanghai is active, so
        // it reaches the engine only on a Shanghai spec with withdrawals present.
        let shanghai = harness_engine_with(
            reth_chainspec::ChainSpecBuilder::mainnet()
                .shanghai_activated()
                .build(),
        );
        assert_reached_engine(
            shanghai
                .new_payload_v2(ExecutionPayloadInputV2 {
                    execution_payload: v1_payload(),
                    withdrawals: Some(vec![]),
                })
                .await,
        );

        // The payload store is a noop builder, so a delegated lookup finds no such id.
        let id = PayloadId::new([0u8; 8]);
        assert_reached_payload_store(api.get_payload_v1(id).await);
        assert_reached_payload_store(api.get_payload_v2(id).await);
        assert_reached_payload_store(api.get_payload_v3(id).await);
        assert_reached_payload_store(api.get_payload_v4(id).await);
        assert_reached_payload_store(api.get_payload_v5(id).await);
        assert_reached_payload_store(api.get_payload_v6(id).await);
    }

    /// V3-shaped attributes at genesis, so a Cancun-activated harness accepts the version-specific
    /// fields and the call reaches the engine.
    fn stock_v3_attributes() -> alloy_rpc_types_engine::PayloadAttributes {
        alloy_rpc_types_engine::PayloadAttributes {
            timestamp: 0,
            prev_randao: B256::ZERO,
            suggested_fee_recipient: Address::ZERO,
            withdrawals: Some(vec![]),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: None,
            target_gas_limit: None,
        }
    }

    /// Calls the served `engine_forkchoiceUpdatedV3` with `attributes` as the raw second param.
    async fn call_forkchoice_updated_v3(
        attributes: serde_json::Value,
    ) -> RpcResult<ForkchoiceUpdated> {
        let module = ArcEngineApi::<_, arc_execution_payload::engine::ArcEngineTypes> {
            engine: harness_engine_with(
                reth_chainspec::ChainSpecBuilder::mainnet()
                    .cancun_activated()
                    .build(),
            ),
            _engine_types: PhantomData,
        }
        .into_rpc_module();

        module
            .call::<_, ForkchoiceUpdated>(
                "engine_forkchoiceUpdatedV3",
                (ForkchoiceState::default(), attributes),
            )
            .await
            .map_err(|error| match error {
                jsonrpsee::core::server::MethodsError::JsonRpc(error) => error,
                other => panic!("expected a JSON-RPC error, got {other:?}"),
            })
    }

    #[tokio::test]
    async fn forkchoice_updated_v3_with_a_proposer_reaches_reth() {
        let attributes = assert_ok!(serde_json::to_value(
            ArcPayloadAttributes::with_placeholder_proposer(stock_v3_attributes())
        ));

        assert_reached_engine(call_forkchoice_updated_v3(attributes).await);
    }

    /// Stock attributes carry no `proposer`, so this is an older consensus layer's body. It must fail
    /// to decode with `InvalidParams` before it reaches reth.
    #[tokio::test]
    async fn forkchoice_updated_v3_without_a_proposer_is_rejected_before_the_engine() {
        let attributes = assert_ok!(serde_json::to_value(stock_v3_attributes()));

        let err = assert_err!(call_forkchoice_updated_v3(attributes).await);
        assert_eq!(
            err.code(),
            ErrorCode::InvalidParams.code(),
            "attributes without the required proposer must be rejected before the engine, got {err:?}",
        );
    }

    /// Calls the served `engine_newPayloadV4` with `params` as a named-params object, on an Osaka
    /// spec so the V4 call clears reth's version gate.
    async fn call_new_payload_v4(
        params: serde_json::Map<String, serde_json::Value>,
    ) -> RpcResult<PayloadStatus> {
        let module = ArcEngineApi::<_, arc_execution_payload::engine::ArcEngineTypes> {
            engine: harness_engine_with(
                reth_chainspec::ChainSpecBuilder::mainnet()
                    .osaka_activated()
                    .build(),
            ),
            _engine_types: PhantomData,
        }
        .into_rpc_module();

        module
            .call::<_, PayloadStatus>("engine_newPayloadV4", params)
            .await
            .map_err(|error| match error {
                jsonrpsee::core::server::MethodsError::JsonRpc(error) => error,
                other => panic!("expected a JSON-RPC error, got {other:?}"),
            })
    }

    #[tokio::test]
    async fn named_new_payload_v4_params_decode_in_either_case() {
        for (hashes_key, root_key, requests_key) in [
            (
                "versionedHashes",
                "parentBeaconBlockRoot",
                "executionRequests",
            ),
            (
                "versioned_hashes",
                "parent_beacon_block_root",
                "execution_requests",
            ),
        ] {
            let params = serde_json::Map::from_iter([
                (
                    "payload".to_owned(),
                    assert_ok!(serde_json::to_value(ArcPayload::Legacy(
                        test_execution_payload(1)
                    ))),
                ),
                (hashes_key.to_owned(), serde_json::json!([])),
                (
                    root_key.to_owned(),
                    assert_ok!(serde_json::to_value(B256::ZERO)),
                ),
                (
                    requests_key.to_owned(),
                    assert_ok!(serde_json::to_value(requests())),
                ),
            ]);

            assert_reached_engine(call_new_payload_v4(params).await);
        }
    }

    #[tokio::test]
    async fn provider_delegations_are_served_without_the_engine() {
        let api = harness_engine();

        assert_ok!(api.get_payload_bodies_by_hash_v1(vec![]).await);
        assert_ok!(api.get_payload_bodies_by_hash_v2(vec![]).await);
        assert_ok!(
            api.get_payload_bodies_by_range_v1(U64::from(1), U64::from(1))
                .await
        );
        assert_ok!(
            api.get_payload_bodies_by_range_v2(U64::from(1), U64::from(1))
                .await
        );

        let capabilities = assert_ok!(api.exchange_capabilities(vec![]).await);
        assert!(
            !capabilities.is_empty(),
            "the stock capability list is non-empty"
        );
    }

    /// `v1` is retired by Osaka and answers `UnsupportedFork` on the all-forks harness. `v2` through
    /// `v4` are in force and are served from the pool.
    #[tokio::test]
    async fn blob_delegations_carry_reths_fork_gate() {
        let api = harness_engine();

        let retired = assert_err!(api.get_blobs_v1(vec![]).await);
        assert_eq!(retired.code(), UNSUPPORTED_FORK_CODE);

        assert_ok!(api.get_blobs_v2(vec![]).await);
        assert_ok!(api.get_blobs_v3(vec![]).await);
        assert_ok!(api.get_blobs_v4(vec![], B128::ZERO).await);
    }

    #[tokio::test]
    async fn get_client_version_reports_this_node_not_the_caller() {
        let api = harness_engine();

        let reported = assert_ok!(
            api.get_client_version_v1(ClientVersionV1 {
                code: ClientCode::LH,
                name: "consensus-client".to_string(),
                version: "9.9.9".to_string(),
                commit: "abcdef12".to_string(),
            })
            .await
        );

        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].name, "arc-node");
        assert_eq!(reported[0].code, ClientCode::RH);
    }
}

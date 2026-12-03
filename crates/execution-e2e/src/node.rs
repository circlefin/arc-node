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

//! Thin execution e2e node API.

use crate::balance_changes::{BalanceSource, SkipFilter};
use crate::ArcSetup;
use alloy_eips::eip7685::{Requests, RequestsOrHash};
use alloy_network::eip2718::Encodable2718;
use alloy_primitives::{address, Address, Bytes, TxHash, B256, U256};
use alloy_rpc_types_engine::{
    CancunPayloadFields, ExecutionData, ExecutionPayload, ExecutionPayloadSidecar,
    ExecutionPayloadV3, ForkchoiceState, ForkchoiceUpdated, PayloadAttributes, PayloadId,
    PayloadStatus, PayloadStatusEnum, PraguePayloadFields,
};
use alloy_rpc_types_eth::{BlockId, BlockNumberOrTag, TransactionReceipt, TransactionRequest};
use alloy_rpc_types_trace::geth::{GethDebugTracingOptions, GethTrace, TraceResult};
use alloy_rpc_types_trace::parity::LocalizedTransactionTrace;
use alloy_serde::JsonStorageKey;
use alloy_signer_local::PrivateKeySigner;
use arc_consensus_types::header::{ArcHeader, ArcHeaderVersion};
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_consensus_types::rpc_header::{ArcRpcBlock, ArcRpcHeader};
use arc_evm_node::{
    node::ArcNode,
    rpc_types::{ArcRpcReceipt, ArcRpcTransaction},
};
use arc_execution_payload::engine::{ArcEnvelopeV4, ArcEnvelopeV5};
use arc_execution_payload::ArcEngineTypes;
use eyre::WrapErr;
use jsonrpsee::core::client::ClientT;
use jsonrpsee::core::traits::ToRpcParams;
use jsonrpsee::core::ClientError;
use jsonrpsee::rpc_params;
use reth_e2e_test_utils::transaction::TransactionTestContext;
use reth_e2e_test_utils::wallet::Wallet;
use reth_e2e_test_utils::NodeHelperType;
use reth_ethereum_primitives::TransactionSigned;
use reth_node_builder::NodeTypesWithDBAdapter;
use reth_primitives_traits::SealedHeader;
use reth_provider::providers::BlockchainProvider;
use reth_provider::HeaderProvider;
use reth_rpc_api::{clients::EngineApiClient, DebugApiClient, EthApiClient, TraceApiClient};

/// JSON-RPC error code for "Unsupported Fork" per the Engine API spec.
const UNSUPPORTED_FORK_CODE: i32 = -38005;

/// Default non-zero fee recipient used by e2e block production.
pub const DEFAULT_FEE_RECIPIENT: Address = address!("0x65E0a200006D4FF91bD59F9694220dafc49dbBC1");

type ArcNodeTestContext = NodeHelperType<
    ArcNode,
    BlockchainProvider<NodeTypesWithDBAdapter<ArcNode, reth_e2e_test_utils::TmpDB>>,
>;

/// Live Arc execution test node.
pub struct ArcTestNode {
    /// In-process Reth node test context.
    pub node: ArcNodeTestContext,
    /// Deterministic localdev wallet set.
    wallet: Wallet,
    /// Checked against every payload [`get_arc_payload`][Self::get_arc_payload] returns.
    forced_header_version: Option<ArcHeaderVersion>,
    /// Registered through [`skip_balance_sources`][Self::skip_balance_sources].
    balance_skips: Vec<SkipFilter>,
}

/// `EthApiClient`/`DebugApiClient` with Arc's concrete RPC types fixed, so read helpers
/// can call the client directly without repeating the turbofish generics at every site.
trait ArcEthRpc:
    EthApiClient<
        TransactionRequest,
        ArcRpcTransaction,
        ArcRpcBlock<ArcRpcTransaction>,
        TransactionReceipt<ArcRpcReceipt>,
        ArcRpcHeader,
        Bytes,
    > + DebugApiClient<TransactionRequest>
    + TraceApiClient<TransactionRequest>
    + ClientT
{
}

impl<T> ArcEthRpc for T where
    T: EthApiClient<
            TransactionRequest,
            ArcRpcTransaction,
            ArcRpcBlock<ArcRpcTransaction>,
            TransactionReceipt<ArcRpcReceipt>,
            ArcRpcHeader,
            Bytes,
        > + DebugApiClient<TransactionRequest>
        + TraceApiClient<TransactionRequest>
        + ClientT
{
}

impl ArcTestNode {
    /// Starts a new single-node test environment from setup.
    pub async fn start(setup: ArcSetup) -> eyre::Result<Self> {
        let forced_header_version = setup.forced_header_version();
        let (node, wallet) = setup.launch().await?;
        Ok(Self {
            node,
            wallet,
            forced_header_version,
            balance_skips: Vec::new(),
        })
    }

    /// Returns a generated localdev signer.
    pub fn wallet_signer(&self, wallet_index: usize) -> eyre::Result<PrivateKeySigner> {
        let wallets = self.wallet.wallet_gen();
        let signer = wallets.get(wallet_index).ok_or_else(|| {
            eyre::eyre!(
                "wallet index {} not available (only {} wallets)",
                wallet_index,
                wallets.len()
            )
        })?;

        Ok(signer.clone())
    }

    /// Prepares a transaction request with Arc e2e defaults.
    pub async fn prepare_tx(
        &self,
        signer: &PrivateKeySigner,
        mut request: TransactionRequest,
    ) -> eyre::Result<TransactionRequest> {
        if request.nonce.is_none() {
            request.nonce = Some(
                self.nonce(
                    signer.address(),
                    Some(BlockId::Number(BlockNumberOrTag::Pending)),
                )
                .await?,
            );
        }
        request.chain_id.get_or_insert(self.wallet.chain_id);
        request.gas.get_or_insert(21_000);

        if request.gas_price.is_none() {
            request.max_fee_per_gas.get_or_insert(1_000_000_000_000u128);
            request
                .max_priority_fee_per_gas
                .get_or_insert(1_000_000_000u128);
        }

        Ok(request)
    }

    /// Prepares and signs a transaction request with the provided signer.
    pub async fn sign_tx(
        &self,
        signer: PrivateKeySigner,
        request: TransactionRequest,
    ) -> eyre::Result<TransactionSigned> {
        let request = self.prepare_tx(&signer, request).await?;
        Ok(TransactionTestContext::sign_tx(signer, request)
            .await
            .into())
    }

    /// Signs a transaction request with the provided signer and submits it through JSON-RPC.
    pub async fn send_tx(
        &self,
        signer: PrivateKeySigner,
        request: TransactionRequest,
    ) -> eyre::Result<TxHash> {
        let tx_signed = self.sign_tx(signer, request).await?;
        self.send_signed_tx(tx_signed).await
    }

    /// Sends an already signed transaction through `eth_sendRawTransaction`.
    pub async fn send_signed_tx(&self, tx_signed: TransactionSigned) -> eyre::Result<TxHash> {
        self.send_raw_tx(tx_signed.encoded_2718().into()).await
    }

    /// Sends raw EIP-2718 transaction bytes through `eth_sendRawTransaction`.
    pub async fn send_raw_tx(&self, encoded: Bytes) -> eyre::Result<TxHash> {
        Ok(self.rpc_client()?.send_raw_transaction(encoded).await?)
    }

    /// Starts a payload build on the current canonical head and returns its ID.
    async fn start_payload_build(&self) -> eyre::Result<PayloadId> {
        let parent = self.get_block(BlockNumberOrTag::Latest).await?;
        let payload_attributes = default_payload_attributes(&parent.header);
        let fcu_result = self
            .fork_choice_updated(
                forkchoice_state(parent.header.hash),
                Some(ArcPayloadAttributes::with_placeholder_proposer(
                    payload_attributes,
                )),
            )
            .await?;
        assert_valid(
            &fcu_result.payload_status.status,
            "forkChoiceUpdated while building payload",
        )?;
        fcu_result
            .payload_id
            .ok_or_else(|| eyre::eyre!("forkChoiceUpdated did not return a payload ID"))
    }

    /// Builds and returns the next payload from the current canonical head.
    pub async fn build_payload(&self) -> eyre::Result<ExecutionData> {
        let payload_id = self.start_payload_build().await?;
        self.get_payload(payload_id).await
    }

    /// Produces one block from the current canonical head, finalizes it, and checks its balance
    /// changes with [`assert_balance_changes`][Self::assert_balance_changes].
    /// Mutable access serializes block production because each call advances the canonical head.
    pub async fn produce_block(&mut self) -> eyre::Result<()> {
        let payload_id = self.start_payload_build().await?;
        // Round-trip through the Arc payload so a forced-V1 producer keeps its header variant; a
        // stock `ExecutionData` would strip it and the validator would re-derive a Legacy hash.
        let payload = self.get_arc_payload(payload_id).await?;
        let block_hash = payload.block_hash();
        let status = self.new_payload_arc(&payload).await?;
        assert_valid(&status, "newPayload while producing block")?;

        let fcu_result = self
            .fork_choice_updated(forkchoice_state(block_hash), None)
            .await?;
        assert_valid(
            &fcu_result.payload_status.status,
            "forkChoiceUpdated while finalizing block",
        )?;

        self.assert_balance_changes(block_hash).await
    }

    /// Produces `count` blocks.
    pub async fn produce_blocks(&mut self, count: u64) -> eyre::Result<()> {
        for _ in 0..count {
            self.produce_block().await?;
        }
        Ok(())
    }

    pub async fn fork_choice_updated(
        &self,
        fork_choice_state: ForkchoiceState,
        payload_attributes: Option<ArcPayloadAttributes>,
    ) -> eyre::Result<ForkchoiceUpdated> {
        let engine_client = self.node.inner.auth_server_handle().http_client();
        Ok(EngineApiClient::<ArcEngineTypes>::fork_choice_updated_v3(
            &engine_client,
            fork_choice_state,
            payload_attributes,
        )
        .await?)
    }

    /// Calls `engine_getPayload` and returns the raw payload plus request sidecar.
    pub async fn get_payload(&self, payload_id: PayloadId) -> eyre::Result<ExecutionData> {
        let engine_client = self.node.inner.auth_server_handle().http_client();
        match EngineApiClient::<ArcEngineTypes>::get_payload_v5(&engine_client, payload_id).await {
            Ok(envelope) => Ok(execution_data_from_v5(envelope)),
            Err(err) => {
                if !matches!(
                    &err,
                    jsonrpsee::core::client::Error::Call(obj)
                        if obj.code() == UNSUPPORTED_FORK_CODE
                ) {
                    return Err(eyre::eyre!("getPayloadV5 failed: {err}"));
                }
                let envelope =
                    EngineApiClient::<ArcEngineTypes>::get_payload_v4(&engine_client, payload_id)
                        .await?;
                Ok(execution_data_from_v4(envelope))
            }
        }
    }

    /// Calls `engine_getPayload` and returns the payload in Arc's own shape, keeping the header
    /// variant and any Arc commitments the stock [`ExecutionData`] cannot carry.
    ///
    /// # Panics
    ///
    /// If the payload's variant is not the one [`ArcSetup::with_forced_header_version`] asked for.
    /// Tests parameterized over the header version reach the node only through here, so a V1 case
    /// that received a Legacy payload fails instead of re-testing the Legacy path.
    pub async fn get_arc_payload(&self, payload_id: PayloadId) -> eyre::Result<ArcPayload> {
        let engine_client = self.node.inner.auth_server_handle().http_client();
        let payload =
            match EngineApiClient::<ArcEngineTypes>::get_payload_v5(&engine_client, payload_id)
                .await
            {
                Ok(envelope) => envelope.execution_payload,
                Err(err) => {
                    if !matches!(
                        &err,
                        jsonrpsee::core::client::Error::Call(obj)
                            if obj.code() == UNSUPPORTED_FORK_CODE
                    ) {
                        return Err(eyre::eyre!("getPayloadV5 failed: {err}"));
                    }
                    let envelope = EngineApiClient::<ArcEngineTypes>::get_payload_v4(
                        &engine_client,
                        payload_id,
                    )
                    .await?;
                    envelope.execution_payload
                }
            };

        assert_eq!(
            payload.header_version(),
            self.forced_header_version,
            "the producer stamped a header version the setup did not ask for"
        );
        Ok(payload)
    }

    /// Calls `engine_newPayloadV4` and returns the raw Engine API status.
    pub async fn new_payload(&self, payload: ExecutionData) -> eyre::Result<PayloadStatusEnum> {
        let engine_client = self.node.inner.auth_server_handle().http_client();
        let ExecutionData { payload, sidecar } = payload;
        let ExecutionPayload::V3(payload) = payload else {
            return Err(eyre::eyre!("newPayloadV4 requires ExecutionPayloadV3"));
        };

        let versioned_hashes = sidecar.versioned_hashes().cloned().unwrap_or_default();
        let parent_beacon_block_root = sidecar.parent_beacon_block_root().unwrap_or(B256::ZERO);
        let execution_requests = sidecar
            .requests()
            .cloned()
            .ok_or_else(|| eyre::eyre!("payload sidecar is missing execution requests"))?;
        let result = EngineApiClient::<ArcEngineTypes>::new_payload_v4(
            &engine_client,
            payload,
            versioned_hashes,
            parent_beacon_block_root,
            RequestsOrHash::Requests(execution_requests),
        )
        .await?;

        Ok(result.status)
    }

    /// Submits an [`ArcPayload`] (Legacy or V1) straight to `engine_newPayloadV4`, keeping the Arc
    /// header fields the stock [`ExecutionData`] cannot carry.
    ///
    /// Mirrors the consensus layer's own ingress: param 0 is the full `ArcPayload`, so a V1 payload
    /// carries its fields end to end. The sidecar params carry no blobs and empty execution requests,
    /// and the beacon root follows Arc's parent-hash convention.
    pub async fn new_payload_arc(&self, payload: &ArcPayload) -> eyre::Result<PayloadStatusEnum> {
        let status = self
            .new_payload_arc_with_params(
                payload,
                Vec::new(),
                payload.parent_hash(),
                RequestsOrHash::Requests(Requests::default()),
            )
            .await
            .map_err(|err| eyre::eyre!("engine_newPayloadV4 request failed: {err}"))?;
        Ok(status.status)
    }

    /// As [`new_payload_arc`][Self::new_payload_arc] but with the v4 sidecar params spelled out, and
    /// returning the transport result so a caller can assert on a JSON-RPC error rather than a
    /// [`PayloadStatus`].
    ///
    /// Use this to send the ingress params a consensus layer never would.
    pub async fn new_payload_arc_with_params(
        &self,
        payload: &ArcPayload,
        versioned_hashes: Vec<B256>,
        parent_beacon_block_root: B256,
        execution_requests: RequestsOrHash,
    ) -> Result<PayloadStatus, jsonrpsee::core::client::Error> {
        self.node
            .inner
            .auth_server_handle()
            .http_client()
            .request(
                "engine_newPayloadV4",
                rpc_params![
                    payload,
                    versioned_hashes,
                    parent_beacon_block_root,
                    execution_requests
                ],
            )
            .await
    }

    /// Adopts a decided block via `engine_forkchoiceUpdatedV3`, so it lands in the provider's
    /// canonical chain and can be read back with [`sealed_header`][Self::sealed_header].
    ///
    /// Takes `&mut self` for the same reason as [`produce_block`][Self::produce_block]: it advances
    /// the canonical head.
    pub async fn adopt(&mut self, block_hash: B256) -> eyre::Result<()> {
        let fcu = self
            .fork_choice_updated(forkchoice_state(block_hash), None)
            .await?;
        assert_valid(
            &fcu.payload_status.status,
            "forkChoiceUpdated while adopting block",
        )
    }

    /// Reads the stored sealed header for a canonical block, as the execution layer wrote it.
    pub fn sealed_header(&self, number: u64) -> eyre::Result<SealedHeader<ArcHeader>> {
        self.node
            .inner
            .provider()
            .sealed_header(number)?
            .ok_or_else(|| eyre::eyre!("sealed header for block {number} not found"))
    }

    /// Returns a block through `eth_getBlockByNumber`.
    pub async fn get_block(
        &self,
        block: BlockNumberOrTag,
    ) -> eyre::Result<ArcRpcBlock<ArcRpcTransaction>> {
        self.rpc_client()?
            .block_by_number(block, false)
            .await?
            .ok_or_else(|| eyre::eyre!("block {block:?} not found"))
    }

    /// Returns a block through `eth_getBlockByNumber` with its transactions in full.
    ///
    /// This is what the consensus layer asks for when it rebuilds a payload from a peer. The
    /// hash-only form cannot reproduce the transactions root.
    pub async fn get_block_with_transactions(
        &self,
        block: BlockNumberOrTag,
    ) -> eyre::Result<ArcRpcBlock<ArcRpcTransaction>> {
        self.rpc_client()?
            .block_by_number(block, true)
            .await?
            .ok_or_else(|| eyre::eyre!("block {block:?} not found"))
    }

    /// Returns a block through `eth_getBlockByNumber` as the JSON the node served.
    ///
    /// Use this to assert which keys a response carries. A typed block drops keys it does not
    /// know and fills in ones the response omitted.
    pub async fn get_block_json(&self, block: BlockNumberOrTag) -> eyre::Result<serde_json::Value> {
        let served: serde_json::Value = self
            .rpc_client()?
            .request("eth_getBlockByNumber", rpc_params![block, false])
            .await?;
        if served.is_null() {
            eyre::bail!("block {block:?} not found");
        }
        Ok(served)
    }

    /// Returns account nonce through `eth_getTransactionCount`.
    pub async fn nonce(&self, address: Address, block_id: Option<BlockId>) -> eyre::Result<u64> {
        let nonce = self
            .rpc_client()?
            .transaction_count(address, block_id)
            .await?;
        u64::try_from(nonce).wrap_err("nonce does not fit in u64")
    }

    /// Returns the raw JSON-RPC transaction receipt.
    pub async fn get_receipt(
        &self,
        hash: TxHash,
    ) -> eyre::Result<TransactionReceipt<ArcRpcReceipt>> {
        self.rpc_client()?
            .transaction_receipt(hash)
            .await?
            .ok_or_else(|| eyre::eyre!("receipt for transaction {hash} not found"))
    }

    /// Returns a block's raw JSON-RPC receipts through `eth_getBlockReceipts`.
    pub async fn get_block_receipts(
        &self,
        block: BlockId,
    ) -> eyre::Result<Vec<TransactionReceipt<ArcRpcReceipt>>> {
        self.rpc_client()?
            .block_receipts(block)
            .await?
            .ok_or_else(|| eyre::eyre!("receipts for block {block:?} not found"))
    }

    /// Looks up a transaction by sender and nonce via `eth_getTransactionBySenderAndNonce`.
    pub async fn transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> eyre::Result<Option<ArcRpcTransaction>> {
        Ok(self
            .rpc_client()?
            .request(
                "eth_getTransactionBySenderAndNonce",
                rpc_params![sender, format!("0x{nonce:x}")],
            )
            .await?)
    }

    /// Looks up a transaction by hash via `eth_getTransactionByHash`.
    pub async fn transaction_by_hash(
        &self,
        hash: TxHash,
    ) -> eyre::Result<Option<ArcRpcTransaction>> {
        Ok(self.rpc_client()?.transaction_by_hash(hash).await?)
    }

    /// Executes `eth_call` and returns raw output bytes.
    pub async fn call(&self, request: TransactionRequest) -> eyre::Result<Bytes> {
        Ok(self.rpc_client()?.call(request, None, None, None).await?)
    }

    /// Executes `eth_estimateGas` and returns the estimated gas.
    pub async fn estimate_gas(&self, request: TransactionRequest) -> eyre::Result<U256> {
        Ok(self
            .rpc_client()?
            .estimate_gas(request, None, None, None)
            .await?)
    }

    /// Returns account code through `eth_getCode`.
    pub async fn get_code(
        &self,
        address: Address,
        block_id: Option<BlockId>,
    ) -> eyre::Result<Bytes> {
        Ok(self.rpc_client()?.get_code(address, block_id).await?)
    }

    /// Returns account balance through `eth_getBalance`.
    pub async fn balance(&self, address: Address, block_id: Option<BlockId>) -> eyre::Result<U256> {
        Ok(self.rpc_client()?.balance(address, block_id).await?)
    }

    /// Returns account storage through `eth_getStorageAt`.
    pub async fn storage_at(
        &self,
        address: Address,
        index: U256,
        block_id: Option<BlockId>,
    ) -> eyre::Result<B256> {
        Ok(self
            .rpc_client()?
            .storage_at(address, JsonStorageKey::from(index), block_id)
            .await?)
    }

    /// Calls `debug_traceTransaction` with caller-provided tracing options.
    pub async fn trace_transaction(
        &self,
        hash: TxHash,
        options: GethDebugTracingOptions,
    ) -> eyre::Result<GethTrace> {
        Ok(self
            .rpc_client()?
            .debug_trace_transaction(hash, Some(options))
            .await?)
    }

    /// Calls `debug_traceBlockByHash` with caller-provided tracing options.
    pub async fn trace_block(
        &self,
        block_hash: B256,
        options: GethDebugTracingOptions,
    ) -> eyre::Result<Vec<TraceResult>> {
        Ok(self
            .rpc_client()?
            .debug_trace_block_by_hash(block_hash, Some(options))
            .await?)
    }

    pub(crate) async fn parity_trace_block(
        &self,
        block_hash: B256,
    ) -> eyre::Result<Vec<LocalizedTransactionTrace>> {
        self.rpc_client()?
            .trace_block(BlockId::Hash(block_hash.into()))
            .await?
            .ok_or_else(|| eyre::eyre!("traces for block {block_hash} not found"))
    }

    pub(crate) async fn parity_trace_transaction(
        &self,
        hash: TxHash,
    ) -> eyre::Result<Vec<LocalizedTransactionTrace>> {
        self.rpc_client()?
            .trace_transaction(hash)
            .await?
            .ok_or_else(|| eyre::eyre!("traces for transaction {hash} not found"))
    }

    /// Asserts that every source of the native balance changes in `block_hash` agrees: per
    /// transaction the EIP-7708 Transfer logs, the `callTracer` frames with and without logs,
    /// the parity trace, and the `prestateTracer` diff, and for the block the account state
    /// the node stored. See
    /// [`BalanceSource`].
    ///
    /// [`produce_block`][Self::produce_block] runs this on every block it produces. Call it
    /// after putting a block on the canonical chain any other way.
    pub async fn assert_balance_changes(&self, block_hash: B256) -> eyre::Result<()> {
        crate::balance_changes::assert_block(self, block_hash).await
    }

    /// Makes [`assert_balance_changes`][Self::assert_balance_changes] skip, for each
    /// transaction, the sources `filter` returns for its receipt. Filters accumulate.
    pub fn skip_balance_sources(
        &mut self,
        filter: impl Fn(&TransactionReceipt<ArcRpcReceipt>) -> &'static [BalanceSource]
            + Send
            + Sync
            + 'static,
    ) {
        self.balance_skips.push(Box::new(filter));
    }

    pub(crate) fn skipped_balance_sources(
        &self,
        receipt: &TransactionReceipt<ArcRpcReceipt>,
    ) -> Vec<BalanceSource> {
        self.balance_skips
            .iter()
            .flat_map(|filter| filter(receipt).iter().copied())
            .collect()
    }

    /// Calls `method` with a verbatim JSON params frame.
    ///
    /// A typed client cannot emit shapes such as a padded positional array, which
    /// middleware param guards must still police.
    pub async fn raw_rpc_request(
        &self,
        method: &str,
        params_json: &str,
    ) -> eyre::Result<Result<serde_json::Value, ClientError>> {
        let client = self
            .node
            .rpc_client()
            .ok_or_else(|| eyre::eyre!("RPC client not available"))?;
        Ok(client
            .request(method, RawParams(params_json.to_string()))
            .await)
    }

    fn rpc_client(&self) -> eyre::Result<impl ArcEthRpc> {
        self.node
            .rpc_client()
            .ok_or_else(|| eyre::eyre!("RPC client not available"))
    }
}

/// Params passed through to the wire exactly as written.
struct RawParams(String);

impl ToRpcParams for RawParams {
    fn to_rpc_params(self) -> Result<Option<Box<serde_json::value::RawValue>>, serde_json::Error> {
        serde_json::value::RawValue::from_string(self.0).map(Some)
    }
}

/// Rebuilds the sidecar the payload was built under, so the block re-derives its sealed hash.
///
/// The beacon root comes back out of the payload's `parent_hash`, which holds only while producers
/// follow Arc's convention of stamping the parent hash there. A payload built under any other
/// beacon root re-derives a different hash and fails as an opaque `PayloadError::BlockHash`.
fn execution_data(
    payload: ExecutionPayloadV3,
    versioned_hashes: Vec<B256>,
    execution_requests: Requests,
) -> ExecutionData {
    let parent_hash = payload.payload_inner.payload_inner.parent_hash;
    let sidecar = ExecutionPayloadSidecar::v4(
        CancunPayloadFields::new(parent_hash, versioned_hashes),
        PraguePayloadFields::new(execution_requests),
    );
    ExecutionData::new(ExecutionPayload::V3(payload), sidecar)
}

fn execution_data_from_v5(envelope: ArcEnvelopeV5) -> ExecutionData {
    execution_data(
        envelope.execution_payload.payload_inner().clone(),
        envelope.blobs_bundle.versioned_hashes(),
        envelope.execution_requests,
    )
}

fn execution_data_from_v4(envelope: ArcEnvelopeV4) -> ExecutionData {
    let versioned_hashes = envelope.blobs_bundle.versioned_hashes();
    execution_data(
        envelope.execution_payload.payload_inner().clone(),
        versioned_hashes,
        envelope.execution_requests,
    )
}

fn forkchoice_state(block_hash: B256) -> ForkchoiceState {
    ForkchoiceState {
        head_block_hash: block_hash,
        safe_block_hash: block_hash,
        finalized_block_hash: block_hash,
    }
}

/// Attributes for the block after `parent`, with the parent hash as the beacon root under Arc's
/// no-beacon-chain convention.
fn default_payload_attributes(parent: &ArcRpcHeader) -> PayloadAttributes {
    PayloadAttributes {
        timestamp: parent.timestamp + 1,
        prev_randao: B256::ZERO,
        suggested_fee_recipient: DEFAULT_FEE_RECIPIENT,
        withdrawals: Some(vec![]),
        parent_beacon_block_root: Some(parent.hash),
        slot_number: None,
        target_gas_limit: None,
    }
}

fn assert_valid(status: &PayloadStatusEnum, context: &str) -> eyre::Result<()> {
    match status {
        PayloadStatusEnum::Valid => Ok(()),
        other => Err(eyre::eyre!(
            "{context} returned unexpected status: {other:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Typed2718;
    use alloy_primitives::{Address, Bloom};

    #[test]
    fn system_receipt_decodes_with_arc_rpc_type() {
        let receipt: TransactionReceipt<ArcRpcReceipt> =
            serde_json::from_value(serde_json::json!({
                "type": "0x77",
                "status": "0x1",
                "cumulativeGasUsed": "0x0",
                "logs": [],
                "logsBloom": format!("{:#x}", Bloom::ZERO),
                "transactionHash": format!("{:#x}", B256::ZERO),
                "gasUsed": "0x0",
                "effectiveGasPrice": "0x0",
                "from": format!("{:#x}", Address::ZERO),
                "to": null,
                "contractAddress": null
            }))
            .expect("decode Arc system transaction receipt");

        assert_eq!(receipt.inner.receipt.tx_type.ty(), 0x77);
    }
}

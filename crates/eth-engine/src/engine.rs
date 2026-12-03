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

use eyre::{eyre, Context};
use std::{
    ops::Deref,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

use async_trait::async_trait;
use tracing::debug;

use alloy_rpc_types::{BlockId, BlockNumberOrTag};
use alloy_rpc_types_engine::{
    ForkchoiceUpdated, PayloadAttributes, PayloadId as AlloyPayloadId, PayloadStatus,
    PayloadStatusEnum,
};

use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_consensus_types::{Address, BlockHash, ConsensusParams, ValidatorSet, B256};

use crate::capabilities::{check_capabilities, EngineCapabilities};
use crate::constants::{
    ENGINE_FORKCHOICE_UPDATED_TIMEOUT, ENGINE_GET_PAYLOAD_TIMEOUT, ENGINE_NEW_PAYLOAD_TIMEOUT,
};
use crate::deadline::EngineDeadline;
use crate::ipc::{engine_ipc::EngineIPC, ethereum_ipc::EthereumIPC};
use crate::json_structures::ExecutionBlock;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait EngineAPI: Send + Sync {
    /// Exchange capabilities with the engine.
    async fn exchange_capabilities(&self) -> eyre::Result<EngineCapabilities>;
    /// Set the latest forkchoice state.
    /// `timeout` bounds this single request; resolved by [`Engine`] from the
    /// static floor and any active consensus deadline.
    async fn forkchoice_updated(
        &self,
        head_block_hash: BlockHash,
        maybe_payload_attributes: Option<ArcPayloadAttributes>,
        timeout: Duration,
    ) -> eyre::Result<ForkchoiceUpdated>;
    /// Get a payload by its ID.
    /// When `use_v5` is true, uses `engine_getPayloadV5` (Osaka); otherwise uses V4.
    /// `timeout` bounds this single request; resolved by [`Engine`] from the
    /// static floor and any active consensus deadline.
    async fn get_payload(
        &self,
        payload_id: AlloyPayloadId,
        use_v5: bool,
        timeout: Duration,
    ) -> eyre::Result<ArcPayload>;
    /// Notify that a new payload has been created.
    /// `timeout` bounds this single request; resolved by [`Engine`] from the
    /// static floor and any active consensus deadline.
    async fn new_payload(
        &self,
        execution_payload: &ArcPayload,
        versioned_hashes: Vec<B256>,
        parent_block_hash: BlockHash,
        timeout: Duration,
    ) -> eyre::Result<PayloadStatus>;
}

/// Execution-layer queries made by the consensus client over its `--eth-socket`. They may only
/// use RPC methods listed in `CONSENSUS_IPC_METHODS` (`arc-evm-node`); extend both together.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait EthereumAPI: Send + Sync {
    /// Get the eth1 chain id of the given endpoint.
    async fn get_chain_id(&self) -> eyre::Result<String>;
    /// Get the genesis block.
    async fn get_genesis_block(&self) -> eyre::Result<ExecutionBlock>;
    /// Get the validator set that signs at the given consensus height.
    /// Queries the registry at `consensus_height - 1` (saturating), because
    /// the set active at height H is the one committed after executing H-1.
    async fn get_signing_validator_set(&self, consensus_height: u64) -> eyre::Result<ValidatorSet>;
    /// Get the consensus parameters at a specific block height.
    async fn get_consensus_params(&self, block_height: u64) -> eyre::Result<ConsensusParams>;
    /// Get a block by its number or tag.
    async fn get_block_by_number(
        &self,
        block_number: BlockNumberOrTag,
    ) -> eyre::Result<Option<ExecutionBlock>>;
    /// Get multiple full payloads.
    async fn get_execution_payloads(
        &self,
        block_numbers: &[BlockNumberOrTag],
    ) -> eyre::Result<Vec<Option<ArcPayload>>>;

    /// Whether `address` is on the NativeCoinControl native-coin blocklist at
    /// `block`. `true` means a block whose beneficiary is this address would be
    /// rejected by the execution layer's beneficiary check.
    async fn is_address_blocklisted(&self, address: Address, block: BlockId) -> eyre::Result<bool>;
}

/// Function that checks whether Osaka is active at a given timestamp.
/// Used by the Engine to decide between `engine_getPayloadV4` and `engine_getPayloadV5`.
pub type IsOsakaActiveFn = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// Ethereum engine implementation.
/// Spec: https://github.com/ethereum/execution-apis/tree/main/src/engine
#[derive(Clone)]
pub struct Engine(Arc<Inner>);

impl Engine {
    /// Create a new engine using IPC.
    pub async fn new_ipc(execution_socket: &str, eth_socket: &str) -> eyre::Result<Self> {
        let api = EngineIPC::new(execution_socket).await?;
        let eth = EthereumIPC::new(eth_socket).await?;

        let api_disconnect = api.on_disconnect();
        let eth_disconnect = eth.on_disconnect();

        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::select! {
                _ = api_disconnect => {},
                _ = eth_disconnect => {},
            }
            disconnect_tx.send(true).ok();
        });

        Ok(Self(Arc::new(Inner::new(
            Box::new(api),
            Box::new(eth),
            Some(disconnect_rx),
        ))))
    }

    /// Create a new engine with custom API implementations.
    pub fn new(api: Box<dyn EngineAPI>, eth: Box<dyn EthereumAPI>) -> Self {
        Self(Arc::new(Inner::new(api, eth, None)))
    }

    /// Resolves when either IPC connection to the EL closes.
    ///
    /// Stays pending forever for mock engines, so calling code can
    /// unconditionally `select!` on this without special-casing them.
    pub async fn wait_for_disconnect(&self) {
        match &self.disconnect_rx {
            // wait_for checks the current value first, so late subscribers see a prior disconnect.
            Some(rx) => {
                rx.clone().wait_for(|&v| v).await.ok();
            }
            None => std::future::pending().await,
        }
    }

    /// Set the function that determines whether Osaka is active at a given timestamp.
    ///
    /// This should be called after construction once the chainspec is known.
    /// The provided function should use the same chainspec as the EL so that
    /// the V4/V5 decision always aligns.
    pub fn set_is_osaka_active(&self, f: IsOsakaActiveFn) {
        if self.is_osaka_active.set(f).is_err() {
            tracing::warn!("Osaka activation function already set; ignoring duplicate call");
        }
    }

    /// Configure the Osaka hardfork check by parsing the given genesis.json file.
    ///
    /// Builds an `ArcChainSpec` from the same file the EL uses, so the V4/V5
    /// decision always aligns — even when the file is patched at runtime
    /// (e.g. nightly-upgrade tests that set a future `osakaTime`).
    pub fn set_osaka_from_genesis_file(&self, genesis_path: &str) -> eyre::Result<()> {
        use reth_chainspec::EthereumHardforks;

        let chainspec = crate::genesis::chainspec_from_genesis_file(genesis_path)?;
        let osaka_active_at_zero = chainspec.is_osaka_active_at_timestamp(0);
        tracing::info!(
            genesis_path,
            osaka_active_at_zero,
            "Osaka activation configured from genesis file"
        );
        self.set_is_osaka_active(Arc::new(move |timestamp| {
            chainspec.is_osaka_active_at_timestamp(timestamp)
        }));
        Ok(())
    }

    /// Configure the Osaka hardfork check from the static chainspec matching
    /// the given chain ID.
    ///
    /// This is the fallback when `--genesis` is not provided.
    pub fn set_osaka_from_chain_id(&self, chain_id: u64) {
        use arc_execution_config::chainspec::bundled_chainspec_for_chain_id;
        use reth_chainspec::EthereumHardforks;

        let Some(chainspec) = bundled_chainspec_for_chain_id(chain_id) else {
            tracing::warn!(
                chain_id,
                "Unknown chain ID for Osaka activation; defaulting to V4 (Osaka disabled)"
            );
            return;
        };

        tracing::info!(
            chain_id,
            "Osaka activation configured from static chainspec"
        );
        self.set_is_osaka_active(Arc::new(move |timestamp| {
            chainspec.is_osaka_active_at_timestamp(timestamp)
        }));
    }

    /// Returns the duration since the unix epoch, in seconds.
    pub fn timestamp_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Clock is before UNIX epoch!")
            .as_secs()
    }

    /// Returns the duration since the unix epoch, in milliseconds.
    pub fn timestamp_now_millis() -> u64 {
        let duration = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Clock is before UNIX epoch!");

        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
    }
}

impl Deref for Engine {
    type Target = Inner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Why a forkchoice update did not make the requested head canonical.
///
/// `Invalid` is a verdict on the block itself, so it is stable: the same call
/// re-derives it. The other two mean the EL has not caught up yet, which time
/// or a restart can resolve.
#[derive(Debug)]
pub enum ForkchoiceVerdict {
    Invalid { validation_error: String },
    Syncing,
    Accepted,
}

impl ForkchoiceVerdict {
    /// Whether the execution layer rejected the block outright, as opposed to
    /// reporting that it is not ready to answer.
    pub fn is_invalid(&self) -> bool {
        matches!(self, Self::Invalid { .. })
    }
}

impl std::fmt::Display for ForkchoiceVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { validation_error } => write!(f, "INVALID ({validation_error})"),
            Self::Syncing => write!(f, "SYNCING"),
            Self::Accepted => write!(f, "ACCEPTED"),
        }
    }
}

/// A forkchoice update that returned a status other than `VALID`.
///
/// Typed so callers can tell a stable rejection from a not-ready execution
/// layer, e.g. via [`eyre::Report::chain`].
#[derive(Debug, thiserror::Error)]
#[error("forkchoice update to head {head_block_hash} returned {verdict}")]
pub struct ForkchoiceNotApplied {
    pub head_block_hash: BlockHash,
    pub verdict: ForkchoiceVerdict,
}

pub struct Inner {
    /// Client for Engine API.
    pub api: Box<dyn EngineAPI>,
    /// Client for Ethereum API.
    pub eth: Box<dyn EthereumAPI>,
    /// Optional function to check if Osaka is active at a given timestamp.
    /// Set after construction via [`Engine::set_is_osaka_active`].
    /// When `None`, defaults to `false` (use V4).
    is_osaka_active: OnceLock<IsOsakaActiveFn>,
    /// Set to `true` when either IPC connection to the EL drops. `None` for mock engines.
    disconnect_rx: Option<watch::Receiver<bool>>,
}

impl Inner {
    fn new(
        api: Box<dyn EngineAPI>,
        eth: Box<dyn EthereumAPI>,
        disconnect_rx: Option<watch::Receiver<bool>>,
    ) -> Self {
        Self {
            api,
            eth,
            is_osaka_active: OnceLock::new(),
            disconnect_rx,
        }
    }

    /// Returns whether Osaka is active at the given timestamp.
    fn use_v5(&self, timestamp: u64) -> bool {
        self.is_osaka_active
            .get()
            .map(|f| f(timestamp))
            .unwrap_or(false)
    }

    /// Check if the execution client supports the required methods.
    pub async fn check_capabilities(&self) -> eyre::Result<()> {
        check_capabilities(&self.api).await
    }

    /// Set the latest forkchoice state.
    pub async fn set_latest_forkchoice_state(
        &self,
        head_block_hash: BlockHash,
    ) -> eyre::Result<BlockHash> {
        debug!("🟠 set_latest_forkchoice_state: {:?}", head_block_hash);
        // Make this specific block the canonical chain head.
        //
        // EL Process:
        // - Retrieves pre-validated block from "validated payloads pool"
        // - Promotes the stored state to canonical state
        // - Updates canonical chain head pointer
        // - All other validated blocks for this height remain non-canonical
        let ForkchoiceUpdated {
            payload_status,
            payload_id,
        } = self
            .api
            .forkchoice_updated(head_block_hash, None, ENGINE_FORKCHOICE_UPDATED_TIMEOUT)
            .await?;
        match (payload_status.status, payload_id) {
            (PayloadStatusEnum::Valid, Some(payload_id)) => Err(eyre!(
                "When setting latest forkchoice, payload ID should be None, got: {:?}",
                payload_id
            )),
            (PayloadStatusEnum::Valid, None) => payload_status.latest_valid_hash.ok_or_else(|| {
                eyre!("set_latest_forkchoice_state: Valid status must have latest_valid_hash")
            }),
            (PayloadStatusEnum::Invalid { validation_error }, _) => {
                Err(eyre::Report::new(ForkchoiceNotApplied {
                    head_block_hash,
                    verdict: ForkchoiceVerdict::Invalid { validation_error },
                }))
            }
            // Engine API spec 8: SYNCING with null latestValidHash means the head
            // references an unknown payload. Arc always calls new_payload before
            // forkchoice_updated, so neither SYNCING form is expected here.
            (PayloadStatusEnum::Syncing, _) => Err(eyre::Report::new(ForkchoiceNotApplied {
                head_block_hash,
                verdict: ForkchoiceVerdict::Syncing,
            })),
            // ACCEPTED is a newPayload-only status; the decided path sends
            // forkchoice alone, so the EL should never answer with it.
            (PayloadStatusEnum::Accepted, _) => Err(eyre::Report::new(ForkchoiceNotApplied {
                head_block_hash,
                verdict: ForkchoiceVerdict::Accepted,
            })),
        }
    }

    /// Build a new block.
    /// - latest_block: The latest block to generate a new block on top of.
    /// - timestamp: Unix timestamp for when the payload is expected to be executed.
    ///   It should be greater than or equal to that of forkchoiceState.headBlockHash.
    /// - suggested_fee_recipient / proposer: taken as `&Address` and `Address` to match how each
    ///   reaches the call site. The fee recipient is borrowed from the caller; the proposer is a
    ///   `Copy` field on the `EnginePayloadGenerator`. The type split also makes a swap of the two
    ///   a compile error, since they are otherwise interchangeable addresses.
    /// - proposer: The consensus proposer's address; the payload builder stamps it into the V1
    ///   header's `proposer`.
    /// - deadline: Consensus budget for the whole sequence; extends the
    ///   per-call timeout floors when set (proposer path).
    pub async fn generate_block(
        &self,
        latest_block: &ExecutionBlock,
        timestamp: u64,
        suggested_fee_recipient: &Address,
        proposer: Address,
        deadline: Option<EngineDeadline>,
    ) -> eyre::Result<ArcPayload> {
        debug!("🟠 Generating block on top of {}", latest_block.block_hash);

        let block_hash = latest_block.block_hash;

        let payload_attributes = PayloadAttributes {
            timestamp,

            // Usually derived from the RANDAO mix (randomness accumulator) of the
            // parent beacon block. The beacon chain generates this value using
            // aggregated validator signatures over time.
            // Its purpose is to expose the consensus layer’s randomness to the EVM.
            // Arc, however, has neither a beacon chain, nor beacon blocks, so we
            // set it to zero to indicate that Arc doesn't use it.
            // NOTE: Smart contracts should therefore not rely on this value for
            // randomness.
            prev_randao: B256::ZERO,

            suggested_fee_recipient: suggested_fee_recipient.to_alloy_address(),

            // Cannot be None in V3.
            withdrawals: Some(vec![]),

            // Cannot be None in V3. Arc has no beacon chain, so we use the
            // execution block hash as parent_beacon_block_root.
            parent_beacon_block_root: Some(block_hash),

            // EIP-7843 beacon slot number — Arc has no beacon chain.
            slot_number: None,
            target_gas_limit: None,
        };
        // Build a new block on top of parent_hash
        //
        // EL Process:
        // - Sets working state to parent_hash
        // - Collects transactions from mempool
        // - Executes transactions → computes new state
        // - Stores complete block in "built payloads pool" indexed by payload_id
        //
        // Returns payload_id (ticket to retrieve the built block)
        let ForkchoiceUpdated {
            payload_status,
            payload_id,
        } = self
            .api
            .forkchoice_updated(
                block_hash,
                Some(ArcPayloadAttributes::new(payload_attributes, proposer)),
                EngineDeadline::resolve(deadline, ENGINE_FORKCHOICE_UPDATED_TIMEOUT),
            )
            .await
            .wrap_err_with(|| {
                format!("generate_block: forkchoice_updated failed; last_block {block_hash}")
            })?;

        match payload_status.status {
            PayloadStatusEnum::Valid => {
                let Some(payload_id) = payload_id else {
                    return Err(eyre!(
                        "When generating new payload, payload ID must be Some, got: {:?}",
                        payload_id
                    ));
                };
                if payload_status.latest_valid_hash != Some(block_hash) {
                    return Err(eyre!(
                        "When generating new payload, latest_valid_hash must be the parent block hash: {:?}, got: {:?}",
                        block_hash,
                        payload_status.latest_valid_hash
                    ));
                }

                // Complete payload with all transactions and computed state
                // See https://github.com/ethereum/consensus-specs/blob/v1.1.5/specs/merge/validator.md#block-proposal
                let use_v5 = self.use_v5(timestamp);
                // Resolved after forkchoice_updated, so time spent there
                // shrinks what get_payload may claim from the budget.
                let timeout = EngineDeadline::resolve(deadline, ENGINE_GET_PAYLOAD_TIMEOUT);
                match self.api.get_payload(payload_id, use_v5, timeout).await {
                    Ok(payload) => Ok(payload),
                    Err(e) => Err(e).wrap_err_with(|| {
                        format!("generate_block: get_payload failed; payload_id {payload_id}")
                    }),
                }
            }
            PayloadStatusEnum::Syncing if payload_status.latest_valid_hash.is_none() => {
                // Engine API spec 8: SYNCING with null latestValidHash means the head
                // references an unknown payload. Arc never hits this path because we
                // always call new_payload before forkchoice_updated, so treat it as error.
                Err(eyre!(
                    "generate_block: headBlockHash={:?} references an unknown payload or a payload that can't be validated",
                    block_hash
                ))
            }
            status => Err(eyre!("generate_block: Invalid payload status: {}", status)),
        }
    }

    /// Notify that a new block has been created.
    /// - execution_payload: The execution payload
    /// - versioned_hashes: The hashes of the blobs in the execution payload.
    /// - deadline: Consensus budget; extends the per-call timeout floor when
    ///   set (proposer self-validation path).
    pub async fn notify_new_block(
        &self,
        execution_payload: &ArcPayload,
        versioned_hashes: Vec<B256>,
        deadline: Option<EngineDeadline>,
    ) -> eyre::Result<PayloadStatus> {
        let parent_block_hash = execution_payload.parent_hash();
        // Validate the block I just received.
        //
        // EL Process:
        // - Sets working state to parent_hash
        // - Executes transactions from execution_payload
        // - Computes state → verifies against execution_payload's state_root
        // - Stores validated block in "validated payloads pool" indexed by block_hash
        // - Returns VALID/INVALID
        //
        // Hopefully skips re-execution and just moves the pre-computed state to "validated payloads pool" on a proposer.
        self.api
            .new_payload(
                execution_payload,
                versioned_hashes,
                parent_block_hash,
                EngineDeadline::resolve(deadline, ENGINE_NEW_PAYLOAD_TIMEOUT),
            )
            .await
    }
}

#[async_trait]
impl<T> EngineAPI for &T
where
    T: EngineAPI + ?Sized,
{
    async fn exchange_capabilities(&self) -> eyre::Result<EngineCapabilities> {
        (**self).exchange_capabilities().await
    }

    async fn forkchoice_updated(
        &self,
        head_block_hash: BlockHash,
        maybe_payload_attributes: Option<ArcPayloadAttributes>,
        timeout: Duration,
    ) -> eyre::Result<ForkchoiceUpdated> {
        (**self)
            .forkchoice_updated(head_block_hash, maybe_payload_attributes, timeout)
            .await
    }

    async fn get_payload(
        &self,
        payload_id: AlloyPayloadId,
        use_v5: bool,
        timeout: Duration,
    ) -> eyre::Result<ArcPayload> {
        (**self).get_payload(payload_id, use_v5, timeout).await
    }

    async fn new_payload(
        &self,
        execution_payload: &ArcPayload,
        versioned_hashes: Vec<B256>,
        parent_block_hash: BlockHash,
        timeout: Duration,
    ) -> eyre::Result<PayloadStatus> {
        (**self)
            .new_payload(
                execution_payload,
                versioned_hashes,
                parent_block_hash,
                timeout,
            )
            .await
    }
}

#[async_trait]
impl EngineAPI for Box<dyn EngineAPI> {
    async fn exchange_capabilities(&self) -> eyre::Result<EngineCapabilities> {
        (**self).exchange_capabilities().await
    }

    async fn forkchoice_updated(
        &self,
        head_block_hash: BlockHash,
        maybe_payload_attributes: Option<ArcPayloadAttributes>,
        timeout: Duration,
    ) -> eyre::Result<ForkchoiceUpdated> {
        (**self)
            .forkchoice_updated(head_block_hash, maybe_payload_attributes, timeout)
            .await
    }

    async fn get_payload(
        &self,
        payload_id: AlloyPayloadId,
        use_v5: bool,
        timeout: Duration,
    ) -> eyre::Result<ArcPayload> {
        (**self).get_payload(payload_id, use_v5, timeout).await
    }

    async fn new_payload(
        &self,
        execution_payload: &ArcPayload,
        versioned_hashes: Vec<B256>,
        parent_block_hash: BlockHash,
        timeout: Duration,
    ) -> eyre::Result<PayloadStatus> {
        (**self)
            .new_payload(
                execution_payload,
                versioned_hashes,
                parent_block_hash,
                timeout,
            )
            .await
    }
}

#[async_trait]
impl<T> EthereumAPI for &T
where
    T: EthereumAPI + ?Sized,
{
    async fn get_chain_id(&self) -> eyre::Result<String> {
        (**self).get_chain_id().await
    }

    async fn get_genesis_block(&self) -> eyre::Result<ExecutionBlock> {
        (**self).get_genesis_block().await
    }

    async fn get_signing_validator_set(&self, consensus_height: u64) -> eyre::Result<ValidatorSet> {
        (**self).get_signing_validator_set(consensus_height).await
    }

    async fn get_consensus_params(&self, block_height: u64) -> eyre::Result<ConsensusParams> {
        (**self).get_consensus_params(block_height).await
    }

    async fn get_block_by_number(
        &self,
        block_number: BlockNumberOrTag,
    ) -> eyre::Result<Option<ExecutionBlock>> {
        (**self).get_block_by_number(block_number).await
    }

    async fn get_execution_payloads(
        &self,
        block_numbers: &[BlockNumberOrTag],
    ) -> eyre::Result<Vec<Option<ArcPayload>>> {
        (**self).get_execution_payloads(block_numbers).await
    }

    async fn is_address_blocklisted(&self, address: Address, block: BlockId) -> eyre::Result<bool> {
        (**self).is_address_blocklisted(address, block).await
    }
}

#[async_trait]
impl EthereumAPI for Box<dyn EthereumAPI> {
    async fn get_chain_id(&self) -> eyre::Result<String> {
        (**self).get_chain_id().await
    }

    async fn get_genesis_block(&self) -> eyre::Result<ExecutionBlock> {
        (**self).get_genesis_block().await
    }

    async fn get_signing_validator_set(&self, consensus_height: u64) -> eyre::Result<ValidatorSet> {
        (**self).get_signing_validator_set(consensus_height).await
    }

    async fn get_consensus_params(&self, block_height: u64) -> eyre::Result<ConsensusParams> {
        (**self).get_consensus_params(block_height).await
    }

    async fn get_block_by_number(
        &self,
        block_number: BlockNumberOrTag,
    ) -> eyre::Result<Option<ExecutionBlock>> {
        (**self).get_block_by_number(block_number).await
    }

    async fn get_execution_payloads(
        &self,
        block_numbers: &[BlockNumberOrTag],
    ) -> eyre::Result<Vec<Option<ArcPayload>>> {
        (**self).get_execution_payloads(block_numbers).await
    }

    async fn is_address_blocklisted(&self, address: Address, block: BlockId) -> eyre::Result<bool> {
        (**self).is_address_blocklisted(address, block).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use arc_execution_config::chain_ids::*;
    use rstest::rstest;
    use tokio::time::timeout;

    use super::*;

    fn mock_engine() -> Engine {
        Engine::new(
            Box::new(MockEngineAPI::new()),
            Box::new(MockEthereumAPI::new()),
        )
    }

    fn engine_with_watch() -> (Engine, watch::Sender<bool>) {
        let (tx, rx) = watch::channel(false);
        let engine = Engine(Arc::new(Inner::new(
            Box::new(MockEngineAPI::new()),
            Box::new(MockEthereumAPI::new()),
            Some(rx),
        )));
        (engine, tx)
    }

    /// Bind a silent IPC server at `path`. Accepts one connection and holds it open
    /// until the returned sender is dropped (or sends), then drops the stream.
    async fn start_silent_ipc_server(path: &str) -> tokio::sync::oneshot::Sender<()> {
        use tokio::net::UnixListener;
        let listener = UnixListener::bind(path).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _ = rx.await;
                drop(stream);
            }
        });
        tx
    }

    /// Builds an engine whose forkchoice update answers with `status`.
    fn engine_answering_forkchoice(
        status: PayloadStatusEnum,
        latest_valid_hash: Option<BlockHash>,
    ) -> Engine {
        let mut api = MockEngineAPI::new();
        api.expect_forkchoice_updated().returning(move |_, _, _| {
            Ok(ForkchoiceUpdated {
                payload_status: PayloadStatus {
                    status: status.clone(),
                    latest_valid_hash,
                },
                payload_id: None,
            })
        });
        Engine::new(Box::new(api), Box::new(MockEthereumAPI::new()))
    }

    /// Every non-`VALID` status must reach the caller as a typed verdict. A
    /// stringly-typed error would collapse a rejection of the block and an
    /// execution layer that is merely behind into the same outcome.
    #[rstest]
    #[case(PayloadStatusEnum::Invalid { validation_error: "bad state root".to_string() }, true)]
    #[case(PayloadStatusEnum::Syncing, false)]
    #[case(PayloadStatusEnum::Accepted, false)]
    #[tokio::test]
    async fn forkchoice_reports_a_typed_verdict_for_every_non_valid_status(
        #[case] status: PayloadStatusEnum,
        #[case] expect_invalid: bool,
    ) {
        let head = BlockHash::repeat_byte(0x22);
        let engine = engine_answering_forkchoice(status, Some(head));

        let error = engine
            .set_latest_forkchoice_state(head)
            .await
            .expect_err("a non-VALID status must not read as success");

        let rejection = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ForkchoiceNotApplied>())
            .expect("the status must survive as a typed cause");

        assert_eq!(rejection.head_block_hash, head);
        assert_eq!(rejection.verdict.is_invalid(), expect_invalid);
    }

    /// `SYNCING` with a null `latestValidHash` is a distinct Engine API case;
    /// it must classify the same way as the form that carries a hash.
    #[tokio::test]
    async fn a_syncing_forkchoice_without_a_valid_hash_is_not_a_rejection() {
        let head = BlockHash::repeat_byte(0x22);
        let engine = engine_answering_forkchoice(PayloadStatusEnum::Syncing, None);

        let error = engine.set_latest_forkchoice_state(head).await.unwrap_err();

        let rejection = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ForkchoiceNotApplied>())
            .expect("the status must survive as a typed cause");

        assert!(!rejection.verdict.is_invalid());
    }

    #[tokio::test]
    async fn a_valid_forkchoice_returns_the_latest_valid_hash() {
        let head = BlockHash::repeat_byte(0x22);
        let engine = engine_answering_forkchoice(PayloadStatusEnum::Valid, Some(head));

        assert_eq!(
            engine.set_latest_forkchoice_state(head).await.unwrap(),
            head
        );
    }

    #[test]
    fn test_timestamp_now() {
        let now = Engine::timestamp_now();
        assert!(now > 0);
    }

    fn test_payload() -> ArcPayload {
        use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
        ArcPayload::Legacy(ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::ZERO,
                    fee_recipient: alloy_primitives::Address::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: alloy_primitives::Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: 0,
                    gas_limit: 0,
                    gas_used: 0,
                    timestamp: 0,
                    extra_data: alloy_primitives::Bytes::default(),
                    base_fee_per_gas: alloy_primitives::U256::from(1u64),
                    block_hash: B256::ZERO,
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        })
    }

    fn parent_block() -> ExecutionBlock {
        ExecutionBlock {
            block_hash: B256::repeat_byte(0xAA),
            block_number: 1,
            parent_hash: B256::ZERO,
            timestamp: 1000,
        }
    }

    /// Mock engine whose FCU/get_payload assert the timeout forwarded by
    /// `generate_block` against `check`.
    fn engine_checking_timeouts(check: fn(Duration, Duration)) -> Engine {
        let parent_hash = parent_block().block_hash;
        let mut api = MockEngineAPI::new();
        api.expect_forkchoice_updated()
            .return_once(move |_, _, timeout| {
                check(timeout, ENGINE_FORKCHOICE_UPDATED_TIMEOUT);
                Ok(ForkchoiceUpdated::new(PayloadStatus {
                    status: PayloadStatusEnum::Valid,
                    latest_valid_hash: Some(parent_hash),
                })
                .with_payload_id(AlloyPayloadId::new([1; 8])))
            });
        api.expect_get_payload().return_once(move |_, _, timeout| {
            check(timeout, ENGINE_GET_PAYLOAD_TIMEOUT);
            Ok(test_payload())
        });
        Engine::new(Box::new(api), Box::new(MockEthereumAPI::new()))
    }

    #[tokio::test]
    async fn generate_block_without_deadline_uses_timeout_floors() {
        let engine = engine_checking_timeouts(|timeout, floor| assert_eq!(timeout, floor));
        engine
            .generate_block(
                &parent_block(),
                1000,
                &Address::from(alloy_primitives::Address::ZERO),
                Address::ZERO,
                None,
            )
            .await
            .expect("generate_block should succeed");
    }

    #[tokio::test]
    async fn generate_block_with_deadline_extends_timeout_floors() {
        let engine = engine_checking_timeouts(|timeout, floor| assert!(timeout > floor));
        let deadline = EngineDeadline::within(Duration::from_secs(60));
        engine
            .generate_block(
                &parent_block(),
                1000,
                &Address::from(alloy_primitives::Address::ZERO),
                Address::ZERO,
                Some(deadline),
            )
            .await
            .expect("generate_block should succeed");
    }

    #[tokio::test]
    async fn generate_block_forwards_the_proposer_into_the_payload_attributes() {
        // The two timeout tests above discard the attributes in the mock, so nothing
        // pins that `proposer` reaches them. Capture it here.
        let proposer = Address::from(alloy_primitives::Address::repeat_byte(0x42));
        let parent_hash = parent_block().block_hash;

        let seen = Arc::new(std::sync::Mutex::new(None));
        let seen_writer = Arc::clone(&seen);

        let mut api = MockEngineAPI::new();
        api.expect_forkchoice_updated()
            .return_once(move |_, attrs, _| {
                *seen_writer.lock().expect("lock is not poisoned") =
                    attrs.as_ref().map(ArcPayloadAttributes::proposer);
                Ok(ForkchoiceUpdated::new(PayloadStatus {
                    status: PayloadStatusEnum::Valid,
                    latest_valid_hash: Some(parent_hash),
                })
                .with_payload_id(AlloyPayloadId::new([1; 8])))
            });
        api.expect_get_payload()
            .return_once(move |_, _, _| Ok(test_payload()));
        let engine = Engine::new(Box::new(api), Box::new(MockEthereumAPI::new()));

        engine
            .generate_block(
                &parent_block(),
                1000,
                &Address::from(alloy_primitives::Address::ZERO),
                proposer,
                None,
            )
            .await
            .expect("generate_block should succeed");

        assert_eq!(
            *seen.lock().expect("lock is not poisoned"),
            Some(proposer),
            "the proposer must reach the payload attributes unchanged",
        );
    }

    #[tokio::test]
    async fn notify_new_block_resolves_timeout_from_deadline() {
        let mut api = MockEngineAPI::new();
        api.expect_new_payload()
            .times(2)
            .returning(|_, _, _, timeout| {
                assert!(timeout >= ENGINE_NEW_PAYLOAD_TIMEOUT);
                Ok(PayloadStatus {
                    status: PayloadStatusEnum::Valid,
                    latest_valid_hash: None,
                })
            });
        let engine = Engine::new(Box::new(api), Box::new(MockEthereumAPI::new()));

        engine
            .notify_new_block(&test_payload(), vec![], None)
            .await
            .expect("notify_new_block should succeed");

        let deadline = EngineDeadline::within(Duration::from_secs(60));
        engine
            .notify_new_block(&test_payload(), vec![], Some(deadline))
            .await
            .expect("notify_new_block should succeed");
    }

    #[rstest]
    #[case::osaka_at_zero(
        r#"{"config":{"chainId":1337,"osakaTime":0},"alloc":{}}"#,
        &[(0, true), (9999, true)],
    )]
    #[case::future_osaka(
        r#"{"config":{"chainId":1337,"osakaTime":5000},"alloc":{}}"#,
        &[(0, false), (4999, false), (5000, true), (10000, true)],
    )]
    #[case::no_osaka(
        r#"{"config":{"chainId":1337},"alloc":{}}"#,
        &[(0, false), (u64::MAX, false)],
    )]
    fn test_set_osaka_from_genesis_file(
        #[case] genesis_json: &str,
        #[case] expectations: &[(u64, bool)],
    ) {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), genesis_json).unwrap();

        let engine = mock_engine();
        engine
            .set_osaka_from_genesis_file(tmp.path().to_str().unwrap())
            .unwrap();

        for &(timestamp, expected) in expectations {
            assert_eq!(
                engine.use_v5(timestamp),
                expected,
                "use_v5({timestamp}) should be {expected}"
            );
        }
    }

    #[rstest]
    #[case::missing_file(None, "/nonexistent/genesis.json")]
    #[case::invalid_json(Some("not json"), "")]
    fn test_set_osaka_from_genesis_file_errors(
        #[case] file_content: Option<&str>,
        #[case] hardcoded_path: &str,
    ) {
        let tmp;
        let path = match file_content {
            Some(content) => {
                tmp = tempfile::NamedTempFile::new().unwrap();
                std::fs::write(tmp.path(), content).unwrap();
                tmp.path().to_str().unwrap()
            }
            None => hardcoded_path,
        };

        let engine = mock_engine();
        assert!(engine.set_osaka_from_genesis_file(path).is_err());
        assert!(!engine.use_v5(0), "osaka should remain unset after error");
    }

    #[rstest]
    #[case::localdev(LOCALDEV_CHAIN_ID, true)]
    #[case::devnet(DEVNET_CHAIN_ID, false)]
    #[case::testnet(TESTNET_CHAIN_ID, false)]
    #[case::unknown(999999, false)]
    fn test_set_osaka_from_chain_id(#[case] chain_id: u64, #[case] osaka_at_zero: bool) {
        let engine = mock_engine();
        engine.set_osaka_from_chain_id(chain_id);

        assert_eq!(
            engine.use_v5(0),
            osaka_at_zero,
            "use_v5(0) for chain_id {chain_id}"
        );
    }

    #[test]
    fn test_set_osaka_from_chain_id_mainnet() {
        use arc_execution_config::chainspec::bundled_chainspec_for_chain_id;

        let engine = mock_engine();
        engine.set_osaka_from_chain_id(MAINNET_CHAIN_ID);

        let expected = bundled_chainspec_for_chain_id(MAINNET_CHAIN_ID).is_some();
        assert_eq!(
            engine.use_v5(0),
            expected,
            "mainnet use_v5(0) must agree with bundle status"
        );
    }

    /// Second call to `set_is_osaka_active` are silently ignored.
    #[test]
    fn test_set_is_osaka_active_subsequent_calls_are_ignored() {
        let engine = mock_engine();
        engine.set_is_osaka_active(Arc::new(|_| true));
        engine.set_is_osaka_active(Arc::new(|_| false));
        assert!(
            engine.use_v5(0),
            "subsequent calls to set_is_osaka_active must be ignored"
        );
    }

    #[tokio::test]
    async fn wait_for_disconnect_never_resolves_for_mock_engine() {
        let engine = mock_engine();
        let result = timeout(Duration::from_millis(10), engine.wait_for_disconnect()).await;
        assert!(result.is_err(), "mock engine should never disconnect");
    }

    #[tokio::test]
    async fn wait_for_disconnect_resolves_when_signalled() {
        let (engine, tx) = engine_with_watch();
        tx.send(true).unwrap();
        timeout(Duration::from_millis(100), engine.wait_for_disconnect())
            .await
            .expect("should resolve after send(true)");
    }

    #[tokio::test]
    async fn wait_for_disconnect_resolves_when_sender_dropped() {
        let (engine, tx) = engine_with_watch();
        drop(tx); // sender dropped without sending true — Err(RecvError) path
        timeout(Duration::from_millis(10), engine.wait_for_disconnect())
            .await
            .expect("should resolve when sender is dropped");
    }

    #[tokio::test]
    async fn wait_for_disconnect_resolves_if_already_disconnected() {
        let (engine, tx) = engine_with_watch();
        // Signal disconnect before anyone calls wait_for_disconnect.
        tx.send(true).unwrap();
        drop(tx);
        // Late subscriber must see the already-set state immediately.
        timeout(Duration::from_millis(10), engine.wait_for_disconnect())
            .await
            .expect("late subscriber should see already-disconnected state");
    }

    #[tokio::test]
    async fn new_ipc_disconnect_fires_when_connection_closes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine_sock = tmp
            .path()
            .join("engine.sock")
            .to_string_lossy()
            .into_owned();
        let eth_sock = tmp.path().join("eth.sock").to_string_lossy().into_owned();

        let close_engine = start_silent_ipc_server(&engine_sock).await;
        let _close_eth = start_silent_ipc_server(&eth_sock).await;

        let engine = Engine::new_ipc(&engine_sock, &eth_sock)
            .await
            .expect("should connect to mock IPC servers");

        // Drop closes the sender → receiver Err → stream dropped → client sees EOF
        drop(close_engine);

        timeout(Duration::from_millis(500), engine.wait_for_disconnect())
            .await
            .expect("disconnect should fire when engine IPC connection closes");
    }

    #[tokio::test]
    async fn new_ipc_disconnect_fires_for_eth_socket() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine_sock = tmp
            .path()
            .join("engine2.sock")
            .to_string_lossy()
            .into_owned();
        let eth_sock = tmp.path().join("eth2.sock").to_string_lossy().into_owned();

        let _close_engine = start_silent_ipc_server(&engine_sock).await;
        let close_eth = start_silent_ipc_server(&eth_sock).await;

        let engine = Engine::new_ipc(&engine_sock, &eth_sock)
            .await
            .expect("should connect to mock IPC servers");

        drop(close_eth);

        timeout(Duration::from_millis(500), engine.wait_for_disconnect())
            .await
            .expect("disconnect should fire when eth IPC connection closes");
    }
}

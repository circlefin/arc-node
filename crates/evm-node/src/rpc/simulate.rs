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

//! `eth_simulateV1` under Arc's block-timestamp rule.
//!
//! Arc blocks may share their parent's timestamp (see `arc_validate_against_parent_timestamp`).
//! Reth's `eth_simulateV1` requires strictly increasing timestamps and defaults omitted ones to the
//! parent's plus a per-chain hint, 12 seconds on chains without one. This module serves the method
//! in its place.
//!
//! # Provenance
//!
//! Copied from reth v2.8.1:
//! - [`sanitize_chain`]: `rpc-eth-types/src/simulate.rs`, `sanitize_chain`
//! - [`simulate_v1`]: `rpc-eth-api/src/helpers/call.rs`, `EthCall::simulate_v1`
//!
//! Differences from upstream:
//! - [`sanitize_chain`] accepts a timestamp equal to the previous block's and rejects only earlier
//!   ones.
//! - [`sanitize_chain`] steps omitted and filler timestamps by [`SIMULATED_BLOCK_TIME_SECS`] instead
//!   of the chain's block-time hint.
//! - [`sanitize_chain`] uses saturating arithmetic where upstream relies on a prior bounds check.
//! - [`simulate_v1`] calls this module's [`sanitize_chain`].
//! - [`simulate_v1`] ignores `traceTransfers` and never attaches revm-inspectors'
//!   `TransferInspector`. Arc's EVM emits the EIP-7708 `Transfer` log (`0xffff…fffe`) for every
//!   native transfer under every spec, so the synthetic `0xeeee…eeee` log would double-count
//!   successful transfers and leave phantom logs for failed ones. Upstream skips the
//!   inspector only when Amsterdam is enabled and EIP-7708 is not disabled in revm, and Arc does
//!   neither: it has no Amsterdam yet and sets `amsterdam_eip7708_disabled`.
//!
//! # Maintenance
//!
//! On each reth upgrade, diff both upstream functions between the old and new tags and port the
//! changes here. Delete this module and its registration in `node.rs` once reth's `sanitize_chain`
//! accepts equal consecutive timestamps or lets the node supply the timestamp rule. The
//! `traceTransfers` difference stays for as long as Arc emits its own EIP-7708 logs.

use alloy_consensus::BlockHeader;
use alloy_evm::{
    overrides::{apply_block_overrides, apply_state_overrides, OverrideBlockHashes},
    precompiles::PrecompilesMap,
};
use alloy_primitives::{B256, U256};
use alloy_rpc_types_eth::{
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::StateOverride,
    BlockId, BlockOverrides,
};
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use reth_chainspec::{ChainSpecProvider, EthereumHardforks};
use reth_errors::RethError;
use reth_evm::{
    block::BlockExecutor,
    env::BlockEnvironment,
    execute::{BlockBuilder, BlockBuilderOutcome},
    ConfigureEvm, Evm,
};
use reth_primitives_traits::SealedHeader;
use reth_provider::StateProvider;
use reth_revm::{
    database::StateProviderDatabase,
    db::{bal::BalState, State},
};
use reth_rpc_eth_api::{
    helpers::{call::SimulatedBlocksResult, EthCall},
    AsEthApiError, FromEthApiError, RpcBlock, RpcConvert, RpcTxReq,
};
use reth_rpc_eth_types::{
    simulate::{self, EthSimulateError},
    EthApiError,
};
use revm::{
    context::Block,
    context_interface::{result::ExecutionResult, Cfg},
    primitives::hardfork::SpecId,
    Database,
};
use std::collections::BTreeMap;
use tracing::trace;

/// Name of the method this module serves.
pub const ETH_SIMULATE_V1: &str = "eth_simulateV1";

/// Seconds between consecutive simulated blocks whose timestamp the caller omits.
///
/// Arc produces blocks faster than once a second, so the next real block carries its parent's
/// timestamp or the following second.
const SIMULATED_BLOCK_TIME_SECS: u64 = 1;

/// `eth_simulateV1`, served under Arc's block-timestamp rule.
#[rpc(server, namespace = "eth")]
pub trait ArcSimulateApi<TxReq, B> {
    /// Executes transactions in simulated blocks on top of the requested state.
    #[method(name = "simulateV1")]
    async fn simulate_v1(
        &self,
        opts: SimulatePayload<TxReq>,
        block_number: Option<BlockId>,
    ) -> RpcResult<Vec<SimulatedBlock<B>>>;
}

/// Serves [`ArcSimulateApiServer`] over an `eth` API.
#[derive(Debug, Clone)]
pub struct ArcSimulate<Eth>(Eth);

impl<Eth> ArcSimulate<Eth> {
    pub fn new(eth_api: Eth) -> Self {
        Self(eth_api)
    }
}

#[async_trait::async_trait]
impl<Eth> ArcSimulateApiServer<RpcTxReq<Eth::NetworkTypes>, RpcBlock<Eth::NetworkTypes>>
    for ArcSimulate<Eth>
where
    Eth: EthCall + 'static,
{
    async fn simulate_v1(
        &self,
        opts: SimulatePayload<RpcTxReq<Eth::NetworkTypes>>,
        block_number: Option<BlockId>,
    ) -> RpcResult<Vec<SimulatedBlock<RpcBlock<Eth::NetworkTypes>>>> {
        trace!(target: "rpc::eth", ?block_number, "Serving eth_simulateV1");
        let _permit = self.0.tracing_task_guard().clone().acquire_owned().await;
        simulate_v1(&self.0, opts, block_number)
            .await
            .map_err(Into::into)
    }
}

/// Validates block ordering and fills number gaps with empty blocks, so every returned block has
/// explicit `number` and `time` overrides.
///
/// Block numbers must strictly increase; timestamps must not decrease. Omitted timestamps and those
/// of filler blocks step by [`SIMULATED_BLOCK_TIME_SECS`]. The total block count, fillers included,
/// may not exceed `max_simulate_blocks`.
fn sanitize_chain<TxReq, H>(
    blocks: Vec<SimBlock<TxReq>>,
    parent: &SealedHeader<H>,
    max_simulate_blocks: u64,
) -> Result<Vec<SimBlock<TxReq>>, EthApiError>
where
    H: BlockHeader,
{
    let mut out = Vec::with_capacity(blocks.len());
    let base_number = parent.number();
    let mut prev_number = base_number;
    let mut prev_timestamp = parent.timestamp();

    for mut block in blocks {
        let overrides = block
            .block_overrides
            .get_or_insert_with(BlockOverrides::default);

        // Default block number to prev + 1 if not specified.
        let target_number = if let Some(n) = overrides.number {
            u64::try_from(n).unwrap_or(u64::MAX)
        } else {
            let n = prev_number.saturating_add(1);
            overrides.number = Some(U256::from(n));
            n
        };

        if target_number <= prev_number {
            return Err(EthApiError::other(EthSimulateError::BlockNumberInvalid {
                got: target_number,
                parent: prev_number,
            }));
        }

        if target_number.saturating_sub(base_number) > max_simulate_blocks {
            return Err(EthApiError::other(EthSimulateError::TooManyBlocks));
        }

        // Insert empty filler blocks for any gap between prev_number and target_number.
        let gap = target_number.saturating_sub(prev_number);
        if gap > 1 {
            for i in 1..gap {
                let filler_number = prev_number.saturating_add(i);
                let filler_time = next_timestamp(prev_timestamp)?;
                out.push(SimBlock {
                    block_overrides: Some(BlockOverrides {
                        number: Some(U256::from(filler_number)),
                        time: Some(filler_time),
                        ..Default::default()
                    }),
                    state_overrides: None,
                    calls: Vec::new(),
                });
                prev_timestamp = filler_time;
            }
        }

        prev_number = target_number;
        // Default timestamp to prev + increment if not specified, otherwise validate ordering.
        let block_time = if let Some(t) = overrides.time {
            if t < prev_timestamp {
                return Err(EthApiError::other(
                    EthSimulateError::BlockTimestampInvalid {
                        got: t,
                        parent: prev_timestamp,
                    },
                ));
            }
            t
        } else {
            let t = next_timestamp(prev_timestamp)?;
            overrides.time = Some(t);
            t
        };
        prev_timestamp = block_time;

        out.push(block);
    }

    Ok(out)
}

/// Returns the default timestamp of the block after one at `prev`; errors on overflow.
fn next_timestamp(prev: u64) -> Result<u64, EthApiError> {
    prev.checked_add(SIMULATED_BLOCK_TIME_SECS).ok_or_else(|| {
        EthApiError::other(EthSimulateError::BlockTimestampInvalid {
            got: prev,
            parent: prev,
        })
    })
}

/// Executes an arbitrary number of transactions on top of the requested state, packed into
/// simulated blocks. Overrides can be provided.
async fn simulate_v1<Eth>(
    eth_api: &Eth,
    payload: SimulatePayload<RpcTxReq<<Eth::RpcConvert as RpcConvert>::Network>>,
    block: Option<BlockId>,
) -> SimulatedBlocksResult<Eth::NetworkTypes, Eth::Error>
where
    Eth: EthCall,
{
    if payload.block_state_calls.len() as u64 > eth_api.max_simulate_blocks() {
        return Err(EthApiError::other(EthSimulateError::TooManyBlocks).into());
    }

    let block = block.unwrap_or_default();

    let SimulatePayload {
        block_state_calls,
        // Not honoured, see the comment where the block is executed.
        trace_transfers: _,
        validation,
        return_full_transactions,
    } = payload;

    if block_state_calls.is_empty() {
        return Err(EthApiError::InvalidParams(String::from("calls are empty.")).into());
    }

    let permit = eth_api
        .acquire_owned_blocking_io()
        .await
        .map_err(|_| EthApiError::InternalEthError)?;

    let base_block = eth_api
        .recovered_block(block)
        .await?
        .ok_or_else(|| EthApiError::other(EthSimulateError::BlockNotFound { block }))?;
    let parent = base_block.sealed_header().clone();
    let max_simulate_blocks = eth_api.max_simulate_blocks();
    // Load the state of the block resolved above: resolving a tag such as `latest` again
    // could return a newer block than `parent`.
    let state_at = if block.is_pending() {
        block
    } else {
        parent.hash().into()
    };

    eth_api
        .spawn_with_state_at_block(state_at, move |this, db| {
            let _permit = permit;
            let state_provider = db.database.into_inner();
            let mut db = State::builder()
                .with_database(StateProviderDatabase::new(&state_provider))
                .with_bundle_update()
                .build();
            let mut parent = parent;

            let block_state_calls =
                sanitize_chain(block_state_calls, &parent, max_simulate_blocks)?;

            let mut blocks: Vec<SimulatedBlock<RpcBlock<Eth::NetworkTypes>>> =
                Vec::with_capacity(block_state_calls.len());

            let call_gas_limit = this.call_gas_limit();
            let mut remaining_call_gas_limit = (call_gas_limit > 0).then_some(call_gas_limit);

            for block in block_state_calls {
                let SimBlock {
                    block_overrides,
                    state_overrides,
                    calls,
                } = block;

                let attributes = this
                    .pending_env_builder()
                    .pending_env_attributes(&parent, block_overrides.as_ref())
                    .map_err(Eth::Error::from_eth_err)?;

                let mut evm_env = this
                    .evm_config()
                    .next_evm_env(&parent, &attributes)
                    .map_err(RethError::other)
                    .map_err(Eth::Error::from_eth_err)?;

                // Always disable EIP-3607
                evm_env.cfg_env.disable_eip3607 = true;

                // EIP-7825's transaction gas cap is only active with Amsterdam's
                // regular/state-gas accounting, and only in validation mode. Without
                // validation the whole gas limit is execution gas.
                if !validation || !evm_env.cfg_env.is_amsterdam_eip8037_enabled() {
                    evm_env.cfg_env.tx_gas_limit_cap = Some(u64::MAX);
                }

                if !validation {
                    // If not explicitly required, we disable nonce check <https://github.com/paradigmxyz/reth/issues/16108>
                    evm_env.cfg_env.disable_nonce_check = true;
                    evm_env.cfg_env.disable_base_fee = true;
                    evm_env.block_env.inner_mut().basefee = 0;
                }

                // Set prevrandao to zero for simulated blocks by default,
                // matching spec behavior where MixDigest is zero-initialized.
                // If user provides an override, it will be applied by apply_block_overrides.
                evm_env.block_env.inner_mut().prevrandao = Some(B256::ZERO);
                if !this
                    .provider()
                    .chain_spec()
                    .is_paris_active_at_block(evm_env.block_env.number().saturating_to())
                {
                    evm_env.block_env.inner_mut().difficulty = parent.difficulty();
                }

                if let Some(block_overrides) = block_overrides {
                    // ensure we don't allow uncapped gas limit per block
                    if let Some(gas_limit_override) = block_overrides.gas_limit
                        && gas_limit_override > evm_env.block_env.gas_limit()
                        && gas_limit_override > this.call_gas_limit()
                    {
                        return Err(EthApiError::other(EthSimulateError::GasLimitReached).into());
                    }
                    apply_block_overrides(block_overrides, &mut db, evm_env.block_env.inner_mut());
                }
                if let Some(ref state_overrides) = state_overrides {
                    apply_state_overrides(state_overrides.clone(), &mut db)
                        .map_err(Eth::Error::from_eth_err)?;
                }

                let chain_id = evm_env.cfg_env.chain_id;

                // Each simulated block needs its own BAL, including when crossing Amsterdam.
                if this
                    .provider()
                    .chain_spec()
                    .is_amsterdam_active_at_timestamp(evm_env.block_env.timestamp().saturating_to())
                {
                    db.bal_state = BalState::new().with_bal_builder();
                }

                let ctx = this
                    .evm_config()
                    .context_for_next_block(&parent, attributes)
                    .map_err(RethError::other)
                    .map_err(Eth::Error::from_eth_err)?;
                let map_err = |e: EthApiError| -> Eth::Error {
                    match e.as_simulate_error() {
                        Some(sim_err) => Eth::Error::from_eth_err(EthApiError::other(sim_err)),
                        None => Eth::Error::from_eth_err(e),
                    }
                };

                // `traceTransfers` is deliberately not honoured: Arc's EVM already emits an EIP-7708
                // `Transfer` log for every native transfer, under every spec, and rolls it back when
                // the transfer fails. Attaching revm-inspectors' `TransferInspector` would add a second,
                // synthetic `0xeeee…eeee` log: double-counting every successful transfer, and leaving a
                // phantom log for failed ones (the inspector writes it before the frame checkpoint).
                let evm = this.evm_config().evm_with_env(&mut db, evm_env);
                let (result, results) = execute_simulated_block(
                    &this,
                    this.evm_config().create_block_builder(evm, &parent, ctx),
                    state_overrides.as_ref(),
                    &*state_provider,
                    calls,
                    &mut remaining_call_gas_limit,
                    chain_id,
                )
                .map_err(map_err)?;

                let simulated_header = result.block.clone_sealed_header();
                db.override_block_hashes(BTreeMap::from([(
                    simulated_header.number(),
                    simulated_header.hash(),
                )]));
                parent = simulated_header;

                let block = simulate::build_simulated_block::<Eth::Error, _>(
                    result.block,
                    results,
                    return_full_transactions.into(),
                    this.converter(),
                )?;

                blocks.push(block);
            }

            Ok(blocks)
        })
        .await
}

/// A simulated block built by `B`, and each call's result.
type SimulatedBlockOutput<B> = (
    BlockBuilderOutcome<<B as BlockBuilder>::Primitives>,
    Vec<
        ExecutionResult<<<<B as BlockBuilder>::Executor as BlockExecutor>::Evm as Evm>::HaltReason>,
    >,
);

/// Applies the precompile moves in `state_overrides`, then executes `calls` in `builder`'s block.
///
/// Returns the built block and each call's result.
fn execute_simulated_block<Eth, B>(
    eth_api: &Eth,
    mut builder: B,
    state_overrides: Option<&StateOverride>,
    state_provider: impl StateProvider,
    calls: Vec<RpcTxReq<<Eth::RpcConvert as RpcConvert>::Network>>,
    remaining_call_gas_limit: &mut Option<u64>,
    chain_id: u64,
) -> Result<SimulatedBlockOutput<B>, EthApiError>
where
    Eth: EthCall,
    B: BlockBuilder<
        Primitives = <Eth::RpcConvert as RpcConvert>::Primitives,
        Executor: BlockExecutor<
            Evm: Evm<
                Precompiles = PrecompilesMap,
                DB: Database<Error: Into<EthApiError>>,
                Spec: Into<SpecId>,
            >,
        >,
    >,
{
    if let Some(state_overrides) = state_overrides {
        simulate::apply_precompile_overrides(state_overrides, builder.evm_mut().precompiles_mut())
            .map_err(EthApiError::other)?;
    }

    simulate::execute_transactions(
        builder,
        state_provider,
        calls,
        remaining_call_gas_limit,
        chain_id,
        eth_api.compute_state_root_for_eth_simulate(),
        eth_api.converter(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;

    type Block = SimBlock<()>;

    const PARENT_NUMBER: u64 = 10;
    const PARENT_TIME: u64 = 1_000;

    fn parent() -> SealedHeader<Header> {
        SealedHeader::new(
            Header {
                number: PARENT_NUMBER,
                timestamp: PARENT_TIME,
                ..Default::default()
            },
            B256::ZERO,
        )
    }

    fn block(number: Option<u64>, time: Option<u64>) -> Block {
        SimBlock {
            block_overrides: Some(BlockOverrides {
                number: number.map(U256::from),
                time,
                ..Default::default()
            }),
            state_overrides: None,
            calls: Vec::new(),
        }
    }

    /// Returns the `(number, time)` of each sanitized block.
    fn sanitize(blocks: Vec<Block>) -> Result<Vec<(u64, u64)>, EthApiError> {
        Ok(sanitize_chain(blocks, &parent(), 256)?
            .into_iter()
            .map(|block| {
                let overrides = block
                    .block_overrides
                    .expect("sanitized blocks carry overrides");
                let number = overrides.number.expect("sanitized blocks carry a number");
                let time = overrides.time.expect("sanitized blocks carry a time");
                (number.to::<u64>(), time)
            })
            .collect())
    }

    /// Asserts `result` fails with the JSON-RPC error a caller receives for `expected`.
    fn assert_rejected(result: Result<Vec<(u64, u64)>, EthApiError>, expected: EthSimulateError) {
        let err: jsonrpsee::types::ErrorObject<'static> =
            result.expect_err("chain must be rejected").into();
        assert_eq!(
            (err.code(), err.message()),
            (expected.error_code(), expected.to_string().as_str())
        );
    }

    fn assert_timestamp_invalid(
        result: Result<Vec<(u64, u64)>, EthApiError>,
        got: u64,
        parent: u64,
    ) {
        assert_rejected(
            result,
            EthSimulateError::BlockTimestampInvalid { got, parent },
        );
    }

    #[test]
    fn accepts_timestamp_equal_to_parent() {
        let blocks = sanitize(vec![block(None, Some(PARENT_TIME))]).unwrap();
        assert_eq!(blocks, vec![(PARENT_NUMBER + 1, PARENT_TIME)]);
    }

    #[test]
    fn accepts_timestamp_equal_to_previous_simulated_block() {
        let blocks = sanitize(vec![
            block(None, Some(PARENT_TIME + 3)),
            block(None, Some(PARENT_TIME + 3)),
        ])
        .unwrap();
        assert_eq!(
            blocks,
            vec![
                (PARENT_NUMBER + 1, PARENT_TIME + 3),
                (PARENT_NUMBER + 2, PARENT_TIME + 3),
            ]
        );
    }

    #[test]
    fn rejects_timestamp_before_parent() {
        assert_timestamp_invalid(
            sanitize(vec![block(None, Some(PARENT_TIME - 1))]),
            PARENT_TIME - 1,
            PARENT_TIME,
        );
    }

    #[test]
    fn rejects_timestamp_before_previous_simulated_block() {
        assert_timestamp_invalid(
            sanitize(vec![
                block(None, Some(PARENT_TIME + 5)),
                block(None, Some(PARENT_TIME + 4)),
            ]),
            PARENT_TIME + 4,
            PARENT_TIME + 5,
        );
    }

    #[test]
    fn omitted_timestamps_step_one_second() {
        let blocks = sanitize(vec![block(None, None), block(None, None)]).unwrap();
        assert_eq!(
            blocks,
            vec![
                (PARENT_NUMBER + 1, PARENT_TIME + 1),
                (PARENT_NUMBER + 2, PARENT_TIME + 2),
            ]
        );
    }

    #[test]
    fn filler_blocks_step_one_second() {
        let blocks = sanitize(vec![block(Some(PARENT_NUMBER + 3), None)]).unwrap();
        assert_eq!(
            blocks,
            vec![
                (PARENT_NUMBER + 1, PARENT_TIME + 1),
                (PARENT_NUMBER + 2, PARENT_TIME + 2),
                (PARENT_NUMBER + 3, PARENT_TIME + 3),
            ]
        );
    }

    #[test]
    fn rejects_non_increasing_block_number() {
        assert_rejected(
            sanitize(vec![block(Some(PARENT_NUMBER), None)]),
            EthSimulateError::BlockNumberInvalid {
                got: PARENT_NUMBER,
                parent: PARENT_NUMBER,
            },
        );
    }

    #[test]
    fn rejects_chain_longer_than_cap() {
        let result = sanitize_chain(vec![block(Some(PARENT_NUMBER + 3), None)], &parent(), 2)
            .map(|blocks| vec![(0, 0); blocks.len()]);
        assert_rejected(result, EthSimulateError::TooManyBlocks);
    }

    #[test]
    fn rejects_timestamp_overflow() {
        assert_timestamp_invalid(
            sanitize(vec![block(None, Some(u64::MAX)), block(None, None)]),
            u64::MAX,
            u64::MAX,
        );
    }
}

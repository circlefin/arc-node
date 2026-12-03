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

extern crate alloc;

use alloc::sync::Arc;
use alloy_evm::{block::BlockExecutorFactory, eth::EthBlockExecutorFactory, EvmFactory};
use alloy_primitives::{Bytes, U256};
use arc_consensus_types::header::{
    ArcHeader, ArcHeaderFieldsV1, ArcHeaderVersion, EncryptedApsStateRoot,
};
use arc_consensus_types::validator_registry::VALIDATOR_REGISTRY_ADDRESS;
use arc_consensus_types::{Address, ForkVersion};
use arc_execution_config::{
    chainspec::{ArcChainSpec, HeaderVersionProvider, StockHeaderChainSpec},
    gas_fee::encode_base_fee_to_bytes,
};
use arc_primitives::{ArcBlock, ArcReceipt, ArcTxEnvelope};
use reth_ethereum::evm::EthBlockAssembler;
use reth_ethereum::provider::StateProvider;
use reth_evm::execute::{BlockAssembler, BlockAssemblerInput, BlockExecutionError};
use reth_primitives_traits::SealedHeader;
use reth_revm::database::StateProviderDatabase;
use reth_revm::db::State;
use revm::context::{Block as RevmBlockContext, BlockEnv};
use revm::primitives::hardfork::SpecId;
use revm_primitives::B256;

use crate::evm::{ArcBlockExecutionCtx, ArcEvmFactory};
use crate::receipt::ArcReceiptBuilder;
use arc_precompiles::system_accounting::{
    compute_gas_values_storage_slot, unpack_gas_values_from_storage, SYSTEM_ACCOUNTING_ADDRESS,
};

use crate::validator_set::{validator_set_hash, ValidatorSetReadError};

const ERR_BLOCK_NUMBER_CONVERSION_FAILED: &str = "Failed to convert block number to u64";

/// Nanoseconds in a second, the scale between the execution and consensus timestamps.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// The stock-context factory shape that `EthBlockAssembler` accepts.
type StockBlockExecutorFactory =
    EthBlockExecutorFactory<ArcReceiptBuilder, Arc<StockHeaderChainSpec>, ArcEvmFactory>;

#[derive(Debug, Clone)]
pub struct ArcBlockAssembler {
    chain_spec: Arc<ArcChainSpec>,
}

impl ArcBlockAssembler {
    pub fn new(chain_spec: Arc<ArcChainSpec>) -> Self {
        Self { chain_spec }
    }
}

/// Encode `nextBaseFee` into header extra_data from the bundle or provider.
/// `Some` uses the bundle slot; `None` falls back to the provider (`simulate`/
/// `eth_call`, or an unchanged ring-buffer slot omitted from the diff). A zero
/// `nextBaseFee` or a missing provider slot leaves extra_data empty. Provider
/// errors fail assembly.
fn extra_data_from_gas_values<E>(
    block_number: u64,
    bundle_slot: Option<U256>,
    provider_read: impl FnOnce() -> Result<Option<U256>, E>,
) -> Result<Bytes, BlockExecutionError>
where
    E: core::error::Error + Send + Sync + 'static,
{
    let value = match bundle_slot {
        Some(value) => value,
        None => {
            let value = provider_read().map_err(|error| {
                tracing::error!(
                    error = %error,
                    block_number,
                    "SystemAccounting storage read failed while assembling extra_data"
                );
                BlockExecutionError::other(error)
            })?;
            match value {
                Some(value) => value,
                None => return Ok(Bytes::new()),
            }
        }
    };

    let gas_values = unpack_gas_values_from_storage(B256::from(value));
    if gas_values.nextBaseFee == 0 {
        tracing::warn!(
            block_number,
            "nextBaseFee is 0 while assembling extra_data; leaving extra_data empty"
        );
        return Ok(Bytes::new());
    }
    Ok(encode_base_fee_to_bytes(gas_values.nextBaseFee))
}

impl<F> BlockAssembler<F> for ArcBlockAssembler
where
    F: for<'a> BlockExecutorFactory<
        EvmFactory = ArcEvmFactory,
        ExecutionCtx<'a> = ArcBlockExecutionCtx<'a>,
        Transaction = ArcTxEnvelope,
        Receipt = ArcReceipt,
        EvmFactory: EvmFactory<Spec = SpecId, BlockEnv = BlockEnv>,
    >,
{
    type Block = ArcBlock;

    fn assemble_block(
        &self,
        mut input: BlockAssemblerInput<'_, '_, F, <Self::Block as reth_node_api::Block>::Header>,
    ) -> Result<Self::Block, BlockExecutionError> {
        let assembler = EthBlockAssembler::new(self.chain_spec.clone());

        // Stamp the system-accounting next base fee into the header extra_data.
        apply_next_base_fee_extra_data(&mut input)?;

        // Compute `next_block_validator_set_hash` before the inner assembler consumes `evm_env`.
        // The registry's active set is read on this block's post-execution state: the bundle
        // changes over the parent. `None` for a Legacy build.
        let next_validator_set_hash = match self.chain_spec.expected_header_version() {
            Some(ArcHeaderVersion::V1) => {
                // Gate on the parent provider, not the merged bundle. A pending-block seal has a
                // `NoopProvider` parent but keeps the block bundle, so a pool tx touching the
                // registry would leave the proxy in the bundle without its storage, and a
                // merged-state gate would wrongly pass. A provider without the registry stamps zero;
                // canonical building finds it and computes the hash.
                let registry_in_parent = input
                    .state_provider
                    .basic_account(&VALIDATOR_REGISTRY_ADDRESS)
                    .map_err(BlockExecutionError::other)?
                    .is_some_and(|account| account.bytecode_hash.is_some());

                let read = if registry_in_parent {
                    let state = State::builder()
                        .with_database(StateProviderDatabase::new(
                            input.state_provider.into_evm_state_provider(),
                        ))
                        .with_bundle_prestate(input.bundle_state.clone())
                        .with_bundle_update()
                        .build();
                    let factory = ArcEvmFactory::new(self.chain_spec.clone());
                    validator_set_hash(&factory, state, input.evm_env.clone())
                } else {
                    Err(ValidatorSetReadError::RegistryAbsent)
                };
                Some(stamp_or_abort(read)?)
            }
            None => None,
        };

        // Every standard header field stays reth's to compute, so hand `EthBlockAssembler` the
        // stock view of the parent and widen its result. This is the only place a header variant
        // is chosen.
        let parent = SealedHeader::new(input.parent.inner().clone(), input.parent.hash());
        let block = assembler.assemble_block(
            BlockAssemblerInput::<StockBlockExecutorFactory, _>::new(
                input.evm_env,
                input.execution_ctx.inner,
                &parent,
                input.transactions,
                input.output,
                input.bundle_state,
                input.state_provider,
                input.state_root,
                input.block_access_list_hash,
            ),
            None,
            None,
            None,
        )?;

        // The same method the payload validator reads, so a producer cannot stamp a layout the
        // validator rejects. `next_validator_set_hash` is `Some` exactly for a V1 build.
        Ok(match next_validator_set_hash {
            None => block.map_header(ArcHeader::Legacy),
            Some(hash) => block.map_header(move |header| {
                let fields = derived_v1_fields(&header, hash);
                ArcHeader::v1(header, fields)
            }),
        })
    }
}

/// Reads the system-accounting next base fee for this block from post-execution state and writes
/// it into the header `extra_data`. Split out of `assemble_block` to keep that method's control
/// flow flat. This block's own writes (`bundle_state`) win over the parent state, which is read
/// from the provider only when the slot is untouched.
fn apply_next_base_fee_extra_data<F, H>(
    input: &mut BlockAssemblerInput<'_, '_, F, H>,
) -> Result<(), BlockExecutionError>
where
    F: for<'a> BlockExecutorFactory<
        EvmFactory = ArcEvmFactory,
        ExecutionCtx<'a> = ArcBlockExecutionCtx<'a>,
        Transaction = ArcTxEnvelope,
        Receipt = ArcReceipt,
        EvmFactory: EvmFactory<Spec = SpecId, BlockEnv = BlockEnv>,
    >,
{
    let block_number: u64 = input
        .evm_env
        .block_env()
        .number()
        .try_into()
        .map_err(|err| {
            tracing::error!(error = %err, "Failed to convert block number to u64");
            BlockExecutionError::msg(ERR_BLOCK_NUMBER_CONVERSION_FAILED)
        })?;

    let slot = compute_gas_values_storage_slot(block_number);
    let bundle_slot = input
        .bundle_state
        .account(&SYSTEM_ACCOUNTING_ADDRESS)
        .and_then(|account| account.storage_slot(slot.into()));

    input.execution_ctx.inner.extra_data =
        extra_data_from_gas_values(block_number, bundle_slot, || {
            input
                .state_provider
                .storage(SYSTEM_ACCOUNTING_ADDRESS, slot)
        })?;
    Ok(())
}

/// Maps a `validator_set_hash` read to the value the V1 header stamps, or aborts the build.
///
/// A missing registry (a stateless or pending-block seal, or a parent without the registry) stamps
/// zero: there is no set to commit. Every other error aborts the seal, so a proposer never stamps a
/// hash it could not compute.
fn stamp_or_abort(read: Result<B256, ValidatorSetReadError>) -> Result<B256, BlockExecutionError> {
    match read {
        Ok(hash) => Ok(hash),
        Err(ValidatorSetReadError::RegistryAbsent) => Ok(B256::ZERO),
        Err(err) => Err(BlockExecutionError::other(err)),
    }
}

/// The Arc commitments the execution layer derives: height, nanosecond timestamp, and the
/// next-block validator set hash (computed by the caller). The payload builder stamps `proposer`
/// (`stamp_arc_header_fields`) afterward. `fork_id` and `encrypted_aps_state_root` stay zero.
///
// TODO: stamp `fork_id`, which the block hash commits to, once its source is wired.
fn derived_v1_fields(
    header: &alloy_consensus::Header,
    next_block_validator_set_hash: B256,
) -> ArcHeaderFieldsV1 {
    ArcHeaderFieldsV1 {
        height: header.number,
        fork_id: ForkVersion::default(),
        timestamp_nanos: header
            .timestamp
            .checked_mul(NANOS_PER_SECOND)
            .expect("block timestamp overflows nanoseconds"),
        proposer: Address::ZERO,
        encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
        next_block_validator_set_hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use alloy_consensus::Header;
    use alloy_primitives::address;
    use arc_execution_config::chainspec::LOCAL_DEV;
    use arc_shared::assertions::{assert_err_matches, assert_ok};
    use thiserror::Error;

    #[derive(Debug, Error)]
    #[error("provider I/O failed")]
    struct ProviderIoError;

    fn pack_gas_values_slot(gas_used: u64, gas_used_smoothed: u64, next_base_fee: u64) -> U256 {
        let mut slot = [0u8; 32];
        slot[24..32].copy_from_slice(&gas_used.to_be_bytes());
        slot[16..24].copy_from_slice(&gas_used_smoothed.to_be_bytes());
        slot[8..16].copy_from_slice(&next_base_fee.to_be_bytes());
        U256::from_be_slice(&slot)
    }

    fn unused_provider() -> Result<Option<U256>, ProviderIoError> {
        panic!("provider should not be called when the bundle slot is present");
    }

    #[test]
    fn block_assembler_creation() {
        let chain_spec = LOCAL_DEV.clone();
        let assembler = ArcBlockAssembler::new(chain_spec.clone());

        // Verify the inner assembler's chain_spec points to the same
        assert!(Arc::ptr_eq(&assembler.chain_spec, &chain_spec));
    }

    #[test]
    fn extra_data_uses_bundle_slot_without_provider() {
        let extra =
            extra_data_from_gas_values(1, Some(pack_gas_values_slot(10, 11, 42)), unused_provider)
                .expect("bundle slot must encode extra_data");
        assert_eq!(extra, encode_base_fee_to_bytes(42));
    }

    #[test]
    fn extra_data_stays_empty_when_next_base_fee_is_zero() {
        let extra =
            extra_data_from_gas_values(1, Some(pack_gas_values_slot(0, 0, 0)), unused_provider)
                .expect("zero nextBaseFee must still assemble");
        assert!(extra.is_empty());
    }

    #[test]
    fn extra_data_falls_back_to_provider_slot() {
        let extra = extra_data_from_gas_values(7, None, || {
            Ok::<_, ProviderIoError>(Some(pack_gas_values_slot(1, 2, 99)))
        })
        .expect("provider slot must encode extra_data");
        assert_eq!(extra, encode_base_fee_to_bytes(99));
    }

    #[test]
    fn extra_data_propagates_provider_error() {
        let err = extra_data_from_gas_values(3, None, || Err(ProviderIoError))
            .expect_err("provider error must fail assembly");
        let msg = err.to_string();
        assert!(
            msg.contains("provider I/O failed"),
            "assembly error should preserve the provider error, got {msg}"
        );
    }

    #[test]
    fn extra_data_stays_empty_when_slot_absent() {
        let extra = extra_data_from_gas_values(4, None, || Ok::<_, ProviderIoError>(None))
            .expect("absent slot must still assemble");
        assert!(extra.is_empty());
    }

    #[test]
    fn derived_v1_fields_agree_with_the_standard_header() {
        let header = Header {
            number: 42,
            timestamp: 1_800_000_000,
            beneficiary: address!("0x000000000000000000000000000000000000c0de"),
            ..Header::default()
        };
        let validator_set_hash = B256::repeat_byte(0xab);

        let fields = derived_v1_fields(&header, validator_set_hash);

        assert_eq!(fields.height, header.number);
        assert_eq!(fields.timestamp_nanos, 1_800_000_000_000_000_000);
        assert_eq!(fields.next_block_validator_set_hash, validator_set_hash);

        // The derive step leaves the proposer zero; stamp_arc_header_fields stamps the real one
        // later. Reading it off the fee recipient would have given the beneficiary above.
        assert_eq!(fields.proposer, Address::ZERO);
        assert_eq!(fields.fork_id, ForkVersion::default());
        assert_eq!(fields.encrypted_aps_state_root, EncryptedApsStateRoot::ZERO);
    }

    // These pin which read outcomes stamp a value, which stamp zero, and which abort the build. What
    // each registry state yields is pinned in `crate::validator_set` tests; these map those outcomes
    // to the V1 stamp.

    #[test]
    fn a_registry_read_stamps_the_set_hash() {
        let hash = B256::repeat_byte(0x11);

        assert_eq!(assert_ok!(stamp_or_abort(Ok(hash))), hash);
    }

    #[test]
    fn missing_registry_stamps_zero() {
        let stamped = assert_ok!(stamp_or_abort(Err(ValidatorSetReadError::RegistryAbsent)));

        assert_eq!(stamped, B256::ZERO);
    }

    #[test]
    fn reverting_registry_aborts_the_build() {
        let reverted = ValidatorSetReadError::Reverted(alloy_primitives::Bytes::new());

        assert_err_matches!(
            stamp_or_abort(Err(reverted)),
            BlockExecutionError::Internal(_),
            "a reverting registry must abort the seal, not stamp zero"
        );
    }
}

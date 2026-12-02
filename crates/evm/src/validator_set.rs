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

//! Compute the V1 header's `next_block_validator_set_hash` from execution state.

use alloy_evm::{Database, Evm, EvmEnv, EvmFactory as _};
use alloy_primitives::{Address, Bytes, B256, KECCAK256_EMPTY};
use alloy_sol_types::SolCall;
use arc_consensus_types::validator_registry::{
    abi_decode_validator_set, getActiveValidatorSetCall, ValidatorSetDecodeError,
    VALIDATOR_REGISTRY_ADDRESS,
};
use arc_consensus_types::ValidatorSet;
use revm::context::result::ExecutionResult;
// `alloy_evm::Database` bounds the DB type, but `basic` is defined on `revm::Database`, its
// supertrait, so it must be in scope too.
use revm::Database as _;

use crate::ArcEvmFactory;

/// Reading the registry's active validator set failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ValidatorSetReadError {
    /// `getActiveValidatorSet` reverted. Empty-but-successful output is [`Self::Decode`] instead.
    #[error("getActiveValidatorSet reverted: {0}")]
    Reverted(Bytes),
    /// `getActiveValidatorSet` halted, for example out of gas.
    #[error("getActiveValidatorSet halted: {0}")]
    Halted(String),
    #[error(transparent)]
    Decode(#[from] ValidatorSetDecodeError),
    /// A read-only seal over a state without the registry (for example `eth_simulateV1`) hits this;
    /// canonical payload building never does.
    #[error("validator registry is not deployed in this state")]
    RegistryAbsent,
    /// A local fault, not a property of the block.
    #[error("evm database error reading the validator registry")]
    Database(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A local fault, not a property of the block.
    #[error("evm error running getActiveValidatorSet")]
    Evm(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// A V1 header's `next_block_validator_set_hash` disagrees with the set read on the block's
/// post-execution state.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("next-block validator set hash mismatch: header carries {actual}, state yields {expected}")]
pub(crate) struct NextValidatorSetHashMismatch {
    /// The hash the block's own post-execution registry state yields.
    pub(crate) expected: B256,
    /// The hash the header carries.
    pub(crate) actual: B256,
}

/// The registry's active validator set read on `evm`'s current state.
///
/// Runs `getActiveValidatorSet()` from the zero address against [`VALIDATOR_REGISTRY_ADDRESS`] under
/// the system-call gas cap, does not commit, and decodes with [`abi_decode_validator_set`]. The
/// executor uses this to recheck an imported block's header commitment against the block's own
/// post-execution state, so the registry read sees the same state the state root commits to.
pub(crate) fn active_validator_set_on_evm<E>(
    evm: &mut E,
) -> Result<ValidatorSet, ValidatorSetReadError>
where
    E: Evm,
{
    // A `CALL` to an address with no code succeeds and returns empty output, which then fails to
    // decode. Distinguish that: if the registry is not deployed here, report `RegistryAbsent` so the
    // caller can tell a stateless seal (eth_simulateV1) apart from a corrupt return.
    let registry_deployed = evm
        .db_mut()
        .basic(VALIDATOR_REGISTRY_ADDRESS)
        .map_err(|err| ValidatorSetReadError::Database(Box::new(err)))?
        .is_some_and(|account| account.code_hash != KECCAK256_EMPTY);
    if !registry_deployed {
        return Err(ValidatorSetReadError::RegistryAbsent);
    }

    let calldata = Bytes::from(getActiveValidatorSetCall {}.abi_encode());
    let result = evm
        .transact_system_call(Address::ZERO, VALIDATOR_REGISTRY_ADDRESS, calldata)
        .map_err(|err| ValidatorSetReadError::Evm(Box::new(err)))?
        .result;

    let output = match result {
        ExecutionResult::Success { output, .. } => output.into_data(),
        ExecutionResult::Revert { output, .. } => {
            return Err(ValidatorSetReadError::Reverted(output));
        }
        ExecutionResult::Halt { reason, .. } => {
            return Err(ValidatorSetReadError::Halted(format!("{reason:?}")));
        }
    };
    Ok(abi_decode_validator_set(&output)?.set)
}

/// [`ValidatorSet::hash`] of the registry's active validator set read on `db`, the state after a
/// block executes: the commitment the V1 header carries in `next_block_validator_set_hash`.
///
/// Creates a fresh EVM over `db` with `evm_env`'s hardfork flags. The block assembler stamps this on
/// build.
pub(crate) fn validator_set_hash<DB>(
    evm_factory: &ArcEvmFactory,
    db: DB,
    evm_env: EvmEnv,
) -> Result<B256, ValidatorSetReadError>
where
    DB: Database,
{
    let mut evm = evm_factory.create_evm(db, evm_env);
    Ok(active_validator_set_on_evm(&mut evm)?.hash())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;
    use arc_consensus_types::validator_registry::test_utils::{
        active, constant_return_code, encode_validators, MALFORMED_PK, VALID_PK_A, VALID_PK_B,
    };
    use arc_execution_config::chainspec::LOCAL_DEV;
    use arc_shared::assertions::{assert_err_matches, assert_ok};
    use reth_chainspec::EthChainSpec;
    use reth_evm::EvmEnv;
    use revm::context::{BlockEnv, CfgEnv};
    use revm::database::InMemoryDB;
    use revm::database_interface::DBErrorMarker;
    use revm::primitives::hardfork::SpecId;
    use revm::primitives::{StorageKey, StorageValue};
    use revm::state::{AccountInfo, Bytecode};

    /// EVM runtime code that reverts with empty data (`PUSH1 0 PUSH1 0 REVERT`).
    fn revert_code() -> Vec<u8> {
        vec![0x60, 0x00, 0x60, 0x00, 0xfd]
    }

    /// A DB whose only account is `VALIDATOR_REGISTRY_ADDRESS` running `code`.
    fn db_with_registry_code(code: Vec<u8>) -> InMemoryDB {
        let mut db = InMemoryDB::default();
        let code_bytes = Bytes::from(code);
        db.insert_account_info(
            VALIDATOR_REGISTRY_ADDRESS,
            AccountInfo {
                balance: alloy_primitives::U256::ZERO,
                nonce: 0,
                code_hash: keccak256(&code_bytes),
                code: Some(Bytecode::new_raw(code_bytes)),
                account_id: None,
            },
        );
        db
    }

    /// The read error of [`FailingDb`].
    #[derive(Debug, thiserror::Error)]
    #[error("disk read failed")]
    struct DiskReadFailed;

    impl DBErrorMarker for DiskReadFailed {}

    /// A DB whose every read fails, standing in for a local storage fault.
    #[derive(Debug)]
    struct FailingDb;

    impl revm::Database for FailingDb {
        type Error = DiskReadFailed;

        fn basic(&mut self, _address: Address) -> Result<Option<AccountInfo>, Self::Error> {
            Err(DiskReadFailed)
        }

        fn code_by_hash(&mut self, _code_hash: B256) -> Result<Bytecode, Self::Error> {
            Err(DiskReadFailed)
        }

        fn storage(
            &mut self,
            _address: Address,
            _index: StorageKey,
        ) -> Result<StorageValue, Self::Error> {
            Err(DiskReadFailed)
        }

        fn block_hash(&mut self, _number: u64) -> Result<B256, Self::Error> {
            Err(DiskReadFailed)
        }
    }

    fn localdev_factory_and_env() -> (ArcEvmFactory, EvmEnv) {
        let chain_spec = LOCAL_DEV.clone();
        let cfg_env = CfgEnv::new()
            .with_chain_id(chain_spec.chain_id())
            .with_spec_and_mainnet_gas_params(SpecId::PRAGUE);
        let evm_env = EvmEnv {
            cfg_env,
            block_env: BlockEnv::default(),
        };
        (ArcEvmFactory::new(chain_spec), evm_env)
    }

    #[test]
    fn hashes_the_active_set_the_registry_returns() {
        let blob = encode_validators(vec![active(VALID_PK_A, 10), active(VALID_PK_B, 20)]);
        let expected = assert_ok!(abi_decode_validator_set(&blob)).set.hash();

        let db = db_with_registry_code(constant_return_code(&blob));
        let (factory, evm_env) = localdev_factory_and_env();

        assert_eq!(
            assert_ok!(validator_set_hash(&factory, db, evm_env)),
            expected
        );
    }

    #[test]
    fn skips_malformed_key_and_hashes_the_survivors() {
        // The registry returns three validators, the middle one malformed.
        let returned = encode_validators(vec![
            active(VALID_PK_A, 10),
            active(MALFORMED_PK, 10),
            active(VALID_PK_B, 10),
        ]);
        // The survivors are exactly the two valid ones.
        let survivors = encode_validators(vec![active(VALID_PK_A, 10), active(VALID_PK_B, 10)]);
        let expected = assert_ok!(abi_decode_validator_set(&survivors)).set.hash();

        let db = db_with_registry_code(constant_return_code(&returned));
        let (factory, evm_env) = localdev_factory_and_env();

        assert_eq!(
            assert_ok!(validator_set_hash(&factory, db, evm_env)),
            expected
        );
    }

    #[test]
    fn empty_active_set_is_empty_set_error() {
        let db = db_with_registry_code(constant_return_code(&encode_validators(vec![])));
        let (factory, evm_env) = localdev_factory_and_env();

        assert_err_matches!(
            validator_set_hash(&factory, db, evm_env),
            ValidatorSetReadError::Decode(ValidatorSetDecodeError::Empty { skipped })
                if skipped.is_empty()
        );
    }

    #[test]
    fn only_malformed_keys_is_empty_set_error() {
        let db = db_with_registry_code(constant_return_code(&encode_validators(vec![active(
            MALFORMED_PK,
            10,
        )])));
        let (factory, evm_env) = localdev_factory_and_env();

        assert_err_matches!(
            validator_set_hash(&factory, db, evm_env),
            ValidatorSetReadError::Decode(ValidatorSetDecodeError::Empty { skipped })
                if skipped.len() == 1
        );
    }

    #[test]
    fn reverting_registry_is_reverted() {
        let db = db_with_registry_code(revert_code());
        let (factory, evm_env) = localdev_factory_and_env();

        assert_err_matches!(
            validator_set_hash(&factory, db, evm_env),
            ValidatorSetReadError::Reverted(output) if output.is_empty()
        );
    }

    #[test]
    fn undeployed_registry_is_registry_absent() {
        // No registry account at all: a call would succeed with empty output and fail to decode.
        // The gate reports `RegistryAbsent` instead, which the assembler treats as "no set to
        // commit" for stateless seals like eth_simulateV1.
        let db = InMemoryDB::default();
        let (factory, evm_env) = localdev_factory_and_env();

        assert_err_matches!(
            validator_set_hash(&factory, db, evm_env),
            ValidatorSetReadError::RegistryAbsent
        );
    }

    #[test]
    fn failing_db_read_is_a_database_fault() {
        // A storage fault must surface as `Database`, the variant the executor treats as a local
        // fault rather than as a property of the block.
        let (factory, evm_env) = localdev_factory_and_env();

        assert_err_matches!(
            validator_set_hash(&factory, FailingDb, evm_env),
            ValidatorSetReadError::Database(_)
        );
    }
}

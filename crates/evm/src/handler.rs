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

use alloy_primitives::{Address, U256};
use arc_execution_config::hardforks::{ArcHardfork, ArcHardforkFlags};
use arc_execution_config::native_coin_control::{
    compute_is_blocklisted_storage_slot, is_blocklisted_status,
};
use arc_precompiles::helpers::{ERR_BLOCKED_ADDRESS, ERR_SELFDESTRUCTED_BALANCE_INCREASED};
use arc_precompiles::NATIVE_COIN_CONTROL_ADDRESS;
use arc_primitives::SYSTEM_TX_TYPE;
use revm::inspector::{Inspector, InspectorEvmTr, InspectorHandler};
use revm::{
    context::{Cfg, ContextTr, JournalTr, Transaction},
    context_interface::result::InvalidTransaction,
    context_interface::{result::HaltReason, Block},
    handler::{EthFrame, EvmTr, EvmTrError, FrameTr, Handler, MainnetHandler},
    interpreter::{interpreter::EthInterpreter, InitialAndFloorGas},
    state::EvmState,
};
use revm_primitives::TxKind;

// Handler Implementation
// See: https://github.com/bluealloy/revm/blob/v97/examples/erc20_gas/src/handler.rs#L19
pub struct ArcEvmHandler<EVM, ERROR> {
    mainnet: MainnetHandler<EVM, ERROR, EthFrame<EthInterpreter>>,
    /// Feature flags for Arc hardforks active at the current block.
    hardfork_flags: ArcHardforkFlags,
}

impl<CTX, ERROR> ArcEvmHandler<CTX, ERROR> {
    pub fn new(hardfork_flags: ArcHardforkFlags) -> Self {
        Self {
            mainnet: MainnetHandler::default(),
            hardfork_flags,
        }
    }
}

impl<EVM, ERROR> Handler for ArcEvmHandler<EVM, ERROR>
where
    EVM: EvmTr<
        Context: ContextTr<Journal: JournalTr<State = EvmState>>,
        Frame = EthFrame<EthInterpreter>,
    >,
    ERROR: EvmTrError<EVM>,
{
    type Evm = EVM;
    type Error = ERROR;
    type HaltReason = HaltReason;

    /// Rejects Arc system transactions before loading or modifying state.
    #[inline]
    fn validate_env(&self, evm: &mut Self::Evm) -> Result<(), Self::Error> {
        if evm.ctx().tx().tx_type() == SYSTEM_TX_TYPE {
            return Err(
                InvalidTransaction::Str("system transactions are not supported".into()).into(),
            );
        }
        self.mainnet.validate_env(evm)
    }

    /// Rejects blocklisted senders and value recipients before the caller is charged.
    #[inline]
    fn validate_against_state_and_deduct_caller(
        &self,
        evm: &mut Self::Evm,
        init_and_floor_gas: &mut InitialAndFloorGas,
    ) -> Result<(), Self::Error> {
        let ctx = evm.ctx();
        let tx = ctx.tx();
        let caller = tx.caller();
        let tx_kind = tx.kind();
        let tx_value = tx.value();
        let tx_nonce = tx.nonce();

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)?;
        self.check_blocklist(evm, caller, &tx_kind, tx_value, tx_nonce)?;

        self.mainnet
            .validate_against_state_and_deduct_caller(evm, init_and_floor_gas)
    }

    #[inline]
    fn reward_beneficiary(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
    ) -> Result<(), Self::Error> {
        // Redirect both base fee and priority fee to the specified beneficiary
        // This overrides the default EIP-1559 behavior which burns the base fee
        let ctx = evm.ctx();
        let beneficiary = ctx.block().beneficiary();
        let basefee = ctx.block().basefee() as u128;
        let effective_gas_price = ctx.tx().effective_gas_price(basefee);
        let gas_used = exec_result.gas().used();

        // u128 * u64 fits in U256 (max 192 bits).
        #[allow(clippy::arithmetic_side_effects)]
        let total_fee_amount = U256::from(effective_gas_price) * U256::from(gas_used);

        // Crediting a self-destructed beneficiary silently burns the fee at commit: reject the
        // condition instead, matching the native-coin precompile credit guard.
        if self.hardfork_flags.is_active(ArcHardfork::Zero8) {
            let account = evm.ctx_mut().journal_mut().load_account(beneficiary)?;
            if account.is_selfdestructed() {
                return Err(
                    InvalidTransaction::Str(ERR_SELFDESTRUCTED_BALANCE_INCREASED.into()).into(),
                );
            }
        }

        // eth_call and eth_estimateGas never charged the caller, so there is no fee to credit.
        if evm.ctx().cfg().is_fee_charge_disabled() {
            return Ok(());
        }

        // Transfer the total fee to the beneficiary (both base fee and priority fee)
        evm.ctx_mut()
            .journal_mut()
            .balance_incr(beneficiary, total_fee_amount)
            .map_err(From::from)
    }
}

// Implementing InspectorHandler for ArcEvmHandler.
impl<EVM, ERROR> InspectorHandler for ArcEvmHandler<EVM, ERROR>
where
    EVM: InspectorEvmTr<
        Context: ContextTr<Journal: JournalTr<State = EvmState>>,
        Frame = EthFrame<EthInterpreter>,
        Inspector: Inspector<<<Self as Handler>::Evm as EvmTr>::Context, EthInterpreter>,
    >,
    ERROR: EvmTrError<EVM>,
{
    type IT = EthInterpreter;
}

impl<EVM, ERROR> ArcEvmHandler<EVM, ERROR>
where
    EVM: EvmTr<
        Context: ContextTr<Journal: JournalTr<State = EvmState>>,
        Frame = EthFrame<EthInterpreter>,
    >,
    ERROR: EvmTrError<EVM>,
{
    fn check_blocklist(
        &self,
        evm: &mut EVM,
        caller: Address,
        tx_kind: &TxKind,
        tx_value: U256,
        tx_nonce: u64,
    ) -> Result<(), ERROR> {
        if self.is_address_blocklisted(evm, caller)? {
            return Err(InvalidTransaction::Str(ERR_BLOCKED_ADDRESS.into()).into());
        }
        let recipient = match tx_kind {
            TxKind::Call(to_address) => Some(*to_address),
            // A creation sends its value to the address it deploys to. This check makes a
            // previously includable tx invalid, which changes block validity, so it is gated on
            // Zero9: blocks before Zero9 that include such a tx must still validate.
            TxKind::Create if self.hardfork_flags.is_active(ArcHardfork::Zero9) => {
                Some(caller.create(tx_nonce))
            }
            // Before Zero9 the handler skips the creation's recipient. The creation is still
            // blocked, but only later: `ArcEvm::before_frame_init` reverts the CREATE frame.
            TxKind::Create => None,
        };
        if let Some(recipient) = recipient {
            if !tx_value.is_zero() && self.is_address_blocklisted(evm, recipient)? {
                return Err(InvalidTransaction::Str(ERR_BLOCKED_ADDRESS.into()).into());
            }
        }
        Ok(())
    }

    /// Checks if an address is blocklisted by reading from the native coin control precompile storage.
    fn is_address_blocklisted(&self, evm: &mut EVM, address: Address) -> Result<bool, ERROR> {
        let storage_slot = compute_is_blocklisted_storage_slot(address).into();
        let journal = evm.ctx_mut().journal_mut();

        let state_load = journal.sload(NATIVE_COIN_CONTROL_ADDRESS, storage_slot)?;
        Ok(is_blocklisted_status(state_load.data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{address, U256};
    use arc_execution_config::hardforks::ArcHardfork;
    use arc_precompiles::NATIVE_COIN_CONTROL_ADDRESS;
    use reth_ethereum::evm::revm::db::{CacheDB, EmptyDB};
    use revm::{
        context::Context,
        context_interface::result::{EVMError, InvalidTransaction},
        database::EmptyDBTyped,
        handler::FrameResult,
        interpreter::{CallOutcome, Gas, InstructionResult, InterpreterResult},
        state::AccountInfo,
        MainBuilder, MainContext,
    };
    use rstest::rstest;
    use std::convert::Infallible;

    #[test]
    fn test_reward_beneficiary_basic_functionality() {
        let beneficiary = address!("3000000000000000000000000000000000000003");
        let caller = address!("4000000000000000000000000000000000000004");
        let gas_price = 10u128; // 10 wei per gas
        let gas_used = 21000u64; // standard transaction gas

        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();

        // Set up the block environment with our beneficiary
        evm.block.beneficiary = beneficiary;
        evm.block.basefee = 7; // 7 wei base fee

        // Set up transaction environment
        evm.tx.caller = caller;
        evm.tx.gas_price = gas_price;
        evm.tx.gas_priority_fee = Some(3); // priority fee = gas_price - basefee = 10 - 7 = 3

        // Create a call outcome with gas usage
        let interpreter_result = InterpreterResult::new(
            InstructionResult::Return,
            alloy_primitives::Bytes::new(),
            Gas::new_spent_with_reservoir(gas_used, 0),
        );
        let call_outcome = CallOutcome::new(interpreter_result, 0..0);
        let mut exec_result = FrameResult::Call(call_outcome);

        // Get initial beneficiary balance
        let initial_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;

        // Test the reward_beneficiary function
        let handler: ArcEvmHandler<_, EVMError<Infallible>> =
            ArcEvmHandler::new(ArcHardforkFlags::default());
        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);

        // Assert success
        assert!(result.is_ok(), "reward_beneficiary should succeed");

        // Calculate expected fee (total fee = effective_gas_price * gas_used)
        // effective_gas_price = gas_price = 10 wei
        let expected_fee = U256::from(gas_price * gas_used as u128);

        // Check that beneficiary balance increased by the expected fee amount
        let final_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;
        let balance_increase = final_balance - initial_balance;

        assert_eq!(
            balance_increase, expected_fee,
            "Beneficiary should receive the full transaction fee (base fee + priority fee)"
        );
    }

    #[rstest]
    #[case("pre-zero8", ArcHardforkFlags::with(&[ArcHardfork::Zero6, ArcHardfork::Zero7]))]
    #[case("zero8", ArcHardforkFlags::with(&[ArcHardfork::Zero8]))]
    fn test_reward_beneficiary_skips_credit_when_fee_charge_disabled(
        #[case] case_name: &str,
        #[case] hardfork_flags: ArcHardforkFlags,
    ) {
        let beneficiary = address!("3100000000000000000000000000000000000031");
        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();
        evm.cfg.disable_fee_charge = true;
        evm.block.beneficiary = beneficiary;
        evm.block.basefee = 7;
        evm.tx.gas_price = 10;

        let mut exec_result = FrameResult::Call(CallOutcome::new(
            InterpreterResult::new(
                InstructionResult::Return,
                alloy_primitives::Bytes::new(),
                Gas::new_spent_with_reservoir(21000, 0),
            ),
            0..0,
        ));

        let handler: ArcEvmHandler<_, EVMError<Infallible>> = ArcEvmHandler::new(hardfork_flags);
        handler
            .reward_beneficiary(&mut evm, &mut exec_result)
            .unwrap_or_else(|e| panic!("'{case_name}' should succeed, got: {e:?}"));

        let balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;
        assert_eq!(
            balance,
            U256::ZERO,
            "'{case_name}' must not credit an uncharged fee"
        );
    }

    #[test]
    fn test_reward_beneficiary_rejects_selfdestructed_when_fee_charge_disabled() {
        let beneficiary = address!("3200000000000000000000000000000000000032");
        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();
        evm.cfg.disable_fee_charge = true;
        evm.block.beneficiary = beneficiary;
        evm.journaled_state.load_account(beneficiary).unwrap();
        evm.journaled_state
            .state
            .get_mut(&beneficiary)
            .unwrap()
            .mark_selfdestruct();

        let mut exec_result = FrameResult::Call(CallOutcome::new(
            InterpreterResult::new(
                InstructionResult::Return,
                alloy_primitives::Bytes::new(),
                Gas::new_spent_with_reservoir(21000, 0),
            ),
            0..0,
        ));

        let handler: ArcEvmHandler<_, EVMError<Infallible>> =
            ArcEvmHandler::new(ArcHardforkFlags::with(&[ArcHardfork::Zero8]));
        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);

        assert!(
            matches!(
                result,
                Err(EVMError::Transaction(InvalidTransaction::Str(ref msg)))
                    if msg == ERR_SELFDESTRUCTED_BALANCE_INCREASED
            ),
            "simulation must surface the rejection real execution hits, got: {result:?}"
        );
    }

    #[test]
    fn test_reward_beneficiary_eip1559_full_fee_redirect() {
        let beneficiary = address!("5000000000000000000000000000000000000005");
        let caller = address!("6000000000000000000000000000000000000006");
        let base_fee = 50u64;
        let max_fee_per_gas = 100u128;
        let max_priority_fee_per_gas = 20u128;
        let gas_used = 30000u64;

        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();

        // Set up EIP-1559 transaction
        evm.block.beneficiary = beneficiary;
        evm.block.basefee = base_fee;
        evm.tx.caller = caller;
        evm.tx.gas_price = max_fee_per_gas;
        evm.tx.gas_priority_fee = Some(max_priority_fee_per_gas);

        // Create call outcome
        let interpreter_result = InterpreterResult::new(
            InstructionResult::Return,
            alloy_primitives::Bytes::new(),
            Gas::new_spent_with_reservoir(gas_used, 0),
        );
        let call_outcome = CallOutcome::new(interpreter_result, 0..0);
        let mut exec_result = FrameResult::Call(call_outcome);

        let initial_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;

        // Test reward_beneficiary
        let handler: ArcEvmHandler<_, EVMError<Infallible>> =
            ArcEvmHandler::new(ArcHardforkFlags::default());
        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);

        assert!(result.is_ok(), "reward_beneficiary should succeed");

        // The effective gas price is what revm actually calculates
        // In this test setup, it appears to be using gas_price (100) directly
        let expected_total_fee = U256::from(max_fee_per_gas * gas_used as u128);

        let final_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;
        let balance_increase = final_balance - initial_balance;

        assert_eq!(
            balance_increase, expected_total_fee,
            "Beneficiary should receive the full effective gas price (including base fee), not just priority fee"
        );

        // Verify this is MORE than just the priority fee
        let priority_fee_only = U256::from(max_priority_fee_per_gas * gas_used as u128);
        assert!(
            balance_increase > priority_fee_only,
            "Fee redirect should include base fee, not just priority fee"
        );
    }

    #[test]
    fn test_reward_beneficiary_zero_gas_used() {
        let beneficiary = address!("7000000000000000000000000000000000000007");
        let caller = address!("8000000000000000000000000000000000000008");

        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();

        evm.block.beneficiary = beneficiary;
        evm.block.basefee = 10;
        evm.tx.caller = caller;
        evm.tx.gas_price = 20;

        // Create call outcome with zero gas used
        let interpreter_result = InterpreterResult::new(
            InstructionResult::Return,
            alloy_primitives::Bytes::new(),
            Gas::new_spent_with_reservoir(0, 0), // Zero gas used
        );
        let call_outcome = CallOutcome::new(interpreter_result, 0..0);
        let mut exec_result = FrameResult::Call(call_outcome);

        let initial_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;

        let handler: ArcEvmHandler<_, EVMError<Infallible>> =
            ArcEvmHandler::new(ArcHardforkFlags::default());
        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);

        assert!(
            result.is_ok(),
            "reward_beneficiary should succeed even with zero gas"
        );

        let final_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;
        let balance_increase = final_balance - initial_balance;

        assert_eq!(
            balance_increase,
            U256::ZERO,
            "No fee should be rewarded when zero gas is used"
        );
    }

    #[test]
    fn test_reward_beneficiary_different_beneficiaries() {
        let beneficiary1 = address!("9000000000000000000000000000000000000009");
        let beneficiary2 = address!("A000000000000000000000000000000000000000");
        let caller = address!("B000000000000000000000000000000000000000");
        let gas_used = 25000u64;
        let gas_price = 15u128;

        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();

        evm.tx.caller = caller;
        evm.tx.gas_price = gas_price;
        evm.block.basefee = 5;

        // Create call outcome
        let interpreter_result = InterpreterResult::new(
            InstructionResult::Return,
            alloy_primitives::Bytes::new(),
            Gas::new_spent_with_reservoir(gas_used, 0),
        );
        let call_outcome = CallOutcome::new(interpreter_result, 0..0);
        let mut exec_result = FrameResult::Call(call_outcome);

        let handler: ArcEvmHandler<_, EVMError<Infallible>> =
            ArcEvmHandler::new(ArcHardforkFlags::default());

        // Test with first beneficiary
        evm.block.beneficiary = beneficiary1;
        let initial_balance1 = evm
            .journaled_state
            .load_account(beneficiary1)
            .unwrap()
            .info
            .balance;
        let initial_balance2 = evm
            .journaled_state
            .load_account(beneficiary2)
            .unwrap()
            .info
            .balance;

        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);
        assert!(result.is_ok());

        let balance1_after = evm
            .journaled_state
            .load_account(beneficiary1)
            .unwrap()
            .info
            .balance;
        let balance2_after = evm
            .journaled_state
            .load_account(beneficiary2)
            .unwrap()
            .info
            .balance;

        let expected_fee = U256::from(gas_price * gas_used as u128);

        // Beneficiary1 should receive the fee
        assert_eq!(
            balance1_after - initial_balance1,
            expected_fee,
            "First beneficiary should receive the fee"
        );

        // Beneficiary2 should not receive anything
        assert_eq!(
            balance2_after, initial_balance2,
            "Second beneficiary should not receive any fee"
        );

        // Now test with second beneficiary (simulate next transaction)
        evm.block.beneficiary = beneficiary2;
        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);
        assert!(result.is_ok());

        let balance2_final = evm
            .journaled_state
            .load_account(beneficiary2)
            .unwrap()
            .info
            .balance;

        // Beneficiary2 should now receive the fee
        assert_eq!(
            balance2_final - balance2_after,
            expected_fee,
            "Second beneficiary should receive the fee when set as beneficiary"
        );
    }

    #[test]
    fn test_reward_beneficiary_large_values_no_overflow() {
        let beneficiary = address!("1100000000000000000000000000000000000011");
        let caller = address!("2200000000000000000000000000000000000022");
        // Values that would overflow u128 when multiplied: (u128::MAX / 1000) * 2000 > u128::MAX
        let gas_price = u128::MAX / 1000;
        let gas_used = 2000u64;

        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();

        evm.block.beneficiary = beneficiary;
        evm.block.basefee = 0;
        evm.tx.caller = caller;
        evm.tx.gas_price = gas_price;

        let interpreter_result = InterpreterResult::new(
            InstructionResult::Return,
            alloy_primitives::Bytes::new(),
            Gas::new_spent_with_reservoir(gas_used, 0),
        );
        let call_outcome = CallOutcome::new(interpreter_result, 0..0);
        let mut exec_result = FrameResult::Call(call_outcome);

        let initial_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;

        let handler: ArcEvmHandler<_, EVMError<Infallible>> =
            ArcEvmHandler::new(ArcHardforkFlags::default());
        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);

        assert!(
            result.is_ok(),
            "reward_beneficiary should succeed with large values"
        );

        let expected_fee = U256::from(gas_price) * U256::from(gas_used);

        let final_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;
        let balance_increase = final_balance - initial_balance;

        assert_eq!(
            balance_increase, expected_fee,
            "Beneficiary should receive correct fee even with large values that would overflow u128"
        );
    }

    /// A beneficiary self-destructed in the same transaction must not be silently credited (and
    /// burned at commit). Under Zero8 the credit is rejected; before Zero8 the legacy behaviour
    /// (unconditional credit) is preserved.
    #[rstest]
    #[case(
        "zero8",
        ArcHardforkFlags::with(&[ArcHardfork::Zero6, ArcHardfork::Zero7, ArcHardfork::Zero8]),
        true
    )]
    #[case(
        "pre-zero8",
        ArcHardforkFlags::with(&[ArcHardfork::Zero6, ArcHardfork::Zero7]),
        false
    )]
    fn test_reward_beneficiary_rejects_selfdestructed_under_zero8(
        #[case] case_name: &str,
        #[case] hardfork_flags: ArcHardforkFlags,
        #[case] expect_error: bool,
    ) {
        let beneficiary = address!("1200000000000000000000000000000000000012");
        let caller = address!("3400000000000000000000000000000000000034");
        let gas_price = 10u128;
        let gas_used = 21000u64;
        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();
        evm.block.beneficiary = beneficiary;
        evm.block.basefee = 7;
        evm.tx.caller = caller;
        evm.tx.gas_price = gas_price;

        let mut exec_result = FrameResult::Call(CallOutcome::new(
            InterpreterResult::new(
                InstructionResult::Return,
                alloy_primitives::Bytes::new(),
                Gas::new_spent_with_reservoir(gas_used, 0),
            ),
            0..0,
        ));

        evm.journaled_state.load_account(beneficiary).unwrap();
        evm.journaled_state
            .state
            .get_mut(&beneficiary)
            .unwrap()
            .mark_selfdestruct();
        let initial_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;

        let handler: ArcEvmHandler<_, EVMError<Infallible>> = ArcEvmHandler::new(hardfork_flags);
        let result = handler.reward_beneficiary(&mut evm, &mut exec_result);
        let final_balance = evm
            .journaled_state
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;

        if expect_error {
            match result {
                Err(EVMError::Transaction(InvalidTransaction::Str(msg))) => {
                    assert_eq!(
                        msg, ERR_SELFDESTRUCTED_BALANCE_INCREASED,
                        "'{case_name}' should return the selfdestructed balance error"
                    );
                }
                other => {
                    panic!(
                        "'{case_name}' should reject with EVMError::Transaction(InvalidTransaction::Str), got: {:?}",
                        other
                    );
                }
            }
            assert_eq!(
                final_balance, initial_balance,
                "'{case_name}' beneficiary balance must be unchanged"
            );
        } else {
            if let Err(err) = result {
                panic!("'{case_name}' should credit the beneficiary, got: {err:?}");
            }
            assert_eq!(
                final_balance,
                initial_balance + U256::from(gas_price * gas_used as u128),
                "'{case_name}' beneficiary should be credited the full fee"
            );
        }
    }

    const BLOCKLIST_CALLER: Address = address!("c000000000000000000000000000000000000001");
    const BLOCKLIST_RECIPIENT: Address = address!("d000000000000000000000000000000000000002");
    const BLOCKLIST_CALLER_NONCE: u64 = 5;
    // Derived by hand with `cast compute-address <BLOCKLIST_CALLER> --nonce <n>`.
    const CREATED_AT_NONCE_4: Address = address!("0e230fc211ed2f3aabba88a39120a2c7c0411cd9");
    const CREATED_AT_NONCE_5: Address = address!("2e6d8081cf0b35aa36ab5ea0891981b459f8be36");

    /// The caller and the value recipient are checked before the caller is charged. The value
    /// recipient of a call is `to`, and from Zero9 that of a creation is the address it deploys to.
    #[rstest]
    #[case::caller_blocked(
        ArcHardforkFlags::default(),
        TxKind::Call(BLOCKLIST_RECIPIENT),
        1000,
        &[BLOCKLIST_CALLER],
        true
    )]
    #[case::recipient_blocked_with_value(
        ArcHardforkFlags::default(),
        TxKind::Call(BLOCKLIST_RECIPIENT),
        1000,
        &[BLOCKLIST_RECIPIENT],
        true
    )]
    #[case::recipient_blocked_zero_value_allowed(
        ArcHardforkFlags::default(),
        TxKind::Call(BLOCKLIST_RECIPIENT),
        0,
        &[BLOCKLIST_RECIPIENT],
        false
    )]
    #[case::create_transaction_caller_blocked(
        ArcHardforkFlags::default(),
        TxKind::Create,
        1000,
        &[BLOCKLIST_CALLER],
        true
    )]
    #[case::unblocklisted_addresses(
        ArcHardforkFlags::default(),
        TxKind::Call(BLOCKLIST_RECIPIENT),
        1000,
        &[],
        false
    )]
    #[case::create_to_blocklisted_address(
        ArcHardforkFlags::with(&[ArcHardfork::Zero9]),
        TxKind::Create,
        1000,
        &[CREATED_AT_NONCE_5],
        true
    )]
    #[case::create_to_blocklisted_address_pre_zero9(
        ArcHardforkFlags::with(&[ArcHardfork::Zero8]),
        TxKind::Create,
        1000,
        &[CREATED_AT_NONCE_5],
        false
    )]
    #[case::zero_value_create_to_blocklisted_address(
        ArcHardforkFlags::with(&[ArcHardfork::Zero9]),
        TxKind::Create,
        0,
        &[CREATED_AT_NONCE_5],
        false
    )]
    #[case::create_to_address_of_other_nonce(
        ArcHardforkFlags::with(&[ArcHardfork::Zero9]),
        TxKind::Create,
        1000,
        &[CREATED_AT_NONCE_4],
        false
    )]
    fn test_blocklist_rejected_before_caller_is_charged(
        #[case] hardfork_flags: ArcHardforkFlags,
        #[case] kind: TxKind,
        #[case] value: u64,
        #[case] blocklisted: &[Address],
        #[case] expect_blocked: bool,
    ) {
        let initial_caller_balance = U256::from(100_000);
        let mut db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        db.insert_account_info(
            BLOCKLIST_CALLER,
            AccountInfo {
                balance: initial_caller_balance,
                nonce: BLOCKLIST_CALLER_NONCE,
                ..Default::default()
            },
        );
        let mut evm = Context::mainnet().with_db(db).build_mainnet();

        evm.tx.caller = BLOCKLIST_CALLER;
        evm.tx.kind = kind;
        evm.tx.value = U256::from(value);
        evm.tx.nonce = BLOCKLIST_CALLER_NONCE;
        evm.tx.gas_limit = 21000u64;
        evm.tx.gas_price = 1;

        evm.journaled_state
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();
        for address in blocklisted {
            let storage_slot = compute_is_blocklisted_storage_slot(*address).into();
            evm.journaled_state
                .sstore(NATIVE_COIN_CONTROL_ADDRESS, storage_slot, U256::from(1))
                .unwrap();
        }

        let handler: ArcEvmHandler<_, EVMError<Infallible>> = ArcEvmHandler::new(hardfork_flags);
        let mut init_and_floor_gas = InitialAndFloorGas::default();
        let result =
            handler.validate_against_state_and_deduct_caller(&mut evm, &mut init_and_floor_gas);

        let final_caller_balance = evm
            .journaled_state
            .load_account(BLOCKLIST_CALLER)
            .unwrap()
            .info
            .balance;

        if expect_blocked {
            match result {
                Err(EVMError::Transaction(InvalidTransaction::Str(msg))) => {
                    assert_eq!(msg, ERR_BLOCKED_ADDRESS);
                }
                other => panic!("expected a blocklist rejection, got: {other:?}"),
            }
            assert_eq!(
                final_caller_balance, initial_caller_balance,
                "no gas should be deducted when the blocklist rejects"
            );
        } else {
            assert!(result.is_ok(), "expected success, got: {result:?}");
            let expected_gas_deduction = U256::from(evm.tx.gas_limit as u128 * evm.tx.gas_price);
            assert_eq!(
                final_caller_balance,
                initial_caller_balance - expected_gas_deduction,
                "the mainnet step should deduct the max gas fee"
            );
        }
    }

    #[test]
    fn test_validate_initial_tx_gas_no_blocklist_surcharge() {
        // Blocklist SLOADs are unmetered — native value transfer costs exactly 21,000 gas
        let caller = address!("1000000000000000000000000000000000000001");
        let recipient = address!("2000000000000000000000000000000000000002");

        let db: CacheDB<EmptyDBTyped<Infallible>> = CacheDB::new(EmptyDB::default());
        let mut evm = Context::mainnet().with_db(db).build_mainnet();

        evm.tx.caller = caller;
        evm.tx.kind = TxKind::Call(recipient);
        evm.tx.value = U256::from(1000);
        evm.tx.gas_limit = 100_000u64;
        evm.tx.gas_price = 1;

        // Zero6 active — still no extra gas for blocklist checks
        let handler: ArcEvmHandler<_, EVMError<Infallible>> =
            ArcEvmHandler::new(ArcHardforkFlags::with(&[ArcHardfork::Zero6]));
        let result = handler.validate_initial_tx_gas(&mut evm);

        assert!(result.is_ok(), "validate_initial_tx_gas should succeed");
        assert_eq!(
            result.unwrap().initial_total_gas(),
            21000,
            "Native value transfer should cost exactly 21,000 gas (no blocklist surcharge)"
        );
    }
}

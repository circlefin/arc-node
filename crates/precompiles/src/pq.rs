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

pub use arc_pq_precompile::{IPQ, PQ_ADDRESS};

use arc_execution_config::hardforks::ArcHardforkFlags;
use reth_ethereum::evm::revm::precompile::{PrecompileError, PrecompileOutput};

pub(crate) fn run_pq(
    input: reth_evm::precompiles::PrecompileInput,
    hardfork_flags: ArcHardforkFlags,
) -> Result<PrecompileOutput, PrecompileError> {
    arc_pq_precompile::run_pq_precompile(input.gas, input.data, input.reservoir, hardfork_flags)
}

// arc-pq-precompile cannot depend on arc-precompiles (cycle), so this cross-crate equality check
// is placed here to ensure EARLY_REVERT_GAS and PRECOMPILE_EARLY_REVERT_GAS_PENALTY stay in sync.
const _: () = assert!(
    arc_pq_precompile::EARLY_REVERT_GAS == crate::helpers::PRECOMPILE_EARLY_REVERT_GAS_PENALTY,
    "arc_pq_precompile::EARLY_REVERT_GAS diverged from PRECOMPILE_EARLY_REVERT_GAS_PENALTY"
);

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_evm::EvmFactory;
    use alloy_primitives::{address, hex, Address, TxKind};
    use alloy_sol_types::SolCall;
    use arc_evm::{ArcEvm, ArcEvmFactory};
    use arc_execution_config::chainspec::ArcChainSpec;
    use reth_evm::{eth::EthEvmContext, precompiles::PrecompilesMap, Evm};
    use revm::{
        context::{
            result::{EVMError, ExecResultAndState, ExecutionResult},
            TxEnv,
        },
        context_interface::result::HaltReason,
        database::{CacheDB, InMemoryDB},
        handler::instructions::EthInstructions,
        inspector::NoOpInspector,
        interpreter::interpreter::EthInterpreter,
    };
    use std::sync::Arc;

    const TEST_USER_ADDRESS: Address = address!("0x1234567890123456789012345678901234567890");

    type TestEvm = ArcEvm<
        EthEvmContext<CacheDB<InMemoryDB>>,
        NoOpInspector,
        EthInstructions<EthInterpreter, EthEvmContext<CacheDB<InMemoryDB>>>,
        PrecompilesMap,
    >;

    /// Helper to create an EVM with Zero6 hardfork activated
    fn create_test_evm() -> TestEvm {
        let db = CacheDB::new(InMemoryDB::default());
        let mut inner_chain_spec = reth_chainspec::ChainSpecBuilder::mainnet()
            .berlin_activated()
            .london_activated()
            .paris_activated()
            .shanghai_activated()
            .build();

        // Activate Zero6 hardfork at block 0 (PQ precompile is gated on Zero6)
        inner_chain_spec.hardforks.insert(
            arc_execution_config::hardforks::ArcHardfork::Zero6,
            reth_ethereum_forks::ForkCondition::Block(0),
        );

        let chain_spec = Arc::new(ArcChainSpec::new(inner_chain_spec));
        let factory = ArcEvmFactory::new(chain_spec.clone());
        factory.create_evm(db, reth_evm::EvmEnv::default())
    }

    /// Helper to call SLH-DSA-SHA2-128s verifier with given inputs.
    /// Param order matches the ABI: (vk, message, sig).
    fn transact_slh_dsa_verifier(
        evm: &mut TestEvm,
        vk: Vec<u8>,
        message: Vec<u8>,
        sig: Vec<u8>,
    ) -> Result<ExecResultAndState<ExecutionResult<HaltReason>>, EVMError<std::convert::Infallible>>
    {
        evm.transact_raw(TxEnv {
            caller: TEST_USER_ADDRESS,
            kind: TxKind::Call(PQ_ADDRESS),
            data: IPQ::verifySlhDsaSha2128sCall {
                vk: vk.into(),
                message: message.into(),
                sig: sig.into(),
            }
            .abi_encode()
            .into(),
            ..Default::default()
        })
    }

    /// Assert transaction succeeded and extract boolean result
    fn assert_success_and_decode(
        result: &Result<
            ExecResultAndState<ExecutionResult<HaltReason>>,
            EVMError<std::convert::Infallible>,
        >,
    ) -> bool {
        assert!(result.is_ok(), "Transaction should succeed");
        let exec_result = result.as_ref().unwrap();

        if !exec_result.result.is_success() {
            match &exec_result.result {
                ExecutionResult::Revert { output, .. } => {
                    eprintln!("Reverted with output: {}", hex::encode(output));
                }
                ExecutionResult::Halt { reason, .. } => {
                    eprintln!("Halted with reason: {:?}", reason);
                }
                _ => {}
            }
        }

        assert!(
            exec_result.result.is_success(),
            "Transaction should be successful"
        );

        IPQ::verifySlhDsaSha2128sCall::abi_decode_returns(
            exec_result
                .result
                .output()
                .expect("transaction result should have output"),
        )
        .expect("Should decode return value")
    }

    /// Assert transaction completed but failed (revert/halt)
    fn assert_failure(
        result: &Result<
            ExecResultAndState<ExecutionResult<HaltReason>>,
            EVMError<std::convert::Infallible>,
        >,
        reason: &str,
    ) {
        assert!(result.is_ok(), "Transaction should complete (not panic)");
        let exec_result = result.as_ref().unwrap();
        assert!(
            !exec_result.result.is_success(),
            "Transaction should fail: {}",
            reason
        );
    }

    #[test]
    fn test_verify_valid_slh_dsa_sha2_128s_signature() {
        use slh_dsa::signature::{Keypair, Signer};
        use slh_dsa::SigningKey;

        let mut evm = create_test_evm();

        // Generate keypair from seeds for deterministic testing
        // SLH-DSA requires 3 seeds: sk_seed, sk_prf, and pk_seed (each 16 bytes for SHA2-128s)
        let sk_seed = [1u8; 16];
        let sk_prf = [2u8; 16];
        let pk_seed = [3u8; 16];
        let signing_key =
            SigningKey::<slh_dsa::Sha2_128s>::slh_keygen_internal(&sk_seed, &sk_prf, &pk_seed);
        let verifying_key = signing_key.verifying_key();

        // Sign a message (note: SLH-DSA sign() is deterministic)
        let msg = b"Hello quantum-resistant world";
        let signature = signing_key.sign(msg);

        let result = transact_slh_dsa_verifier(
            &mut evm,
            verifying_key.to_bytes().to_vec(),
            msg.to_vec(),
            signature.to_bytes().to_vec(),
        );

        let is_valid = assert_success_and_decode(&result);
        assert!(is_valid, "Valid SLH-DSA signature should verify");
    }

    #[test]
    fn test_slh_dsa_sha2_128s_gas_cost() {
        use slh_dsa::signature::{Keypair, Signer};
        use slh_dsa::SigningKey;

        let mut evm = create_test_evm();

        let sk_seed = [1u8; 16];
        let sk_prf = [2u8; 16];
        let pk_seed = [3u8; 16];
        let signing_key =
            SigningKey::<slh_dsa::Sha2_128s>::slh_keygen_internal(&sk_seed, &sk_prf, &pk_seed);
        let verifying_key = signing_key.verifying_key();

        // Test with 32-byte message
        let msg = [0xBB; 32];
        let signature = signing_key.sign(&msg);

        let result = transact_slh_dsa_verifier(
            &mut evm,
            verifying_key.to_bytes().to_vec(),
            msg.to_vec(),
            signature.to_bytes().to_vec(),
        );

        assert!(result.is_ok(), "Transaction should succeed");
        let exec_result = result.as_ref().unwrap();

        // Our precompile cost: 230,000 (base) + 1 word * 6 (message) = 230,006
        // Plus EVM calldata cost for large signature (7856 bytes)
        let actual_gas = exec_result.result.tx_gas_used();

        // SLH-DSA has largest signatures, expect ~370-390K total gas
        assert!(
            actual_gas > 350_000 && actual_gas < 400_000,
            "Gas cost should be ~380K (precompile + large calldata): got {}",
            actual_gas
        );

        println!(
            "SLH-DSA-SHA2-128s total gas (32-byte msg): {} gas",
            actual_gas
        );
    }

    #[test]
    fn test_verify_invalid_slh_dsa_sha2_128s_signature() {
        use slh_dsa::signature::{Keypair, Signer};
        use slh_dsa::SigningKey;

        let mut evm = create_test_evm();

        // Generate keypair from seeds for deterministic testing
        let sk_seed = [1u8; 16];
        let sk_prf = [2u8; 16];
        let pk_seed = [3u8; 16];
        let signing_key =
            SigningKey::<slh_dsa::Sha2_128s>::slh_keygen_internal(&sk_seed, &sk_prf, &pk_seed);
        let verifying_key = signing_key.verifying_key();

        // Sign one message, verify with different message
        let msg1 = b"Hello quantum-resistant world";
        let msg2 = b"Hello quantum-resistant world!";
        let signature = signing_key.sign(msg1);

        let result = transact_slh_dsa_verifier(
            &mut evm,
            verifying_key.to_bytes().to_vec(),
            msg2.to_vec(),
            signature.to_bytes().to_vec(),
        );

        let is_valid = assert_success_and_decode(&result);
        assert!(!is_valid, "Invalid SLH-DSA signature should not verify");
    }

    #[test]
    fn test_slh_dsa_malformed_input_handling() {
        let mut evm = create_test_evm();

        // Test cases: (vk_len, sig_len, description)
        let test_cases = [
            (10, 7856, "verifying key too short"),
            (32, 100, "signature too short"),
            (100, 7856, "verifying key too long"),
            (32, 10000, "signature too long"),
        ];

        for (vk_len, sig_len, desc) in test_cases {
            let result = transact_slh_dsa_verifier(
                &mut evm,
                vec![0u8; vk_len],
                b"test".to_vec(),
                vec![0u8; sig_len],
            );
            assert_failure(&result, desc);
        }
    }

    mod zero9_length_check {
        use super::PQ_ADDRESS;
        use crate::helpers::{revert_message_to_bytes, PRECOMPILE_EARLY_REVERT_GAS_PENALTY};
        use crate::pq_test_vectors::{self, MSG_HELLO_WORLD};
        use crate::precompile_provider::ArcPrecompileProvider;
        use alloy_primitives::{Bytes, B256, U256};
        use alloy_sol_types::{SolCall, SolValue};
        use arc_execution_config::hardforks::{ArcHardfork, ArcHardforkFlags};
        use arc_pq_precompile::{GAS_PER_MSG_WORD, IPQ, VERIFY_BASE_GAS};
        use revm::{
            bytecode::Bytecode,
            context::Context,
            handler::PrecompileProvider,
            interpreter::{
                CallInput, CallInputs, CallScheme, CallValue, InstructionResult, InterpreterResult,
            },
            MainContext,
        };

        const GAS_LIMIT: u64 = 1_000_000;

        /// Base plus message gas for [`MSG_HELLO_WORLD`], which fits in one 32-byte word.
        const HELLO_WORLD_CALL_GAS: u64 = VERIFY_BASE_GAS + GAS_PER_MSG_WORD;

        fn flags(zero9: bool) -> ArcHardforkFlags {
            if zero9 {
                ArcHardforkFlags::with(&[ArcHardfork::Zero6, ArcHardfork::Zero9])
            } else {
                ArcHardforkFlags::with(&[ArcHardfork::Zero6])
            }
        }

        /// Calls PQ through the Arc precompile map, so the hardfork gate in `run_pq` is the one
        /// under test. Returns the precompile frame's own result: the gas used excludes the
        /// intrinsic and calldata-floor gas that a transaction-level check would add.
        fn call_pq(vk: &[u8], sig: &[u8], hardfork_flags: ArcHardforkFlags) -> InterpreterResult {
            let calldata = IPQ::verifySlhDsaSha2128sCall {
                vk: vk.to_vec().into(),
                message: MSG_HELLO_WORLD.to_vec().into(),
                sig: sig.to_vec().into(),
            }
            .abi_encode();
            let inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: PQ_ADDRESS,
                bytecode_address: PQ_ADDRESS,
                known_bytecode: (B256::ZERO, Bytecode::default()),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(calldata.into()),
                gas_limit: GAS_LIMIT,
                is_static: false,
                caller: super::TEST_USER_ADDRESS,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let mut ctx = Context::mainnet();
            let mut precompiles =
                ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            precompiles
                .run(&mut ctx, &inputs)
                .expect("PQ precompile never fails fatally")
                .expect("PQ precompile is registered")
        }

        fn assert_reverted(result: &InterpreterResult, gas_used: u64, msg: &str) {
            assert_eq!(result.result, InstructionResult::Revert);
            assert_eq!(result.gas.used(), gas_used);
            assert_eq!(result.output, revert_message_to_bytes(msg));
        }

        #[test]
        fn wrong_vk_length_pays_base_and_message_gas_before_zero9() {
            let sig = &pq_test_vectors::cached_vectors().sig_hello_world;
            let result = call_pq(&[0u8; 16], sig, flags(false));
            assert_reverted(
                &result,
                HELLO_WORLD_CALL_GAS,
                "Invalid verifying key length",
            );
        }

        #[test]
        fn wrong_sig_length_pays_base_and_message_gas_before_zero9() {
            let vk = &pq_test_vectors::cached_vectors().verifying_key;
            let result = call_pq(vk, &[0u8; 100], flags(false));
            assert_reverted(&result, HELLO_WORLD_CALL_GAS, "Invalid signature length");
        }

        #[test]
        fn wrong_vk_length_pays_early_penalty_from_zero9() {
            let sig = &pq_test_vectors::cached_vectors().sig_hello_world;
            let result = call_pq(&[0u8; 16], sig, flags(true));
            assert_reverted(
                &result,
                PRECOMPILE_EARLY_REVERT_GAS_PENALTY,
                "Invalid verifying key length",
            );
        }

        #[test]
        fn wrong_sig_length_pays_early_penalty_from_zero9() {
            let vk = &pq_test_vectors::cached_vectors().verifying_key;
            let result = call_pq(vk, &[0u8; 100], flags(true));
            assert_reverted(
                &result,
                PRECOMPILE_EARLY_REVERT_GAS_PENALTY,
                "Invalid signature length",
            );
        }

        #[test]
        fn valid_call_result_and_gas_unchanged_by_zero9() {
            let vectors = pq_test_vectors::cached_vectors();
            for zero9 in [false, true] {
                let result = call_pq(
                    &vectors.verifying_key,
                    &vectors.sig_hello_world,
                    flags(zero9),
                );
                assert_eq!(result.result, InstructionResult::Return, "zero9={zero9}");
                assert_eq!(result.gas.used(), HELLO_WORLD_CALL_GAS, "zero9={zero9}");
                assert_eq!(
                    result.output,
                    Bytes::from(true.abi_encode()),
                    "zero9={zero9}"
                );
            }
        }
    }
}

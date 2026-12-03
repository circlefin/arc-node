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

//! CallFrom subcall precompile — sender-preserving sub-calls.
//!
//! Allows an allowlisted caller contract to invoke a target contract while specifying
//! a custom `msg.sender`. This is the building block for Memo and Multicall3From.
//!
//! ## Solidity Interface
//!
//! ```solidity
//! function callFrom(address sender, address target, bytes calldata data)
//!     external returns (bool success, bytes memory returnData);
//! ```
//!
//! ## Security
//!
//! Access is restricted via the subcall registry's allowlist — only allowlisted contracts
//! may invoke CallFrom. The `sender` parameter is trusted: the allowlisted caller is
//! responsible for ensuring it passes the correct sender (typically its own `msg.sender`).

use crate::subcall::{
    SubcallCompletionResult, SubcallContinuationData, SubcallError, SubcallInitResult,
    SubcallPrecompile,
};
use alloy_primitives::{address, Address, B256, U256};
use alloy_sol_types::{sol, SolCall};
use arc_shared::precompile::abi_decode_borrowed;
use revm::bytecode::Bytecode;
use revm::handler::FrameResult;
use revm::interpreter::interpreter_action::{CallInput, CallInputs, CallScheme, CallValue};
use revm_context_interface::cfg::gas;

/// Address of the CallFrom precompile: `0x1800...0003`
pub const CALL_FROM_ADDRESS: Address = address!("1800000000000000000000000000000000000003");

/// Fixed base gas for init_subcall ABI decoding of `callFrom(address, address, bytes)`.
///
/// Covers selector matching plus the fixed-size ABI head: 2 address words + 1 offset word +
/// 1 length word. The dynamic `bytes data` payload is charged separately at
/// [`COPY`] gas per 32-byte word (see [`abi_decode_gas`]).
pub const ABI_DECODE_BASE_GAS: u64 = 100;

/// Computes total init_subcall gas: base overhead + ceil(data.len() / 32) * COPY.
pub fn abi_decode_gas(data_len: usize) -> u64 {
    let words = (data_len as u64).div_ceil(32);
    ABI_DECODE_BASE_GAS.saturating_add(words.saturating_mul(gas::COPY))
}

/// Fixed base gas for complete_subcall ABI encoding of `(bool success, bytes returnData)`.
/// Covers the fixed-size tuple header (bool + offset + length words).
pub const ABI_ENCODE_BASE_GAS: u64 = 100;

/// Computes total complete_subcall gas: base overhead + ceil(data.len() / 32) * COPY.
pub fn abi_encode_gas(data_len: usize) -> u64 {
    let words = (data_len as u64).div_ceil(32);
    ABI_ENCODE_BASE_GAS.saturating_add(words.saturating_mul(gas::COPY))
}

sol! {
    /// CallFrom precompile interface.
    interface ICallFrom {
        /// Execute a call to `target` with `data` as calldata, preserving `sender` as msg.sender.
        function callFrom(address sender, address target, bytes calldata data) external returns (bool success, bytes memory returnData);
    }
}

/// Stateless CallFrom precompile implementing the two-phase subcall pattern.
///
/// `init_subcall`: ABI-decode `(sender, target, data)`, construct child call with the given sender.
/// `complete_subcall`: ABI-encode `(bool success, bytes returnData)` from the child result.
#[derive(Debug)]
pub struct CallFromPrecompile;

/// ABI-decode `callFrom(address, address, bytes)` from `inputs` and build the child
/// [`CallInputs`]. Returns the child inputs and the gas overhead consumed by decoding.
///
/// Shared by [`CallFromPrecompile::init_subcall`] and
/// [`CallFromPrecompile::trace_child_call`].
fn decode_child_call(inputs: &CallInputs) -> Result<(CallInputs, u64), SubcallError> {
    let input_bytes = match &inputs.input {
        CallInput::Bytes(b) => b,
        // SharedBuffer should not occur for precompile calls dispatched via frame_init,
        // but handle it defensively.
        CallInput::SharedBuffer(_) => {
            return Err(SubcallError::AbiDecodeError(
                "unexpected shared buffer input".into(),
            ));
        }
    };
    let (sender, target, calldata) = abi_decode_borrowed::<ICallFrom::callFromCall>(input_bytes)
        .map_err(|e| SubcallError::AbiDecodeError(format!("callFrom: {e}")))?;

    // init_subcall overhead: fixed base + per-word charge for the dynamic `bytes data`.
    let overhead = abi_decode_gas(calldata.len());

    // EIP-150: deduct init_subcall overhead, then forward 63/64ths to child.
    // Note: the EVM layer (`ArcEvm::init_subcall`) recalculates child_gas_limit to
    // include EIP-2929 account access costs. This calculation serves as a fast-fail
    // OOG check for the ABI decode overhead alone.
    let available = inputs.gas_limit.checked_sub(overhead).ok_or_else(|| {
        SubcallError::InsufficientGas("gas limit below ABI decode overhead".into())
    })?;
    // EIP-150: forward 63/64ths of available gas to child.
    // available / 64 <= available, so the subtraction cannot underflow.
    #[allow(clippy::arithmetic_side_effects)]
    let child_gas_limit = available - (available / 64);

    // revm 38 requires `known_bytecode` to be populated by the caller. The precompile
    // trait has no journal access, so `ArcEvm::init_subcall` overwrites this placeholder
    // with the target's bytecode (following EIP-7702 delegation) before handing the
    // frame to revm. `reservoir` is forwarded from the parent frame (EIP-8037);
    // `charged_new_account_state_gas` is false because the child transfers zero value,
    // so no new-account state gas was charged upfront for it.
    let child_inputs = CallInputs {
        scheme: CallScheme::Call,
        target_address: target,
        bytecode_address: target,
        known_bytecode: (B256::ZERO, Bytecode::default()),
        value: CallValue::Transfer(U256::ZERO),
        // `calldata` borrows from `input_bytes`, so this shares its buffer instead of copying.
        input: CallInput::Bytes(input_bytes.slice_ref(calldata)),
        gas_limit: child_gas_limit,
        is_static: false,
        caller: sender,
        return_memory_offset: 0..0,
        reservoir: inputs.reservoir,
        charged_new_account_state_gas: false,
    };

    Ok((child_inputs, overhead))
}

impl SubcallPrecompile for CallFromPrecompile {
    fn init_subcall(&self, inputs: &CallInputs) -> Result<SubcallInitResult, SubcallError> {
        let (child_inputs, overhead) = decode_child_call(inputs)?;

        Ok(SubcallInitResult {
            child_inputs: Box::new(child_inputs),
            continuation_data: SubcallContinuationData {
                // CallFrom is stateless — no continuation state needed
                state: Box::new(()),
            },
            gas_overhead: overhead,
        })
    }

    fn trace_child_call(&self, inputs: &CallInputs) -> Option<CallInputs> {
        decode_child_call(inputs)
            .ok()
            .map(|(child_inputs, _)| child_inputs)
    }

    fn complete_subcall(
        &self,
        _continuation_data: SubcallContinuationData,
        child_result: &FrameResult,
    ) -> Result<SubcallCompletionResult, SubcallError> {
        let outcome = match child_result {
            FrameResult::Call(outcome) => outcome,
            _ => return Err(SubcallError::UnexpectedFrameResult),
        };

        let child_success = outcome.result.result.is_ok();
        let child_output = outcome.result.output.clone();
        let encode_gas = abi_encode_gas(child_output.len());

        // ABI-encode (bool success, bytes returnData) matching the declared interface.
        // The precompile always succeeds; the caller inspects the bool to determine
        // whether the child call succeeded or reverted.
        let encoded = ICallFrom::callFromCall::abi_encode_returns(&ICallFrom::callFromReturn {
            success: child_success,
            returnData: child_output,
        });

        Ok(SubcallCompletionResult {
            output: encoded.into(),
            success: true,
            gas_overhead: encode_gas,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Bytes;
    use revm::interpreter::{CallOutcome, Gas, InstructionResult, InterpreterResult};

    /// Guard against silent upstream changes to the EVM COPY gas cost.
    /// An unexpected change would alter `abi_decode_gas` and `abi_encode_gas` results,
    /// effectively creating an unintentional hardfork.
    #[test]
    fn evm_copy_gas_cost_is_3() {
        assert_eq!(
            gas::COPY,
            3,
            "revm COPY gas cost changed — review abi_decode_gas/abi_encode_gas impact"
        );
    }

    #[test]
    fn abi_encode_gas_base_plus_per_word() {
        // 0 bytes → base only (no per-word charge since div_ceil(0, 32) = 0)
        assert_eq!(abi_encode_gas(0), ABI_ENCODE_BASE_GAS);
        // 1 byte → 1 word
        assert_eq!(abi_encode_gas(1), ABI_ENCODE_BASE_GAS + gas::COPY);
        // 32 bytes → 1 word
        assert_eq!(abi_encode_gas(32), ABI_ENCODE_BASE_GAS + gas::COPY);
        // 33 bytes → 2 words
        assert_eq!(abi_encode_gas(33), ABI_ENCODE_BASE_GAS + 2 * gas::COPY);
        // 64 bytes → 2 words
        assert_eq!(abi_encode_gas(64), ABI_ENCODE_BASE_GAS + 2 * gas::COPY);
    }

    /// Guard against `trace_child_call` and `init_subcall` diverging.
    ///
    /// Both methods share `decode_child_call`, but if someone bypasses it in one
    /// path, the trace identity would silently drift from the executed identity.
    /// This test asserts that caller, target, scheme, value, and calldata match.
    /// Gas limit is intentionally excluded — `ArcEvm::init_subcall` recomputes the
    /// child's limit after account access costs, and the trace node reports the gas
    /// forwarded to the precompile instead.
    #[test]
    fn trace_child_call_matches_init_subcall() {
        use alloy_primitives::address;
        use alloy_sol_types::SolCall;
        use revm::interpreter::interpreter_action::{CallInput, CallScheme, CallValue};

        let precompile = CallFromPrecompile;
        let sender = address!("e000000000000000000000000000000000000001");
        let target = address!("c000000000000000000000000000000000000002");
        let child_data: Vec<u8> = vec![0x42, 0x43];
        let gas_limit: u64 = 100_000;

        let calldata = ICallFrom::callFromCall {
            sender,
            target,
            data: child_data.clone().into(),
        }
        .abi_encode();

        let inputs = CallInputs {
            scheme: CallScheme::Call,
            target_address: CALL_FROM_ADDRESS,
            bytecode_address: CALL_FROM_ADDRESS,
            known_bytecode: (B256::ZERO, Bytecode::default()),
            value: CallValue::Transfer(U256::ZERO),
            input: CallInput::Bytes(calldata.into()),
            gas_limit,
            is_static: false,
            caller: address!("c000000000000000000000000000000000000001"),
            return_memory_offset: 0..0,
            reservoir: 0,
            charged_new_account_state_gas: false,
        };

        let init_result = precompile
            .init_subcall(&inputs)
            .expect("init_subcall should succeed");
        let trace_result = precompile
            .trace_child_call(&inputs)
            .expect("trace_child_call should return Some for valid input");

        let init_child = &*init_result.child_inputs;

        assert_eq!(trace_result.caller, init_child.caller, "caller mismatch");
        assert_eq!(
            trace_result.target_address, init_child.target_address,
            "target_address mismatch"
        );
        assert_eq!(
            trace_result.bytecode_address, init_child.bytecode_address,
            "bytecode_address mismatch"
        );
        assert_eq!(trace_result.scheme, init_child.scheme, "scheme mismatch");
        assert_eq!(trace_result.value, init_child.value, "value mismatch");
        assert_eq!(trace_result.input, init_child.input, "input mismatch");
        assert_eq!(
            trace_result.is_static, init_child.is_static,
            "is_static mismatch"
        );
    }

    fn make_call_frame_result(result: InstructionResult, output: Bytes) -> FrameResult {
        FrameResult::Call(CallOutcome {
            result: InterpreterResult::new(result, output, Gas::new(0)),
            memory_offset: 0..0,
            was_precompile_called: false,
            precompile_call_logs: Default::default(),
            charged_new_account_state_gas: false,
        })
    }

    fn empty_continuation() -> SubcallContinuationData {
        SubcallContinuationData {
            state: Box::new(()),
        }
    }

    #[test]
    fn complete_subcall_child_success_encodes_success_true() {
        let precompile = CallFromPrecompile;
        let output: Bytes = vec![0xde, 0xad, 0xbe, 0xef].into();
        let child = make_call_frame_result(InstructionResult::Return, output.clone());

        let completion = precompile
            .complete_subcall(empty_continuation(), &child)
            .expect("Call frame result should produce Ok");

        let decoded = ICallFrom::callFromCall::abi_decode_returns(&completion.output)
            .expect("output should decode as callFrom return");
        assert!(decoded.success, "child Return ⇒ success=true");
        assert_eq!(decoded.returnData.as_ref(), output.as_ref());
        assert_eq!(completion.gas_overhead, abi_encode_gas(output.len()));
        assert!(
            completion.success,
            "precompile completion is always success=true; the caller inspects the encoded bool"
        );
    }

    #[test]
    fn complete_subcall_child_revert_encodes_success_false() {
        let precompile = CallFromPrecompile;
        let revert_output: Bytes = vec![0x08, 0xc3, 0x79, 0xa0].into();
        let child = make_call_frame_result(InstructionResult::Revert, revert_output.clone());

        let completion = precompile
            .complete_subcall(empty_continuation(), &child)
            .expect("Call frame result with Revert should still produce Ok");

        let decoded = ICallFrom::callFromCall::abi_decode_returns(&completion.output)
            .expect("output should decode as callFrom return");
        assert!(!decoded.success, "child Revert ⇒ success=false");
        assert_eq!(decoded.returnData.as_ref(), revert_output.as_ref());
        assert_eq!(completion.gas_overhead, abi_encode_gas(revert_output.len()));
    }

    #[test]
    fn complete_subcall_non_call_frame_result_errors() {
        use revm_interpreter::CreateOutcome;

        let precompile = CallFromPrecompile;
        let create_result = FrameResult::Create(CreateOutcome::new(
            InterpreterResult::new(InstructionResult::Return, Bytes::new(), Gas::new(0)),
            None,
        ));

        let result = precompile.complete_subcall(empty_continuation(), &create_result);
        assert!(
            matches!(result, Err(SubcallError::UnexpectedFrameResult)),
            "non-Call FrameResult must yield UnexpectedFrameResult"
        );
    }

    fn call_from_inputs(data: Vec<u8>, gas_limit: u64) -> CallInputs {
        use alloy_primitives::address;
        use alloy_sol_types::SolCall;
        use revm::interpreter::interpreter_action::{CallInput, CallScheme, CallValue};

        let calldata = ICallFrom::callFromCall {
            sender: address!("e000000000000000000000000000000000000001"),
            target: address!("c000000000000000000000000000000000000002"),
            data: data.into(),
        }
        .abi_encode();

        CallInputs {
            scheme: CallScheme::Call,
            target_address: CALL_FROM_ADDRESS,
            bytecode_address: CALL_FROM_ADDRESS,
            known_bytecode: (B256::ZERO, Bytecode::default()),
            value: CallValue::Transfer(U256::ZERO),
            input: CallInput::Bytes(calldata.into()),
            gas_limit,
            is_static: false,
            caller: address!("c000000000000000000000000000000000000001"),
            return_memory_offset: 0..0,
            reservoir: 0,
            charged_new_account_state_gas: false,
        }
    }

    #[test]
    fn abi_decode_gas_base_plus_per_word() {
        // 0 bytes → base only (div_ceil(0, 32) = 0)
        assert_eq!(abi_decode_gas(0), ABI_DECODE_BASE_GAS);
        // 1 byte → 1 word
        assert_eq!(abi_decode_gas(1), ABI_DECODE_BASE_GAS + gas::COPY);
        // 32 bytes → 1 word
        assert_eq!(abi_decode_gas(32), ABI_DECODE_BASE_GAS + gas::COPY);
        // 33 bytes → 2 words
        assert_eq!(abi_decode_gas(33), ABI_DECODE_BASE_GAS + 2 * gas::COPY);
        // 64 bytes → 2 words
        assert_eq!(abi_decode_gas(64), ABI_DECODE_BASE_GAS + 2 * gas::COPY);
    }

    #[test]
    fn init_subcall_below_abi_decode_overhead_returns_insufficient_gas() {
        let precompile = CallFromPrecompile;
        // Empty data: overhead = abi_decode_gas(0). One gas short must revert.
        let inputs = call_from_inputs(vec![], abi_decode_gas(0) - 1);
        assert!(
            matches!(
                precompile.init_subcall(&inputs),
                Err(SubcallError::InsufficientGas(_))
            ),
            "gas_limit one below the ABI decode overhead must return InsufficientGas"
        );
    }

    #[test]
    fn init_subcall_at_abi_decode_overhead_succeeds() {
        let precompile = CallFromPrecompile;
        // Exactly the overhead leaves zero gas for the child but still completes init.
        let inputs = call_from_inputs(vec![], abi_decode_gas(0));
        let result = precompile
            .init_subcall(&inputs)
            .expect("gas_limit equal to overhead should succeed");
        assert_eq!(result.gas_overhead, abi_decode_gas(0));
    }

    #[test]
    fn init_subcall_below_per_word_overhead_returns_insufficient_gas() {
        let precompile = CallFromPrecompile;
        // 33 bytes → 2 words → overhead = base + 2*COPY. One gas short must revert.
        let data = vec![0u8; 33];
        let overhead = abi_decode_gas(data.len());
        let inputs = call_from_inputs(data, overhead - 1);
        assert!(
            matches!(
                precompile.init_subcall(&inputs),
                Err(SubcallError::InsufficientGas(_))
            ),
            "nonempty data: gas below base+per-word overhead must return InsufficientGas"
        );
    }

    #[test]
    fn init_subcall_child_input_shares_parent_buffer() {
        let precompile = CallFromPrecompile;
        let data = vec![0x42; 100];
        let inputs = call_from_inputs(data.clone(), 100_000);
        let result = precompile
            .init_subcall(&inputs)
            .expect("valid callFrom input should succeed");

        let (CallInput::Bytes(parent), CallInput::Bytes(child)) =
            (&inputs.input, &result.child_inputs.input)
        else {
            panic!("callFrom inputs are bytes");
        };
        assert_eq!(child.as_ref(), data.as_slice());
        let parent = parent.as_ptr_range();
        let child = child.as_ptr_range();
        assert!(
            parent.start <= child.start && child.end <= parent.end,
            "child calldata was copied out of the parent input"
        );
    }
}

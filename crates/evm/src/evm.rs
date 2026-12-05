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

use crate::assembler::ArcBlockAssembler;
use crate::executor::ArcBlockExecutor;
use crate::frame_result::{create_frame_result, create_oog_frame_result, BeforeFrameInitResult};
use crate::log::create_eip7708_transfer_log;
use alloc::borrow::Cow;
use alloc::sync::Arc;
use alloy_consensus::BlockHeader as _;
use alloy_eips::Decodable2718;
use alloy_evm::eth::EthEvmContext;
use alloy_evm::{
    block::{state::StateDB, BlockExecutorFactory},
    eth::EthBlockExecutionCtx,
    precompiles::PrecompilesMap,
    Evm as AlloyEvmTrait, EvmFactory,
};
use arc_consensus_types::header::ArcHeader;
use arc_consensus_types::payload::ArcExecutionData;
use arc_execution_config::chainspec::StockHeaderChainSpec;
use arc_execution_config::hardforks::{ArcHardfork, ArcHardforkFlags};
use arc_execution_config::native_coin_control::{
    compute_is_blocklisted_storage_slot, is_blocklisted_status,
};
use arc_precompiles::helpers::{
    ERR_BLOCKED_ADDRESS, ERR_SELFDESTRUCTED_BALANCE_INCREASED, ERR_ZERO_ADDRESS,
};
use arc_precompiles::NATIVE_COIN_CONTROL_ADDRESS;
use arc_primitives::{ArcBlock, ArcPrimitives, ArcReceipt, ArcTxEnvelope};
use core::fmt::Debug;
use core::num::NonZeroUsize;
use reth_ethereum::evm::revm::context::block::BlockEnv;
use reth_ethereum::evm::revm::primitives::U256;
use reth_ethereum::{
    evm::{
        primitives::{Database, EvmEnv, NextBlockEnvAttributes},
        revm::{
            context::{Context, ContextTr, JournalTr, TxEnv},
            context_interface::result::{EVMError, HaltReason},
            db::State,
            inspector::{Inspector, NoOpInspector},
            interpreter::interpreter::EthInterpreter,
            primitives::hardfork::SpecId,
        },
        EthEvmConfig,
    },
    node::api::ConfigureEvm,
    primitives::{Log, SealedBlock, SealedHeader},
};
use reth_evm::execute::{BlockBuilder, BlockExecutionError};
use reth_evm::BlockExecutorForEvm;
use reth_evm::{ConfigureEngineEvm, EvmEnvFor, ExecutableTxIterator, ExecutionCtxFor};
use reth_primitives_traits::{NodePrimitives, SignedTransaction};
use reth_storage_errors::any::AnyError;
use revm::bytecode::opcode::SELFDESTRUCT;
use revm::context_interface::result::ResultAndState;
use revm::handler::evm::{ContextDbError, FrameInitResult};
use revm::handler::instructions::InstructionProvider;
use revm::handler::{EvmTr, FrameInitOrResult, FrameResult, FrameTr, Handler, ItemOrResult};
use revm::inspector::{InspectorEvmTr, InspectorHandler, JournalExt};
use revm::state::AccountInfo;
use revm::Database as RevmDatabase;
use revm::ExecuteEvm;
use revm::SystemCallEvm;
use revm::{
    context::{
        result::{ExecResultAndState, ExecutionResult, InvalidTransaction},
        ContextSetters, Evm as RevmEvm,
    },
    handler::{instructions::EthInstructions, EthFrame, PrecompileProvider},
    interpreter::{CallOutcome, Gas, InstructionResult, InterpreterResult},
    state::EvmState,
    InspectEvm,
};
use revm_context_interface::journaled_state::{JournalCheckpoint, JournalLoadError};
use revm_context_interface::{ContextError, FrameStack, Transaction};
use revm_handler::SystemCallTx;
use revm_interpreter::interpreter_action::FrameInit;
use revm_interpreter::{CallScheme, CreateScheme, FrameInput, Instruction};
use revm_primitives::{Address, Bytes, B256};
use std::collections::{HashMap, HashSet};

use crate::handler::ArcEvmHandler;
use crate::opcode::{
    arc_network_selfdestruct, arc_network_selfdestruct_zero7, arc_network_selfdestruct_zero8,
};
use crate::subcall::{SubcallContinuation, SubcallRegistry};
use arc_execution_config::chainspec::{ArcChainSpec, BlockGasLimitProvider};
use arc_execution_config::protocol_config::{expected_gas_limit, retrieve_fee_params};
use arc_precompiles::call_from::{CallFromPrecompile, CALL_FROM_ADDRESS};
use arc_precompiles::precompile_provider::ArcPrecompileProvider;
use arc_precompiles::subcall::SubcallPrecompile;
use revm::interpreter::interpreter_action::CallInputs;

/// Flat gas cost charged for rejected subcall dispatches (unauthorized caller, wrong scheme,
/// value attached, sender spoofing, init_subcall errors). Charged by `init_subcall_revert`
/// calls. Prevents zero-cost probing of subcall precompile addresses.
const SUBCALL_DISPATCH_COST: u64 = 100;

/// Default per-transaction cap on call input bytes passed to an inspector.
pub const MAX_TRACE_BYTES_DEFAULT: NonZeroUsize =
    NonZeroUsize::new(64 * 1024 * 1024).expect("literal is non-zero");

fn insert_arc_selfdestruct_instruction<DB: Database>(
    instruction: &mut EthInstructions<EthInterpreter, EthEvmContext<DB>>,
    hardfork_flags: ArcHardforkFlags,
) {
    if hardfork_flags.is_active(ArcHardfork::Zero8) {
        instruction.insert_instruction(
            SELFDESTRUCT,
            Instruction::new(arc_network_selfdestruct_zero8),
            5000,
        );
    } else if hardfork_flags.is_active(ArcHardfork::Zero7) {
        instruction.insert_instruction(
            SELFDESTRUCT,
            Instruction::new(arc_network_selfdestruct_zero7),
            5000,
        );
    } else {
        instruction.insert_instruction(
            SELFDESTRUCT,
            Instruction::new(arc_network_selfdestruct),
            5000,
        );
    }
}

/// Construct a revert `FrameResult` for a subcall precompile rejection.
fn init_subcall_revert(message: &str, call_inputs: &CallInputs) -> FrameResult {
    let revert_bytes = arc_precompiles::helpers::revert_message_to_bytes(message);
    let mut gas = Gas::new(call_inputs.gas_limit);
    // Charge a flat dispatch cost. If the caller doesn't have enough gas, consume all of it.
    if !gas.record_regular_cost(SUBCALL_DISPATCH_COST) {
        gas.spend_all();
    }
    let result = InterpreterResult::new(InstructionResult::Revert, revert_bytes, gas);
    FrameResult::Call(CallOutcome {
        result,
        memory_offset: call_inputs.return_memory_offset.clone(),
        was_precompile_called: true,
        charged_new_account_state_gas: call_inputs.charged_new_account_state_gas,
        precompile_call_logs: Default::default(),
    })
}

/// Construct an OOG `FrameResult` for a subcall that exceeded its gas budget.
fn subcall_oog(
    gas: Gas,
    return_memory_offset: std::ops::Range<usize>,
    charged_new_account_state_gas: bool,
) -> FrameResult {
    FrameResult::Call(CallOutcome {
        result: InterpreterResult::new(InstructionResult::OutOfGas, Bytes::new(), gas),
        memory_offset: return_memory_offset,
        was_precompile_called: true,
        charged_new_account_state_gas,
        precompile_call_logs: Default::default(),
    })
}

/// Reject a subcall in static context. Mirrors `InstructionResult::CallNotAllowedInsideStatic`
/// halt semantics and the precompile-helper `check_staticcall` path: consume all caller gas.
fn init_subcall_static_revert(call_inputs: &CallInputs) -> FrameResult {
    let revert_bytes = arc_precompiles::helpers::revert_message_to_bytes(
        "subcall precompiles cannot be invoked in static context",
    );
    let mut gas = Gas::new(call_inputs.gas_limit);
    gas.spend_all();
    let result = InterpreterResult::new(InstructionResult::Revert, revert_bytes, gas);
    FrameResult::Call(CallOutcome {
        result,
        memory_offset: call_inputs.return_memory_offset.clone(),
        was_precompile_called: true,
        charged_new_account_state_gas: call_inputs.charged_new_account_state_gas,
        precompile_call_logs: Default::default(),
    })
}

/// Loads an account with code, recording its EIP-2929 access cost on `gas`.
/// Skips the DB load when the account is cold and `gas` can't cover it,
/// preventing warming as a side-effect of an intentional OOG.
/// Returns `None` on OOG (caller should `spend_all` and return).
fn load_account_with_code_metered<J: JournalTr>(
    journal: &mut J,
    address: Address,
    gas: &mut Gas,
) -> Result<Option<AccountInfo>, <J::Database as revm::database_interface::Database>::Error> {
    let skip_cold_load = gas.remaining() < revm_interpreter::gas::COLD_ACCOUNT_ACCESS_COST;

    match journal.load_account_info_skip_cold_load(address, true, skip_cold_load) {
        Ok(info) => {
            let cost = if info.is_cold {
                revm_interpreter::gas::COLD_ACCOUNT_ACCESS_COST
            } else {
                revm_interpreter::gas::WARM_STORAGE_READ_COST
            };
            if !gas.record_regular_cost(cost) {
                return Ok(None);
            }
            Ok(Some(info.account.into_owned()))
        }
        Err(JournalLoadError::ColdLoadSkipped) => Ok(None),
        Err(JournalLoadError::DBError(err)) => Err(err),
    }
}

#[derive(Debug)]
pub struct ArcEvm<CTX, INSP, I, P, F = EthFrame<EthInterpreter>> {
    /// Inner EVM type.
    pub inner: RevmEvm<CTX, INSP, I, P, F>,
    pub inspect: bool,
    /// Feature flags for Arc hardforks active at the current block.
    pub hardfork_flags: ArcHardforkFlags,
    /// Registry of subcall-capable precompiles.
    subcall_registry: Arc<SubcallRegistry>,
    /// Active subcall continuations, keyed by the precompile call's depth.
    subcall_continuations: HashMap<usize, SubcallContinuation>,
    /// Per-transaction cap on the call input bytes a tracer can retain.
    max_trace_bytes: NonZeroUsize,
    /// Upper bound on the call input bytes a tracer can retain in the current transaction.
    trace_input_bytes: usize,
}

/// ArcEvm implementation, wrapping an inner revm EVM instance to apply handler
/// 1. Hook frame_init to add the EIP-7708 Transfer event log.
/// 2. Add the blocklist check for each frame.
/// 3. Check static context to the precompiles.
impl<CTX: ContextTr, INSP, P> ArcEvm<CTX, INSP, EthInstructions<EthInterpreter, CTX>, P> {
    /// Create a new Arc EVM.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: CTX,
        inspector: INSP,
        precompiles: P,
        instruction: EthInstructions<EthInterpreter, CTX>,
        inspect: bool,
        hardfork_flags: ArcHardforkFlags,
        subcall_registry: Arc<SubcallRegistry>,
    ) -> Self {
        Self {
            inner: RevmEvm {
                ctx,
                inspector,
                instruction,
                precompiles,
                frame_stack: FrameStack::new(),
            },
            inspect,
            hardfork_flags,
            subcall_registry,
            subcall_continuations: HashMap::new(),
            max_trace_bytes: MAX_TRACE_BYTES_DEFAULT,
            trace_input_bytes: 0,
        }
    }

    /// Sets the per-transaction cap on the call input bytes a tracer can retain.
    pub fn with_max_trace_bytes(mut self, max_trace_bytes: NonZeroUsize) -> Self {
        self.max_trace_bytes = max_trace_bytes;
        self
    }
}

/// Extracts transfer parameters (from, to, amount) from a Call frame input.
/// Returns None if the call scheme doesn't involve a value transfer.
fn extract_call_transfer_params(
    inputs: &revm_interpreter::CallInputs,
) -> Option<(Address, Address, U256)> {
    match inputs.scheme {
        CallScheme::DelegateCall | CallScheme::StaticCall | CallScheme::CallCode => None,
        CallScheme::Call => Some((
            inputs.transfer_from(),
            inputs.transfer_to(),
            inputs.transfer_value().unwrap_or(U256::ZERO),
        )),
    }
}

fn frame_gas_limit(frame_input: &FrameInit) -> u64 {
    match &frame_input.frame_input {
        FrameInput::Call(inputs) => inputs.gas_limit,
        FrameInput::Create(inputs) => inputs.gas_limit(),
        FrameInput::Empty => 0,
    }
}

/// Creates a revert that charges the actual SLOAD gas cost when metered, or OOGs if the
/// frame's gas budget is insufficient.
fn metered_revert(
    frame_input: &FrameInit,
    meter_sloads: bool,
    gas_cost: u64,
    reason: &str,
) -> BeforeFrameInitResult {
    let gas_spent = if meter_sloads { gas_cost } else { 0 };
    if gas_spent > 0 && frame_gas_limit(frame_input) < gas_spent {
        BeforeFrameInitResult::Reverted(create_oog_frame_result(frame_input))
    } else {
        BeforeFrameInitResult::Reverted(create_frame_result(frame_input, reason, gas_spent))
    }
}

/// Defensive revert for when a subcall interception fires on a non-Call frame.
/// This should never happen (the caller in `frame_init` checks for Call), but
/// avoids panicking in production.
fn non_call_frame_revert<F, E>(frame_input: &FrameInit) -> Result<ItemOrResult<F, FrameResult>, E> {
    Ok(ItemOrResult::Result(create_frame_result(
        frame_input,
        "internal error: subcall interception on non-Call frame",
        0,
    )))
}

/// Resolves any `SharedBuffer` call input to concrete `Bytes`.
///
/// # Warning
///
/// Resolve the buffer before calling any child frames that could overwrite it.
///
/// Precompiles receive `CallInputs` but cannot dereference `SharedBuffer` references
/// because they lack access to the EVM context. This must be called before dispatching
/// to a subcall precompile's `init_subcall` method.
fn resolve_shared_buffer(ctx: &impl ContextTr, frame_input: &mut FrameInit) {
    if let FrameInput::Call(ref mut inputs) = frame_input.frame_input {
        if let revm::interpreter::interpreter_action::CallInput::SharedBuffer(_) = &inputs.input {
            let resolved = inputs.input.bytes(ctx);
            inputs.input = revm::interpreter::interpreter_action::CallInput::Bytes(resolved);
        }
    }
}

/// Returns whether a transfer log should be emitted for the given frame init result.
///
/// A log is kept when the call/create completed successfully.
/// CREATE results that succeed but have no address (nonce overflow) are excluded because
/// value was not actually transferred.
fn should_emit_transfer_log_for_result(result: &FrameResult) -> bool {
    match result {
        FrameResult::Create(create_outcome) => {
            create_outcome.instruction_result().is_ok() && create_outcome.address.is_some()
        }
        FrameResult::Call(call_outcome) => call_outcome.instruction_result().is_ok(),
    }
}

/// Returns whether a transfer log should be emitted for the given frame init outcome.
///
/// For `Item` (pending execution), always emit — REVM's internal frame checkpoint will
/// revert it if the frame later fails. For `Result` (synchronous completion), delegate
/// to [`should_emit_transfer_log_for_result`].
fn should_emit_transfer_log<T>(frame_res: &ItemOrResult<T, FrameResult>) -> bool {
    match frame_res {
        ItemOrResult::Item(_) => true,
        ItemOrResult::Result(result) => should_emit_transfer_log_for_result(result),
    }
}

/// Returns `true` if `frame_input` targets a precompile address.
///
/// Only CALL frames can target precompiles; CREATE never does.
fn is_precompile_call<CTX: ContextTr>(
    frame_input: &FrameInit,
    precompiles: &impl PrecompileProvider<CTX, Output = InterpreterResult>,
) -> bool {
    match &frame_input.frame_input {
        FrameInput::Call(inputs) => precompiles.contains(&inputs.bytecode_address),
        _ => false,
    }
}

/// Outcome of [`ArcEvm::checked_frame_init`].
///
/// Returning owned data (rather than a `FrameInitResult` reference) resolves borrow-checker
/// conflicts: the caller can reborrow individual fields of `self` after the method returns.
enum FrameInitOutcome {
    /// Frame was pushed onto the stack; the execution loop will drive it.
    Pushed,
    /// Frame completed immediately (e.g. empty bytecode, allowlist rejection).
    Immediate(FrameResult),
}

/// Mirrors `Evm::frame_init` from revm-handler, but takes individual field references instead
/// of `&mut self`. This enables borrow splitting at the call site: the returned reference borrows
/// only `frame_stack`, leaving `ctx` and other fields accessible.
///
/// See [`revm::handler::EvmTr::frame_init`] for the original.
fn init_frame<'fs, CTX, P>(
    frame_stack: &'fs mut FrameStack<EthFrame<EthInterpreter>>,
    ctx: &mut CTX,
    precompiles: &mut P,
    frame_input: FrameInit,
) -> Result<FrameInitResult<'fs, EthFrame<EthInterpreter>>, ContextDbError<CTX>>
where
    CTX: ContextTr,
    P: PrecompileProvider<CTX, Output = InterpreterResult>,
{
    let is_first_init = frame_stack.index().is_none();
    let new_frame = if is_first_init {
        frame_stack.start_init()
    } else {
        frame_stack.get_next()
    };

    let res = EthFrame::init_with_context(new_frame, ctx, precompiles, frame_input)?;

    Ok(res.map_item(|token| {
        if is_first_init {
            unsafe { frame_stack.end_init(token) };
        } else {
            unsafe { frame_stack.push(token) };
        }
        frame_stack.get()
    }))
}

fn frame_init_outcome(
    frame_res: FrameInitResult<'_, EthFrame<EthInterpreter>>,
) -> FrameInitOutcome {
    match frame_res {
        ItemOrResult::Item(_) => FrameInitOutcome::Pushed,
        ItemOrResult::Result(result) => FrameInitOutcome::Immediate(result),
    }
}

/// ArcEvm implementation for customized operations.
impl<CTX: ContextTr, INSP, I, P> ArcEvm<CTX, INSP, I, P> {
    /// Checks if an address is blocklisted by reading from the native coin control precompile storage.
    ///
    /// Returns `(is_blocklisted, is_cold)`. The `is_cold` flag, together with the `sload_cost`
    /// and `metered_revert` plumbing it feeds, is retained as dormant infrastructure: blocklist
    /// SLOADs are currently unmetered (callers pass `meter_sloads = false` and the cost is
    /// discarded), but the wiring is kept so re-enabling metering is a single-flag flip rather
    /// than a re-architecture.
    ///
    /// Note: This calls `journal.sload()` directly, bypassing the interpreter, so revm does not
    /// automatically meter gas for these reads.
    fn is_address_blocklisted(
        &mut self,
        address: Address,
    ) -> Result<(bool, bool), ContextDbError<CTX>> {
        let storage_slot = compute_is_blocklisted_storage_slot(address).into();

        // Read blocklist status: non-zero value means blocklisted
        let state_load = self
            .inner
            .ctx
            .journal_mut()
            .sload(NATIVE_COIN_CONTROL_ADDRESS, storage_slot)?;

        Ok((is_blocklisted_status(state_load.data), state_load.is_cold))
    }

    fn sload_cost(&self, is_cold: bool) -> u64 {
        if is_cold {
            revm_interpreter::gas::COLD_SLOAD_COST
        } else {
            revm_interpreter::gas::WARM_STORAGE_READ_COST
        }
    }

    /// Extracts transfer parameters (from, to, amount) from a Create frame input.
    ///
    /// For value-carrying CREATE2 frames, this also normalizes the frame scheme to
    /// `CreateScheme::Custom { address }` after deriving the address, so revm reuses
    /// the precomputed address during frame initialization instead of hashing initcode again.
    ///
    /// Returns None if value is zero or scheme is already Custom.
    fn extract_and_normalize_create_transfer_params(
        &mut self,
        inputs: &mut revm_interpreter::CreateInputs,
        depth: usize,
    ) -> Result<Option<(Address, Address, U256)>, ContextDbError<CTX>> {
        if inputs.value().is_zero() {
            return Ok(None);
        }

        match inputs.scheme() {
            CreateScheme::Create => {
                let nonce = if depth == 0 {
                    // First frame: use transaction nonce directly
                    self.inner.ctx.tx().nonce()
                } else {
                    // Nested frame: look up nonce in journal
                    self.inner
                        .ctx
                        .journal_mut()
                        .load_account(inputs.caller())?
                        .info
                        .nonce
                };
                Ok(Some((
                    inputs.caller(),
                    inputs.created_address(nonce),
                    inputs.value(),
                )))
            }
            CreateScheme::Create2 { salt: _ } => {
                // Nonce doesn't matter for CREATE2
                let created_address = inputs.created_address(0);
                // Arc needs the created address before revm initializes the create frame
                // for blocklist checks and transfer logs. Normalize the frame to a custom
                // create so revm reuses the precomputed address instead of hashing the
                // initcode a second time. This can be removed after upgrading to a
                // revm release containing bluealloy/revm#3664.
                inputs.set_scheme(CreateScheme::Custom {
                    address: created_address,
                });
                Ok(Some((inputs.caller(), created_address, inputs.value())))
            }
            CreateScheme::Custom { address: _ } => Ok(None),
        }
    }

    /// Checks blocklist status for transfer participants and returns appropriate result.
    fn check_blocklist_and_create_log(
        &mut self,
        from: Address,
        to: Address,
        amount: U256,
        frame_input: &FrameInit,
    ) -> Result<BeforeFrameInitResult, ContextDbError<CTX>> {
        // Meter SLOAD gas on revert for nested frames (depth > 0).
        // Currently SLOAD gas metering is disabled — blocklist checks are unmetered.
        let meter_sloads = false;

        // Reject CALL/CREATE value transfers involving the zero address.
        // This prevents accidental burn/mint semantics at the EVM execution layer.
        //
        // Note: this check only applies to CALL/CREATE frame value transfers — it does NOT
        // affect the NativeCoinAuthority precompile, which legitimately uses Address::ZERO in
        // ERC-20 Transfer events for mint (from=0x0) and burn (to=0x0). The precompile operates
        // via direct journal balance mutations within its own frame, never triggering frame_init.
        if from == Address::ZERO || to == Address::ZERO {
            return Ok(BeforeFrameInitResult::Reverted(create_frame_result(
                frame_input,
                ERR_ZERO_ADDRESS,
                0,
            )));
        }

        let (from_blocklisted, from_is_cold) = self.is_address_blocklisted(from)?;
        let from_sload_cost = self.sload_cost(from_is_cold);

        if from_blocklisted {
            return Ok(metered_revert(
                frame_input,
                meter_sloads,
                from_sload_cost,
                ERR_BLOCKED_ADDRESS,
            ));
        }

        let (to_blocklisted, to_is_cold) = self.is_address_blocklisted(to)?;
        let to_sload_cost = self.sload_cost(to_is_cold);

        // Both are PRECOMPILE_SLOAD_GAS_COST (2,100); sum fits in u64
        #[allow(clippy::arithmetic_side_effects)]
        let total_sload_cost = from_sload_cost + to_sload_cost;

        if to_blocklisted {
            return Ok(metered_revert(
                frame_input,
                meter_sloads,
                total_sload_cost,
                ERR_BLOCKED_ADDRESS,
            ));
        }
        // Probe inside a checkpoint once the cold-state preserving behavior is active, so this
        // unmetered selfdestructed-target check does not leave a previously-cold account warm.
        let target_is_selfdestructed = {
            let journal = self.inner.journal_mut();
            if self.hardfork_flags.is_active(ArcHardfork::Zero7) {
                let checkpoint = journal.checkpoint();
                let result = journal
                    .load_account(to)
                    .map(|target_account| target_account.is_selfdestructed());
                journal.checkpoint_revert(checkpoint);
                result?
            } else {
                journal
                    .load_account(to)
                    .map(|target_account| target_account.is_selfdestructed())?
            }
        };

        if target_is_selfdestructed {
            return Ok(metered_revert(
                frame_input,
                meter_sloads,
                total_sload_cost,
                ERR_SELFDESTRUCTED_BALANCE_INCREASED,
            ));
        }

        if from == to {
            // EIP-7708: self-transfers do not emit a log.
            Ok(BeforeFrameInitResult::Checked(total_sload_cost))
        } else {
            Ok(BeforeFrameInitResult::Log(
                create_eip7708_transfer_log(from, to, amount),
                total_sload_cost,
            ))
        }
    }

    pub(crate) fn before_frame_init(
        &mut self,
        frame_input: &mut FrameInit,
    ) -> Result<BeforeFrameInitResult, ContextDbError<CTX>> {
        // Extract transfer parameters based on frame type
        let transfer_params = match &mut frame_input.frame_input {
            FrameInput::Empty => None,
            FrameInput::Create(inputs) => {
                self.extract_and_normalize_create_transfer_params(inputs, frame_input.depth)?
            }
            FrameInput::Call(inputs) => extract_call_transfer_params(inputs),
        };

        // Process transfer if present and non-zero
        match transfer_params {
            Some((from, to, amount)) if !amount.is_zero() => {
                self.check_blocklist_and_create_log(from, to, amount, frame_input)
            }
            _ => Ok(BeforeFrameInitResult::None),
        }
    }
}

// Implement EvmTr for ArcEvm
// ref: op-revm v12.0.1 implementation https://github.com/bluealloy/revm/blob/v97/crates/op-revm/src/evm.rs#L95
impl<CTX, INSP, I, P> EvmTr for ArcEvm<CTX, INSP, I, P>
where
    CTX: ContextTr,
    I: InstructionProvider<Context = CTX, InterpreterTypes = EthInterpreter>,
    P: PrecompileProvider<CTX, Output = InterpreterResult>,
{
    type Context = CTX;
    type Instructions = I;
    type Precompiles = P;
    type Frame = EthFrame<EthInterpreter>;

    #[inline]
    fn all(
        &self,
    ) -> (
        &Self::Context,
        &Self::Instructions,
        &Self::Precompiles,
        &FrameStack<Self::Frame>,
    ) {
        self.inner.all()
    }

    #[inline]
    fn all_mut(
        &mut self,
    ) -> (
        &mut Self::Context,
        &mut Self::Instructions,
        &mut Self::Precompiles,
        &mut FrameStack<Self::Frame>,
    ) {
        self.inner.all_mut()
    }

    /// Initializes the frame for the given frame input. Frame is pushed to the frame stack.
    #[inline]
    fn frame_init(
        &mut self,
        mut frame_input: <EthFrame as FrameTr>::FrameInit,
    ) -> Result<FrameInitResult<'_, Self::Frame>, ContextDbError<CTX>> {
        // Subcall precompiles must be checked first: they reject value transfers, so
        // the parent's `before_frame_init` is a no-op (no transfer to check). Running
        // `checked_frame_init` for the parent would incorrectly push a frame for the
        // precompile address onto the stack.
        if let FrameInput::Call(ref call_inputs) = frame_input.frame_input {
            if let Some((precompile, allowed_callers)) =
                self.subcall_registry.get(&call_inputs.target_address)
            {
                if !allowed_callers.is_allowed(&call_inputs.caller) {
                    return Ok(ItemOrResult::Result(init_subcall_revert(
                        "unauthorized caller",
                        call_inputs,
                    )));
                }

                // Clone precompile to release the immutable borrow on self.subcall_registry
                // before taking &mut self for before_frame_init.
                let precompile = precompile.clone();

                // Defense-in-depth: run before_frame_init on the parent frame even though
                // subcall precompiles currently reject value transfers (making this a no-op).
                // If a future subcall precompile allows value, the log needs to be handled here.
                match self.before_frame_init(&mut frame_input)? {
                    BeforeFrameInitResult::Reverted(res) => {
                        return Ok(ItemOrResult::Result(res));
                    }
                    BeforeFrameInitResult::Log(..)
                    | BeforeFrameInitResult::Checked(_)
                    | BeforeFrameInitResult::None => {}
                }

                return self.init_subcall(frame_input, precompile);
            }
        }

        // Standard path: blocklist checks, revm frame init, transfer log.
        match self.checked_frame_init(frame_input)? {
            FrameInitOutcome::Pushed => Ok(ItemOrResult::Item(self.inner.frame_stack.get())),
            FrameInitOutcome::Immediate(result) => Ok(ItemOrResult::Result(result)),
        }
    }

    /// Run the frame from the top of the stack. Returns the frame init or result.
    #[inline]
    fn frame_run(&mut self) -> Result<FrameInitOrResult<EthFrame>, ContextDbError<CTX>> {
        self.inner.frame_run()
    }

    /// Returns the result of the frame to the caller. Frame is popped from the frame stack.
    ///
    /// Overrides the default revm behavior to intercept subcall continuations:
    /// when a child frame completes and a continuation exists at `depth - 1`,
    /// we finalize the subcall via `complete_subcall` instead of returning the raw child result.
    /// Under inspection, `inspect_frame_run` has already finalized it and consumed the
    /// continuation, so the result propagates as-is.
    #[inline]
    fn frame_return_result(
        &mut self,
        result: <Self::Frame as FrameTr>::FrameResult,
    ) -> Result<Option<<Self::Frame as FrameTr>::FrameResult>, ContextDbError<Self::Context>> {
        let frame_was_finished = self.inner.frame_stack.get().is_finished();

        // Capture the finished frame's depth before popping — needed for subcall continuation
        // lookup when the pop leaves the stack empty (direct EOA -> precompile calls).
        let finished_depth = self.inner.frame_stack.get().depth;

        // Pop the finished frame (revm default behavior)
        if frame_was_finished {
            self.inner.frame_stack.pop();
        }

        let stack_empty = self.inner.frame_stack.index().is_none();

        // Check for a subcall continuation, but ONLY when a frame actually finished execution.
        //
        // When `frame_was_finished` is true, this result came from a child frame that ran to
        // completion. The continuation was stored at the precompile's depth (finished_depth - 1).
        //
        // When `frame_was_finished` is false, this is an immediate result from `frame_init`
        // (e.g., init_subcall already ran complete_subcall for a CallTooDeep).
        // The stack top is the still-running parent frame, and `finished_depth` is the parent's
        // depth — not the child's. Looking up `finished_depth - 1` would match the grandparent's
        // continuation, corrupting state.
        if frame_was_finished {
            if let Some(continuation) = self.take_subcall_continuation(finished_depth) {
                let final_result = self.complete_subcall(&result, continuation)?;
                if stack_empty {
                    // Direct EOA -> precompile: no parent frame to propagate to.
                    return Ok(Some(final_result));
                }
                // Propagate to the parent frame
                self.inner
                    .frame_stack
                    .get()
                    .return_result::<_, ContextDbError<CTX>>(&mut self.inner.ctx, final_result)?;
                return Ok(None);
            }
        }

        // If stack is empty, this is the top-level result — return it
        if stack_empty {
            return Ok(Some(result));
        }

        // Propagate to the parent frame. This covers:
        // - Normal (non-subcall) frame returns
        // - Immediate results from frame_init (complete_subcall already ran)
        self.inner
            .frame_stack
            .get()
            .return_result::<_, ContextDbError<CTX>>(&mut self.inner.ctx, result)?;
        Ok(None)
    }
}

/// Subcall interception methods and shared frame-stack helpers.
///
/// These are separated from the `EvmTr` impl because they are private helper methods,
/// not trait methods. They share the same trait bounds as the `EvmTr` impl.
impl<CTX, INSP, I, P> ArcEvm<CTX, INSP, I, P>
where
    CTX: ContextTr,
    I: InstructionProvider<Context = CTX, InterpreterTypes = EthInterpreter>,
    P: PrecompileProvider<CTX, Output = InterpreterResult>,
{
    /// Runs `before_frame_init` (blocklist checks, transfer log), then initializes the
    /// frame via revm's standard machinery and emits the transfer log on success.
    ///
    /// For precompile CALLs, the EIP-7708 Transfer log is pushed before frame init
    /// (wrapped in a journal checkpoint) so it precedes precompile-emitted logs. For all
    /// other cases, the log is pushed after frame init only on success.
    ///
    /// Returns an owned [`FrameInitOutcome`] so the caller can reborrow `self` fields
    /// after the call without borrow-checker conflicts.
    fn checked_frame_init(
        &mut self,
        mut frame_input: FrameInit,
    ) -> Result<FrameInitOutcome, ContextDbError<CTX>> {
        let (maybe_log, _sload_gas) = match self.before_frame_init(&mut frame_input)? {
            BeforeFrameInitResult::Reverted(res) => {
                return Ok(FrameInitOutcome::Immediate(res));
            }
            BeforeFrameInitResult::Log(log, gas) => (Some(log), gas),
            BeforeFrameInitResult::Checked(gas) => (None, gas),
            BeforeFrameInitResult::None => (None, 0),
        };

        // Log emission strategy for the EIP-7708 Transfer log:
        //
        // **Precompile CALL**: Push the Transfer log BEFORE init_frame so it
        // precedes any logs the precompile emits (EIP-7708 requires the native Transfer
        // log to appear before precompile-emitted logs). The precompile runs synchronously
        // inside init_with_context and returns a Result, so a journal checkpoint can
        // correctly commit/revert based on the outcome.
        //
        // **All other cases** (non-precompile CALLs/CREATEs): Execute first, then push the log only if the result indicates
        // success. For non-precompile frames that return Item (pending execution), REVM's
        // internal frame checkpoint already covers this log — if the frame later reverts,
        // logs.truncate(log_i) removes it automatically.
        if is_precompile_call(&frame_input, &self.inner.precompiles) {
            self.init_precompile_frame_with_transfer_log(frame_input, maybe_log)
        } else {
            self.init_deferred_frame_with_transfer_log(frame_input, maybe_log)
        }
    }

    fn init_precompile_frame_with_transfer_log(
        &mut self,
        frame_input: FrameInit,
        maybe_log: Option<Log>,
    ) -> Result<FrameInitOutcome, ContextDbError<CTX>> {
        // Push the Transfer log before init_frame so it precedes any logs the precompile emits.
        let log_checkpoint = if let Some(log) = maybe_log {
            let cp = self.inner.ctx.journal_mut().checkpoint();
            self.inner.ctx.journal_mut().log(log);
            Some(cp)
        } else {
            None
        };

        let res = init_frame(
            &mut self.inner.frame_stack,
            &mut self.inner.ctx,
            &mut self.inner.precompiles,
            frame_input,
        )?;

        if let Some(cp) = log_checkpoint {
            if should_emit_transfer_log(&res) {
                self.inner.ctx.journal_mut().checkpoint_commit();
            } else {
                self.inner.ctx.journal_mut().checkpoint_revert(cp);
            }
        }

        Ok(frame_init_outcome(res))
    }

    fn init_deferred_frame_with_transfer_log(
        &mut self,
        frame_input: FrameInit,
        maybe_log: Option<Log>,
    ) -> Result<FrameInitOutcome, ContextDbError<CTX>> {
        let res = init_frame(
            &mut self.inner.frame_stack,
            &mut self.inner.ctx,
            &mut self.inner.precompiles,
            frame_input,
        )?;

        if let Some(log) = maybe_log {
            if should_emit_transfer_log(&res) {
                self.inner.ctx.journal_mut().log(log);
            }
        }

        Ok(frame_init_outcome(res))
    }

    /// Intercept a call to a subcall-capable precompile and initialize the child frame.
    ///
    /// Decodes the precompile input via [`SubcallPrecompile::init_subcall`], stores a
    /// continuation, and initializes the child frame via [`checked_frame_init`] so that it
    /// goes through `before_frame_init` hooks (blocklist checks, transfer log).
    fn init_subcall(
        &mut self,
        mut frame_input: <EthFrame as FrameTr>::FrameInit,
        precompile: Arc<dyn SubcallPrecompile>,
    ) -> Result<FrameInitResult<'_, EthFrame<EthInterpreter>>, ContextDbError<CTX>> {
        let call_inputs = match &frame_input.frame_input {
            FrameInput::Call(inputs) => inputs.as_ref(),
            _ => return non_call_frame_revert(&frame_input),
        };

        // Reject non-CALL schemes (DELEGATECALL, STATICCALL, CALLCODE).
        // Subcall precompiles only support the CALL scheme — other schemes have
        // incompatible semantics (e.g. DELEGATECALL runs code in the caller's
        // context, STATICCALL prohibits state changes).
        if call_inputs.scheme != CallScheme::Call {
            return Ok(ItemOrResult::Result(init_subcall_revert(
                "subcall precompiles only support CALL scheme",
                call_inputs,
            )));
        }

        // Reject static context — even when the scheme is CALL, `is_static` can be true
        // if this call is nested inside a STATICCALL frame higher in the call stack.
        // Consume all gas to match upstream `CallNotAllowedInsideStatic` halt semantics
        // and the standard precompile-helper `check_staticcall` path.
        if call_inputs.is_static {
            return Ok(ItemOrResult::Result(init_subcall_static_revert(
                call_inputs,
            )));
        }

        // Reject calls with value attached. The subcall framework intercepts frame_init,
        // bypassing revm's init_with_context for the precompile call itself, so the value
        // transfer from caller → precompile address is never executed. Forwarding value to
        // the child would require explicit transfer logic that is not yet implemented.
        if call_inputs.transfers_value() {
            return Ok(ItemOrResult::Result(init_subcall_revert(
                "subcall precompiles do not support value transfers",
                call_inputs,
            )));
        }

        // Resolve SharedBuffer → Bytes before handing inputs to the precompile, which
        // doesn't have access to the EVM context needed to dereference shared memory.
        resolve_shared_buffer(&self.inner.ctx, &mut frame_input);

        // Re-extract call_inputs after the mutable borrow in resolve_shared_buffer.
        let call_inputs = match &frame_input.frame_input {
            FrameInput::Call(inputs) => inputs.as_ref(),
            _ => return non_call_frame_revert(&frame_input),
        };

        let init_result = match precompile.init_subcall(call_inputs) {
            Ok(result) => result,
            Err(err) => {
                return Ok(ItemOrResult::Result(init_subcall_revert(
                    &err.to_string(),
                    call_inputs,
                )));
            }
        };

        // Prevent sender spoofing by contracts: if the precompile changes the caller
        // (e.g. callFrom), the new caller must be tx.origin (the signing EOA).
        if init_result.child_inputs.caller != call_inputs.caller
            && init_result.child_inputs.caller != self.inner.ctx.tx().caller()
        {
            return Ok(ItemOrResult::Result(init_subcall_revert(
                "sender spoofing requires tx.origin as sender",
                call_inputs,
            )));
        }

        let return_memory_offset = call_inputs.return_memory_offset.clone();
        // EIP-8037: mirror the parent's upfront new-account state-gas charge onto every
        // outcome we synthesize, so the parent refunds its reservoir on revert/halt.
        let charged_new_account_state_gas = call_inputs.charged_new_account_state_gas;

        // Pre-load the child's caller and target accounts into the journal. The normal EVM
        // execution path has these already loaded (caller is the executing frame, target was
        // loaded by the CALL opcode handler), but we're constructing a synthetic child frame
        // with a potentially-unseen spoofed sender and arbitrary target.
        //
        // Both must be present in the journal state map before `make_call_frame` calls
        // `transfer_loaded`, which panics on missing accounts. The target is loaded with
        // code to support EIP-7702 delegation resolution below.
        //
        // These loads happen BEFORE the checkpoint so that warmups persist regardless of
        // outcome (OOG, child revert, or parent rejection). This matches normal EVM CALL
        // semantics where target warming is a side-effect of the CALL opcode, not the
        // called code.
        //
        // Note: when caller==target, `load_account(caller)` warms the address first, so
        // `target_load.is_cold` is false and only the warm cost (100) is charged.
        let mut child_inputs = init_result.child_inputs;
        self.inner
            .ctx
            .journal_mut()
            .load_account(child_inputs.caller)?;

        // Track gas for the subcall overhead: ABI decode + target access + delegation.
        // Access costs are charged explicitly because our pre-loads warm the accounts,
        // so revm's internal CALL handler won't charge them.
        let mut gas = Gas::new(call_inputs.gas_limit);
        if !gas.record_regular_cost(init_result.gas_overhead) {
            gas.spend_all();
            return Ok(ItemOrResult::Result(subcall_oog(
                gas,
                call_inputs.return_memory_offset.clone(),
                charged_new_account_state_gas,
            )));
        }

        let Some(target) = load_account_with_code_metered(
            self.inner.ctx.journal_mut(),
            child_inputs.target_address,
            &mut gas,
        )?
        else {
            gas.spend_all();
            return Ok(ItemOrResult::Result(subcall_oog(
                gas,
                call_inputs.return_memory_offset.clone(),
                charged_new_account_state_gas,
            )));
        };

        // Populate known_bytecode for the child frame. If the target has an EIP-7702
        // delegation designator, follow it and use the delegate's code; otherwise use
        // the target's own code. revm 38 requires this field to be set by the caller.
        if let Some(delegate_address) = target.code.as_ref().and_then(|code| code.eip7702_address())
        {
            let Some(delegate) = load_account_with_code_metered(
                self.inner.ctx.journal_mut(),
                delegate_address,
                &mut gas,
            )?
            else {
                gas.spend_all();
                return Ok(ItemOrResult::Result(subcall_oog(
                    gas,
                    call_inputs.return_memory_offset.clone(),
                    charged_new_account_state_gas,
                )));
            };

            if let Some(code) = delegate.code {
                child_inputs.known_bytecode = (delegate.code_hash, code);
            }
        } else if let Some(code) = target.code {
            child_inputs.known_bytecode = (target.code_hash, code);
        }

        // Take a journal checkpoint AFTER account loading so warmups always persist,
        // but BEFORE child dispatch so we can revert the child's committed state if
        // `complete_subcall` rejects a successful child.
        //
        // `checkpoint()` increments journal depth, which would create a depth gap visible
        // to tracing inspectors (causing `push_trace` to panic with "Disconnected trace").
        // We immediately call `checkpoint_commit()` to restore depth. The checkpoint value
        // remains valid for a later revert — see `complete_subcall` for the revert protocol.
        let checkpoint = self.inner.ctx.journal_mut().checkpoint();
        self.inner.ctx.journal_mut().checkpoint_commit();

        let depth = frame_input.depth;
        let gas_limit = call_inputs.gas_limit;

        // Recalculate child gas with EIP-150 (63/64ths) applied to the gas remaining
        // after total overhead. This overwrites the gas_limit set by the trait's
        // `init_subcall`, which only accounted for the ABI decode overhead.
        // gas.remaining() / 64 <= gas.remaining(), so the subtraction cannot underflow.
        #[allow(clippy::arithmetic_side_effects)]
        let child_gas_limit = gas.remaining() - (gas.remaining() / 64);
        child_inputs.gas_limit = child_gas_limit;

        let child_frame_input = FrameInit {
            // Call depth is bounded by the EVM stack limit (1024)
            #[allow(clippy::arithmetic_side_effects)]
            depth: depth + 1,
            memory: frame_input.memory,
            frame_input: FrameInput::Call(child_inputs),
        };

        // Initialize the child frame through checked_frame_init so that
        // before_frame_init hooks (blocklist, transfer log) run on the
        // child. This returns owned FrameInitOutcome, releasing &mut self.
        match self.checked_frame_init(child_frame_input)? {
            // Child frame needs execution — store the continuation so
            // frame_return_result can finalize it when the child completes.
            FrameInitOutcome::Pushed => {
                self.subcall_continuations.insert(
                    depth,
                    SubcallContinuation {
                        precompile,
                        gas_limit,
                        init_subcall_gas_overhead: gas.total_gas_spent(),
                        return_memory_offset,
                        charged_new_account_state_gas,
                        continuation_data: init_result.continuation_data,
                        checkpoint,
                    },
                );
                Ok(ItemOrResult::Item(self.inner.frame_stack.get()))
            }
            // Child completed immediately (e.g. rejected by allowlist, empty bytecode).
            // complete_subcall must run now since frame_return_result won't see this child.
            FrameInitOutcome::Immediate(child_result) => {
                let continuation = SubcallContinuation {
                    precompile,
                    gas_limit,
                    init_subcall_gas_overhead: gas.total_gas_spent(),
                    return_memory_offset,
                    charged_new_account_state_gas,
                    continuation_data: init_result.continuation_data,
                    checkpoint,
                };
                let final_result = self.complete_subcall(&child_result, continuation)?;
                Ok(ItemOrResult::Result(final_result))
            }
        }
    }

    /// Removes the continuation of the subcall whose child frame ran at `child_depth`.
    ///
    /// `init_subcall` stores it at the precompile call's depth, one below the child.
    fn take_subcall_continuation(&mut self, child_depth: usize) -> Option<SubcallContinuation> {
        let key = child_depth.checked_sub(1)?;
        self.subcall_continuations.remove(&key)
    }

    /// The child frame has completed. Finalize the precompile result via
    /// [`SubcallPrecompile::complete_subcall`].
    ///
    /// Computes the final `FrameResult` from the child outcome and continuation state.
    /// The caller is responsible for propagating or returning this result.
    ///
    /// If the child succeeded but `complete_subcall` signals failure, the child's committed
    /// state is reverted using the checkpoint stored in the continuation.
    fn complete_subcall(
        &mut self,
        child_result: &FrameResult,
        continuation: SubcallContinuation,
    ) -> Result<FrameResult, ContextDbError<CTX>> {
        let child_gas = child_result.gas();
        let charged_new_account_state_gas = continuation.charged_new_account_state_gas;

        // Classify the child frame's execution result.
        //
        // `child_succeeded`: the child returned normally (Stop, Return, SelfDestruct).
        //   Used to gate SSTORE refund forwarding — reverted children's refunds are invalid.
        //
        // `child_halted`: the child hit an error (OOG, StackUnderflow, etc.) — anything
        //   that is NOT ok and NOT a revert.
        //   In normal EVM CALL semantics, a halted child consumes the entire gas allocation
        //   including the retained 1/64th (revm's `is_ok_or_revert()` check gates
        //   `erase_cost`). We mirror that here: when the child halted, the full gas_limit
        //   is reported as spent.
        let (child_succeeded, child_halted) = match child_result {
            FrameResult::Call(outcome) => {
                let r = outcome.result.result;
                (r.is_ok(), !r.is_ok_or_revert())
            }
            _ => (false, true),
        };

        let completion_result = continuation
            .precompile
            .complete_subcall(continuation.continuation_data, child_result);

        // Extract completion gas before consuming the result in the match below.
        let completion_gas = match &completion_result {
            Ok(result) => result.gas_overhead,
            Err(_) => 0, // Error case already consumes all gas
        };

        // Total gas consumed by the precompile.
        //
        // Normal case: init_subcall overhead + child execution cost + completion overhead.
        // The remainder (gas_limit - gas_used) includes the retained 1/64th implicitly,
        // since it was never forwarded to the child.
        //
        // Child halted (OOG, StackUnderflow, etc.): standard CALL semantics burn the full
        // allocation including the retained 1/64th. Still compute the metered cost with
        // completion overhead; if completion cannot fit in the retained gas, the subcall
        // becomes OOG below instead of silently discarding that cost.
        let metered_gas_used = continuation
            .init_subcall_gas_overhead
            .checked_add(child_gas.total_gas_spent())
            .expect("gas overflow: init_subcall_overhead + child_gas.total_gas_spent()")
            .checked_add(completion_gas)
            .expect("gas overflow: metered_gas_used + completion_gas");
        let gas_used = if child_halted {
            continuation.gas_limit.max(metered_gas_used)
        } else {
            metered_gas_used
        };

        let mut gas = Gas::new(continuation.gas_limit);
        if !gas.record_regular_cost(gas_used) {
            gas.spend_all();

            // If the child succeeded, its state was committed before completion
            // accounting discovered the OOG. Roll it back through the same checkpoint
            // protocol used for explicit completion failures.
            if child_succeeded {
                self.revert_subcall_checkpoint(continuation.checkpoint);
            }

            return Ok(subcall_oog(
                gas,
                continuation.return_memory_offset,
                charged_new_account_state_gas,
            ));
        }

        match completion_result {
            Ok(result) if result.success => {
                // Only forward SSTORE refunds when the child frame itself succeeded.
                // A reverted child's refunds are invalid — they correspond to state
                // changes that were rolled back.
                if child_succeeded {
                    gas.record_refund(child_gas.refunded());
                }

                Ok(FrameResult::Call(CallOutcome {
                    result: InterpreterResult::new(InstructionResult::Return, result.output, gas),
                    memory_offset: continuation.return_memory_offset,
                    was_precompile_called: true,
                    charged_new_account_state_gas,
                    precompile_call_logs: Default::default(),
                }))
            }
            completion_failure => {
                let output = match completion_failure {
                    Ok(result) => result.output,
                    Err(_) => {
                        gas.spend_all();
                        Bytes::new()
                    }
                };

                // If the child succeeded, revert its committed state using the
                // checkpoint taken before child dispatch.
                if child_succeeded {
                    self.revert_subcall_checkpoint(continuation.checkpoint);
                }

                Ok(FrameResult::Call(CallOutcome {
                    result: InterpreterResult::new(InstructionResult::Revert, output, gas),
                    memory_offset: continuation.return_memory_offset,
                    was_precompile_called: true,
                    charged_new_account_state_gas,
                    precompile_call_logs: Default::default(),
                }))
            }
        }
    }

    /// Revert journal state to a checkpoint that was taken without a depth increment.
    ///
    /// The checkpoint was originally taken via `checkpoint()` + immediate `checkpoint_commit()`
    /// (to neutralize the depth side-effect for tracing compatibility). To revert:
    /// 1. Call `checkpoint()` to increment depth (so `checkpoint_revert` can decrement it back)
    /// 2. Call `checkpoint_revert(saved_cp)` which decrements depth and rolls back state
    ///
    /// Net depth change: 0. The dummy checkpoint from step 1 is discarded — we revert to
    /// the saved position which predates the child's execution.
    fn revert_subcall_checkpoint(&mut self, saved_cp: JournalCheckpoint) {
        let depth_before = self.inner.ctx.journal_mut().depth();
        let _dummy = self.inner.ctx.journal_mut().checkpoint();
        self.inner.ctx.journal_mut().checkpoint_revert(saved_cp);
        debug_assert_eq!(
            self.inner.ctx.journal_mut().depth(),
            depth_before,
            "revert_subcall_checkpoint must not change journal depth"
        );
    }
}

/// Makes the result traced for a subcall child match the subcall's final outcome.
///
/// The trace node covers the whole subcall, so it reports the subcall's final gas: what the
/// parent was charged out of the gas it forwarded. A halt, from the child or from completion,
/// spends all of it, as for any halted frame.
///
/// When completion fails a child that returned successfully (completion OOG, an error, or a
/// rejection), `complete_subcall` rolls back the child's state, so its status and output are
/// replaced by the final failure. Otherwise the child keeps its own status and output: a real
/// revert reason or halt, or its raw returndata rather than the precompile's encoding.
fn mirror_subcall_result(traced_child: &mut FrameResult, final_result: &FrameResult) {
    let (FrameResult::Call(child), FrameResult::Call(fin)) = (traced_child, final_result) else {
        return;
    };
    child.result.gas = fin.result.gas;
    if child.result.result.is_ok() && !fin.result.result.is_ok() {
        child.result.result = fin.result.result;
        child.result.output = fin.result.output.clone();
    }
}

// Implement InspectorEvmTr for ArcEvm
// ref: op-revm v12.0.1 implementation https://github.com/bluealloy/revm/blob/v97/crates/op-revm/src/evm.rs#L59
impl<CTX, INSP, I, P> InspectorEvmTr for ArcEvm<CTX, INSP, I, P>
where
    CTX: ContextTr<Journal: JournalExt> + ContextSetters,
    I: InstructionProvider<Context = CTX, InterpreterTypes = EthInterpreter>,
    P: PrecompileProvider<CTX, Output = InterpreterResult>,
    INSP: Inspector<CTX, I::InterpreterTypes>,
{
    type Inspector = INSP;

    #[inline]
    fn all_inspector(
        &self,
    ) -> (
        &Self::Context,
        &Self::Instructions,
        &Self::Precompiles,
        &FrameStack<Self::Frame>,
        &Self::Inspector,
    ) {
        self.inner.all_inspector()
    }

    #[inline]
    fn all_mut_inspector(
        &mut self,
    ) -> (
        &mut Self::Context,
        &mut Self::Instructions,
        &mut Self::Precompiles,
        &mut FrameStack<Self::Frame>,
        &mut Self::Inspector,
    ) {
        self.inner.all_mut_inspector()
    }

    /// Override `inspect_frame_init` to make subcall precompiles transparent in traces.
    ///
    /// For subcall precompiles (e.g. CallFrom): uses [`SubcallPrecompile::trace_child_call`]
    /// to obtain the child's `CallInputs`, then passes them to [`ArcEvm::inspect_frame_init_impl`]
    /// so the trace node shows the logical child call
    /// (spoofed_sender → target) instead of the precompile address.
    ///
    /// For non-subcall calls: delegates to the default `inspect_frame_init_impl(frame_init, None)`
    /// (equivalent to upstream revm's `inspect_frame_init`).
    fn inspect_frame_init(
        &mut self,
        mut frame_init: <Self::Frame as FrameTr>::FrameInit,
    ) -> Result<FrameInitResult<'_, Self::Frame>, ContextDbError<Self::Context>> {
        self.charge_trace_input(&frame_init.frame_input)?;

        // Check if this targets a subcall precompile.
        let is_subcall = matches!(
            &frame_init.frame_input,
            FrameInput::Call(c) if self.subcall_registry.get(&c.target_address).is_some()
        );

        if !is_subcall {
            // Pass `None`, so inspect_frame_init_impl behaves like upstream revm.
            // We cannot call self.inner.inspect_frame_init because it calls InnerEvm::frame_init
            // instead of ArcEvm::frame_init.
            return self.inspect_frame_init_impl(frame_init, None);
        }

        // Resolve SharedBuffer so trace_child_call can read the calldata bytes.
        resolve_shared_buffer(&self.inner.ctx, &mut frame_init);

        let FrameInput::Call(call_inputs) = &frame_init.frame_input else {
            debug_assert!(false, "is_subcall matched but frame_input is not Call");
            return self.inspect_frame_init_impl(frame_init, None);
        };

        // Fall back to the original input if trace_child_call returns None
        // (e.g. malformed calldata that will fail during actual execution).
        // The trace node stands for the whole subcall, so it gets the gas forwarded to the
        // precompile and `inspect_frame_run` reports the subcall's final gas.
        let trace_frame_input = self
            .subcall_registry
            .get(&call_inputs.target_address)
            .and_then(|(precompile, _)| precompile.trace_child_call(call_inputs))
            .map(|mut inputs| {
                inputs.gas_limit = call_inputs.gas_limit;
                FrameInput::Call(Box::new(inputs))
            })
            .unwrap_or_else(|| frame_init.frame_input.clone());

        // The entry charge counts only the argument, so `trace_child_call` must return the
        // argument or a window into it; a longer traced input would escape the budget.
        debug_assert!(
            !matches!(&trace_frame_input, FrameInput::Call(c) if c.input.len() > call_inputs.input.len()),
            "traced subcall input must not exceed the charged argument"
        );

        self.inspect_frame_init_impl(frame_init, Some(trace_frame_input))
    }

    /// Override `inspect_frame_run` to finalize a subcall before its child's `frame_end`.
    ///
    /// Upstream ends the child frame before `frame_return_result` runs `complete_subcall`, so
    /// a successful child that completion then fails would stay successful in the trace. Here
    /// the inspector gets the child's result with the subcall's final gas and failure
    /// mirrored in, see [`mirror_subcall_result`].
    ///
    /// The parent of a subcall child receives the result of `complete_subcall`, so `call_end`
    /// mutations of the child's outcome do not reach execution. Other frames pass their
    /// result through, so `call_end` mutations reach execution as upstream.
    fn inspect_frame_run(
        &mut self,
    ) -> Result<FrameInitOrResult<Self::Frame>, ContextDbError<Self::Context>> {
        use revm::inspector::handler::frame_end;
        use revm::inspector::{inspect_instructions, InspectorFrame};

        // --- Upstream (revm-inspector v43.0.3 `InspectorEvmTr::inspect_frame_run`) ---
        let (ctx, inspector, frame, instructions) = self.ctx_inspector_frame_instructions();
        let Some(frame) = frame.eth_frame() else {
            return self.frame_run();
        };
        let next_action = inspect_instructions(
            ctx,
            &mut frame.interpreter,
            inspector,
            instructions.instruction_table(),
            instructions.gas_table(),
        );
        let result = frame.process_next_action(ctx, next_action);
        let Ok(ItemOrResult::Result(mut child_result)) = result else {
            return result;
        };
        // --- End upstream ---

        // --- Arc: finalize a subcall child before the inspector sees its end ---
        let depth = self.inner.frame_stack.get().depth;
        let final_result = self
            .take_subcall_continuation(depth)
            .map(|continuation| self.complete_subcall(&child_result, continuation))
            .transpose()?;
        if let Some(final_result) = &final_result {
            mirror_subcall_result(&mut child_result, final_result);
        }

        // --- Upstream: end the frame ---
        let (ctx, inspector, frame) = self.ctx_inspector_frame();
        if let Some(frame) = frame.eth_frame() {
            frame_end(ctx, inspector, &frame.input, &mut child_result);
            frame.set_finished(true);
        }
        Ok(ItemOrResult::Result(final_result.unwrap_or(child_result)))
    }
}

/// Inspector frame init routed through `ArcEvm::frame_init`, so blocklist checks, EIP-7708
/// logs, and subcall routing apply. `trace_override` sets the input the inspector sees without
/// affecting execution; with `None`, inspector `call()` mutations reach execution.
impl<CTX, INSP, I, P> ArcEvm<CTX, INSP, I, P>
where
    CTX: ContextTr<Journal: JournalExt> + ContextSetters,
    I: InstructionProvider<Context = CTX, InterpreterTypes = EthInterpreter>,
    P: PrecompileProvider<CTX, Output = InterpreterResult>,
    INSP: Inspector<CTX, I::InterpreterTypes>,
{
    /// Resolve the trace identity for `frame_start`/`frame_end`.
    ///
    /// When `trace_override` is `Some`, `frame_start` uses a separate identity (subcall
    /// precompile transparency — inspector mutations isolated from execution).
    /// When `None`, `frame_start` mutates `frame_init.frame_input` directly so inspector
    /// `call()` mutations flow through to execution (upstream semantics).
    ///
    /// Returns `Ok(trace_input)` to continue execution, or `Err(result)` for early exit
    /// when `frame_start` produces a result (e.g. inspector-driven revert).
    fn frame_start_with_trace(
        &mut self,
        frame_init: &mut FrameInit,
        trace_override: Option<FrameInput>,
    ) -> Result<FrameInput, Box<FrameResult>> {
        use revm::inspector::handler::{frame_end, frame_start};

        let (ctx, inspector) = self.ctx_inspector();
        match trace_override {
            Some(mut trace_input) => {
                if let Some(mut output) = frame_start(ctx, inspector, &mut trace_input) {
                    frame_end(ctx, inspector, &trace_input, &mut output);
                    return Err(Box::new(output));
                }
                Ok(trace_input)
            }
            // This branch mirrors upstream revm's inspect_frame_init.
            None => {
                if let Some(mut output) = frame_start(ctx, inspector, &mut frame_init.frame_input) {
                    frame_end(ctx, inspector, &frame_init.frame_input, &mut output);
                    return Err(Box::new(output));
                }
                // Clone after frame_start may have mutated it — frame_init is consumed
                // by move below, but frame_end still needs the trace input.
                Ok(frame_init.frame_input.clone())
            }
        }
    }

    /// Charges the full call argument because a traced subcall window can retain its allocation.
    ///
    /// Errors once the budget is exceeded, before the inspector copies the input.
    fn charge_trace_input(&mut self, input: &FrameInput) -> Result<(), ContextDbError<CTX>> {
        let len = match input {
            FrameInput::Call(inputs) => inputs.input.len(),
            // Init code is already an owned buffer the inspector clones by refcount.
            FrameInput::Create(_) | FrameInput::Empty => return Ok(()),
        };
        self.trace_input_bytes = self.trace_input_bytes.saturating_add(len);
        if self.trace_input_bytes > self.max_trace_bytes.get() {
            return Err(ContextError::Custom(format!(
                "trace byte limit of {} exceeded",
                self.max_trace_bytes
            )));
        }
        Ok(())
    }

    fn inspect_frame_init_impl(
        &mut self,
        mut frame_init: FrameInit,
        trace_override: Option<FrameInput>,
    ) -> Result<FrameInitResult<'_, EthFrame<EthInterpreter>>, ContextDbError<CTX>> {
        use revm::inspector::handler::frame_end;
        use revm::inspector::InspectorFrame;

        let trace_input_for_end = match self.frame_start_with_trace(&mut frame_init, trace_override)
        {
            Ok(input) => input,
            Err(output) => return Ok(ItemOrResult::Result(*output)),
        };

        let (ctx, _) = self.ctx_inspector();
        let logs_i = ctx.journal().logs().len();
        if let ItemOrResult::Result(mut output) = self.frame_init(frame_init)? {
            let (ctx, inspector) = self.ctx_inspector();
            // Logs journaled by the frame: the EIP-7708 transfer log, and the
            // logs of a precompile when one was called.
            forward_journal_logs(ctx, inspector, logs_i);
            // Custom precompiles gather their logs outside the journal.
            if let FrameResult::Call(CallOutcome {
                was_precompile_called: true,
                precompile_call_logs,
                ..
            }) = &output
            {
                for log in precompile_call_logs.clone() {
                    inspector.log(ctx, log);
                }
            }
            frame_end(ctx, inspector, &trace_input_for_end, &mut output);
            return Ok(ItemOrResult::Result(output));
        }

        // if it is new frame, initialize the interpreter.
        let (ctx, inspector, frame) = self.ctx_inspector_frame();
        forward_journal_logs(ctx, inspector, logs_i);
        if let Some(frame) = frame.eth_frame() {
            let interp = &mut frame.interpreter;
            inspector.initialize_interp(interp, ctx);
        };
        Ok(ItemOrResult::Item(frame))
    }
}

/// Forwards logs journaled since `logs_i` to the inspector; no-op when none were added.
fn forward_journal_logs<CTX, INSP>(ctx: &mut CTX, inspector: &mut INSP, logs_i: usize)
where
    CTX: ContextTr<Journal: JournalExt>,
    INSP: Inspector<CTX, EthInterpreter>,
{
    if ctx.journal().logs().len() == logs_i {
        return;
    }
    let logs = ctx.journal_mut().logs()[logs_i..].to_vec();
    for log in logs {
        inspector.log(ctx, log);
    }
}

impl<DB, INSP, PRECOMPILES> ExecuteEvm
    for ArcEvm<
        EthEvmContext<DB>,
        INSP,
        EthInstructions<EthInterpreter, EthEvmContext<DB>>,
        PRECOMPILES,
    >
where
    DB: Database,
    INSP: Inspector<EthEvmContext<DB>, EthInterpreter>,
    PRECOMPILES: PrecompileProvider<EthEvmContext<DB>, Output = InterpreterResult>,
{
    type ExecutionResult = ExecutionResult<HaltReason>;
    type State = EvmState;
    type Error =
        EVMError<<<EthEvmContext<DB> as ContextTr>::Db as RevmDatabase>::Error, InvalidTransaction>;
    type Tx = <EthEvmContext<DB> as ContextTr>::Tx;
    type Block = <EthEvmContext<DB> as ContextTr>::Block;

    fn set_block(&mut self, block: Self::Block) {
        self.inner.set_block(block);
    }

    fn transact_one(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        let result = ArcEvmHandler::<_, _>::new(self.hardfork_flags).run(self);
        debug_assert!(
            self.subcall_continuations.is_empty(),
            "stale subcall continuations after transaction"
        );
        self.subcall_continuations.clear();
        result
    }

    fn finalize(&mut self) -> Self::State {
        self.inner.journal_mut().finalize()
    }

    fn replay(
        &mut self,
    ) -> Result<ExecResultAndState<Self::ExecutionResult, Self::State>, Self::Error> {
        let execution_result = ArcEvmHandler::<_, Self::Error>::new(self.hardfork_flags).run(self);
        debug_assert!(
            self.subcall_continuations.is_empty(),
            "stale subcall continuations after replay"
        );
        self.subcall_continuations.clear();
        // Finalize (clear) the journal on error as well as on success.
        let state = self.finalize();
        execution_result.map(|result| ExecResultAndState::new(result, state))
    }
}

impl<DB, INSP, PRECOMPILES> InspectEvm
    for ArcEvm<
        EthEvmContext<DB>,
        INSP,
        EthInstructions<EthInterpreter, EthEvmContext<DB>>,
        PRECOMPILES,
    >
where
    DB: Database,
    INSP: Inspector<EthEvmContext<DB>, EthInterpreter>,
    PRECOMPILES: PrecompileProvider<EthEvmContext<DB>, Output = InterpreterResult>,
{
    type Inspector = INSP;

    fn set_inspector(&mut self, inspector: Self::Inspector) {
        self.inner.set_inspector(inspector);
    }

    fn inspect_one_tx(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        self.trace_input_bytes = 0;
        let result = ArcEvmHandler::<_, _>::new(self.hardfork_flags).inspect_run(self);
        debug_assert!(
            result.is_err() || self.subcall_continuations.is_empty(),
            "stale subcall continuations after inspect"
        );
        self.subcall_continuations.clear();
        result
    }
}

/// implement AlloyEvmTrait for ArcEvm
impl<DB, INSP, PRECOMPILE> AlloyEvmTrait
    for ArcEvm<
        EthEvmContext<DB>,
        INSP,
        EthInstructions<EthInterpreter, EthEvmContext<DB>>,
        PRECOMPILE,
    >
where
    DB: Database,
    INSP: Inspector<EthEvmContext<DB>, EthInterpreter>,
    PRECOMPILE: PrecompileProvider<EthEvmContext<DB>, Output = InterpreterResult>,
{
    type DB = DB;
    type Tx = TxEnv;
    type Error = EVMError<DB::Error>;
    type HaltReason = HaltReason;
    type Spec = SpecId;
    type BlockEnv = BlockEnv;
    type Precompiles = PRECOMPILE;
    type Inspector = INSP;

    fn block(&self) -> &BlockEnv {
        &self.inner.ctx.block
    }

    fn cfg_env(&self) -> &revm::context::CfgEnv<Self::Spec> {
        &self.inner.ctx.cfg
    }

    fn chain_id(&self) -> u64 {
        self.inner.ctx.cfg.chain_id
    }

    fn transact_raw(
        &mut self,
        tx: Self::Tx,
    ) -> Result<ResultAndState<Self::HaltReason>, Self::Error> {
        if self.inspect {
            InspectEvm::inspect_tx(self, tx)
        } else {
            ExecuteEvm::transact(self, tx)
        }
    }

    fn transact_system_call(
        &mut self,
        caller: Address,
        contract: Address,
        data: Bytes,
    ) -> Result<ResultAndState<Self::HaltReason>, Self::Error> {
        debug_assert!(
            self.subcall_continuations.is_empty(),
            "system calls must not start with active Arc subcall continuations"
        );
        debug_assert!(
            self.subcall_registry.get(&contract).is_none(),
            "system-call target {contract:?} is an Arc subcall precompile; explicitly decide whether this target is allowed"
        );

        if !self.hardfork_flags.is_active(ArcHardfork::Zero7) {
            return self.inner.system_call_with_caller(caller, contract, data);
        }

        self.inner
            .ctx
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)?;

        // System calls skip handler pre_execution, so warm NativeCoinControl here.
        // Running through ArcEvmHandler preserves system-call fee semantics while applying
        // Arc frame/opcode hooks, including fail-closed blocklist reads during SELFDESTRUCT.
        self.inner
            .ctx
            .set_tx(TxEnv::new_system_tx_with_caller(caller, contract, data));

        let result =
            ArcEvmHandler::<_, Self::Error>::new(self.hardfork_flags).run_system_call(self);
        debug_assert!(
            self.subcall_continuations.is_empty(),
            "stale subcall continuations after system call"
        );
        self.subcall_continuations.clear();

        let result = result?;
        let state = self.inner.journal_mut().finalize();
        Ok(ResultAndState::new(result, state))
    }

    fn finish(self) -> (Self::DB, EvmEnv<Self::Spec>) {
        let Context {
            block: block_env,
            cfg: cfg_env,
            journaled_state,
            ..
        } = self.inner.ctx;

        (journaled_state.database, EvmEnv { block_env, cfg_env })
    }

    fn set_inspector_enabled(&mut self, enabled: bool) {
        self.inspect = enabled;
    }

    /// Provides immutable references to the database, inspector and precompiles.
    fn components(&self) -> (&Self::DB, &Self::Inspector, &Self::Precompiles) {
        (
            &self.inner.ctx.journaled_state.database,
            &self.inner.inspector,
            &self.inner.precompiles,
        )
    }

    /// Provides mutable references to the database, inspector and precompiles.
    fn components_mut(&mut self) -> (&mut Self::DB, &mut Self::Inspector, &mut Self::Precompiles) {
        (
            &mut self.inner.ctx.journaled_state.database,
            &mut self.inner.inspector,
            &mut self.inner.precompiles,
        )
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ArcEvmFactory {
    chain_spec: Arc<ArcChainSpec>,
    max_trace_bytes: NonZeroUsize,
}

impl ArcEvmFactory {
    pub fn new(chain_spec: Arc<ArcChainSpec>) -> Self {
        Self {
            chain_spec,
            max_trace_bytes: MAX_TRACE_BYTES_DEFAULT,
        }
    }

    /// Sets the per-transaction cap on the call input bytes a tracer can retain.
    pub fn with_max_trace_bytes(mut self, max_trace_bytes: NonZeroUsize) -> Self {
        self.max_trace_bytes = max_trace_bytes;
        self
    }

    /// Builds the subcall registry for the given hardfork flags.
    ///
    /// Registers subcall-capable precompiles gated on their activation hardfork.
    /// When the hardfork is not active, the registry is empty and subcall addresses
    /// are handled as normal (non-subcall) precompile calls.
    fn build_subcall_registry(&self, hardfork_flags: ArcHardforkFlags) -> Arc<SubcallRegistry> {
        use arc_execution_config::call_from::{MEMO_ADDRESS, MULTICALL3_FROM_ADDRESS};

        use crate::subcall::AllowedCallers;

        let mut registry = SubcallRegistry::new();

        if hardfork_flags.is_active(ArcHardfork::Zero7) {
            registry.register(
                CALL_FROM_ADDRESS,
                Arc::new(CallFromPrecompile),
                AllowedCallers::Only(HashSet::from([MEMO_ADDRESS, MULTICALL3_FROM_ADDRESS])),
            );
        }

        Arc::new(registry)
    }
}

/// Arc block execution context: reth's stock context plus the V1 header commitment the executor
/// checks after execution.
#[derive(Clone, Debug)]
pub struct ArcBlockExecutionCtx<'a> {
    /// Reth's stock execution context.
    pub inner: EthBlockExecutionCtx<'a>,
    /// Expected V1 `next_block_validator_set_hash`, set on the validate and import paths
    /// (`context_for_payload`, `context_for_block`) and `None` on build (`context_for_next_block`)
    /// and for Legacy. The executor recomputes the active-set hash on post-execution state and
    /// compares.
    pub(crate) expected_next_block_validator_set_hash: Option<B256>,
}

impl EvmFactory for ArcEvmFactory {
    type Evm<DB: Database, I: Inspector<EthEvmContext<DB>>> = ArcEvm<
        EthEvmContext<DB>,
        I,
        EthInstructions<EthInterpreter, EthEvmContext<DB>>,
        Self::Precompiles,
    >;
    type Tx = TxEnv;
    type Error<
        DBError: core::error::Error + Send + Sync + 'static + revm_context_interface::DBErrorMarker,
    > = EVMError<DBError>;
    type HaltReason = HaltReason;
    type Context<DB: Database> = EthEvmContext<DB>;
    type Spec = SpecId;
    type BlockEnv = BlockEnv;
    type Precompiles = PrecompilesMap;

    fn create_evm<DB: Database>(&self, db: DB, mut input: EvmEnv) -> Self::Evm<DB, NoOpInspector> {
        let spec = input.cfg_env.spec;
        let hardfork_flags = self
            .chain_spec
            .get_hardfork_flags_from_block(&input.block_env);

        // Arc self-implements EIP-7708 log emission across all specs (see `create_eip7708_transfer_log`).
        // Disable revm's native AMSTERDAM emission to avoid duplicate logs once the spec is enabled.
        input.cfg_env.amsterdam_eip7708_disabled = true;

        let ctx = Self::Context::new(db, spec)
            .with_cfg(input.cfg_env)
            .with_block(input.block_env);
        let mut instruction = EthInstructions::new_mainnet_with_spec(spec);
        let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
        let inspector = NoOpInspector {};
        let subcall_registry = self.build_subcall_registry(hardfork_flags);

        insert_arc_selfdestruct_instruction(&mut instruction, hardfork_flags);

        ArcEvm::new(
            ctx,
            inspector,
            precompiles,
            instruction,
            false,
            hardfork_flags,
            subcall_registry,
        )
        .with_max_trace_bytes(self.max_trace_bytes)
    }

    fn create_evm_with_inspector<DB: Database, I: Inspector<Self::Context<DB>, EthInterpreter>>(
        &self,
        db: DB,
        mut input: EvmEnv,
        inspector: I,
    ) -> Self::Evm<DB, I> {
        let spec = input.cfg_env.spec;
        let hardfork_flags = self
            .chain_spec
            .get_hardfork_flags_from_block(&input.block_env);

        input.cfg_env.amsterdam_eip7708_disabled = true;

        let ctx = Self::Context::new(db, spec)
            .with_cfg(input.cfg_env)
            .with_block(input.block_env);
        let mut instruction = EthInstructions::new_mainnet_with_spec(spec);
        let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
        let subcall_registry = self.build_subcall_registry(hardfork_flags);

        insert_arc_selfdestruct_instruction(&mut instruction, hardfork_flags);

        ArcEvm::new(
            ctx,
            inspector,
            precompiles,
            instruction,
            true,
            hardfork_flags,
            subcall_registry,
        )
        .with_max_trace_bytes(self.max_trace_bytes)
    }
}

/// [`ConfigureEvm::Error`] for [`ArcEvmConfig`].
///
/// Reth's [`EthEvmConfig`] uses [`core::convert::Infallible`]. Arc needs a
/// fallible type so a ProtocolConfig database fault can abort payload building
/// instead of applying chainspec defaults.
#[derive(Debug, thiserror::Error)]
#[error("ProtocolConfig fee params database error: {0}")]
pub struct ArcEvmConfigError(Box<dyn core::error::Error + Send + Sync + 'static>);

impl ArcEvmConfigError {
    fn protocol_config_database(error: impl core::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(error))
    }
}

impl From<core::convert::Infallible> for ArcEvmConfigError {
    fn from(value: core::convert::Infallible) -> Self {
        match value {}
    }
}

/// Custom EVM configuration for Arc
#[derive(Debug, Clone)]
pub struct ArcEvmConfig {
    /// reth's Ethereum configuration, built over the stock-header view of the chainspec because
    /// it is implemented only for those. Methods typed on the header convert at the boundary and
    /// the rest delegate.
    pub(crate) inner: EthEvmConfig<StockHeaderChainSpec, ArcEvmFactory>,
    pub(crate) evm_factory_instance: ArcEvmFactory,
    pub(crate) block_assembler: ArcBlockAssembler,
}

impl ArcEvmConfig {
    /// Create a new Arc EVM configuration
    pub fn new(chain_spec: Arc<ArcChainSpec>, evm_factory: ArcEvmFactory) -> Self {
        Self {
            inner: EthEvmConfig::new_with_evm_factory(
                Arc::new(StockHeaderChainSpec::new(chain_spec.clone())),
                evm_factory.clone(),
            ),
            evm_factory_instance: evm_factory,
            block_assembler: ArcBlockAssembler::new(chain_spec),
        }
    }

    /// Returns the chain spec backing this configuration.
    pub fn chain_spec(&self) -> &Arc<ArcChainSpec> {
        self.inner.chain_spec().arc()
    }
}

impl BlockExecutorFactory for ArcEvmConfig {
    type EvmFactory = ArcEvmFactory;
    type ExecutionCtx<'a> = ArcBlockExecutionCtx<'a>;
    type Transaction = ArcTxEnvelope;
    type Receipt = ArcReceipt;
    type TxExecutionResult = crate::executor::ArcTxResult<
        HaltReason,
        <ArcTxEnvelope as alloy_consensus::transaction::TransactionEnvelope>::TxType,
    >;
    type Executor<'a, DB: StateDB, I: Inspector<EthEvmContext<DB>>> = ArcBlockExecutor<
        'a,
        <ArcEvmFactory as EvmFactory>::Evm<DB, I>,
        &'a Arc<ArcChainSpec>,
        &'a crate::receipt::ArcReceiptBuilder,
    >;

    fn evm_factory(&self) -> &Self::EvmFactory {
        &self.evm_factory_instance
    }

    fn create_executor<'a, DB, I>(
        &'a self,
        evm: <Self::EvmFactory as EvmFactory>::Evm<DB, I>,
        ctx: ArcBlockExecutionCtx<'a>,
    ) -> Self::Executor<'a, DB, I>
    where
        DB: StateDB,
        I: Inspector<<Self::EvmFactory as EvmFactory>::Context<DB>>,
    {
        let ArcBlockExecutionCtx {
            inner,
            expected_next_block_validator_set_hash,
        } = ctx;
        ArcBlockExecutor::new(
            evm,
            inner,
            self.chain_spec(),
            &crate::receipt::ArcReceiptBuilder,
        )
        .with_expected_validator_set_hash(expected_next_block_validator_set_hash)
    }
}

impl arc_precompiles::block_executor_ext::FlushBeforeRootFinalize for ArcEvmConfig {
    fn flush_before_root_finalize<'a, DB, I>(
        executor: &mut Self::Executor<'a, DB, I>,
    ) -> Result<(), BlockExecutionError>
    where
        DB: StateDB,
        I: Inspector<<Self::EvmFactory as EvmFactory>::Context<DB>>,
    {
        executor.apply_post_block_writes()
    }
}

impl ConfigureEvm for ArcEvmConfig {
    type Primitives = ArcPrimitives;
    type Error = ArcEvmConfigError;
    type NextBlockEnvCtx = <EthEvmConfig as ConfigureEvm>::NextBlockEnvCtx;
    type BlockExecutorFactory = Self;
    type BlockAssembler = ArcBlockAssembler;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        self
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        &self.block_assembler
    }

    fn evm_env(&self, header: &ArcHeader) -> Result<EvmEnv<SpecId>, Self::Error> {
        Ok(self.inner.evm_env(header.inner())?)
    }

    fn builder_for_next_block<'a, DB: Database + 'a>(
        &'a self,
        db: &'a mut State<DB>,
        parent: &'a SealedHeader<<Self::Primitives as NodePrimitives>::BlockHeader>,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<
        impl BlockBuilder<Primitives = Self::Primitives, Executor = BlockExecutorForEvm<'a, Self, DB>>,
        Self::Error,
    > {
        // Query the ProtocolConfig contract for the reward beneficiary using system call
        let mut attributes = attributes.clone();

        // Create EVM environment for the system call
        let mut system_evm = self.inner.evm_with_env(
            &mut *db,
            self.next_evm_env(parent.header(), &attributes)
                .inspect_err(|err| {
                    tracing::error!(error = ?err, "Failed to create EVM environment");
                })?,
        );

        // Override the gas limit with the gas limit from the ProtocolConfig contract.
        // ADR-0003: use chainspec bounds; fall back to chainspec default when ProtocolConfig
        // is unavailable or returns an out-of-bounds value.
        let chain_spec = self.chain_spec().as_ref();
        let fee_params = retrieve_fee_params(&mut system_evm)
            .map_err(ArcEvmConfigError::protocol_config_database)?;
        let next_block_height = parent
            .number()
            .checked_add(1)
            .expect("block number overflow");

        let gas_limit_config = chain_spec.block_gas_limit_config(next_block_height);
        attributes.gas_limit = expected_gas_limit(fee_params.as_ref(), &gas_limit_config);

        let evm_env = self.next_evm_env(parent, &attributes)?;
        let evm = self.evm_with_env(db, evm_env);
        let ctx = self.context_for_next_block(parent, attributes)?;

        Ok(self.create_block_builder(evm, parent, ctx))
    }

    fn next_evm_env(
        &self,
        parent: &ArcHeader,
        attributes: &NextBlockEnvAttributes,
    ) -> Result<EvmEnv, Self::Error> {
        Ok(self.inner.next_evm_env(parent.inner(), attributes)?)
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<ArcBlock>,
    ) -> Result<ArcBlockExecutionCtx<'a>, Self::Error> {
        // Cannot delegate: the returned context borrows from `block`, and reth's is typed on a
        // stock-header block, so a converted one would be a temporary. Mirrors
        // `EthEvmConfig::context_for_block` except for `ommers`.
        let header = block.header().inner();
        Ok(ArcBlockExecutionCtx {
            inner: EthBlockExecutionCtx {
                tx_count_hint: Some(block.transaction_count()),
                parent_hash: header.parent_hash,
                parent_beacon_block_root: header.parent_beacon_block_root,
                // The context takes stock headers and an `ArcBlock`'s ommers are `ArcHeader`s, so
                // passing them through would need a temporary. They feed only the pre-Paris block
                // reward, and Paris is active at genesis on every Arc network.
                ommers: &[],
                withdrawals: block
                    .body()
                    .withdrawals
                    .as_ref()
                    .map(|w| Cow::Borrowed(w.as_slice())),
                extra_data: header.extra_data.clone(),
                slot_number: header.slot_number,
            },
            // Re-executing a full block (import, download): check the header's commitment against
            // this block's own post-execution registry state.
            expected_next_block_validator_set_hash: block
                .header()
                .fields()
                .map(|fields| fields.next_block_validator_set_hash),
        })
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader<ArcHeader>,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<ArcBlockExecutionCtx<'_>, Self::Error> {
        // The context borrows from `self`, not from `parent`, so a converted parent is enough.
        let parent = SealedHeader::new(parent.inner().clone(), parent.hash());
        let mut ctx = self.inner.context_for_next_block(&parent, attributes)?;
        // Clearing extra_data as the executor will supply it after execution.
        ctx.extra_data = Default::default();
        Ok(ArcBlockExecutionCtx {
            inner: ctx,
            // Building a new block: the assembler stamps the hash after execution, so there is
            // nothing to check here.
            expected_next_block_validator_set_hash: None,
        })
    }
}

// Arc's engine types carry `ArcExecutionData`, so the engine-EVM config is implemented over that
// carrier. Each method delegates to the stock Ethereum EVM config over the wrapped inner
// `ExecutionData`. The EVM environment derives from standard fields only, never the Arc fields.
impl ConfigureEngineEvm<ArcExecutionData> for ArcEvmConfig {
    fn evm_env_for_payload(
        &self,
        payload: &ArcExecutionData,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        Ok(self.inner.evm_env_for_payload(payload.inner())?)
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a ArcExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        let inner = self.inner.context_for_payload(payload.inner())?;
        Ok(ArcBlockExecutionCtx {
            inner,
            // Executing a proposed payload (`newPayload`): check the header's commitment against the
            // block's own post-execution registry state.
            expected_next_block_validator_set_hash: payload
                .arc_fields()
                .map(|fields| fields.next_block_validator_set_hash),
        })
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &ArcExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        let transactions = payload.inner().payload.transactions().clone();
        let convert = |encoded: Bytes| {
            let tx = ArcTxEnvelope::decode_2718_exact(encoded.as_ref()).map_err(AnyError::new)?;
            let signer = tx.try_recover().map_err(AnyError::new)?;
            Ok::<_, AnyError>(tx.with_signer(signer))
        };

        Ok((transactions, convert))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_result::BeforeFrameInitResult;

    use crate::log::Transfer;
    use alloy_consensus::{Block, BlockBody, Signed, TxLegacy};
    use alloy_eips::eip4895::{Withdrawal, Withdrawals};
    use alloy_primitives::{address, Bytes, Signature, B256, U256};
    use alloy_rpc_types_engine::ExecutionData;
    use alloy_sol_types::SolEvent;
    use arc_consensus_types::header::{ArcHeaderFieldsV1, EncryptedApsStateRoot};
    use arc_execution_config::chainspec::{
        localdev_with_hardforks, ArcChainSpec, DEVNET, LOCAL_DEV, TESTNET,
    };
    use arc_precompiles::precompile_provider::ArcPrecompileProvider;
    use arc_precompiles::{native_coin_control, NATIVE_COIN_CONTROL_ADDRESS};
    use reth_chainspec::{EthChainSpec, ForkCondition};
    use reth_ethereum::evm::revm::{
        context::CfgEnv,
        db::{CacheDB, EmptyDB},
        primitives::keccak256,
    };
    use reth_ethereum::evm::revm_spec_by_timestamp_and_block_number;
    use reth_ethereum_primitives::TransactionSigned;
    use reth_evm::{eth::EthEvmContext, precompiles::PrecompilesMap};
    use reth_node_api::ConfigureEvm;
    use revm::context::ContextTr;
    use revm::interpreter::{
        interpreter_action::{
            CallInput, CallInputs, CallScheme, CallValue, CreateInputs, FrameInit, FrameInput,
        },
        InstructionResult, SharedMemory,
    };
    use revm::{
        bytecode::{opcode, Bytecode},
        context::Context,
        database::InMemoryDB,
        handler::instructions::EthInstructions,
        inspector::NoOpInspector,
    };
    use revm_context_interface::journaled_state::account::JournaledAccountTr;
    use revm_interpreter::interpreter::EthInterpreter;
    use revm_interpreter::CreateScheme;
    use revm_primitives::hardfork::SpecId;
    use rstest::rstest;

    const ADDRESS_A: Address = address!("1000000000000000000000000000000000000001");
    const ADDRESS_B: Address = address!("2000000000000000000000000000000000000002");

    type TestEvm = ArcEvm<
        EthEvmContext<InMemoryDB>,
        NoOpInspector,
        EthInstructions<EthInterpreter, EthEvmContext<InMemoryDB>>,
        PrecompilesMap,
    >;

    fn is_account_cold(evm: &TestEvm, address: Address) -> bool {
        let journal = evm.inner.ctx.journal();
        let transaction_id = journal.inner.transaction_id;
        let account_is_cold = journal
            .inner
            .state
            .get(&address)
            .is_none_or(|account| account.is_cold_transaction_id(transaction_id));

        account_is_cold && journal.inner.warm_addresses.is_cold(&address)
    }

    fn create_arc_evm(chain_spec: Arc<ArcChainSpec>, db: InMemoryDB) -> TestEvm {
        let spec = revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
        let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
        let cfg_env = CfgEnv::new()
            .with_chain_id(chain_spec.chain_id())
            .with_spec_and_mainnet_gas_params(spec);
        let block_env = BlockEnv::default();

        let ctx = EthEvmContext::new(db, spec)
            .with_cfg(cfg_env)
            .with_block(block_env);
        let mut instruction = EthInstructions::new_mainnet_with_spec(spec);
        let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
        let inspector = NoOpInspector {};

        insert_arc_selfdestruct_instruction(&mut instruction, hardfork_flags);

        let factory = ArcEvmFactory::new(chain_spec);
        let subcall_registry = factory.build_subcall_registry(hardfork_flags);

        ArcEvm::new(
            ctx,
            inspector,
            precompiles,
            instruction,
            false,
            hardfork_flags,
            subcall_registry,
        )
    }

    fn evm_env_with_spec(spec: SpecId) -> EvmEnv {
        let cfg_env = CfgEnv::new()
            .with_chain_id(LOCAL_DEV.chain_id())
            .with_spec_and_mainnet_gas_params(spec);

        EvmEnv {
            block_env: BlockEnv::default(),
            cfg_env,
        }
    }

    #[test]
    fn factory_uses_input_spec_for_instruction_tables() {
        let factory = ArcEvmFactory::new(LOCAL_DEV.clone());
        let evm = factory.create_evm(InMemoryDB::default(), evm_env_with_spec(SpecId::TANGERINE));

        assert_eq!(evm.inner.instruction.spec, SpecId::TANGERINE);
        assert_eq!(
            evm.inner.instruction.gas_table()[opcode::DELEGATECALL as usize],
            700
        );

        let evm = factory.create_evm_with_inspector(
            InMemoryDB::default(),
            evm_env_with_spec(SpecId::TANGERINE),
            NoOpInspector {},
        );

        assert_eq!(evm.inner.instruction.spec, SpecId::TANGERINE);
        assert_eq!(
            evm.inner.instruction.gas_table()[opcode::DELEGATECALL as usize],
            700
        );
    }

    #[test]
    fn factory_registers_pq_precompile_from_block_derived_zero6() {
        use arc_precompiles::pq::PQ_ADDRESS;

        let spec = localdev_with_hardforks(&[
            (ArcHardfork::Zero3, ForkCondition::Block(0)),
            (ArcHardfork::Zero4, ForkCondition::Block(0)),
            (ArcHardfork::Zero5, ForkCondition::Block(0)),
            (ArcHardfork::Zero6, ForkCondition::Block(10)),
        ]);
        let factory = ArcEvmFactory::new(spec);
        let env_at = |number: u64| {
            let mut env = evm_env_with_spec(SpecId::PRAGUE);
            env.block_env.number = U256::from(number);
            env
        };

        let pre = factory.create_evm(InMemoryDB::default(), env_at(9));
        assert!(
            pre.inner.precompiles.get(&PQ_ADDRESS).is_none(),
            "block 9: Zero6 not yet active"
        );
        let pre =
            factory.create_evm_with_inspector(InMemoryDB::default(), env_at(9), NoOpInspector {});
        assert!(
            pre.inner.precompiles.get(&PQ_ADDRESS).is_none(),
            "block 9: Zero6 not yet active (inspector)"
        );

        let post = factory.create_evm(InMemoryDB::default(), env_at(10));
        assert!(
            post.inner.precompiles.get(&PQ_ADDRESS).is_some(),
            "block 10: Zero6 active"
        );
        let post =
            factory.create_evm_with_inspector(InMemoryDB::default(), env_at(10), NoOpInspector {});
        assert!(
            post.inner.precompiles.get(&PQ_ADDRESS).is_some(),
            "block 10: Zero6 active (inspector)"
        );
    }

    #[test]
    fn factory_applies_trace_input_limit() {
        assert_eq!(MAX_TRACE_BYTES_DEFAULT.get(), 64 * 1024 * 1024);
        let factory = ArcEvmFactory::new(LOCAL_DEV.clone());
        let evm = factory.create_evm_with_inspector(
            InMemoryDB::default(),
            evm_env_with_spec(SpecId::PRAGUE),
            NoOpInspector {},
        );
        assert_eq!(evm.max_trace_bytes, MAX_TRACE_BYTES_DEFAULT);

        let limit = NonZeroUsize::new(4096).unwrap();
        let factory = factory.with_max_trace_bytes(limit);
        let evm = factory.create_evm(InMemoryDB::default(), evm_env_with_spec(SpecId::PRAGUE));
        assert_eq!(evm.max_trace_bytes, limit);
        let evm = factory.create_evm_with_inspector(
            InMemoryDB::default(),
            evm_env_with_spec(SpecId::PRAGUE),
            NoOpInspector {},
        );
        assert_eq!(evm.max_trace_bytes, limit);
    }

    fn create_db(accounts: &[(Address, u64)]) -> InMemoryDB {
        let mut db = InMemoryDB::default();
        for (address, balance) in accounts {
            db.insert_account_info(
                *address,
                revm::state::AccountInfo {
                    balance: U256::from(*balance),
                    nonce: 0,
                    code_hash: alloy_primitives::KECCAK256_EMPTY,
                    code: None,
                    account_id: None,
                },
            );
        }
        db
    }

    fn pre_zero7_chain_spec() -> Arc<ArcChainSpec> {
        localdev_with_hardforks(&[
            (ArcHardfork::Zero3, ForkCondition::Block(0)),
            (ArcHardfork::Zero4, ForkCondition::Block(0)),
            (ArcHardfork::Zero5, ForkCondition::Block(0)),
            (ArcHardfork::Zero6, ForkCondition::Block(0)),
        ])
    }

    const PRE_ZERO9_FORKS: [(ArcHardfork, ForkCondition); 6] = [
        (ArcHardfork::Zero3, ForkCondition::Block(0)),
        (ArcHardfork::Zero4, ForkCondition::Block(0)),
        (ArcHardfork::Zero5, ForkCondition::Block(0)),
        (ArcHardfork::Zero6, ForkCondition::Block(0)),
        (ArcHardfork::Zero7, ForkCondition::Timestamp(0)),
        (ArcHardfork::Zero8, ForkCondition::Timestamp(0)),
    ];

    /// Localdev with every Arc hardfork up to Zero8, so it differs from
    /// [`zero9_chain_spec`] only in Zero9.
    fn pre_zero9_chain_spec() -> Arc<ArcChainSpec> {
        localdev_with_hardforks(&PRE_ZERO9_FORKS)
    }

    fn zero9_chain_spec() -> Arc<ArcChainSpec> {
        let mut forks = PRE_ZERO9_FORKS.to_vec();
        forks.push((ArcHardfork::Zero9, ForkCondition::Timestamp(0)));
        localdev_with_hardforks(&forks)
    }

    fn mark_blocklisted(db: &mut InMemoryDB, address: Address) {
        let slot = native_coin_control::compute_is_blocklisted_storage_slot(address);
        db.insert_account_storage(NATIVE_COIN_CONTROL_ADDRESS, slot.into(), U256::from(1))
            .expect("insert blocklist storage");
    }

    fn call_input(
        scheme: CallScheme,
        value: U256,
        caller: Address,
        target: Address,
    ) -> Box<CallInputs> {
        Box::new(CallInputs {
            scheme,
            target_address: target,
            bytecode_address: address!("2000000000000000000000000000000000000002"),
            known_bytecode: (
                revm_primitives::B256::ZERO,
                revm::bytecode::Bytecode::default(),
            ),
            value: CallValue::Transfer(value),
            input: CallInput::Bytes(Bytes::new()),
            gas_limit: 100_000,
            is_static: false,
            caller,
            return_memory_offset: 0..1,
            reservoir: 0,
            charged_new_account_state_gas: false,
        })
    }

    fn create_input(scheme: CreateScheme, value: U256, caller: Address) -> Box<CreateInputs> {
        Box::new(CreateInputs::new(
            caller,
            scheme,
            value,
            Bytes::new(),
            100_000,
            0,
        ))
    }

    /// Builds bytecode that executes `CALL(gas, target, value, 0, 0, 0, 0)`.
    ///
    /// Equivalent assembly (stack grows left-to-right, CALL pops 7 args):
    /// ```text
    ///   PUSH1  0       ; retLength
    ///   PUSH1  0       ; retOffset
    ///   PUSH1  0       ; argsLength
    ///   PUSH1  0       ; argsOffset
    ///   PUSH32 <value> ; value to transfer
    ///   PUSH20 <target>; target address
    ///   GAS            ; forward all remaining gas
    ///   CALL           ; CALL(gas, target, value, argsOffset, argsLength, retOffset, retLength)
    ///   POP            ; discard success flag
    ///   STOP
    /// ```
    #[allow(clippy::vec_init_then_push)]
    fn call_with_value_bytecode(target: Address, value: U256) -> Bytecode {
        let mut bytecode = Vec::new();

        // retLength, retOffset, argsLength, argsOffset — all zero
        bytecode.push(opcode::PUSH1);
        bytecode.push(0);
        bytecode.push(opcode::PUSH1);
        bytecode.push(0);
        bytecode.push(opcode::PUSH1);
        bytecode.push(0);
        bytecode.push(opcode::PUSH1);
        bytecode.push(0);

        // value
        bytecode.push(opcode::PUSH32);
        bytecode.extend_from_slice(&value.to_be_bytes::<32>());

        // target address
        bytecode.push(opcode::PUSH20);
        bytecode.extend_from_slice(target.as_slice());

        // gas (all remaining), CALL, discard result, stop
        bytecode.push(opcode::GAS);
        bytecode.push(opcode::CALL);
        bytecode.push(opcode::POP);
        bytecode.push(opcode::STOP);

        Bytecode::new_legacy(bytecode.into())
    }

    fn selfdestruct_to_bytecode(target: Address) -> Bytecode {
        let mut runtime = vec![opcode::PUSH20];
        runtime.extend_from_slice(target.as_slice());
        runtime.push(SELFDESTRUCT);
        Bytecode::new_raw(Bytes::from(runtime))
    }

    /// Builds bytecode that copies `init_code` into memory then executes
    /// `CREATE(value, 0, init_code.len())`.
    ///
    /// Equivalent assembly:
    /// ```text
    ///   ;; Copy init_code into memory byte-by-byte
    ///   PUSH1  <byte>  ; for each byte of init_code...
    ///   PUSH1  <index> ;   memory offset
    ///   MSTORE8        ;   memory[index] = byte
    ///   ...
    ///   ;; Execute CREATE
    ///   PUSH1  <len>   ; init_code length
    ///   PUSH1  0       ; memory offset
    ///   PUSH32 <value> ; value to endow the new contract
    ///   CREATE         ; CREATE(value, offset, length)
    ///   POP            ; discard new contract address
    ///   STOP
    /// ```
    #[allow(clippy::vec_init_then_push)]
    fn create_with_value_bytecode(init_code: &[u8], value: U256) -> Bytecode {
        let mut bytecode = Vec::new();

        // Copy init_code into memory byte-by-byte: memory[i] = init_code[i]
        for (i, byte) in init_code.iter().enumerate() {
            bytecode.push(opcode::PUSH1);
            bytecode.push(*byte);
            bytecode.push(opcode::PUSH1);
            bytecode.push(i as u8);
            bytecode.push(opcode::MSTORE8);
        }

        // length, offset
        bytecode.push(opcode::PUSH1);
        bytecode.push(init_code.len() as u8);
        bytecode.push(opcode::PUSH1);
        bytecode.push(0);

        // value
        bytecode.push(opcode::PUSH32);
        bytecode.extend_from_slice(&value.to_be_bytes::<32>());

        // CREATE, discard result, stop
        bytecode.push(opcode::CREATE);
        bytecode.push(opcode::POP);
        bytecode.push(opcode::STOP);

        Bytecode::new_legacy(bytecode.into())
    }

    fn create_test_evm(
        db: InMemoryDB,
        hardfork_flags: ArcHardforkFlags,
    ) -> ArcEvm<
        EthEvmContext<InMemoryDB>,
        NoOpInspector,
        EthInstructions<EthInterpreter, EthEvmContext<InMemoryDB>>,
        PrecompilesMap,
    > {
        let spec = SpecId::PRAGUE;
        let cfg_env = CfgEnv::new()
            .with_chain_id(LOCAL_DEV.chain_id())
            .with_spec_and_mainnet_gas_params(spec);
        let ctx = EthEvmContext::new(InMemoryDB::default(), spec)
            .with_cfg(cfg_env)
            .with_block(BlockEnv::default());
        let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
        create_test_evm_with_precompiles(db, hardfork_flags, precompiles)
    }

    fn create_test_evm_with_precompiles(
        db: InMemoryDB,
        hardfork_flags: ArcHardforkFlags,
        precompiles: PrecompilesMap,
    ) -> ArcEvm<
        EthEvmContext<InMemoryDB>,
        NoOpInspector,
        EthInstructions<EthInterpreter, EthEvmContext<InMemoryDB>>,
        PrecompilesMap,
    > {
        let spec = SpecId::PRAGUE;
        let ctx = Context::new(db, spec);
        let instruction = EthInstructions::new_mainnet_with_spec(spec);

        let subcall_registry = Arc::new(SubcallRegistry::default());
        ArcEvm::new(
            ctx,
            NoOpInspector {},
            precompiles,
            instruction,
            false,
            hardfork_flags,
            subcall_registry,
        )
    }

    #[test]
    fn test_builder_for_next_block_fallback_behavior() {
        use alloy_primitives::B256;

        // Create test setup
        let chain_spec = LOCAL_DEV.clone();
        let evm_config =
            ArcEvmConfig::new(chain_spec.clone(), ArcEvmFactory::new(chain_spec.clone()));
        let mut db = State::builder().build();
        let parent_header = ArcHeader::legacy(alloy_consensus::Header {
            number: 1,
            gas_limit: 30_000_000,
            gas_used: 21_000,
            base_fee_per_gas: Some(1_000_000_000), // 1 gwei
            timestamp: 1000,
            ..Default::default()
        });
        let sealed_parent = SealedHeader::new(parent_header, B256::ZERO);

        let attributes = NextBlockEnvAttributes {
            timestamp: 1001,
            prev_randao: B256::ZERO,
            suggested_fee_recipient: Address::repeat_byte(0x42),
            gas_limit: 30_000_000,
            parent_beacon_block_root: None,
            withdrawals: None,
            extra_data: Default::default(),
            slot_number: None,
        };

        let result = evm_config.builder_for_next_block(&mut db, &sealed_parent, attributes);
        assert!(
            result.is_ok(),
            "builder_for_next_block should succeed when ProtocolConfig is absent"
        );
    }

    #[derive(Debug, thiserror::Error)]
    #[error("forced ProtocolConfig database read failure")]
    struct ForcedProtocolConfigReadError;
    impl revm::database_interface::DBErrorMarker for ForcedProtocolConfigReadError {}

    #[derive(Debug)]
    struct ProtocolConfigReadFailingDb {
        inner: InMemoryDB,
    }

    impl revm::Database for ProtocolConfigReadFailingDb {
        type Error = ForcedProtocolConfigReadError;

        fn basic(
            &mut self,
            address: Address,
        ) -> Result<Option<revm::state::AccountInfo>, Self::Error> {
            if address == arc_execution_config::protocol_config::PROTOCOL_CONFIG_ADDRESS {
                return Err(ForcedProtocolConfigReadError);
            }
            <InMemoryDB as revm::Database>::basic(&mut self.inner, address)
                .map_err(|infallible: core::convert::Infallible| match infallible {})
        }

        fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Self::Error> {
            <InMemoryDB as revm::Database>::code_by_hash(&mut self.inner, code_hash)
                .map_err(|infallible: core::convert::Infallible| match infallible {})
        }

        fn storage(
            &mut self,
            address: Address,
            index: revm::primitives::StorageKey,
        ) -> Result<revm::primitives::StorageValue, Self::Error> {
            if address == arc_execution_config::protocol_config::PROTOCOL_CONFIG_ADDRESS {
                return Err(ForcedProtocolConfigReadError);
            }
            <InMemoryDB as revm::Database>::storage(&mut self.inner, address, index)
                .map_err(|infallible: core::convert::Infallible| match infallible {})
        }

        fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
            <InMemoryDB as revm::Database>::block_hash(&mut self.inner, number)
                .map_err(|infallible: core::convert::Infallible| match infallible {})
        }
    }

    #[test]
    fn test_builder_for_next_block_database_error_aborts() {
        let chain_spec = LOCAL_DEV.clone();
        let evm_config =
            ArcEvmConfig::new(chain_spec.clone(), ArcEvmFactory::new(chain_spec.clone()));
        let mut db = State::builder()
            .with_database(ProtocolConfigReadFailingDb {
                inner: InMemoryDB::default(),
            })
            .build();
        let parent_header = ArcHeader::legacy(alloy_consensus::Header {
            number: 1,
            gas_limit: 30_000_000,
            gas_used: 21_000,
            base_fee_per_gas: Some(1_000_000_000),
            timestamp: 1000,
            ..Default::default()
        });
        let sealed_parent = SealedHeader::new(parent_header, B256::ZERO);

        let attributes = NextBlockEnvAttributes {
            timestamp: 1001,
            prev_randao: B256::ZERO,
            suggested_fee_recipient: Address::repeat_byte(0x42),
            gas_limit: 30_000_000,
            parent_beacon_block_root: None,
            withdrawals: None,
            extra_data: Default::default(),
            slot_number: None,
        };

        let err = evm_config
            .builder_for_next_block(&mut db, &sealed_parent, attributes)
            .err()
            .expect("builder_for_next_block must abort on ProtocolConfig database faults");
        let message = err.to_string();
        assert!(
            message.contains("ProtocolConfig fee params database error"),
            "expected ConfigureEvm error wrapper, got: {message}"
        );
        assert!(
            message.contains("forced ProtocolConfig database read failure"),
            "expected underlying DB error to be preserved, got: {message}"
        );
    }

    #[test]
    fn test_system_call_preserves_basic_system_call_semantics() {
        let chain_spec = LOCAL_DEV.clone();
        let system_contract = Address::repeat_byte(0x21);
        let return_value = U256::from(42);

        // PUSH1 0x2a PUSH1 0x00 MSTORE PUSH1 0x20 PUSH1 0x00 RETURN
        let runtime = Bytecode::new_raw(Bytes::from(vec![
            0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
        ]));

        let mut db = create_db(&[]);
        db.insert_account_info(
            system_contract,
            revm::state::AccountInfo {
                balance: U256::ZERO,
                nonce: 1,
                code_hash: keccak256(runtime.bytecode()),
                code: Some(runtime),
                account_id: None,
            },
        );
        let mut evm = create_arc_evm(chain_spec, db);

        let result = alloy_evm::Evm::transact_system_call(
            &mut evm,
            Address::ZERO,
            system_contract,
            Bytes::new(),
        )
        .expect("system call should execute");

        assert!(result.result.is_success(), "system call should succeed");
        assert_eq!(
            result.result.logs().len(),
            0,
            "zero-value system call should emit no logs"
        );
        assert_eq!(
            result
                .result
                .output()
                .expect("successful system call should return output")
                .as_ref(),
            &return_value.to_be_bytes::<32>()
        );
    }

    #[test]
    fn test_zero7_system_call_uses_arc_frame_init_for_nested_blocklist_checks() {
        let chain_spec = LOCAL_DEV.clone();
        let system_contract = Address::repeat_byte(0x21);
        let blocklisted_target = Address::repeat_byte(0x22);
        let transfer_amount = U256::from(7);
        let runtime = call_with_value_bytecode(blocklisted_target, transfer_amount);

        let mut db = create_db(&[]);
        db.insert_account_info(
            system_contract,
            revm::state::AccountInfo {
                balance: transfer_amount,
                nonce: 1,
                code_hash: keccak256(runtime.bytecode()),
                code: Some(runtime),
                account_id: None,
            },
        );
        mark_blocklisted(&mut db, blocklisted_target);
        let mut evm = create_arc_evm(chain_spec, db);

        let result = alloy_evm::Evm::transact_system_call(
            &mut evm,
            Address::ZERO,
            system_contract,
            Bytes::new(),
        )
        .expect("system call should execute");

        assert!(
            result.result.is_success(),
            "parent system call should succeed after catching failed child CALL"
        );
        assert_eq!(
            result.result.logs().len(),
            0,
            "blocked child value transfer should not emit an EIP-7708 log"
        );

        let target_balance = result
            .state
            .get(&blocklisted_target)
            .map(|account| account.info.balance)
            .unwrap_or(U256::ZERO);
        assert_eq!(
            target_balance,
            U256::ZERO,
            "nested CALL to blocklisted target should be rejected before value transfer"
        );
    }

    #[test]
    fn test_system_call_preloads_native_coin_control_for_selfdestruct_blocklist() {
        let chain_spec = LOCAL_DEV.clone();
        let system_contract = Address::repeat_byte(0x21);
        let blocklisted_target = Address::repeat_byte(0x22);
        let runtime = selfdestruct_to_bytecode(blocklisted_target);

        let mut db = create_db(&[]);
        db.insert_account_info(
            system_contract,
            revm::state::AccountInfo {
                balance: U256::from(1),
                nonce: 1,
                code_hash: keccak256(runtime.bytecode()),
                code: Some(runtime),
                account_id: None,
            },
        );
        mark_blocklisted(&mut db, blocklisted_target);
        let mut evm = create_arc_evm(chain_spec, db);

        let result = alloy_evm::Evm::transact_system_call(
            &mut evm,
            Address::ZERO,
            system_contract,
            Bytes::new(),
        )
        .expect("system call should execute");

        let ExecutionResult::Revert { output, .. } = result.result else {
            panic!("system call selfdestruct to blocklisted target should revert");
        };
        assert_eq!(
            output,
            arc_precompiles::helpers::revert_message_to_bytes(ERR_BLOCKED_ADDRESS),
        );
    }

    #[test]
    fn test_pre_zero7_system_call_preserves_nested_call_blocklist_bypass() {
        let chain_spec = pre_zero7_chain_spec();
        let system_contract = Address::repeat_byte(0x21);
        let blocklisted_target = Address::repeat_byte(0x22);
        let transfer_amount = U256::from(7);
        let runtime = call_with_value_bytecode(blocklisted_target, transfer_amount);

        let mut db = create_db(&[]);
        db.insert_account_info(
            system_contract,
            revm::state::AccountInfo {
                balance: transfer_amount,
                nonce: 1,
                code_hash: keccak256(runtime.bytecode()),
                code: Some(runtime),
                account_id: None,
            },
        );
        mark_blocklisted(&mut db, blocklisted_target);

        let mut evm = create_arc_evm(chain_spec, db);
        let result = alloy_evm::Evm::transact_system_call(
            &mut evm,
            Address::ZERO,
            system_contract,
            Bytes::new(),
        )
        .expect("system call should execute");

        assert!(
            result.result.is_success(),
            "pre-Zero7 system-call nested CALL should bypass Arc frame blocklist hooks"
        );
        let target_balance = result
            .state
            .get(&blocklisted_target)
            .map(|account| account.info.balance)
            .unwrap_or(U256::ZERO);
        assert_eq!(target_balance, transfer_amount);
    }

    #[test]
    fn test_pre_zero7_system_call_preserves_selfdestruct_blocklist_fail_open() {
        let chain_spec = pre_zero7_chain_spec();
        let system_contract = Address::repeat_byte(0x21);
        let blocklisted_target = Address::repeat_byte(0x22);
        let runtime = selfdestruct_to_bytecode(blocklisted_target);

        let mut db = create_db(&[]);
        db.insert_account_info(
            system_contract,
            revm::state::AccountInfo {
                balance: U256::from(1),
                nonce: 1,
                code_hash: keccak256(runtime.bytecode()),
                code: Some(runtime),
                account_id: None,
            },
        );
        mark_blocklisted(&mut db, blocklisted_target);
        let mut evm = create_arc_evm(chain_spec, db);

        let result = alloy_evm::Evm::transact_system_call(
            &mut evm,
            Address::ZERO,
            system_contract,
            Bytes::new(),
        )
        .expect("system call should execute");

        assert!(
            result.result.is_success(),
            "pre-Zero7 system call should preserve old fail-open SELFDESTRUCT behavior"
        );
    }

    #[rstest]
    #[case::transact(false, false)]
    #[case::inspect(true, false)]
    #[case::replay(false, true)]
    fn system_transactions_are_rejected_before_execution(
        #[case] inspect: bool,
        #[case] replay: bool,
        #[values(arc_primitives::SYSTEM_ADDRESS, ADDRESS_A)] caller: Address,
        #[values(
            revm_primitives::TxKind::Call(ADDRESS_B),
            revm_primitives::TxKind::Create
        )]
        kind: revm_primitives::TxKind,
    ) {
        let chain_spec = LOCAL_DEV.clone();
        let envelope = ArcTxEnvelope::new_system_tx(chain_spec.chain_id(), 0, kind, Bytes::new());
        let tx = <TxEnv as alloy_evm::FromRecoveredTx<ArcTxEnvelope>>::from_recovered_tx(
            &envelope, caller,
        );
        let mut evm = create_arc_evm(chain_spec, create_db(&[(caller, 1000)]));
        evm.inspect = inspect;

        let result = if replay {
            evm.inner.ctx.set_tx(tx);
            evm.replay().map(|_| ())
        } else {
            alloy_evm::Evm::transact_raw(&mut evm, tx).map(|_| ())
        };

        assert!(
            matches!(result, Err(EVMError::Transaction(InvalidTransaction::Str(ref message)))
                if message == "system transactions are not supported"),
            "expected system transaction rejection, got {result:?}"
        );
        assert!(evm.finalize().is_empty(), "rejection must not change state");
    }

    /// Under Zero5, Arc self-emits EIP-7708 Transfer logs for CALL/CREATE value transfers.
    #[test]
    fn test_transact_one_eip7708_log_under_zero5() {
        use alloy_primitives::B256;
        use revm::handler::SYSTEM_ADDRESS;
        use revm_primitives::TxKind;

        let chain_spec = localdev_with_hardforks(&[
            (ArcHardfork::Zero3, ForkCondition::Block(0)),
            (ArcHardfork::Zero4, ForkCondition::Block(0)),
            (ArcHardfork::Zero5, ForkCondition::Block(0)),
        ]);
        let sender = Address::repeat_byte(0x01);
        let receiver = Address::repeat_byte(0x02);
        let amount = U256::from(100);
        let tx = TxEnv {
            caller: sender,
            kind: TxKind::Call(receiver),
            value: amount,
            gas_limit: 21_000,
            gas_price: 0,
            chain_id: Some(chain_spec.chain_id()),
            ..Default::default()
        };
        let db = create_db(&[(sender, 1000)]);
        let mut evm = create_arc_evm(chain_spec.clone(), db);

        let result = evm.transact_one(tx).expect("transact_one should succeed");

        assert!(
            matches!(result, ExecutionResult::Success { .. }),
            "transact_one execution should succeed"
        );
        let logs = match &result {
            ExecutionResult::Success { logs, .. } => logs,
            _ => panic!("Expected Success result"),
        };
        assert_eq!(logs.len(), 1, "Zero5: expect 1 EIP-7708 Transfer log");
        assert_eq!(
            logs[0].address, SYSTEM_ADDRESS,
            "Log should be from EIP-7708 system address"
        );
        // Verify full log content: 3 topics (event sig, from, to) + amount data
        assert_eq!(
            logs[0].topics().len(),
            3,
            "EIP-7708 Transfer log should have 3 topics"
        );
        assert_eq!(
            logs[0].topics()[1],
            B256::left_padding_from(sender.as_slice()),
            "topic[1] should be sender address"
        );
        assert_eq!(
            logs[0].topics()[2],
            B256::left_padding_from(receiver.as_slice()),
            "topic[2] should be receiver address"
        );
        assert_eq!(
            logs[0].data.data.as_ref(),
            &amount.to_be_bytes::<32>(),
            "log data should encode the transfer amount"
        );
    }

    /// Under Zero5, replay emits EIP-7708 Transfer logs.
    #[test]
    fn test_replay_eip7708_log_under_zero5() {
        use alloy_primitives::B256;
        use arc_execution_config::{chainspec::localdev_with_hardforks, hardforks::ArcHardfork};
        use revm::handler::SYSTEM_ADDRESS;
        use revm_primitives::TxKind;

        let chain_spec = localdev_with_hardforks(&[
            (ArcHardfork::Zero3, ForkCondition::Block(0)),
            (ArcHardfork::Zero4, ForkCondition::Block(0)),
            (ArcHardfork::Zero5, ForkCondition::Block(0)),
        ]);
        let sender = Address::repeat_byte(0x01);
        let receiver = Address::repeat_byte(0x02);
        let amount = U256::from(100);
        let tx = TxEnv {
            caller: sender,
            kind: TxKind::Call(receiver),
            value: amount,
            gas_limit: 21_000,
            gas_price: 0,
            chain_id: Some(chain_spec.chain_id()),
            ..Default::default()
        };
        let db = create_db(&[(sender, 1000)]);
        let mut evm = create_arc_evm(chain_spec.clone(), db);

        evm.inner.ctx.set_tx(tx);
        let replay_result = evm.replay().expect("replay should succeed");

        assert!(
            matches!(replay_result.result, ExecutionResult::Success { .. }),
            "replay execution should succeed"
        );
        let replay_logs = match &replay_result.result {
            ExecutionResult::Success { logs, .. } => logs,
            _ => panic!("Expected Success result"),
        };
        assert_eq!(
            replay_logs.len(),
            1,
            "Zero5: expect 1 EIP-7708 Transfer log in replay"
        );
        assert_eq!(
            replay_logs[0].address, SYSTEM_ADDRESS,
            "Log should be from EIP-7708 system address"
        );
        // Verify full log content
        assert_eq!(
            replay_logs[0].topics()[1],
            B256::left_padding_from(sender.as_slice()),
            "topic[1] should be sender address"
        );
        assert_eq!(
            replay_logs[0].topics()[2],
            B256::left_padding_from(receiver.as_slice()),
            "topic[2] should be receiver address"
        );
        assert_eq!(
            replay_logs[0].data.data.as_ref(),
            &amount.to_be_bytes::<32>(),
            "log data should encode the transfer amount"
        );
    }

    /// Zero-value CALL emits no log (transfer amount check short-circuits).
    #[test]
    fn test_baseline_zero_value_call_no_log() {
        let db = CacheDB::new(EmptyDB::default());
        let flags = ArcHardforkFlags::default();
        let mut evm = create_test_evm(db, flags);

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let mut frame = FrameInit {
            frame_input: FrameInput::Call(call_input(
                CallScheme::Call,
                U256::ZERO,
                ADDRESS_A,
                ADDRESS_B,
            )),
            memory: SharedMemory::default(),
            depth: 1,
        };

        let result = evm.before_frame_init(&mut frame).unwrap();
        assert!(
            matches!(result, BeforeFrameInitResult::None),
            "zero-value call should return None (no log, no blocklist checks)"
        );
    }

    #[test]
    fn test_create2_with_value_normalizes_to_custom_address() {
        let db = CacheDB::new(EmptyDB::default());
        let mut evm = create_test_evm(db, ArcHardforkFlags::with(&[ArcHardfork::Zero5]));
        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let salt = U256::from(123);
        let init_code = Bytes::from(vec![0x60, 0x00, 0x60, 0x00, 0xF3]);
        let expected_address = ADDRESS_A.create2(salt.to_be_bytes(), keccak256(&init_code));
        let mut frame = FrameInit {
            frame_input: FrameInput::Create(Box::new(CreateInputs::new(
                ADDRESS_A,
                CreateScheme::Create2 { salt },
                U256::from(1),
                init_code,
                100_000,
                0,
            ))),
            memory: SharedMemory::default(),
            depth: 0,
        };

        let transfer_result = evm.before_frame_init(&mut frame).unwrap();
        assert!(
            matches!(transfer_result, BeforeFrameInitResult::Log(_, _)),
            "CREATE2 with value should produce a transfer log, got {transfer_result:?}"
        );

        let FrameInput::Create(inputs) = &frame.frame_input else {
            panic!("expected CREATE frame");
        };
        assert_eq!(
            inputs.scheme(),
            CreateScheme::Custom {
                address: expected_address,
            },
            "CREATE2 should be normalized to the precomputed custom address"
        );
    }

    #[test]
    fn test_create2_with_value_rejects_blocklisted_created_address() {
        let db = CacheDB::new(EmptyDB::default());
        let mut evm = create_test_evm(db, ArcHardforkFlags::with(&[ArcHardfork::Zero5]));
        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let salt = U256::from(456);
        let init_code = Bytes::from(vec![0x60, 0x00, 0x60, 0x00, 0xF3]);
        let expected_address = ADDRESS_A.create2(salt.to_be_bytes(), keccak256(&init_code));
        let storage_slot =
            native_coin_control::compute_is_blocklisted_storage_slot(expected_address);
        evm.ctx_mut()
            .journal_mut()
            .sstore(
                NATIVE_COIN_CONTROL_ADDRESS,
                storage_slot.into(),
                U256::from(1),
            )
            .unwrap();

        let mut frame = FrameInit {
            frame_input: FrameInput::Create(Box::new(CreateInputs::new(
                ADDRESS_A,
                CreateScheme::Create2 { salt },
                U256::from(1),
                init_code,
                100_000,
                0,
            ))),
            memory: SharedMemory::default(),
            depth: 0,
        };

        let transfer_result = evm.before_frame_init(&mut frame).unwrap();
        assert!(
            matches!(transfer_result, BeforeFrameInitResult::Reverted(_)),
            "CREATE2 to blocklisted created address should revert, got {transfer_result:?}"
        );

        let FrameInput::Create(inputs) = &frame.frame_input else {
            panic!("expected CREATE frame");
        };
        assert_eq!(
            inputs.scheme(),
            CreateScheme::Custom {
                address: expected_address,
            },
            "rejected CREATE2 should still carry the precomputed custom address"
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum CreateScenario {
        /// An EOA sends a value-bearing CREATE transaction.
        TopLevel,
        /// A factory contract runs a value-bearing CREATE.
        Nested,
    }

    #[derive(Debug)]
    enum CreateExpected {
        /// The transaction is rejected as blocklisted before execution.
        Invalid,
        Executed {
            success: bool,
            creator_nonce: u64,
        },
    }

    const CREATE_SENDER: Address = address!("5555555555555555555555555555555555555555");
    const CREATE_FACTORY: Address = address!("6666666666666666666666666666666666666666");
    // Derived by hand with `cast compute-address <creator> --nonce <n>`.
    const SENDER_CREATED_AT_NONCE_0: Address = address!("3add2a25f91d1a73785a204ac8fb006a0fc5344b");
    const FACTORY_CREATED_AT_NONCE_1: Address =
        address!("73c4a97892c8afb97f81d2484cf310451d5abb12");

    /// A value-bearing CREATE to a blocklisted address. From Zero9 the transaction is invalid. A
    /// nested creation reverts and leaves the creator nonce unchanged on both sides of the fork.
    #[rstest]
    #[case::top_level_initcode_reverts(
        CreateScenario::TopLevel,
        false,
        true,
        CreateExpected::Executed { success: false, creator_nonce: 1 }
    )]
    #[case::top_level_blocked_pre_zero9(
        CreateScenario::TopLevel,
        true,
        false,
        CreateExpected::Executed { success: false, creator_nonce: 0 }
    )]
    #[case::top_level_blocked(CreateScenario::TopLevel, true, true, CreateExpected::Invalid)]
    #[case::nested_initcode_reverts_pre_zero9(
        CreateScenario::Nested,
        false,
        false,
        CreateExpected::Executed { success: true, creator_nonce: 2 }
    )]
    #[case::nested_initcode_reverts(
        CreateScenario::Nested,
        false,
        true,
        CreateExpected::Executed { success: true, creator_nonce: 2 }
    )]
    #[case::nested_blocked_pre_zero9(
        CreateScenario::Nested,
        true,
        false,
        CreateExpected::Executed { success: true, creator_nonce: 1 }
    )]
    #[case::nested_blocked(
        CreateScenario::Nested,
        true,
        true,
        CreateExpected::Executed { success: true, creator_nonce: 1 }
    )]
    fn test_value_create_to_blocklisted_address(
        #[case] scenario: CreateScenario,
        #[case] blocked: bool,
        #[case] zero9: bool,
        #[case] expected: CreateExpected,
        #[values(false, true)] inspect: bool,
    ) {
        use revm_primitives::TxKind;

        let revert_initcode = [opcode::PUSH1, 0, opcode::PUSH1, 0, opcode::REVERT];
        let amount = U256::from(100);
        let mut db = create_db(&[(CREATE_SENDER, 1000)]);

        let (creator, created, tx_kind, tx_value, tx_data) = match scenario {
            CreateScenario::TopLevel => (
                CREATE_SENDER,
                SENDER_CREATED_AT_NONCE_0,
                TxKind::Create,
                amount,
                Bytes::copy_from_slice(&revert_initcode),
            ),
            CreateScenario::Nested => {
                let runtime = create_with_value_bytecode(&revert_initcode, amount);
                db.insert_account_info(
                    CREATE_FACTORY,
                    AccountInfo {
                        balance: U256::from(1000),
                        nonce: 1,
                        code_hash: runtime.hash_slow(),
                        code: Some(runtime),
                        account_id: None,
                    },
                );
                (
                    CREATE_FACTORY,
                    FACTORY_CREATED_AT_NONCE_1,
                    TxKind::Call(CREATE_FACTORY),
                    U256::ZERO,
                    Bytes::new(),
                )
            }
        };
        if blocked {
            mark_blocklisted(&mut db, created);
        }

        let chain_spec = if zero9 {
            zero9_chain_spec()
        } else {
            pre_zero9_chain_spec()
        };
        let mut evm = create_arc_evm(chain_spec.clone(), db);
        let tx = TxEnv {
            caller: CREATE_SENDER,
            kind: tx_kind,
            value: tx_value,
            data: tx_data,
            gas_limit: 200_000,
            gas_price: 0,
            chain_id: Some(chain_spec.chain_id()),
            ..Default::default()
        };
        let outcome = if inspect {
            evm.inspect_tx(tx)
        } else {
            evm.inner.ctx.set_tx(tx);
            evm.replay()
        };

        match expected {
            CreateExpected::Invalid => match outcome {
                Err(EVMError::Transaction(InvalidTransaction::Str(msg))) => {
                    assert_eq!(msg, ERR_BLOCKED_ADDRESS);
                }
                other => panic!("expected a blocklist rejection, got: {other:?}"),
            },
            CreateExpected::Executed {
                success,
                creator_nonce,
            } => {
                let ResultAndState { result, state } = outcome.expect("transaction should execute");
                assert_eq!(
                    result.is_success(),
                    success,
                    "unexpected result: {result:?}"
                );
                assert_eq!(
                    state.get(&creator).expect("creator in state").info.nonce,
                    creator_nonce
                );
            }
        }
    }

    struct BlocklistTestCase {
        name: &'static str,
        frame_input: FrameInput,
        sender_blocklisted: bool,
        recipient_blocklisted: bool,
        expected_reverted: bool,
        expect_context_db_error: bool,
    }

    fn run_blocklist_test_case(
        test_case: &BlocklistTestCase,
        hardfork: ArcHardfork,
        sender: Address,
        recipient: Address,
    ) {
        println!(
            "Running blocklist test case: {} (hardfork: {:?})",
            test_case.name, hardfork
        );

        let mut frame = FrameInit {
            frame_input: test_case.frame_input.clone(),
            memory: SharedMemory::default(),
            depth: 0,
        };

        let db = CacheDB::new(EmptyDB::default());
        let mut evm = create_test_evm(db, ArcHardforkFlags::with(&[hardfork]));

        // Set transaction nonce for CREATE address calculation
        evm.ctx_mut().tx.nonce = 0;

        if test_case.expect_context_db_error {
            // Intentionally do NOT load the account into the journal
            // This will cause is_address_blocklisted to fail (sload panics when account is not loaded)
            let transfer_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                evm.before_frame_init(&mut frame)
            }));

            assert!(
                transfer_result.is_err(),
                "{} (hardfork: {:?}): expected panic when account is not loaded but got {:?}",
                test_case.name,
                hardfork,
                transfer_result
            );
            return;
        }

        // Load native coin control account
        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        // Set sender blocklist status
        if test_case.sender_blocklisted {
            let storage_slot = native_coin_control::compute_is_blocklisted_storage_slot(sender);
            evm.ctx_mut()
                .journal_mut()
                .sstore(
                    NATIVE_COIN_CONTROL_ADDRESS,
                    storage_slot.into(),
                    U256::from(1), // Non-zero means blocklisted
                )
                .unwrap();
        }

        // Set recipient blocklist status
        if test_case.recipient_blocklisted {
            let storage_slot = native_coin_control::compute_is_blocklisted_storage_slot(recipient);
            evm.ctx_mut()
                .journal_mut()
                .sstore(
                    NATIVE_COIN_CONTROL_ADDRESS,
                    storage_slot.into(),
                    U256::from(1), // Non-zero means blocklisted
                )
                .unwrap();
        }

        let transfer_result = evm.before_frame_init(&mut frame).unwrap();

        if test_case.expected_reverted {
            assert!(
                matches!(transfer_result, BeforeFrameInitResult::Reverted(_)),
                "{} (hardfork: {:?}): expected blocklist violation but got {:?}",
                test_case.name,
                hardfork,
                transfer_result
            );
            if let BeforeFrameInitResult::Reverted(reverted) = transfer_result {
                assert_eq!(
                    reverted.gas().total_gas_spent(),
                    0,
                    "{} (hardfork: {:?}): depth-0 reverts should have zero gas spent",
                    test_case.name,
                    hardfork
                );
            }
        } else {
            assert!(
                !matches!(transfer_result, BeforeFrameInitResult::Reverted(_)),
                "{} (hardfork: {:?}): unexpected blocklist violation",
                test_case.name,
                hardfork
            );
        }
    }

    #[test]
    fn test_capture_transfer_events_with_blocklist() {
        let sender = address!("A000000000000000000000000000000000000001");
        let recipient = address!("B000000000000000000000000000000000000002");

        let test_cases = vec![
            BlocklistTestCase {
                name: "call_with_value_sender_blocklisted",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::Call,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: true,
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "call_with_value_recipient_blocklisted",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::Call,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: false,
                recipient_blocklisted: true,
                expected_reverted: true,
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "call_with_value_both_blocklisted",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::Call,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: true,
                expected_reverted: true,
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "call_with_value_neither_blocklisted",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::Call,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: false,
                recipient_blocklisted: false,
                expected_reverted: false,
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "call_zero_value_sender_blocklisted_bypassed",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::Call,
                    U256::ZERO,
                    sender,
                    recipient,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: false, // Zero value bypasses blocklist
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "call_zero_value_recipient_blocklisted_bypassed",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::Call,
                    U256::ZERO,
                    sender,
                    recipient,
                )),
                sender_blocklisted: false,
                recipient_blocklisted: true,
                expected_reverted: false, // Zero value bypasses blocklist
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "delegatecall_sender_blocklisted_bypassed",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::DelegateCall,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: false, // DelegateCall doesn't transfer value
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "staticcall_recipient_blocklisted_bypassed",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::StaticCall,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: false,
                recipient_blocklisted: true,
                expected_reverted: false, // StaticCall doesn't transfer value
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "callcode_sender_blocklisted_bypassed",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::CallCode,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: false, // CallCode doesn't transfer value
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "create_with_value_sender_blocklisted",
                frame_input: FrameInput::Create(create_input(
                    CreateScheme::Create,
                    U256::from(100),
                    sender,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: true,
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "create2_with_value_sender_blocklisted",
                frame_input: FrameInput::Create(create_input(
                    CreateScheme::Create2 {
                        salt: U256::from(456),
                    },
                    U256::from(100),
                    sender,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: true,
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "create_zero_value_sender_blocklisted_bypassed",
                frame_input: FrameInput::Create(create_input(
                    CreateScheme::Create,
                    U256::ZERO,
                    sender,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: false, // Zero value bypasses blocklist
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "create2_zero_value_sender_blocklisted_bypassed",
                frame_input: FrameInput::Create(create_input(
                    CreateScheme::Create2 {
                        salt: U256::from(789),
                    },
                    U256::ZERO,
                    sender,
                )),
                sender_blocklisted: true,
                recipient_blocklisted: false,
                expected_reverted: false, // Zero value bypasses blocklist
                expect_context_db_error: false,
            },
            BlocklistTestCase {
                name: "call_with_value_context_db_error",
                frame_input: FrameInput::Call(call_input(
                    CallScheme::Call,
                    U256::from(100),
                    sender,
                    recipient,
                )),
                sender_blocklisted: false,
                recipient_blocklisted: false,
                expected_reverted: false, // Not used - this test expects ContextDbError
                expect_context_db_error: true,
            },
        ];

        for hardfork in [ArcHardfork::Zero4, ArcHardfork::Zero5, ArcHardfork::Zero6] {
            for test_case in &test_cases {
                run_blocklist_test_case(test_case, hardfork, sender, recipient);
            }
        }
    }

    /// Guards against the static_gas regression introduced during the revm v29→v32 migration.
    /// revm v32 moved SELFDESTRUCT's 5000 base gas (EIP-150) from the instruction handler to
    /// the instruction table's static_gas field. Since Arc overrides the instruction entry via
    /// insert_instruction, the static_gas must be set explicitly or it silently drops to 0.
    #[test]
    fn selfdestruct_static_gas_is_5000() {
        let db = InMemoryDB::default();
        let evm = create_arc_evm(LOCAL_DEV.clone(), db);
        let static_gas = evm.inner.instruction.gas_table()[SELFDESTRUCT as usize];
        assert_eq!(
            static_gas, 5000,
            "SELFDESTRUCT static gas must be 5000 (EIP-150)"
        );
    }

    /// Transaction-level regression test: a Zero5 SELFDESTRUCT with nonzero balance
    /// must produce exactly one EIP-7708 Transfer log in the final receipt.
    #[test]
    fn test_zero5_selfdestruct_emits_eip7708_log_in_receipt() {
        use alloy_primitives::b256;
        use arc_execution_config::{chainspec::localdev_with_hardforks, hardforks::ArcHardfork};
        use revm::handler::SYSTEM_ADDRESS;
        use revm_primitives::TxKind;

        let chain_spec = localdev_with_hardforks(&[
            (ArcHardfork::Zero3, ForkCondition::Block(0)),
            (ArcHardfork::Zero4, ForkCondition::Block(0)),
            (ArcHardfork::Zero5, ForkCondition::Block(0)),
        ]);

        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xBB);
        let beneficiary = Address::repeat_byte(0xCC);
        let contract_balance = U256::from(500);

        // Bytecode: PUSH20 <beneficiary> SELFDESTRUCT
        let mut code = vec![opcode::PUSH20];
        code.extend_from_slice(beneficiary.as_slice());
        code.push(SELFDESTRUCT);
        let runtime = Bytecode::new_raw(Bytes::from(code.clone()));

        let mut db = create_db(&[(sender, 1000)]);
        db.insert_account_info(
            contract,
            revm::state::AccountInfo {
                balance: contract_balance,
                nonce: 1,
                code_hash: keccak256(&code),
                code: Some(runtime),
                account_id: None,
            },
        );

        let mut evm = create_arc_evm(chain_spec.clone(), db);
        let tx = TxEnv {
            caller: sender,
            kind: TxKind::Call(contract),
            value: U256::ZERO,
            gas_limit: 100_000,
            gas_price: 0,
            chain_id: Some(chain_spec.chain_id()),
            ..Default::default()
        };

        let result = evm.transact_one(tx).expect("transaction should execute");
        assert!(
            result.is_success(),
            "Zero5 SELFDESTRUCT to non-zero beneficiary should succeed, got {:?}",
            result
        );

        let logs = result.logs();
        assert_eq!(
            logs.len(),
            1,
            "Zero5 SELFDESTRUCT should emit exactly one EIP-7708 Transfer log, got {}",
            logs.len()
        );

        let log = &logs[0];
        assert_eq!(
            log.address, SYSTEM_ADDRESS,
            "Log should come from the EIP-7708 system address"
        );

        let topics = log.data.topics();
        assert_eq!(topics.len(), 3, "Transfer log should have 3 topics");
        // topic0: Transfer(address,address,uint256) selector
        assert_eq!(
            topics[0],
            b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"),
        );
        // topic1: from = contract
        assert_eq!(topics[1], B256::left_padding_from(contract.as_slice()));
        // topic2: to = beneficiary
        assert_eq!(topics[2], B256::left_padding_from(beneficiary.as_slice()));
        // data: amount = contract balance
        assert_eq!(
            log.data.data.as_ref(),
            &contract_balance.to_be_bytes::<32>()
        );
    }

    #[test]
    fn transfer_to_selfdestruct_account() {
        let db = InMemoryDB::default();
        let mut evm = create_test_evm(
            db,
            ArcHardforkFlags::with(&[ArcHardfork::Zero4, ArcHardfork::Zero5]),
        );

        // Load native coin control account
        let spec_id = evm.ctx().cfg.spec;
        let journal = evm.ctx_mut().journal_mut();
        journal.load_account(NATIVE_COIN_CONTROL_ADDRESS).unwrap();

        // 1. Prepare ADDRESS_B as a destructed account.
        journal
            .load_account_mut_optional_code(ADDRESS_A, false)
            .expect("load ADDRESS_A")
            .set_balance(U256::from(100));
        journal.load_account(ADDRESS_B).expect("load ADDRESS_B");
        journal
            .create_account_checkpoint(ADDRESS_A, ADDRESS_B, U256::from(100), spec_id)
            .unwrap();
        journal
            .selfdestruct(ADDRESS_B, ADDRESS_A, false)
            .expect("selfdestruct");

        // 2. Prepare frame to transfer balance from ADDRESS_A to ADDRESS_B
        let mut frame = FrameInit {
            frame_input: FrameInput::Call(Box::new(CallInputs {
                scheme: CallScheme::Call,
                target_address: ADDRESS_B,
                bytecode_address: ADDRESS_A,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::from(100)),
                input: CallInput::Bytes(Bytes::new()),
                gas_limit: 100_000,
                caller: ADDRESS_A,
                is_static: false,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            })),
            memory: SharedMemory::default(),
            depth: 0,
        };

        assert!(
            !is_account_cold(&evm, ADDRESS_B),
            "selfdestructed target should be warm after setup"
        );

        // 3. Should revert on transferring to destructed account
        let result = evm.before_frame_init(&mut frame);
        assert!(
            matches!(result, Ok(BeforeFrameInitResult::Reverted(_))),
            "expect revert on transferring to destructed account"
        );

        assert!(
            !is_account_cold(&evm, ADDRESS_B),
            "checkpointed selfdestruct probe should not make an already-warm target cold"
        );
    }

    /// Covers the Zero7 checkpoint branch reached only when the selfdestructed
    /// transfer target is cold, i.e. the selfdestruct happened in an earlier
    /// transaction. `transfer_to_selfdestruct_account` covers the same-transaction
    /// (warm) corner case.
    #[rstest]
    #[case::no_zero7(&[ArcHardfork::Zero4, ArcHardfork::Zero5], false)]
    #[case::zero7_enabled(
        &[
            ArcHardfork::Zero4,
            ArcHardfork::Zero5,
            ArcHardfork::Zero6,
            ArcHardfork::Zero7,
        ],
        true
    )]
    fn transfer_to_cold_selfdestruct_account(
        #[case] hardforks: &[ArcHardfork],
        #[case] expected_target_is_cold: bool,
    ) {
        let db = InMemoryDB::default();
        let mut evm = create_test_evm(db, ArcHardforkFlags::with(hardforks));

        // Load native coin control account
        let spec_id = evm.ctx().cfg.spec;
        let journal = evm.ctx_mut().journal_mut();
        journal.load_account(NATIVE_COIN_CONTROL_ADDRESS).unwrap();

        // 1. Prepare ADDRESS_B as a destructed account, then commit so it enters
        // the next transaction cold.
        journal
            .load_account_mut_optional_code(ADDRESS_A, false)
            .expect("load ADDRESS_A")
            .set_balance(U256::from(100));
        journal.load_account(ADDRESS_B).expect("load ADDRESS_B");
        journal
            .create_account_checkpoint(ADDRESS_A, ADDRESS_B, U256::from(100), spec_id)
            .unwrap();
        journal
            .selfdestruct(ADDRESS_B, ADDRESS_A, false)
            .expect("selfdestruct");
        journal.commit_tx();

        // 2. Prepare frame to transfer balance from ADDRESS_A to ADDRESS_B
        let mut frame = FrameInit {
            frame_input: FrameInput::Call(Box::new(CallInputs {
                scheme: CallScheme::Call,
                target_address: ADDRESS_B,
                bytecode_address: ADDRESS_A,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::from(100)),
                input: CallInput::Bytes(Bytes::new()),
                gas_limit: 100_000,
                caller: ADDRESS_A,
                is_static: false,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            })),
            memory: SharedMemory::default(),
            depth: 0,
        };

        assert!(
            is_account_cold(&evm, ADDRESS_B),
            "selfdestructed target should be cold at the start of a new transaction"
        );

        // 3. Should revert on transferring to destructed account
        let result = evm.before_frame_init(&mut frame);
        assert!(
            matches!(result, Ok(BeforeFrameInitResult::Reverted(_))),
            "expect revert on transferring to destructed account"
        );

        assert_eq!(
            is_account_cold(&evm, ADDRESS_B),
            expected_target_is_cold,
            "unexpected target warmth after selfdestruct probe for hardforks {hardforks:?}"
        );
    }

    #[rstest]
    #[case::zero7_enabled(
        &[ArcHardfork::Zero4, ArcHardfork::Zero5, ArcHardfork::Zero6, ArcHardfork::Zero7],
        true
    )]
    #[case::zero6_enabled(
        &[ArcHardfork::Zero4, ArcHardfork::Zero5, ArcHardfork::Zero6],
        false
    )]
    fn transfer_to_cold_target_preserves_cold_status(
        #[case] hardforks: &[ArcHardfork],
        #[case] expected_target_is_cold: bool,
    ) {
        let db = create_db(&[(ADDRESS_A, 1000), (ADDRESS_B, 0)]);
        let mut evm = create_test_evm(db, ArcHardforkFlags::with(hardforks));

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        assert!(
            is_account_cold(&evm, ADDRESS_B),
            "target should start cold before frame init"
        );

        let mut frame = FrameInit {
            frame_input: FrameInput::Call(call_input(
                CallScheme::Call,
                U256::from(100),
                ADDRESS_A,
                ADDRESS_B,
            )),
            memory: SharedMemory::default(),
            depth: 0,
        };

        let result = evm.before_frame_init(&mut frame).unwrap();
        assert!(
            matches!(result, BeforeFrameInitResult::Log(_, _)),
            "normal value transfer should still produce a transfer log, got {result:?}"
        );

        assert_eq!(
            is_account_cold(&evm, ADDRESS_B),
            expected_target_is_cold,
            "unexpected target warmth after selfdestruct probe for hardforks {hardforks:?}"
        );
    }

    #[rstest]
    #[case::zero7_enabled(
        &[ArcHardfork::Zero4, ArcHardfork::Zero5, ArcHardfork::Zero6, ArcHardfork::Zero7],
        true
    )]
    #[case::zero6_enabled(
        &[ArcHardfork::Zero4, ArcHardfork::Zero5, ArcHardfork::Zero6],
        false
    )]
    fn create_to_cold_target_preserves_cold_status(
        #[case] hardforks: &[ArcHardfork],
        #[case] expected_target_is_cold: bool,
    ) {
        let db = create_db(&[(ADDRESS_A, 1000)]);
        let mut evm = create_test_evm(db, ArcHardforkFlags::with(hardforks));

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let amount = U256::from(1);
        let target_address = ADDRESS_A.create(0);

        assert!(
            is_account_cold(&evm, target_address),
            "target should start cold before frame init"
        );

        let mut frame = FrameInit {
            frame_input: FrameInput::Create(Box::new(CreateInputs::new(
                ADDRESS_A,
                CreateScheme::Create,
                amount,
                Bytes::from(vec![0x60, 0x00, 0x60, 0x00, 0xF3]), // dummy contract byte code
                100_000,
                0,
            ))),
            memory: SharedMemory::default(),
            depth: 0,
        };

        let result = evm.before_frame_init(&mut frame).unwrap();
        assert!(
            matches!(result, BeforeFrameInitResult::Log(_, _)),
            "normal value transfer should still produce a transfer log, got {result:?}"
        );
        if let BeforeFrameInitResult::Log(log, _gas) = result {
            let t = Transfer::decode_log(&log).expect("decode EIP-7708 Transfer log");
            assert_eq!(t.data.to, target_address);
            assert_eq!(t.data.amount, amount)
        }

        assert_eq!(
            is_account_cold(&evm, target_address),
            expected_target_is_cold,
            "unexpected create target warmth after selfdestruct probe for hardforks {hardforks:?}"
        );
    }

    #[test]
    fn test_chain_spec_resolves_to_expected_spec_id() {
        let cases: &[(&str, &Arc<ArcChainSpec>, SpecId)] = &[
            ("localdev", &LOCAL_DEV, SpecId::OSAKA),
            ("devnet", &DEVNET, SpecId::PRAGUE),
            ("testnet", &TESTNET, SpecId::PRAGUE),
        ];

        for (label, chain_spec, expected) in cases {
            let spec = revm_spec_by_timestamp_and_block_number(chain_spec, 0, 0);
            assert_eq!(spec, *expected, "{label} should resolve to {expected:?}");
        }
    }

    // These two tests exercise the extra_data contract that the executor's base fee
    // validation depends on, namely, applying strict validation against extra_data contents.
    //
    // Reth provides a tx_count_hint, which can distinguish between various paths (payload execution vs. building vs. an eth_call type context)
    // though simply validating against the presence of the extra_data is more explicit.
    // To do this though, we need to clear the extra_data vs. blindly copying it over from a parent
    // when building context for the next block.
    fn wrap_v1(inner: ExecutionData) -> ArcExecutionData {
        ArcExecutionData::v1(
            inner,
            ArcHeaderFieldsV1 {
                height: 0,
                fork_id: 0,
                timestamp_nanos: 0,
                proposer: Address::ZERO.into(),
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::ZERO,
            },
        )
    }

    // The engine EVM config reads only the inner stock payload, so both carriers must preserve
    // extra_data. The Arc fields on a V1 carrier never feed the EVM environment.
    #[rstest]
    #[case::legacy(ArcExecutionData::legacy)]
    #[case::v1(wrap_v1)]
    fn context_for_payload_preserves_extra_data(
        #[case] wrap: fn(ExecutionData) -> ArcExecutionData,
    ) {
        let chain_spec = LOCAL_DEV.clone();
        let evm_config =
            ArcEvmConfig::new(chain_spec.clone(), ArcEvmFactory::new(chain_spec.clone()));

        let block: Block<TransactionSigned> = Block {
            header: alloy_consensus::Header {
                extra_data: arc_execution_config::gas_fee::encode_base_fee_to_bytes(12345),
                ..Default::default()
            },
            ..Default::default()
        };
        let payload = wrap(ExecutionData::from_block_unchecked(B256::ZERO, &block));

        let ctx = evm_config
            .context_for_payload(&payload)
            .expect("context_for_payload must succeed");

        assert!(
            !ctx.inner.extra_data.is_empty(),
            "context_for_payload must preserve extra_data from the payload — \
             the executor relies on it being non-empty to trigger base fee validation"
        );
    }

    // The other two engine-EVM entry points read only the inner stock payload, never the Arc
    // fields. Feed the same inner data through a Legacy and a V1 carrier: `wrap_v1` zeroes every
    // Arc field while the inner header carries a non-zero number, timestamp, and beneficiary, so a
    // V1 delegation that read an Arc field would build a different env from the Legacy one.
    #[test]
    fn engine_evm_entry_points_ignore_the_arc_fields() {
        use reth_evm::ExecutableTxTuple;

        let chain_spec = LOCAL_DEV.clone();
        let evm_config =
            ArcEvmConfig::new(chain_spec.clone(), ArcEvmFactory::new(chain_spec.clone()));

        let block: Block<TransactionSigned> = Block {
            header: alloy_consensus::Header {
                number: 7,
                timestamp: 1_800_000_000,
                beneficiary: ADDRESS_A,
                ..Default::default()
            },
            body: BlockBody {
                transactions: vec![TransactionSigned::new_unhashed(
                    TxLegacy::default().into(),
                    Signature::test_signature(),
                )],
                ..Default::default()
            },
        };
        let inner = ExecutionData::from_block_unchecked(B256::ZERO, &block);
        let legacy = ArcExecutionData::legacy(inner.clone());
        let v1 = wrap_v1(inner);

        let env_legacy = evm_config
            .evm_env_for_payload(&legacy)
            .expect("evm_env_for_payload must succeed over the Legacy carrier");
        let env_v1 = evm_config
            .evm_env_for_payload(&v1)
            .expect("evm_env_for_payload must succeed over the V1 carrier");
        assert_eq!(
            env_legacy.block_env, env_v1.block_env,
            "the Arc fields must not change the derived EVM block env"
        );
        assert_eq!(
            env_legacy.block_env.beneficiary, ADDRESS_A,
            "the block env must read the inner header's beneficiary, not the zeroed Arc proposer"
        );

        // The iterator is a `(raw txs, converter)` tuple; count the raw side so the assertion pins
        // the transaction count without running sender recovery.
        let raw_tx_count = |data: &ArcExecutionData| {
            let (raw, _convert) = evm_config
                .tx_iterator_for_payload(data)
                .expect("tx_iterator_for_payload must succeed over either carrier")
                .into_parts();
            raw.into_iter().count()
        };
        assert_eq!(
            raw_tx_count(&legacy),
            1,
            "the iterator must yield the block's one transaction"
        );
        assert_eq!(
            raw_tx_count(&v1),
            raw_tx_count(&legacy),
            "the Arc fields must not change the iterated transactions"
        );
    }

    #[test]
    fn context_for_next_block_clears_extra_data() {
        let chain_spec = LOCAL_DEV.clone();
        let evm_config =
            ArcEvmConfig::new(chain_spec.clone(), ArcEvmFactory::new(chain_spec.clone()));

        // Use a parent with non-empty extra_data to confirm we clear it.
        let parent = SealedHeader::new(
            ArcHeader::legacy(alloy_consensus::Header {
                extra_data: arc_execution_config::gas_fee::encode_base_fee_to_bytes(12345),
                ..Default::default()
            }),
            B256::ZERO,
        );
        let attributes = NextBlockEnvAttributes {
            timestamp: 1,
            prev_randao: B256::ZERO,
            suggested_fee_recipient: Address::ZERO,
            gas_limit: 30_000_000,
            parent_beacon_block_root: None,
            withdrawals: None,
            extra_data: Default::default(),
            slot_number: None,
        };

        let ctx = evm_config
            .context_for_next_block(&parent, attributes)
            .expect("context_for_next_block must succeed");

        assert!(
            ctx.inner.extra_data.is_empty(),
            "context_for_next_block must clear extra_data so the executor's \
             base fee validation gate does not fire during block building or simulation"
        );
    }

    /// `context_for_block` is hand-built rather than delegated, and it runs on every block
    /// re-execution and state-root recompute. Pins each field it copies, and the one it drops.
    #[test]
    fn context_for_block_carries_the_block_fields() {
        let chain_spec = LOCAL_DEV.clone();
        let evm_config =
            ArcEvmConfig::new(chain_spec.clone(), ArcEvmFactory::new(chain_spec.clone()));

        let withdrawals = vec![Withdrawal {
            index: 7,
            validator_index: 8,
            address: ADDRESS_A,
            amount: 9,
        }];
        let header = alloy_consensus::Header {
            parent_hash: B256::repeat_byte(0xab),
            parent_beacon_block_root: Some(B256::repeat_byte(0xcd)),
            extra_data: arc_execution_config::gas_fee::encode_base_fee_to_bytes(12345),
            slot_number: Some(11),
            ..Default::default()
        };
        let arc_header = ArcHeader::v1(
            header.clone(),
            ArcHeaderFieldsV1 {
                height: header.number,
                fork_id: 1,
                timestamp_nanos: header.timestamp * 1_000_000_000,
                proposer: ADDRESS_A.into(),
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::repeat_byte(0xef),
            },
        );
        let block = SealedBlock::seal_slow(ArcBlock {
            header: arc_header,
            body: BlockBody {
                transactions: vec![ArcTxEnvelope::from(Signed::new_unhashed(
                    TxLegacy::default(),
                    Signature::test_signature(),
                ))],
                // Arc produces none, so this is only here to prove they are dropped.
                ommers: vec![ArcHeader::legacy(alloy_consensus::Header::default())],
                withdrawals: Some(Withdrawals::new(withdrawals.clone())),
            },
        });

        let ctx = evm_config
            .context_for_block(&block)
            .expect("context_for_block must succeed");

        assert_eq!(ctx.inner.parent_hash, header.parent_hash);
        assert_eq!(
            ctx.inner.parent_beacon_block_root,
            header.parent_beacon_block_root
        );
        assert_eq!(ctx.inner.extra_data, header.extra_data);
        assert_eq!(ctx.inner.slot_number, header.slot_number);
        assert_eq!(ctx.inner.tx_count_hint, Some(1));
        assert_eq!(
            ctx.inner.withdrawals.as_deref(),
            Some(withdrawals.as_slice())
        );
        assert!(ctx.inner.ommers.is_empty());
        assert_eq!(
            ctx.expected_next_block_validator_set_hash,
            Some(B256::repeat_byte(0xef)),
            "context_for_block must carry the header's next-block validator set hash for finish to \
             check against post-execution state"
        );
    }

    // ========================================================================
    // Subcall integration tests
    // ========================================================================

    mod build_subcall_registry {
        use super::*;
        use arc_execution_config::call_from::{MEMO_ADDRESS, MULTICALL3_FROM_ADDRESS};
        use arc_precompiles::call_from::CALL_FROM_ADDRESS;

        fn factory() -> ArcEvmFactory {
            ArcEvmFactory::new(LOCAL_DEV.clone())
        }

        #[test]
        fn registry_populated_when_zero7_active() {
            let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero7]);
            let registry = factory().build_subcall_registry(flags);

            assert!(
                registry.get(&CALL_FROM_ADDRESS).is_some(),
                "CallFrom should be registered when Zero7 is active"
            );
        }

        #[test]
        fn registry_empty_when_zero7_not_active() {
            let flags = ArcHardforkFlags::with(&[
                ArcHardfork::Zero3,
                ArcHardfork::Zero4,
                ArcHardfork::Zero5,
                ArcHardfork::Zero6,
            ]);
            let registry = factory().build_subcall_registry(flags);

            assert!(
                registry.get(&CALL_FROM_ADDRESS).is_none(),
                "CallFrom should not be registered when Zero7 is inactive"
            );
        }

        #[test]
        fn registry_empty_with_no_hardforks() {
            let flags = ArcHardforkFlags::default();
            let registry = factory().build_subcall_registry(flags);

            assert!(
                registry.get(&CALL_FROM_ADDRESS).is_none(),
                "CallFrom should not be registered with no hardforks active"
            );
        }

        #[test]
        fn allowed_callers_include_memo_and_multicall3_from() {
            let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero7]);
            let registry = factory().build_subcall_registry(flags);

            let (_precompile, allowed_callers) = registry
                .get(&CALL_FROM_ADDRESS)
                .expect("should be registered");

            assert!(
                allowed_callers.is_allowed(&MEMO_ADDRESS),
                "Memo should be an allowed caller"
            );
            assert!(
                allowed_callers.is_allowed(&MULTICALL3_FROM_ADDRESS),
                "Multicall3From should be an allowed caller"
            );
        }

        #[test]
        fn arbitrary_address_not_allowed() {
            let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero7]);
            let registry = factory().build_subcall_registry(flags);

            let (_precompile, allowed_callers) = registry
                .get(&CALL_FROM_ADDRESS)
                .expect("should be registered");

            let rando = address!("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
            assert!(
                !allowed_callers.is_allowed(&rando),
                "arbitrary address should not be an allowed caller"
            );
        }

        #[test]
        fn registry_follows_block_derived_hardfork_flags() {
            use arc_execution_config::chainspec::localdev_with_hardforks;

            let spec = localdev_with_hardforks(&[
                (ArcHardfork::Zero3, ForkCondition::Block(0)),
                (ArcHardfork::Zero4, ForkCondition::Block(0)),
                (ArcHardfork::Zero5, ForkCondition::Block(0)),
                (ArcHardfork::Zero6, ForkCondition::Block(0)),
                (ArcHardfork::Zero7, ForkCondition::Block(10)),
            ]);
            let factory = ArcEvmFactory::new(spec.clone());

            let pre = factory.build_subcall_registry(spec.get_hardfork_flags(9, 0));
            assert!(
                pre.get(&CALL_FROM_ADDRESS).is_none(),
                "block 9: Zero7 not yet active"
            );

            let post = factory.build_subcall_registry(spec.get_hardfork_flags(10, 0));
            assert!(
                post.get(&CALL_FROM_ADDRESS).is_some(),
                "block 10: Zero7 active"
            );
        }
    }

    mod subcall_tests {
        use super::*;
        use crate::subcall_test::SUBCALL_TEST_ADDRESS;
        use alloy_primitives::{address, keccak256, Bytes, U256};
        use alloy_sol_types::SolType;
        use arc_execution_config::chainspec::LOCAL_DEV;
        use revm::context_interface::result::ExecutionResult;
        use revm::database::InMemoryDB;
        use revm::state::{AccountInfo, Bytecode};
        use revm_primitives::TxKind;

        // ----- EVM bytecode helpers -----

        use revm::bytecode::opcode::*;

        /// Appends the return-returndata epilogue: copy all returndata to memory[0..] and RETURN.
        fn append_return_returndata(code: &mut Vec<u8>) {
            #[rustfmt::skip]
            code.extend_from_slice(&[
                // RETURNDATACOPY(destOffset=0, srcOffset=0, size=RETURNDATASIZE)
                RETURNDATASIZE,
                PUSH1, 0x00,      // srcOffset=0
                PUSH1, 0x00,      // destOffset=0
                RETURNDATACOPY,
                // RETURN(offset=0, size=RETURNDATASIZE)
                RETURNDATASIZE,
                PUSH1, 0x00,      // offset=0
                RETURN,
            ]);
        }

        /// Returns EVM bytecode that reads calldata[0..32], multiplies by 2, and returns it.
        fn echo_double_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                PUSH1, 0x00,      // offset 0
                CALLDATALOAD,     // stack: calldata[0..32]
                PUSH1, 0x02,      // multiplier
                MUL,              // stack: value * 2
                PUSH1, 0x00,      // memory offset
                MSTORE,           // memory[0..32] = result
                PUSH1, 0x20,      // return size = 32
                PUSH1, 0x00,      // return offset = 0
                RETURN,
            ];
            Bytes::from(code)
        }

        /// Returns EVM bytecode that always reverts with empty data.
        fn reverting_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                PUSH1, 0x00,
                PUSH1, 0x00,
                REVERT,
            ];
            Bytes::from(code)
        }

        /// Returns EVM bytecode that always reverts with the given 4-byte payload.
        fn reverting_with_payload_bytecode(payload: [u8; 4]) -> Bytes {
            let mut code = vec![PUSH4];
            code.extend_from_slice(&payload);
            #[rustfmt::skip]
            code.extend_from_slice(&[
                PUSH1, 0x00,
                MSTORE,
                PUSH1, 0x04,
                PUSH1, 0x1c,
                REVERT,
            ]);
            Bytes::from(code)
        }

        /// Returns EVM bytecode that returns msg.sender as a 32-byte word.
        fn return_caller_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                CALLER,           // stack: msg.sender
                PUSH1, 0x00,      // memory offset
                MSTORE,           // memory[0..32] = msg.sender
                PUSH1, 0x20,      // return size = 32
                PUSH1, 0x00,      // return offset = 0
                RETURN,
            ];
            Bytes::from(code)
        }

        /// Returns EVM bytecode that forwards all calldata to `target` via CALL, then
        /// returns the returndata unchanged.
        fn wrapper_call_bytecode(target: Address) -> Bytes {
            #[rustfmt::skip]
            let mut code = vec![
                // CALLDATACOPY(destOffset=0, srcOffset=0, size=CALLDATASIZE)
                CALLDATASIZE,
                PUSH1, 0x00,      // srcOffset=0
                PUSH1, 0x00,      // destOffset=0
                CALLDATACOPY,
                // CALL(gas, target, value=0, argsOff=0, argsLen=CALLDATASIZE, retOff=0, retLen=0)
                PUSH1, 0x00,      // retLen=0
                PUSH1, 0x00,      // retOffset=0
                CALLDATASIZE,     // argsLen
                PUSH1, 0x00,      // argsOffset=0
                PUSH1, 0x00,      // value=0
                PUSH20,           // target address follows
            ];
            code.extend_from_slice(target.as_slice());
            code.extend_from_slice(&[GAS, CALL, POP]);
            append_return_returndata(&mut code);
            Bytes::from(code)
        }

        /// Returns EVM bytecode that forwards all calldata to `target` via STATICCALL,
        /// then returns the returndata unchanged.
        fn static_call_wrapper_bytecode(target: Address) -> Bytes {
            #[rustfmt::skip]
            let mut code = vec![
                // CALLDATACOPY(destOffset=0, srcOffset=0, size=CALLDATASIZE)
                CALLDATASIZE,
                PUSH1, 0x00,      // srcOffset=0
                PUSH1, 0x00,      // destOffset=0
                CALLDATACOPY,
                // STATICCALL(gas, target, argsOff=0, argsLen=CALLDATASIZE, retOff=0, retLen=0)
                PUSH1, 0x00,      // retLen=0
                PUSH1, 0x00,      // retOffset=0
                CALLDATASIZE,     // argsLen
                PUSH1, 0x00,      // argsOffset=0
                PUSH20,           // target address follows
            ];
            code.extend_from_slice(target.as_slice());
            code.extend_from_slice(&[GAS, STATICCALL, POP]);
            append_return_returndata(&mut code);
            Bytes::from(code)
        }

        // ----- Encoding helpers -----

        /// ABI-encodes `(address target, bytes calldata, bytes memo)` for the subcall test
        /// precompile.
        fn encode_subcall_test_input(target: Address, calldata: &[u8]) -> Bytes {
            type Input = (
                alloy_sol_types::sol_data::Address,
                alloy_sol_types::sol_data::Bytes,
            );
            Bytes::from(Input::abi_encode(&(target, calldata.to_vec())))
        }

        /// Decodes an `Error(string)` revert reason from raw bytes.
        /// Returns the contained message string, or panics if the format doesn't match.
        fn decode_revert_reason(data: &[u8]) -> String {
            const REVERT_SELECTOR: [u8; 4] = [0x08, 0xc3, 0x79, 0xa0];
            assert!(
                data.len() >= 4 && data[..4] == REVERT_SELECTOR,
                "expected Error(string) revert selector, got {data:?}"
            );
            <alloy_sol_types::sol_data::String as SolType>::abi_decode(&data[4..])
                .expect("should decode revert reason string")
        }

        // ----- Setup helpers -----

        type NoOpTestEvm = ArcEvm<
            EthEvmContext<InMemoryDB>,
            revm::inspector::NoOpInspector,
            EthInstructions<EthInterpreter, EthEvmContext<InMemoryDB>>,
            PrecompilesMap,
        >;

        /// Creates an ArcEvm backed by an in-memory DB with accounts and deployed contracts.
        ///
        /// `accounts`: list of `(address, balance)` pairs for EOAs.
        /// `contracts`: list of `(address, bytecode)` pairs for contract accounts.
        /// Creates an ArcEvm with both SubcallTestPrecompile (unrestricted) and
        /// CallFromPrecompile (with the given allowlist) registered.
        fn setup_test_evm(
            accounts: &[(Address, U256)],
            contracts: &[(Address, Bytes)],
            call_from_allowlist: &[Address],
        ) -> NoOpTestEvm {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{SubcallTestPrecompile, SUBCALL_TEST_ADDRESS};

            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();

            for (addr, balance) in accounts {
                db.insert_account_info(
                    *addr,
                    AccountInfo {
                        balance: *balance,
                        nonce: 0,
                        code_hash: alloy_primitives::KECCAK256_EMPTY,
                        code: None,
                        account_id: None,
                    },
                );
            }

            for (addr, code) in contracts {
                db.insert_account_info(
                    *addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(code),
                        code: Some(Bytecode::new_raw(code.clone())),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            // Disable EIP-7825 tx gas limit cap so tests can use arbitrary gas limits.
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let mut instruction = EthInstructions::new_mainnet_with_spec(spec);
            insert_arc_selfdestruct_instruction(&mut instruction, hardfork_flags);

            let mut registry = SubcallRegistry::new();
            registry.register(
                SUBCALL_TEST_ADDRESS,
                Arc::new(SubcallTestPrecompile),
                AllowedCallers::Unrestricted,
            );
            let allowed_callers =
                AllowedCallers::Only(HashSet::from_iter(call_from_allowlist.iter().copied()));
            registry.register(
                CALL_FROM_ADDRESS,
                Arc::new(CallFromPrecompile),
                allowed_callers,
            );

            ArcEvm::new(
                ctx,
                revm::inspector::NoOpInspector {},
                precompiles,
                instruction,
                false,
                hardfork_flags,
                Arc::new(registry),
            )
        }

        fn insert_eip7702_account(evm: &mut NoOpTestEvm, address: Address, delegate: Address) {
            let eip7702_code = Bytecode::new_eip7702(delegate);
            evm.inner.ctx.journal_mut().db_mut().insert_account_info(
                address,
                AccountInfo {
                    balance: U256::ZERO,
                    nonce: 1,
                    code_hash: keccak256(eip7702_code.bytes_slice()),
                    code: Some(eip7702_code),
                    account_id: None,
                },
            );
        }

        // ----- Test addresses -----

        const EOA: Address = address!("e000000000000000000000000000000000000001");
        const WRAPPER: Address = address!("c000000000000000000000000000000000000001");
        const ECHO_CONTRACT: Address = address!("c000000000000000000000000000000000000002");
        const REVERT_CONTRACT: Address = address!("c000000000000000000000000000000000000003");
        const CALLER_CONTRACT: Address = address!("c000000000000000000000000000000000000004");
        const WRAPPER_INNER: Address = address!("c000000000000000000000000000000000000005");
        const SPOOFED_SENDER: Address = address!("a000000000000000000000000000000000000001");

        // ----- Integration tests -----

        /// EOA → wrapper → subcall_test_precompile → echo_double(42)
        /// Asserts: success, output contains echo_double(42) = 84.
        #[test]
        fn test_subcall_happy_path() {
            let wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            let echo_code = echo_double_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, wrapper_code), (ECHO_CONTRACT, echo_code)],
                &[],
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let subcall_input = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let data = output.data();
                    assert!(!data.is_empty(), "should have non-empty output");

                    // The test precompile ABI-encodes the child output as `bytes`.
                    // Decode the outer `bytes` wrapper to get the raw child return data.
                    let child_output =
                        <alloy_sol_types::sol_data::Bytes as SolType>::abi_decode(data)
                            .expect("should decode bytes wrapper");
                    // echo_double(42) → 84
                    let expected = U256::from(84).to_be_bytes::<32>();
                    assert_eq!(child_output.as_ref(), &expected, "result mismatch");
                }
                other => panic!("expected Success, got {other:?}"),
            };
        }

        /// EOA → wrapper → subcall_test_precompile → reverting contract
        /// The wrapper catches the revert, so the top-level tx succeeds.
        /// The wrapper's returndata is the precompile's revert output (empty).
        #[test]
        fn test_subcall_child_reverts() {
            let wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            let revert_code = reverting_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, wrapper_code), (REVERT_CONTRACT, revert_code)],
                &[],
            );

            let subcall_input = encode_subcall_test_input(REVERT_CONTRACT, &[]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                // The wrapper forwards returndata from the precompile. When the child
                // reverts, the test precompile signals failure (success=false) with
                // empty output, so the wrapper sees a REVERT with empty data.
                ExecutionResult::Success { output, .. } => {
                    assert!(
                        output.data().is_empty(),
                        "wrapper should return empty data on child revert"
                    );
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };
        }

        /// EOA → wrapper → subcall_test_precompile → return_caller contract
        /// Asserts: the child sees msg.sender as the wrapper address (not the precompile).
        #[test]
        fn test_subcall_caller_is_wrapper_not_precompile() {
            let wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            let caller_code = return_caller_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, wrapper_code), (CALLER_CONTRACT, caller_code)],
                &[],
            );

            let subcall_input = encode_subcall_test_input(CALLER_CONTRACT, &[]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    // The test precompile ABI-encodes the child output as `bytes`.
                    // The child (return_caller) returns msg.sender left-padded to 32 bytes.
                    // The subcall test precompile passes `caller = inputs.caller` to the
                    // child, so msg.sender should be the WRAPPER.
                    let child_output =
                        <alloy_sol_types::sol_data::Bytes as SolType>::abi_decode(output.data())
                            .expect("should decode bytes wrapper");
                    let returned_address = Address::from_slice(&child_output[12..32]);
                    assert_eq!(
                        returned_address, WRAPPER,
                        "child should see msg.sender = wrapper, not the precompile address"
                    );
                }
                other => panic!("expected Success, got {other:?}"),
            };
        }

        /// EOA → subcall_test_precompile directly (no wrapper)
        /// Asserts: success, output contains echo_double(21) = 42.
        #[test]
        fn test_subcall_direct_eoa_call() {
            let echo_code = echo_double_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[],
            );

            let inner_calldata = U256::from(21).to_be_bytes::<32>().to_vec();
            let subcall_input = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(SUBCALL_TEST_ADDRESS),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let child_output =
                        <alloy_sol_types::sol_data::Bytes as SolType>::abi_decode(output.data())
                            .expect("should decode bytes wrapper");
                    // echo_double(21) → 42
                    let expected = U256::from(42).to_be_bytes::<32>();
                    assert_eq!(child_output.as_ref(), &expected);
                }
                other => panic!("expected Success, got {other:?}"),
            };
        }

        /// EOA → wrapper_outer → subcall_test → wrapper_inner → subcall_test → echo_double(42)
        /// Asserts: the inner echo_double(42) = 84 result propagates through both subcall
        /// layers, verifying correct frame-stack ordering for nested subcalls.
        #[test]
        fn test_subcall_reentrant() {
            let echo_code = echo_double_bytecode();
            // wrapper_inner calls subcall_test_precompile
            let wrapper_inner_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            // wrapper_outer also calls subcall_test_precompile
            let wrapper_outer_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (WRAPPER, wrapper_outer_code),
                    (WRAPPER_INNER, wrapper_inner_code),
                    (ECHO_CONTRACT, echo_code),
                ],
                &[],
            );

            // Inner subcall: wrapper_inner → subcall_test → echo_double(42)
            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let inner_subcall_input = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);

            // Outer subcall: wrapper_outer → subcall_test → wrapper_inner(inner_subcall_input)
            let outer_subcall_input =
                encode_subcall_test_input(WRAPPER_INNER, inner_subcall_input.as_ref());

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 5_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: outer_subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    // The return chain is:
                    //   echo_double(42) → raw 84 (32 bytes)
                    //   inner subcall_test → ABI-encode as `bytes` (wrapper around raw 84)
                    //   wrapper_inner → forwards inner subcall_test output as-is
                    //   outer subcall_test → ABI-encode as `bytes` (wrapper around inner output)
                    //   wrapper_outer → forwards outer subcall_test output as-is
                    //
                    // Peel the outer `bytes` wrapper:
                    let inner_output =
                        <alloy_sol_types::sol_data::Bytes as SolType>::abi_decode(output.data())
                            .expect("should decode outer bytes wrapper");
                    // Peel the inner `bytes` wrapper:
                    let echo_result =
                        <alloy_sol_types::sol_data::Bytes as SolType>::abi_decode(&inner_output)
                            .expect("should decode inner bytes wrapper");
                    // echo_double(42) → 84
                    let expected = U256::from(84).to_be_bytes::<32>();
                    assert_eq!(
                        echo_result.as_ref(),
                        &expected,
                        "inner echo_double(42) should propagate through nested subcalls as 84"
                    );
                }
                other => panic!("expected Success, got {other:?}"),
            };
        }

        /// AllowedCallers enforcement: if the caller is not in the allowed set, the call
        /// should revert.
        #[test]
        fn test_subcall_unauthorized_caller_rejected() {
            use crate::subcall::AllowedCallers;
            use std::collections::HashSet;

            let wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            let echo_code = echo_double_bytecode();

            // Build a custom EVM where the test precompile only allows a specific address
            let authorized_caller = address!("a000000000000000000000000000000000000099");
            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();

            // Insert accounts
            db.insert_account_info(
                EOA,
                AccountInfo {
                    balance: U256::from(1_000_000u64),
                    nonce: 0,
                    code_hash: alloy_primitives::KECCAK256_EMPTY,
                    code: None,
                    account_id: None,
                },
            );
            for (addr, code) in [(WRAPPER, &wrapper_code), (ECHO_CONTRACT, &echo_code)] {
                db.insert_account_info(
                    addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(code),
                        code: Some(Bytecode::new_raw(code.clone())),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            // Disable EIP-7825 tx gas limit cap so tests can use arbitrary gas limits.
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let mut instruction = EthInstructions::new_mainnet_with_spec(spec);
            insert_arc_selfdestruct_instruction(&mut instruction, hardfork_flags);

            // Custom registry: restrict subcall_test to `authorized_caller` only
            let mut registry = SubcallRegistry::new();
            registry.register(
                SUBCALL_TEST_ADDRESS,
                Arc::new(crate::subcall_test::SubcallTestPrecompile),
                AllowedCallers::Only(HashSet::from([authorized_caller])),
            );

            let mut evm = ArcEvm::new(
                ctx,
                revm::inspector::NoOpInspector {},
                precompiles,
                instruction,
                false,
                hardfork_flags,
                Arc::new(registry),
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let subcall_input = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                // The wrapper catches the precompile's revert, so the tx succeeds.
                // The returndata is the revert output (Error(string) ABI-encoded).
                ExecutionResult::Success { output, .. } => {
                    let reason = decode_revert_reason(output.data());
                    assert_eq!(reason, "unauthorized caller");
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };
        }

        /// Subcall precompiles must reject static-context invocations.
        #[test]
        fn test_subcall_static_context_rejected() {
            let static_wrapper_code = static_call_wrapper_bytecode(SUBCALL_TEST_ADDRESS);
            let echo_code = echo_double_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, static_wrapper_code), (ECHO_CONTRACT, echo_code)],
                &[],
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let subcall_input = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                // The wrapper catches the precompile's revert, so the tx succeeds.
                // The returndata is the revert output (Error(string) ABI-encoded).
                // STATICCALL sets scheme=StaticCall, so the scheme check fires before
                // the is_static check.
                ExecutionResult::Success { output, .. } => {
                    let reason = decode_revert_reason(output.data());
                    assert_eq!(reason, "subcall precompiles only support CALL scheme");
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };
        }

        // ================================================================
        // CallFrom precompile tests
        // ================================================================

        /// ABI-encodes the raw parameters for `callFrom(address sender, address target, bytes data)`.
        /// Uses the sol!-generated type to ensure encoding matches `abi_decode`.
        fn encode_call_from_input(sender: Address, target: Address, data: &[u8]) -> Bytes {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::ICallFrom;
            let call = ICallFrom::callFromCall {
                sender,
                target,
                data: data.to_vec().into(),
            };
            // abi_encode includes the 4-byte function selector, matching standard
            // Solidity call syntax and what abi_decode expects.
            Bytes::from(call.abi_encode())
        }

        /// Decodes ABI-encoded `(bool success, bytes returnData)` from CallFrom output.
        fn decode_call_from_output(data: &[u8]) -> (bool, Vec<u8>) {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::ICallFrom;
            let ret = ICallFrom::callFromCall::abi_decode_returns(data)
                .expect("failed to ABI-decode callFrom return");
            (ret.success, ret.returnData.to_vec())
        }

        /// Returns EVM bytecode that forwards all calldata to `target` via CALL,
        /// forwarding the received CALLVALUE, then returns the returndata unchanged.
        fn wrapper_call_with_value_bytecode(target: Address) -> Bytes {
            #[rustfmt::skip]
            let mut code = vec![
                // CALLDATACOPY(destOffset=0, srcOffset=0, size=CALLDATASIZE)
                CALLDATASIZE,
                PUSH1, 0x00,      // srcOffset=0
                PUSH1, 0x00,      // destOffset=0
                CALLDATACOPY,
                // CALL(gas, target, value=CALLVALUE, argsOff=0, argsLen=CALLDATASIZE, retOff=0, retLen=0)
                PUSH1, 0x00,      // retLen=0
                PUSH1, 0x00,      // retOffset=0
                CALLDATASIZE,     // argsLen
                PUSH1, 0x00,      // argsOffset=0
                CALLVALUE,        // value
                PUSH20,           // target address follows
            ];
            code.extend_from_slice(target.as_slice());
            code.extend_from_slice(&[GAS, CALL, POP]);
            append_return_returndata(&mut code);
            Bytes::from(code)
        }

        /// Returns EVM bytecode that forwards all calldata to `target` via DELEGATECALL,
        /// then returns the returndata unchanged.
        fn delegatecall_wrapper_bytecode(target: Address) -> Bytes {
            #[rustfmt::skip]
            let mut code = vec![
                // CALLDATACOPY(destOffset=0, srcOffset=0, size=CALLDATASIZE)
                CALLDATASIZE,
                PUSH1, 0x00,      // srcOffset=0
                PUSH1, 0x00,      // destOffset=0
                CALLDATACOPY,
                // DELEGATECALL(gas, target, argsOff=0, argsLen=CALLDATASIZE, retOff=0, retLen=0)
                PUSH1, 0x00,      // retLen=0
                PUSH1, 0x00,      // retOffset=0
                CALLDATASIZE,     // argsLen
                PUSH1, 0x00,      // argsOffset=0
                PUSH20,           // target address follows
            ];
            code.extend_from_slice(target.as_slice());
            code.extend_from_slice(&[GAS, DELEGATECALL, POP]);
            append_return_returndata(&mut code);
            Bytes::from(code)
        }

        /// Contract A (allowlisted) calls CallFrom(sender=EOA, target=B, data).
        /// B returns successfully → A receives B's return data.
        #[test]
        fn test_call_from_happy_path() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            // A calls CallFrom(sender=EOA, target=B, data=abi(42))
            // The wrapper forwards its own msg.sender (EOA) as the sender parameter.
            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let (success, return_data) = decode_call_from_output(output.data());
                    assert!(success, "callFrom should report child success");
                    let expected = U256::from(84).to_be_bytes::<32>();
                    assert_eq!(
                        return_data, expected,
                        "returnData should be echo_double(42) = 84"
                    );
                }
                other => panic!("expected Success, got {other:?}"),
            }
        }

        /// Verify that the child frame's gas consumption is propagated to the parent.
        ///
        /// Compares gas_used for two transactions through the same wrapper:
        /// 1. callFrom → echo_double (trivial work, ~20 gas in child)
        /// 2. callFrom → gas_burner (infinite loop, consumes all child gas)
        ///
        /// Both targets are pre-deployed contracts (same cold-access cost pattern).
        /// If child gas is properly propagated, the gas_burner transaction must use
        /// substantially more gas. If gas were NOT propagated (the old bug), both
        /// would show nearly identical gas_used.
        #[test]
        fn test_call_from_gas_propagated() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            let gas_burner_code = gas_burner_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;
            const GAS_BURNER: Address = address!("c000000000000000000000000000000000000006");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (CONTRACT_A, contract_a_code),
                    (CONTRACT_B, contract_b_code),
                    (GAS_BURNER, gas_burner_code),
                ],
                &[CONTRACT_A],
            );

            // Transaction 1: callFrom targeting echo_double (trivial child work)
            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input_echo = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            let tx_echo = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 100_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input_echo,
                ..Default::default()
            };

            let result_echo = evm
                .transact_one(tx_echo)
                .expect("transact_one should succeed");
            let gas_used_echo = match &result_echo {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // Transaction 2: callFrom targeting gas_burner (infinite loop, consumes all gas)
            let call_from_input_burner = encode_call_from_input(EOA, GAS_BURNER, &[]);

            let tx_burner = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 100_000,
                gas_price: 0,
                nonce: 1,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input_burner,
                ..Default::default()
            };

            let result_burner = evm
                .transact_one(tx_burner)
                .expect("transact_one should succeed");
            let gas_used_burner = match &result_burner {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // The gas_burner call should use substantially more gas than echo_double.
            // With 100k gas_limit, the burner should consume nearly all of it (~90k+),
            // while echo_double uses only ~26k (base tx + wrapper + calldata + trivial child).
            assert!(
                gas_used_burner > gas_used_echo * 2,
                "callFrom to gas_burner ({gas_used_burner}) should use much more gas \
                 than callFrom to echo_double ({gas_used_echo})"
            );
        }

        /// Contract A (allowlisted) calls CallFrom(sender=EOA, target=B, data).
        /// B reverts → CallFrom propagates the revert, wrapper catches it.
        #[test]
        fn test_call_from_child_reverts() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = reverting_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = REVERT_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            let call_from_input = encode_call_from_input(EOA, CONTRACT_B, &[]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // CallFrom always returns successfully with ABI-encoded (bool, bytes).
            // The child reverted, so success=false and returnData contains the revert output.
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let (success, _return_data) = decode_call_from_output(output.data());
                    assert!(!success, "callFrom should report child failure");
                }
                other => panic!("expected Success, got {other:?}"),
            }
        }

        /// EOA directly calls CallFrom precompile. Since the default registry has an empty
        /// allowlist for CallFrom, this should revert.
        #[test]
        fn test_call_from_unauthorized_caller_rejected() {
            let echo_code = echo_double_bytecode();
            const CONTRACT_B: Address = ECHO_CONTRACT;

            // Empty allowlist — no one can call CallFrom
            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_B, echo_code)],
                &[],
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CALL_FROM_ADDRESS),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            assert!(
                matches!(result, ExecutionResult::Revert { .. }),
                "direct call from non-allowlisted address should revert"
            );
        }

        /// DELEGATECALL to CallFrom should revert — only CALL scheme is supported.
        #[test]
        fn test_call_from_delegatecall_rejected() {
            let contract_a_code = delegatecall_wrapper_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // The wrapper uses DELEGATECALL → CallFrom. The scheme check rejects it with a
            // revert. The wrapper catches the revert and returns the revert data.
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    // The output is revert data from the scheme rejection.
                    // If echo_double had actually run, output would contain value 84.
                    let echo_result = U256::from(84).to_be_bytes::<32>();
                    assert_ne!(
                        output.data().as_ref(),
                        &echo_result,
                        "DELEGATECALL should not have reached the child contract"
                    );
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            }
        }

        /// Contract A (allowlisted) calls CallFrom with value attached.
        /// The framework rejects this with a revert. Asserts no value is lost:
        /// EOA balance unchanged (minus nothing — gas_price=0), A and B at zero.
        #[test]
        fn test_call_from_value_rejected() {
            let contract_a_code = wrapper_call_with_value_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;
            let transfer_value = U256::from(1_000);
            let eoa_balance = U256::from(100_000);

            let mut evm = setup_test_evm(
                &[(EOA, eoa_balance)],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            let inner_calldata = U256::from(7).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: transfer_value,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            });

            let result_and_state = evm.replay().expect("replay should succeed");

            // The wrapper catches the inner revert via CALL, so the top-level tx succeeds.
            // But the child contract should NOT have been reached.
            match &result_and_state.result {
                ExecutionResult::Success { output, .. } => {
                    let echo_result = U256::from(14).to_be_bytes::<32>();
                    assert_ne!(
                        output.data().as_ref(),
                        &echo_result,
                        "child contract should not have been reached"
                    );
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            }

            let state = &result_and_state.state;

            // EOA sent value to CONTRACT_A via the outer CALL, but the inner callFrom
            // reverted. The wrapper's CALL to the precompile returned 0 (failure),
            // but the wrapper itself doesn't revert — it just returns the revert data.
            // The outer EOA → CONTRACT_A transfer still happened.
            let eoa_account = state.get(&EOA).expect("EOA should be in state");
            assert_eq!(
                eoa_account.info.balance,
                eoa_balance - transfer_value,
                "EOA should be debited by the outer transfer to CONTRACT_A"
            );

            // CONTRACT_A received value from EOA but the inner callFrom reverted,
            // so the value stays in CONTRACT_A.
            let a_account = state
                .get(&CONTRACT_A)
                .expect("contract A should be in state");
            assert_eq!(
                a_account.info.balance, transfer_value,
                "contract A should hold the value (inner call reverted)"
            );

            // CONTRACT_B should not have received anything.
            let b_balance = state
                .get(&CONTRACT_B)
                .map(|a| a.info.balance)
                .unwrap_or(U256::ZERO);
            assert_eq!(b_balance, U256::ZERO, "contract B should have zero balance");
        }

        /// STATICCALL → INNER → CALL CallFrom propagates `is_static=true` to the inner
        /// CALL frame (scheme stays `Call`). The subcall framework must reject it and
        /// consume all caller gas, matching upstream `CallNotAllowedInsideStatic` halt
        /// semantics and the standard precompile `check_staticcall` helper.
        #[test]
        fn test_call_from_is_static_propagated_consumes_all_gas() {
            let outer_code = static_call_wrapper_bytecode(WRAPPER_INNER);
            let inner_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let echo_code = echo_double_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(10_000_000))],
                &[
                    (WRAPPER, outer_code),
                    (WRAPPER_INNER, inner_code),
                    (ECHO_CONTRACT, echo_code),
                ],
                &[WRAPPER_INNER],
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, ECHO_CONTRACT, &inner_calldata);

            let gas_limit: u64 = 1_000_000;
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            let (output, gas_used) = match &result {
                ExecutionResult::Success { output, gas, .. } => (output, gas.total_gas_spent()),
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };

            assert_eq!(
                decode_revert_reason(output.data()),
                "subcall precompiles cannot be invoked in static context",
            );

            // The inner CALL forwards (almost) all remaining gas to CallFrom; the static
            // rejection consumes all of it. EIP-150 retains 1/64 of the caller's gas at
            // each CALL/STATICCALL boundary; with two nested boundaries the unavoidable
            // upper bound on retained gas is 1/64 + (1/64)·(63/64) ≈ 3.1%, so gas_used
            // must exceed ~96.9% of the limit. The 95% threshold leaves a thin buffer
            // for wrapper bookkeeping; tightening it on a future cost change is desirable
            // — a regression to the old flat-100-gas behavior would drop gas_used by an
            // order of magnitude (to ~5% of the limit).
            assert!(
                gas_used > gas_limit * 95 / 100,
                "expected gas_used > 95% of limit (all gas consumed by static rejection); \
                 got gas_used={gas_used} of gas_limit={gas_limit}",
            );
        }

        /// Nested callFrom targeting the CallFrom precompile address itself. The child frame
        /// calls CALL_FROM_ADDRESS via `init_with_context` (not our `frame_init`), so the
        /// subcall interception never fires. Since CALL_FROM_ADDRESS has no deployed code,
        /// revm returns an immediate empty success. This verifies the framework handles
        /// the code-less-address case correctly — the child "succeeds" with empty output,
        /// and echo_double is never invoked.
        #[test]
        fn test_call_from_target_codeless_precompile_address() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            let inner_calldata = U256::from(7).to_be_bytes::<32>().to_vec();
            let inner_call_from = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            // Outer callFrom targets CALL_FROM_ADDRESS. The child frame calls it via
            // init_with_context, which sees no code and returns immediate Stop.
            let outer_call_from = encode_call_from_input(EOA, CALL_FROM_ADDRESS, &inner_call_from);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: outer_call_from,
                ..Default::default()
            };

            // CALL_FROM_ADDRESS has no deployed code → init_with_context returns
            // immediate Stop. The outer callFrom returns (true, <empty>).
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let (success, return_data) = decode_call_from_output(output.data());
                    assert!(
                        success,
                        "outer callFrom should report child success (code-less address)"
                    );
                    assert!(
                        return_data.is_empty(),
                        "return data should be empty (CALL_FROM_ADDRESS has no deployed code)"
                    );
                }
                other => panic!("expected Success, got {other:?}"),
            }
        }

        /// CallFrom targets another subcall precompile address that has genesis stub
        /// bytecode (`0x01` = ADD opcode). The child frame bypasses the subcall registry
        /// (dispatched via `EthFrame::init_with_context`), executes the stub ADD opcode
        /// which stack-underflows, and reverts. The outer callFrom reports child failure.
        ///
        /// This mirrors production behavior where precompile addresses have `0x01` stub
        /// code in genesis. A subcall precompile's `init_subcall` child target must be a
        /// regular contract or standard precompile — targeting another subcall precompile
        /// address silently reverts via the stub bytecode instead of going through the
        /// subcall registry.
        #[test]
        fn test_call_from_target_subcall_precompile_with_stub_bytecode() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            const CONTRACT_A: Address = WRAPPER;

            // Deploy stub bytecode (0x01 = ADD) at the subcall test precompile address,
            // simulating the genesis allocation for custom precompile addresses.
            let stub_bytecode = Bytes::from(vec![0x01]);

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (CONTRACT_A, contract_a_code),
                    (SUBCALL_TEST_ADDRESS, stub_bytecode),
                ],
                &[CONTRACT_A],
            );

            // callFrom(sender=EOA, target=SUBCALL_TEST_ADDRESS, data=<arbitrary>)
            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input =
                encode_call_from_input(EOA, SUBCALL_TEST_ADDRESS, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // The child frame targets SUBCALL_TEST_ADDRESS, but it is dispatched via
            // init_with_context (not the subcall registry). It finds the 0x01 stub code,
            // executes ADD with an empty stack, stack-underflows, and reverts.
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let (success, _return_data) = decode_call_from_output(output.data());
                    assert!(
                        !success,
                        "child targeting subcall precompile stub bytecode should revert"
                    );
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            }
        }

        /// Returns EVM bytecode that increments a counter in storage slot 0, then
        /// forwards all calldata to `target` via CALL (value=0). On return, copies
        /// returndata to memory and returns it.
        fn counting_wrapper_bytecode(target: Address) -> Bytes {
            #[rustfmt::skip]
            let mut code = vec![
                // counter = SLOAD(0) + 1; SSTORE(0, counter)
                PUSH1, 0x00,      // slot 0
                SLOAD,            // load current counter
                PUSH1, 0x01,
                ADD,              // counter + 1
                PUSH1, 0x00,      // slot 0
                SSTORE,           // store updated counter

                // CALLDATACOPY(destOffset=0, srcOffset=0, size=CALLDATASIZE)
                CALLDATASIZE,
                PUSH1, 0x00,      // srcOffset=0
                PUSH1, 0x00,      // destOffset=0
                CALLDATACOPY,

                // CALL(gas, target, value=0, argsOff=0, argsLen=CALLDATASIZE, retOff=0, retLen=0)
                PUSH1, 0x00,      // retLen=0
                PUSH1, 0x00,      // retOffset=0
                CALLDATASIZE,     // argsLen
                PUSH1, 0x00,      // argsOffset=0
                PUSH1, 0x00,      // value=0
                PUSH20,           // target address follows
            ];
            code.extend_from_slice(target.as_slice());
            code.extend_from_slice(&[GAS, CALL, POP]);
            append_return_returndata(&mut code);
            Bytes::from(code)
        }

        /// Indirect recursion: CONTRACT_A → callFrom → CONTRACT_A → callFrom → ... until the
        /// EVM call stack depth limit (1024) is hit. CONTRACT_A increments a storage counter
        /// on each invocation so we can observe the actual recursion depth.
        #[test]
        fn test_call_from_recursive_depth_limit() {
            let contract_a_code = counting_wrapper_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            // Build a deeply nested payload: 1000 layers of callFrom(EOA, CONTRACT_A, <next>)
            // wrapping a base case of callFrom(EOA, CONTRACT_B, abi(7)). Each layer causes
            // CONTRACT_A to be invoked and increment its counter. The depth limit (1024)
            // should cut off recursion before we exhaust all 1000 layers.
            let base_calldata = U256::from(7).to_be_bytes::<32>().to_vec();
            let mut payload = encode_call_from_input(EOA, CONTRACT_B, &base_calldata);
            for _ in 0..1000 {
                payload = encode_call_from_input(EOA, CONTRACT_A, &payload);
            }

            // With EIP-150 63/64ths gas forwarding, gas shrinks geometrically at each level.
            // Use u64::MAX so that gas is never the limiting factor — the 1024 depth limit
            // should be what stops recursion.
            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: u64::MAX,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: payload,
                ..Default::default()
            });

            let result_and_state = evm.replay().expect("replay should succeed");

            // The recursion eventually hits CallTooDeep. Each level's wrapper catches
            // the revert from the level below, so the top-level tx succeeds.
            assert!(
                matches!(result_and_state.result, ExecutionResult::Success { .. }),
                "recursive callFrom should succeed (wrapper catches depth-limit revert)"
            );

            // Read the counter from CONTRACT_A's storage slot 0 to observe recursion depth.
            // Each cycle: CONTRACT_A at depth D does CALL → intercepted at D+1 → child
            // CONTRACT_A created at D+2. So each invocation consumes 2 depth levels.
            let state = &result_and_state.state;
            let a_account = state
                .get(&CONTRACT_A)
                .expect("contract A should be in state");
            let counter = a_account
                .storage
                .get(&U256::ZERO)
                .map(|slot| slot.present_value)
                .unwrap_or(U256::ZERO);

            // Each recursion cycle uses 2 depth levels (one for the intercepted callFrom frame,
            // one for the child CONTRACT_A frame). With a limit of 1024 and initial depth 0,
            // CONTRACT_A runs at depths 0, 2, 4, ..., 1024 — that's 513 invocations.
            assert_eq!(
                counter,
                U256::from(513),
                "expected 513 invocations (depths 0, 2, 4, ..., 1024)"
            );
        }

        /// Returns EVM bytecode that consumes all gas via an infinite loop.
        fn gas_burner_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                // JUMPDEST at offset 0; JUMP back to 0
                JUMPDEST,         // offset 0
                PUSH1, 0x00,      // jump target = 0
                JUMP,
            ];
            Bytes::from(code)
        }

        /// Returns EVM bytecode that makes two CALLs to `target` with different payloads,
        /// discards the first result, and returns the second call's returndata.
        ///
        /// Calldata layout: `[len1: 32 bytes][payload1: len1 bytes][payload2: rest]`
        fn double_call_wrapper_bytecode(target: Address) -> Bytes {
            #[rustfmt::skip]
            let mut code = vec![
                // len1 = calldata[0..32]
                PUSH1, 0x00,
                CALLDATALOAD,     // [len1]

                // Copy payload1 to mem[0x00..]
                DUP1,             // [len1, len1]
                PUSH1, 0x20,      // [0x20, len1, len1]
                PUSH1, 0x00,      // [0x00, 0x20, len1, len1]
                CALLDATACOPY,     // mem[0x00..len1] = calldata[0x20..0x20+len1]; stack: [len1]

                // CALL 1(gas, target, 0, 0, len1, 0, 0) — result discarded
                PUSH1, 0x00,      // retLen
                PUSH1, 0x00,      // retOff
                DUP3,             // argsLen = len1
                PUSH1, 0x00,      // argsOff
                PUSH1, 0x00,      // value
                PUSH20,
            ];
            code.extend_from_slice(target.as_slice());
            #[rustfmt::skip]
            code.extend_from_slice(&[
                GAS,
                CALL,             // [success, len1]
                POP,              // [len1]

                // src2 = 0x20 + len1; len2 = CALLDATASIZE - src2
                PUSH1, 0x20,
                ADD,              // [src2]
                CALLDATASIZE,     // [CDS, src2]
                DUP2,             // [src2, CDS, src2]
                SWAP1,            // [CDS, src2, src2]
                SUB,              // [len2, src2]

                // Copy payload2 to mem[0x00..]
                DUP1,             // [len2, len2, src2]
                DUP3,             // [src2, len2, len2, src2]
                PUSH1, 0x00,      // [0x00, src2, len2, len2, src2]
                CALLDATACOPY,     // mem[0x00..len2] = calldata[src2..]; stack: [len2, src2]
                SWAP1,            // [src2, len2]
                POP,              // [len2]

                // CALL 2(gas, target, 0, 0, len2, 0, 0)
                PUSH1, 0x00,      // retLen
                PUSH1, 0x00,      // retOff
                DUP3,             // argsLen = len2
                PUSH1, 0x00,      // argsOff
                PUSH1, 0x00,      // value
                PUSH20,
            ]);
            code.extend_from_slice(target.as_slice());
            code.extend_from_slice(&[GAS, CALL, POP, POP]); // discard success and len2
            append_return_returndata(&mut code);
            Bytes::from(code)
        }

        /// callFrom targeting an EOA (no bytecode). init_with_context returns an immediate
        /// success (Stop) for empty code. Verifies the subcall framework handles
        /// immediate success results correctly (continuation consumed, no stale state).
        #[test]
        fn test_call_from_target_eoa() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            const CONTRACT_A: Address = WRAPPER;
            const TARGET_EOA: Address = address!("e000000000000000000000000000000000000002");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000)), (TARGET_EOA, U256::ZERO)],
                &[(CONTRACT_A, contract_a_code)],
                &[CONTRACT_A],
            );

            let call_from_input = encode_call_from_input(EOA, TARGET_EOA, &[0xab; 4]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // The child frame targets an EOA (no code) — init_with_context returns
            // immediate success with empty output.
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            assert!(
                matches!(result, ExecutionResult::Success { .. }),
                "callFrom targeting an EOA should succeed, got {result:?}"
            );
        }

        /// callFrom targeting the ecrecover precompile (address 0x01). The child frame
        /// is handled as a standard precompile by revm's init_with_context, returning
        /// an immediate result. Verifies interop between subcall and standard precompiles.
        #[test]
        fn test_call_from_target_standard_precompile() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            const CONTRACT_A: Address = WRAPPER;
            const ECRECOVER: Address = address!("0000000000000000000000000000000000000001");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code)],
                &[CONTRACT_A],
            );

            // Provide invalid ecrecover input — the precompile will return empty/error,
            // but the call itself should not panic or leave stale state.
            let call_from_input = encode_call_from_input(EOA, ECRECOVER, &[0x00; 128]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // The wrapper catches any inner failure. The key property: no panics,
            // no stale continuations, transaction completes cleanly.
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            assert!(
                matches!(result, ExecutionResult::Success { .. }),
                "callFrom targeting ecrecover should complete cleanly, got {result:?}"
            );
        }

        /// callFrom child runs out of gas (OOG). The child is an infinite loop that
        /// consumes all forwarded gas. complete_subcall should see the halt and propagate
        /// failure to the wrapper.
        #[test]
        fn test_call_from_child_oog() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let gas_burner_code = gas_burner_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const GAS_BURNER: Address = address!("c000000000000000000000000000000000000006");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (GAS_BURNER, gas_burner_code)],
                &[CONTRACT_A],
            );

            let call_from_input = encode_call_from_input(EOA, GAS_BURNER, &[]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // The child burns all gas and halts with OOG. The child's own checkpoint is
            // reverted by process_next_action. The wrapper catches the failure via CALL
            // return value (0), so the top-level tx succeeds.
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            assert!(
                matches!(result, ExecutionResult::Success { .. }),
                "wrapper should catch OOG child failure, got {result:?}"
            );
        }

        /// Child OOG should burn the full subcall gas allocation (including the retained
        /// 1/64th), matching EVM CALL semantics.
        ///
        /// Compares a callFrom-to-gas-burner (child OOGs) against a direct
        /// wrapper-to-gas-burner CALL (standard EVM OOG). Both wrappers are structurally
        /// identical (same opcodes, same calldata size), so the wrapper-level gas overhead
        /// is the same. Any difference in gas_used is due to the subcall precompile's
        /// extra layer (init overhead + second 63/64ths split).
        ///
        /// The key assertion: the callFrom OOG path must consume *at least* as much gas
        /// as the direct CALL OOG path. If the subcall leaked the 1/64th back, the
        /// callFrom path would consume *less* gas than the direct CALL (because the
        /// leaked 1/64th would be returned to the wrapper).
        #[test]
        fn test_call_from_child_oog_burns_full_allocation() {
            // Wrapper A: calls CallFrom precompile → CallFrom calls gas burner (child OOGs)
            let wrapper_via_callfrom = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            // Wrapper B: calls gas burner directly (standard EVM CALL, child OOGs)
            let wrapper_direct = wrapper_call_bytecode(GAS_BURNER);
            let gas_burner_code = gas_burner_bytecode();
            const WRAPPER_VIA_CALLFROM: Address = WRAPPER;
            const WRAPPER_DIRECT: Address = address!("c000000000000000000000000000000000000009");
            const GAS_BURNER: Address = address!("c000000000000000000000000000000000000006");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (WRAPPER_VIA_CALLFROM, wrapper_via_callfrom),
                    (WRAPPER_DIRECT, wrapper_direct),
                    (GAS_BURNER, gas_burner_code),
                ],
                &[WRAPPER_VIA_CALLFROM],
            );

            let gas_limit: u64 = 500_000;

            // Tx 1: callFrom → gas burner (child OOGs inside subcall framework)
            let call_from_input = encode_call_from_input(EOA, GAS_BURNER, &[]);
            let tx_callfrom = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER_VIA_CALLFROM),
                value: U256::ZERO,
                gas_limit,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };
            let result_callfrom = evm.transact_one(tx_callfrom).expect("callfrom tx");
            let gas_used_callfrom = match &result_callfrom {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success (wrapper catches OOG), got {other:?}"),
            };

            // Tx 2: direct CALL → gas burner (standard EVM OOG, no subcall layer)
            let tx_direct = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER_DIRECT),
                value: U256::ZERO,
                gas_limit,
                gas_price: 0,
                nonce: 1,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: Bytes::new(),
                ..Default::default()
            };
            let result_direct = evm.transact_one(tx_direct).expect("direct tx");
            let gas_used_direct = match &result_direct {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // Both wrappers forward the same amount of gas G to their CALL target.
            // In the direct path, the child receives G and OOGs — the wrapper's CALL
            // reports G spent. In the callFrom path, the subcall precompile deducts
            // init overhead, then forwards (G - overhead) * 63/64 to the child. The
            // child OOGs and burns that. With correct gas accounting the subcall reports
            // the full G as spent (overhead + child + retained 1/64th), matching the
            // direct path.
            //
            // If the subcall leaked the retained 1/64th back to the wrapper,
            // gas_used_callfrom would be less than gas_used_direct — that's the bug
            // this test catches.
            assert!(
                gas_used_callfrom >= gas_used_direct,
                "callFrom OOG ({gas_used_callfrom}) should consume at least as much gas \
                 as direct CALL OOG ({gas_used_direct})"
            );
        }

        /// Two sequential callFrom calls from the same wrapper in one transaction, each
        /// with different parameters. Verifies that continuations keyed by depth don't
        /// collide — each call stores and consumes its own continuation independently.
        /// The wrapper discards the first result and returns the second call's returndata.
        #[test]
        fn test_call_from_sequential_calls() {
            let contract_a_code = double_call_wrapper_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            // Call 1: echo_double(7) = 14 (result discarded by wrapper)
            let payload1 =
                encode_call_from_input(EOA, CONTRACT_B, &U256::from(7).to_be_bytes::<32>());
            // Call 2: echo_double(42) = 84 (result returned by wrapper)
            let payload2 =
                encode_call_from_input(EOA, CONTRACT_B, &U256::from(42).to_be_bytes::<32>());

            // Calldata layout: [len1: 32 bytes][payload1][payload2]
            let len1 = U256::from(payload1.len());
            let mut calldata = len1.to_be_bytes::<32>().to_vec();
            calldata.extend_from_slice(&payload1);
            calldata.extend_from_slice(&payload2);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: Bytes::from(calldata),
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    // Wrapper returns the second call's returndata (ABI-encoded callFrom output)
                    let (success, return_data) = decode_call_from_output(output.data());
                    assert!(success, "second callFrom should report child success");

                    let value = U256::from_be_slice(&return_data);
                    assert_eq!(value, U256::from(84), "echo_double(42) should return 84");
                }
                other => panic!("expected Success, got {other:?}"),
            }
        }

        /// STATICCALL to CallFrom should revert — static context is not supported.
        #[test]
        fn test_call_from_staticcall_rejected() {
            let contract_a_code = static_call_wrapper_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // The wrapper uses STATICCALL → CallFrom. The scheme check rejects it with a
            // revert. The wrapper catches the revert and returns the revert data.
            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    // The output is revert data from the scheme rejection.
                    // If echo_double had actually run, output would contain value 84.
                    // Instead, the data should NOT contain the echo result, confirming
                    // the subcall never reached the child contract.
                    let echo_result = U256::from(84).to_be_bytes::<32>();
                    assert_ne!(
                        output.data().as_ref(),
                        &echo_result,
                        "STATICCALL should not have reached the child contract"
                    );
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            }
        }

        // ----- Tracing / Inspector tests -----

        /// Creates an ArcEvm identical to `setup_test_evm` but with a generic inspector
        /// and the `inspect` flag set to `true` so `inspect_one_tx` uses the inspector path.
        fn setup_test_evm_with_inspector<
            INSP: revm::inspector::Inspector<EthEvmContext<InMemoryDB>, EthInterpreter>,
        >(
            accounts: &[(Address, U256)],
            contracts: &[(Address, Bytes)],
            call_from_allowlist: &[Address],
            inspector: INSP,
        ) -> ArcEvm<
            EthEvmContext<InMemoryDB>,
            INSP,
            EthInstructions<EthInterpreter, EthEvmContext<InMemoryDB>>,
            PrecompilesMap,
        > {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{SubcallTestPrecompile, SUBCALL_TEST_ADDRESS};

            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();

            for (addr, balance) in accounts {
                db.insert_account_info(
                    *addr,
                    AccountInfo {
                        balance: *balance,
                        nonce: 0,
                        code_hash: alloy_primitives::KECCAK256_EMPTY,
                        code: None,
                        account_id: None,
                    },
                );
            }

            for (addr, code) in contracts {
                db.insert_account_info(
                    *addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(code),
                        code: Some(Bytecode::new_raw(code.clone())),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let mut instruction = EthInstructions::new_mainnet_with_spec(spec);
            insert_arc_selfdestruct_instruction(&mut instruction, hardfork_flags);

            let mut registry = SubcallRegistry::new();
            registry.register(
                SUBCALL_TEST_ADDRESS,
                Arc::new(SubcallTestPrecompile),
                AllowedCallers::Unrestricted,
            );
            let allowed_callers =
                AllowedCallers::Only(HashSet::from_iter(call_from_allowlist.iter().copied()));
            registry.register(
                CALL_FROM_ADDRESS,
                Arc::new(CallFromPrecompile),
                allowed_callers,
            );

            ArcEvm::new(
                ctx,
                inspector,
                precompiles,
                instruction,
                true, // enable inspect path
                hardfork_flags,
                Arc::new(registry),
            )
        }

        /// Verifies that `debug_traceTransaction` with `callTracer` produces a transparent
        /// trace for subcall precompiles: the CallFrom precompile is invisible, and the trace
        /// shows the logical child call (spoofed_sender → target) with inner frames nested.
        ///
        /// Call chain: EOA → wrapper → CallFrom → forwarder → echo_double(42)
        ///
        /// Expected trace (precompile is transparent):
        ///   CALL: EOA → wrapper
        ///     └─ CALL: EOA → forwarder          (the spoofed child call)
        ///          └─ CALL: forwarder → echo     (forwarder calls echo_double)
        ///
        /// Also serves as a regression test for the original "Disconnected trace" panic
        /// (checkpoint depth gap).
        #[test]
        fn test_call_from_nested_call_with_tracing_inspector() {
            use alloy_rpc_types_trace::geth::call::CallConfig;
            use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};

            // forwarder: a contract that forwards calldata to echo_double via CALL
            let forwarder_code = wrapper_call_bytecode(ECHO_CONTRACT);
            let echo_code = echo_double_bytecode();
            let wrapper_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            const CONTRACT_WRAPPER: Address = WRAPPER;
            const CONTRACT_FORWARDER: Address =
                address!("c000000000000000000000000000000000000003");
            const CONTRACT_ECHO: Address = ECHO_CONTRACT;

            let call_config = CallConfig {
                with_log: Some(true),
                only_top_call: Some(false),
            };
            let inspector =
                TracingInspector::new(TracingInspectorConfig::from_geth_call_config(&call_config));

            let mut evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (CONTRACT_WRAPPER, wrapper_code),
                    (CONTRACT_FORWARDER, forwarder_code),
                    (CONTRACT_ECHO, echo_code),
                ],
                &[CONTRACT_WRAPPER], // wrapper is allowed to call CallFrom
                inspector,
            );

            // Inner calldata: the forwarder will forward this to echo_double
            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            // CallFrom(sender=EOA, target=forwarder, data=inner_calldata)
            let call_from_input = encode_call_from_input(EOA, CONTRACT_FORWARDER, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            // Must use inspect_one_tx (not transact_one) because transact_one uses
            // run_exec_loop which never calls inspector.call/call_end. The inspect
            // path (inspect_run_exec_loop → inspect_frame_init → frame_start) is
            // what triggers the TracingInspector's depth tracking.
            let result = evm
                .inspect_one_tx(tx)
                .expect("inspect_one_tx should succeed");
            let gas_used = match &result {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // Convert trace to geth call format and verify structure
            let frame = evm
                .inner
                .inspector
                .with_transaction_gas_limit(1_000_000)
                .into_geth_builder()
                .geth_call_traces(call_config, gas_used);

            // Top-level frame: EOA → wrapper
            assert_eq!(frame.from, EOA, "top frame: from should be EOA");
            assert_eq!(
                frame.to,
                Some(CONTRACT_WRAPPER),
                "top frame: to should be wrapper"
            );

            // The wrapper's only call should be the transparent child call
            // (spoofed_sender → forwarder), not the precompile call.
            assert_eq!(
                frame.calls.len(),
                1,
                "wrapper should have exactly 1 child call (the transparent subcall)"
            );
            let child = &frame.calls[0];
            assert_eq!(
                child.from, EOA,
                "child frame: from should be the spoofed sender (EOA)"
            );
            assert_eq!(
                child.to,
                Some(CONTRACT_FORWARDER),
                "child frame: to should be the forwarder"
            );

            // The forwarder calls echo_double — this should appear as a nested call.
            assert_eq!(
                child.calls.len(),
                1,
                "forwarder should have exactly 1 nested call (to echo_double)"
            );
            let grandchild = &child.calls[0];
            assert_eq!(
                grandchild.from, CONTRACT_FORWARDER,
                "grandchild frame: from should be forwarder"
            );
            assert_eq!(
                grandchild.to,
                Some(CONTRACT_ECHO),
                "grandchild frame: to should be echo contract"
            );
        }

        /// When CallFrom receives malformed calldata, `trace_child_call` returns `None`.
        /// The trace should fall back to showing the precompile address, not the logical
        /// child call. The execution itself reverts (ABI decode failure in `init_subcall`).
        #[test]
        fn test_call_from_malformed_calldata_trace_shows_precompile() {
            use alloy_rpc_types_trace::geth::call::CallConfig;
            use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};

            let wrapper_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);

            let call_config = CallConfig {
                with_log: Some(true),
                only_top_call: Some(false),
            };
            let inspector =
                TracingInspector::new(TracingInspectorConfig::from_geth_call_config(&call_config));

            let mut evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, wrapper_code)],
                &[WRAPPER],
                inspector,
            );

            // Send garbage calldata — not a valid callFrom ABI encoding.
            let garbage_data = Bytes::from(vec![0xde, 0xad, 0xbe, 0xef]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: garbage_data,
                ..Default::default()
            };

            let result = evm
                .inspect_one_tx(tx)
                .expect("inspect_one_tx should succeed");
            let gas_used = match &result {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            let frame = evm
                .inner
                .inspector
                .into_geth_builder()
                .geth_call_traces(call_config, gas_used);

            // Top-level: EOA → wrapper
            assert_eq!(frame.from, EOA);
            assert_eq!(frame.to, Some(WRAPPER));

            // The child call should show the precompile address (fallback behavior),
            // since trace_child_call returned None for the malformed input.
            assert_eq!(
                frame.calls.len(),
                1,
                "wrapper should have exactly 1 child call"
            );
            let child = &frame.calls[0];
            assert_eq!(
                child.from, WRAPPER,
                "malformed calldata: trace should show precompile address (fallback)"
            );
            assert_eq!(
                child.to,
                Some(CALL_FROM_ADDRESS),
                "malformed calldata: trace should show precompile address (fallback)"
            );
        }

        /// When CallFrom targets an EOA (no bytecode), the child call completes
        /// immediately without spawning an interpreter frame. This exercises the
        /// `ItemOrResult::Result` branch in `inspect_frame_init_impl`.
        #[test]
        fn test_call_from_eoa_target_trace() {
            use alloy_rpc_types_trace::geth::call::CallConfig;
            use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};

            let wrapper_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            const TARGET_EOA: Address = address!("e000000000000000000000000000000000000099");

            let call_config = CallConfig {
                with_log: Some(true),
                only_top_call: Some(false),
            };
            let inspector =
                TracingInspector::new(TracingInspectorConfig::from_geth_call_config(&call_config));

            let mut evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000)), (TARGET_EOA, U256::ZERO)],
                &[(WRAPPER, wrapper_code)],
                &[WRAPPER],
                inspector,
            );

            let inner_calldata = vec![];
            let call_from_input = encode_call_from_input(EOA, TARGET_EOA, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            let result = evm
                .inspect_one_tx(tx)
                .expect("inspect_one_tx should succeed");
            let gas_used = match &result {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            let frame = evm
                .inner
                .inspector
                .into_geth_builder()
                .geth_call_traces(call_config, gas_used);

            // Top-level: EOA → wrapper
            assert_eq!(frame.from, EOA);
            assert_eq!(frame.to, Some(WRAPPER));

            // The child call should show the logical call (EOA → TARGET_EOA),
            // transparently — even though the EOA has no code and completes immediately.
            assert_eq!(
                frame.calls.len(),
                1,
                "wrapper should have exactly 1 child call"
            );
            let child = &frame.calls[0];
            assert_eq!(
                child.from, EOA,
                "child frame: from should be the spoofed sender"
            );
            assert_eq!(
                child.to,
                Some(TARGET_EOA),
                "child frame: to should be the EOA target"
            );
            // EOA target has no code, so no nested calls.
            assert_eq!(
                child.calls.len(),
                0,
                "EOA target should have no nested calls"
            );
        }

        /// Returns bytecode that emits an empty LOG0, expands memory to `size` bytes, burns
        /// gas down to a small floor, then returns `size` bytes. Expanding memory before the
        /// burn keeps the final RETURN cheap, so the child succeeds with little gas left.
        fn log_drain_gas_then_return_bytecode(size: u16) -> Bytes {
            let [size_hi, size_lo] = size.to_be_bytes();
            let [word_hi, word_lo] = size
                .checked_sub(32)
                .expect("size must cover at least one word")
                .to_be_bytes();
            #[rustfmt::skip]
            let code = vec![
                PUSH1, 0x00,
                PUSH1, 0x00,
                LOG0,              // LOG0(0, 0)
                PUSH1, 0x00,
                PUSH2, word_hi, word_lo,
                MSTORE,            // memory[size-32..size] = 0
                JUMPDEST,          // offset 11
                GAS,
                PUSH2, 0x00, 0x40, // stop once gasleft <= 64
                LT,                // 64 < gasleft
                PUSH1, 0x0b,
                JUMPI,
                PUSH2, size_hi, size_lo,
                PUSH1, 0x00,
                RETURN,            // RETURN(0, size)
            ];
            Bytes::from(code)
        }

        /// Returns bytecode that returns `len` zero bytes.
        fn return_zeros_bytecode(len: usize) -> Bytes {
            let [len_hi, len_lo] = u16::try_from(len)
                .expect("len must fit in PUSH2")
                .to_be_bytes();
            Bytes::from(vec![PUSH2, len_hi, len_lo, PUSH1, 0x00, RETURN])
        }

        /// The trace must report the subcall's final outcome, not only the child's.
        ///
        /// The child succeeds and CallFrom then ABI-encodes its output from the gas it
        /// retained. A large output cannot be paid for: the subcall fails with OOG and the
        /// child's state and log are reverted, so the transparent child node must be marked
        /// failed and its log dropped. A small output keeps the child's own success, raw
        /// output, and log. Either way the node reports the subcall's gas as the wrapper sees it.
        #[rstest]
        #[case::completion_fits(32, None)]
        #[case::completion_oog(32_768, Some("out of gas"))]
        fn test_call_from_trace_reports_final_subcall_result(
            #[case] return_size: u16,
            #[case] expected_error: Option<&str>,
        ) {
            use alloy_rpc_types_trace::geth::call::CallConfig;
            use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};

            const TARGET: Address = address!("c000000000000000000000000000000000000031");
            const REFERENCE: Address = address!("c000000000000000000000000000000000000032");
            const TX_GAS_LIMIT: u64 = 100_000;

            let call_config = CallConfig {
                with_log: Some(true),
                only_top_call: Some(false),
            };
            let accounts = [(EOA, U256::from(1_000_000))];
            let contracts = [
                (WRAPPER, wrapper_call_bytecode(CALL_FROM_ADDRESS)),
                (TARGET, log_drain_gas_then_return_bytecode(return_size)),
            ];
            // Both callees are warm, so the wrapper pays the same for calling either.
            let access_list: alloy_eips::eip2930::AccessList = [CALL_FROM_ADDRESS, REFERENCE]
                .map(|address| alloy_eips::eip2930::AccessListItem {
                    address,
                    storage_keys: vec![],
                })
                .to_vec()
                .into();
            let tx = TxEnv {
                tx_type: 1, // EIP-2930
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                gas_limit: TX_GAS_LIMIT,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: encode_call_from_input(EOA, TARGET, &[]),
                access_list,
                ..Default::default()
            };

            let untraced = setup_test_evm(&accounts, &contracts, &[WRAPPER])
                .transact_one(tx.clone())
                .expect("transact_one should succeed");

            let inspector =
                TracingInspector::new(TracingInspectorConfig::from_geth_call_config(&call_config));
            let mut evm =
                setup_test_evm_with_inspector(&accounts, &contracts, &[WRAPPER], inspector);
            let result = evm
                .inspect_one_tx(tx.clone())
                .expect("inspect_one_tx should succeed");
            assert_eq!(
                result, untraced,
                "tracing must not change the execution result"
            );
            let ExecutionResult::Success {
                gas, logs, output, ..
            } = &result
            else {
                panic!("wrapper should succeed either way, got {result:?}");
            };
            let completion_oog = expected_error.is_some();
            let expected_output = if completion_oog {
                Bytes::new()
            } else {
                use alloy_sol_types::SolCall;
                use arc_precompiles::call_from::ICallFrom;
                ICallFrom::callFromCall::abi_encode_returns(&ICallFrom::callFromReturn {
                    success: true,
                    returnData: vec![0u8; usize::from(return_size)].into(),
                })
                .into()
            };
            assert_eq!(
                output.data(),
                &expected_output,
                "wrapper should receive CallFrom's encoding only when completion fits"
            );
            assert_eq!(
                logs.len(),
                usize::from(!completion_oog),
                "child's log should persist only when completion fits"
            );

            // The subcall node must account gas like a plain call from the wrapper: same gas
            // forwarded, and the wrapper's own cost unchanged. The reference callee returns as
            // many bytes as CallFrom, so the wrapper's returndata copy costs the same. Raw
            // nodes are read because the geth builder reports `gas_used = gas` for failures.
            let mut reference = setup_test_evm_with_inspector(
                &accounts,
                &[
                    (WRAPPER, wrapper_call_bytecode(REFERENCE)),
                    (REFERENCE, return_zeros_bytecode(expected_output.len())),
                ],
                &[WRAPPER],
                TracingInspector::new(TracingInspectorConfig::from_geth_call_config(&call_config)),
            );
            reference
                .inspect_one_tx(tx)
                .expect("reference tx should succeed");
            let gas_of = |nodes: &[revm_inspectors::tracing::types::CallTraceNode]| {
                let (wrapper, call) = (&nodes[0].trace, &nodes[1].trace);
                let wrapper_own_gas = wrapper
                    .gas_used
                    .checked_sub(call.gas_used)
                    .expect("wrapper gas includes its call");
                (call.gas_limit, call.gas_used, wrapper_own_gas)
            };
            let (gas_limit, gas_used, wrapper_own_gas) =
                gas_of(evm.inner.inspector.traces().nodes());
            let (reference_gas_limit, _, reference_wrapper_own_gas) =
                gas_of(reference.inner.inspector.traces().nodes());
            assert_eq!(
                gas_limit, reference_gas_limit,
                "subcall node should report the gas forwarded to the precompile"
            );
            assert_eq!(
                wrapper_own_gas, reference_wrapper_own_gas,
                "subcall node should report the gas the wrapper was charged"
            );
            if completion_oog {
                assert_eq!(gas_used, gas_limit, "a halted subcall spends all its gas");
            } else {
                assert!(gas_used < gas_limit, "a successful subcall returns gas");
            }

            let frame = evm
                .inner
                .inspector
                .with_transaction_gas_limit(TX_GAS_LIMIT)
                .into_geth_builder()
                .geth_call_traces(call_config, gas.total_gas_spent());
            assert_eq!(
                frame.calls.len(),
                1,
                "wrapper should have exactly 1 child call"
            );
            let child = &frame.calls[0];
            assert_eq!(child.from, EOA, "trace should keep the spoofed sender");
            assert_eq!(child.to, Some(TARGET), "trace should keep the child target");
            assert_eq!(child.error.as_deref(), expected_error);
            if completion_oog {
                assert_eq!(child.output, None, "failed subcall returns no data");
                assert!(
                    child.logs.is_empty(),
                    "reverted child log must not appear in the trace"
                );
            } else {
                assert_eq!(
                    child.output,
                    Some(Bytes::from(vec![0u8; usize::from(return_size)])),
                    "trace should show the child's raw output, not CallFrom's encoding"
                );
                assert_eq!(child.logs.len(), 1, "child log should appear in the trace");
            }
        }

        /// Every `complete_subcall` path that fails a successful child must reach the
        /// inspector, and inspected execution must still revert the child's state.
        #[rstest]
        #[case::completion_oog(
            crate::subcall_test::EXCESSIVE_COMPLETE_SUBCALL_ADDRESS,
            Arc::new(crate::subcall_test::ExcessiveCompleteSubcallPrecompile),
            "out of gas"
        )]
        #[case::completion_error(
            crate::subcall_test::FAILING_COMPLETE_SUBCALL_ADDRESS,
            Arc::new(crate::subcall_test::FailingCompleteSubcallPrecompile),
            "execution reverted"
        )]
        #[case::completion_rejects(
            crate::subcall_test::REJECTING_COMPLETE_SUBCALL_ADDRESS,
            Arc::new(crate::subcall_test::RejectingCompleteSubcallPrecompile),
            "execution reverted"
        )]
        fn test_trace_reports_completion_failure_of_successful_child(
            #[case] precompile_address: Address,
            #[case] precompile: Arc<dyn SubcallPrecompile>,
            #[case] expected_error: &str,
        ) {
            use crate::subcall::AllowedCallers;
            use alloy_rpc_types_trace::geth::call::CallConfig;
            use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};

            const STORAGE_CONTRACT: Address = address!("c000000000000000000000000000000000000032");

            let call_config = CallConfig {
                with_log: Some(true),
                only_top_call: Some(false),
            };
            let inspector =
                TracingInspector::new(TracingInspectorConfig::from_geth_call_config(&call_config));
            let mut evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (WRAPPER, wrapper_call_bytecode(precompile_address)),
                    (STORAGE_CONTRACT, sstore_42_then_drain_gas_bytecode()),
                ],
                &[],
                inspector,
            );
            let mut registry = SubcallRegistry::new();
            registry.register(precompile_address, precompile, AllowedCallers::Unrestricted);
            evm.subcall_registry = Arc::new(registry);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                gas_limit: 100_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: encode_subcall_test_input(STORAGE_CONTRACT, &[]),
                ..Default::default()
            };

            let result_and_state = evm.inspect_tx(tx).expect("inspect_tx should succeed");
            let ExecutionResult::Success { gas, .. } = &result_and_state.result else {
                panic!(
                    "wrapper should catch the failed subcall, got {:?}",
                    result_and_state.result
                );
            };
            let slot_value = result_and_state
                .state
                .get(&STORAGE_CONTRACT)
                .and_then(|account| account.storage.get(&U256::ZERO))
                .map(|slot| slot.present_value)
                .unwrap_or(U256::ZERO);
            assert_eq!(
                slot_value,
                U256::ZERO,
                "child's SSTORE(0, 42) should be reverted under inspection"
            );

            let frame = evm
                .inner
                .inspector
                .into_geth_builder()
                .geth_call_traces(call_config, gas.total_gas_spent());
            assert_eq!(
                frame.calls.len(),
                1,
                "wrapper should have exactly 1 child call"
            );
            let child = &frame.calls[0];
            assert_eq!(child.to, Some(precompile_address));
            assert_eq!(child.error.as_deref(), Some(expected_error));
        }

        // ----- Trace input budget tests -----

        const TRACE_INPUT_CONTRACT: Address = address!("c0000000000000000000000000000000000000aa");
        const TRACE_INPUT_TARGET: Address = address!("d0000000000000000000000000000000000000aa");
        const TRACE_INPUT_ARGS_LEN: u16 = 1024;
        /// Fits two calls of `TRACE_INPUT_ARGS_LEN` bytes, not three.
        const TRACE_INPUT_LIMIT: usize = 3000;

        /// Returns bytecode making `calls` zero-gas CALLs to `target`, each passing
        /// memory[0..args_len] as input.
        fn repeated_call_bytecode(target: Address, calls: usize, args_len: u16) -> Bytes {
            let [len_hi, len_lo] = args_len.to_be_bytes();
            let mut code = Vec::new();
            for _ in 0..calls {
                #[rustfmt::skip]
                code.extend_from_slice(&[
                    PUSH1, 0x00,              // retLen=0
                    PUSH1, 0x00,              // retOffset=0
                    PUSH2, len_hi, len_lo,    // argsLen
                    PUSH1, 0x00,              // argsOffset=0
                    PUSH1, 0x00,              // value=0
                    PUSH20,                   // target address follows
                ]);
                code.extend_from_slice(target.as_slice());
                code.extend_from_slice(&[PUSH1, 0x00, CALL, POP]); // gas=0
            }
            code.push(STOP);
            Bytes::from(code)
        }

        /// Returns a call tracer for the trace input budget tests.
        fn call_tracer() -> revm_inspectors::tracing::TracingInspector {
            use alloy_rpc_types_trace::geth::call::CallConfig;
            use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};

            TracingInspector::new(TracingInspectorConfig::from_geth_call_config(
                &CallConfig::default(),
            ))
        }

        type CallTracedEvm = ArcEvm<
            EthEvmContext<InMemoryDB>,
            revm_inspectors::tracing::TracingInspector,
            EthInstructions<EthInterpreter, EthEvmContext<InMemoryDB>>,
            PrecompilesMap,
        >;

        /// Returns a call-traced EVM capped at `TRACE_INPUT_LIMIT`, and a tx whose
        /// contract makes `calls` calls of `TRACE_INPUT_ARGS_LEN` input bytes each.
        fn trace_input_limited_evm(calls: usize) -> (CallTracedEvm, TxEnv) {
            let code = repeated_call_bytecode(TRACE_INPUT_TARGET, calls, TRACE_INPUT_ARGS_LEN);
            let evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000))],
                &[(TRACE_INPUT_CONTRACT, code)],
                &[],
                call_tracer(),
            )
            .with_max_trace_bytes(NonZeroUsize::new(TRACE_INPUT_LIMIT).unwrap());
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(TRACE_INPUT_CONTRACT),
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                ..Default::default()
            };
            (evm, tx)
        }

        #[test]
        fn trace_input_over_limit_fails_inspected_tx() {
            let (mut evm, tx) = trace_input_limited_evm(3);

            match evm.inspect_one_tx(tx) {
                Err(EVMError::Custom(msg)) => {
                    assert_eq!(msg, "trace byte limit of 3000 exceeded");
                }
                other => panic!("expected trace input limit error, got {other:?}"),
            }
        }

        #[test]
        fn trace_input_budget_resets_per_tx() {
            // Each tx fits the limit; together they exceed it.
            let (mut evm, tx) = trace_input_limited_evm(2);

            for _ in 0..2 {
                let result = evm
                    .inspect_tx(tx.clone())
                    .expect("under-limit trace should succeed");
                assert!(result.result.is_success(), "got {:?}", result.result);
            }
        }

        #[test]
        fn trace_input_limit_ignores_uninspected_tx() {
            let (mut evm, tx) = trace_input_limited_evm(3);
            evm.inspect = false;

            let result = AlloyEvmTrait::transact_raw(&mut evm, tx)
                .expect("uninspected execution should succeed");
            assert!(result.result.is_success(), "got {:?}", result.result);
        }

        #[test]
        fn trace_input_counts_subcall_frames() {
            let child_data = vec![0u8; usize::from(TRACE_INPUT_ARGS_LEN)];
            let tx_data = encode_call_from_input(EOA, TRACE_INPUT_TARGET, &child_data);
            // The tx input alone fits; the CallFrom frame pushes it past the limit.
            let limit = tx_data.len() + child_data.len() / 2;

            let mut evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, wrapper_call_bytecode(CALL_FROM_ADDRESS))],
                &[WRAPPER],
                call_tracer(),
            )
            .with_max_trace_bytes(NonZeroUsize::new(limit).unwrap());
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: tx_data,
                ..Default::default()
            };

            match evm.inspect_one_tx(tx) {
                Err(EVMError::Custom(msg)) => {
                    assert_eq!(msg, format!("trace byte limit of {limit} exceeded"));
                }
                other => panic!("expected trace input limit error, got {other:?}"),
            }
        }

        #[test]
        fn trace_input_over_limit_in_subcall_child_fails_inspected_tx() {
            let child_code = repeated_call_bytecode(TRACE_INPUT_TARGET, 3, TRACE_INPUT_ARGS_LEN);
            let mut evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (WRAPPER, wrapper_call_bytecode(CALL_FROM_ADDRESS)),
                    (TRACE_INPUT_CONTRACT, child_code),
                ],
                &[WRAPPER],
                call_tracer(),
            )
            .with_max_trace_bytes(NonZeroUsize::new(TRACE_INPUT_LIMIT).unwrap());
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: encode_call_from_input(EOA, TRACE_INPUT_CONTRACT, &[]),
                ..Default::default()
            };

            match evm.inspect_one_tx(tx) {
                Err(EVMError::Custom(msg)) => {
                    assert_eq!(msg, "trace byte limit of 3000 exceeded");
                }
                other => panic!("expected trace input limit error, got {other:?}"),
            }
        }

        /// CallFrom argument length. The ABI `data` inside it is one byte, or empty.
        const PADDED_CALL_FROM_ARGS: u16 = 32 * 1024;
        /// Holds the outer calldata and a 1-byte `data` window, not one padded argument.
        const PADDED_CALL_FROM_BUDGET: usize = 4_000;
        const _: () = assert!(PADDED_CALL_FROM_ARGS as usize > PADDED_CALL_FROM_BUDGET);
        /// Charging the argument trips the budget on the first call. Repeated calls are the
        /// shape that stays under the budget when only the `data` window is charged.
        const PADDED_CALL_FROM_CALLS: usize = 4;

        /// Copies tx calldata to memory, then calls CallFrom `calls` times with
        /// `PADDED_CALL_FROM_ARGS` bytes. The tail past the calldata is zero.
        fn padded_call_from_bytecode(calls: usize, forward_gas: bool) -> Bytes {
            let [len_hi, len_lo] = PADDED_CALL_FROM_ARGS.to_be_bytes();
            #[rustfmt::skip]
            let mut code = vec![
                CALLDATASIZE,
                PUSH1, 0x00,
                PUSH1, 0x00,
                CALLDATACOPY,
            ];
            for _ in 0..calls {
                #[rustfmt::skip]
                code.extend_from_slice(&[
                    PUSH1, 0x00,           // retLen=0
                    PUSH1, 0x00,           // retOffset=0
                    PUSH2, len_hi, len_lo, // argsLen
                    PUSH1, 0x00,           // argsOffset=0
                    PUSH1, 0x00,           // value=0
                    PUSH20,
                ]);
                code.extend_from_slice(CALL_FROM_ADDRESS.as_slice());
                if forward_gas {
                    code.push(GAS);
                } else {
                    code.extend_from_slice(&[PUSH1, 0x00]);
                }
                code.extend_from_slice(&[CALL, POP]);
            }
            code.push(STOP);
            Bytes::from(code)
        }

        type TraceInputResult = Result<
            ExecutionResult<HaltReason>,
            EVMError<core::convert::Infallible, InvalidTransaction>,
        >;

        /// An allowlisted caller makes `calls` padded CallFrom calls. With gas forwarded,
        /// decoding succeeds and the trace shows a `data` window into the argument; with
        /// zero gas, decoding fails and the trace shows the argument itself.
        fn inspect_padded_call_from(
            data: &[u8],
            forward_gas: bool,
            calls: usize,
            budget: usize,
        ) -> (TraceInputResult, CallTracedEvm) {
            let mut evm = setup_test_evm_with_inspector(
                &[(EOA, U256::from(1_000_000))],
                &[(
                    TRACE_INPUT_CONTRACT,
                    padded_call_from_bytecode(calls, forward_gas),
                )],
                &[TRACE_INPUT_CONTRACT],
                call_tracer(),
            )
            .with_max_trace_bytes(NonZeroUsize::new(budget).expect("budget is non-zero"));
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(TRACE_INPUT_CONTRACT),
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: encode_call_from_input(EOA, TRACE_INPUT_TARGET, data),
                ..Default::default()
            };
            let result = evm.inspect_one_tx(tx);
            (result, evm)
        }

        fn assert_trace_byte_limit(result: TraceInputResult, budget: usize) {
            match result {
                Err(EVMError::Custom(msg)) => {
                    assert_eq!(msg, format!("trace byte limit of {budget} exceeded"));
                }
                other => panic!("expected trace input limit error, got {other:?}"),
            }
        }

        /// The budget boundary proves the argument is charged once; the trace distinguishes the
        /// decoded child call from the same-cost undecoded precompile call.
        fn assert_charges_argument_once(data: &[u8], forward_gas: bool) {
            use alloy_rpc_types_trace::geth::call::CallConfig;

            let charge = encode_call_from_input(EOA, TRACE_INPUT_TARGET, data)
                .len()
                .checked_add(usize::from(PADDED_CALL_FROM_ARGS))
                .expect("charge fits in usize");
            let (result, evm) = inspect_padded_call_from(data, forward_gas, 1, charge);
            let result = result.expect("budget equal to the charge must succeed");
            let gas_used = match &result {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            let frame = evm
                .inner
                .inspector
                .into_geth_builder()
                .geth_call_traces(CallConfig::default(), gas_used);
            assert_eq!(frame.calls.len(), 1, "caller should make one traced call");
            let call = &frame.calls[0];
            if forward_gas {
                assert_eq!(call.from, EOA);
                assert_eq!(call.to, Some(TRACE_INPUT_TARGET));
                assert_eq!(call.input.as_ref(), data);
            } else {
                assert_eq!(call.from, TRACE_INPUT_CONTRACT);
                assert_eq!(call.to, Some(CALL_FROM_ADDRESS));
                assert_eq!(call.input.len(), usize::from(PADDED_CALL_FROM_ARGS));
            }

            assert_trace_byte_limit(
                inspect_padded_call_from(data, forward_gas, 1, charge - 1).0,
                charge - 1,
            );
        }

        /// A 1-byte `data` window keeps the whole copied argument alive, so the budget
        /// must count the argument, not the window.
        #[rstest]
        #[case::gas_forwarded(true)]
        #[case::zero_gas(false)]
        fn trace_input_call_from_padded_data_hits_budget(#[case] forward_gas: bool) {
            assert_trace_byte_limit(
                inspect_padded_call_from(
                    &[0xab],
                    forward_gas,
                    PADDED_CALL_FROM_CALLS,
                    PADDED_CALL_FROM_BUDGET,
                )
                .0,
                PADDED_CALL_FROM_BUDGET,
            );
        }

        #[rstest]
        #[case::gas_forwarded(true)]
        #[case::zero_gas(false)]
        fn trace_input_call_from_padded_data_charges_argument_once(#[case] forward_gas: bool) {
            assert_charges_argument_once(&[0xab], forward_gas);
        }

        /// An empty `data` window keeps nothing, but the argument is still charged.
        #[test]
        fn trace_input_call_from_empty_data_charges_argument() {
            assert_charges_argument_once(&[], true);
        }
        // ----- Gas accounting tests -----

        /// Verifies CallFromPrecompile::init_subcall applies EIP-150 63/64ths gas forwarding.
        /// Direct unit test — no EVM execution, just the init_subcall calculation.
        #[test]
        fn test_call_from_init_subcall_gas_calculation() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use arc_precompiles::subcall::SubcallPrecompile;

            let precompile = CallFromPrecompile;
            let gas_limit: u64 = 100_000;
            let child_data: Vec<u8> = vec![0x42];

            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: ECHO_CONTRACT,
                data: child_data.clone().into(),
            }
            .abi_encode();

            let inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let result = precompile
                .init_subcall(&inputs)
                .expect("init_subcall should succeed");

            let overhead = abi_decode_gas(child_data.len());
            let expected_available = gas_limit - overhead;
            let expected_child_gas = expected_available - (expected_available / 64);

            assert_eq!(
                result.child_inputs.gas_limit, expected_child_gas,
                "child gas_limit should be (gas_limit - overhead) * 63/64"
            );
            assert_eq!(result.gas_overhead, overhead);
        }

        /// init_subcall should error when gas_limit is less than the ABI decode overhead.
        #[test]
        fn test_call_from_init_subcall_insufficient_gas() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use arc_precompiles::subcall::SubcallPrecompile;

            let precompile = CallFromPrecompile;
            let child_data: Vec<u8> = vec![0xAB; 64]; // 2 words of data

            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: ECHO_CONTRACT,
                data: child_data.clone().into(),
            }
            .abi_encode();

            let inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit: abi_decode_gas(child_data.len()) - 1, // Not enough
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let result = precompile.init_subcall(&inputs);
            assert!(
                result.is_err(),
                "init_subcall should fail with insufficient gas"
            );
        }

        /// Bytecode: SSTORE(slot=0, value=1) then SSTORE(slot=0, value=0) to trigger a refund,
        /// then RETURN empty. The SSTORE 1→0 transition earns a gas refund.
        fn sstore_refund_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                PUSH1, 0x01, PUSH1, 0x00, SSTORE,  // SSTORE(0, 1)
                PUSH1, 0x00, PUSH1, 0x00, SSTORE,  // SSTORE(0, 0) — refund
                PUSH1, 0x00, PUSH1, 0x00, RETURN,   // RETURN(0, 0)
            ];
            Bytes::from(code)
        }

        /// Bytecode: SSTORE(slot=0, value=1) then SSTORE(slot=0, value=0) to trigger a refund,
        /// then REVERT.
        fn sstore_refund_then_revert_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                PUSH1, 0x01, PUSH1, 0x00, SSTORE,  // SSTORE(0, 1)
                PUSH1, 0x00, PUSH1, 0x00, SSTORE,  // SSTORE(0, 0) — refund
                PUSH1, 0x00, PUSH1, 0x00, REVERT,   // REVERT(0, 0)
            ];
            Bytes::from(code)
        }

        /// SSTORE refunds are forwarded on child success but NOT on child revert.
        #[test]
        fn test_call_from_gas_refund_on_success_not_revert() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let refund_success_code = sstore_refund_bytecode();
            let refund_revert_code = sstore_refund_then_revert_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const REFUND_SUCCESS: Address = address!("c000000000000000000000000000000000000007");
            const REFUND_REVERT: Address = address!("c000000000000000000000000000000000000008");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (CONTRACT_A, contract_a_code),
                    (REFUND_SUCCESS, refund_success_code),
                    (REFUND_REVERT, refund_revert_code),
                ],
                &[CONTRACT_A],
            );

            // Tx 1: child succeeds with SSTORE refund
            let call_from_success = encode_call_from_input(EOA, REFUND_SUCCESS, &[]);
            let tx_success = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_success,
                ..Default::default()
            };
            let result_success = evm.transact_one(tx_success).expect("success tx");
            let gas_used_success = match &result_success {
                ExecutionResult::Success { gas, .. } => gas.tx_gas_used(),
                other => panic!("expected Success, got {other:?}"),
            };

            // Tx 2: child reverts after earning SSTORE refund (refund should be discarded)
            let call_from_revert = encode_call_from_input(EOA, REFUND_REVERT, &[]);
            let tx_revert = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                nonce: 1,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_revert,
                ..Default::default()
            };
            let result_revert = evm.transact_one(tx_revert).expect("revert tx");
            let gas_used_revert = match &result_revert {
                ExecutionResult::Success { gas, .. } => gas.tx_gas_used(),
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };

            // The success path should use LESS gas than the revert path because the
            // SSTORE refund is applied on success but discarded on revert.
            assert!(
                gas_used_success < gas_used_revert,
                "success ({gas_used_success}) should use less gas than revert ({gas_used_revert}) \
                 due to SSTORE refund being forwarded only on success"
            );
        }

        // ================================================================
        // EIP-7702 delegation tests
        // ================================================================

        /// CallFrom targeting an EIP-7702 delegated account executes the delegate's code.
        /// DELEGATED_EOA has delegation → ECHO_CONTRACT, so calling it runs echo_double.
        #[test]
        fn test_call_from_eip7702_delegation() {
            const DELEGATED_EOA: Address = address!("d000000000000000000000000000000000000001");

            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let echo_code = echo_double_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, contract_a_code), (ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );

            // Insert EIP-7702 delegated account: DELEGATED_EOA delegates to ECHO_CONTRACT
            insert_eip7702_account(&mut evm, DELEGATED_EOA, ECHO_CONTRACT);

            // EOA → WRAPPER → CallFrom(sender=EOA, target=DELEGATED_EOA, data=abi(42))
            // DELEGATED_EOA has delegation to ECHO_CONTRACT, so echo_double(42) = 84
            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, DELEGATED_EOA, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let (success, return_data) = decode_call_from_output(output.data());
                    assert!(success, "callFrom should report child success");
                    let expected = U256::from(84).to_be_bytes::<32>();
                    assert_eq!(
                        return_data, expected,
                        "should get echo_double(42) = 84 via delegation"
                    );
                }
                other => panic!("expected Success, got {other:?}"),
            }
        }

        /// SubcallTestPrecompile targeting an EIP-7702 delegated account executes the
        /// delegate's code. DELEGATED_EOA delegates to ECHO_CONTRACT, so the subcall
        /// test precompile calling it should run echo_double.
        #[test]
        fn test_subcall_eip7702_delegation() {
            use crate::subcall_test::SUBCALL_TEST_ADDRESS;

            const DELEGATED_EOA: Address = address!("d000000000000000000000000000000000000001");

            let wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            let echo_code = echo_double_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, wrapper_code), (ECHO_CONTRACT, echo_code)],
                &[],
            );

            // Insert EIP-7702 delegated account: DELEGATED_EOA delegates to ECHO_CONTRACT
            insert_eip7702_account(&mut evm, DELEGATED_EOA, ECHO_CONTRACT);

            // EOA → WRAPPER → SubcallTest(target=DELEGATED_EOA, data=abi(21))
            let inner_calldata = U256::from(21).to_be_bytes::<32>().to_vec();
            let subcall_input = encode_subcall_test_input(DELEGATED_EOA, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: subcall_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let child_output =
                        <alloy_sol_types::sol_data::Bytes as SolType>::abi_decode(output.data())
                            .expect("should decode bytes wrapper");
                    // echo_double(21) → 42
                    let expected = U256::from(42).to_be_bytes::<32>();
                    assert_eq!(
                        child_output.as_ref(),
                        &expected,
                        "should get echo_double(21) = 42 via delegation"
                    );
                }
                other => panic!("expected Success, got {other:?}"),
            }
        }

        /// CallFrom targeting an EIP-7702 delegated account whose delegate reverts.
        /// DELEGATED_EOA delegates to REVERT_CONTRACT — the revert should propagate
        /// correctly through CallFrom's (success=false) return value.
        #[test]
        fn test_call_from_eip7702_delegation_to_reverting_contract() {
            const DELEGATED_EOA: Address = address!("d000000000000000000000000000000000000001");
            const REVERT_PAYLOAD: [u8; 4] = [0xca, 0xfe, 0xba, 0xbe];

            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let revert_code = reverting_with_payload_bytecode(REVERT_PAYLOAD);

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(WRAPPER, contract_a_code), (REVERT_CONTRACT, revert_code)],
                &[WRAPPER],
            );

            // Insert EIP-7702 delegated account: DELEGATED_EOA delegates to REVERT_CONTRACT
            insert_eip7702_account(&mut evm, DELEGATED_EOA, REVERT_CONTRACT);

            // EOA → WRAPPER → CallFrom(sender=EOA, target=DELEGATED_EOA, data=<empty>)
            let call_from_input = encode_call_from_input(EOA, DELEGATED_EOA, &[]);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let (success, return_data) = decode_call_from_output(output.data());
                    assert!(
                        !success,
                        "callFrom should report child failure (delegate reverts)"
                    );
                    assert_eq!(
                        return_data.as_slice(),
                        REVERT_PAYLOAD.as_slice(),
                        "callFrom should propagate the delegate's revert payload"
                    );
                }
                other => panic!("expected Success, got {other:?}"),
            }
        }

        /// If EIP-7702 target resolution succeeds but the cold delegate load is OOG,
        /// the delegate must stay cold. Otherwise an attacker could warm the delegate as
        /// a side-effect of an insufficient-gas subcall.
        #[test]
        fn test_call_from_eip7702_delegate_oog_does_not_warm_delegate() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use revm_interpreter::gas::COLD_ACCOUNT_ACCESS_COST;

            const DELEGATED_EOA: Address = address!("d000000000000000000000000000000000000001");

            let echo_code = echo_double_bytecode();
            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );
            insert_eip7702_account(&mut evm, DELEGATED_EOA, ECHO_CONTRACT);

            evm.ctx_mut().journal_mut().clear();
            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                ..Default::default()
            });

            let child_data: Vec<u8> = Vec::new();
            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: DELEGATED_EOA,
                data: child_data.clone().into(),
            }
            .abi_encode();

            let gas_limit = abi_decode_gas(child_data.len())
                .checked_add(COLD_ACCOUNT_ACCESS_COST)
                .and_then(|gas| gas.checked_add(COLD_ACCOUNT_ACCESS_COST))
                .and_then(|gas| gas.checked_sub(1))
                .expect("test gas calculation should not overflow");
            let call_inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (B256::ZERO, Bytecode::default()),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit,
                reservoir: 0,
                charged_new_account_state_gas: false,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
            };

            let frame_input = FrameInit {
                frame_input: FrameInput::Call(Box::new(call_inputs)),
                memory: SharedMemory::default(),
                depth: 1,
            };

            let precompile: Arc<dyn arc_precompiles::subcall::SubcallPrecompile> =
                Arc::new(CallFromPrecompile);
            let result = evm
                .init_subcall(frame_input, precompile)
                .expect("init_subcall should return OOG, not DB error");

            match result {
                ItemOrResult::Result(FrameResult::Call(outcome)) => {
                    assert_eq!(outcome.result.result, InstructionResult::OutOfGas);
                    assert_eq!(
                        outcome.result.gas.total_gas_spent(),
                        gas_limit,
                        "OOG should consume the whole subcall gas budget"
                    );
                }
                other => panic!("expected immediate OOG result, got {other:?}"),
            }
            assert!(
                evm.subcall_continuations.is_empty(),
                "OOG before child dispatch should not store any continuation"
            );

            let target_probe = evm
                .ctx_mut()
                .journal_mut()
                .load_account_info_skip_cold_load(DELEGATED_EOA, true, true);
            assert!(
                target_probe.is_ok(),
                "target account should be warm after successful target resolution"
            );

            let delegate_probe = evm
                .ctx_mut()
                .journal_mut()
                .load_account_info_skip_cold_load(ECHO_CONTRACT, true, true);
            assert!(
                matches!(delegate_probe, Err(JournalLoadError::ColdLoadSkipped)),
                "delegate account should remain cold when delegate resolution is OOG"
            );
        }

        // ================================================================
        // tx.origin sender validation tests
        // ================================================================

        /// EOA → WRAPPER → callFrom(sender=SPOOFED_SENDER, target=ECHO, data)
        /// SPOOFED_SENDER is neither tx.origin (EOA) nor the actual caller (WRAPPER),
        /// so the sender validation rejects it.
        #[test]
        fn test_call_from_contract_sender_spoofing_rejected() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input =
                encode_call_from_input(SPOOFED_SENDER, CONTRACT_B, &inner_calldata);

            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("transact_one should succeed");
            match &result {
                ExecutionResult::Success { output, .. } => {
                    let reason = decode_revert_reason(output.data());
                    assert_eq!(reason, "sender spoofing requires tx.origin as sender");
                }
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            }
        }

        /// complete_subcall error should consume all gas allocated to the subcall.
        #[test]
        fn test_complete_subcall_error_consumes_all_gas() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                FailingCompleteSubcallPrecompile, SubcallTestPrecompile,
                FAILING_COMPLETE_SUBCALL_ADDRESS, SUBCALL_TEST_ADDRESS,
            };

            let wrapper_code = wrapper_call_bytecode(FAILING_COMPLETE_SUBCALL_ADDRESS);
            let echo_code = echo_double_bytecode();
            let normal_wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            const FAILING_WRAPPER: Address = WRAPPER;
            const NORMAL_WRAPPER: Address = address!("c000000000000000000000000000000000000010");

            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                EOA,
                AccountInfo {
                    balance: U256::from(1_000_000),
                    nonce: 0,
                    code_hash: alloy_primitives::KECCAK256_EMPTY,
                    code: None,
                    account_id: None,
                },
            );
            for (addr, code) in [
                (FAILING_WRAPPER, wrapper_code),
                (NORMAL_WRAPPER, normal_wrapper_code),
                (ECHO_CONTRACT, echo_code),
            ] {
                db.insert_account_info(
                    addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(&code),
                        code: Some(Bytecode::new_raw(code)),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            // Disable EIP-7825 tx gas limit cap so tests can use arbitrary gas limits.
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let instruction = EthInstructions::new_mainnet_with_spec(spec);

            let mut registry = SubcallRegistry::new();
            registry.register(
                FAILING_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(FailingCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );
            registry.register(
                SUBCALL_TEST_ADDRESS,
                Arc::new(SubcallTestPrecompile),
                AllowedCallers::Unrestricted,
            );

            let mut evm = ArcEvm::new(
                ctx,
                revm::inspector::NoOpInspector {},
                precompiles,
                instruction,
                false,
                hardfork_flags,
                Arc::new(registry),
            );

            // Tx 1: call via FailingCompleteSubcallPrecompile — complete_subcall errors, should consume more gas
            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let input = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);
            let tx_failing = TxEnv {
                caller: EOA,
                kind: TxKind::Call(FAILING_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input.clone(),
                ..Default::default()
            };

            let result_failing = evm.transact_one(tx_failing).expect("tx should succeed");
            let gas_used_failing = match &result_failing {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };

            // Tx 2: call via normal SubcallTestPrecompile — complete_subcall succeeds, uses less gas
            let tx_normal = TxEnv {
                caller: EOA,
                kind: TxKind::Call(NORMAL_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                nonce: 1,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            };

            let result_normal = evm.transact_one(tx_normal).expect("tx should succeed");
            let gas_used_normal = match &result_normal {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // complete_subcall error consumes ALL gas allocated to the subcall, while a successful
            // complete_subcall returns unused gas. So the failing path should use more gas.
            assert!(
                gas_used_failing > gas_used_normal,
                "complete_subcall error ({gas_used_failing}) should consume more gas than \
                 normal path ({gas_used_normal}) because all subcall gas is consumed"
            );
        }

        /// Bytecode: SSTORE(slot=0, value=42) then RETURN. Used to verify state revert.
        fn sstore_42_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                PUSH1, 42,        // value = 42
                PUSH1, 0x00,      // slot = 0
                SSTORE,           // SSTORE(0, 42)
                PUSH1, 0x00,
                PUSH1, 0x00,
                RETURN,           // RETURN(0, 0)
            ];
            Bytes::from(code)
        }

        /// Bytecode: SSTORE(slot=0, value=42), burn most remaining gas, then RETURN.
        ///
        /// Used to force completion accounting to exceed the caller's retained gas while
        /// keeping the child frame successful.
        fn sstore_42_then_drain_gas_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                PUSH1, 42,        // value = 42
                PUSH1, 0x00,      // slot = 0
                SSTORE,           // SSTORE(0, 42)
                JUMPDEST,         // offset 5
                GAS,
                PUSH2, 0x00, 0x40, // stop once gasleft <= 64
                LT,               // 64 < gasleft
                PUSH1, 0x05,
                JUMPI,
                PUSH1, 0x00,
                PUSH1, 0x00,
                RETURN,           // RETURN(0, 0)
            ];
            Bytes::from(code)
        }

        /// Bytecode: burn most remaining gas, then REVERT.
        ///
        /// Used to force completion accounting to exceed the caller's retained gas while
        /// keeping the child result in the EVM revert class (not a halt).
        fn drain_gas_then_revert_bytecode() -> Bytes {
            #[rustfmt::skip]
            let code = vec![
                JUMPDEST,         // offset 0
                GAS,
                PUSH2, 0x00, 0x40, // stop once gasleft <= 64
                LT,               // 64 < gasleft
                PUSH1, 0x00,
                JUMPI,
                PUSH1, 0x00,
                PUSH1, 0x00,
                REVERT,           // REVERT(0, 0)
            ];
            Bytes::from(code)
        }

        /// Control: the gas-draining child bytecode must be capable of persisting its
        /// SSTORE when completion accounting does not OOG.
        #[test]
        fn test_sstore_drain_child_persists_without_excessive_completion_gas() {
            let sstore_drain_code = sstore_42_then_drain_gas_bytecode();
            const STORAGE_CONTRACT: Address = address!("c000000000000000000000000000000000000021");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(STORAGE_CONTRACT, sstore_drain_code)],
                &[],
            );

            let input = encode_subcall_test_input(STORAGE_CONTRACT, &[]);
            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                kind: TxKind::Call(SUBCALL_TEST_ADDRESS),
                value: U256::ZERO,
                gas_limit: 100_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            });

            let result_and_state = evm.replay().expect("replay should succeed");
            assert!(
                result_and_state.result.is_success(),
                "normal completion should let the direct subcall tx succeed: {:?}",
                result_and_state.result,
            );

            let storage_account = result_and_state
                .state
                .get(&STORAGE_CONTRACT)
                .expect("storage contract should have a state diff");
            let slot_value = storage_account
                .storage
                .get(&U256::ZERO)
                .map(|s| s.present_value)
                .unwrap_or(U256::ZERO);
            assert_eq!(
                slot_value,
                U256::from(42),
                "control child bytecode should persist SSTORE(0, 42)"
            );
        }

        /// Completion accounting that exceeds the subcall gas limit must make the
        /// subcall fail with OOG and revert successful child state changes.
        #[test]
        fn test_complete_subcall_completion_oog_reverts_successful_child_state() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                ExcessiveCompleteSubcallPrecompile, EXCESSIVE_COMPLETE_SUBCALL_ADDRESS,
            };

            let wrapper_code = wrapper_call_bytecode(EXCESSIVE_COMPLETE_SUBCALL_ADDRESS);
            let sstore_drain_code = sstore_42_then_drain_gas_bytecode();
            const CONTRACT_WRAPPER: Address = WRAPPER;
            const STORAGE_CONTRACT: Address = address!("c000000000000000000000000000000000000021");

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (CONTRACT_WRAPPER, wrapper_code),
                    (STORAGE_CONTRACT, sstore_drain_code),
                ],
                &[],
            );

            let mut registry = SubcallRegistry::new();
            registry.register(
                EXCESSIVE_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(ExcessiveCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );
            evm.subcall_registry = Arc::new(registry);

            let input = encode_subcall_test_input(STORAGE_CONTRACT, &[]);
            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_WRAPPER),
                value: U256::ZERO,
                gas_limit: 100_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            });

            let result_and_state = evm.replay().expect("replay should succeed");
            assert!(
                result_and_state.result.is_success(),
                "wrapper should succeed after catching the inner OOG: {:?}",
                result_and_state.result,
            );

            let ExecutionResult::Success { output, .. } = &result_and_state.result else {
                panic!("expected successful wrapper result");
            };
            assert!(
                output.data().is_empty(),
                "inner completion OOG should not return successful subcall returndata"
            );

            let storage_account = result_and_state
                .state
                .get(&STORAGE_CONTRACT)
                .expect("storage contract should appear in state diff (child did execute)");
            let slot_value = storage_account
                .storage
                .get(&U256::ZERO)
                .map(|s| s.present_value)
                .unwrap_or(U256::ZERO);
            assert_eq!(
                slot_value,
                U256::ZERO,
                "child's SSTORE(0, 42) should have been reverted after completion OOG"
            );
        }

        /// Completion accounting that exceeds the subcall gas limit must OOG even
        /// when the child result is a revert rather than a halt.
        #[test]
        fn test_complete_subcall_child_revert_excessive_completion_gas_oogs() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                ExcessiveCompleteSubcallPrecompile, EXCESSIVE_COMPLETE_SUBCALL_ADDRESS,
            };

            const REVERT_DRAINER: Address = address!("c000000000000000000000000000000000000022");
            let revert_drainer_code = drain_gas_then_revert_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(REVERT_DRAINER, revert_drainer_code)],
                &[],
            );

            let mut registry = SubcallRegistry::new();
            registry.register(
                EXCESSIVE_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(ExcessiveCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );
            evm.subcall_registry = Arc::new(registry);

            let input = encode_subcall_test_input(REVERT_DRAINER, &[]);
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(EXCESSIVE_COMPLETE_SUBCALL_ADDRESS),
                value: U256::ZERO,
                gas_limit: 100_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("tx should execute");
            match result {
                ExecutionResult::Halt { reason, .. } => {
                    assert!(
                        matches!(reason, HaltReason::OutOfGas(_)),
                        "excessive child-revert completion gas should OOG"
                    );
                }
                other => panic!("expected direct subcall tx to halt OOG, got {other:?}"),
            }
        }

        /// Completion gas must also be accounted when the child halts. Calling the
        /// subcall precompile directly lets the top-level result distinguish OOG from
        /// a normal completion revert.
        #[test]
        fn test_complete_subcall_child_halt_excessive_completion_gas_oogs() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                ExcessiveCompleteSubcallPrecompile, EXCESSIVE_COMPLETE_SUBCALL_ADDRESS,
            };

            const GAS_BURNER: Address = address!("c000000000000000000000000000000000000006");
            let gas_burner_code = gas_burner_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(GAS_BURNER, gas_burner_code)],
                &[],
            );

            let mut registry = SubcallRegistry::new();
            registry.register(
                EXCESSIVE_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(ExcessiveCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );
            evm.subcall_registry = Arc::new(registry);

            let input = encode_subcall_test_input(GAS_BURNER, &[]);
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(EXCESSIVE_COMPLETE_SUBCALL_ADDRESS),
                value: U256::ZERO,
                gas_limit: 100_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("tx should execute");
            match result {
                ExecutionResult::Halt { reason, .. } => {
                    assert!(
                        matches!(reason, HaltReason::OutOfGas(_)),
                        "excessive child-halt completion gas should OOG"
                    );
                }
                other => panic!("expected direct subcall tx to halt OOG, got {other:?}"),
            }
        }

        /// Nonzero completion gas on a halted child should preserve the existing
        /// full-allocation burn behavior when the completion gas fits in retained gas.
        #[test]
        fn test_complete_subcall_child_halt_completion_gas_fits_reverts() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                CostlyCompleteSubcallPrecompile, COSTLY_COMPLETE_SUBCALL_ADDRESS,
            };

            const GAS_BURNER: Address = address!("c000000000000000000000000000000000000006");
            let gas_burner_code = gas_burner_bytecode();

            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(GAS_BURNER, gas_burner_code)],
                &[],
            );

            let mut registry = SubcallRegistry::new();
            registry.register(
                COSTLY_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(CostlyCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );
            evm.subcall_registry = Arc::new(registry);

            let input = encode_subcall_test_input(GAS_BURNER, &[]);
            let gas_limit = 100_000;
            let tx = TxEnv {
                caller: EOA,
                kind: TxKind::Call(COSTLY_COMPLETE_SUBCALL_ADDRESS),
                value: U256::ZERO,
                gas_limit,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            };

            let result = evm.transact_one(tx).expect("tx should execute");
            match result {
                ExecutionResult::Revert {
                    gas,
                    output,
                    logs: _,
                } => {
                    assert_eq!(
                        gas.total_gas_spent(),
                        gas_limit,
                        "halted child with fitting completion gas should burn the full subcall allocation"
                    );
                    assert!(
                        output.is_empty(),
                        "halted child should return empty revert data"
                    );
                }
                other => panic!("expected direct subcall tx to revert, got {other:?}"),
            }
        }

        /// Exact gas accounting boundary: gas_used == gas_limit succeeds, but
        /// gas_used == gas_limit + 1 OOGs.
        #[test]
        fn test_complete_subcall_completion_gas_exact_boundary() {
            use arc_precompiles::subcall::{
                SubcallCompletionResult, SubcallContinuationData, SubcallError, SubcallInitResult,
                SubcallPrecompile,
            };

            #[derive(Debug)]
            struct FixedCompleteSubcallPrecompile {
                completion_gas: u64,
                success: bool,
            }

            impl SubcallPrecompile for FixedCompleteSubcallPrecompile {
                fn init_subcall(
                    &self,
                    _inputs: &CallInputs,
                ) -> Result<SubcallInitResult, SubcallError> {
                    unreachable!("test calls complete_subcall directly")
                }

                fn complete_subcall(
                    &self,
                    _continuation_data: SubcallContinuationData,
                    _child_result: &FrameResult,
                ) -> Result<SubcallCompletionResult, SubcallError> {
                    Ok(SubcallCompletionResult {
                        output: Bytes::new(),
                        success: self.success,
                        gas_overhead: self.completion_gas,
                    })
                }
            }

            fn run_with_gas_limit(
                gas_limit: u64,
                child_instruction_result: InstructionResult,
                child_gas_spent: u64,
                completion_success: bool,
            ) -> FrameResult {
                let mut evm = setup_test_evm(&[(EOA, U256::from(1_000_000))], &[], &[]);
                let checkpoint = evm.inner.ctx.journal_mut().checkpoint();
                evm.inner.ctx.journal_mut().checkpoint_commit();

                let mut child_gas = Gas::new(10);
                assert!(child_gas.record_regular_cost(child_gas_spent));
                let child_result = FrameResult::Call(CallOutcome {
                    result: InterpreterResult::new(
                        child_instruction_result,
                        Bytes::new(),
                        child_gas,
                    ),
                    memory_offset: 0..0,
                    was_precompile_called: false,
                    charged_new_account_state_gas: false,
                    precompile_call_logs: Default::default(),
                });

                evm.complete_subcall(
                    &child_result,
                    SubcallContinuation {
                        precompile: Arc::new(FixedCompleteSubcallPrecompile {
                            completion_gas: 5,
                            success: completion_success,
                        }),
                        gas_limit,
                        init_subcall_gas_overhead: 3,
                        return_memory_offset: 0..0,
                        charged_new_account_state_gas: false,
                        continuation_data: SubcallContinuationData {
                            state: Box::new(()),
                        },
                        checkpoint,
                    },
                )
                .expect("complete_subcall should not hit db errors")
            }

            let FrameResult::Call(exact_outcome) =
                run_with_gas_limit(12, InstructionResult::Return, 4, true)
            else {
                panic!("expected call outcome for exact-fit case");
            };
            assert_eq!(
                exact_outcome.result.result,
                InstructionResult::Return,
                "exact gas fit should not OOG"
            );
            assert_eq!(
                exact_outcome.result.gas.total_gas_spent(),
                12,
                "exact gas fit should spend the metered gas"
            );

            let FrameResult::Call(oog_outcome) =
                run_with_gas_limit(11, InstructionResult::Return, 4, true)
            else {
                panic!("expected call outcome for OOG case");
            };
            assert_eq!(
                oog_outcome.result.result,
                InstructionResult::OutOfGas,
                "one gas below metered cost should OOG"
            );
            assert_eq!(
                oog_outcome.result.gas.total_gas_spent(),
                11,
                "OOG should spend the full subcall gas limit"
            );

            let FrameResult::Call(halted_exact_outcome) =
                run_with_gas_limit(18, InstructionResult::OutOfGas, 10, false)
            else {
                panic!("expected call outcome for halted exact-fit case");
            };
            assert_eq!(
                halted_exact_outcome.result.result,
                InstructionResult::Revert,
                "halted child with exact gas fit should not OOG"
            );
            assert_eq!(
                halted_exact_outcome.result.gas.total_gas_spent(),
                18,
                "halted exact gas fit should spend the metered gas"
            );

            let FrameResult::Call(halted_oog_outcome) =
                run_with_gas_limit(17, InstructionResult::OutOfGas, 10, false)
            else {
                panic!("expected call outcome for halted OOG case");
            };
            assert_eq!(
                halted_oog_outcome.result.result,
                InstructionResult::OutOfGas,
                "halted child one gas below metered cost should OOG"
            );
            assert_eq!(
                halted_oog_outcome.result.gas.total_gas_spent(),
                17,
                "halted OOG should spend the full subcall gas limit"
            );
        }

        /// CS-ARC-PC-026: When `complete_subcall` rejects a successful child (returns
        /// `success: false`), the child's committed state changes must be reverted.
        #[test]
        fn test_complete_subcall_rejects_successful_child_reverts_state() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                RejectingCompleteSubcallPrecompile, REJECTING_COMPLETE_SUBCALL_ADDRESS,
            };

            let wrapper_code = wrapper_call_bytecode(REJECTING_COMPLETE_SUBCALL_ADDRESS);
            let sstore_code = sstore_42_bytecode();
            const CONTRACT_WRAPPER: Address = WRAPPER;
            const STORAGE_CONTRACT: Address = address!("c000000000000000000000000000000000000020");

            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                EOA,
                AccountInfo {
                    balance: U256::from(1_000_000),
                    nonce: 0,
                    code_hash: alloy_primitives::KECCAK256_EMPTY,
                    code: None,
                    account_id: None,
                },
            );
            for (addr, code) in [
                (CONTRACT_WRAPPER, wrapper_code),
                (STORAGE_CONTRACT, sstore_code),
            ] {
                db.insert_account_info(
                    addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(&code),
                        code: Some(Bytecode::new_raw(code)),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let instruction = EthInstructions::new_mainnet_with_spec(spec);

            let mut registry = SubcallRegistry::new();
            registry.register(
                REJECTING_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(RejectingCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );

            let mut evm = ArcEvm::new(
                ctx,
                revm::inspector::NoOpInspector {},
                precompiles,
                instruction,
                false,
                hardfork_flags,
                Arc::new(registry),
            );

            // Call wrapper → RejectingCompleteSubcallPrecompile → STORAGE_CONTRACT
            // The child (STORAGE_CONTRACT) writes SSTORE(0, 42) and succeeds.
            // But complete_subcall returns success: false, so the child's state must revert.
            let input = encode_subcall_test_input(STORAGE_CONTRACT, &[]);
            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            });

            let result_and_state = evm.replay().expect("replay should succeed");

            // The wrapper catches the revert from the precompile, so outer tx succeeds.
            assert!(
                result_and_state.result.is_success(),
                "wrapper should succeed (it catches inner revert): {:?}",
                result_and_state.result,
            );

            // The child's SSTORE(0, 42) must have been reverted. Check that STORAGE_CONTRACT
            // either has no entry in the state diff or has slot 0 unchanged.
            let storage_account = result_and_state.state.get(&STORAGE_CONTRACT);
            if let Some(account) = storage_account {
                let slot_value = account
                    .storage
                    .get(&U256::ZERO)
                    .map(|s| s.present_value)
                    .unwrap_or(U256::ZERO);
                assert_eq!(
                    slot_value,
                    U256::ZERO,
                    "child's SSTORE(0, 42) should have been reverted, but slot 0 = {slot_value}"
                );
            }
            // If STORAGE_CONTRACT isn't in state at all, that's also correct (no writes persisted)
        }

        /// CS-ARC-PC-026: Same as above but for the `Err` path from `complete_subcall`.
        #[test]
        fn test_complete_subcall_error_reverts_successful_child_state() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                FailingCompleteSubcallPrecompile, FAILING_COMPLETE_SUBCALL_ADDRESS,
            };

            let wrapper_code = wrapper_call_bytecode(FAILING_COMPLETE_SUBCALL_ADDRESS);
            let sstore_code = sstore_42_bytecode();
            const CONTRACT_WRAPPER: Address = WRAPPER;
            const STORAGE_CONTRACT: Address = address!("c000000000000000000000000000000000000020");

            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                EOA,
                AccountInfo {
                    balance: U256::from(1_000_000),
                    nonce: 0,
                    code_hash: alloy_primitives::KECCAK256_EMPTY,
                    code: None,
                    account_id: None,
                },
            );
            for (addr, code) in [
                (CONTRACT_WRAPPER, wrapper_code),
                (STORAGE_CONTRACT, sstore_code),
            ] {
                db.insert_account_info(
                    addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(&code),
                        code: Some(Bytecode::new_raw(code)),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let instruction = EthInstructions::new_mainnet_with_spec(spec);

            let mut registry = SubcallRegistry::new();
            registry.register(
                FAILING_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(FailingCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );

            let mut evm = ArcEvm::new(
                ctx,
                revm::inspector::NoOpInspector {},
                precompiles,
                instruction,
                false,
                hardfork_flags,
                Arc::new(registry),
            );

            let input = encode_subcall_test_input(STORAGE_CONTRACT, &[]);
            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                kind: TxKind::Call(CONTRACT_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input,
                ..Default::default()
            });

            let result_and_state = evm.replay().expect("replay should succeed");

            assert!(
                result_and_state.result.is_success(),
                "wrapper should succeed (it catches inner revert): {:?}",
                result_and_state.result,
            );

            let storage_account = result_and_state.state.get(&STORAGE_CONTRACT);
            if let Some(account) = storage_account {
                let slot_value = account
                    .storage
                    .get(&U256::ZERO)
                    .map(|s| s.present_value)
                    .unwrap_or(U256::ZERO);
                assert_eq!(
                    slot_value,
                    U256::ZERO,
                    "child's SSTORE(0, 42) should have been reverted, but slot 0 = {slot_value}"
                );
            }
        }

        /// Regression test: after a rejected subcall completes (including the revert path),
        /// the child target address remains warm. A second subcall to the same target in the
        /// same transaction should use WARM_STORAGE_READ_COST, not COLD_ACCOUNT_ACCESS_COST.
        ///
        /// Uses a double-call wrapper that invokes the rejecting precompile twice. Compares
        /// two runs: one targeting the same contract both times (second call warm), one
        /// targeting two different contracts (both calls cold). The gas delta should equal
        /// COLD_ACCOUNT_ACCESS_COST - WARM_STORAGE_READ_COST = 2500.
        #[test]
        fn test_rejected_subcall_target_stays_warm() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                RejectingCompleteSubcallPrecompile, REJECTING_COMPLETE_SUBCALL_ADDRESS,
            };
            use revm_interpreter::gas::{COLD_ACCOUNT_ACCESS_COST, WARM_STORAGE_READ_COST};

            let double_wrapper = double_call_wrapper_bytecode(REJECTING_COMPLETE_SUBCALL_ADDRESS);
            let sstore_code = sstore_42_bytecode();
            const DOUBLE_WRAPPER: Address = address!("c000000000000000000000000000000000000030");
            const STORAGE_A: Address = address!("c000000000000000000000000000000000000020");
            const STORAGE_B: Address = address!("c000000000000000000000000000000000000021");

            let chain_spec = LOCAL_DEV.clone();
            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);

            let input_a = encode_subcall_test_input(STORAGE_A, &[]);
            let input_b = encode_subcall_test_input(STORAGE_B, &[]);

            let run_double = |payload1: &[u8], payload2: &[u8]| -> u64 {
                let mut db = InMemoryDB::default();
                db.insert_account_info(
                    EOA,
                    AccountInfo {
                        balance: U256::from(1_000_000),
                        nonce: 0,
                        code_hash: alloy_primitives::KECCAK256_EMPTY,
                        code: None,
                        account_id: None,
                    },
                );
                for (addr, code) in [
                    (DOUBLE_WRAPPER, double_wrapper.clone()),
                    (STORAGE_A, sstore_code.clone()),
                    (STORAGE_B, sstore_code.clone()),
                ] {
                    db.insert_account_info(
                        addr,
                        AccountInfo {
                            balance: U256::ZERO,
                            nonce: 1,
                            code_hash: keccak256(&code),
                            code: Some(Bytecode::new_raw(code)),
                            account_id: None,
                        },
                    );
                }
                let mut cfg_env = revm::context::CfgEnv::new()
                    .with_chain_id(chain_spec.chain_id())
                    .with_spec_and_mainnet_gas_params(spec);
                cfg_env.tx_gas_limit_cap = Some(u64::MAX);
                let ctx = EthEvmContext::new(db, spec)
                    .with_cfg(cfg_env)
                    .with_block(BlockEnv::default());
                let precompiles =
                    ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
                let mut registry = SubcallRegistry::new();
                registry.register(
                    REJECTING_COMPLETE_SUBCALL_ADDRESS,
                    Arc::new(RejectingCompleteSubcallPrecompile),
                    AllowedCallers::Unrestricted,
                );
                let mut evm = ArcEvm::new(
                    ctx,
                    revm::inspector::NoOpInspector {},
                    precompiles,
                    EthInstructions::new_mainnet_with_spec(spec),
                    false,
                    hardfork_flags,
                    Arc::new(registry),
                );

                let mut calldata = Vec::new();
                calldata.extend_from_slice(&U256::from(payload1.len()).to_be_bytes::<32>());
                calldata.extend_from_slice(payload1);
                calldata.extend_from_slice(payload2);

                evm.inner.ctx.set_tx(TxEnv {
                    caller: EOA,
                    kind: TxKind::Call(DOUBLE_WRAPPER),
                    value: U256::ZERO,
                    gas_limit: 1_000_000,
                    gas_price: 0,
                    chain_id: Some(chain_spec.chain_id()),
                    data: Bytes::from(calldata),
                    ..Default::default()
                });
                let result = evm.replay().expect("replay should succeed");
                assert!(result.result.is_success(), "double wrapper should succeed");
                result.result.tx_gas_used()
            };

            // Both-cold: target A then target B (different addresses, both cold)
            let gas_both_cold = run_double(&input_a, &input_b);
            // Same-target: target A then target A (second access is warm)
            let gas_second_warm = run_double(&input_a, &input_a);

            // The only difference between the two runs is that in the second case,
            // STORAGE_A is already warm from the first subcall. Delta = COLD - WARM.
            let savings = gas_both_cold - gas_second_warm;
            let expected_savings = COLD_ACCOUNT_ACCESS_COST - WARM_STORAGE_READ_COST;
            assert_eq!(
                savings, expected_savings,
                "second subcall to same target should save exactly {expected_savings} gas \
                 (cold={COLD_ACCOUNT_ACCESS_COST} - warm={WARM_STORAGE_READ_COST}), \
                 got {savings} (gas_both_cold={gas_both_cold}, gas_second_warm={gas_second_warm})"
            );
        }

        /// complete_subcall gas overhead (ABI encoding) should be included in total gas consumed.
        ///
        /// Proves the framework charges the reported `gas_overhead` from `complete_subcall`.
        ///
        /// Compares SubcallTestPrecompile (gas_overhead=0) against CostlyCompleteSubcallPrecompile
        /// (gas_overhead=500). Both have identical init_subcall logic, so the gas delta is
        /// exactly the difference in reported completion gas.
        #[test]
        fn test_complete_subcall_gas_overhead_is_charged() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                CostlyCompleteSubcallPrecompile, SubcallTestPrecompile,
                COSTLY_COMPLETE_GAS_OVERHEAD, COSTLY_COMPLETE_SUBCALL_ADDRESS,
                SUBCALL_TEST_ADDRESS,
            };

            let zero_wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            let costly_wrapper_code = wrapper_call_bytecode(COSTLY_COMPLETE_SUBCALL_ADDRESS);
            let echo_code = echo_double_bytecode();
            const ZERO_WRAPPER: Address = WRAPPER;
            const COSTLY_WRAPPER: Address = address!("c000000000000000000000000000000000000011");

            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                EOA,
                AccountInfo {
                    balance: U256::from(1_000_000),
                    nonce: 0,
                    code_hash: alloy_primitives::KECCAK256_EMPTY,
                    code: None,
                    account_id: None,
                },
            );
            for (addr, code) in [
                (ZERO_WRAPPER, zero_wrapper_code),
                (COSTLY_WRAPPER, costly_wrapper_code),
                (ECHO_CONTRACT, echo_code),
            ] {
                db.insert_account_info(
                    addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(&code),
                        code: Some(Bytecode::new_raw(code)),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let instruction = EthInstructions::new_mainnet_with_spec(spec);

            let mut registry = SubcallRegistry::new();
            registry.register(
                SUBCALL_TEST_ADDRESS,
                Arc::new(SubcallTestPrecompile),
                AllowedCallers::Unrestricted,
            );
            registry.register(
                COSTLY_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(CostlyCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );

            let mut evm = ArcEvm::new(
                ctx,
                revm::inspector::NoOpInspector {},
                precompiles,
                instruction,
                false,
                hardfork_flags,
                Arc::new(registry),
            );

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();

            // Tx 1: SubcallTestPrecompile — gas_overhead = 0
            let input_zero = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);
            let tx_zero = TxEnv {
                caller: EOA,
                kind: TxKind::Call(ZERO_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input_zero,
                ..Default::default()
            };

            let result_zero = evm.transact_one(tx_zero).expect("tx should succeed");
            let gas_used_zero = match &result_zero {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // Tx 2: CostlyCompleteSubcallPrecompile — gas_overhead = 500
            let input_costly = encode_subcall_test_input(ECHO_CONTRACT, &inner_calldata);
            let tx_costly = TxEnv {
                caller: EOA,
                kind: TxKind::Call(COSTLY_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                nonce: 1,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input_costly,
                ..Default::default()
            };

            let result_costly = evm.transact_one(tx_costly).expect("tx should succeed");
            let gas_used_costly = match &result_costly {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // The only difference between the two precompiles is gas_overhead (0 vs 500).
            // The delta must be exactly COSTLY_COMPLETE_GAS_OVERHEAD.
            assert_eq!(
                gas_used_costly - gas_used_zero,
                COSTLY_COMPLETE_GAS_OVERHEAD,
                "gas delta should equal the reported completion gas_overhead ({COSTLY_COMPLETE_GAS_OVERHEAD})"
            );
        }

        /// Completion gas is charged even when the child reverts (not halts).
        /// Uses the same CostlyCompleteSubcallPrecompile pair, targeting a reverting contract.
        #[test]
        fn test_complete_subcall_gas_overhead_charged_on_child_revert() {
            use crate::subcall::AllowedCallers;
            use crate::subcall_test::{
                CostlyCompleteSubcallPrecompile, SubcallTestPrecompile,
                COSTLY_COMPLETE_GAS_OVERHEAD, COSTLY_COMPLETE_SUBCALL_ADDRESS,
                SUBCALL_TEST_ADDRESS,
            };

            let zero_wrapper_code = wrapper_call_bytecode(SUBCALL_TEST_ADDRESS);
            let costly_wrapper_code = wrapper_call_bytecode(COSTLY_COMPLETE_SUBCALL_ADDRESS);
            let revert_code = reverting_bytecode();
            const ZERO_WRAPPER: Address = WRAPPER;
            const COSTLY_WRAPPER: Address = address!("c000000000000000000000000000000000000011");
            const REVERTING: Address = address!("c000000000000000000000000000000000000012");

            let chain_spec = LOCAL_DEV.clone();
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                EOA,
                AccountInfo {
                    balance: U256::from(1_000_000),
                    nonce: 0,
                    code_hash: alloy_primitives::KECCAK256_EMPTY,
                    code: None,
                    account_id: None,
                },
            );
            for (addr, code) in [
                (ZERO_WRAPPER, zero_wrapper_code),
                (COSTLY_WRAPPER, costly_wrapper_code),
                (REVERTING, revert_code),
            ] {
                db.insert_account_info(
                    addr,
                    AccountInfo {
                        balance: U256::ZERO,
                        nonce: 1,
                        code_hash: keccak256(&code),
                        code: Some(Bytecode::new_raw(code)),
                        account_id: None,
                    },
                );
            }

            let spec =
                reth_ethereum::evm::revm_spec_by_timestamp_and_block_number(&chain_spec, 0, 0);
            let hardfork_flags = chain_spec.get_hardfork_flags(0, 0);
            let mut cfg_env = revm::context::CfgEnv::new()
                .with_chain_id(chain_spec.chain_id())
                .with_spec_and_mainnet_gas_params(spec);
            cfg_env.tx_gas_limit_cap = Some(u64::MAX);
            let ctx = EthEvmContext::new(db, spec)
                .with_cfg(cfg_env)
                .with_block(BlockEnv::default());
            let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
            let instruction = EthInstructions::new_mainnet_with_spec(spec);

            let mut registry = SubcallRegistry::new();
            registry.register(
                SUBCALL_TEST_ADDRESS,
                Arc::new(SubcallTestPrecompile),
                AllowedCallers::Unrestricted,
            );
            registry.register(
                COSTLY_COMPLETE_SUBCALL_ADDRESS,
                Arc::new(CostlyCompleteSubcallPrecompile),
                AllowedCallers::Unrestricted,
            );

            let mut evm = ArcEvm::new(
                ctx,
                revm::inspector::NoOpInspector {},
                precompiles,
                instruction,
                false,
                hardfork_flags,
                Arc::new(registry),
            );

            // Target a reverting contract — child reverts, but does NOT halt.
            let inner_calldata: Vec<u8> = vec![];

            // Tx 1: SubcallTestPrecompile (gas_overhead=0) with reverting child
            let input_zero = encode_subcall_test_input(REVERTING, &inner_calldata);
            let tx_zero = TxEnv {
                caller: EOA,
                kind: TxKind::Call(ZERO_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input_zero,
                ..Default::default()
            };

            let result_zero = evm.transact_one(tx_zero).expect("tx should succeed");
            let gas_used_zero = match &result_zero {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };

            // Tx 2: CostlyCompleteSubcallPrecompile (gas_overhead=500) with reverting child
            let input_costly = encode_subcall_test_input(REVERTING, &inner_calldata);
            let tx_costly = TxEnv {
                caller: EOA,
                kind: TxKind::Call(COSTLY_WRAPPER),
                value: U256::ZERO,
                gas_limit: 1_000_000,
                gas_price: 0,
                nonce: 1,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: input_costly,
                ..Default::default()
            };

            let result_costly = evm.transact_one(tx_costly).expect("tx should succeed");
            let gas_used_costly = match &result_costly {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success (wrapper catches revert), got {other:?}"),
            };

            // Even with a reverting child, completion gas is charged.
            assert_eq!(
                gas_used_costly - gas_used_zero,
                COSTLY_COMPLETE_GAS_OVERHEAD,
                "completion gas_overhead must be charged even when child reverts"
            );
        }

        /// Unit test: CallFrom complete_subcall reports correct gas_overhead for various data sizes.
        #[test]
        fn test_call_from_complete_subcall_gas_overhead() {
            use arc_precompiles::call_from::abi_encode_gas;
            use arc_precompiles::subcall::{SubcallContinuationData, SubcallPrecompile};

            let precompile = CallFromPrecompile;

            // Helper: create a FrameResult::Call with given output bytes
            let make_child_result = |output: Bytes| -> FrameResult {
                FrameResult::Call(CallOutcome {
                    result: InterpreterResult::new(
                        InstructionResult::Return,
                        output,
                        Gas::new(100_000),
                    ),
                    memory_offset: 0..0,
                    was_precompile_called: false,
                    charged_new_account_state_gas: false,
                    precompile_call_logs: Default::default(),
                })
            };

            let continuation_data = SubcallContinuationData {
                state: Box::new(()),
            };

            // Empty output
            let result = precompile
                .complete_subcall(continuation_data, &make_child_result(Bytes::new()))
                .expect("complete_subcall should succeed");
            assert_eq!(result.gas_overhead, abi_encode_gas(0));

            // 32 bytes output
            let continuation_data = SubcallContinuationData {
                state: Box::new(()),
            };
            let result = precompile
                .complete_subcall(
                    continuation_data,
                    &make_child_result(Bytes::from(vec![0u8; 32])),
                )
                .expect("complete_subcall should succeed");
            assert_eq!(result.gas_overhead, abi_encode_gas(32));

            // 33 bytes output (rounds up to 2 words)
            let continuation_data = SubcallContinuationData {
                state: Box::new(()),
            };
            let result = precompile
                .complete_subcall(
                    continuation_data,
                    &make_child_result(Bytes::from(vec![0u8; 33])),
                )
                .expect("complete_subcall should succeed");
            assert_eq!(result.gas_overhead, abi_encode_gas(33));
            // 33 bytes = 2 words → base + 2*COPY
            assert_eq!(result.gas_overhead, 100 + 2 * 3);
        }

        // These tests verify that `init_subcall` correctly charges EIP-2929 account
        // access costs for the child target address.

        /// Integration test: CallFrom targeting a cold account should cost more gas
        /// than targeting a warm one (pre-warmed via access_list).
        ///
        /// Uses two separate EVM instances so each transaction starts with a fresh
        /// journal — reusing one EVM would leave addresses warm from the first tx.
        #[test]
        fn test_call_from_cold_target_costs_more_gas_than_warm() {
            let contract_a_code = wrapper_call_bytecode(CALL_FROM_ADDRESS);
            let contract_b_code = echo_double_bytecode();
            const CONTRACT_A: Address = WRAPPER;
            const CONTRACT_B: Address = ECHO_CONTRACT;

            let inner_calldata = U256::from(42).to_be_bytes::<32>().to_vec();
            let call_from_input = encode_call_from_input(EOA, CONTRACT_B, &inner_calldata);

            // Cold target: fresh EVM, no access_list
            let mut evm_cold = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[
                    (CONTRACT_A, contract_a_code.clone()),
                    (CONTRACT_B, contract_b_code.clone()),
                ],
                &[CONTRACT_A],
            );
            let tx_cold = TxEnv {
                tx_type: 1, // EIP-2930
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 200_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input.clone(),
                access_list: Default::default(),
                ..Default::default()
            };
            let result_cold = evm_cold
                .transact_one(tx_cold)
                .expect("cold tx should succeed");
            let gas_cold = match &result_cold {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // Warm target: fresh EVM, pre-warm CONTRACT_B via access_list.
            // tx_type must be EIP-2930 (1) so revm processes the access_list warmup;
            // the default Legacy type skips access list handling entirely.
            let mut evm_warm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(CONTRACT_A, contract_a_code), (CONTRACT_B, contract_b_code)],
                &[CONTRACT_A],
            );
            let tx_warm = TxEnv {
                tx_type: 1, // EIP-2930
                caller: EOA,
                kind: TxKind::Call(CONTRACT_A),
                value: U256::ZERO,
                gas_limit: 200_000,
                gas_price: 0,
                chain_id: Some(LOCAL_DEV.chain_id()),
                data: call_from_input,
                access_list: vec![alloy_eips::eip2930::AccessListItem {
                    address: CONTRACT_B,
                    storage_keys: vec![],
                }]
                .into(),
                ..Default::default()
            };
            let result_warm = evm_warm
                .transact_one(tx_warm)
                .expect("warm tx should succeed");
            let gas_warm = match &result_warm {
                ExecutionResult::Success { gas, .. } => gas.total_gas_spent(),
                other => panic!("expected Success, got {other:?}"),
            };

            // Both txs are EIP-2930; the only difference is the access_list entry.
            // Delta = COLD_ACCOUNT_ACCESS_COST (2600) − ACCESS_LIST_ADDRESS_COST (2400)
            //       - WARM_STORAGE_READ_COST (100) = 100.
            assert_eq!(
                gas_cold - gas_warm,
                100,
                "cold/warm gas delta should be exactly 100 (COLD_ACCOUNT_ACCESS_COST 2600 \
                 - ACCESS_LIST_ADDRESS_COST 2400 - WARM_STORAGE_READ_COST 100)"
            );
        }

        /// Unit test: init_subcall with a cold target should set
        /// init_subcall_gas_overhead = abi_decode_gas + COLD_ACCOUNT_ACCESS_COST.
        #[test]
        fn test_call_from_cold_target_recalculates_child_gas() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use revm_interpreter::gas::COLD_ACCOUNT_ACCESS_COST;

            let echo_code = echo_double_bytecode();
            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );

            // Clear journal state and load required accounts
            evm.ctx_mut().journal_mut().clear();
            evm.ctx_mut()
                .journal_mut()
                .load_account(NATIVE_COIN_CONTROL_ADDRESS)
                .unwrap();

            // tx.origin must match the spoofed sender for the origin check.
            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                ..Default::default()
            });

            let child_data: Vec<u8> = vec![0x42];
            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: ECHO_CONTRACT,
                data: child_data.clone().into(),
            }
            .abi_encode();

            let gas_limit: u64 = 100_000;
            let call_inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let frame_input = FrameInit {
                frame_input: FrameInput::Call(Box::new(call_inputs)),
                memory: SharedMemory::default(),
                depth: 1,
            };

            let precompile: Arc<dyn arc_precompiles::subcall::SubcallPrecompile> =
                Arc::new(CallFromPrecompile);
            let result = evm
                .init_subcall(frame_input, precompile)
                .expect("init_subcall should succeed");
            assert!(
                matches!(result, ItemOrResult::Item(_)),
                "expected child frame, got immediate result"
            );

            let continuation = evm
                .subcall_continuations
                .get(&1)
                .expect("continuation should be stored at depth 1");

            let expected_overhead = abi_decode_gas(child_data.len()) + COLD_ACCOUNT_ACCESS_COST;
            assert_eq!(
                continuation.init_subcall_gas_overhead,
                expected_overhead,
                "overhead should be abi_decode ({}) + cold access ({COLD_ACCOUNT_ACCESS_COST}), \
                 got {}",
                abi_decode_gas(child_data.len()),
                continuation.init_subcall_gas_overhead
            );
        }

        /// EIP-8037: every outcome the subcall layer synthesizes must carry the parent's
        /// upfront new-account state-gas charge, so the parent refunds its reservoir when
        /// the subcall reverts or halts. Hardcoding `false` suppresses that refund and
        /// over-charges the caller for an account that was never created.
        #[test]
        fn test_subcall_outcomes_mirror_charged_new_account_state_gas() {
            fn inputs_with(charged: bool) -> CallInputs {
                CallInputs {
                    scheme: CallScheme::Call,
                    target_address: CALL_FROM_ADDRESS,
                    bytecode_address: CALL_FROM_ADDRESS,
                    known_bytecode: (
                        revm_primitives::B256::ZERO,
                        revm::bytecode::Bytecode::default(),
                    ),
                    value: CallValue::Transfer(U256::ZERO),
                    input: CallInput::Bytes(Bytes::new()),
                    gas_limit: 100_000,
                    is_static: false,
                    caller: WRAPPER,
                    return_memory_offset: 0..0,
                    reservoir: 0,
                    charged_new_account_state_gas: charged,
                }
            }

            fn charged_flag(result: FrameResult) -> bool {
                match result {
                    FrameResult::Call(outcome) => outcome.charged_new_account_state_gas,
                    other => panic!("expected FrameResult::Call, got {other:?}"),
                }
            }

            for charged in [false, true] {
                let inputs = inputs_with(charged);
                assert_eq!(
                    charged_flag(init_subcall_revert("rejected", &inputs)),
                    charged,
                    "init_subcall_revert should mirror the input flag"
                );
                assert_eq!(
                    charged_flag(init_subcall_static_revert(&inputs)),
                    charged,
                    "init_subcall_static_revert should mirror the input flag"
                );
                assert_eq!(
                    charged_flag(subcall_oog(Gas::new(inputs.gas_limit), 0..0, charged)),
                    charged,
                    "subcall_oog should mirror the input flag"
                );
            }
        }

        /// The stored continuation must carry the flag too, since `complete_subcall`
        /// builds its outcomes from the continuation rather than the original inputs.
        #[test]
        fn test_init_subcall_continuation_carries_charged_new_account_state_gas() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::ICallFrom;

            let echo_code = echo_double_bytecode();
            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );

            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                ..Default::default()
            });

            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: ECHO_CONTRACT,
                data: vec![0x42].into(),
            }
            .abi_encode();

            let call_inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit: 100_000,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: true,
            };

            let frame_input = FrameInit {
                frame_input: FrameInput::Call(Box::new(call_inputs)),
                memory: SharedMemory::default(),
                depth: 1,
            };

            let precompile: Arc<dyn arc_precompiles::subcall::SubcallPrecompile> =
                Arc::new(CallFromPrecompile);
            let result = evm
                .init_subcall(frame_input, precompile)
                .expect("init_subcall should succeed");
            assert!(
                matches!(result, ItemOrResult::Item(_)),
                "expected child frame, got immediate result"
            );

            let continuation = evm
                .subcall_continuations
                .get(&1)
                .expect("continuation should be stored at depth 1");
            assert!(
                continuation.charged_new_account_state_gas,
                "continuation should carry the parent's new-account state-gas charge"
            );
        }

        /// Unit test: when the target is already warm, init_subcall should use
        /// WARM_STORAGE_READ_COST (100) instead of COLD_ACCOUNT_ACCESS_COST (2600).
        #[test]
        fn test_call_from_warm_target_uses_warm_cost() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use revm_interpreter::gas::WARM_STORAGE_READ_COST;

            let echo_code = echo_double_bytecode();
            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );

            // Clear journal state and load required accounts
            evm.ctx_mut().journal_mut().clear();
            evm.ctx_mut()
                .journal_mut()
                .load_account(NATIVE_COIN_CONTROL_ADDRESS)
                .unwrap();

            // Pre-warm the target account
            evm.ctx_mut()
                .journal_mut()
                .load_account(ECHO_CONTRACT)
                .unwrap();

            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                ..Default::default()
            });

            let child_data: Vec<u8> = vec![0x42];
            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: ECHO_CONTRACT,
                data: child_data.clone().into(),
            }
            .abi_encode();

            let gas_limit: u64 = 100_000;
            let call_inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let frame_input = FrameInit {
                frame_input: FrameInput::Call(Box::new(call_inputs)),
                memory: SharedMemory::default(),
                depth: 1,
            };

            let precompile: Arc<dyn arc_precompiles::subcall::SubcallPrecompile> =
                Arc::new(CallFromPrecompile);
            let result = evm
                .init_subcall(frame_input, precompile)
                .expect("init_subcall should succeed");
            assert!(
                matches!(result, ItemOrResult::Item(_)),
                "expected child frame, got immediate result"
            );

            let continuation = evm
                .subcall_continuations
                .get(&1)
                .expect("continuation should be stored at depth 1");

            let expected_overhead = abi_decode_gas(child_data.len()) + WARM_STORAGE_READ_COST;
            assert_eq!(
                continuation.init_subcall_gas_overhead,
                expected_overhead,
                "overhead should be abi_decode ({}) + warm read ({WARM_STORAGE_READ_COST}), \
                 got {}",
                abi_decode_gas(child_data.len()),
                continuation.init_subcall_gas_overhead
            );
        }

        /// When caller == target, `load_account(caller)` warms the address before
        /// `load_account(target)`, so only the warm access cost (100) is charged.
        #[test]
        fn test_call_from_caller_equals_target_uses_warm_cost() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use revm_interpreter::gas::WARM_STORAGE_READ_COST;

            let echo_code = echo_double_bytecode();
            // ECHO_CONTRACT is both the sender and target — give it balance and code.
            let mut evm = setup_test_evm(
                &[(ECHO_CONTRACT, U256::from(10_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );

            evm.ctx_mut().journal_mut().clear();
            evm.ctx_mut()
                .journal_mut()
                .load_account(NATIVE_COIN_CONTROL_ADDRESS)
                .unwrap();

            evm.inner.ctx.set_tx(TxEnv {
                caller: ECHO_CONTRACT,
                ..Default::default()
            });

            let child_data: Vec<u8> = vec![0x42];
            let calldata = ICallFrom::callFromCall {
                sender: ECHO_CONTRACT,
                target: ECHO_CONTRACT,
                data: child_data.clone().into(),
            }
            .abi_encode();

            let gas_limit: u64 = 100_000;
            let call_inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let frame_input = FrameInit {
                frame_input: FrameInput::Call(Box::new(call_inputs)),
                memory: SharedMemory::default(),
                depth: 1,
            };

            let precompile: Arc<dyn arc_precompiles::subcall::SubcallPrecompile> =
                Arc::new(CallFromPrecompile);
            let result = evm
                .init_subcall(frame_input, precompile)
                .expect("init_subcall should succeed");
            assert!(
                matches!(result, ItemOrResult::Item(_)),
                "expected child frame, got immediate result"
            );

            let continuation = evm
                .subcall_continuations
                .get(&1)
                .expect("continuation should be stored at depth 1");

            let expected_overhead = abi_decode_gas(child_data.len()) + WARM_STORAGE_READ_COST;
            assert_eq!(
                continuation.init_subcall_gas_overhead,
                expected_overhead,
                "caller==target: overhead should be abi_decode ({}) + warm read \
                 ({WARM_STORAGE_READ_COST}), got {}",
                abi_decode_gas(child_data.len()),
                continuation.init_subcall_gas_overhead
            );
        }

        /// Unit test: when gas_limit is just below abi_decode + COLD_ACCOUNT_ACCESS_COST,
        /// init_subcall should OOG.
        #[test]
        fn test_call_from_oog_with_cold_account_access() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use revm_interpreter::gas::COLD_ACCOUNT_ACCESS_COST;

            let echo_code = echo_double_bytecode();
            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );

            evm.ctx_mut().journal_mut().clear();
            evm.ctx_mut()
                .journal_mut()
                .load_account(NATIVE_COIN_CONTROL_ADDRESS)
                .unwrap();

            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                ..Default::default()
            });

            let child_data: Vec<u8> = vec![0x42];
            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: ECHO_CONTRACT,
                data: child_data.clone().into(),
            }
            .abi_encode();

            // Gas is enough for ABI decode but NOT enough for ABI decode + cold access
            let insufficient_gas = abi_decode_gas(child_data.len()) + COLD_ACCOUNT_ACCESS_COST - 1;
            let call_inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit: insufficient_gas,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let frame_input = FrameInit {
                frame_input: FrameInput::Call(Box::new(call_inputs)),
                memory: SharedMemory::default(),
                depth: 1,
            };

            let precompile: Arc<dyn arc_precompiles::subcall::SubcallPrecompile> =
                Arc::new(CallFromPrecompile);
            let result = evm
                .init_subcall(frame_input, precompile)
                .expect("init_subcall should not return db error");

            match result {
                ItemOrResult::Result(FrameResult::Call(outcome)) => {
                    assert_eq!(
                        outcome.result.result,
                        InstructionResult::OutOfGas,
                        "should OOG when gas is insufficient for account access cost"
                    );
                    assert_eq!(
                        outcome.result.gas.total_gas_spent(),
                        insufficient_gas,
                        "OOG should consume all allocated gas"
                    );
                    assert!(
                        !evm.subcall_continuations.contains_key(&1),
                        "continuation should be removed after OOG"
                    );
                }
                ItemOrResult::Result(other) => {
                    panic!("expected Call result, got {other:?}");
                }
                ItemOrResult::Item(_) => {
                    panic!(
                        "expected OutOfGas when gas_limit ({insufficient_gas}) < \
                         abi_decode ({}) + cold access ({COLD_ACCOUNT_ACCESS_COST})",
                        abi_decode_gas(child_data.len())
                    );
                }
            }
        }

        /// Boundary: gas_limit == abi_decode + COLD_ACCOUNT_ACCESS_COST should succeed
        /// with child_gas_limit = 0 (child will OOG when it runs, but init_subcall itself
        /// should not reject it).
        #[test]
        fn test_call_from_exact_overhead_gas_succeeds_with_zero_child_gas() {
            use alloy_sol_types::SolCall;
            use arc_precompiles::call_from::{abi_decode_gas, ICallFrom};
            use revm_interpreter::gas::COLD_ACCOUNT_ACCESS_COST;

            let echo_code = echo_double_bytecode();
            let mut evm = setup_test_evm(
                &[(EOA, U256::from(1_000_000))],
                &[(ECHO_CONTRACT, echo_code)],
                &[WRAPPER],
            );

            evm.ctx_mut().journal_mut().clear();
            evm.ctx_mut()
                .journal_mut()
                .load_account(NATIVE_COIN_CONTROL_ADDRESS)
                .unwrap();

            evm.inner.ctx.set_tx(TxEnv {
                caller: EOA,
                ..Default::default()
            });

            let child_data: Vec<u8> = vec![0x42];
            let calldata = ICallFrom::callFromCall {
                sender: EOA,
                target: ECHO_CONTRACT,
                data: child_data.clone().into(),
            }
            .abi_encode();

            let exact_gas = abi_decode_gas(child_data.len()) + COLD_ACCOUNT_ACCESS_COST;
            let call_inputs = CallInputs {
                scheme: CallScheme::Call,
                target_address: CALL_FROM_ADDRESS,
                bytecode_address: CALL_FROM_ADDRESS,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::ZERO),
                input: CallInput::Bytes(Bytes::from(calldata)),
                gas_limit: exact_gas,
                is_static: false,
                caller: WRAPPER,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            };

            let frame_input = FrameInit {
                frame_input: FrameInput::Call(Box::new(call_inputs)),
                memory: SharedMemory::default(),
                depth: 1,
            };

            let precompile: Arc<dyn arc_precompiles::subcall::SubcallPrecompile> =
                Arc::new(CallFromPrecompile);
            let result = evm
                .init_subcall(frame_input, precompile)
                .expect("init_subcall should not return db error");

            assert!(
                matches!(result, ItemOrResult::Item(_)),
                "exact overhead gas should push a child frame, not OOG"
            );

            let continuation = evm
                .subcall_continuations
                .get(&1)
                .expect("continuation should exist at depth 1");
            assert_eq!(
                continuation.init_subcall_gas_overhead, exact_gas,
                "overhead should equal the full gas budget"
            );
        }
    }
    fn create_test_evm_with_spec(
        db: InMemoryDB,
        hardfork_flags: ArcHardforkFlags,
        spec: SpecId,
    ) -> ArcEvm<
        EthEvmContext<InMemoryDB>,
        NoOpInspector,
        EthInstructions<EthInterpreter, EthEvmContext<InMemoryDB>>,
        PrecompilesMap,
    > {
        let mut ctx = Context::new(db, spec);
        ctx.cfg.amsterdam_eip7708_disabled = true;
        let instruction = EthInstructions::new_mainnet_with_spec(spec);
        let precompiles = ArcPrecompileProvider::create_precompiles_map(&ctx, hardfork_flags);
        ArcEvm::new(
            ctx,
            NoOpInspector {},
            precompiles,
            instruction,
            false,
            hardfork_flags,
            Arc::new(SubcallRegistry::default()),
        )
    }

    #[test]
    fn test_baseline_emits_eip7708_transfer_log() {
        let db = CacheDB::new(EmptyDB::default());
        let flags = ArcHardforkFlags::default();
        let mut evm = create_test_evm(db, flags);

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let mut frame = FrameInit {
            frame_input: FrameInput::Call(call_input(
                CallScheme::Call,
                U256::from(100),
                ADDRESS_A,
                ADDRESS_B,
            )),
            memory: SharedMemory::default(),
            depth: 1,
        };

        let amount = U256::from(100);
        let result = evm.before_frame_init(&mut frame).unwrap();
        match result {
            BeforeFrameInitResult::Log(log, gas) => {
                assert!(gas > 0, "Should have SLOAD gas cost");
                assert_eq!(
                    log,
                    create_eip7708_transfer_log(ADDRESS_A, ADDRESS_B, amount),
                    "baseline should emit EIP-7708 Transfer log from system address"
                );
            }
            other => panic!(
                "Expected Log result with EIP-7708 Transfer under baseline flags, got {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_baseline_self_transfer_no_log() {
        let db = CacheDB::new(EmptyDB::default());
        let flags = ArcHardforkFlags::default();
        let mut evm = create_test_evm(db, flags);

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        // Self-transfer: from == to
        let mut frame = FrameInit {
            frame_input: FrameInput::Call(call_input(
                CallScheme::Call,
                U256::from(100),
                ADDRESS_A,
                ADDRESS_A,
            )),
            memory: SharedMemory::default(),
            depth: 1,
        };

        let result = evm.before_frame_init(&mut frame).unwrap();
        match result {
            BeforeFrameInitResult::Checked(gas) => {
                assert!(gas > 0, "Should have SLOAD gas cost");
            }
            other => panic!(
                "Expected Checked result for self-transfer under baseline flags, got {:?}",
                other
            ),
        }
    }

    /// Verifies that AMSTERDAM SpecId enables EIP-7708 (is_enabled_in returns true).
    /// Once REVM is upgraded to a version with EIP-7708 journal support, the journal's
    /// `transfer` method will emit Transfer logs when SpecId >= AMSTERDAM.
    #[test]
    fn test_amsterdam_spec_enables_eip7708() {
        // AMSTERDAM is after PRAGUE in the SpecId ordering
        assert!(
            SpecId::AMSTERDAM.is_enabled_in(SpecId::AMSTERDAM),
            "AMSTERDAM should be enabled in AMSTERDAM"
        );
        assert!(
            !SpecId::PRAGUE.is_enabled_in(SpecId::AMSTERDAM),
            "PRAGUE should NOT be enabled in AMSTERDAM (AMSTERDAM comes after PRAGUE)"
        );

        // Verify that an EVM can be created with AMSTERDAM spec (for future use)
        let db = create_db(&[(ADDRESS_A, 1000)]);
        let flags = ArcHardforkFlags::default();
        let evm = create_test_evm_with_spec(db, flags, SpecId::AMSTERDAM);
        assert_eq!(
            evm.inner.ctx.cfg.spec,
            SpecId::AMSTERDAM,
            "EVM should be configured with AMSTERDAM spec"
        );
    }

    /// Verifies that the baseline emits EIP-7708 Transfer logs regardless of SpecId.
    /// Arc self-implements EIP-7708 log emission, so PRAGUE vs AMSTERDAM doesn't matter.
    #[test]
    fn test_baseline_emits_eip7708_regardless_of_spec() {
        let db = CacheDB::new(EmptyDB::default());
        let flags = ArcHardforkFlags::default();
        let mut evm = create_test_evm_with_spec(db, flags, SpecId::PRAGUE);

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let mut frame = FrameInit {
            frame_input: FrameInput::Call(call_input(
                CallScheme::Call,
                U256::from(100),
                ADDRESS_A,
                ADDRESS_B,
            )),
            memory: SharedMemory::default(),
            depth: 1,
        };

        let amount = U256::from(100);
        let result = evm.before_frame_init(&mut frame).unwrap();
        match result {
            BeforeFrameInitResult::Log(log, _gas) => {
                assert_eq!(
                    log,
                    create_eip7708_transfer_log(ADDRESS_A, ADDRESS_B, amount),
                    "baseline + PRAGUE should emit EIP-7708 Transfer log"
                );
            }
            other => {
                panic!("Expected Log result with EIP-7708 Transfer under PRAGUE, got {other:?}")
            }
        }
    }

    /// CALL with value to Address::ZERO should revert.
    #[test]
    fn test_baseline_call_to_zero_address_reverts() {
        let db = CacheDB::new(EmptyDB::default());
        let flags = ArcHardforkFlags::default();
        let mut evm = create_test_evm(db, flags);

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let mut frame = FrameInit {
            frame_input: FrameInput::Call(call_input(
                CallScheme::Call,
                U256::from(100),
                ADDRESS_A,
                Address::ZERO,
            )),
            memory: SharedMemory::default(),
            depth: 1,
        };

        let result = evm.before_frame_init(&mut frame).unwrap();
        assert!(
            matches!(result, BeforeFrameInitResult::Reverted(_)),
            "baseline should revert CALL with value to zero address, got {:?}",
            result,
        );
    }

    /// CALL from Address::ZERO with value should revert.
    #[test]
    fn test_baseline_call_from_zero_address_reverts() {
        let db = CacheDB::new(EmptyDB::default());
        let flags = ArcHardforkFlags::default();
        let mut evm = create_test_evm(db, flags);

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();

        let mut frame = FrameInit {
            frame_input: FrameInput::Call(call_input(
                CallScheme::Call,
                U256::from(100),
                Address::ZERO,
                ADDRESS_B,
            )),
            memory: SharedMemory::default(),
            depth: 1,
        };

        let result = evm.before_frame_init(&mut frame).unwrap();
        assert!(
            matches!(result, BeforeFrameInitResult::Reverted(_)),
            "baseline should revert CALL with value from zero address, got {:?}",
            result,
        );
    }

    /// Regression test for phantom EIP-7708 logs:
    /// an inner value-transferring CALL that reverts must not leave a Transfer log behind.
    #[test]
    fn test_zero5_reverted_call_with_value_emits_no_eip7708_log() {
        use arc_execution_config::{chainspec::localdev_with_hardforks, hardforks::ArcHardfork};
        use revm_primitives::TxKind;

        let chain_spec = localdev_with_hardforks(&[
            (ArcHardfork::Zero3, ForkCondition::Block(0)),
            (ArcHardfork::Zero4, ForkCondition::Block(0)),
            (ArcHardfork::Zero5, ForkCondition::Block(0)),
        ]);
        let sender = Address::repeat_byte(0x11);
        let caller_contract = Address::repeat_byte(0x22);
        let reverting_contract = Address::repeat_byte(0x33);
        let amount = U256::from(100);

        // Runtime bytecode: PUSH1 0x00 PUSH1 0x00 REVERT
        let revert_runtime: Bytes = vec![0x60, 0x00, 0x60, 0x00, 0xfd].into();
        let caller_runtime = call_with_value_bytecode(reverting_contract, amount);

        let mut db = create_db(&[(sender, 1000)]);
        db.insert_account_info(
            caller_contract,
            revm::state::AccountInfo {
                balance: U256::from(1000),
                nonce: 1,
                code_hash: keccak256(caller_runtime.bytecode()),
                code: Some(caller_runtime),
                account_id: None,
            },
        );
        db.insert_account_info(
            reverting_contract,
            revm::state::AccountInfo {
                balance: U256::ZERO,
                nonce: 1,
                code_hash: keccak256(&revert_runtime),
                code: Some(Bytecode::new_raw(revert_runtime)),
                account_id: None,
            },
        );

        let mut evm = create_arc_evm(chain_spec.clone(), db);
        let tx = TxEnv {
            caller: sender,
            kind: TxKind::Call(caller_contract),
            value: U256::ZERO,
            gas_limit: 100_000,
            gas_price: 0,
            chain_id: Some(chain_spec.chain_id()),
            ..Default::default()
        };

        let result = evm.transact_one(tx).expect("nested CALL should execute");
        assert!(
            result.is_success(),
            "Outer transaction should succeed; only the inner CALL should revert, got {:?}",
            result
        );
        assert_eq!(
            result.logs().len(),
            0,
            "Reverted inner CALL with value must not leave an EIP-7708 Transfer log behind"
        );
    }

    /// Regression test for phantom EIP-7708 logs:
    /// an inner CREATE with endowment whose initcode reverts must not leave a Transfer log behind.
    #[test]
    fn test_zero5_reverted_create_with_value_emits_no_eip7708_log() {
        use arc_execution_config::{chainspec::localdev_with_hardforks, hardforks::ArcHardfork};
        use revm_primitives::TxKind;

        let chain_spec = localdev_with_hardforks(&[
            (ArcHardfork::Zero3, ForkCondition::Block(0)),
            (ArcHardfork::Zero4, ForkCondition::Block(0)),
            (ArcHardfork::Zero5, ForkCondition::Block(0)),
        ]);
        let sender = Address::repeat_byte(0x33);
        let factory_contract = Address::repeat_byte(0x44);
        let amount = U256::from(100);

        // Initcode: PUSH1 0x00 PUSH1 0x00 REVERT
        let revert_initcode = vec![0x60, 0x00, 0x60, 0x00, 0xfd];
        let factory_runtime = create_with_value_bytecode(&revert_initcode, amount);

        let mut db = create_db(&[(sender, 1000)]);
        db.insert_account_info(
            factory_contract,
            revm::state::AccountInfo {
                balance: U256::from(1000),
                nonce: 1,
                code_hash: keccak256(factory_runtime.bytecode()),
                code: Some(factory_runtime),
                account_id: None,
            },
        );
        let mut evm = create_arc_evm(chain_spec.clone(), db);
        let tx = TxEnv {
            caller: sender,
            kind: TxKind::Call(factory_contract),
            value: U256::ZERO,
            gas_limit: 120_000,
            gas_price: 0,
            chain_id: Some(chain_spec.chain_id()),
            ..Default::default()
        };

        let result = evm.transact_one(tx).expect("nested CREATE should execute");
        assert!(
            result.is_success(),
            "Outer transaction should succeed; only the inner CREATE should revert, got {:?}",
            result
        );
        assert_eq!(
            result.logs().len(),
            0,
            "Reverted inner CREATE with value must not leave an EIP-7708 Transfer log behind"
        );
    }

    /// Zero5: EIP-7708 Transfer log must precede precompile logs in the journal.
    ///
    /// When a CALL with value targets a precompile that emits its own logs, the
    /// EIP-7708 Transfer log from the value transfer must appear before any logs
    /// produced by the precompile execution.
    #[test]
    fn test_zero5_transfer_log_precedes_precompile_log() {
        use alloy_primitives::{Log as PrimLog, LogData};
        use reth_evm::precompiles::DynPrecompile;
        use revm::handler::SYSTEM_ADDRESS;
        use revm::precompile::{PrecompileId, PrecompileOutput};

        // A distinctive address for the mock precompile, not overlapping with real ones.
        const MOCK_PRECOMPILE: Address = address!("ff00000000000000000000000000000000000099");

        // A distinctive log address so we can tell precompile logs from transfer logs.
        const MOCK_LOG_ADDRESS: Address = address!("aa00000000000000000000000000000000000001");

        // Build a PrecompilesMap that includes the mock precompile.
        let spec = SpecId::PRAGUE;
        let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero5]);
        let ctx = EthEvmContext::new(InMemoryDB::default(), spec);
        let mut precompile_map = ArcPrecompileProvider::create_precompiles_map(&ctx, flags);
        precompile_map.set_precompile_lookup(move |address: &Address| {
            if *address == MOCK_PRECOMPILE {
                Some(DynPrecompile::new_stateful(
                    PrecompileId::Custom("MOCK_LOG_EMITTER".into()),
                    move |mut input| {
                        // Emit a log via the journal so it appears in the journal log list.
                        input.internals.log(PrimLog {
                            address: MOCK_LOG_ADDRESS,
                            data: LogData::new_unchecked(vec![], Bytes::new()),
                        });
                        Ok(PrecompileOutput::new(0, Bytes::new(), 0))
                    },
                ))
            } else {
                None
            }
        });

        // Build the ArcEvm with our custom precompile map.
        let db = create_db(&[(ADDRESS_A, 10_000)]);
        let mut evm = create_test_evm_with_precompiles(db, flags, precompile_map);

        // Warm-load accounts so journal state is populated for transfer_loaded.
        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();
        evm.ctx_mut().journal_mut().load_account(ADDRESS_A).unwrap();
        evm.ctx_mut()
            .journal_mut()
            .load_account(MOCK_PRECOMPILE)
            .unwrap();

        // CALL with value from ADDRESS_A to MOCK_PRECOMPILE.
        // bytecode_address must equal the precompile address so PrecompilesMap::run finds it.
        let frame = FrameInit {
            frame_input: FrameInput::Call(Box::new(CallInputs {
                scheme: CallScheme::Call,
                target_address: MOCK_PRECOMPILE,
                bytecode_address: MOCK_PRECOMPILE,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::from(100)),
                input: CallInput::Bytes(Bytes::new()),
                gas_limit: 500_000,
                is_static: false,
                caller: ADDRESS_A,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            })),
            memory: SharedMemory::default(),
            depth: 1,
        };

        // Record the log count before frame_init.
        let logs_before = evm.ctx().journal().logs().len();

        let result = evm.frame_init(frame);
        assert!(result.is_ok(), "frame_init should succeed");

        let ctx = evm.ctx();
        let logs = ctx.journal().logs();
        let new_logs = &logs[logs_before..];

        assert!(
            new_logs.len() >= 2,
            "Expected at least 2 logs (transfer + precompile), got {}",
            new_logs.len()
        );

        // First log must be the EIP-7708 Transfer log from the value transfer.
        assert_eq!(
            new_logs[0].address, SYSTEM_ADDRESS,
            "First log should be the EIP-7708 Transfer log from system address, got {:?}",
            new_logs[0].address
        );

        // Second log must be the mock precompile's log.
        assert_eq!(
            new_logs[1].address, MOCK_LOG_ADDRESS,
            "Second log should be the mock precompile log, got {:?}",
            new_logs[1].address
        );
    }

    /// Regression test: a CALL with value to a precompile that reverts must roll back
    /// the EIP-7708 Transfer log via Arc's checkpoint_revert (the precompile path at
    /// line 507, distinct from the non-precompile path tested by
    /// `test_zero5_reverted_call_with_value_emits_no_eip7708_log`).
    #[test]
    fn test_zero5_reverted_precompile_call_with_value_emits_no_eip7708_log() {
        use reth_evm::precompiles::DynPrecompile;
        use revm::precompile::{PrecompileId, PrecompileOutput};

        const MOCK_PRECOMPILE: Address = address!("ff00000000000000000000000000000000000099");

        let spec = SpecId::PRAGUE;
        let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero5]);
        let ctx = EthEvmContext::new(InMemoryDB::default(), spec);
        let mut precompile_map = ArcPrecompileProvider::create_precompiles_map(&ctx, flags);
        precompile_map.set_precompile_lookup(move |address: &Address| {
            if *address == MOCK_PRECOMPILE {
                Some(DynPrecompile::new_stateful(
                    PrecompileId::Custom("MOCK_REVERTER".into()),
                    // revm 38: `PrecompileError` is `Fatal`-only (propagates as
                    // EVMError::Custom). To simulate a revert, return Ok with a
                    // Revert-status output.
                    move |_input| Ok(PrecompileOutput::revert(0, Bytes::new(), 0)),
                ))
            } else {
                None
            }
        });

        let db = create_db(&[(ADDRESS_A, 10_000)]);
        let mut evm = create_test_evm_with_precompiles(db, flags, precompile_map);

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();
        evm.ctx_mut().journal_mut().load_account(ADDRESS_A).unwrap();
        evm.ctx_mut()
            .journal_mut()
            .load_account(MOCK_PRECOMPILE)
            .unwrap();

        let logs_before = evm.ctx().journal().logs().len();

        let frame = FrameInit {
            frame_input: FrameInput::Call(Box::new(CallInputs {
                scheme: CallScheme::Call,
                target_address: MOCK_PRECOMPILE,
                bytecode_address: MOCK_PRECOMPILE,
                known_bytecode: (
                    revm_primitives::B256::ZERO,
                    revm::bytecode::Bytecode::default(),
                ),
                value: CallValue::Transfer(U256::from(100)),
                input: CallInput::Bytes(Bytes::new()),
                gas_limit: 500_000,
                is_static: false,
                caller: ADDRESS_A,
                return_memory_offset: 0..0,
                reservoir: 0,
                charged_new_account_state_gas: false,
            })),
            memory: SharedMemory::default(),
            depth: 1,
        };

        let result = evm.frame_init(frame);
        assert!(
            result.is_ok(),
            "frame_init should succeed (precompile failure is a Result, not an Err)"
        );

        let ctx = evm.ctx();
        let new_logs = &ctx.journal().logs()[logs_before..];
        assert_eq!(
            new_logs.len(),
            0,
            "Reverting precompile CALL with value must not leave an EIP-7708 Transfer log behind, got {} logs",
            new_logs.len()
        );
    }

    /// ----- Revm upgrade checklist -----
    /// Guard against silent drift when upgrading revm. If this test fails, the revm
    /// dependency version has changed and the forked/mirrored functions below must be
    /// reviewed for upstream behavioral changes:
    ///
    /// 1. [`ArcEvm::inspect_frame_init_impl`] + [`ArcEvm::frame_start_with_trace`] in
    ///    `crates/evm/src/evm.rs`
    ///    — mirrors `InspectorEvmTr::inspect_frame_init` from `revm-inspector`
    ///
    /// 2. [`init_frame`] in `crates/evm/src/evm.rs`
    ///    — mirrors `Evm::frame_init` from `revm-handler` (borrow-split variant)
    ///    — see [`revm::handler::EvmTr::frame_init`]
    ///
    /// 3. `arc_network_selfdestruct` in `crates/evm/src/opcode.rs`
    ///    — forked from `revm/crates/interpreter/src/instructions/host.rs` (SELFDESTRUCT)
    ///    — <https://github.com/bluealloy/revm/blob/v97/crates/interpreter/src/instructions/host.rs#L387>
    ///
    /// 4. `istanbul_sstore_cost` logic in `crates/precompiles/src/helpers.rs`
    ///    — mirrors revm's `istanbul_sstore_cost` gas calculation
    #[test]
    fn revm_version_check() {
        const EXPECTED_REVM_VERSION: &str = "43.0.3";
        let workspace_toml = include_str!("../../../Cargo.toml");
        let expected = format!("revm = {{ version = \"{EXPECTED_REVM_VERSION}\"");
        assert!(
            workspace_toml.contains(&expected),
            "revm version has changed from {EXPECTED_REVM_VERSION}. \
             Review all forked/mirrored revm functions listed in this test's doc comment."
        );
    }
}

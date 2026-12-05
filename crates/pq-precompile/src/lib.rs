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

use alloy_primitives::{address, Address, Bytes};
use alloy_sol_types::{sol, SolCall, SolValue};
use arc_execution_config::hardforks::{ArcHardfork, ArcHardforkFlags};
use arc_shared::precompile::abi_decode_raw_borrowed;
use revm::precompile::{PrecompileError, PrecompileHalt, PrecompileOutput};
use revm_interpreter::gas::KECCAK256WORD;
use revm_interpreter::Gas;
use slh_dsa::{signature::Verifier, Sha2_128s, Signature, VerifyingKey as SlhDsaVerifyingKey};

/// PQ precompile address — SLH-DSA-SHA2-128s signature verifier (Zero6-gated).
pub const PQ_ADDRESS: Address = address!("1800000000000000000000000000000000000004");

/// Base gas for SLH-DSA-SHA2-128s verification.
///
/// Conservative relative to the SHA-256 precompile's per-word work anchor. See
/// `crates/precompiles/benches/pq.rs` for the benchmark context comparing this
/// price against SLH-DSA-SHA2-128s verification and 64-byte SHA-256 / KECCAK256
/// work.
pub const VERIFY_BASE_GAS: u64 = 230_000;

/// Dynamic gas cost per 32-byte word of message input.
///
/// SLH-DSA-SHA2-128s hashes the message once via `H_msg` (SHA-256 + MGF1).
/// This is comparable to KECCAK256, so we use the same per-word rate.
pub const GAS_PER_MSG_WORD: u64 = KECCAK256WORD;

pub const EARLY_REVERT_GAS: u64 = 200;
const VK_LEN: usize = 32;
const SIG_LEN: usize = 7856;

sol! {
    /// Experimental PQ Signature Verifier precompile interface.
    interface IPQ {
        /// Verify an SLH-DSA-SHA2-128s signature.
        ///
        /// Since PQ signatures are still very new, we recommend not to solely
        /// rely on them for authentication, but pair them with classical
        /// signatures.
        ///
        /// Gas cost: 230,000 base + 6 per 32-byte word of message (same as KECCAK256).
        /// From Zero9, a `vk` or `sig` of the wrong length reverts for 200 gas instead.
        function verifySlhDsaSha2128s(bytes calldata vk, bytes calldata message, bytes calldata sig) external returns (bool isValid);
    }
}

fn revert_message_to_bytes(msg: &str) -> Bytes {
    const REVERT_SELECTOR: [u8; 4] = [0x08, 0xc3, 0x79, 0xa0];
    let encoded = msg.abi_encode();
    let mut result = Vec::with_capacity(REVERT_SELECTOR.len().saturating_add(encoded.len()));
    result.extend_from_slice(&REVERT_SELECTOR);
    result.extend_from_slice(&encoded);
    Bytes::from(result)
}

fn early_revert(
    gas_counter: &mut Gas,
    reservoir: u64,
    msg: &str,
) -> Result<PrecompileOutput, PrecompileError> {
    if !gas_counter.record_regular_cost(EARLY_REVERT_GAS) {
        return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, reservoir));
    }
    Ok(PrecompileOutput::revert(
        gas_counter.used(),
        revert_message_to_bytes(msg),
        reservoir,
    ))
}

/// Gas for hashing `msg_len` message bytes, one KECCAK256-rate charge per 32-byte word.
///
/// `GAS_PER_MSG_WORD` (6) < 32, so `div_ceil(32) * GAS_PER_MSG_WORD` cannot exceed `u64::MAX`.
#[allow(clippy::arithmetic_side_effects)]
fn msg_word_gas(msg_len: usize) -> u64 {
    (msg_len as u64).div_ceil(32) * GAS_PER_MSG_WORD
}

/// Checks that `vk` and `sig` have the lengths SLH-DSA-SHA2-128s expects. On a mismatch,
/// returns the revert message.
fn ensure_args_length_matches(vk: &[u8], sig: &[u8]) -> Result<(), &'static str> {
    if vk.len() != VK_LEN {
        Err("Invalid verifying key length")
    } else if sig.len() != SIG_LEN {
        Err("Invalid signature length")
    } else {
        Ok(())
    }
}

/// Executes the PQ (SLH-DSA-SHA2-128s) precompile.
///
/// Early-path failures (short input, wrong selector, ABI decode error) charge a 200-gas
/// penalty and return OOG if the caller has insufficient gas — preventing free probing.
/// From Zero9, a `vk` or `sig` of the wrong length is an early-path failure too. Both lengths
/// come from the ABI head, so checking them before the base gas is O(1).
///
/// The byte arguments are never copied out of the input. [`abi_decode_raw_borrowed`]
/// returns slices that borrow from `data`, and the length checks, key and signature
/// parsing, and verification all read those slices directly. Base and message gas are
/// reserved before anything beyond the O(1) decode happens, so the work a call performs is
/// bounded by the gas it pays.
///
/// This is observably identical to the original `abi_decode_raw_validate` path: the
/// borrowed decode accepts the same inputs, and only skips the copy into owned `Bytes`, so
/// every downstream consumer sees the same bytes either way.
pub fn run_pq_precompile(
    gas: u64,
    data: &[u8],
    reservoir: u64,
    hardfork_flags: ArcHardforkFlags,
) -> Result<PrecompileOutput, PrecompileError> {
    let mut gas_counter = Gas::new(gas);

    if data.len() < 4 {
        return early_revert(&mut gas_counter, reservoir, "Input too short");
    }

    let selector = [data[0], data[1], data[2], data[3]];
    if selector != IPQ::verifySlhDsaSha2128sCall::SELECTOR {
        return early_revert(&mut gas_counter, reservoir, "Invalid selector");
    }

    // Reads the offset and length words and bounds-checks them against the body. O(1)
    // regardless of input size. These slices are the only form the arguments ever take.
    let (vk, message, sig) =
        match abi_decode_raw_borrowed::<IPQ::verifySlhDsaSha2128sCall>(&data[4..]) {
            Ok(args) => args,
            Err(_) => return early_revert(&mut gas_counter, reservoir, "Execution reverted"),
        };

    let zero9_active = hardfork_flags.is_active(ArcHardfork::Zero9);
    if zero9_active {
        if let Err(msg) = ensure_args_length_matches(vk, sig) {
            return early_revert(&mut gas_counter, reservoir, msg);
        }
    }

    if !gas_counter.record_regular_cost(VERIFY_BASE_GAS) {
        return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, reservoir));
    }

    if !gas_counter.record_regular_cost(msg_word_gas(message.len())) {
        return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, reservoir));
    }

    // Pre-Zero9 order, kept so historical gas accounting does not change.
    if !zero9_active {
        if let Err(msg) = ensure_args_length_matches(vk, sig) {
            return Ok(PrecompileOutput::revert(
                gas_counter.used(),
                revert_message_to_bytes(msg),
                reservoir,
            ));
        }
    }

    let verifying_key = match SlhDsaVerifyingKey::<Sha2_128s>::try_from(vk) {
        Ok(vk) => vk,
        Err(_) => {
            return Ok(PrecompileOutput::revert(
                gas_counter.used(),
                revert_message_to_bytes("Failed to parse verifying key"),
                reservoir,
            ));
        }
    };
    let signature = match Signature::<Sha2_128s>::try_from(sig) {
        Ok(sig) => sig,
        Err(_) => {
            return Ok(PrecompileOutput::revert(
                gas_counter.used(),
                revert_message_to_bytes("Failed to parse signature"),
                reservoir,
            ));
        }
    };

    let is_valid = verifying_key.verify(message, &signature).is_ok();
    Ok(PrecompileOutput::new(
        gas_counter.used(),
        is_valid.abi_encode().into(),
        reservoir,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        early_revert, msg_word_gas, revert_message_to_bytes, run_pq_precompile, EARLY_REVERT_GAS,
        GAS_PER_MSG_WORD, IPQ, SIG_LEN, VERIFY_BASE_GAS, VK_LEN,
    };
    use alloy_primitives::U256;
    use alloy_sol_types::{SolCall, SolValue};
    use arc_execution_config::hardforks::{ArcHardfork, ArcHardforkFlags};
    use proptest::prelude::*;
    use revm::precompile::{PrecompileError, PrecompileHalt, PrecompileOutput};
    use revm_interpreter::Gas;
    use slh_dsa::{
        signature::{Keypair, Signer, Verifier},
        Sha2_128s, Signature, SigningKey, VerifyingKey as SlhDsaVerifyingKey,
    };
    use std::sync::LazyLock;

    arc_shared::install_counting_allocator!();

    fn make_keypair() -> SigningKey<Sha2_128s> {
        SigningKey::<Sha2_128s>::slh_keygen_internal(&[1u8; 16], &[2u8; 16], &[3u8; 16])
    }

    fn encode_call(vk: &[u8], message: &[u8], sig: &[u8]) -> Vec<u8> {
        IPQ::verifySlhDsaSha2128sCall {
            vk: vk.to_vec().into(),
            message: message.to_vec().into(),
            sig: sig.to_vec().into(),
        }
        .abi_encode()
    }

    fn decode_bool(output: &PrecompileOutput) -> bool {
        bool::abi_decode(&output.bytes).expect("output should be ABI-encoded bool")
    }

    fn pre_zero9() -> ArcHardforkFlags {
        ArcHardforkFlags::default()
    }

    fn zero9() -> ArcHardforkFlags {
        ArcHardforkFlags::with(&[ArcHardfork::Zero9])
    }

    /// Flags on both sides of Zero9, for tests whose outcome must not depend on it.
    fn both_sides_of_zero9() -> [ArcHardforkFlags; 2] {
        [pre_zero9(), zero9()]
    }

    #[test]
    fn valid_signature_returns_true() {
        let sk = make_keypair();
        let vk = sk.verifying_key();
        let msg = b"hello pq world";
        let sig = sk.sign(msg);

        let calldata = encode_call(&vk.to_bytes(), msg, &sig.to_bytes());
        for hardfork_flags in both_sides_of_zero9() {
            let output =
                run_pq_precompile(u64::MAX, &calldata, 0, hardfork_flags).expect("should not fail");
            assert!(output.is_success());
            assert!(decode_bool(&output));
        }
    }

    #[test]
    fn invalid_signature_returns_false() {
        let sk = make_keypair();
        let vk = sk.verifying_key();
        let sig = sk.sign(b"other message");

        let calldata = encode_call(&vk.to_bytes(), b"wrong message", &sig.to_bytes());
        for hardfork_flags in both_sides_of_zero9() {
            let output =
                run_pq_precompile(u64::MAX, &calldata, 0, hardfork_flags).expect("should not fail");
            assert!(output.is_success());
            assert!(!decode_bool(&output));
        }
    }

    #[test]
    fn short_input_early_revert_charges_penalty() {
        for hardfork_flags in both_sides_of_zero9() {
            let output = run_pq_precompile(u64::MAX, &[0x01, 0x02], 0, hardfork_flags)
                .expect("should be Ok(revert), not Err");
            assert!(output.is_revert());
            assert_eq!(output.gas_used, EARLY_REVERT_GAS);
        }
    }

    #[test]
    fn oog_on_early_revert_when_gas_below_penalty() {
        for hardfork_flags in both_sides_of_zero9() {
            let output = run_pq_precompile(EARLY_REVERT_GAS - 1, &[0x01, 0x02], 0, hardfork_flags)
                .expect("should be Ok(halt), not Err");
            assert!(output.is_halt());
        }
    }

    #[test]
    fn wrong_selector_early_revert_charges_penalty() {
        let calldata = [0x00u8, 0x00, 0x00, 0x00];
        for hardfork_flags in both_sides_of_zero9() {
            let output = run_pq_precompile(u64::MAX, &calldata, 0, hardfork_flags)
                .expect("should be Ok(revert)");
            assert!(output.is_revert());
            assert_eq!(output.gas_used, EARLY_REVERT_GAS);
        }
    }

    #[test]
    fn malformed_abi_payload_early_revert_charges_penalty() {
        let mut calldata = IPQ::verifySlhDsaSha2128sCall::SELECTOR.to_vec();
        calldata.extend_from_slice(&[0x00u8, 0x01]); // too short to ABI-decode
        for hardfork_flags in both_sides_of_zero9() {
            let output = run_pq_precompile(u64::MAX, &calldata, 0, hardfork_flags)
                .expect("should be Ok(revert)");
            assert!(output.is_revert());
            assert_eq!(output.gas_used, EARLY_REVERT_GAS);
        }
    }

    #[test]
    fn pq_selector_only_input_charges_abi_decode_penalty() {
        // Exactly the 4-byte selector — passes the length and selector gates but
        // ABI-decoding the empty body fails, charging the penalty.
        let calldata = IPQ::verifySlhDsaSha2128sCall::SELECTOR.to_vec();
        for hardfork_flags in both_sides_of_zero9() {
            let output = run_pq_precompile(u64::MAX, &calldata, 0, hardfork_flags)
                .expect("should be Ok(revert)");
            assert!(output.is_revert());
            assert_eq!(output.gas_used, EARLY_REVERT_GAS);
        }
    }

    #[test]
    fn oog_on_base_gas_returns_halt() {
        // Valid calldata structure but gas just below VERIFY_BASE_GAS — fails at base gas charge.
        let calldata = encode_call(&[0u8; VK_LEN], &[], &[0u8; SIG_LEN]);
        for hardfork_flags in both_sides_of_zero9() {
            let output = run_pq_precompile(VERIFY_BASE_GAS - 1, &calldata, 0, hardfork_flags)
                .expect("should be Ok(halt), not Err");
            assert!(output.is_halt());
        }
    }

    #[test]
    fn vk_wrong_length_reverts_after_base_gas() {
        let calldata = encode_call(&[0u8; 16], &[], &[0u8; SIG_LEN]);
        let output = run_pq_precompile(u64::MAX, &calldata, 0, pre_zero9())
            .expect("should be Ok(revert), not Err");
        assert!(output.is_revert());
        assert_eq!(output.gas_used, VERIFY_BASE_GAS);
        assert_eq!(
            output.bytes,
            revert_message_to_bytes("Invalid verifying key length")
        );
    }

    #[test]
    fn sig_wrong_length_reverts_after_base_gas() {
        let calldata = encode_call(&[0u8; VK_LEN], &[], &[0u8; 100]);
        let output = run_pq_precompile(u64::MAX, &calldata, 0, pre_zero9())
            .expect("should be Ok(revert), not Err");
        assert!(output.is_revert());
        assert_eq!(output.gas_used, VERIFY_BASE_GAS);
        assert_eq!(
            output.bytes,
            revert_message_to_bytes("Invalid signature length")
        );
    }

    #[test]
    fn vk_wrong_length_reverts_at_early_penalty_from_zero9() {
        let calldata = encode_call(&[0u8; 16], &[], &[0u8; SIG_LEN]);
        let output = run_pq_precompile(u64::MAX, &calldata, 0, zero9())
            .expect("should be Ok(revert), not Err");
        assert!(output.is_revert());
        assert_eq!(output.gas_used, EARLY_REVERT_GAS);
        assert_eq!(
            output.bytes,
            revert_message_to_bytes("Invalid verifying key length")
        );
    }

    #[test]
    fn sig_wrong_length_reverts_at_early_penalty_from_zero9() {
        let calldata = encode_call(&[0u8; VK_LEN], &[], &[0u8; 100]);
        let output = run_pq_precompile(u64::MAX, &calldata, 0, zero9())
            .expect("should be Ok(revert), not Err");
        assert!(output.is_revert());
        assert_eq!(output.gas_used, EARLY_REVERT_GAS);
        assert_eq!(
            output.bytes,
            revert_message_to_bytes("Invalid signature length")
        );
    }

    /// From Zero9, a wrong length is reported before the message is priced, so the message size
    /// no longer affects the gas a wrong-length call pays.
    #[test]
    fn wrong_length_with_large_message_skips_message_gas_from_zero9() {
        let message = vec![0u8; 64 << 10];
        let calldata = encode_call(&[0u8; 16], &message, &[0u8; SIG_LEN]);

        let pre_fork = run_pq_precompile(u64::MAX, &calldata, 0, pre_zero9()).expect("Ok(revert)");
        assert!(pre_fork.is_revert());
        assert_eq!(
            pre_fork.gas_used,
            VERIFY_BASE_GAS.saturating_add(msg_word_gas(message.len()))
        );

        let post_fork = run_pq_precompile(u64::MAX, &calldata, 0, zero9()).expect("Ok(revert)");
        assert!(post_fork.is_revert());
        assert_eq!(post_fork.gas_used, EARLY_REVERT_GAS);
    }

    /// With gas for the penalty but not the base, a wrong length halts before Zero9 and
    /// reverts from Zero9.
    #[test]
    fn wrong_length_below_base_gas_reverts_only_from_zero9() {
        let calldata = encode_call(&[0u8; VK_LEN], &[], &[0u8; 100]);
        let gas = VERIFY_BASE_GAS - 1;

        let pre_fork = run_pq_precompile(gas, &calldata, 0, pre_zero9()).expect("Ok(halt)");
        assert_eq!(pre_fork.halt_reason(), Some(&PrecompileHalt::OutOfGas));

        let post_fork = run_pq_precompile(gas, &calldata, 0, zero9()).expect("Ok(revert)");
        assert!(post_fork.is_revert());
        assert_eq!(post_fork.gas_used, EARLY_REVERT_GAS);
    }

    #[test]
    fn wrong_length_below_early_penalty_halts_from_zero9() {
        let calldata = encode_call(&[0u8; VK_LEN], &[], &[0u8; 100]);
        let output =
            run_pq_precompile(EARLY_REVERT_GAS - 1, &calldata, 0, zero9()).expect("Ok(halt)");
        assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));
    }

    #[test]
    fn gas_consumed_matches_formula_for_valid_call() {
        let sk = make_keypair();
        let vk = sk.verifying_key();
        let msg = [0u8; 64]; // 2 words
        let sig = sk.sign(&msg);

        let calldata = encode_call(&vk.to_bytes(), &msg, &sig.to_bytes());
        // 2 words * GAS_PER_MSG_WORD
        #[allow(clippy::arithmetic_side_effects)]
        let expected = VERIFY_BASE_GAS + 2 * GAS_PER_MSG_WORD;
        for hardfork_flags in both_sides_of_zero9() {
            let output =
                run_pq_precompile(u64::MAX, &calldata, 0, hardfork_flags).expect("should not fail");
            assert_eq!(output.gas_used, expected);
        }
    }

    // --- The byte arguments are never copied: allocation is bounded independent of input size ---

    /// Calldata whose three dynamic offsets all point at the same `shared_len`-byte array, so the
    /// three arguments together span three times the body. The ABI decoder accepts it; `vk` and
    /// `sig` then fail their length checks, but only after base and message gas have been charged.
    fn aliased_calldata(shared_len: usize) -> Vec<u8> {
        let mut calldata = IPQ::verifySlhDsaSha2128sCall::SELECTOR.to_vec();
        for _ in 0..3 {
            calldata.extend_from_slice(&U256::from(0x60).to_be_bytes::<32>());
        }
        calldata.extend_from_slice(&U256::from(shared_len).to_be_bytes::<32>());
        let padded_len = shared_len.div_ceil(32).saturating_mul(32);
        calldata.resize(calldata.len().saturating_add(padded_len), 0);
        calldata
    }

    #[test]
    fn zero_gas_aliased_input_halts_out_of_gas() {
        let calldata = aliased_calldata(1 << 20);
        for hardfork_flags in both_sides_of_zero9() {
            let output = run_pq_precompile(0, &calldata, 0, hardfork_flags).expect("Ok(halt)");
            assert!(output.is_halt());
            assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));
        }
    }

    #[test]
    fn underfunded_aliased_input_below_base_gas_halts_out_of_gas() {
        let calldata = aliased_calldata(1 << 20);
        let output =
            run_pq_precompile(VERIFY_BASE_GAS.saturating_sub(1), &calldata, 0, pre_zero9())
                .expect("Ok(halt)");
        assert!(output.is_halt());
        assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));
    }

    /// Number of calls made by the allocation tests. With a 1 MiB aliased body, copying the
    /// three byte arguments would cost 3 MiB per call, 192 MiB in total.
    const ALLOC_ITERATIONS: usize = 64;
    /// Allocation ceiling for [`ALLOC_ITERATIONS`] calls (16 MiB), an order of magnitude below the
    /// copying figure.
    const MAX_ALLOCATED_BYTES: usize = 16 << 20;

    /// Bytes allocated by [`ALLOC_ITERATIONS`] calls of `calldata` at `gas`.
    fn bytes_allocated_by_calls(
        gas: u64,
        calldata: &[u8],
        hardfork_flags: ArcHardforkFlags,
    ) -> usize {
        arc_shared::alloc_counter::bytes_allocated_by(|| {
            for _ in 0..ALLOC_ITERATIONS {
                run_pq_precompile(gas, calldata, 0, hardfork_flags)
                    .expect("pq precompile never returns Err");
            }
        })
    }

    /// An underfunded call must not copy the byte arguments: it halts at the first gas charge
    /// having done nothing but the O(1) tokenize.
    #[test]
    fn underfunded_aliased_input_is_not_copied() {
        let calldata = aliased_calldata(1 << 20);
        for hardfork_flags in both_sides_of_zero9() {
            assert!(run_pq_precompile(0, &calldata, 0, hardfork_flags)
                .expect("Ok(halt)")
                .is_halt());

            let allocated = bytes_allocated_by_calls(0, &calldata, hardfork_flags);
            assert!(
                allocated < MAX_ALLOCATED_BYTES,
                "underfunded calls allocated {allocated} bytes under {hardfork_flags:?}; the byte \
                 arguments are being copied before gas is reserved"
            );
        }
    }

    /// A funded call must not copy the byte arguments either: the length checks, parsing,
    /// and verification read the borrowed slices directly. The aliased body fails the `vk`
    /// length check, which under a copying implementation happens only after 3 MiB has been
    /// materialized per call.
    #[test]
    fn funded_aliased_input_is_not_copied() {
        let calldata = aliased_calldata(1 << 20);
        for hardfork_flags in both_sides_of_zero9() {
            assert!(run_pq_precompile(u64::MAX, &calldata, 0, hardfork_flags)
                .expect("Ok(revert)")
                .is_revert());

            let allocated = bytes_allocated_by_calls(u64::MAX, &calldata, hardfork_flags);
            assert!(
                allocated < MAX_ALLOCATED_BYTES,
                "funded calls allocated {allocated} bytes under {hardfork_flags:?}; the byte \
                 arguments are being copied out of the input"
            );
        }
    }

    /// The original ordering (decode, then charge), kept verbatim as the reference for the
    /// differential test. This is the consensus-safety proof for shipping the reordering
    /// without a hardfork: for every `(gas, input, reservoir)` the two must be equal before
    /// Zero9.
    #[allow(clippy::arithmetic_side_effects)]
    fn legacy_run_pq_precompile(
        gas: u64,
        data: &[u8],
        reservoir: u64,
    ) -> Result<PrecompileOutput, PrecompileError> {
        let mut gas_counter = Gas::new(gas);

        if data.len() < 4 {
            return early_revert(&mut gas_counter, reservoir, "Input too short");
        }

        let selector = [data[0], data[1], data[2], data[3]];
        if selector != IPQ::verifySlhDsaSha2128sCall::SELECTOR {
            return early_revert(&mut gas_counter, reservoir, "Invalid selector");
        }

        let args = match IPQ::verifySlhDsaSha2128sCall::abi_decode_raw_validate(&data[4..]) {
            Ok(args) => args,
            Err(_) => return early_revert(&mut gas_counter, reservoir, "Execution reverted"),
        };

        if !gas_counter.record_regular_cost(VERIFY_BASE_GAS) {
            return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, reservoir));
        }

        let msg_word_gas = (args.message.len() as u64).div_ceil(32) * GAS_PER_MSG_WORD;
        if !gas_counter.record_regular_cost(msg_word_gas) {
            return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, reservoir));
        }

        if args.vk.len() != VK_LEN {
            return Ok(PrecompileOutput::revert(
                gas_counter.used(),
                revert_message_to_bytes("Invalid verifying key length"),
                reservoir,
            ));
        }
        if args.sig.len() != SIG_LEN {
            return Ok(PrecompileOutput::revert(
                gas_counter.used(),
                revert_message_to_bytes("Invalid signature length"),
                reservoir,
            ));
        }

        let verifying_key = match SlhDsaVerifyingKey::<Sha2_128s>::try_from(args.vk.as_ref()) {
            Ok(vk) => vk,
            Err(_) => {
                return Ok(PrecompileOutput::revert(
                    gas_counter.used(),
                    revert_message_to_bytes("Failed to parse verifying key"),
                    reservoir,
                ));
            }
        };
        let signature = match Signature::<Sha2_128s>::try_from(args.sig.as_ref()) {
            Ok(sig) => sig,
            Err(_) => {
                return Ok(PrecompileOutput::revert(
                    gas_counter.used(),
                    revert_message_to_bytes("Failed to parse signature"),
                    reservoir,
                ));
            }
        };

        let is_valid = verifying_key
            .verify(args.message.as_ref(), &signature)
            .is_ok();
        Ok(PrecompileOutput::new(
            gas_counter.used(),
            is_valid.abi_encode().into(),
            reservoir,
        ))
    }

    /// A valid signature over a fixed message, signed once (SLH-DSA signing is slow).
    static VALID_CALLDATA: LazyLock<Vec<u8>> = LazyLock::new(|| {
        let sk = make_keypair();
        let msg = b"differential vector";
        let sig = sk.sign(msg);
        encode_call(&sk.verifying_key().to_bytes(), msg, &sig.to_bytes())
    });

    /// Canonical encodings with the exact `vk`/`sig` sizes over-represented so the length
    /// checks and the verify path are both reached.
    fn arb_canonical_body() -> impl Strategy<Value = Vec<u8>> {
        let vk_len = prop_oneof![3 => Just(VK_LEN), 1 => 0usize..=64];
        let msg_len = prop_oneof![1 => Just(0usize), 3 => 0usize..=4096];
        let sig_len = prop_oneof![3 => Just(SIG_LEN), 1 => 0usize..=8192];
        (vk_len, msg_len, sig_len).prop_map(|(vk, msg, sig)| {
            encode_call(&vec![0x11; vk], &vec![0x22; msg], &vec![0x33; sig])
        })
    }

    /// Every input shape the decoder and gas checks branch on: canonical, a real valid
    /// signature, aliased offsets, truncated bodies, corrupted offset words, random bodies
    /// behind the right selector, and fully random bytes.
    fn arb_input() -> impl Strategy<Value = Vec<u8>> {
        let selector = IPQ::verifySlhDsaSha2128sCall::SELECTOR;
        prop_oneof![
            3 => arb_canonical_body(),
            1 => Just(VALID_CALLDATA.clone()),
            2 => (0usize..=4096).prop_map(aliased_calldata),
            2 => (arb_canonical_body(), 0usize..=256).prop_map(|(mut body, cut)| {
                body.truncate(body.len().saturating_sub(cut));
                body
            }),
            2 => (arb_canonical_body(), 0usize..3, any::<u64>()).prop_map(
                |(mut body, word, value)| {
                    let start = 4usize.saturating_add(word.saturating_mul(32));
                    if let Some(slot) = body.get_mut(start..start.saturating_add(32)) {
                        slot.copy_from_slice(&U256::from(value).to_be_bytes::<32>());
                    }
                    body
                }
            ),
            1 => prop::collection::vec(any::<u8>(), 0..=512).prop_map(move |mut body| {
                let mut calldata = selector.to_vec();
                calldata.append(&mut body);
                calldata
            }),
            1 => prop::collection::vec(any::<u8>(), 0..=512),
        ]
    }

    /// Gas values clustered around every threshold the precompile checks.
    fn arb_gas() -> impl Strategy<Value = u64> {
        prop_oneof![
            1 => Just(0u64),
            2 => 0u64..=1_000,
            3 => VERIFY_BASE_GAS.saturating_sub(64)..=VERIFY_BASE_GAS.saturating_add(8_192),
            1 => any::<u64>(),
        ]
    }

    /// The length revert message for a well-formed call, decoded with alloy's copying decoder
    /// so the expectation does not share code with the precompile.
    fn wrong_length_message(input: &[u8]) -> Option<&'static str> {
        let body = input.strip_prefix(&IPQ::verifySlhDsaSha2128sCall::SELECTOR)?;
        let args = IPQ::verifySlhDsaSha2128sCall::abi_decode_raw_validate(body).ok()?;
        if args.vk.len() != VK_LEN {
            Some("Invalid verifying key length")
        } else if args.sig.len() != SIG_LEN {
            Some("Invalid signature length")
        } else {
            None
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Reserve-first must be observably identical to the legacy decode-then-charge order
        /// for every input, gas, and reservoir: same status, bytes, gas used, and reservoir.
        #[test]
        fn reserve_first_matches_legacy_ordering(
            input in arb_input(),
            gas in arb_gas(),
            reservoir in any::<u64>(),
        ) {
            let current = run_pq_precompile(gas, &input, reservoir, pre_zero9())
                .expect("pq precompile never returns Err");
            let legacy = legacy_run_pq_precompile(gas, &input, reservoir)
                .expect("pq precompile never returns Err");
            prop_assert_eq!(current, legacy);
        }

        /// Zero9 changes only well-formed calls with a wrong `vk` or `sig` length. Those revert
        /// at the early penalty, or halt below it. Every other input gives the same output on
        /// both sides of the fork.
        #[test]
        fn zero9_changes_only_wrong_length_calls(
            input in arb_input(),
            gas in arb_gas(),
            reservoir in any::<u64>(),
        ) {
            let actual = run_pq_precompile(gas, &input, reservoir, zero9())
                .expect("pq precompile never returns Err");
            let expected = match wrong_length_message(&input) {
                Some(_) if gas < EARLY_REVERT_GAS => {
                    PrecompileOutput::halt(PrecompileHalt::OutOfGas, reservoir)
                }
                Some(msg) => PrecompileOutput::revert(
                    EARLY_REVERT_GAS,
                    revert_message_to_bytes(msg),
                    reservoir,
                ),
                None => run_pq_precompile(gas, &input, reservoir, pre_zero9())
                    .expect("pq precompile never returns Err"),
            };
            prop_assert_eq!(actual, expected);
        }
    }
}

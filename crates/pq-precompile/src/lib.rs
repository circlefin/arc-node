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
    use alloy_primitives::{hex, U256};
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

    fn assert_pure_verdict(vk: &[u8], message: &[u8], sig: &[u8], expected: bool) {
        let calldata = encode_call(vk, message, sig);
        let words = u64::try_from(message.len().div_ceil(32)).expect("fixture length fits in u64");
        let gas = VERIFY_BASE_GAS.saturating_add(words.saturating_mul(GAS_PER_MSG_WORD));
        let verdict = alloy_primitives::Bytes::from(expected.abi_encode());

        for flags in both_sides_of_zero9() {
            let output = run_pq_precompile(gas, &calldata, 0, flags).expect("verification failed");
            assert!(output.is_success());
            assert_eq!(output.bytes, verdict);
            assert_eq!(output.gas_used, gas);
        }
    }

    // OpenSSL fixtures use one key from the NIST ACVP keyGen sample set.
    const OPENSSL_VK: [u8; VK_LEN] =
        hex!("0d794777914c99766827f0f09ca972be0162c10219d422adba1359e6aa65299c");
    const MESSAGE: [u8; 32] =
        hex!("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");

    #[test]
    fn empty_message_charges_base_gas_for_both_verdicts() {
        let mut sig = hex::decode(EMPTY_MESSAGE_SIG).expect("empty message signature");
        assert_pure_verdict(&OPENSSL_VK, &[], &sig, true);

        *sig.last_mut().expect("nonempty signature") ^= 1;
        assert_pure_verdict(&OPENSSL_VK, &[], &sig, false);
    }

    #[test]
    fn signature_bound_to_nonempty_context_returns_false() {
        // NIST ACVP sigVer tgId 19, tcId 266 passes with its 255-byte context.
        // The three-argument ABI verifies the same message with an empty context.
        let vk = hex!("cf5339f7b748f3b48c0bbf22392e6f4254aeaa7d529078de7c056d3e71973df5");
        let message = hex!("4b81f0cd1f79cb8524d12233592474236b6b9ef279e53b38");
        let sig = hex::decode(ACVP_CONTEXT_SIG).expect("ACVP signature");
        assert_pure_verdict(&vk, &message, &sig, false);
    }

    #[test]
    fn internal_signature_over_unprefixed_message_returns_false() {
        // Algorithm 19 signed M directly. Empty-context Pure verifies 0x0000 || M.
        let sig = hex::decode(INTERNAL_SIG).expect("internal signature");
        assert_pure_verdict(&OPENSSL_VK, &MESSAGE, &sig, false);
    }

    #[test]
    fn pure_and_hash_slh_dsa_use_distinct_domains() {
        // The two encodings of OID || SHA-256(M) differ only in the domain byte.
        let payload = hex!(
            "0609608648016503040201630dcd2966c4336691125448bbb25b4ff412a49c732db2c8abc1b8581bd710dd"
        );
        let hashed = hex::decode(HASH_SLH_DSA_SIG).expect("HashSLH-DSA signature");
        let pure = hex::decode(PURE_PAYLOAD_SIG).expect("Pure signature");
        assert_pure_verdict(&OPENSSL_VK, &MESSAGE, &hashed, false);
        assert_pure_verdict(&OPENSSL_VK, &payload, &hashed, false);
        assert_pure_verdict(&OPENSSL_VK, &payload, &pure, true);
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

    // SLH-DSA-SHA2-128s known answers, in test order.
    const EMPTY_MESSAGE_SIG: &str = concat!(
        "16068b8e27431ae80608fed382b489c7e26ff5f404539207d9c6a92def0a5b28739d0e53f925ddd9",
        "d83a8407ee59b9cd442e2c995b02a191403465ece7eb428bd4122f3239a5df051493fc510df4c7ff",
        "716f8a7ea106b6041797ce4ef18de71cc7e29e90a738e267d918e470fcfc438b768936151b1b55d5",
        "5a6a8b61d35c8796073ec27d32c38ffa1db590c681e7e98464dd6da4b0a2ad6db6ec78063be08160",
        "397236a2f429a021c0587ebb3814e2fa11c5d4d7862c3033aeb262e4d5791867ac253982dc075189",
        "d004e0fbd843dab45f3caf2d1353a35b554f25bc5d8786ed9b4bb929c81b2b76d33e970917f0b064",
        "b1740e9ae95661aeabfa33d905b8fabe7f37ffe20cd2ff22ac071660b102b8f5191aa64ef81348a9",
        "707c66da4ab4f4c50decf593e66dbc75666495deba7ce8b20cdf2c776d023f2970ee3b5cc2e2ee22",
        "ec1fec7ba70dd186435b742111d93a2b9cb59dfeef8762ee1cc12cdd585ce87f7b4588921262bf04",
        "c8732e3114c941f93374eb7d48a8f2368442fd7aab8679a478aeff4d62615333a6683bf893e7b66b",
        "3e649f3fcbde7e97b48921db75240c375fa4713631092276e9eebd9fe0acaab2fe102e6e22cb90bb",
        "4134f245a3abc487285331a972cb382a32e060af0744de6da063c97c8d8c11000888de5522646b4b",
        "12faf17f39dceb4e1935a6f80a124b244d32d44486ac70235df75b06279850c0241b0a7527a9a96b",
        "38cbe9b861ed1d91d49c6b01d7dc01d1fe2855b2bdca013d79495553c0261ec936b2c9883dfa00fd",
        "2afc5baec079b4d9ca948cd83e7d7f4455a3e24c1b22b122054740ac490cb4f8b9e88e6c42cec587",
        "0001d95618b9a74ca5130fdea3c80e2975922b06b21b8cbf55a3bdd0bcb88802dc9c77625ccb8926",
        "506f436bdb73c40489609d6b3cf040578717f9522087f0b03f24859f0355eef93a1dfffc0bf1b99a",
        "dbd1c21504798bd9ec101d90f0f9aa37de0aa7f50ccbeb2cc515764fcef862b4392a2c4de9547283",
        "5f9797d2c6b05088386fad4012a3e8982b55a9acde5ce68988626f9051b9d7affd241d6d9010ad07",
        "d020a195112c7330d1ebbd10db682695a2bff218f18b384ec8c55e746e42bbbaabd18cf2238d6021",
        "1d86aee84c3419290501b6c880917f910a19bb929a8e5df5dcc36c0c872d6bc0411532eef1a3ed85",
        "97127edf3ad20ca018b4acd05d76281f536d9748b7f2008de67ca2fcee640a2d96a162bdbcdb1113",
        "f6785282aa115dfe90a399301c5a701fa6bef066dd3287b8ebe4097852f5c9dea04336dac41db41a",
        "165e73296ddf593501e9d6e4fec359b1a7b231a2b35ff0b93b26215a413a2f1568d425d24f9f37b7",
        "b11ea66c7a0d2db665bdec1e3ce8dbead5e3d83b2fa291ab206cfcfdac81e3d7b0c571e8652544ec",
        "d248ce5426eadeb28ae6acf07273a0060f75cb288736fcd6cdc4986546eda213f1a28d5320af584d",
        "154c8f3e0e598af7ced2a980ff3ee83abff0292fdcb3c22129a679d5adce9f0692eb0812837b0d47",
        "2b4446b8e5dddcf871257c009f618bbcf91f015c16da8b6e837ce483b86c49b38a52ff0207df4113",
        "62a4758e7b3b30379bc25aa85d6140f0f51d9da6c912dc132a9ac6d1e7e55292a28a1fa85782e611",
        "19dbdf92366c01bde7598067bf3710a46c116dac821cc684fdce55b1182246fa17fea4ba3e9a4078",
        "a9173a737ebcfea5a82c48c79cb40f2be010c6e315adeb8105505343d2c79e46c8b00c00db614e44",
        "63351eb7952222eaefc1eb12ccb77f69b6bcc5d54314ac0efb5f0655163ab2fd0df8dff1b6c19bcb",
        "716a55042e23ddc66d63d08e8c287bc24ef16709736805b65423246bf3dc2973a23b7077802134ed",
        "b9ba38d3e3e9b978f916c2429833fa3610dc2faf61c0ab8761f46fac3865ee337ffbc2819a9e1f95",
        "86effe8469a229e5e2ce1bbf42eecce8207358cd45e146cff1c1327589ee2ec7e9d1b64a246e0d3f",
        "f3921f5ef065d46f54157b75490bf1b176214135907029dd3a27d252f319970ab0ceab550df3a920",
        "3897a63dca2f74555235d14e9d916844b4949dfc46e3c55c1a7b51399c836b669e396b72c9c5315b",
        "5333fa0c9fe06c0b4d7654e38b3ef6134df7a0e03a8f2cef03123ecf92126ca8bd11652551c5c301",
        "2655cf2b02685c71218ffa46f48e239c0e840bb0c91359a8ea8b518f35a122171e8ba9ecc9c257f6",
        "1f8534b79c92a3bfc48f711fbcbebeba059f05c982489a381a162c74c3088f7b1620b5f96e716de8",
        "2d0d8e0ab8c629f4480de688e34bb603535365eb71dc4ad684681bcbd3306e43f08ea2559cfd821d",
        "40b1624410f0519ba0b1fa51401d20f662aad34af3c250bf490f44a96afd681b2f431cdd4ea4fded",
        "a0536391cbe4049395d519f1718e4d004b81a1aa836073a2ece5cc1616dbeadd2f64d30271a0a6c1",
        "9d08dd4f259a44e442b7f1ceb102a9350f9980156a5f9cda1c155f39b5be2ccc245823382948ee2f",
        "0102903110c02c85f9c29a820dbc4d2b12ca970c03f9655a49d0c711c4ca7781c8f3ec7e0d028cf7",
        "aa8698811c69964c99970071aeeee32c3bd119822a3513c017d4c4c099304d90f31951d5da90f552",
        "2926445f04113cd1bbfde92edce9cb22df0341c8167bf3c7b527adbecbb73785a6d9b6f19304cce5",
        "08d46df52a71cd44244f4dc106ea038dcef87bd332db322d3c00c4a678a1bd2eb53424f50f1c142e",
        "0c98f09a447da06716689fda2cb49123e7ad868c9363da2bf4d519bb9bd7e59d7e7e0fd81b9c937c",
        "f7f0dbcfc3e78050875a8b13522704c279a13e713ddc4f83adca08de5ff77403480b93423be404e1",
        "e1cfe4bef2dcdda25b95468014a122aeb965f8d70d8800c7564112334cf22da67da335473535bfe1",
        "0452c70be046228ffca6cbfdb88b3026b0b28545b07c7a298c60d3564b9414f5ab8f0182888d06ad",
        "468d69951fa45dfbf18b082cf1e88a7e1d120aabd880666fb54bffcc5037072e1d42949c29b71318",
        "c69e663538cde7c9f686d95bdb1ca3236be6bada6d35b8bfe5f79373d08541ed85b85e3d58448a9e",
        "ab1a04c4db1b9dbf0dadc611d4811ca1527a3e2f01fde52c6de29450de065e9fc43d7e6cf4865bb7",
        "d93ee5a695e44ccb7a752c70e24dc186d7c55284b489f140ca9c78fd52a81f5a9935f385697b8d80",
        "801ca215070502099d747429b379659db34180e46bf307838e53deadb3a1ffa110dfc97af8ff09e5",
        "341a2b7f07cf94043c36c9a68dfd3212574ef2489d58dce090fc30a5083568cf64dbddc182666b55",
        "838c798f83c637a21d289f32186582680873184efd7daf34abe984c42835887285829c688356aac7",
        "176d6912c514f5310bb1bb912da2011a0611afa465c6e3c45f438fe6a78b921037c6685dcb140003",
        "6be1762c41d05c14d4f9b331d63278249400841725157a095cc9ca8da7c6cafb64c5f597dd4153ba",
        "3d0fa85b28a3e6dfd9760fd976206ba409a1bafea32173d8dec88de730b6ab6e7cacf2621c08dff6",
        "d3eb4d78ffcc7317c7458180734ce0bef924f0f78daf6cee9d0b4cd65f76f0cb29a7c664658684bc",
        "3a60509ac45873052739456d856b9b80df5fa3b1a1937b9b63fd4ef1715c3765800390fc73c4b130",
        "4eea17e26f3587a3e07005968ff85a9180f9acbf1e366663d53bf66439bd825dc444fecd62fc5893",
        "53eb0080cfa6bcf7d3f94584d4b0910ff403c4b1f64ba88a3aeba70b18b116296f73d28081dfacb8",
        "9f87f554ec92567fa278cc3598a95807a834c1fa55938e9f5e948f1aa66a2de03b31c50b1947e3eb",
        "55f45c3b5443f61dc5b309111ff6c1baa0bca2145ff42074b3e7ec269543c9cfe3ee9a6a6d6e9677",
        "284925cb2f3a30ece11ac2b31506b2bbb7fa7ae6deaee8de066cbc53ec436e7b051df46b46607de8",
        "322e02f0c90de429f8b21deeb157831cdaad85fccb5e3f3f5fa5766e6378203def9ec81f327cb3ae",
        "53b411f13cacbc5ee23d6796c62472cde44cbafdab30daf64d6b66d91b29ec5b7fd28527c8616cd4",
        "c14e45a3973c6cdd2aa3820156a006812b969a751d8572cb39c625d6a470ddf495792c0a11f71c3b",
        "73e47e9a4b2dcef3f762cf2e095ec7d6ac154df781d7cf21746381d88f27d04956cfa8857b535996",
        "0b18775f911c3aa7294bcdab8e45c23b36351d338783816f9c0ff1353a73db8acf6c68d2c65865db",
        "9f7de1b7459a383abd24ab0b90538c3ac48bab473fdc178322acae0b6759436fa1febfd5c478e9ea",
        "160f4e31088b30ee766ea2b52e34daaca6c6c1671ed0d51c497a0e547c1efed4fb3a7471eea9cd2a",
        "6504485d7348aef26125621e430572387b235fa457a04dfc9b191be229d56f0cedb45f7c4c627f66",
        "31f69d440e3e1babcaccc0e37ec299bd82d32291dab67fd979bf543f7a51e32a8139c65189862295",
        "6dd1df89019dc93a70bd8cf9a04338f833820a44d9ec640593dce37c1b49924c85569ff07322071c",
        "7ae534e200596d02c6a16156f5b37637d3826082cb913c36c1d5c8cd6d5cb8529b997a5c21db7845",
        "03eef408d08f835706416c6ef40d18bdb1bbfb936e3da511dcc209efc21fb01c84a85f3bbbc5912d",
        "becb254bfb11748b7beef82dbc35bb1fad1418c86194adc5db7ad5853eaedd19bea4f7499f0153cd",
        "2e859cb753930985dcac3792584dfa10f84e1990321b74c9a2205c13f35fd14c6bba9b200301ba04",
        "216b485ae17beecd58f980ab40abec2435d294c95faa26d9c7f1d49a4a57bdb7701185d3fdb3bfde",
        "648b60650c387c12fac03ee9fcd2d787a84f19934722f086de806e7f580ce7711d10b3bb4e16132b",
        "60258ad9c561264372fa07a0bef5dc156ac03693ae86eb693b1ac255a40cd9f8e9bab4d28564d48b",
        "b769fa5e32db9168172a58403fc4d4a64782a67cd0b91fad258cee40ce35b588eba2f1f970280a7b",
        "64828601937499b63996a50209344cd6c6b61d0279cc342eee927a8328f08c639c1b091b80425a85",
        "7df4a228bcd3030b554be72bd7f80adaf2455dcd6803e7651d930a9ed0aa93968c6db88d803a7ea9",
        "2c34c5664141db7bf06339b35dee53f85529a192660dd8f60f575054b5f7e22d159a57fae55e1854",
        "102cc832944d99e22a1d629098c5c654ce563395dca5e9dd41f5e6c69de3bd76cb5c59ee1a864653",
        "258fb7082fdade79b0100f6beb6916121c38e6a1520f51d3900d6924a4c55a2a213c0c3a6f5e2a1f",
        "a00a5331f0b009c1766240df044dc42730acc88d0d51149708e0ef52fbf25597beb466214c1719dd",
        "66f6d66f7be9b06baa59c383e39fe68d325c34dc3d3af603e89684b95673bf7c02ff12f14b50b099",
        "126e9a9c26de84b53349b5e8c2d344497f95cb8d243b0498a96a23325483c9e7e441b4a4b151da27",
        "27bdcdb82490e8b414ffd01913f46752064b106109497b309bf26a50efd82bbafafe9210929d9e3b",
        "b17ea25ac11a4031996866920dabfe1d2e2ce3f03ce3f092c118ec28452a78dffa1e90d50df6b75b",
        "8e2a89ad8130c767ca9db42e1e760de883afc449b4bcbbf42c922da0f2db62c48e78c2f12a767418",
        "ae3c06c2efe3466879f3b4c80a3fbbedf9dc377f439a66b6ff67ec4d2c1ff2a7b0c7394401d346d1",
        "b57d77bd0b5fc35901727c444b4526a3dcddcc13f67da6c369991a61263862b737bad5ef0316743f",
        "1908e53e8324ffdb4646164ba0df6ecec5fc53184f07a46aa4d6bbe9dc78bf3c8938f64fd382a7e6",
        "f7591cf1fbf985058ffee007170faf8347699eaeb7e2348e4224e2cacdf62f92d5c3696afb821e40",
        "e26397dbff3e68f3badbd1315ed0c09602fd29276793a8039d6f2ff24df6de8bee4e60752ad3c6dc",
        "a0b5a6f1514e6d024b30ea7ce2511a4d9ea7f1162af92fb589acd423bad7dbc04169df58057f3f9a",
        "7e973a70475c103bc4f0636643369187c82b32c66a8d09463d756e87815b54f3d3feabca5d2869fa",
        "a05ba1c02646bc4b9b18ae2678189aa2e05e3df05a6cfaf10cf90818be6773e84417ece8b335361b",
        "d2eddb82f25080c609f189940a9b66aa63e4b88d2663d49cf1a5ca4ec77dd137e32365c2cd13b229",
        "bc45e0e209526508737d9c1f85bea8d5aeca7dee63b826d27ef1fff2fba50270f8ba5a656ae927d0",
        "a123d5f0e7981cb065fece3fea22370b6bcf481405f7000ed01b31161fca95e1129e9d9aa45d5796",
        "d0ccaa50e651a929d77a3bfc72a42eec9e7cc77ddb1388da927fabe14e9fa11eaa11b3793bc5467c",
        "5336b4b48f2cb9545c07d62967a29143953db7f1ba73b757579ddbcfe14dc4fa38d9cff907b8ecea",
        "6eead41f5a2634467a31a79bb782ccea4d5e36a3012e3b8a2e013c4dfd43f1f7f6ac48468ad0ead1",
        "d7945cc51bec3eacd6f71b56583bec6aec2ad2789f70f3d40505737474ebd896c3e1e7903b808fb4",
        "464f486e2467cfba72003e34cc6908523eb68c3689101d8d147218135fbd2200e53a8fa1f10cbddd",
        "6f2a178ff98360260b7acefb2b64bad64b5031a4bf2b680988fdb6ab10105800dd2a53d8e6a10d00",
        "098a4bfa30a2b92e08dfdd020e16aa579befe659a86d2d07d500024b6e97e277ca48b1016325c9f9",
        "d616343042980123285f3f011ebf8e5ded6178fa3c46bedf5519306d60d8aa5becae577427d06f71",
        "c8760122f4527397004a78f6f1b6e666a5c239fa5a957bde2ac3eacf89c182488f8a0f8bb228120b",
        "351240427e3cfddf90e41c31391758a2934f6d282f97d799a10f298bb238de657fb509bbf58f23b6",
        "1d2fa09a7145c11cdb15ba4f89d78cc9a6556fda1957934b347e85c6856eeb15b188581427ae14a0",
        "662974f898de557c3b84ba027133d7136ca16efbd4365cd1ab43b9b08bba6458aa3b0683fd767451",
        "4478128b22089e9ab62daeb216530175988f03ba383e7db6af2fbf18363959448e77f3fb378d67ac",
        "7906857d6c3c2a366194bb4193ecca65bf144e2fe73631157be6f8dd903c047c49c29f8c5fa85ad7",
        "0dac8ebd0f1260a1eb78a183e7ec0b1dd34228c497c73449083421d2e35621107709b6f9fe4f7485",
        "593fac99894442ee9677720bc724da1fadbafd505791821bae95ae4653e47daed45c4e4524025b36",
        "1f3a215815ecd8332a8a573706d230fc194446ff12435bc586885fdce7fb6b3214a68ed6af54b34b",
        "087c0acd9974a49ff70fe0e1f639b630c4896e31286534edf60c9e29a7d98f4c5c659c8db296b547",
        "678ce3a1ef5b64d36ab6483d1864875a016476d3228c2ebaf491eb92c2b46c7193bef1fa944098f9",
        "559a554bc29588151b6af6eb63435d48eb49740597290696885ed79f45e2845f08644392daa921fc",
        "fd2c2ac3062e8fcd0728a5801f483a51ab7ded2d20797e5a25bfb949155b4b0124a977b0f435bcb3",
        "177073fe41b76b65fce607bcbdf3c057e61e52b820e8ef79c9b9769a55ee7573f9d5d500eea2d0de",
        "97e11288b573e6738fcfb38cc8c0de90ecf3b778f8ecad4ac1be64ab86a0c72b8f1189c78db4e04b",
        "d7759057022fff1295955b7c16e7f4c5a38ad2d9a09449bb5b6c47dccf318484f3f35cee8cb0194a",
        "a78074acb57120272159ac04fd4690b26fc743ac20370ddd5d25de2f8a0a032ebc41705cc3d94ce3",
        "86098e0324c218facd0d7643b81b319e2ca1d93fb2ef1493b12fa260d84671e8f99ca1258a5aa94f",
        "fa0dc7bcacdb8667e3e7466aba9bff7d7023587db7106ed983725be78fd23899d5f17d9831e42f18",
        "511f93ecae7109c13e16dd0db9b41a80548c8e54a2fcbc606d24f0890be13687d30174317ca07935",
        "f4133a024cbf32934c3cd7be545c1a2e09fd78a4628be5cc757bf3e1bd5d33063be57360da4698de",
        "10bec431e9e5f83f5b3a5286166c796dead989b7e84611f1d42d178fc9eea32f7ddb688b682d79c8",
        "2981d5e2cca54f17e8355082162e36913cc2e45a38230c4d4d1a1579d3800264887ce82e27b9e5d4",
        "4f00dcd8c92be655b66bc4e52e37bda29668c92efa5fb8dceeb36c56f33e4635d0d0890dee405901",
        "01b5f10cbd45d4a508711c66d5e6f08ced52ca9af83cd549b37a997222f61e56c6ffdea3735fae92",
        "e6952f1cd9a228a84b6700f7d3257902974ee3d8125eac73c97fc368cd3423243337a6db5425376a",
        "cbb08bc177cda79b44d0bf61c41db950fbc89f91a1c0836b4abe04a6fda85b52c896fc0f78b63a1a",
        "118f7efa583b62e525bad3e06df0a54e25c6e13e401f51343bc6630a2a0ab2be67635cb1890e58e4",
        "52ee0166e657e76de8c0e438f67ea95b4f056295d104e4f82858f5d001c9da7db393ffac8e87d143",
        "0078dbc552415468c0c1d00d0e9037396ecddcf4dcdc7ed942900156e79549b5830ac423252bb43c",
        "0c9bdbb84bc3292c22d01a831ff37b337e085dab7c075c34f9bf21a70fc14a6958231f2c6628919a",
        "70478e30997e355b628d3c3b3eb2f36efd143724708f9a7b417d42341f0c7916b1344a445ea4686a",
        "6713b0e9fd050facbeadf73a4417fe12e28c9d4f94e690a92a8fc5a292f204d4fc4a44bd506c42ff",
        "08463e0835f6de18156263e1ed26e31172a91fca7af9bfaeaee788046e157f50cc158cff2eff31cf",
        "64aac2e145e5d6dab4142155b4781bdd74e8a83bea3fe2b12034556e6fc790f5e498991baa9ebc67",
        "66dfb464f40e46a5904f23d4edb7b3cda56366205726a5216142da5f910ef15d7acef5cd1b40c775",
        "18e2a681e35054960898c82e70bef033ca3ac499d1439b2e9697491146622811abd78bdad65b3cf0",
        "a8656149ae7ac6c80eaacd49ed93e1342938a9162692695cb9c8f8abb0ba0b42380a5c0739c0134d",
        "f9d8d9a6915ccf341474cd7f9421599eabf4bf1b14a7d0bed08e4cd43b97e28bdf66d4e2bfc7a8f0",
        "8b28426f6c7ae73c6cfaa877d2488b8becbb22da22f1561b044c545d58ce741fa714290912baed82",
        "66e109774d0f1e556da72cd49652daeb48d7bb5e09f2f8492ad7670a4f1f24bf1b0ea9d72105866e",
        "f0a71deb61795a703fac53edddaa10d096c10e764d57f4aa0b303d7ff571876354cbece7e6e4c0b8",
        "c9fa21b2e543bff89d7e670c95a8cdf00091beaaac352f049e7b8581fa91db7fa062c0394d5c5c68",
        "579cdc07cbb7add1d81d8e6c37d7f3b08c65681fc23eb6f121f1e502e4136498fe5ef68753c565ed",
        "517caf5f23728490bff68ffce3bd2ce0d29f4a29adb7057d87def4a8260297059dc3062d24f41548",
        "043b39be7a97df7ec93a4210cb5f93dc32ebec7c2711851a37682d82848c83ee6c4eb6ec6e338ce3",
        "847986636e6e620ffdb8ef4ebf6d21e0e51bac22684d770f66bc8d6dfa9f92fb8ee410bd24cf5dcf",
        "ca483e684d88c06f4ee5021abbd89acf0597896885294ae7ae226dc0a96cfadd16fd79c1a25dad04",
        "08ef8e29c46b744785d1b9b229a687766094bf256135b2a8db58f36d4a944ef45152f27486401f4e",
        "902867b6be913e4d8ee43e3a2056405f04e0b83072ee0cee211e0184eac9c46eac15b6f2d7b24b48",
        "b5b0799c7dcaea2b9f478bb56161f5d28b5cf997ee618f885e40f68df35471ddab28692d2fbf041c",
        "d2e341e15a5a3cae690ecd09304d532daec0341b50ba204812ccd4957b46f8794bdc39f179101be9",
        "beeba17a1f9b47976c01db1d4bee52d39de9993ebc6ac9c80048be22645794472ae07930d19e999c",
        "8cac92e99e9b26060daa347acf7d55c29707708d6d59416918a37f3e423240564d641fafa68a82e0",
        "3d5bd2c757cb1819862b27996a84e351437ee812570ed102baa81665681ef31e2d9a6ec4dd074376",
        "88aa2819c52020dc192f3a89a3c72784bcb4b10d4d78ea96111774fa6884985b615493c11dc89099",
        "b184af90f3994c061fca788a1a5c791e9742df13f3316bebf93d085e2ee3b004f96f1f10962d78cc",
        "d3de9571e3ae6e8de935fcd834d80d63e7185777983c1260cd83ecd5cd2170a73888c786cbf797fc",
        "e9740484c2591aef4eb23fda59578722413e9108ee8796a9d0b9f923ad11ed5002647f3f21182afe",
        "ec13cf8981ad0504d906966c9d421a4285ea86b84def4c2d081471d691b597d2e7029ecb091605f0",
        "653d534a339c47e6fa82177b003ad91b9ddf6cd99eaf934d5f96cbbe29545aee076fa32a94f07806",
        "cab2dfc0314139e54b392700aa0c00b4fa74f2fd11fa8f9977ed05dcd602a6638b097bdbe1b48d08",
        "8579eeb12a0e91c6e729586758989230af0754862d33cdbc230971fcf5102bed8cc848e26163ddce",
        "663dcdaf812abf042fe6aac217a6b1a62431c2c2f85d7f8646733ba83e4c2f3f3f0f9655c7a5ad20",
        "55b2b624eea1ecec96a312685e0f0170dd0f6488e9098ebec6b8138cbbbace1d626279081fb365bf",
        "c1942c268874c98423c81c69023d76002e35414e7a04b914ad32e9aa6bd2cc7ca9060ded94647f2f",
        "4780644620b4a2cb0b9a82d003dd0da94b940aece0dc00263cc679f0d66a1d9798751ee41b37bfc6",
        "6a18c409b42e6004d5e4d7859909ef336d45e2d74f98801aab684cbd4631b071b901b53f517b7aea",
        "1a245abb9ea578ac0d9c181e783a68b3f403c530212b4a6027ecab967349bcfdba2bc0a02ee9f20c",
        "7eb88fae9d837cfbcdddf6bf2544c68157896bb55c0edd13da722039a0a2f1c796536a3f455f8c7b",
        "cca64676baf68cd27fa1379999533ab5bd9ec61d79ea3a81eaacca41fcbc1650e0d3e0890b4c6f4c",
        "f9118f17e0369260fdaa14867f9606840b59800e4fd81961df2881890d6a4a59b886e222e9090027",
        "151315fd1c61831dd3087af317413a2d807c35652fefb2fd8fa1dfa04b405c00ddf5230b2d3b64ff",
        "517d5a1cc4f608af642666ddd9f81cbf77c2f4ca10581e3d9bf0d217faf7dbc10165f34ea05e1d74",
        "76d5a82605cd34a41ba5cef53ffaf1d80f3161e43125e8021de58240042ec26c0e474142a4cc81c5",
        "b1496f13a14e4a1b75846dcbf58996db6742bb68c9a134a4df90edd71b8ca1de364a7a8cb4543860",
        "2feb52f52118910bb86705194abfd72c41a724b21e2b602ae461c23919fa5a6f46a62c835b13a6a7",
        "a0b2cccc2888fd249a0bc1ae10eabf9c26b150e96862fc8d42a3288d0d2de0296e154810137ebaf9",
        "b5f6b69ce7207c42e041c83a2c2a7bee012bce3f1ea99a1c8f032b21de5d0d2a3ea9bba2437032c4",
        "7f73244b094263e99a44adcfe8076a08",
    );

    const ACVP_CONTEXT_SIG: &str = concat!(
        "c78372208c5608819464a302a035902df784d04cd83c4806f28f92fab15270a36ece71c6930ff09d",
        "8761cf4d4e41916bc2a4597f9102116b3b3625939400c5dea5e654ca0ad2373c8df2fd38aacc1407",
        "4f8dbb4fb63ace4f719b7c835272e361cf7ff9e1ed02d083ee3621e01c5fc08417fbbe5da5d37832",
        "2e2be29adf2a5a17924e31db3bd1b6677a33b008fb3a8ba8bbb09fe64e0d5ecb9f0e8efac8b891ad",
        "ac83fd7fb02e986734794617136133275fe5c5359815f9b56772c30040c213f027ae5b6a477f3267",
        "f0da7b0f76b1d9f09c7bceb3a37b1d37cd4648333ebf87907613fb9a25ec20191ce5b1ce36372ed2",
        "9fc2546b056a6a56f29faaa141fd8065e576d17582580f157d6cedefc61ee3e24e21f29778e9cea2",
        "1c6e8a16efb04b841071c2e628a951afb0872d425813a672191e589b68b582c33d5b095b90a29954",
        "f3f3452a4ca04ed90461d23bf8678e698ee1af6fcb5274e3cbb2859f4a19d98dd96d5b9b4e0353d1",
        "6167a71c92ceca77af2f9b9dc7858c0b1213ac6006234a065c1ca7a861f5e729b3cc9e5bd40fb944",
        "8111cff60e7a88c15ec838fff35c199bc274175779fd9d8ee821e66302d84fe787037c6b31536ea2",
        "04b8059487e96d10dfc0953fad29d9d3509716fad11fab5877b66562139a8b8c71b1c730da416be3",
        "3cabd29a524bab6752e240f65b9a5cc71d8754b253c5122f75cbc169eb665578d0d0200eeb57be15",
        "c8745bb03218e7c69cf92a938ba827722d24d664f32448260473c76e0f541b842fcb7bb18733d618",
        "536d56e79d1b6913d05545cf77f32803ef1e53ab891b7b1d64492f2b5862127b4ed0ded51c49be0e",
        "4c7748f384a031dd3a275677568746537963602fbcc2c9f4a81eec8a481bb4aaa1901998fe11e223",
        "c00b72acfb7ecaa4e09f1cc9889b04d441e4022ac91dc6164b813cc6e094bfc5453d35eaa6c2b0a5",
        "d492b95aa014ba0fff5524000426d457355cad555e8107a83e844136ac8c772ee550227e04fbe7e0",
        "169210c7857bb21d2322f9efbef2d2909601a6009236e945e02940fddaca4ff4b88a48842cea97a1",
        "6c4ec1961534598ff50eea24abffa2dda27b1f5f33082ea38c111b0df14b5976bebd4dba3f73ea73",
        "42d09ddb21ca2260af7f82bd6ab5acdfe987e416c87af9798407afe3d597937948b988040bd0fdca",
        "59e301a3537753e0d0259decf9c36e96abef8701974667da05d98cc03cf449718be0d5e974bbad37",
        "3b5077f3303716053d549b8259192e50d0e6047d1436df010ba9c0e154d4ae048094dbe1d3a380e4",
        "cc9984a48666fafffc5794b50547f83ccf75ddbc7041cbd854fd61d1b94882b2acc244afd487b74e",
        "67cc5943c9c86cb5c811dcd4d0f988525f58c4344a5db88f5f6ae49a24fed9319e60af40fc249515",
        "857932827960c7a2831ff860d4f875d7516590fb40abcc556dca3c21b9e78dffbbfa6786e2169483",
        "497b080402f6e3a0c3fd4deaba5d6d2ed8d47ed4e6b355653cd1b98600259d870eb868f524676d7c",
        "69fc9a3770813f1324b61485c9ac028ffb6904db1d8253b8e8e05db8d7e202b6cbbd4b504d2b9c55",
        "f07c0073a3b876c566b1251b654a022def289bf09e65dede3c54e33ba3292c5990215becea26fc34",
        "71ea11ec2ea694b66c358c6f9341f7501c1e0b598f0559fb282078ee4635c89205d9e3aa403e4223",
        "cd7e740c6d8df080b65916c12700be396beed89ffda4caf20328e459e669e9514db6094bc0bda019",
        "8c67ce96c11ada4f437776b6454656edc58b763f55faa3bc19feeda4033403d5e7e6c4d619c0a727",
        "0afb2266554ffa5678d34feadfa2228b39e469f383e72f06d937e48128901f2295a3ab4ad593bc49",
        "f18d21a2d9423f1aefb34d6b0c46348f759af67d715eb24b9d32b45061876924c25f55c5dcf28eb7",
        "cfb16595e18184892183db87e36c22a264a3a3705d29bd9018c0e000b5b8d79454e7091bc4193e14",
        "23e910fad5ec64925be63885dff6ac46375f873426812e6afeaab8b938aed8fc91ced8e7f7c7b9e0",
        "feb36e9111877a3ec3f082a9e98345726b2feebf05b0656d055129a1c8e8f85777ff56e81824c60b",
        "9f3d68bda53ab79da9de956be91dc36406f27b2fb0b740887ab3510636463c29c76ffd4e3efe0c1d",
        "5bebda8258d54e47414497ba3a3d901aeb8e7b388929c65ebfc14e05badea008fbae199c93d3b6f6",
        "55a07ff5e99c52b9e30eb1375f3a46febc78e8ae6619dea8df25c0644e25ca2534afd1c3a443f2f3",
        "c8178e927f49d54f509c14a93c357e7cf4c1c102255c3ed0406da7b86d5d623cd81a11c48c4f4358",
        "7f1f106c75da042e6918580caa1408c7c1741152726953e90f053a968b73c6ad5995d34b7f6b4bbb",
        "0154d3f7a05282db6d9356fa97d8871b358e17675f83da09ed16e299601fe0ec182667688a59d7c4",
        "1d181437c31a98ad777936ca95d2aa4dedc8a866dc0c2492cdd7016cc3258aea4d5811fd367f7749",
        "d7481f4966765ba256d2535f5f81f0591048a04b4a113a5abb7153bbaa707769f4774fddf473bd2b",
        "b5b43dbc1cdfb39e3f23f2738153aae6f1745a48acbb3a0aa59b53b60fa575f85ed0e3b415831f4d",
        "734513d857cf94818623ad636d6e22244dce401e0816aec85540d118b63600bab3e7f11afc23397e",
        "dd2caee2f739ae9890a21f6bff804b21b50fd3533c9c1a5cf410238b784b21a9c6018e11243a859a",
        "e2a5c7a07629c901be7ade94f3009627163bb5837aa8680ed52e74f8b7e2fa73f1a9a77e698946a3",
        "44b6f54e5dcdcfec8381a1354b40cc2ee850b4ee2d2a8df6048ef06551643fa0011df364cc16949a",
        "ccc588090b914cb5f9ded9449c7959faa750872a96b4678ad392f0b0e87610bee3fb9e9537e06f06",
        "d6cdfcc3e6b3160a17daa96adb2916ca3c18708b56e629a34007c8a20cc0b49fb12eb57c6a39dff9",
        "c37cb3ef80bf53e5dfe4af9f66f0659cb527b1b3a39312da5cce8669a4f9c5925e9746db533a990b",
        "eab1686e765996b2ea8f164f33ddfc3561f67d04928d335a818c5ac4940336129f05a54bfc257d46",
        "7672a013a9937784081e705edf139d4fb931895f51a577cb1265e4a6e6c781605d0b62d57d220be4",
        "a7507cf5613c56dc656f257e6e40c2eeec35a39d2c019d6940b0511e9c989f6a5f92bc1bd189cae8",
        "38350a3b8ea1e3fb27c93bf0d8631bdb1905de73fcab9ee148e44b444959f5048b02f048f7c01fdc",
        "ce86954bddf3fb8697598cf808038238f61b309445eec99812450bea0b7085e03938af7ab6d3c015",
        "7d560376a040596a4c451e61f65edc078dbad3fcb5156fa9075413da3e6227316ed25f4cf1017b3c",
        "594873d00dcd6acfe3f788054649f4bd09b82d9cf994bb1da072a0d704905f313f212dadc6dc7bd5",
        "3c870c304da69fa4591bc174a97d6410e229d8cffcff6bd80616839be409ff7dc67cb9780f1beca5",
        "9c80c1b78f0b90e138d90f058162d5045aeb5533142eafe0eb654ac62940664c428f7ef45e6b4c45",
        "049b8f1cb2533b2de646a138aba1b9221fe1066ca2fcbe1c110f5ca5b7353e7877dd774859467679",
        "573ee98a6a8da1a14d0807258f0fa4f215781b0e611362b603019fbe14f697f18a84eaddedfeea9f",
        "ad313b51134342cd6c847bb027fa23677c0a59b85e910ff26270ba6f6d6c6b7d3e8560e2adcf5298",
        "4a9ee675a15d0165f1667ae941b1b76c35cb06a730ff85753581771fc6e23ff116f98a880b3f359f",
        "b985797dc12f95d0e1421754c2c7fc001123c1acf96b6e4631a9a2b81d0c5988318ec821618443a0",
        "8ea4d7225434499e1353d135741e3c7aedb769341a9b05c2d1e3315511de0acf23f7d8dc845ee47a",
        "6b5c353397ea7e6401f82f71e1031f8e0bc5555a5527f331f0b76c9c76925d9faa84469ba49d42cb",
        "33c4b66252552a2192b58c5c03f6e12dfcbce0713aad83030fffd9251df079f5dacf29961d49bdeb",
        "f647683ee8b32b55579d79bd510e4ed3323a4966ee62b771509dcc8714194b8e0072720a711b4a4b",
        "ee7154565e75d3c2f9937d1163572b00fd7433e3f7a80850ebd4a2d4a79c2be621bf91ff9b32d869",
        "b4665236c28bdf15ea92f507418f70b6264f8fdc30b631358ba42c8d7e112b85486e0a293a91c957",
        "455e815225ea64649853554668164f56457dc928d690f99e99839c5d2fd8c74fa476cd44d886b1e4",
        "10e037cc7f54665fcb86999cfc50ac2954c59371b6225bbd87c8f1a41253dac39ddb234446e2cf1a",
        "c2607b29f292919204deb65157217a0de2de894586b37bed4caa3ce3a120e10acd9d04d7f34bea0c",
        "b9769534276c41c8320a3217060cc673da96dd2c948c323b8927292f4356faa03eee1d5b2511b5ad",
        "a4150c840fc8b569825f43b9e08ce868cea0f2369a5cbd96771f9f4576fb853606cbcc46fedca0ba",
        "8dbc0b4791d4d42974e83e3835c7ba01ffb1b71a8e4fd48dd438bfad899d83400a80f18cedfea590",
        "2a879e53b63cc51f9777f4ed9d978f07d5d52d9a5cffbb85ef7070be5367d032d91e3beae812afb8",
        "16e603fd73eec182d59c2db88df06575ba3450707b200cbba018fa84385693674b1c29fc40b9fb33",
        "5baf3a0861d33de94440c3bd275f59db596047a015c2f43564bf9572cbb44d85981a866b32b4a9c4",
        "ae0dc9eea234c2a407dcfcb35e8a877d07e932d63213856a00d4890c3bbd7a33ce50eef5dbcbf0ca",
        "796db2a54fd038bd5e55dddedf15f9aff37233ed407001ff39ffc2a09cc5959399b5127ff343b8ba",
        "2a0b599e99e77c81d6877f7034da4ee864b9f773e3694bfa3cfd00993cad7aae59a4feb2987b0c5e",
        "104a5f0a36c0d670d708bb7b37dd9cc5a56f3bf4ea92c3da444adc49887c5b36cee627c42d71885d",
        "115e8762da890a0cfafccf80d368cff2e3523dd44ecfe652959c07fe6d08f24a53687f86a0f53b0f",
        "b8a7c91e1f54e4b8c13838649d9f0339216a6271f2a591b3d712a1521bc284fd27ae236c50857423",
        "516725d5420e50ffd514ccfc61c1934c51e7b3c70159be5ed25b68e14b01ed69f9c0929d828b9cbe",
        "2eba9e8b15e2fb89064627c3485e002f92e36213ceccc1a4855f7726bd1f8ff541dfeb9824dcdd71",
        "23876b9ea57af9d0a18bf97cf93a3db2f145d4dd9d7f4f6ff897aa8f166b3949874fbc12b2c338f5",
        "3fceee62b8ee26a44923e84d8ae8b6aada6123cc4f030b58c6c571675a35c4725e8950f7f6a7e5ae",
        "eb3fb7c82674e3ea57e4c8b8a1d2a81c7442f494c99f06413ca380ca44ef0c54d2837ebe9a7ab460",
        "43ce83a2cde39d68a7413ff4e7f0bfaf65564a8e4fe1054091d30f1c2392fb57f6df770618d66deb",
        "abeadb90465020807c3dca6d4f0ce6edca9138f209ea30e8242befeea4c477c720f6026d61fbe4fb",
        "25c4d7e24714ae8eed81d857b27c07b8815c1ac28d87abe38a6ccae76f308e2d71bcf0ba7e37b439",
        "7c6c5173931e068ab4592999f52c4711a18cfd290417c3274ef786f6210dfe548d3af7c2d62077ad",
        "8af1667b678085927120679bbfa2fd3c5f863024f95a86fd9039c4819e713f2b2fdda5c19530eaf3",
        "ae422e4e72a119b6d0ccf0fd9a81e3a5c028c3174727f1c147ed3d09b69c9049b595283d1cd6efd9",
        "589d0ce25029c55aba3298697739313aa4a0d4cd5d50ecd8ec63efa66751cef4bd67aa517640c39f",
        "6e040ac187f52f4e93c3a3219d41d5e2f02a2e4d0368778d866f89d7220c1aa539448c577e769b3f",
        "934e98a7154b2d5af0a3486468785bf5692854d015b4c1adb949e2bc5e4a5c7a177ef74bf5419c96",
        "46e32c8b874972638752aa57990c2fe734e4ac8baa856b437c469ad62a2319379bb4bc3576f35ac8",
        "b8f7d02727666887872656aa5359adef7166e7de26013dd760f52821026ac2af6868cccd5e0a5d5a",
        "5753cf8d38e86718e61d5d92f538b451c98b2b5c020e7fef3c19f0e7c14ff51a2bd730ac18516713",
        "57953a11c71aa68043a8c9feecfc8016927d18179c3127cc50559fa47d532eb9772a28821fc2b254",
        "88fd12a687dbe6b405b9de8520b7c971a6f51bea108363c122262afbcb02440c35def291b18807b8",
        "3816981a621ab8ba08eb78e94acc5e27cf0e8c0ff78d217e5da2a27056f0af0d52bbea0e73d258f0",
        "b16e3237a64d958540011828055b7679b777aec869e0028c3d948a01751ed73484b0e80b104b803a",
        "be5bee3b0651b4d9ad698a5df59b4a71d1632a7de72d807ff4810b201a31ab3b1d3acb7672ddb4bb",
        "75b56a5623579ab35416614bbbfa119ff2fddf7715cff06b116ddf22db90f14aef3d2f6d4e7a2129",
        "497f7bf2675891f4d4a1360008035b52be64d8299f2601890011511159438bfc6c04bd7b7fce4f2c",
        "62a0eb0e1b1e038662580fffa6b3d4bf08561aece0b368799b31dfb3dd8b598e56b952de01252c4a",
        "38674aef90757c0b1b1e2cac61632daf9f8a932f6f732a5c0432a2c23853c6ebaed0601219fe4a24",
        "8a9352683b2fe23383778231fd72578c22668921639c9c052f0f3a4f6f701347420630eed591ce81",
        "f6dc9aeb401ad2f5a2c1e19ba4795909ab3ed0db810306e0e578de97f923eef13ecc4b397050d06f",
        "ee07a75f296770216d8a78cbec016cb7519e629c7b27358cc90f8c4bea8298c16f33196f89f47c7d",
        "7e71582d6d396247bb0eaed76cecfbb19897f34261c5f72157e5b930a4b30d6febf653b8b7b4650b",
        "dc7b3365013137ea0459cdb13349c9675062cf72bc5959c7eb6fde873c9ffcea1f6fc167c5ee595a",
        "67594c00c5077971ee153b8625082a8c2aac2f4bb9734d15928cec6c6655a6af70550eb5af11bc20",
        "38107cecfe31cc16714aa7b63cfb496a48045b90848f17a412308ded6f7cc3998a2448356ad22b34",
        "619cea5c130f3e729ee130eec0950f502a60739d622c67d7b5840d9c2cab6acbdc34b2ce8669987b",
        "ef284f40a68b213480e56e93ad89e7b5c120b207db50e1e48afbb703471948d5348c35f5522ba007",
        "58680479882e62df2037cc6c42d9089fb3f4c66bd8cafddbb166fb82e14ae691a30ab261e86ba3ed",
        "d3adc1eebbe092fc42e03c50c1158e24f4a214f2464a68ba703346abfbc5f400dc15ba5fc20c1a73",
        "304aaa57166ba0daefaa0d84899ee378080ae6c3480363ff6d6dc94e8107cdb4086447ddb388b7c6",
        "7cd994e81001836c60133f7aaee5f0062ea7cb17385e2eaee9edae5c796f91a1c0565c5fac6c713f",
        "3fc2df2369e4c05913cf7878dd609f542063833cf498fe336fbc0df547bb3718b38b064355cc55c1",
        "32ba46d3be8fd64484d3d9e136033e6381dd988f2af6a8c22d189038d309196ff338d010e3558028",
        "364535a271fab6da41d7b66a4d6af4a6d4091ecb48f20936f4111ffccdd0f32348ffab263328d865",
        "2e573f944877913cb6f3ded223606d6bd77ff7fe7a70617fe5358b8eb83fcb3e34e88859848fe703",
        "0a1bb9112126d5e62d6e557564792a0af36ecbc451fa0264f76457b31f176366d270cdf8834360ff",
        "e47b9ade364ae4c44360ba9fbff03058b94a5f8595a161d2361d90f719ca0c485b64c284d980aee3",
        "22f1b3597a54b4667f7175e8b185d61a7378aa66edd208b10b150d5cb328632fb524f4c12411e510",
        "9bf7275c6f9899fb9e396ac321d6456ae676e8ece8a6eecc9684880ec47f788791471d7f38f6bad3",
        "3c1cb695dcdfa6c03fe9fd0e9239810c496a7a3b58f554f7aed485081c92ff7639d32b3a38b521e6",
        "bdd3da99a92be99fc690d47792f942e95fea9375c4d8da7089f27f61ff984fd3d74e3753c8c6c40e",
        "9011aced177732da830970059235fd5af13834b6e867fbc4af0b5c6aec6425b37e432cc9b12b1209",
        "b922e33774fd8db59c2f4841cf79811bd9adc4faa5446a03895e4e91e0c009ae25d9fb7fda336e7f",
        "46ee30b7e483daf0f2bb4197ee98ab238c8972a92d8b2f7150007db75e1f26a40ccb95e9449815b2",
        "8bdf63957fa66a2775528b14d5d9f06e46ae81be07a01d938305e5dd9835a3726397dd511006915d",
        "51f6e3dd87a22716b6bd99808066671785500c208f6b34b40d211a232b365a69fd4e84d06e8eefd4",
        "31c4c12b623fe2cbf9859d1682e9f6e17adca153c621a88979642fb7314046aeeb6bf2c54bd8c69a",
        "1f473497df4cef5442b6d656d5d4d4bffb57b4de2320823bd5cb6003561494f5bf5ce8d6089aff42",
        "dcaa03ce3c70c9aaddc6e08b04c210728910e8b6f7344778ebad69cc7d70e2c3c5b58e1d60a49ee9",
        "6f46e03a063b4eacb8d3fe4355628a17909efe8d938f2ccc6a96ac5c0212508b5ffa8113a431273d",
        "cb0728b6963440241b5ebb9cde155e36c9d10f983b15052619c2444cbf885aa1b4371e2c793dc8da",
        "f442c38fff1eabb39fcb998a107a854cd6da6d1019fbe93f8c4869d484234b537ac97d76f8c1c83c",
        "2478b659a7098489d2d98528a9bfe07f1772fc6f3873bd103930408614407837f2a388fcbecb0c3b",
        "b571cb28410b777f4483d68b0073307e59a8c20e1ed610a24ddf27ede241e4e03d0346dfbdb34d17",
        "0768b98ebfa9ef012f1d3adaf1d2b57e6ae85ead0113b34801a42714a4271c9128b5a4d5a686e503",
        "23f63a783210b04dd4647fa41d3afcb71ac024c11ed6a11b18dce7f5ec0a24f8a061dbd440b3462b",
        "19a309ecc4dd7660ed106db67d6e12e079a6670f0fb94c94e4d677e784002a8df3cf8528f6f0f8c5",
        "de118864a8570932c7f03db3a28fbfa5ffc397a9c24b1802a25a54ce655a3cbf34ba35ef40a2a68c",
        "ef3e42042855fb836ed1b91f179e7b2e6f42e7c27f61b5e3a5cc40f88ad5eaaa75128e08bf14e955",
        "08db560632b9caa4fa118bb8ca7155ac5e71dbfc24507099d375b35982357d344e458ebc10de3802",
        "45c4307da9cc1984b1ad622e9707bed31741cd61a6fb15360a5e8dbe868cd9a7a805ab4471e7247f",
        "a1a5a7f0237e5b1e72b0cce541b6a4d91bbd1b1026bc105dae94e8941ebcae4c82232f0de675e941",
        "829d191d84e58fcf6b7d4a59baeb8f918cb8096e7fa737ff4ae61e6b2a679ada2d8293093c9e4496",
        "8d3f411785ee446fd46ae86dd059d00b80e384eccbb06918f811240f2ec92af3b8a0d2c12e734c9d",
        "18f2b45d6ff931c579669da6d3fa2681c4b8c97b209a814d5cb18540528f73f196f1121c0aed955d",
        "5673c707521bf26d4eca528c9ee7662600fddf13912206b898b5ab4a8bcb187e7303c523e20d951e",
        "a63af592aebe7ee6f9631a8f5dd3e8a4e362ed1fbdbf9c12cc2f6ce78275f4d354639b7095619df4",
        "bf02fb2fd1578ddf02e26fa9b3458f20e1e949575744bf98a9544845985abb66fb1d6f1b09b523d2",
        "d8e78ff3374240fd2952267ac5bf6bd29c635c0d04d72fa82c1fa37e8c32b35c43614faa33bc9011",
        "628ca49b8ea3048de739ad16da93f9b790fab89e879156fd4bb8776e1da8222794862abd5bf2e0a0",
        "8ad4f900e2b84ae05cc124d9d24fcf43efaef337b0f9b34314ce1ebe852f9ffa285d3081e16c6b23",
        "7b7fd8eb44cb46f341fdcd83aab920597df464a97a486b33407653a8f3a2803abd9b9be5d8aba718",
        "dcf856ed19164a0eac9ba873bb15459f4586f7e47c3096f2d3019682733a3468830a808800e1c7b1",
        "eba549c6c3ec289c017961a0bae828d8e492a29c2418b58550ad02d586e4ecd67c9db50795104463",
        "01b6c23a4e489bb298c89b5409d4748b5c2689223dcb660838076c79b41e7e4db59eb81427e7686d",
        "013bdffb29a5beafea59cd097b9caeb9f97b9856ea050da3b67cec60785a140c440693a30ee862d7",
        "cfa1fa31a073ef124d21b1ddf336d450fe55d3db62e40339001b678e087c35be5e9ebe4391b5990f",
        "5c198e46112745e0b1a90c58e46023f0b4801776300d8e375ce8605b58406f3377fe1165d5fea414",
        "18bee47763b6e6811ff44d7ee1b8247af24893568b3780511447788b6e4cad8c1cf622e37390813e",
        "8261464c048d790b4fde09f3ec0b8176e77e0e7fc3fec5c83bda548a43bd05e607ab79308daff238",
        "bb20320ce9b93304fd904b629a7b08c4e7e0cd9b12c3ff524f981d9ff02c7bc1fcbc5af41cc7c8d5",
        "10879ab005b8b54d4c76f0eea50a4d888564ea3856d1e82bde18f673cef82a74b4c7fcebc7d7c6e4",
        "c27a57173fe8614b7523808c6f922585622cf02f70353d35719dbb42dbbec75ecf111bc8866fd57a",
        "b1a9c8cfa33fc215c6923d7d4296ce7e71005c67b205d722c85ad10fb70cad11873f339f1a28061f",
        "e91fcbc69febee8664f7d8fa2e75a7dff2d617a2f966183f61ab04ce53f6d0de77e539cf0ba4b032",
        "86569e417fd1873b646eabeb2fcaddefca9d47e14d00fabcbc51d5bbde194a059f4debf5984d6e97",
        "22dcdf76a3b235f172a84297bc256e4a4f7d041889a7a95fb3111cda6d8589f43c974fc1b250d189",
        "9061db1f69e530efc3baa3f074244902dc3cd9c3f697e89e73cbbaebc310f116cd7761e34ad8ef95",
        "45dae1a1720e702efae51d074d68e4b2ceb2356236a22836e6850bc1e04aaad6d92c2525aa93f414",
        "9b5c620ee5fa33b00c9e61f1ed39fbb023e76f72b678ee4dc5fe6fb65f42f2e4196a367a3dc1ff0f",
        "025c02a43fc373ce6781ff471ed05c3da5a9d97e18adc946c6f25e2da69ebfa2206ccc12d2b71a05",
        "278361b54c4086c5c7da31be5004d4a1a0ec3193e0983dcafbfa8100e3d50b1618081fb784a61d3c",
        "cd9f52ef53fef4292c6c90abaf0c96e7947d2b76b10b868938d3b8e6cfd8bd0683b16a67c6d8c23a",
        "01abea7e2665d82be67c8f4476e9c3ef460c61413ae21aad4228a41b3852a25ed71cd7f0b791b7b9",
        "8c190f1f0e76500dbfcbf0500efbc526ce95f5b60bdaa736c98350d2fe53e971c90e16ca0cbc55ad",
        "dd6cfda1d5e32b5b43191f728b94133d1d06f35f4cf5c8b4431c4f2bb59a02d60064ef05512c8afc",
        "dce061215fb5c379290af5299b818a6440606cb691fefae83e961b363c486151a875020bf5515d3b",
        "5dcb754457dab13c5e03de9f718a95295af556997a09bee27b3cdf6588398c2d5372c46990799062",
        "31dbe9fad35c620359c072e878e5d74b04f861f6cef805b41b452599b84d758ee095355104013575",
        "d2e67cdb9b0e3f9cc46c8ae02c2273f4e2b7c133f441d138b1bc222cf6f0c3a15cc81f70e575bf12",
        "57efc3b0eb75954284c4b0bab281e990",
    );

    const INTERNAL_SIG: &str = concat!(
        "37eb02c76cf7c63c16a94cefa19d237b2c6db5205309a2c72435b184c93701bd7692392094db756d",
        "268923dc0f55eeda508cb383fd897fa0896e16e2254e9340ac4d65a4be00dccf686fdcb74d129f95",
        "cbdfee53f8ce0ad4510b3d711743c6e34498f7c68009f2c7f4758bad7f4f668d143ff122b86897d5",
        "db30622e0e1a1c59e332833860374c948d2a11dbd7b3e94f185c99639bd3d3b96141e7e8f0882f68",
        "160d49e7de7733d3308bf67e6c2a6a395b6aa6762053e1a18c169ccf24cc619222b365490df30c80",
        "e4198bdcc11b4e929a9830d5f09baa35246b87f12f43b19a9fd64b9206ef4c0d10689f39e77dd14b",
        "022fa5d46ec13fe722b4cd228087093cc642155eb097b360bc986a2990b3cc7df4631f18e607f1ea",
        "a71d1c5e384019b5f1683ceeb4c96afbaf0da17d8b4190fad49fa86009d9740d1c541ba01128459f",
        "7c2c58884f7e6b9e67ccae83d5c2034243f3c11cf86a1ee686e6f066a0009fa34f0ae792e75f810c",
        "87353aae363267231fda738497df3cffea9b274a9041677fc1af7fe62e6d8d010fb082bb8bda3331",
        "ad95bae5a9aba9eb06143ba6c12f9b821b92f0821ce3ddae4a7d089b0d3ad057013ed062e35b9e4c",
        "6a514168ed70b322751a29a9982b535b351c512ba58bab6966651298fea69a64ee54775b1b848541",
        "f0e17915a19d7848750972d39c0810dbcb22ebdb4aa517828fd7e3076c86b09ccd12c9eec84ab350",
        "7b5ea48086869e7a849f46a6c644a90ba92de15c50b82dd7df865824a108112d5c3ef421fffcb6e4",
        "ec0de94eb275844eff0d6d20114cb54c84e05e7b45b0d1edac031f09fb28b7c559ff36b675457a52",
        "087c5aaacd76c17ac820ded8fd826fab7360034a17815c3007c642bec34fc90e96b0edc382e25829",
        "e14389c204b818649f843e15e5d22f33d6280cc01cb4eec5b57e592b7d50b90efbdf71e193b4c4b1",
        "8397ff19e9ff3403b18370098a9f09aea1ef23ffcf49c7d79cdaefb7c2b88e1914a16809e75510b7",
        "2a4fcc9cf981527a1add532a11cb95d3c9790d5b8268e5751eaeb83adeb53fcfc277626ea0467d25",
        "51a9157f2b4141781cfcf26f043edf57ace8db83e6a9424b7378b9a467021d9dc40b6ab754767103",
        "479735135a9eef87df9f907fc6a33e189cc78110d984529d6a482b949454dd0c480e74ebd6e9147c",
        "2f9d0210c298b57c457fca6d03cf651c7814a42732eb042d5e8d5aedbbe65d5764490f47c554721f",
        "042e1e6fdf0e34f3a76edb96b02dbd2adbd8d8584a17dea102e525280205f339eaf1644b740d291d",
        "804ac10ea9351f621fe099d28399238887daf006ad37f63bdd4f03237591b0bc6467d45b332e4e79",
        "b99d79d0b0de72bcbf6ffb02dc285cafa9c4a268a3a079793cb3ec682eac88cd6a4116de252b62b9",
        "a64ee8552adae5767c6a50543732095f4377692df5d3936adf7710930ccc2a0c87e5ec7fe5e6a334",
        "548225782ad18343e1f7f5abaca62ba6f36e0faf04638ec459b0f9ac999b5d0f9aa5618ca3dfa0ef",
        "c0571723f10e419931677535739a65bdc82f634825f3546945eff18636378c8e46b19472fbf27921",
        "f32436022cc9d7b1867d3b4f2a329fc1d9e55a0fbb342a28059650ee9b69052f6b2fe6580042f045",
        "e2783e16ee9758a5ecb9c65b9f95c740f7a382f39eadc12fd4d172e43b03d3c6816c5fe9f77b815c",
        "c5a330459d5b342761b4ceb8e8967c2807844549cabd7d07d9fc3991ca88b7c90fc2d648e8e9348c",
        "78f80244bdb430635b64dc81d10a013ce78dbf0329b15788e22a87414550ee75dd274e21293ae97c",
        "bed09daf56e50ef998b8c7fe9815c2392ef389616f3978ac4c243e8ae175cc17c8775907ebfd9a8b",
        "734b64e2e970bc07634df471987bb3923688b51d42e8fe56c993f390411b427ad325a53ee58c8296",
        "105499d18692acc7fe7499682fea0b43b94998ad14ae342fe1ada37e69b7fc96f4f07581dd31f68e",
        "5266fa12fe8d42243d67b5a08c95969428fe9d0459fd859c7a802245879534b5fe44a6e4d4989e21",
        "c1dd757f5af306907f930da39837c1299cdb0e644b68573b211af422fc5f70bb88127c0a0bb50c6b",
        "f73e1a68f503859d0fbb61fb1cf3b792d15ab0016aeceae9a054a11848d5f1f255d20f09668daa8f",
        "77062d0591be4aa174075e12e9379ace1dec6f956ef0f31aa06e07c53d3c5047cb3c4c1492cac134",
        "8edb6d26864bc0e1a625df64e71dcffe1db667d07ef5f714273a764d26df4e6a53538beb766226fd",
        "cba3c3f3d50d51b0d3ed410a13fb189158f48321e8f7bdcff165883d2eb5067f1e6c1e8d88aed02f",
        "be5f83adcd2b8b75b97a31e54c1147351b96de74dc5b03caf0559759438fdc38999efa7d97f9170d",
        "ebc347f2e4e42a3f0efe78bb4675089a9f814812f9de914cec833fe556225ea5c91166c50859bc16",
        "cc68fc76e901df3a8558ec43caa3eaae5290ede38d570c014d798dcc9a32384c626626fcbd4fb394",
        "c93e8ffe9bf66a6d2b93976c534e67024b452a2b149431e853957e9a33f42c294396fc6c2439ddf4",
        "4c7cf34f960ab22a5017a83baacc5bbcb9f96161c216d212c2c988eb4c12350270ea443f7d082e79",
        "19e54e5d9580f81e16c1ca73e2689cbd593dfd678215bf0a58536e1f0249ad5bd0c946e86d0f6269",
        "4076aebfa54d7d04751cb1e384d04af8afe4ba6d2ddf7738bae6e9281ed2d646d3ecf8b844d3f0ee",
        "0db57be86737e33f8ccf91ac4721ea0decf56ca44ab0b58590e29849e5762512b82a9e5a93bae13e",
        "d4b741d5a601a0f67c9ef5ef32d127b6b47970a81d27747757461d3df54931e09d4f052bf8e99b45",
        "f96498c674e14e832971e9bbbf7b52c6ba008917399548bf570f46e5896723d04ab3bd012f644a7a",
        "93bb0dc33f03cf9ffa01ff6f6d6edb0e0bee14542218fb5eba7908b46036992efc10152aeda2e257",
        "e91384632b8b43026b863a431502a7517acfd0a0ac9fea481bd65d8efd4280d3a6750dd383b37c50",
        "192ae2f866ed61de93417b9e5fe19376b0a65918aafaf41ea991b083ccda0313715660eaaa28e518",
        "85f6c7f29a09d3e1ab4d7a04580f4914a4b2a7ede8ffc5d93acdc588438967962a08a61922536b1b",
        "d295224913cfba3c24fe9ed2b79bf090e36587aa10df93ef602ebfcdc2643a84870284a9cfe46bfd",
        "9a004eda4db3a52af7c403deb5d374f95228c57cfb53232803f55f7b94ec34820e6bcf1a63c5b793",
        "68d4269eaa18fb12edb65acd574c5987a8266e31e0a7733891caed8f549b85f4a6336e5d9a11f330",
        "e6bbcf39eacaa4520e7f4e73bb0347be029afe8a4743982c3d5d6ef5e0fb85a19f807164eb4542ab",
        "40fa305373c8201a32896b95a7b80bac9a9271520f3c83ea788a4080f63945e3fb83d93f062fc904",
        "4c3489a9f9a8b5835d294c4259fb1e4686d6cf79030e8f04f10f40df5a67961f729859de39ab2a6e",
        "20e75405167389b46f31247a03f2bb07dbffe1c4bba30e515762d969d5426986cfc7eb0ead19835a",
        "a9c414ac4bd35fbfcfa894e34bc2a7d2c89d9118db8522bb57373bd98ea85916d9bb6dd1759d3263",
        "43816380b048325aa230068292eed8fd5f35623ae1411e044d7ecb24d82dc5632635d9e4cb9af1b1",
        "a106ac03928f63d2e638efb4d466305522609555ceb976bae574fdf01032e13a31db2537d31eb7f8",
        "3b4051a6097535d016e57de44dd22c9bbcdf3b0c89d66bc0f39f4614f02722ba5a74b133245895f4",
        "6e8697f4eba0b7b2a228db48d6465208a7c5758cce1a68c970e0350f9e0698b74fe9abb5a244f16a",
        "5495c12843e5290b298759b26a73fe401449fe54ee051494c42b47684d46cbefc36fd910155b6bfd",
        "a15d3307e10d7b489a418f19fd75c656b60a71ddf53b08b4693133d470c2cf49896696a0ba3a18a1",
        "37eb9e89bfc389a3e9ee9099ef86e39e6022708909cd6e60a040e16a2ccf1c7245c238a42e55f481",
        "3ce304d1d57c204c984fc35d042b411d0902d048f8a22b50ec7e3e36bd73e820d61c9d915713ba03",
        "e18b88e630a452322ee9bdc60ce2a044fd08f10ea534cee6f814aa0609d9a8d5f6046f911c06adf3",
        "ac660cd60d8106840fbe18172f0e5a0ed8ad96b22dc29350b9d9e4183b4a7ab66705da8ced08099c",
        "aae424a113459ef0029904e7a615397c6d48f54782df566bf330d577b941140c656c92b739c31f3a",
        "c884c3ea6b63e522c587e5c3e5d7c607e7c7649312bcabf61629a3114b608d67067999242c1cf836",
        "e1c1693074aaf4272a29dbff81359c08a648538d048b7b2d25295153d9d3e7754712df7249d57123",
        "b61ea7b460406c3e15dabbf719b259d62c30f6f02eb6205d0f9d814b10f4142f3fd04b3a6cb509ff",
        "861583c7c618a3897162e2e09988f2bf027b600e0bb984386b41405647562e026b7958ccbb979518",
        "e2bf9a101aaf12aef8a4c56f6090dbc1addbdb9433dbcfa6b7c23d3e6090b70958bbffc2f9f65739",
        "a6188fc62e8a62b91e94c4ae5f52deadb2548e25792ef5c371f7c9858088020c86f22b83713718cc",
        "06dc2cde2d051923cb08aba254cbfa4ad48b99b5c0ca558701087294c1c6e8983123bcc17db8fb2c",
        "a84cdf48631f9fd2e20fe74623ab8a7685a4d690f926b64eafeb919ec1a6381901ae47b9bcfd1715",
        "7f2af26c4fcc90fae62382fff4cfd5bf532c0cf3a8a2321dfd5c156e3f3f71402721737914f77a50",
        "98d76acad325b4d20beea245373a0738b99fdb295dcf1ff6414515a72ecb8c7b4fe8500d29014bea",
        "55f06d229bcf69ebe048028ed001268a73fd2b48c720e11c7ab3c845e46aaa312b4434d4c1a57f3d",
        "1f6cedafa9d601ec5c3342284baf82e6eebe5cb31c4edf4de78605e0cd05ed471e81c820553d30ff",
        "ece93edac83df30ef71a41f60f1c54b1d3a0eb8c3b79c584037a3ea5d3c122b195b1b2361eaa733f",
        "cba35761ffb299fa7ee892d3c44d317874e9d8c49c28880aaeee776e27bdfbba52617c5858cea0f3",
        "035cc13d149bf8b0c9cc5efda03f11304cb7ffec5e479cee9f8da0f02536ce7e46d9c27a21a5977b",
        "0d311766d7abefb8da006c2669cffc7585d12df880685b77b3c0876552ca92911a448bafd6cd4cad",
        "47e760096c7476da7d79951915a80abb4e9f9598dcad625cb32ae5b0aef1066c30289ca6df77516e",
        "32d672b51b656a8484fafed180e47b19c6ae74e6a2bd8b04447e154c5748ee34ed55e0d9d19acc40",
        "88054331111f439471cda5b095dd3cb71665bad9c2b6e326471e8195f63f85be53c1c6bb092e98b5",
        "305b8da50b76a50848082447d672a982fde72edf9013b516222994314bf905cc01262dfa20d14bf3",
        "0a6a0a10f85ab56677030b1228f19d71591070df97e80a5c76e20325f2179efd81090fb277b6aab4",
        "e4fea3edb6fceba0dba374d2a22057b6cf81a686921db4385c1f4b1de2bedc8b7f42825b982c458b",
        "f1aacf6128a60f796257b0f3343446348b74641348e523e9bf68baca456946550e08893df1493f4b",
        "b75ffd80175b7061b4533224c3c2d5101314eabbd44e259e49862dd5a9dd08ce0b500f891552ca57",
        "4668597b8b4249747283eed377b7808c7c0b3a4e8670c68ca34e978c41418cbc91e255306c9975df",
        "c33ade8f77875409ca01627953b79cc724ab9bef191f09ddf8285a4852c99b3a20647c5739e52031",
        "26598ea90ad4a01080a68cb096e5b8951f9930ee8b541384bdadb62526c21f3e0ec01c58db711cc7",
        "056abc83e19274b3545a77af2b7dda9122371a68a045ebaf323569554f454087a0d7a2561b346604",
        "c383e0178bd64aad618a03e8fe27d3a712c2cbef206428a895ba915fc135920bfd6c40475789bb2e",
        "d2fd24a4bcf433cdc1bf24b784218e99990bec7ca73d06c53221125187adb93ab4172b2bec054027",
        "0755eaf31897932dfd1ea253129e3475b7ca4d2ecc421fc6ca3487ac1927bced9de1039b2cf5de1c",
        "1545c42d00a218b01ffa3e5e8d7c3f7c8b545db4e0b91cd199c1632e2e4d38f4447957d7849f3691",
        "bda5040f01ed77c4486ff4e498d5d229d7f47166ad3edee00229db9f6ee6d12e35b37f15e4578e91",
        "108ce2abc943612f00665c576dd6df8c111278dc1a45b1bd7a566e8399d3c9ede946949696f07855",
        "61a310171735ece4afd0cb13663988c3b9ceb4f31bc037b5564b3ed1130d85c1fe799c4063aee35b",
        "68714acf4479910ddba34b0167f02e5e03a89273f428597352b32eaabbca038333d4658a318b476e",
        "51dda2bd79ebef963c309eb730b8c7adacb9b1e03289111ecf5457d2e96db7b555635a89c70d6837",
        "f74030da61cc7bd6159e26cf28cbae6a67bd884555c7b746840337dc97368355896bd7e8b5aec060",
        "69bbe0e175c0b0c969798c08746043ae7dd25e833cf0da204902f2d460e19eefd610c67f452f471a",
        "14d83129fe6e3a4f8f03eb7337bb6081064a8ca67240e9f709e54361cdb317a6754204627b6b1c9d",
        "771c1918be38e4f5a3a47e39baa24ac3842388e93e25c3b35cd242d1ba6e2602c9f6d7da5effac28",
        "a8b9b69b777874c38495062afff10ce5884f93151e49c15875e51623fe5dad68022cc2ee452ec159",
        "5ac807a5ff0e0ca24517f0ee86c28b80f4b49a129ca7a14bc2dd447389b00c1b7c35f59f3197ec61",
        "57c527df03a937a8057e7e0127e24458577b60b7aeba12ed1b0736327c35a3fbf05a45183f22fc4e",
        "723fd14894bf34e72caecce96082bf0fc19cdeb23fc96ccfe9ec8286942e3974c32268e8d8fe40a9",
        "fc64b3f1b7034b3434a8368c67ef63fcef72a322b7914c735b8c938e7ab5e6f9f2b872a72dfff861",
        "1b5524c35eb5f93cbc7a7a038c493404e43246b41e7e3dc71410a6814f1165557a47eb5bcb14782c",
        "b956016d07fd7069754904c2dee0363a0fff41d5f15e2e5d38c099102e512561ebe08c5442012dc5",
        "038997b8f50eb5a5561899d910f4fbe317253837e11e5c777119d1fb82d41e3fa0421fffb9971418",
        "ca595cf4cb3654b7b1c2eea44787cfdfcf8eae3492277d629361a0b03005077e4f8c980642b57243",
        "a7509cf99821fb86e0f2c72bc5e1577ae813d6e576c3dd6a986dd9168e353c19f5dae7dedb430f2c",
        "e45529998dfa5b4fe098ac2d3d0d83f3bda18d401c44cd5e4e00e5690daf17ea733dbe8290b64aed",
        "433f17dc6359d4e5bcb5a947db72e7afd8d8a49fec7e1eb1f8b657f9c82c2a36193f7f645f3828aa",
        "84cd7ba976672a06428410f3cd75a4e9b8cd9ffdc21f0e2a9e388e51dabd416a946e92b60820bdbe",
        "24007eff6e10ec08a8160785741b460a78f7818c0290f0ccff3e456f4b19b8649dc5240d508aa845",
        "05cf1491c7417f082647451ce2a73b1eb933f73f06376f5b4bb0d6e0ed705b88e4b036147c8a683d",
        "f8d90f898eda11479ba954d02292433521eef4dee5927ffc04a0a59065c75042c5744a2abd7b0d78",
        "15e04c29f536b36a9276c35dc07b802e15ae6553fade8c572c5631a2b3c90c6f6be8a78adb542bf1",
        "be120e3b27eeb40ac8b838f878b99da91bb3624554babbbfec19da7d797394445e1ee0a8e4903461",
        "bdc2b550121a005282c40651431fc1cf71ae485cb80fe9abab589d09dad288d7579d6f8d816bf4c8",
        "6c494e10669788d9addc2a83926a4bc1718bb78d3e5848ace81960afc4350f9ad0b6b7590b90de8c",
        "5f7efde6d28802aa9daf1f149aa58a89d675b8384c8f33e447241bc950239d58a6d275f19a9ef0a5",
        "da8c3a6350b1c409d6a93763a3fd180f8ef1207e84a57221780aeed5f8f1ef650ebd94d52394f266",
        "107bd412812ce6c448332945d845ab4b353fa61c52284979c4b2386e9b49e32fe94d91dff663c703",
        "9d7682f71d20021cc2cfb16bef4732e05b270796412a3d61124cb8f7c0d11a05dd869c8f8e474e5b",
        "0c2790adf89f6bd0f64fb3fdc8dd9efe1b662655094113eeb1f75e19ee53a1dc91b8e877ff9d49a0",
        "e481e4719bb225f8088a87e1f5d67d0a91503868c4971e194f4bfe7f3b9a3cd857214daeb818db0e",
        "9ce8442f086bb27baeec7fd9f642dfa778b9bed17aff6b981eb1f6b6d616e74cbbe68d2f8474a63d",
        "f4cb405ec6dfb67d235a7ff7fe7f290942a07c66f502c5c3dd6257c71b47082c0d627bb6069adef4",
        "e37f5e45d4b8c8b8895c1f63b9ac9a708f7fd99b5f340ff1d0578a3daa41ff14ed65b69b6e18c3d1",
        "e3b33d8718346bcc9c623c43d87a6abfc0f3360b5a5d27c0df3d65af20a8f9b3e022b5f01d75ce16",
        "246b8048680c4d2f1a71d1d871d80b43fade43e1c37e721072400bdf00cc720bdf250bc5151eee76",
        "35f46e0207600b3b462d3440a2a549cffea4d195fa25a25b475d8600c8a59b6dcd19e786f729b35c",
        "d8bdc0e5a21790c0e412625f0311635efda42173331fdcfa785a51ea87799755c6dd6ac8267de7a1",
        "9f16e2954761cdf654a56ceaf50536bb7040c87320e8784d55f45802bbf19a872a2286fca4ff83b5",
        "b1c9407015462b98b0e73d40a18e162c9302315b59d015acad557f6463b4a9c9a695b852e93b1456",
        "73b1f4ca65067ca2e0e3a5d0e48dff6d7325db5a3355ab3622b06144f84b83e4d814adc87d6cf18b",
        "f9dcbb2d7c6ca83524fee7588ab240edceddd7d4099b0898ebb03b8073235df9993ac33eaddf8f1e",
        "ebde7d45f0afb5509d904699783aa38944f04f13998aeb962685f67371e5755fa056892737eb89f4",
        "9dde346393a8b3ad90491c5aba13ec2a8c5fe4dd7a03bce1064db3db121916c14ab25a6752e54557",
        "df56dd2f8498d65849bce814a25b29e11591d69683338c409baed5ad7b0b3d82814b9179e8d16aa9",
        "f7c8518997eaef95b6d615b85f81743cad0feefa01f276fefca2520b2b14f0c22236658e3bc843b5",
        "c15ec052477532fdc8ebf6daaf4afadc9c1c0cbfbe3a3c62e7cf3de15dd8fc0c6b2b55af11ecafcd",
        "9e071e2a8878545a68d16d31392ea0ff697501340b752b1c8f8d3e0056c7c008dd22f7bb68352692",
        "240ce26c02702eb9379379372ad811db7324e8efb6089ef22f8bc6a3891f237b933906eacb1a4f6b",
        "398d248c1130d695748bc54ef848bf46ba5f071e35bb5c1839dfe91e2e028c98f83f388fb289b1dd",
        "aea00dd0baf47514d39d91c36c98db3862132cfff9ab80dae750440abb7ec8bfb792b9d8ff105d6d",
        "dfa9517cb91e51999184dbdb3a6885c7ccb8eb676fe8c32394b7d2935ff8d87900c4ada5486023ae",
        "229ec6ba25fd4da8955cfafaa474caed9ff0d48e428ff47f010b39cd1f3889efdc8748816d0e08a1",
        "c6be7c1382b02bcfa3ffdc224acce746e8f1a23ea460bc60413b3a7833b17383ff241e88345f205c",
        "fe03fd016cb2f4e49a951b17337dac1981f215b702a02bdd86ab50d86fdc10e4a567df9f4ed0bca9",
        "5899b20664b94751b41bb4124266d71a7f80e2c91dc2d252d1cadacc5e2d8e1f0e7689e56fbb1c84",
        "d2535db8337bc02af234807cf689eb4451957ae9e8701280a1a7a0bcc3637e9153a2b302c057ebb5",
        "d59d9b3e59e58cee6aed2ffe683582bcb90119be86c2a9c8221308ce447c999049934e9d372a04e8",
        "3a62617ca11cdd60e890a38700415fd3108b5ce3fda3f6a05b109c9c1fa16e1bf9e8eb3af924ff9c",
        "51567ca250ce51cfd0e3b2b13c10f4a12d3d11f75b0c0ec97d4bd0e0e3d66fc540d027f27d589d0d",
        "9cb3b667982766dcdbe085e464551c27be5bca1cf09354b159f7e331e7de4246587b11d1a8f38d49",
        "551683bff12dcfc3f3b09aa16a7c2bb0b7b2070dec3bc37d86d5a231500fa5faa0467e20c08b4feb",
        "3051cb317a0d9cefdf7b3512732137fcf980f86e1cea86773c4afd68de64a6aa5af88a01d53daab2",
        "7352abdcb41443dabf9561cbd9422f75c6d6da1420ce2bb6de889da2c7f87571b7c4bc54f8868a12",
        "5968ac70a7371e9005eb8e74034b7dda2b06fee131770e23f975e0f286d1f878c85f3fdb9526cd46",
        "78677b8049abdca568189928f91cdcc25bc2df3ae0b69469f05d17ec3f376fcc496eb2f8f49b42ac",
        "976f3c018f14354a1dd35c87427b7715df40038d092c9034e697a809fcbe69627aaed576fd5e07b6",
        "63445f719072aaec960791b5eef6e496080ee8ecae7a97c8db4482b659f4339f3a6df6ddbc052634",
        "7a1fa693b9d4ab38e3bac5d43b03e990bbcb4b0218824836ce93631214ab0dfb33e19aa9cd000d7c",
        "933e4d969acfca1c2159d81dac70b74978007cc4ba1387832eefbbf14e800f9c95301cee89971fbb",
        "0ea5a1ce14f936f8204c14414694b72dac90960c4178d2b0df2222ee530f1d54389adc0ebcd2b3de",
        "045f9894c3039067b537e15f552be2350efb65b8fe0033ba59a94e9cc41857f81076cf75b604a3e7",
        "d3478e913df3809080a2b816e26b5d46f898d1e711c6c5d787833b903076bacc84061c8c5adec93f",
        "2ac13de4f3e98cfb4a50d61aefce1d4710af94750666485f11c28eee0e4b5db001b05837e8d30c96",
        "49778a3745562d0ad3aba89aeb2e320b588c1a461598a858e3c2c2d545c7f59f6000c5f731648a33",
        "b6b2f669ffc3cdf3dbc4b16684ab54a5c01fe5209ac0d5f4e9c0b74ee527ca7b94cf709ca3553237",
        "68861dd8d1d770a0cbf9b7419a44eed9c3d479fe8389f815083c105ad44e814c29c3c0672258e643",
        "d3fda25d8ec69b5145d99f50fac1d7e3ab0321076608aad45d32dfe34e286afa09579847e64a0b60",
        "795fe9bdde238953c154fdb04ee9d60a10f98e358b74aeae24f446f15ae0647e9882f928c5808ddc",
        "1536a11ce422706dfbef2348bcdd4c136ef2593090a8b1f79fc33ae378136c2752d79cdddb917737",
        "cd3eebe0f3caf5b2bd7a9be83f7251880626779b7538920ad3157805a8463ee2fb9e913635d552e1",
        "4c7032c806ccdd97202626fe0882dd4504338497950b838a5113e4a0a6377cb0110098a29bd56469",
        "2d7b243df2fdec448b92df0b546ee76508547b5f6548b953147b68ba8ff2df93c5b398dfa9f074ee",
        "011438292095c1be254888eb54894960a5b2790814f9a1a73761249a4a866b529d5b382a543e7409",
        "d52d77ef9b2a88c1bfe5ebec3d868c8baa7919d457a4fcaba1b3c907943e8c4f7fc14af72c05e470",
        "db4897e7d59a5d29a40e870e81b5520972102eed020c9cfeab07655c7d0738a7300bfa4bfefb0c46",
        "2b51745df6ed1c6a797b2d1eedfe60df",
    );

    const HASH_SLH_DSA_SIG: &str = concat!(
        "2e0034908e974ea8a312e0b91097cb8510a66a2c65d99ffe2718742269ead80f5a3dd2b9aac6b0e2",
        "873eb92c4fd6b969af97d0dfe18476b21c00b0f6438c7b354bcc0ef2826811ef9f552e355dc5d79c",
        "2dd277c167bfc34965bfdd5c3311acaecd5d2a9bf38eaa073aaa899ef019bae8cc20cb6de6d5005e",
        "7411807998811d5a8d5f00556ff2c6d924396d05ff5642809c7ff0a634d24f0ce612a13b75293570",
        "762367eff4a2554f587da5a7b2e27ef16f6262ce04957057ccc07301bad41c8a8014d3286cd47577",
        "c1cc4fa90a12fecc3a3d3b38e1a4d3241dd57c39f058004204e5b9c5b165e2ce4e0d0e933019bb48",
        "0c328367e4f3cd4d078b6664c64e25b2bcfce817425d0973c122a9e9bfc93e2151145b2c21081a8a",
        "f7e241a228b15d77ba0caecd9edacf9cb3c7317f623c5bc6ee6af8f7e8d098f1ff25de5d5b246a2e",
        "02a0f3680617b593e05117886967aa7cd4441966fbfe1dbaea2a4506b0b5352efcc756c309ad812f",
        "8d90e21faffe809ddb9f4046b2a6a1249d4ef6d120c52c867a7ad4cc21194b01e9abbe0b3156f4f2",
        "9cc58fb314abbbe80257159027a1bfb4232f6590da0e67f3b51319e0818313c6d9724a5f9fd93195",
        "c043215a1d8846398c0f669b3a2e1c8baba03f75053a2ec594f78fe174b9481ee27d51943031ca15",
        "26c482ce27b7d7f87d24c86c0a32e727b928a3e9772acfc3bb6b278403d28b4824aabaddd674026a",
        "ec93281404fd5a48d3ac30c29f325295de1b52c84a472a9349074ff5d37a7a911e3bb85e2d7d5297",
        "f156fa4b55db25a6b47d9162c0ba9e271dd66d183feec45b448a49804d3b9b1254447a766bf3d3e5",
        "a6f27d3293831732fb11d40a78c8b2aa4c7942dcd5239f3f0d223489bffccc44f197bc44f80bc41d",
        "d72b6b0f657d5fa59a14987da7f19b45cdda7e06cc2e1c46d54f8a9aa701ba2a7a6d7861ad48df10",
        "c058ee974c1dec4911a84e36dd447f299c6960d7298a069a4a2411b911b3a6b2a8dd383fdc267c92",
        "dfc20822e1c23006e7cb94840bbd295f3ee65ffc4f146228aefb97cde396c3ae032711dedf2e628a",
        "c3283ab458a5860ef71a14a61fe91f52e4336d0f8ed534175aacb56faa573e8a187c5f37ca616af8",
        "715f8e5b6789376d9029d57c0827888c283673d27fcde015ae4327da8d3994af16d2fd1daf80cceb",
        "de17268034f8a0184a8bbcc3556de4de3de234e0865136e6bbec031c562dcf04b77b9e38d26cd147",
        "568c45bcb5a96c267c0648ab8535ad78dac6d27251cbc3eec8fc4bac0938e093322ee659cf443116",
        "6ced2a2b28d690105f9d376d687d328d1b892110a2de85118d7c167f5999514125916c1dfbadff07",
        "e372906524f72e8a1db8097d9d55cdf30dac302bba0474469d07aa2e03f30dc5cad9351199957901",
        "a41767208ec0bc19c192aa15bdf57ea5113dbc377c0f54884dd2df992f9058d21bb994d63be663bb",
        "36f81ad4dcede7abe655543d70867521fbbe48c6bf73cb5b901d570623f0b6667bbd3d544df79dc1",
        "09f944acd22370465a34fc0a6137084a0e0c3fc47e84a8ddf777ef078a81627d97824fc343c86d77",
        "07f7f2bc69018d3fd5772747bbb8c0ab6bd339beb95477313b65b4ae257da784845c4365cb3ed289",
        "4f480148eb78b7ac593ca6e3260b211419660d5256315780abf6ec955a8a7e3e86474da2f4af2957",
        "adf258934fedda6d80b6f281a22a343be6172b6b4254be18e2c05c5d50ad8080c926b9a7daa93471",
        "a43cb60b8f9d194417fbabf330e03c9ea9331f92d34947d49a6272108162b22f3fa0bc16967468dd",
        "5359448d7390e7b7e69d5c9c75f7d84196ccf2e840e8fb3dbde9a6d0528361b3e9dc2f6c3343aca4",
        "b6c96b685a47a450282119711695efc48301c690543e6a23d675a9d48c5d2838a10aa91769e1f7af",
        "dba00f2812384ae41077af81b0d240db3faaddbbda58879f831beee825b216fed93a3d961b8c610e",
        "365aaebcfc443771159a606caf13042d46da22e1f0a6a2d558ab19b7629a787750ad787faec47eac",
        "a0583182cf202ef2bb5e27aa766a74101dc4d03ef06900cbae62823277fe052415545a2ecc5f2d12",
        "10ce7311b2432d20ded6886497ab88ab07aa7fcb6cf0013e638553d1ff4e845eb2786988223c42b7",
        "0f3f0426db61f325c847b3cbe0005055d32cebdc102e05effe0596b23d9f5c0b2369efa3b307e512",
        "f47f54c3025ba893ed55376da0aec52f7b09dd764a618b665261a5afc3d7c82be1fbf6ac1a67645f",
        "2af9ab1aefeac8fa3bed2900e999510811f6e4c26be74a7a1b32b13246dc23ae416a48ea443f45f0",
        "15d7b09eb547f219c92d556c1e0ff0f140d806a7c4b76fd4be86e6b4dd42c6c855f687e50237da6d",
        "4474d04e4759ec83bc90b66e46e94bc430ebee833fd5d10d890bf6f5848bbd3bd4bcbab2bc5520ad",
        "caaa655e4921587329ca28717b342bfede544e7bddf3d2e14e30cff03d0e829945228254834fb767",
        "62494d5b61c12b021374f568670a00fd375dfa6ce7f266d207b3007542a75c7e82707ab09e23db5b",
        "b252d7d364e59723ffdf5f917e9021e6f134a048c43223128cca16dc15f8aad4db641e0d59c25ead",
        "abc3c556a3f9a4d81908aa54c6de13f662986ff35ac9aca9a05b1f09a802cd979c1856a444b1b41a",
        "4aa201878c88cb63121c8298a9a594969c6093e1d054f502053048f4545dfc9a33ca62d581803d2a",
        "f92e75adaad415268df8f22ba77f168a8b915522b9bf3da87b9a53e30a4cfa340515ac8f443804f0",
        "5d34b3434bfa65620f833c9d5ddf2ae38ab5d7532d47a43bbf62bfa78da3e73ecc9f4119900f711f",
        "0d990c1561976d4079a4e0b382d45fe35c03f8463191f870b96ff128f4efff52ac27714ddac67d5b",
        "b8a95c3c4fcca5179a02f0b237686767e29ddff41270b0d6b21bdd9bb4fe4bf4d5249a2ebd917e05",
        "53caa8395cd813ce3b86170ac62e996637769f7d708c594d7ada9e1c2b5c460eb1fdf77ee58b66ec",
        "cd731a7fadc4fcd16c721edb790326b824432c617292a5f7878e7b13101c7742226ebb07ac40a5b1",
        "393169baf9175d7a7504ad54838ef015efc623a46f9eab330386581b7cde2ff28f428178fc98aaed",
        "91116764a77f960efe8d4ff2c97f1adfefb48c6b3687a283b40cdc870301936fd8880a2dbe6b9ef0",
        "706653efc7ec967198cca6e42e7266ab3b362980db4fbe880d8d7921dde5bad9f42c3d38cd701f03",
        "f4a82cf125bd0954b2e8918f94be440e4afc5f711f65c130489f5477328dad0cb65401c81da04e7f",
        "b6f3bb2d5e045698fe05926671df02f367673fb1c6f43c615a5e2d5ec4f307aef1d29e98fe84b748",
        "ccc2c4eca3e839616b27925ac66ece56a33c172183eb0b93826ffc628568f1fe3c3c1b49347d3bac",
        "143b6fbe0d370360f057ceac5a9b91d15fe54a019bde322078fa905bec019a4a7dc42b3b56da96b4",
        "df2763a42be06670e22c3592baf89d30e1372e7ffd78e4af537582037c72bd9ed3d705e4f64133e4",
        "45bae5f92c9148e5bcbdf8b245683a881508584db10f82bf75f1582b98a8759cc39a5363f71eea91",
        "6d3b9359eb5d4d0198f3eaf3dcdda58d958140d4b80d9648c7146f211c5bb8d5a8280f6970c71d47",
        "2ee6b644efd7c788a0c2b13b1e223f516a342f3dcd3b7f0d9a1390ccd5598cce381a33d640260f15",
        "533fb59413b691dcaf5604072b1868ae313baf4c69fd901549c9000a481a1b34dfc9b3951b844d0d",
        "51727f5923a410d68654331aaf48f444677624413292e1b3787639d8167be18aae896fc97eeead3b",
        "560d143553785843e0d1c9ae5fac2bc295792542f853efdae492d71f3755898e731ed0996a67203d",
        "b3dc4bffc56d6ea19167249bd90a2995dd453177b132c7195efaa550e465b8c3bfc464a72251c3ee",
        "334db3f9bfb9ad64f0d2ed4dd427de23e081c5b49caac93ab53b3c88a6fcfa9890cd866aeee70a6e",
        "673b0b53842d7b2b7612e516330ea2e82d89344b3cfef0a387c0649addbe0c4ac54a791ddd306e0e",
        "4858b4b951fc6615cc3366d226585f7c0ba27c6b848fae6bb4409b961d915cbff42a2a3a42b2adea",
        "3f23ab55fb2fbb4d28fc42b9dd835780b7808d723bb0a813d281d852c99cc7e3c379290c22b3fca3",
        "b1355906ecba8eed79d4b8351ab30f131a13fca4699173d5caffb907e803a9f44716989763f37aa9",
        "1eddaf5da563baea52beb6bb7b86b758db15984a0c51a44290c35480c19acf6daf38783ca33c105f",
        "ad1e1338b5b6d4bf13a79f5184b1111a88634ece1d627706df809c6520b19bc22fbf5d452385edba",
        "498b4f013b95cdf4275951e5a19835315a7318f04735bf601d8bf6868621901636d93f46e1fbaeb2",
        "2928f8da80ecbc1eae0487d26572545245f5ba551d7238817fc6d845803b5c0b57173aa314b935f5",
        "4a0bdb894ad34a516a5b5fcabd47ac07b32e8fda8fcb0997c51624591f483efebe911409c376dc40",
        "2167d234b07cf402c2c27b731ea273506f3d1e0464b106837cdae58a001b8448b2d16eb3711f3da5",
        "a903b593fdaebfaedcb30fb9f0eaff1c57f12482e5894f8f16522f251e8c676406e267c1bac18bc6",
        "36d579d251d5eab08782206e23a09ff4bc8244c1a09e0c3640a5b10caedc306b44e23c450a0bc7a6",
        "78075f2946e16b53cc0a11356af3d0b8942074cfecc99a48c9dbccd0f6bd133eb9816dfdd7c06fd6",
        "62de5ae74f709340d7f302ee41ae83a1cde0fc6aa1a014f47a16d2c6207c9e7ab6628f799b03942a",
        "0c19b1b091b6ce172401e68252a0deff23128cc575cf7e7117391ffa5f1523516116d762ffdf69f3",
        "bf643134fa74af077e42b60dd417ebe0cb0061b5717ebfdc6b527bd67853951aa85f42b114bd885c",
        "83d87bd6f6641b7995b3ab14188ee0f6599b070d7b26eb032d53b3dd4354ed4d270da1a3fee6cc23",
        "fe9cf648b6702ce50b35d475debfda6919cfeefed7914e500a95b668cece3aa02b47d30f933c8764",
        "389688b0eb27b5841d38798c4a897a236a6de16fafb08cb8320bd9356a78f8ee3a43c2c9f3f29163",
        "78ba5c46cc900d784dfd7906c1dc05eebac4684479c21bd04fe6baa51e1772132bad38340541d57b",
        "2e48f7fb9e2e48370442f08db6ba6d5af4a722eb6130f9496d5e9183e0d135061c46d53904030b9b",
        "5d44e7faf743ca99914455c9495a556c2c1689fafbb581fa5296c501e2af2f0473c8c256e3342017",
        "5d626db067141ea57dab309a2ebfb2fd649ef8aff6bbe42e9ed826edbe277e09cf020fa1898aeabe",
        "7ff9ac282018c04e0ae4c77a828cb511aefdf7ec2cffd0b7e3155f2927544d243e5d9ee9c86cf617",
        "05bbab6ae80f1c9797a5cb89dc11549f51af1a0a685400a262f5e748be76dd254f380e79ff9c699b",
        "8079dadd5c39fe5c992fe1bc6990f5e3b1f4fd5309b49da91b0448c92adda06f5e9227bceffbc45b",
        "1a26f747dc4fd2528b401d52f511a8ddb3ee93ad4298c6214e691f67eed71b71ff735fa495a2c261",
        "6cf5a4d43a451f6a49d0dc4c3069896405839326d6e3c08347bde70696c47ae3fc0e84073d6141ba",
        "321e5083ccbbae89784b4bfee210221bbfb5cfdc39c9dacb41b15d0c21b4fa065ca95fdaf88a2d70",
        "89d39e734f5b47a6ea660ea90e50b6dc1095a477a3141dc826934ecc1c54c4ea69d675b7dd39d164",
        "04b6722c43b5efe5224bfe0e94a7af46583cf9ea25179ec1d6e17a0b28727a961d6e0fcb6a1c7ad2",
        "e1a5295bc47649a3cbddfb1c0fe29f5992862e728de48761a05ff6d090dfc26f6485df1c55b52a55",
        "a1917a2589913b1e801cd29e3872c8f3c9e2a7799cacad3e8489e1836bcefdc58dd68a690ebb14c6",
        "8af9b937596dcb2c640658295b9a86a7d1c8e3914352e7578993c1dddc3a967404833ba625f5ba05",
        "44d3de58534a88b00c413c5492183c964fcc80ea7c7402203f634dddfefd9e5f1103084fe212eb85",
        "cdf0f001cee9d918485dc0becdb325d1cad3f0ad3959c1d311b8c6f0993422d3ef69d7f2fd52f48d",
        "0988d30b8e41203728d66835c46b6e65c5abdcd338f6980a51ba53da8f3d52ddbedc6cec2889c70e",
        "e7fe0fbb362a1e045441cb3b89294f9d0964f59bcf3c1ea27a73de940b4a7e2c1e3762dda4de9430",
        "ca54bec4ca55b94852cc73139e1cc85fa6abd5a0c3caddd762930fc6019f5feb1cf50a433405ff31",
        "c07cdb4bf5eee5360bc77acb713b6d0ce835381b08b008c00b80a80d63a3435dab6e091d15114d56",
        "9d567a4dadb57f5d2e7bf602ed46ed0691faf8aa8aa06136534758f502222cc7e0fe90f3cfbfa154",
        "7ce7e97b23e116aa060c90bbede061b3ebfff29e4d9168956f8dcc1fb9bbe91e36be2fc1384ba3b9",
        "0e84cad4c2dcd4902e167877ce7184413c30fde0c099a8779cc96e5cfb1b38c4553daba3c555a0d1",
        "0db976f19c0babcdafe9c716399bf78425a262503ea3634a7e2b1649b61a90b8de879f35c096a0dd",
        "eaa4d9e6160100ae935c6e1fc52663711024dfb017011735f84934e90b09cc8101ee703b6736e7fa",
        "85ff015b0e9381d155efb2610b32724f73409acaef515ad46c83374ea5aa2ebfc06198c43a759945",
        "bdd5ea9677b5ad32c9d54f1b30e54f3d7fcc3c96c88cbd4a3a9f5ac9bd75fdbd76b53ece053c7f53",
        "3756ae9bd9b6bbd888bb21fce85c191744aee60269c4802cdd5f5ede3daf1e79b12092dada6391d7",
        "dbe60fe4b7c1e4380738a980489ea78be318fa2aa4742fa190b95f6f67461d29efaee55423b70ea4",
        "c4f26f01c50cfefeb9d93d1801f6b6badc8ba62028667c401c7913a162fda0b10735011c82e14175",
        "f705ea96000210d13be5a2d03a99b9412173d7485624f60a3d56cdaf061366652378b969ac7f59bb",
        "eea37da20463827bbb8b0d92cd2502e07e0ff3933b679a11fad069695bd163615a422a47ed7cfc59",
        "fae4468bbb11c5c7dde3042c8c65b473303609e5166cbe6907c4694d120133eeaab7e3b45a9d1848",
        "4bfc88b9098dafb2e431d2a94b2246e04ff869c808645d8ce99e3a4bc8a268d427d7c4e230450e10",
        "9f9826e3155d36f59a30dbaa09db10f24644d72739d0f46caff4c2bbec42661ffd53e37807fbe499",
        "89c744aa9428fb92a3e0b76d5517aa0e4b61ae6073f16c202a12599026a5865871f11c8bdadfbc11",
        "3a932f6b18bbadebcde086405d4654a767ff2ff93f877ce9a93f41e93d8040bf96b9bf11c06bcdc5",
        "ad08e9378aac7f77721216f86f84af273ab7ddc4bedc54679541b4b7de9a461f592536e40a8c7fe8",
        "15052f5020e0d908d048e0186d443aaceb997e2dc5e699adb8f906ba9f2c94a6084f87b22efa62a9",
        "ea816685a3e7146e1971b407c3f04fc0ccc4e20ec755d5fe3c43d838409e8ddcf384572cbefa192a",
        "8d933b00926c583f5a041dc74e381a6a0fd2074c7a1d9902a6c200747070f83a69411aab2e4e8f49",
        "2e8f970f73f95c5dce05d195aa51c6fb7b6802bb53d3a35beae1871c14471e6d3ce5ba31f8e181d8",
        "0503c62cb247f52d3c3fe8824dea35322c1c1222f8f9b3e7614de79cb408d8b1d0f84c8a5559de81",
        "c01f38e9eb186879b98b178be3dee5dde29018d1f8dab83be341a46ad30ce85932cbec533b445b2d",
        "f4d3020d6f8c36da252dbd3c28b9a24fe6717f9e805c042f4e6da6000c9d5519c0bda0ce1830cd40",
        "7b849e50677a0ab58feef5b3cc67988a8451df694140bf9885cc2d58e56b27429e9cb2e50df97c13",
        "eb0a05002a2b6b4025aca8708b7bf8da50f64f1f15cc4a233d8ba1875559026cde216cb397287bfb",
        "e71b8fb4ac9f11f05bcdc3c3c1d77b879ae838fd9e88cc32e161d825d719164aa50e68a90b9540f1",
        "f6a8f0ac205f51fc9e7d6b597f560a1b361737a55d3ea70848a8a340964a278c4b0ef133bd794dd1",
        "2be7da0d01d2557f6fe1024f31ecad976c31cde75b06c0eba3428f3f17e10a8f8d52aef38d18da5a",
        "00f95f8908b47a3195c16af3c785b4a344792c6930bc55f70b24a48c4e21c3989491cd5580f4a2f4",
        "ec68d3d03ca3fa17925e3342abfd9c23368b9e166c982ee3d8c101f91e57fe104c70debb2e62bfa3",
        "1cc3889318eb3c22336619af50aef252adb4dd329b3944b3d672e5ca7fb2db8180270f618c4e2b9e",
        "034b6ca849cfaa288e37dd61bf63026c931a0c968f1acaad30151689ca25f6f0c11d5a344ccaae93",
        "dcb51d15defb08e95bbd985582c01d58c44e8faa193ed6438a62d5c2a0004bd68505278393ed782a",
        "7f9d18cbdfda521e0994f84e2b428297f26d8ac7ce59970a488b3daced8503786f25d48e8616c32f",
        "e622876ac01e729d9ad32121dec11ed6bd9d96c543cae189c4c0533cd0c6946fe3cb99b28f4614e6",
        "52d094a7f4f66f7ac938ca1f5705a6e1e061f14b2364fc13df741c396238d16e38df44834fbf03d4",
        "ed9b0bb9eea6372ac3141d4f597b0ebac05fc7409028ce9fd939116c4a11f8374d04731cd22544cd",
        "bde8ae713b22ded9fa27999e7c4321ef8cf9271051b21d27620802fac6be87b185e710820f00f093",
        "5b943ce721aef45ae55062dd50145abbc43b7c6c637d31e62b9ab42bf10c6af386b66f3b2a5e5d3e",
        "7007d6dedb12497d29eb8549fb6bca07fad01e5dbe0ce940cbb6ad7ce9ef4234547584ecc9d26fb7",
        "808af2dbae2f79debfb2d614488fe59fab2c912af4948d10a1c2dcb7faab544abcb3d0997216def3",
        "12fef55e0895a34cbac2680b6c54d3559669ff16820e478fac41aeaef8bdc7f9743e1047c3387378",
        "eb4dff1cfafeae63354748703367b0e95646a5d37d8a03668fafb73d9682046ba718ca4bf824399c",
        "395e59d67cf1bfea9dba089ae101c4404ac04376f917b591ba1d1dcdff5b190ea63cdcf308f816c3",
        "efd7acaec15fa005d134c6e1b074003e8cfe8d76b8eb086a4a24ee95d19de0a81726e827b1454040",
        "d3952698c5900b0993415e337872d1191a1cdaa8ff2e1cbf9db731e3e2a2fb9ac7512f9991eada03",
        "0c18023c196fb6247627eac2ad0e243ee754eba0560b5deac7efa9eeda3eb355e569319900dd14a5",
        "fa8aefc3def23851efabbbddd84d1e151fe76327745ebf4fe125336945c0a97060c556e685021276",
        "45b7e464f92ea041d222ac2f9c5bfe126af67dba6eb969f76a66c57203af69440dba22b755058b7b",
        "5d570af170cdef0b54e8399211b2e8fcac1811ae714c9466c92f32d566e0c8f105fbd69b9ffbfd6f",
        "d9a1dd37d5f63bcb1530701a5de93b06c40bf6fbff13587ff7faeffd876e6f0b48e1dedd2a4c9c29",
        "fbb9ff4407c0608d4d77f184df3770f25e5756fc621954064c941ca56f2887492458f70abbff40bf",
        "cefd948d0d4d5c8b848b37599385b19b7dece0f1686b95053c381e0f0a2c7a0f46efd8ff265433de",
        "f15254fe9bb2272da1c5724e10eddf6aad261a3a322df7291e066f2bb2b230bff896cb3338ce7988",
        "ff8c1a5d2a78b2212319aa34538000a97cfc322b1b1aad4953a7b003e44bfc99654e98b398224e2c",
        "2c287dd34203f6ff91912a30f465c4b97d9f70e10a274544432e71ee5475f8d9061dbed7da390dc0",
        "a11e5c39600c95cdf3bd542349c5b25ffdee3bd94cf0e4e42f0f9fab371e405bdf16b56ef6418da3",
        "096463c7ec226dcd34fd3e8d15fb228fdf47370ee23d6111da0e43fe7ee6fd3098dcad40809d9c4e",
        "be3bb72e71ff77c04f0299a010ec8aec5fbe6f48e635c674ae3e7faccbfd25de9370f0e4e395ac23",
        "f8d344217d55edc9cc18dbd8ff3bac32545b109045386005c550afe3745869d3f8ca6bf5bd055eaf",
        "56ba3137d477282a8f349dbb0fbec3268318e8e6e7c232b905d39ed2c2f24833452aa2c3a652bbe0",
        "1ad4f199812669e508ad0ab3e4b2d130ff7293cfd1b66bd3d23f0be9a826ef1068e2b687724d0dbb",
        "f042bac9792dbb4f8a7f4767d165c2fd3054159c8f4f8ece0df47f9fd14758de63efcadcd6edbc5f",
        "31a306883adfd6c24ecbd04503c0c4400f1e48411928767bac7b06b80298fdba2ec8078ce1338eab",
        "3da58b8cc7214df8541e5385fa9c0306324435367bb4fdcf48c5bd9be6ef7b2e9e53662b47ed58bd",
        "a058de897d842a5553b80e4f482d6920fb0b53394cfc6fe2c7d0921aedb32792f15d2b31bff373fe",
        "4e0e26606ca960801a142a08bea3e306b60b6d4d02c3ed30c4751f3f83f10cd779640d842057d6ce",
        "a55e77aac7b54dee5162474b6ba4f078fea91d6858f765174651aec7002ce4c37c59936ebfe283aa",
        "5bdd15bcc44a2f3e2fce469749c11bfc811747e3bb4b07419d02c2ed8077a2863692a3731cabe98c",
        "e7827ec72542e338ca1ed4c63a9b36ab4aa9ad4922a33bbe4fdd2e23268530fdf8f24f78a5579cc6",
        "c0046c4978dbb6c45477aff2357359172e992992ef9fa60c982461be14985160dafd9d6eeb9f7d6a",
        "9d1b0bde7e7d9dc8308ccfc1eb02126e4802d593d13be442b75fdc44bbf23580dc52e052dc9cc562",
        "cfc79198c352cf19e0f17c933f2c8dda7d07a2bb42d7fb9849ae3251a9e12e3f9d6d4f888b49873c",
        "5aaf204bbc1b4d40319f1bf3cf82bb0874c0d6648a143bbf8000d707406b5efd02da97ecb6994028",
        "044ec043185c6b695e3ebaf8e201cd681a78fbe1ea6e78be111debe181b072ae1b89cfe2f652e957",
        "83aae7b7bc7353bdc414b7c263e8e94a0b7747b512fa12678e723e090b84a59c08fe6b3dfdc6d4b7",
        "4a876aa1307317552f259838def062936cda26261fd88fd09335202baaf7fffdc4a89d82be2f24e0",
        "bbfdcb968d19e13d3974db45073fcfb969015775c8b625adcf57099fc31f88b73d5746bc0aa39461",
        "2c4d1ac53d493075f441a7450e1c9521d621c9e5583a21fa02d01eb0d6b1daba582fba238f5e8820",
        "c77e8605a46db4b06aa578d91699e172cf2450748ad37707528f59bdf10334b4ed60087dd03564a2",
        "cb32de59c91d429cad9bbdc0b3cb7b1d0d3469cfde9775e5ce0e4c5f2cbd7a86c81bed1bb960cd5e",
        "4af268fe92d28f029ecb9ad816da519c6326278a153b29a1b6d198299cf04c669ef5edb57ef21a42",
        "9938db3c6d649f2867b8b59cadadb784e57b24cd5511632d4f9bc67cf99e14e8312d0aa3864baa03",
        "97498d70bdd6c49fa40e870e81b5520972102eed020c9cfeab07655c7d0738a7300bfa4bfefb0c46",
        "2b51745df6ed1c6a797b2d1eedfe60df",
    );

    const PURE_PAYLOAD_SIG: &str = concat!(
        "5d116ac54b74557d23723ec9e123363cb3641f983c5eb322718087935b99136483c48d8597869f30",
        "28b6a44d4ab482bf276f3030137bc82aa00cfd002c039532ea45f49c6f47cdfdf8be9854b9419115",
        "1a7dfcf8e7d448a3b537684b87d34f2f712a9e2bf4bcbc91745b715bac8113366c35a4d2d77cc123",
        "d6a23b8a983164505ffc1cdbb0f3f09826e734e574ff41f779b23ead3aa32329c48dc10b099493c5",
        "b36b8d80c0c68bf6aebeaf34eed256b2781eb2c22c4bf81f7c5eabe39aa01ed22116c64e430a78d2",
        "fc950385062081f43ddad436daccfe1dfc7225206fdbf91b053d57ee13494e66e9ac1b74fec38db9",
        "c681fde0e38cd40894bbac97a007fcabb2b71b29cdc77ec13466b2345f72561ded27405ca2f491aa",
        "0e5efc67549c96cee62319b75a7470849e630e311c19153a9dcd25417e5c8b9062131947466a891b",
        "c71126233d45ce563e5d2dafdcf3daf40c62f8b3cf293ef944cc7d7ee5c15ebcee4923a08b191fa4",
        "f2a9fc8a54338bc04e556d18ab780531d0e8f04a92bc4487fc6af00c85d260dd77cdac3c3d1f8880",
        "aa0459d8f31009f54c1ea9ab21dd8b682a282ab7839cbca9cd66801deb082f0081a6b0857efb3523",
        "000b2dc3ac77ff1e5da8632792f423f63ccc1882c6cb68617b700e5a8d5bd709ab5cdac906428180",
        "eb7348b228fd07cdeb9b495f206519d076ce6e3521390d2753f673409bbf12ff3d70baaaa57ed94c",
        "a44956b7eb6ac7bddd7711c802e3d0605f2356181e50393c03464a83b90bcc4b4ff4a817dd7f195d",
        "9c24143d0ca7c9231da15f3bb8236805ede5408f370759f1abce7326cd2d3bb989cde8de07ac51e3",
        "27643ed2d17761392142d5226e9f061e6f8ea2dfeba97564b44b1f04d2b4da92ce78d3212359c0b5",
        "0f4f834266c9428f925ddb9ee2406a1500c15136b86aa2816abb593d21b6a16a7511a689e3c2670f",
        "2d91f73ad7610e91fe82d64e7033d348c5c0433bf2895b2757f7bbed58297b741da771553c66cb0f",
        "fbd0666ce39eec2131b3657f7c3ca37b10ad89c788bbd2d91aad6e1c0bb0971734f4f35d4edbed89",
        "58fe9ae2f9bbd8ec65e43920d1913fe38fb14020e9c9529c5fe308810101607dd3e09f6142aa9e0c",
        "f0cbba9b508b15940e9ca9de2c0beaa210a77d4959c8284e5c7632e0141d64bee08dedc1504b622f",
        "1c9a187fd59e4dc4e0eb1c12241174fb0f0a568188ba15b49f176aeee17a6c96b7aa59c4840e6e66",
        "46a2baec1d8fbb0a8982ca2e6d43809fc4309088a615ffc366cd0c74737e021380fb7f5b8c82f91c",
        "712c3988a1dbca93231c8999d25b8b8703f8fe0a0f01bbbc2d37c5170b62c581c97ff307ec266d7d",
        "a13c9a22379dc65df551a511417e49e02f95eef7710a7c80ad35b83c69f2c83ac3e80ac2b86cff85",
        "5ba155af73c604b9de407015aaad14032f763087a3f7bb547859d9bf68d7c99dde0d8661ea9df93c",
        "325d26a334870c45eaaee77fdfc67897a33c61ab3f7d4978983a54a6750146b98d48da15cbce6282",
        "50fe22e7d2761f737f123be3385372ab5af3f431cc771ab9a8c62783cf032cc6cf590e3719a9a40c",
        "8ea9e9abe7eb2d6ac086ebaa4229055679838a7de36d7fc7d37cdd57ff489328897a1135861a7263",
        "873569c21ab01557e89b728f775b4b6dfebb1d3f6d83e2ad65b4c734e564c1f842227c75d11443dd",
        "c62f28e62a82726ed761f851538697649d67d8a6c09e8a01290cf3395046ea0a6593a65de3ce562b",
        "784a2b8299f294fa14d13fb800530886436d0bf3ac91789af7ed0c251684b201fcae1214e9341ee1",
        "c89c12ed67ca0a451473835107a2972f9aa1f023f87018b71e0a422fbead13fa1a31967133bbf292",
        "a6afb2512ce6bf5ca92a6d74a35d61da323b8cac435ff227fadf00a04e5a7d633c85d100d1ca37e9",
        "22f592b513a9cfea8ad130184da08e53d89437fa44ecb377a6fbfbac75114934baafa3c7192b4a0f",
        "36792e638de3e31029962c1849d24e22b95bf93e240556f82dd896e9215b4cd489dee22ddfbd242f",
        "1139ae772d58826b19a3592cb7beb39ddd63cf857a36c17c4cc0bbb9e14d31162af758108357b2a9",
        "a158ae567b15083705725cd828723bbccf2cd6a10fb71f8433887f3b844c3423f889d959c3d8e512",
        "24ac7b0845a210000415a65a0fc93be24253851ac28196a2574e339809a6b6f1ac33b6b1ee9266e7",
        "adbb29d7d04a2e8fdb0b64fad0ff0d9aab485400f57291d344d423f172c19e6889e3619137f93b58",
        "7d69843982279e6cefbb9b20329e4b3f6fa0916e170a4e1eded6480ee7feb98194769c8e620e8788",
        "1f4c66aaeb13898bcf6c765368289d2b68ad55a4b45b27a935214824b97608ee49f0bf200a510468",
        "123cee3f259bdf76dd982e82246302c4d3048f2e95eb844e9b18c92455a14f8b6bac75dfa51370a5",
        "9eae690410b206c5380f44a72cd6c5251fc604b973a288aab379f55d01e2fb6e62f2ac66afb4a166",
        "b8646631446649e0a10c92cbcd7cb9e4b67d26dfcb1b8a38b951485dc42c88f967ddc610bf52be86",
        "415619cf15dd2da3670d1013dacbf616ed48bf826679ec05febc1491c1dec7b327261d7f28f70f33",
        "c051e0a6e31f2a4277ba5126fd5fdbea8dee9ac56e0d50fcc966ee326ced2b704457778d098cc168",
        "9a8dbd0f5c9f01375a45e6591da46889bf7bd9ba4996daa64a8821ad5a579ede071430de5defc5af",
        "e71328896559c1c390ea5d9f0ee51a814436acda9de3a621a9702f194a8f4aaec4d1cdfe1fdfc5b7",
        "cbcb3663d6ea7cd0b96a4ffc21ab81843484e089d3c021f413e3e53adbb339dea5ca5e36ace86822",
        "3ffd0c2d0147af142efbfc257c7d041f84c596426957098074465cad0714768b2dec7c0300cf1c9c",
        "6e4537d2151306ed19086d44fdf3620c6e7ab576fe918df0c38b751d02a8f590653266fa5f9cf011",
        "ae8309631bc06d43cae9be845363d22138382db1c59efc823e315453bc4090c515a13a17327535af",
        "7b090b72f5a28a0d42549de04db232f181096940ad90e8a1e4cba19a6d199ffd89fb6ee93dc6b719",
        "f96e0bc7229b745824aff309caa0965e176f64ac6365586b9187f726906955c1890645488af4296d",
        "1a7703054b47d6403684808e51bc038681ee7a21d723b4dcc36063f8e433572318e0e011024661cf",
        "ada3df1c2423fcc391290dc392a826dbbc8d7e85ca02da651c820ccca21a74100c937f71f695ae06",
        "6fecc7fd3cb30ba172eb1efc3a60cdadb9ce2cef41869db3cc248ff7cc4fe3634eab342a778e7166",
        "11b304a274d06b56d234f1616d654d90b964861d9ce4853bbd08fdb1680868e6a058e650da334c71",
        "7cc30ae49bef1b6838f728eaf8a81b270f9f29d8ef0725b39d152bbc6e185c9fd6b1450cc579d716",
        "164b6540eeeb31e1052e4572e00c6194e9a3b2370a30b45dd85e6fc1251a4bd9857014c1e157e266",
        "9772c12d822d41f10b9598ced1334f7e9fdaccf9078c697d3d54e15d1cc8f1c29e5ee3ec579eb8ae",
        "604fe0a5dc75679ff0dbf3261ee8a1bdab12076ad52f830c2bffba6334591612d6b895edbb5a0879",
        "9808c2358da8d7578646bce72c08e7fc196fba0e1f12740d45ca8359d26bf24cca32dec4753ede04",
        "6a2b6a2233aa34fd42932c4ca4c0ca49079d2f000ca69c84da77a4148883fb8d5536ddfd987193c4",
        "2b73368493e7ebbb31c3d03779f5e5467bc53917cd428abe5b2904d86b92861d4d50261d21a42711",
        "5d20d1ead0b6e807539e76cfe4305ac5408a991033f4c705a78d97f43fbebaed7cd8eb52d15ff6bc",
        "1a084785c05851e148ce93c1bb743eee38d0d5f42de0771ff0b39e198d6fa5d68afa7e31c52c5e9d",
        "213e46e6d349215991440bb9979e3dc72628f85a600ae3d7b058fc8887c608a19a8c24e71c76da63",
        "5789e921ffeefb8010df9be72cc6b2d5480da85c65534e243fcfa866f8db94d9fe80627869922cec",
        "41f7e02c133a767a98cf7bc7822a1d0ccd1e9a822e8dfa29927a5d9ea06383c6138e65adce1c2790",
        "9ccba1d901573b9ba9a4f4064e299258e9aa85fe4b5d035a3c8155072b9c11803273c6af1e4315c9",
        "2df7c6a46cd9d190af7034e6b7259f9aa5dac463c926dc75806abb08a786d9c6cfa16867a8559149",
        "58561d979ec9d31dfae52d038cfc65d853ed9febfb1bb141509749b38a27628c565cce7d65feb083",
        "ac2d3e3f8d25726c955264ee78f7e962a61e550de9b22dbff8f7da6470cc90d7050c86444a489408",
        "ead5f13d42c00abcfe1278716bcecf965a49f9f95a546eb2b20602c890eaeefb59992143672640ad",
        "cea46a41ff63204b293375bd5408f191d7cf33005d42bd1c30cd31d9098bf7db3eed2bbbeea23984",
        "4781300c471348be8ea0dc53162e330ee5b5947fcbc093bdfacb493e4ab078c76089c2ca392f9efe",
        "3ed93042ad670f1bef54de878136b33f8ca71320a0d65680fe904328db1c3162b5b8629371a3c6d3",
        "02d4fb6a0c922c799b79cf3a9117182be4e21d0aeec5fb95511bde421af4126694cfc5c89431f09b",
        "fbe014dfb634c71f131c7b6e0f272409d8fc5e4f6979a93dce5d5dba9b553adbace9fbd4cef5900c",
        "e592bd32a870b2dfc13291d550be574a769af5af05da02dca8386ad91ab63e03f9223b97bf4eed44",
        "0eb00392d97e005161b92640458fd9687bc1ac3aaa4a3f7b978c531b172a20220db8a7dfec901d44",
        "b706f5cb65468c69e25b2cb6a03e6cc767500c05f96c0600c65a4c13141c67723b4578750dfbbd18",
        "0b54abe6b8eb03563c2de5e165ae44e3839a0b9ac2145707ec036abdfed14230c86ababa526d167b",
        "5be34b43e10fde3aacc239c742bb9ab329936356c8d17d1cd651db17e0555c1e89decc5dce04678d",
        "04a78806f9937e2ffcccde155fc5f3f8b73aa0f79779b28f3563a1909bbfb0805a194225e676e667",
        "59933c4cf7fddc4598eaedddc575a4b17bdab50cd96cec534ae7d2961614a23371bdcba0b3b813f0",
        "b8f80558baa81ae8d80856a61b97e4881df920c05e3310b9f7292e98f1e4ba45d9d20114200996c7",
        "2c5e9a00b3ef6e3df705fbada53fb8bf437495a1c3d11d8ed4fa419a67e32fcecb6fcee12c83e3d4",
        "c08bd3872634e6049932583f3f0cf6ef1497d5fb4ef6559b2abb7a3f7eb5d1ae6e0a426b8ba71f20",
        "1a6d008a5de6e96748dda5d758d47e5e2e95d992df2e186577deffa585771cedf93e5b86422688bd",
        "795a289cd3a409164096e46a5fb316281ea3ffa6a925c21f5a440b3aceac0ea3678fe3d094e9b3ef",
        "371cb61032370c5ecd0a35edf4119eaa7c67e056d19cbed4946ffd72fbfe3bcbeb61c4f62795255a",
        "c853a22bf0967db2fad634ed5efcfa8f94f3b9cb57cab5fcaf837d5f3b0c0acf03be07de00f3d75c",
        "cdad931038b4e8ff8da12dfbe46b4162051521f4dfb90233aa30b3ef1a388ec0008b67d8eae08909",
        "dc4058dfd7990d6d143d6b99329c5c3fd59b67195663483c0f1f00078f08f1665da862926a092817",
        "98d69de67949badb8dc395aed9bdf6205701eeb45f37909a2888c7c79fbfd19e02aef1e067add4ff",
        "f5507208cfcf4c916d562f5c0b158df8a16cf9de1bf374aeba04e6041c4ef1dd7fd19a019b21a45b",
        "c15aa0b68ae2da44ef2a1017f45df97ebcaa0d9749a0b291865f3e973305f2418372dd7097e1e7dc",
        "56bab4759216ff46a210f7ece737bc0c1a034e5e118db1186594f1fd99f6bcac96d052bf98e8b849",
        "79b12a2cac4a774e6caaa6edfafbbd257dfaec5006388d9c67832839a1241bf73ec61ae23e6e91aa",
        "c24569c7df88560a226152c6a3f4ea81dc1d657528fc286c7ab42fc82047f4aae1ac4c9e7936a10f",
        "a37acc4a1da4f53345dab7d9f7a0f32e945000ab7610dace846638a65e8899bf8e6560ec75cb5721",
        "6f5cbc183530445590a7af1ef7b2ebc8019e619139a05f0f6409b3cb20f34922cfe9b3d9678fa89f",
        "4e64c2e38e5d6a4cad3f42dc0e6ab027fc6f5d3ce870640a68aea0c44858a56ebceb7a14251c819a",
        "493e07a84bceef73f2ddcd3240cac16cff685549ef2dee081256b795b79b8e810294f85daf2d45b4",
        "0db82606b61d6d14aaf40d60ab4199ae4c3108ddc64d28f2fc597937d0e8e3488046fa557277f4a9",
        "b11acf15e7b665c8d11c0aa11d7259e71b8eba9539610c57677480dddbd9bcf66e58e5befe7e44d8",
        "a15387d787082fff3cc8189a91078bd5c215ecf70634509ca46ab62b43624fa95689a80f88cb266f",
        "5c3569b191fb96d18df57ed63d2bfd2ba948ca307757bf3103bb0cb695ac8e0741d18bceb5464156",
        "53325ce88fd37849f3663f620a50a0daee4e24a52760761a815575d2d2acfef8b83cd1d1daea706f",
        "f0625c8eae60f7c3248aae333a35162086964ea4ca612ec361f850f6a0698dc777cb997d18cefc13",
        "fcef5054399359f4bace3901d3c48a9c511d7dc3b5ebda6f050979e62db5cf20f73dd5284c369b72",
        "8ca68bddb28c8d3aca3e111620acf1bdc93169cb66cd2df2308d0050b20813ba1a96fe92287c20ce",
        "989f7566caff466416b1337e0160fa178617fc67c38d6e444396407ac2986b52510586becc978581",
        "fc977bb524b0af69b06084e5ef5c96894d89f89df0ca28b079e49ca7454a4365b9724b21b98a2629",
        "55ed7e55e716b609f4c2d50da721b952e051113247873da22784822ca7bfeb05ecb62610f675a632",
        "8826afb8acebc6842932954f6f2a4e5cabfd8d9e8bda374b9224d855b6c92b69a7811fb357b0f016",
        "6e7f39f17da1e8774bb3d60bc6e7fbc268d6060fa7dc7642194b7b97b38661be1af491a6a892bf54",
        "9b9527aa38e7ca091dadd3bfeb37291dc307a305f1766f3e82ca959a8a2017c8a4601c757f740071",
        "d2a75458d23243bba92f24fe1ec0605f8bf5f543cd7dbd47d94ec2c9454d90eb485248d7c7276995",
        "9525eb271924f1b8044c599bd19849a11186ef4fdee70fe17c9426a512aaccf44b92cfbfc4d7f4bb",
        "3f60f1b7121db0bdf23710a9cf2f5f85abcd1c701483ec2de1e542aba1a35ec5fede169255197b39",
        "d938403d110e445f2d9434ae48e37db3ffa9170596a18206c0ddf4cbe2539175acc256cb9c2b61c2",
        "d83bc06eb1fe58fc92e7fc48ae8733a206696647c4727848a3b0f7c5c2a5c2c04d2b3bae1b75293a",
        "4ad16802eb572e30ba10ed5399934092f8da212a6c25abd3f36f7ee7f00a6fbf4b58d9012819813d",
        "eddea02578a965cbaca9816edf4cabe3ac398373f2159b5d3a5b09e6daee8ad584950756f50215d7",
        "d3314b499f435b50f827a5cd8e9ae81a73cac4fd18c65b675c39446b36db3b90a3a0078adb4bc53a",
        "99ac639514938897ff06e8913acb3977e3c38f5e8e364e4211aa3bde49fb888e203213abe3b37864",
        "c0c531d3fe49a1054ff17ba0b9a4dff7a42a872867479dde8857a205ab3423b981289a64a5148c95",
        "6c6578414d9f9b94de406798826b2fdc7b2d911c52728fc15671b55821c1b966243220e31a302b00",
        "7e5852599bd5519517c18944617d57083366c4123f42b2fdca4fe381c3231df56ad16b7282b1519f",
        "06abb44f2a3127e66a19c350661be921f18e499ead0a49f1286237803a1773cb6fa92330063a5b9b",
        "c03cfb73dc53b8f69547f00d3e7b4e10ee49b0cee7eb7bacf0547d3fd313642551c19342a0b99b4f",
        "1df4a1399830142bde1c08565ce77674faaaaee040e5c4cda4acec14a85e2dddf568e24d6d77c809",
        "4b57c76cb293d1333772e5bdede0b754104cc707cc60f85ab0e60c48050899d84519e5ab0a33c702",
        "f34dc640e7ead79583a550f4e10464644a24439d97add4d1929dc7d98ff62b6c109324e462e68a8e",
        "31fd8e319a50cd59eab670dac6dec6eee6efff5e82ed2acf4dce40287c31a55ee13a86c741a7b120",
        "4b10065cc8e3a14e70d433a5836821d1586fd3d3edf7d2d95ac1b5dbd8ea74d4b3df5b519abcf3b0",
        "b1e5a13dda57d97f89c062a30484ce551cc98f80e2dea598f14239e25bb7a5e1c5cb6689ff7a7539",
        "d6c3166c8d1ef850c3f86581c8f6812e80c40987cd31c4307193a1a70d32fa06a526a9fdc8082031",
        "543aed7d6d85f21124d118fef319fd73900890b11ef3fdbd181ffc397b521b2d4be4767af2a068c7",
        "c136436d045be8d5acd407510340c835b297e5afafe7595c50a69fcf89162b6a39e89487fc2e27c7",
        "5b3a59a5339126111aa29b404234876648b2681032a17c4f9b069827385bc1d3ba891b0baa3cff60",
        "315f32b5c92d877db31e78d4a131dceafd1553b6191afeff5f0c57e2b22cc5ff85786e98a7debf8b",
        "9dcecc57bf0c4dc2829f1f73154fb3e547b86b11c794d7e26c37bacf64dd1ac62d489ce57771d6dc",
        "cb2f4352964c88f309b5a3025b2858959d1e74eefcaef4f7c364953cf78167433939f5236c266b64",
        "da8694666e03b87fbf120cb7edaab4de0d2b9502a9e35dc4f26f00954c07ccbaa809c61175384d13",
        "294308c81ee1e17599ea1ae3d4dbb33e295a4272e4fab70db9fab1f66aec709445b011560d008081",
        "e0f5402596fa47c31229e1721db21ce43bad7b6adc3377f0fa7499a1eda07612d8fd4255e6e24dcf",
        "46d3b746d4d152e674e9ea8231199b772cead148759aa231949b558dcc1e2a41fcbb965b68d17bb8",
        "6d0d10dd478a19f1c8e97b5dc4ab43d09507ff3f4c7e9628b1c38d62858a5ffc4afc8daae8415098",
        "2c123739e4c4fa1b49ec7b60d92d677ff90ee117ca71db07869ed8d1eb4fe73ee7a11295a9aea501",
        "03044b8c871f96347e538ae3d8f6b590908e1e951f5ff901f445872483d2a5fc83c8ad5ddc17c415",
        "f3b62d7b59b60708f48e73f7e0c4a90c1123dbca0fa6c79036e1752b63d47af83eba57560d431922",
        "9ab37bb41c0b15ac676040aa3cf4e79bffb778f5cdb17f6b74266e0ecc63703e6472a8d9e5da2e4a",
        "eca320129895bb9ee12a3610a7745d3cb77df07f12320ffdef5781d1d60af68c42e6ee7c33d2b1cf",
        "20f7c41154cc8b43768adc495fc3239fd6ef4703aedd0704e098fd2c97786f191910e767a8a12af5",
        "a2812ac14ce5820bfbce879732f97eb9c1a38633ffcea3e3b3ea3b000e728627b8df302ba8fd4eb9",
        "fdb68d241be14e9fada074c159a4b4b6b095a1c44dd759c4777bdac3be0710c486fab2a95261fde8",
        "0cc5df7fafb8637e23b9d037ada5b64403e10934628dea1e5b041d753c9365636f33a61a2f91f154",
        "01c225e8a49fb3906525c599594fc8c4818ccd9d6162c8b0ab2ce695510593a906e20f3acf4d0c53",
        "94e349947c4eb97af2c78b26de298813c410ec5cb6319a8e42d6b415d3707070f1f34da5b059a73d",
        "7b34e8e5cb9b795f0591a39f4f15953c66299eb6609d83f464b8f3f2aeba77d5b30bf341b366288c",
        "b490234f1903eaa171811c1cbdec8c5a1d3db2c160da5a6e124117cbdca03e3e5647746567d78886",
        "b1b890fbe3ea3a9ada764b36b8feef767b0339b6ec499d6c2c60a6b8ed113e6526e573ade879d95e",
        "7e7d5a80678a6beba08efc250ad66a60491db104798d7568feabdcb6225b9b37511d5d3aa6778b31",
        "0840eaf59f53f7010b489c40ef822c27b7ebbffe9e7cac869550a4241009c2b0dd70e77be915023a",
        "2542b6ddb9ae5b0675f525b91fc5f71f68dc72b373e064076bbe563332481d49a398e3e0040e04b4",
        "029aa236da24386436756beb31f0311115c0bdd85d124ac19dcc65f43c6328df09e2d6044f685225",
        "38e3f2b060a14082093f1006cd59028566bb497ebc462a45e4612b9f8ee8bfcfcd5e74ac746341c7",
        "ad6c49270fa22cf2062c18ee818c34c5fd3452fc1a7813393c92190e247065807be7840c7ddb4269",
        "f2cbd320d696b779fff7048b521a02b9a889ca72798a8ed3cc490f5664a4206d2809e5a70bc5c353",
        "a5081b4bb919950022a4b5cb0b79f1abec1a03f8ba0c78aae7b0afca2e986766853600cccb7a7367",
        "0e54f454c4446f8c75a3ce74f169c389093f572845f2cce05aa0c9875424800b37af2f6dad8e4956",
        "7e7fd302b4945e546fae833510495c897c2c68c075dcbe40da5b7f9227d3c7cf4b380be663dfaaf7",
        "8caf3899a151948e497dc92453720ef7eb470b51c7c4e9840813fe9c87db55a836f50164a6272e2b",
        "3f7af1958f1e8c21be2af6772a0f1b94e5000923c0ac7af1aecfbcef8f9c7ac88872af6a65690934",
        "314027edcb81c434f5ce85170dfc3d36870c6030ab0f159457bf78acef5eaa6ee923c44800c9eaf2",
        "8f1d38487b753e40a7b715acd5f3e12ab371f6c18b67ef3f2d2bc20ec26af338319b2ecd384bdbfb",
        "19fcb443303175f4e7cef58626f01be669a65188a7bf5c90d904e5305556f10072fe19bab440aeb9",
        "029055640b71aa1c77c84e1e76873d5bd85019dfd39670649ab2f74884d4c1421731e91d7748c129",
        "a1355d4cc975c34a2b9539c656d488d8db0a77c8d302d6a6d6fbc883464f634c8f698f14c5cf91fd",
        "7e19df7ebaf223ded6169d9e6031fec7fa9acebd2f507706c983bb4a2a793073f62ba24dc032974c",
        "b3d98b160003e9c11ef56c1adb1397e2c665e9ec7797fdc310b74645510fec5e2680fd213a1a2abd",
        "080645b93bd00027c5d2e180f3cda1407180a0c98658b16b24bac9f8df703ee8164d7c9b92612559",
        "1eb4d01888982cded94fe8e7591c9a5861a02121a621059fe5535bc0cd2a9f5cc75bdfc355986c50",
        "9a091a64a245657ecc0a68889cffbd3fc4f9b5a757284648e1764d6afeb13f8a963215720e8c45ba",
        "05ed756f067f2961c9248e63641956ce507ba5c3e23ecfb5a7f89d27f156ce3fe057732e41dc1a61",
        "7c30b992f81fae35b8268c8cf61b43b543df830c0c3a6a867dc9d17ea11d702cff1a1d37879feb18",
        "dc18d2d7f417468e13de7bfa8e9f16ffd7cbe04251d5c15c034a05adbdb1ee587d2bb47b9ccec10b",
        "c662ad5937c6347583271739580b8b0f5ba9ccecb1283751ef02e10795d6d58a7ca713ca883e5dfa",
        "1b3ecff2d6e31d93004fde365432d663b61175cc1217e5d022d436f946e6628d9ef648c783938819",
        "21327c0f7ed80014bc85c1361a84256e972d7b91f3076ed0cd7090e4b3e3a9bd312d0aa3864baa03",
        "97498d70bdd6c49fa40e870e81b5520972102eed020c9cfeab07655c7d0738a7300bfa4bfefb0c46",
        "2b51745df6ed1c6a797b2d1eedfe60df",
    );
}

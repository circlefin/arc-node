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

//! Ed25519 verification at [`ED25519_ADDRESS`] with a public-key admission policy.
//!
//! Signatures are checked with the ZIP-215 rules of `ed25519-consensus`, the crate Malachite uses
//! for validator signatures. Keys must additionally pass [`check_consensus_key`]: a canonical
//! encoding of a point of prime order.
//!
//! The admission check excludes small-order keys, for which signatures can be forged without
//! a secret key. Keeping this policy in `arc-shared` lets key-admission callers reuse one rule.

use crate::helpers::{
    new_reverted_with_early_penalty, record_cost_or_out_of_gas, PrecompileErrorOrRevert,
    ERR_EXECUTION_REVERTED,
};
use alloy_primitives::{address, Address};
use alloy_sol_types::{sol, SolCall, SolValue};
use arc_execution_config::hardforks::{ArcHardfork, ArcHardforkFlags};
use arc_shared::consensus_key::{check_consensus_key, ConsensusKeyError};
use arc_shared::precompile::abi_decode_raw_borrowed;
use ed25519_consensus::{Signature, VerificationKey};
use reth_ethereum::evm::revm::precompile::{PrecompileError, PrecompileOutput};
use revm_interpreter::Gas;

/// Address of the Ed25519 verification precompile.
pub const ED25519_ADDRESS: Address = address!("0x1800000000000000000000000000000000000006");

/// Zero9 registers the precompile. Before it, the address has no precompile.
pub(crate) fn ed25519_enabled(hardfork_flags: ArcHardforkFlags) -> bool {
    hardfork_flags.is_active(ArcHardfork::Zero9)
}

/// Base charge calibrated against admission and signature verification in `benches/ed25519.rs`.
///
/// Pricing takes `3 * t / t_ecrecover * 3000`, rounded up.
/// Calibration includes key admission and a signature that reaches verification before failing.
pub const VERIFY_BASE_GAS: u64 = 25_000;

/// Charge per started 32-byte message word, covering SHA-512 work under the same calibration
/// rule as [`VERIFY_BASE_GAS`].
pub const GAS_PER_MSG_WORD: u64 = 22;

const VK_LEN: usize = 32;
const SIG_LEN: usize = 64;

const ERR_INVALID_VERIFYING_KEY_LENGTH: &str = "Invalid verifying key length";
const ERR_INVALID_VERIFYING_KEY: &str = "Invalid verifying key";
const ERR_NON_CANONICAL_VERIFYING_KEY: &str = "Non-canonical verifying key";
const ERR_SMALL_ORDER_VERIFYING_KEY: &str = "Small-order verifying key";
const ERR_MIXED_ORDER_VERIFYING_KEY: &str = "Mixed-order verifying key";
const ERR_INVALID_SIGNATURE_LENGTH: &str = "Invalid signature length";

sol! {
    interface IEd25519 {
        /// Verifies an Ed25519 signature using ZIP-215 and the shared key admission policy.
        ///
        /// `vk` must canonically encode a point of prime order. ZIP-215 alone accepts small-order
        /// keys, for which signatures can be forged without the secret key. For an admitted key,
        /// signature verification agrees with the consensus verifier.
        ///
        /// Verifies the supplied message bytes using plain Ed25519. Callers define the message
        /// domain and replay protection.
        ///
        /// See `contracts/src/ed25519/IEd25519.sol` for gas and revert behavior.
        ///
        /// Returns `true` for a valid signature and `false` for one that fails verification.
        function verifyEd25519(bytes calldata vk, bytes calldata message, bytes calldata sig) external view returns (bool isValid);
    }
}

fn verify_gas(msg_len: usize) -> u64 {
    (msg_len as u64)
        .div_ceil(32)
        .saturating_mul(GAS_PER_MSG_WORD)
        .saturating_add(VERIFY_BASE_GAS)
}

const fn key_rejection_reason(err: ConsensusKeyError) -> &'static str {
    match err {
        ConsensusKeyError::NotOnCurve => ERR_INVALID_VERIFYING_KEY,
        ConsensusKeyError::NonCanonical => ERR_NON_CANONICAL_VERIFYING_KEY,
        ConsensusKeyError::SmallOrder => ERR_SMALL_ORDER_VERIFYING_KEY,
        ConsensusKeyError::MixedOrder => ERR_MIXED_ORDER_VERIFYING_KEY,
    }
}

pub(crate) fn run_ed25519(
    input: reth_evm::precompiles::PrecompileInput,
) -> Result<PrecompileOutput, PrecompileError> {
    run(input.gas, input.data, input.reservoir)
}

/// Executes the full Ed25519 precompile call, exposing the entry point so benchmarks cover the
/// same scope as the ECRECOVER implementation used for pricing.
pub fn run(gas: u64, data: &[u8], reservoir: u64) -> Result<PrecompileOutput, PrecompileError> {
    let gas_counter = Gas::new(gas);
    match data.split_first_chunk::<4>() {
        None => new_reverted_with_early_penalty(gas_counter, reservoir, "Input too short").into(),
        Some((selector, args)) if *selector == IEd25519::verifyEd25519Call::SELECTOR => {
            try_verify(gas, args, reservoir).or_else(Into::into)
        }
        Some(_) => {
            new_reverted_with_early_penalty(gas_counter, reservoir, "Invalid selector").into()
        }
    }
}

fn try_verify(
    gas: u64,
    args: &[u8],
    reservoir: u64,
) -> Result<PrecompileOutput, PrecompileErrorOrRevert> {
    let mut gas_counter = Gas::new(gas);

    let (vk, message, sig) =
        abi_decode_raw_borrowed::<IEd25519::verifyEd25519Call>(args).map_err(|_| {
            new_reverted_with_early_penalty(gas_counter, reservoir, ERR_EXECUTION_REVERTED)
        })?;

    // The decoder already read both length words, so a wrong length costs only the penalty.
    let early_revert = |reason| new_reverted_with_early_penalty(gas_counter, reservoir, reason);
    let vk =
        <[u8; VK_LEN]>::try_from(vk).map_err(|_| early_revert(ERR_INVALID_VERIFYING_KEY_LENGTH))?;
    let sig =
        <[u8; SIG_LEN]>::try_from(sig).map_err(|_| early_revert(ERR_INVALID_SIGNATURE_LENGTH))?;

    record_cost_or_out_of_gas(&mut gas_counter, reservoir, verify_gas(message.len()))?;

    let revert = |reason| PrecompileErrorOrRevert::new_reverted(gas_counter, reservoir, reason);

    check_consensus_key(&vk).map_err(|err| revert(key_rejection_reason(err)))?;
    // Every key that passed the policy decodes; the mapping only keeps this path panic-free.
    let vk = VerificationKey::try_from(vk).map_err(|_| revert(ERR_INVALID_VERIFYING_KEY))?;
    let sig = Signature::from(sig);

    let is_valid = vk.verify(&sig, message).is_ok();
    Ok(PrecompileOutput::new(
        gas_counter.used(),
        is_valid.abi_encode().into(),
        reservoir,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helpers::{revert_message_to_bytes, PRECOMPILE_EARLY_REVERT_GAS_PENALTY};
    use alloy_primitives::{hex, U256};
    use arc_consensus_types::signing::{
        ArcVerifier, PrivateKey, PublicKey, Signature as ConsensusSignature,
    };
    use arc_shared::assertions::assert_ok;
    use arc_shared::consensus_key::test_vectors::{
        NOT_ON_CURVE, SPECCHECK_CASE10_VK, SPECCHECK_CASE2_VK,
    };
    use revm::precompile::PrecompileHalt;
    use rstest::rstest;

    /// RFC 8032 section 7.1, TEST 2.
    const RFC8032_VK: [u8; 32] =
        hex!("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
    const RFC8032_MSG: [u8; 1] = hex!("72");
    const RFC8032_SIG: [u8; 64] = hex!(
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
        "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
    );

    /// `RFC8032_SIG` with `S` replaced by `S + L`. The verification equation still holds, so only
    /// the `S < L` canonicity rule rejects it.
    const RFC8032_SIG_S_PLUS_L: [u8; 64] = hex!(
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
        "f52db7415978abc61b2c2eb6aeebfca0387b2eaeb4302aeeb00d291612bb0c10"
    );

    /// Pins that admitted keys get ZIP-215, not strict, verification: consensus accepts this
    /// signature, so a strict verifier would split from it. `R` carries an order-8 component, so
    /// only the cofactored equation holds. Published vectors of this kind use keys the admission
    /// policy rejects, so this one is built on a prime-order key.
    /// It uses the key from `SIGNING_SEED`, with `R = [r]B + T`, where `T` is the order-8 point
    /// used as `R` in `ZIP215_SIG` and `r = SHA-512("arc zip215 torsion nonce") mod L`, and
    /// `S = r + k * a mod L`.
    const TORSION_R_VK: [u8; 32] =
        hex!("ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c");
    const TORSION_R_MSG: &[u8] = b"ZIP-215 torsion R";
    const TORSION_R_SIG: [u8; 64] = hex!(
        "c76d83aa303646968bf86e2fa585dac8dd6fa801d5df7048966ab8bf847cef88"
        "a4940c8eb02d4feabf302d6ed2e24f8b6e3a227ef84e77913307eab7add30007"
    );

    /// Pins consensus agreement for a non-canonical `R` using canonical, prime-order
    /// `TORSION_R_VK`, derived from `SIGNING_SEED`. `R` is the identity encoded with `y = p + 1`
    /// (`eeff..ff7f`), and `S = k * a mod L`, where `k = SHA-512(R_bytes || A || M) mod L` hashes
    /// the given bytes exactly. ZIP-215 accepts this, while re-encoding `R` changes `k` and
    /// rejects the signature. The vector was generated and checked offline with an RFC 8032
    /// implementation.
    const NON_CANONICAL_R_MSG: &[u8] = b"ZIP-215 non-canonical R";
    const NON_CANONICAL_R_SIG: [u8; 64] = hex!(
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"
        "6bdd1117fd0eddb70580035d5982e3869a84ebd70e31078d2b211c738f46df09"
    );

    /// Vector 2 of `zip215_test.go` in the Go module `github.com/hdevalence/ed25519consensus`
    /// v0.2.0. ZIP-215 accepts it, and Go `crypto/ed25519` rejects it. The key is the identity.
    const ZIP215_VK: [u8; 32] =
        hex!("0100000000000000000000000000000000000000000000000000000000000000");
    const ZIP215_MSG: &[u8] = b"Zcash";
    const ZIP215_SIG: [u8; 64] = hex!(
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a"
        "0000000000000000000000000000000000000000000000000000000000000000"
    );

    fn verify_args(vk: &[u8], message: &[u8], sig: &[u8]) -> Vec<u8> {
        IEd25519::verifyEd25519Call {
            vk: vk.to_vec().into(),
            message: message.to_vec().into(),
            sig: sig.to_vec().into(),
        }
        .abi_encode()
        .split_off(4)
    }

    /// Runs the `verifyEd25519` arm on arguments without the selector.
    fn verify(gas: u64, args: &[u8], reservoir: u64) -> Result<PrecompileOutput, PrecompileError> {
        try_verify(gas, args, reservoir).or_else(Into::into)
    }

    fn run_verify(vk: &[u8], message: &[u8], sig: &[u8]) -> PrecompileOutput {
        assert_ok!(verify(u64::MAX, &verify_args(vk, message, sig), 0))
    }

    fn decode_bool(output: &PrecompileOutput) -> bool {
        assert!(output.is_success(), "call must succeed: {output:?}");
        bool::abi_decode(&output.bytes).expect("output is an ABI-encoded bool")
    }

    fn assert_reverts_after_verify_gas(output: &PrecompileOutput, msg_len: usize, reason: &str) {
        assert!(output.is_revert(), "call must revert: {output:?}");
        assert_eq!(output.bytes, revert_message_to_bytes(reason));
        assert_eq!(output.gas_used, verify_gas(msg_len));
    }

    fn consensus_accepts(vk: &[u8; 32], message: &[u8], sig: &[u8; 64]) -> bool {
        let Ok(public_key) = PublicKey::from_bytes(*vk) else {
            return false;
        };
        ArcVerifier::verify_signed_bytes(
            message,
            &ConsensusSignature::from_bytes(*sig),
            &public_key,
        )
        .is_valid()
    }

    const SIGNING_SEED: [u8; 32] = [7u8; 32];

    fn signing_key() -> PrivateKey {
        PrivateKey::from(SIGNING_SEED)
    }

    fn signed(message: &[u8]) -> ([u8; 32], [u8; 64]) {
        let key = signing_key();
        (*key.public_key().as_bytes(), key.sign(message).to_bytes())
    }

    /// Rust and Solidity declare the ABI independently; pinning the same signature and selector
    /// on both sides catches accidental interface drift.
    #[test]
    fn interface_signature_and_selector_are_pinned() {
        assert_eq!(
            IEd25519::verifyEd25519Call::SIGNATURE,
            "verifyEd25519(bytes,bytes,bytes)"
        );
        assert_eq!(IEd25519::verifyEd25519Call::SELECTOR, hex!("17046c15"));
    }

    #[test]
    fn enabled_exactly_from_zero9() {
        for flags in ArcHardforkFlags::all_combinations() {
            assert_eq!(
                ed25519_enabled(flags),
                flags.is_active(ArcHardfork::Zero9),
                "{flags:?}"
            );
        }
    }

    #[test]
    fn selector_dispatches_to_verify() {
        let (vk, sig) = signed(b"m");
        let data = IEd25519::verifyEd25519Call {
            vk: vk.to_vec().into(),
            message: b"m".to_vec().into(),
            sig: sig.to_vec().into(),
        }
        .abi_encode();

        let output = assert_ok!(run(u64::MAX, &data, 0));
        assert!(decode_bool(&output));
        assert_eq!(output.gas_used, VERIFY_BASE_GAS + GAS_PER_MSG_WORD);
    }

    #[rstest]
    #[case::short_input(vec![0x01, 0x02], "Input too short")]
    #[case::unknown_selector(vec![0u8; 4], "Invalid selector")]
    fn dispatch_failure_reverts_with_penalty(#[case] data: Vec<u8>, #[case] reason: &str) {
        let output = assert_ok!(run(u64::MAX, &data, 0));
        assert!(output.is_revert(), "call must revert: {output:?}");
        assert_eq!(output.bytes, revert_message_to_bytes(reason));
        assert_eq!(output.gas_used, PRECOMPILE_EARLY_REVERT_GAS_PENALTY);

        let output = assert_ok!(run(PRECOMPILE_EARLY_REVERT_GAS_PENALTY - 1, &data, 0));
        assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));
    }

    /// For an admitted key, the precompile result is the consensus verifier's result.
    #[rstest]
    #[case::rfc8032_test2(RFC8032_VK, RFC8032_MSG.to_vec(), RFC8032_SIG, true)]
    #[case::flipped_message(signed(b"m").0, b"n".to_vec(), signed(b"m").1, false)]
    #[case::non_canonical_s(RFC8032_VK, RFC8032_MSG.to_vec(), RFC8032_SIG_S_PLUS_L, false)]
    #[case::zip215_torsion_r(TORSION_R_VK, TORSION_R_MSG.to_vec(), TORSION_R_SIG, true)]
    #[case::zip215_non_canonical_r(
        TORSION_R_VK,
        NON_CANONICAL_R_MSG.to_vec(),
        NON_CANONICAL_R_SIG,
        true
    )]
    fn agrees_with_consensus_verifier(
        #[case] vk: [u8; 32],
        #[case] message: Vec<u8>,
        #[case] sig: [u8; 64],
        #[case] expected: bool,
    ) {
        assert_eq!(check_consensus_key(&vk), Ok(()));
        assert_eq!(decode_bool(&run_verify(&vk, &message, &sig)), expected);
        assert_eq!(consensus_accepts(&vk, &message, &sig), expected);
    }

    /// Uses shared key classification to confirm the signature's `R` has a torsion component, so
    /// `zip215_torsion_r` exercises the cofactored equation rather than passing trivially.
    #[test]
    fn torsion_r_vector_has_a_torsion_component() {
        let r: [u8; 32] = TORSION_R_SIG[..32].try_into().expect("R is 32 bytes");
        assert_eq!(check_consensus_key(&r), Err(ConsensusKeyError::MixedOrder));
    }

    /// The admission policy is the precompile's only defense against forgeable keys: consensus
    /// verification accepts this signature, so the precompile must revert instead.
    #[test]
    fn small_order_key_reverts_although_consensus_verifier_accepts() {
        assert!(consensus_accepts(&ZIP215_VK, ZIP215_MSG, &ZIP215_SIG));
        assert_reverts_after_verify_gas(
            &run_verify(&ZIP215_VK, ZIP215_MSG, &ZIP215_SIG),
            ZIP215_MSG.len(),
            "Small-order verifying key",
        );
    }

    #[rstest]
    #[case::empty(0, 25_000)]
    #[case::one_word(32, 25_022)]
    #[case::partial_word(33, 25_044)]
    fn valid_signature_charges_base_and_word_gas(#[case] msg_len: usize, #[case] gas: u64) {
        let message = vec![0xA5; msg_len];
        let (vk, sig) = signed(&message);

        let output = run_verify(&vk, &message, &sig);
        assert!(decode_bool(&output));
        assert_eq!(output.gas_used, gas);
    }

    /// Each rejected key maps to its documented revert reason after the verification charge.
    /// These revert before verification, so the signature does not matter.
    #[rstest]
    #[case::non_canonical_vk(&SPECCHECK_CASE10_VK, "Non-canonical verifying key")]
    #[case::mixed_order_vk(&SPECCHECK_CASE2_VK, "Mixed-order verifying key")]
    #[case::not_on_curve_vk(&NOT_ON_CURVE, "Invalid verifying key")]
    fn rejected_key_reverts_after_verify_gas(#[case] vk: &[u8; 32], #[case] reason: &str) {
        let output = run_verify(vk, &RFC8032_MSG, &RFC8032_SIG);
        assert_reverts_after_verify_gas(&output, RFC8032_MSG.len(), reason);
    }

    /// A wrong length costs only the early-revert penalty, however long the message, and is
    /// reported before any key check; the revert reason exposes that order.
    #[rstest]
    #[case::short_vk(&RFC8032_VK[..31], &RFC8032_SIG, "Invalid verifying key length")]
    #[case::long_vk(&[0u8; 33], &RFC8032_SIG, "Invalid verifying key length")]
    #[case::short_sig(&RFC8032_VK, &RFC8032_SIG[..63], "Invalid signature length")]
    #[case::long_sig(&RFC8032_VK, &[0u8; 65], "Invalid signature length")]
    #[case::vk_length_before_sig_length(
        &RFC8032_VK[..31],
        &RFC8032_SIG[..63],
        "Invalid verifying key length"
    )]
    #[case::sig_length_before_key_policy(
        &ZIP215_VK,
        &RFC8032_SIG[..63],
        "Invalid signature length"
    )]
    fn wrong_length_reverts_with_early_penalty(
        #[case] vk: &[u8],
        #[case] sig: &[u8],
        #[case] reason: &str,
    ) {
        let args = verify_args(vk, &[0xA5; 1 << 16], sig);

        let output = assert_ok!(verify(PRECOMPILE_EARLY_REVERT_GAS_PENALTY, &args, 0));
        assert!(output.is_revert(), "call must revert: {output:?}");
        assert_eq!(output.bytes, revert_message_to_bytes(reason));
        assert_eq!(output.gas_used, PRECOMPILE_EARLY_REVERT_GAS_PENALTY);

        let output = assert_ok!(verify(PRECOMPILE_EARLY_REVERT_GAS_PENALTY - 1, &args, 0));
        assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));
    }

    #[test]
    fn abi_error_reverts_with_penalty() {
        let args: &[u8] = &[];
        let output = assert_ok!(verify(u64::MAX, args, 0));
        assert!(output.is_revert());
        assert_eq!(
            output.bytes,
            revert_message_to_bytes(ERR_EXECUTION_REVERTED)
        );
        assert_eq!(output.gas_used, PRECOMPILE_EARLY_REVERT_GAS_PENALTY);

        let output = assert_ok!(verify(PRECOMPILE_EARLY_REVERT_GAS_PENALTY - 1, args, 0));
        assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));
    }

    #[test]
    fn gas_below_verify_cost_halts_out_of_gas() {
        const COST: u64 = VERIFY_BASE_GAS + GAS_PER_MSG_WORD;
        let args = verify_args(&RFC8032_VK, &RFC8032_MSG, &RFC8032_SIG);

        let output = assert_ok!(verify(COST - 1, &args, 0));
        assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));

        let output = assert_ok!(verify(COST, &args, 0));
        assert!(decode_bool(&output));
    }

    // Only message length contributes to variable gas. Aliased key and signature slices must reach
    // their fixed-size checks without input-sized copying or hashing, including at zero gas.

    const SHARED_LEN: usize = 1 << 20;

    /// `verifyEd25519` arguments whose three dynamic offsets all point at one
    /// `SHARED_LEN`-byte array. The ABI decoder accepts them; `vk` then fails its length check.
    fn aliased_verify_args() -> Vec<u8> {
        let mut args = Vec::new();
        for _ in 0..3 {
            args.extend_from_slice(&U256::from(0x60).to_be_bytes::<32>());
        }
        args.extend_from_slice(&U256::from(SHARED_LEN).to_be_bytes::<32>());
        args.resize(4 * 32 + SHARED_LEN, 0);
        args
    }

    /// Number of calls made by the allocation tests. Copying a `SHARED_LEN` argument per call
    /// would allocate 64 MiB or more in total.
    const ALLOC_ITERATIONS: usize = 64;
    /// Allocation ceiling for [`ALLOC_ITERATIONS`] calls, well below the copying figure.
    const MAX_ALLOCATED_BYTES: usize = 16 << 20;

    /// Bytes allocated by [`ALLOC_ITERATIONS`] calls on `args` at `gas`.
    fn bytes_allocated_by_calls(gas: u64, args: &[u8]) -> usize {
        arc_shared::alloc_counter::bytes_allocated_by(|| {
            for _ in 0..ALLOC_ITERATIONS {
                assert_ok!(verify(gas, args, 0));
            }
        })
    }

    fn large_message_verify_args() -> Vec<u8> {
        let message = vec![0xA5; SHARED_LEN];
        let (vk, sig) = signed(&message);
        verify_args(&vk, &message, &sig)
    }

    /// Names the result each test case must reach.
    enum Outcome {
        OutOfGas,
        Revert(&'static str),
        Verified,
    }

    /// Confirms the call reached the expected halt, revert, or successful verification outcome.
    fn assert_outcome(output: &PrecompileOutput, outcome: &Outcome) {
        match outcome {
            Outcome::OutOfGas => {
                assert_eq!(output.halt_reason(), Some(&PrecompileHalt::OutOfGas));
            }
            Outcome::Revert(reason) => {
                assert!(output.is_revert(), "call must revert: {output:?}");
                assert_eq!(output.bytes, revert_message_to_bytes(reason));
            }
            Outcome::Verified => assert!(decode_bool(output)),
        }
    }

    /// Check both gas rejection and funded verification: borrowing must avoid a 1 MiB copy on
    /// either path. The allocation ceiling detects input-sized copies across repeated calls.
    /// Each case first asserts its outcome, so stopping early cannot pass on the allocation bound
    /// alone.
    #[rstest]
    #[case::underfunded_aliased(0, aliased_verify_args(), Outcome::OutOfGas)]
    #[case::funded_aliased(
        u64::MAX,
        aliased_verify_args(),
        Outcome::Revert("Invalid verifying key length")
    )]
    #[case::underfunded_large_message(
        verify_gas(SHARED_LEN).checked_sub(1).expect("verification gas is non-zero"),
        large_message_verify_args(),
        Outcome::OutOfGas
    )]
    #[case::funded_large_message(u64::MAX, large_message_verify_args(), Outcome::Verified)]
    fn large_input_is_not_copied(
        #[case] gas: u64,
        #[case] args: Vec<u8>,
        #[case] outcome: Outcome,
    ) {
        let output = assert_ok!(verify(gas, &args, 0));
        assert_outcome(&output, &outcome);

        let allocated = bytes_allocated_by_calls(gas, &args);
        assert!(
            allocated < MAX_ALLOCATED_BYTES,
            "{ALLOC_ITERATIONS} calls allocated {allocated} bytes; an argument is being copied"
        );
    }

    /// Uses a non-zero sentinel so dropping or zeroing the reservoir is detectable.
    const RESERVOIR: u64 = 0x1234;

    /// Verifies that each success, revert, and halt path returns the reservoir unchanged.
    #[rstest]
    #[case::verified(&RFC8032_VK, u64::MAX, Outcome::Verified)]
    #[case::key_revert(
        &SPECCHECK_CASE10_VK,
        u64::MAX,
        Outcome::Revert("Non-canonical verifying key")
    )]
    #[case::early_revert(
        &RFC8032_VK[..31],
        u64::MAX,
        Outcome::Revert("Invalid verifying key length")
    )]
    #[case::out_of_gas(
        &RFC8032_VK,
        verify_gas(RFC8032_MSG.len()).checked_sub(1).expect("verification gas is non-zero"),
        Outcome::OutOfGas
    )]
    fn reservoir_is_returned_unchanged(
        #[case] vk: &[u8],
        #[case] gas: u64,
        #[case] outcome: Outcome,
    ) {
        let args = verify_args(vk, &RFC8032_MSG, &RFC8032_SIG);
        let output = assert_ok!(verify(gas, &args, RESERVOIR));
        assert_outcome(&output, &outcome);
        assert_eq!(output.reservoir, RESERVOIR);
    }
}

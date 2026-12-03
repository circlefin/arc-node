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

//! Calibrates Ed25519 gas against ECRECOVER, with P256VERIFY as an additional comparison.
//! Message sizes of 32 bytes and 16 KiB estimate the incremental SHA-512 cost.
//!
//! Use the node's revm backends:
//!
//! ```text
//! cargo bench -p arc-precompiles --features revm/secp256k1,revm/p256-aws-lc-rs --bench ed25519
//! ```
//!
//! Recorded on a local arm64 calibration run: ECRECOVER ~22.2 us; the full Ed25519 precompile
//! call ~61.7 us for a 32-byte message, including the measured rejected-signature case.
//! Admission alone takes ~31.9 us; each additional message word costs ~0.052 us.
//! These measurements cover the full call, matching the scope of the ECRECOVER entry point.

use alloy_primitives::hex;
use alloy_sol_types::{SolCall, SolValue};
use arc_precompiles::ed25519::{run, IEd25519};
use arc_shared::consensus_key::check_consensus_key;
use criterion::{criterion_group, criterion_main, Criterion};
use ed25519_consensus::SigningKey;
use revm::precompile::{secp256k1::ec_recover_run, secp256r1::p256_verify_osaka};
use std::hint::black_box;

const ECRECOVER_INPUT: [u8; 128] = hex!(
    "18c547e4f7b0f325ad1e56f57e26c745b09a3e503d86e00e5255ff7f715d3d1c"
    "000000000000000000000000000000000000000000000000000000000000001c"
    "73b1693892219d736caba55bdb67216e485557ea6b6af75f37096c9aa6a5a75f"
    "eeb940b1d03b21e36b0e47e79769f095fe2ab855bd91e3a38756b7d75a9c4549"
);

const P256VERIFY_INPUT: [u8; 160] = hex!(
    "4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4d"
    "a73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac"
    "36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d60"
    "4aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff3"
    "7618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e"
);

/// Basepoint encoding: a valid `R` that is not the commitment of any signature below.
const BASEPOINT: [u8; 32] =
    hex!("5866666666666666666666666666666666666666666666666666666666666666");
/// `l - 1` in little-endian, the largest canonical `s`.
const L_MINUS_ONE: [u8; 32] =
    hex!("ecd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010");

fn verify_calldata(vk: &[u8], message: &[u8], sig: &[u8]) -> Vec<u8> {
    IEd25519::verifyEd25519Call {
        vk: vk.to_vec().into(),
        message: message.to_vec().into(),
        sig: sig.to_vec().into(),
    }
    .abi_encode()
}

fn verifies(calldata: &[u8]) -> bool {
    let output = run(u64::MAX, calldata, 0).expect("never a fatal error");
    assert!(output.is_success(), "call must succeed: {output:?}");
    bool::abi_decode(&output.bytes).expect("output is an ABI-encoded bool")
}

fn benchmark_ed25519(c: &mut Criterion) {
    let signing_key = SigningKey::from([7u8; 32]);
    let verification_key = signing_key.verification_key();
    let vk = verification_key.to_bytes();

    let mut group = c.benchmark_group("ed25519");

    for msg_len in [32usize, 16 * 1024] {
        let message = vec![0xA5; msg_len];
        let sig = signing_key.sign(&message).to_bytes();
        let calldata = verify_calldata(&vk, &message, &sig);
        assert!(verifies(&calldata));

        group.bench_function(format!("ed25519_verify_{msg_len}_bytes"), |b| {
            b.iter(|| run(u64::MAX, black_box(&calldata), 0));
        });
    }

    // A decodable R and canonical s reach the verification equation even when the signature fails.
    // Price this path too: callers can trigger its cost without a valid signature.
    let message = vec![0xA5; 32];
    let mut rejected = [0u8; 64];
    rejected[..32].copy_from_slice(&BASEPOINT);
    rejected[32..].copy_from_slice(&L_MINUS_ONE);
    let calldata = verify_calldata(&vk, &message, &rejected);
    assert!(!verifies(&calldata));
    group.bench_function("ed25519_verify_32_bytes_rejected", |b| {
        b.iter(|| run(u64::MAX, black_box(&calldata), 0));
    });

    assert_eq!(check_consensus_key(&vk), Ok(()));
    group.bench_function("consensus_key_check", |b| {
        b.iter(|| check_consensus_key(black_box(&vk)));
    });

    let output = ec_recover_run(&ECRECOVER_INPUT, u64::MAX).expect("ECRECOVER input is valid");
    assert!(!output.bytes.is_empty(), "ECRECOVER input must recover");
    group.bench_function("ecrecover_precompile", |b| {
        b.iter(|| ec_recover_run(black_box(&ECRECOVER_INPUT), u64::MAX));
    });

    let output = p256_verify_osaka(&P256VERIFY_INPUT, u64::MAX).expect("P256VERIFY input is valid");
    assert!(!output.bytes.is_empty(), "P256VERIFY input must verify");
    group.bench_function("p256verify_precompile", |b| {
        b.iter(|| p256_verify_osaka(black_box(&P256VERIFY_INPUT), u64::MAX));
    });

    group.finish();
}

criterion_group!(benches, benchmark_ed25519);
criterion_main!(benches);

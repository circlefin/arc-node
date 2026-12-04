// SPDX-License-Identifier: Apache-2.0
//! Width-16 BabyBear Poseidon2, with the Plonky3 0.4.3 default parameters.
use crate::helpers::{
    new_reverted_with_early_penalty, record_cost_or_out_of_gas, PrecompileErrorOrRevert,
};
use alloy_primitives::{address, Address};
use p3_baby_bear::{default_babybear_poseidon2_16, BabyBear, Poseidon2BabyBear};
use p3_field::{PrimeCharacteristicRing, PrimeField32};
use p3_symmetric::Permutation;
use reth_ethereum::evm::revm::precompile::{PrecompileError, PrecompileOutput};
use revm_interpreter::Gas;
use std::sync::LazyLock;

pub const POSEIDON2_ADDRESS: Address = address!("0x1800000000000000000000000000000000000008");
/// Experimental price per permutation for private-chain measurements.
pub const PERMUTATION_GAS: u64 = 1_000;
static PERM: LazyLock<Poseidon2BabyBear<16>> = LazyLock::new(default_babybear_poseidon2_16);

/// Input and output are two big-endian EVM words. Each word packs eight canonical
/// BabyBear elements, with lane zero in the least significant 32 bits.
pub fn run(gas: u64, data: &[u8], reservoir: u64) -> Result<PrecompileOutput, PrecompileError> {
    let mut meter = Gas::new(gas);
    if data.len() != 64 {
        return new_reverted_with_early_penalty(meter, reservoir, "Expected two packed words")
            .into();
    }
    if let Err(e) = record_cost_or_out_of_gas(&mut meter, reservoir, PERMUTATION_GAS) {
        return e.into();
    }
    let mut state = [BabyBear::ZERO; 16];
    for (word, lanes) in data
        .as_chunks::<32>()
        .0
        .iter()
        .zip(state.chunks_exact_mut(8))
    {
        for (bytes, field) in word.as_chunks::<4>().0.iter().rev().zip(lanes) {
            let x = u32::from_be_bytes(*bytes);
            if x >= BabyBear::ORDER_U32 {
                return PrecompileErrorOrRevert::new_reverted(
                    meter,
                    reservoir,
                    "Noncanonical BabyBear element",
                )
                .into();
            }
            *field = BabyBear::from_u32(x);
        }
    }
    PERM.permute_mut(&mut state);
    let mut out = Vec::with_capacity(64);
    for word in state.chunks_exact(8) {
        for field in word.iter().rev() {
            out.extend_from_slice(&field.as_canonical_u32().to_be_bytes());
        }
    }
    Ok(PrecompileOutput::new(meter.used(), out.into(), reservoir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::hex;
    use revm::precompile::PrecompileHalt;

    #[test]
    fn poseidon2_all_lanes_and_exact_gas() {
        let input = hex!("0000000700000006000000050000000400000003000000020000000100000000"
                         "0000000f0000000e0000000d0000000c0000000b0000000a0000000900000008");
        let expected = hex!("68f8abb066eb36b93ce4835461a2ab2d29be1dc474cf66696788eb7b71a73fe7"
                            "122bbc33390f6a6d4d87d14f24a6fbd7486e0e380231831d18dfc8535c87d280");
        let result = run(PERMUTATION_GAS, &input, 17).expect("output");
        assert!(result.is_success());
        assert_eq!(&result.bytes[..], &expected);
        assert_eq!(
            (result.gas_used, result.state_gas_used, result.reservoir),
            (PERMUTATION_GAS, 0, 17)
        );
        let oog = run(PERMUTATION_GAS - 1, &input, 17).expect("output");
        assert_eq!(oog.halt_reason(), Some(&PrecompileHalt::OutOfGas));
        assert_eq!(oog.reservoir, 17);
    }

    #[test]
    fn poseidon2_requires_exactly_sixteen_canonical_elements() {
        for input in [&[][..], &[0; 63], &[0; 65]] {
            assert!(run(u64::MAX, input, 0).expect("output").is_revert());
        }
        let mut data = [0; 64];
        for lane in data.as_chunks_mut::<4>().0.iter_mut() {
            *lane = (BabyBear::ORDER_U32 - 1).to_be_bytes();
        }
        assert!(run(u64::MAX, &data, 0).expect("output").is_success());
        for ix in [0, 28, 32, 60] {
            let mut bad = data;
            bad[ix..][..4].copy_from_slice(&BabyBear::ORDER_U32.to_be_bytes());
            let result = run(PERMUTATION_GAS, &bad, 15).expect("output");
            assert!(result.is_revert());
            assert_eq!((result.gas_used, result.reservoir), (PERMUTATION_GAS, 15));
        }
    }
}

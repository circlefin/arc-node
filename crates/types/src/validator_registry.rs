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

//! `ValidatorRegistry` ABI and the shared decoder for its active validator set.
//!
//! Both layers read the registry the same way: the consensus layer over an `eth_call` at height
//! `h`, the execution layer over the post-execution state of block `h`. They must hash the same
//! decoded set, so the ABI, the address, and [`abi_decode_validator_set`] live here.

use alloy_primitives::{address, hex, Address as AlloyAddress};
use alloy_sol_macro::sol;
use alloy_sol_types::SolCall;
use malachitebft_core_types::VotingPower;

use crate::signing::PublicKey;
use crate::{Validator, ValidatorSet};

/// Address of the `ValidatorRegistry` proxy. The proxy address is fixed; the implementation behind
/// it may change. See scripts/genesis/addresses.ts.
pub const VALIDATOR_REGISTRY_ADDRESS: AlloyAddress =
    address!("0x3600000000000000000000000000000000000002");

sol! {
    #[derive(PartialEq)]
    enum ContractValidatorStatus { Unknown, Registered, Active }
    struct ContractValidator {
        ContractValidatorStatus status;
        bytes publicKey;
        uint64 votingPower;
    }

    function getActiveValidatorSet() external view returns (ContractValidator[] memory activeValidators);
}

/// Decoding the `getActiveValidatorSet` return failed.
#[derive(Debug, thiserror::Error)]
pub enum ValidatorSetDecodeError {
    /// The ABI payload did not decode.
    #[error("failed to decode getActiveValidatorSet return: {0}")]
    Abi(#[from] alloy_sol_types::Error),
    /// No active validator had a valid public key, so the set would be empty. `skipped` holds the
    /// active validators dropped for a malformed key, so the error names them.
    #[error(
        "no active validators with valid public keys ({} skipped: {})",
        .skipped.len(),
        skipped_public_keys(.skipped)
    )]
    Empty { skipped: Vec<SkippedValidator> },
}

/// The `0x`-prefixed public keys of `skipped`, comma-separated, for error messages.
fn skipped_public_keys(skipped: &[SkippedValidator]) -> String {
    skipped
        .iter()
        .map(|validator| hex::encode_prefixed(&validator.public_key))
        .collect::<Vec<_>>()
        .join(", ")
}

/// An active validator dropped from the set because its registry public key did not decode.
///
/// The decoder returns these instead of logging them. The consensus caller logs and counts them
/// (see [`abi_decode_validator_set`]).
#[derive(Debug, Clone)]
pub struct SkippedValidator {
    /// The raw registry public-key bytes that failed to decode.
    pub public_key: Vec<u8>,
    /// Why the key was rejected.
    pub reason: String,
}

/// A decoded active validator set plus the active validators skipped for a malformed key.
#[derive(Debug, Clone)]
pub struct DecodedValidatorSet {
    /// The surviving validator set.
    pub set: ValidatorSet,
    /// Active validators dropped because their public key did not decode.
    pub skipped: Vec<SkippedValidator>,
}

/// Decode the active validator set from the ABI return of `getActiveValidatorSet`.
///
/// Validators with malformed public keys are dropped instead of failing the whole decode, so the
/// chain keeps progressing on the surviving validators until governance removes the bad
/// registrations. The dropped keys come back in [`DecodedValidatorSet::skipped`]; the decoder does
/// not log or move a metric, the consensus caller (`ethereum_ipc`) owns that.
///
/// An empty surviving set is [`ValidatorSetDecodeError::Empty`], since consensus cannot run with
/// zero validators. `PublicKey::from_bytes` is deterministic, so every node decodes the same set.
pub fn abi_decode_validator_set(
    result: &[u8],
) -> Result<DecodedValidatorSet, ValidatorSetDecodeError> {
    let active_validators: Vec<ContractValidator> =
        getActiveValidatorSetCall::abi_decode_returns(result)?;

    let mut validators: Vec<Validator> = Vec::new();
    let mut skipped: Vec<SkippedValidator> = Vec::new();

    for cv in &active_validators {
        if cv.status != ContractValidatorStatus::Active || cv.votingPower == 0 {
            continue;
        }

        match try_decode_validator(cv) {
            Ok(validator) => validators.push(validator),
            Err(e) => skipped.push(SkippedValidator {
                public_key: cv.publicKey.to_vec(),
                reason: format!("{e:#}"),
            }),
        }
    }

    if validators.is_empty() {
        return Err(ValidatorSetDecodeError::Empty { skipped });
    }

    Ok(DecodedValidatorSet {
        set: ValidatorSet::new(validators),
        skipped,
    })
}

/// Convert one `ContractValidator` from the ABI payload into the domain [`Validator`].
fn try_decode_validator(cv: &ContractValidator) -> eyre::Result<Validator> {
    if cv.publicKey.len() != 32 {
        eyre::bail!(
            "Public key must be exactly 32 bytes, got {}",
            cv.publicKey.len()
        );
    }
    let mut pk = [0u8; 32];
    pk.copy_from_slice(&cv.publicKey);

    let public_key = PublicKey::from_bytes(pk)
        .map_err(|e| eyre::eyre!("Failed to decode public key bytes: {e}"))?;
    let voting_power: VotingPower = cv.votingPower;
    Ok(Validator::new(public_key, voting_power))
}

/// Mock-registry fixtures shared by this crate's tests and downstream crate tests (`arc-evm`,
/// `arc-execution-payload`).
///
/// One copy of the test keys and the `getActiveValidatorSet` encoders keeps a fix in one place.
/// Behind the `test-utils` feature so these do not ship in a normal build.
#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils {
    use super::{getActiveValidatorSetCall, ContractValidator, ContractValidatorStatus};
    use alloy_primitives::hex;
    use alloy_sol_types::SolCall;

    /// A known-good ed25519 public key (hex, no `0x`).
    pub const VALID_PK_A: &str = "c992c8696818bda11d628f38584022a6332c144b7f929b4d972bd39a23244aec";
    /// A second known-good ed25519 public key.
    pub const VALID_PK_B: &str = "35121369a803f64463e1688af1ba5d963a40b7d71eeffadd8496f1d5b8d61d53";
    /// A third known-good ed25519 public key.
    pub const VALID_PK_C: &str = "eda755457e2e7b8cb56956372611f5b5d37698eef26aa7fdb01616a6e7824f22";
    /// A 32-byte blob `PublicKey::from_bytes` rejects, derived from `VALID_PK_A` by flipping bit 3
    /// of byte 13 (`0x40` to `0x48`). Distinct from every `VALID_PK_*` so it can join any of them in
    /// the same set.
    pub const MALFORMED_PK: &str =
        "c992c8696818bda11d628f38584822a6332c144b7f929b4d972bd39a23244aec";

    /// An Active [`ContractValidator`] with the given public key (hex) and voting power.
    pub fn active(pk_hex: &str, voting_power: u64) -> ContractValidator {
        ContractValidator {
            status: ContractValidatorStatus::Active,
            publicKey: hex::decode(pk_hex)
                .expect("valid test public-key hex")
                .into(),
            votingPower: voting_power,
        }
    }

    /// ABI-encode a `getActiveValidatorSet` return for `validators`.
    pub fn encode_validators(validators: Vec<ContractValidator>) -> Vec<u8> {
        getActiveValidatorSetCall::abi_encode_returns(&validators)
    }

    /// EVM runtime code that ignores its input and returns `data` verbatim: a 14-byte prologue
    /// (`CODECOPY` then `RETURN`) followed by the payload, so a mock contract answers a fixed blob
    /// regardless of calldata.
    pub fn constant_return_code(data: &[u8]) -> Vec<u8> {
        let len = u16::try_from(data.len()).expect("mock return payload exceeds u16");
        let [hi, lo] = len.to_be_bytes();
        let mut code = vec![
            0x61, hi, lo, // PUSH2 len
            0x60, 0x0e, // PUSH1 14 (payload offset in code)
            0x60, 0x00, // PUSH1 0
            0x39, // CODECOPY
            0x61, hi, lo, // PUSH2 len
            0x60, 0x00, // PUSH1 0
            0xf3, // RETURN
        ];
        code.extend_from_slice(data);
        code
    }
}

#[cfg(test)]
mod tests {
    use super::test_utils::{
        active, encode_validators, MALFORMED_PK, VALID_PK_A, VALID_PK_B, VALID_PK_C,
    };
    use super::*;
    use crate::signing::PublicKey;
    use crate::Address;
    use arc_shared::assertions::{assert_err_matches, assert_ok};
    use malachitebft_core_types::Validator as _;

    #[test]
    fn test_decode_valset_abi() {
        let mut pub_keys = [
            "c992c8696818bda11d628f38584022a6332c144b7f929b4d972bd39a23244aec",
            "35121369a803f64463e1688af1ba5d963a40b7d71eeffadd8496f1d5b8d61d53",
            "eda755457e2e7b8cb56956372611f5b5d37698eef26aa7fdb01616a6e7824f22",
        ];
        let raw_valset = [
            "0000000000000000000000000000000000000000000000000000000000000020",
            "0000000000000000000000000000000000000000000000000000000000000003",
            "0000000000000000000000000000000000000000000000000000000000000060",
            "0000000000000000000000000000000000000000000000000000000000000100",
            "00000000000000000000000000000000000000000000000000000000000001a0",
            "0000000000000000000000000000000000000000000000000000000000000002",
            "0000000000000000000000000000000000000000000000000000000000000060",
            "000000000000000000000000000000000000000000000000000000000000000f",
            "0000000000000000000000000000000000000000000000000000000000000020",
            pub_keys[0],
            "0000000000000000000000000000000000000000000000000000000000000002",
            "0000000000000000000000000000000000000000000000000000000000000060",
            "000000000000000000000000000000000000000000000000000000000000000f",
            "0000000000000000000000000000000000000000000000000000000000000020",
            pub_keys[1],
            "0000000000000000000000000000000000000000000000000000000000000002",
            "0000000000000000000000000000000000000000000000000000000000000060",
            "000000000000000000000000000000000000000000000000000000000000000f",
            "0000000000000000000000000000000000000000000000000000000000000020",
            pub_keys[2],
        ];
        let result = hex::decode(raw_valset.concat()).unwrap();

        let valset = abi_decode_validator_set(&result).unwrap().set;
        // sort pub_keys by address
        pub_keys.sort_unstable_by(|pk, pk2| {
            let pk_bytes: [u8; 32] = hex::decode(pk).unwrap().try_into().unwrap();
            let pk2_bytes: [u8; 32] = hex::decode(pk2).unwrap().try_into().unwrap();
            let a1 = Address::from_public_key(&PublicKey::from_bytes(pk_bytes).unwrap());
            let a2 = Address::from_public_key(&PublicKey::from_bytes(pk2_bytes).unwrap());
            a1.cmp(&a2)
        });

        assert_eq!(valset.validators.len(), 3);
        for (i, (v, expected_pk)) in valset.validators.iter().zip(&pub_keys).enumerate() {
            let actual_pk = hex::encode(v.public_key().as_bytes());
            assert_eq!(
                actual_pk, *expected_pk,
                "Validator {i} has unexpected public key",
            );
            assert_eq!(
                v.voting_power(),
                15,
                "Validator {i} has unexpected voting power",
            );
        }
    }

    #[test]
    fn malformed_pk_is_rejected_by_public_key_decoding() {
        let pk_bytes: [u8; 32] = assert_ok!(hex::decode(MALFORMED_PK))
            .try_into()
            .expect("MALFORMED_PK is 32 bytes");
        assert!(
            PublicKey::from_bytes(pk_bytes).is_err(),
            "test precondition: MALFORMED_PK must be rejected by PublicKey::from_bytes",
        );
    }

    #[test]
    fn test_skip_single_malformed_validator_in_set() {
        let validators = vec![
            active(VALID_PK_A, 10),
            active(MALFORMED_PK, 10),
            active(VALID_PK_B, 10),
        ];
        let encoded = encode_validators(validators);

        let decoded = abi_decode_validator_set(&encoded).expect("set should decode");

        assert_eq!(decoded.set.validators.len(), 2);
        assert_eq!(decoded.set.total_voting_power(), 20);
        assert_eq!(decoded.skipped.len(), 1);
    }

    #[test]
    fn test_majority_malformed_still_decodes_reduced_set() {
        let validators = vec![
            active(VALID_PK_A, 10),
            active(MALFORMED_PK, 10),
            active(MALFORMED_PK, 10),
        ];
        let encoded = encode_validators(validators);

        let decoded = abi_decode_validator_set(&encoded).expect("set should decode");

        assert_eq!(decoded.set.validators.len(), 1);
        assert_eq!(decoded.set.total_voting_power(), 10);
        assert_eq!(decoded.skipped.len(), 2);
    }

    #[test]
    fn test_minority_malformed_decodes_reduced_set() {
        let validators = vec![
            active(VALID_PK_A, 10),
            active(VALID_PK_B, 10),
            active(VALID_PK_C, 10),
            active(MALFORMED_PK, 10),
        ];
        let encoded = encode_validators(validators);

        let decoded = abi_decode_validator_set(&encoded).expect("set should decode");

        assert_eq!(decoded.set.validators.len(), 3);
        assert_eq!(decoded.set.total_voting_power(), 30);
        assert_eq!(decoded.skipped.len(), 1);
    }

    #[test]
    fn test_lopsided_voting_power_decodes_reduced_set() {
        let validators = vec![active(VALID_PK_A, 90), active(MALFORMED_PK, 10)];
        let encoded = encode_validators(validators);

        let decoded = abi_decode_validator_set(&encoded).expect("set should decode");

        assert_eq!(decoded.set.validators.len(), 1);
        assert_eq!(decoded.set.total_voting_power(), 90);
        assert_eq!(decoded.skipped.len(), 1);
    }

    #[test]
    fn test_corrupted_public_key_leaves_set_empty_and_errors() {
        let pub_key = "c992c8696818bda11d628f38584022a6332c144b7f929b4d972bd39a23244aec";

        let raw_valset = [
            "0000000000000000000000000000000000000000000000000000000000000020",
            "0000000000000000000000000000000000000000000000000000000000000001",
            "0000000000000000000000000000000000000000000000000000000000000020",
            "0000000000000000000000000000000000000000000000000000000000000002",
            "0000000000000000000000000000000000000000000000000000000000000060",
            "0000000000000000000000000000000000000000000000000000000000000014",
            "0000000000000000000000000000000000000000000000000000000000000020",
            pub_key,
        ];
        let mut bytes = hex::decode(raw_valset.concat()).unwrap();
        let decoded = abi_decode_validator_set(&bytes).unwrap();
        assert_eq!(decoded.set.validators.len(), 1);

        let flip_byte_index = bytes.len() - 19;
        bytes[flip_byte_index] ^= 0b0000_1000;

        assert_err_matches!(
            abi_decode_validator_set(&bytes),
            ValidatorSetDecodeError::Empty { skipped } if skipped.len() == 1
        );
    }
}

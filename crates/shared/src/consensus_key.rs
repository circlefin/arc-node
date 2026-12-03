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

//! Admission policy for Ed25519 public keys.
//!
//! ZIP-215 signature verification accepts any public key that decompresses. Callers that treat
//! a valid signature as proof of secret-key possession need a narrower admission policy:
//! - Small-order keys allow anyone to produce a signature that verifies for any message.
//! - Non-canonical encodings give one point multiple byte representations, allowing byte-level
//!   uniqueness checks to admit the same key more than once. Every decodable non-canonical
//!   encoding is also small-order or mixed-order, so the canonical check only determines the
//!   reported error.
//! - Mixed-order keys do not arise from standard key generation, and cofactored and
//!   cofactorless Ed25519 verifiers disagree on their honestly generated signatures.
//!
//! This policy accepts only canonical encodings of prime-order points, while signature
//! verification remains ZIP-215 compliant. Keeping the policy in a shared crate gives callers
//! one reusable admission rule.
//!
//! The execution-layer Ed25519 precompile applies this policy. Consensus-layer validator-set
//! decoding accepts any key that decompresses and can therefore admit keys rejected here.

use curve25519_dalek_ng::edwards::CompressedEdwardsY;

/// Why a 32-byte Ed25519 public key is not admissible as a consensus (validator) key.
///
/// When a key has several defects, the variant reports the first check that
/// [`check_consensus_key`] fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConsensusKeyError {
    /// The bytes are not the encoding of any point on the curve.
    #[error("public key is not a point on the Ed25519 curve")]
    NotOnCurve,
    /// The bytes decode to a point but are not that point's canonical encoding.
    #[error("public key is not canonically encoded")]
    NonCanonical,
    /// The point lies in the 8-torsion subgroup (identity included).
    #[error("public key is a small-order point")]
    SmallOrder,
    /// The point has a non-zero torsion component, so it lies outside the prime-order subgroup.
    #[error("public key has a torsion component")]
    MixedOrder,
}

/// Accepts exactly canonical encodings of points of prime order l.
///
/// The order of the checks decides which error a key with several defects reports, and callers
/// expose that error: the precompile turns it into revert data that contracts can read. Once the
/// Ed25519 precompile is active, any change in behavior here, such as an added or removed check
/// or a curve-library upgrade that changes accepted keys or reported errors, requires a hardfork.
///
/// Every small-order point except the identity also fails the torsion-free check, so the
/// small-order check runs first to report them as small-order. The identity passes the
/// torsion-free check, which is why the small-order check is needed at all.
pub fn check_consensus_key(key: &[u8; 32]) -> Result<(), ConsensusKeyError> {
    let point = CompressedEdwardsY(*key)
        .decompress()
        .ok_or(ConsensusKeyError::NotOnCurve)?;
    if point.compress().to_bytes() != *key {
        return Err(ConsensusKeyError::NonCanonical);
    }
    if point.is_small_order() {
        return Err(ConsensusKeyError::SmallOrder);
    }
    if !point.is_torsion_free() {
        return Err(ConsensusKeyError::MixedOrder);
    }
    Ok(())
}

/// Centralizes vectors for every consensus-key policy outcome, with provenance, for reuse across
/// this crate and downstream test suites.
#[cfg(any(test, feature = "test-utils"))]
pub mod test_vectors {
    use alloy_primitives::hex;

    /// A y-coordinate that is not on the curve.
    pub const NOT_ON_CURVE: [u8; 32] = {
        let mut bytes = [1u8; 32];
        bytes[31] = 0;
        bytes
    };

    /// Non-canonical encoding of a small-order point. Case 10 of `novifinancial/ed25519-speccheck`
    /// (`cases.json` at 65519336fda78a3d016e947df6d82848aca0c9da), from "Taming the many EdDSAs",
    /// <https://eprint.iacr.org/2020/1244>, Appendix C.
    pub const SPECCHECK_CASE10_VK: [u8; 32] =
        hex!("ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");

    /// Small-order point other than the identity. Case 0 of `novifinancial/ed25519-speccheck`
    /// (`cases.json` at 65519336fda78a3d016e947df6d82848aca0c9da), from "Taming the many EdDSAs",
    /// <https://eprint.iacr.org/2020/1244>, Appendix C.
    pub const SPECCHECK_CASE0_VK: [u8; 32] =
        hex!("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa");

    /// Mixed-order point. Case 2 of `novifinancial/ed25519-speccheck` (`cases.json` at
    /// 65519336fda78a3d016e947df6d82848aca0c9da), from "Taming the many EdDSAs",
    /// <https://eprint.iacr.org/2020/1244>, Appendix C.
    pub const SPECCHECK_CASE2_VK: [u8; 32] =
        hex!("f7badec5b8abeaf699583992219b7b223f1df3fbbea919844e3f7c554a43dd43");

    /// RFC 8032 section 7.1, TEST 1.
    pub const RFC8032_TEST1_VK: [u8; 32] =
        hex!("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");

    /// The identity's canonical encoding: torsion-free, so only the small-order check rejects it.
    pub const IDENTITY: [u8; 32] =
        hex!("0100000000000000000000000000000000000000000000000000000000000000");

    /// Identity encoded with y = p + 1; decompression accepts the unreduced coordinate, but the
    /// canonical check rejects it.
    pub const IDENTITY_Y_ABOVE_P: [u8; 32] =
        hex!("eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f");
}

#[cfg(test)]
mod tests {
    use super::test_vectors::*;
    use super::*;
    use rstest::rstest;
    use std::collections::HashSet;

    #[rstest]
    #[case::not_on_curve(NOT_ON_CURVE, Err(ConsensusKeyError::NotOnCurve))]
    // Also small-order, so this pins the canonical check before the small-order check.
    #[case::non_canonical(SPECCHECK_CASE10_VK, Err(ConsensusKeyError::NonCanonical))]
    #[case::y_above_p(IDENTITY_Y_ABOVE_P, Err(ConsensusKeyError::NonCanonical))]
    // The identity passes the torsion-free check, so this pins that the small-order check is
    // required.
    #[case::identity(IDENTITY, Err(ConsensusKeyError::SmallOrder))]
    // Not the identity, so it also fails the torsion-free check; this pins the
    // small-order check before the torsion-free check.
    #[case::small_order(SPECCHECK_CASE0_VK, Err(ConsensusKeyError::SmallOrder))]
    #[case::mixed_order(SPECCHECK_CASE2_VK, Err(ConsensusKeyError::MixedOrder))]
    #[case::prime_order(RFC8032_TEST1_VK, Ok(()))]
    fn each_check_reports_its_error(
        #[case] key: [u8; 32],
        #[case] expected: Result<(), ConsensusKeyError>,
    ) {
        assert_eq!(check_consensus_key(&key), expected);
    }

    #[test]
    fn display_strings_are_distinct() {
        let messages = [
            ConsensusKeyError::NotOnCurve,
            ConsensusKeyError::NonCanonical,
            ConsensusKeyError::SmallOrder,
            ConsensusKeyError::MixedOrder,
        ]
        .map(|e| e.to_string());
        assert!(messages.iter().all(|m| !m.is_empty()));
        assert_eq!(
            messages.iter().collect::<HashSet<_>>().len(),
            messages.len()
        );
    }
}

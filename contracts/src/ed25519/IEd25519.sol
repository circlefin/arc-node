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
pragma solidity ^0.8.29;

/// @title IEd25519 — Ed25519 verification with key admission checks
/// @notice Deployed at 0x1800000000000000000000000000000000000006 from the Zero9 hardfork.
interface IEd25519 {
    /// @notice Verifies an Ed25519 signature using ZIP-215 and the shared key admission policy.
    /// @dev `vk` must canonically encode a point of prime order. ZIP-215 alone accepts small-order
    ///      keys, for which signatures can be forged without the secret key. For an admitted key,
    ///      signature verification agrees with the consensus verifier.
    ///      Uses plain Ed25519 on the supplied bytes. Callers define the message domain and
    ///      replay protection.
    ///      Gas cost: 25,000 base + 22 per 32-byte word of message. A partial 32-byte word counts
    ///      as a full word.
    ///      Reverts with the first failing check. The following failures revert for 200 gas:
    ///      - Calldata shorter than 4 bytes: "Input too short"
    ///      - Unknown selector: "Invalid selector"
    ///      - Malformed ABI: "Execution reverted"
    ///      - `vk` is not 32 bytes: "Invalid verifying key length"
    ///      - `sig` is not 64 bytes: "Invalid signature length"
    ///      After the verification charge, key checks revert as follows:
    ///      - `vk` does not decode: "Invalid verifying key"
    ///      - `vk` is not canonical: "Non-canonical verifying key"
    ///      - `vk` has small order, including the identity: "Small-order verifying key"
    ///      - `vk` has a torsion component: "Mixed-order verifying key"
    ///      Insufficient gas for the applicable 200-gas revert or the verification charge halts
    ///      the call with out of gas instead of reverting.
    /// @param vk Canonically encoded prime-order public key (32 bytes).
    /// @param message Signed message bytes.
    /// @param sig Signature (64 bytes, R || S).
    /// @return True for a valid signature; false for one that fails verification.
    function verifyEd25519(bytes memory vk, bytes memory message, bytes memory sig)
        external
        view
        returns (bool);
}

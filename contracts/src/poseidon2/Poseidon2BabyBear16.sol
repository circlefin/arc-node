// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

/// A raw 64-byte call. Word 0 contains lanes 0..7, word 1 contains lanes 8..15.
/// Within each word the least significant uint32 is the first lane.
library Poseidon2BabyBear16 {
    function permute(uint256 low, uint256 high) internal view returns (uint256 lo, uint256 hi) {
        assembly ("memory-safe") {
            let ptr := mload(0x40)
            mstore(ptr, low)
            mstore(add(ptr, 32), high)
            if iszero(staticcall(gas(), 0x1800000000000000000000000000000000000008, ptr, 64, ptr, 64)) {
                revert(0, 0)
            }
            if iszero(eq(returndatasize(), 64)) { revert(0, 0) }
            lo := mload(ptr)
            hi := mload(add(ptr, 32))
        }
    }
}

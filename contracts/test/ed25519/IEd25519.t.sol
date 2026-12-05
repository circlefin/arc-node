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

import {Test} from "forge-std/Test.sol";

import {IEd25519} from "../../src/ed25519/IEd25519.sol";

contract IEd25519Test is Test {
    /// Rust and Solidity declare the ABI independently; pinning the same signature and selector
    /// on both sides catches accidental interface drift.
    function test_selector() public pure {
        bytes4 expected = bytes4(keccak256("verifyEd25519(bytes,bytes,bytes)"));
        assertEq(IEd25519.verifyEd25519.selector, expected);
        assertEq(IEd25519.verifyEd25519.selector, bytes4(0x17046c15));
    }
}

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

use std::time::Duration;

use tracing::debug;

use arc_consensus_types::ConsensusParams;
use malachitebft_core_types::LinearTimeouts;

use alloy_sol_macro::sol;
use alloy_sol_types::SolCall;

// ABI types for encoding calls to and decoding returns from the
// consensusParams and isBlocklisted functions.
sol! {
    struct ContractConsensusParams {
        uint16 timeoutProposeMs;
        uint16 timeoutProposeDeltaMs;
        uint16 timeoutPrevoteMs;
        uint16 timeoutPrevoteDeltaMs;
        uint16 timeoutPrecommitMs;
        uint16 timeoutPrecommitDeltaMs;
        uint16 timeoutRebroadcastMs;
        uint16 targetBlockTimeMs;
    }

    function consensusParams() external view override returns (ContractConsensusParams memory);
    function isBlocklisted(address account) external view returns (bool _isBlocklisted);
}

pub fn abi_decode_consensus_params(result: Vec<u8>) -> eyre::Result<ConsensusParams> {
    // Decode the function's return payload exactly as the ABI defines it.
    let contract_params: ContractConsensusParams =
        consensusParamsCall::abi_decode_returns(&result)?;

    let target_block_time = (contract_params.targetBlockTimeMs != 0)
        .then(|| Duration::from_millis(contract_params.targetBlockTimeMs as u64));

    // Map contract consensus params to use the domain type
    let consensus_params = ConsensusParams::new(
        target_block_time,
        LinearTimeouts {
            propose: Duration::from_millis(contract_params.timeoutProposeMs as u64),
            propose_delta: Duration::from_millis(contract_params.timeoutProposeDeltaMs as u64),
            prevote: Duration::from_millis(contract_params.timeoutPrevoteMs as u64),
            prevote_delta: Duration::from_millis(contract_params.timeoutPrevoteDeltaMs as u64),
            precommit: Duration::from_millis(contract_params.timeoutPrecommitMs as u64),
            precommit_delta: Duration::from_millis(contract_params.timeoutPrecommitDeltaMs as u64),
            rebroadcast: Duration::from_millis(contract_params.timeoutRebroadcastMs as u64),
            ..LinearTimeouts::default()
        },
    );

    debug!("ABI decoded consensus params: {consensus_params:?}");
    Ok(consensus_params)
}

/// Returns the boolean decoded from a NativeCoinControl `isBlocklisted` call.
///
/// A truncated or malformed return propagates as an error rather than defaulting to
/// "not blocklisted".
pub fn abi_decode_is_blocklisted(result: Vec<u8>) -> eyre::Result<bool> {
    Ok(isBlocklistedCall::abi_decode_returns(&result)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_consensus_params_abi() {
        // Test data representing ABI-encoded consensus parameters
        // Each uint16 is 32 bytes in ABI encoding (padded to 32 bytes)
        let raw_consensus_params = [
            "00000000000000000000000000000000000000000000000000000000000003e8", // timeoutProposeMs = 1000
            "000000000000000000000000000000000000000000000000000000000000012c", // timeoutProposeDeltaMs = 300
            "00000000000000000000000000000000000000000000000000000000000007d0", // timeoutPrevoteMs = 2000
            "000000000000000000000000000000000000000000000000000000000000012c", // timeoutPrevoteDeltaMs = 300
            "0000000000000000000000000000000000000000000000000000000000000bb8", // timeoutPrecommitMs = 3000
            "000000000000000000000000000000000000000000000000000000000000012c", // timeoutPrecommitDeltaMs = 300
            "0000000000000000000000000000000000000000000000000000000000000fa0", // timeoutRebroadcastMs = 4000
            "0000000000000000000000000000000000000000000000000000000000001388", // targetBlockTimeMs = 5000
        ];
        let result = hex::decode(raw_consensus_params.concat()).unwrap();

        let consensus_params = abi_decode_consensus_params(result).unwrap();

        assert_eq!(
            consensus_params.timeouts().propose,
            Duration::from_millis(1000)
        );
        assert_eq!(
            consensus_params.timeouts().propose_delta,
            Duration::from_millis(300)
        );
        assert_eq!(
            consensus_params.timeouts().prevote,
            Duration::from_millis(2000)
        );
        assert_eq!(
            consensus_params.timeouts().prevote_delta,
            Duration::from_millis(300)
        );
        assert_eq!(
            consensus_params.timeouts().precommit,
            Duration::from_millis(3000)
        );
        assert_eq!(
            consensus_params.timeouts().precommit_delta,
            Duration::from_millis(300)
        );
        assert_eq!(
            consensus_params.timeouts().rebroadcast,
            Duration::from_millis(4000)
        );
        assert_eq!(
            consensus_params.target_block_time(),
            Some(Duration::from_millis(500))
        );
    }

    #[test]
    fn test_decode_consensus_params_with_zero_values_returns_default() {
        // Test with all zero values
        let raw_consensus_params = [
            "0000000000000000000000000000000000000000000000000000000000000000", // timeoutProposeMs = 0
            "0000000000000000000000000000000000000000000000000000000000000000", // timeoutProposeDeltaMs = 0
            "0000000000000000000000000000000000000000000000000000000000000000", // timeoutPrevoteMs = 0
            "0000000000000000000000000000000000000000000000000000000000000000", // timeoutPrevoteDeltaMs = 0
            "0000000000000000000000000000000000000000000000000000000000000000", // timeoutPrecommitMs = 0
            "0000000000000000000000000000000000000000000000000000000000000000", // timeoutPrecommitDeltaMs = 0
            "0000000000000000000000000000000000000000000000000000000000000000", // timeoutRebroadcastMs = 0
            "0000000000000000000000000000000000000000000000000000000000000000", // targetBlockTimeMs = 0
        ];
        let result = hex::decode(raw_consensus_params.concat()).unwrap();

        let consensus_params = abi_decode_consensus_params(result).unwrap();
        let default = ConsensusParams::default();

        assert_eq!(
            consensus_params.timeouts().propose,
            default.timeouts().propose
        );
        assert_eq!(
            consensus_params.timeouts().propose_delta,
            default.timeouts().propose_delta
        );
        assert_eq!(
            consensus_params.timeouts().prevote,
            default.timeouts().prevote
        );
        assert_eq!(
            consensus_params.timeouts().prevote_delta,
            default.timeouts().prevote_delta
        );
        assert_eq!(
            consensus_params.timeouts().precommit,
            default.timeouts().precommit
        );
        assert_eq!(
            consensus_params.timeouts().precommit_delta,
            default.timeouts().precommit_delta
        );
        assert_eq!(
            consensus_params.timeouts().rebroadcast,
            default.timeouts().rebroadcast
        );
        // target_block_time should be None when 0 is provided
        assert_eq!(consensus_params.target_block_time(), None);
    }

    #[test]
    fn test_decode_consensus_params_with_max_values_returns_default() {
        // Test with maximum uint16 values (65535)
        let raw_consensus_params = [
            "000000000000000000000000000000000000000000000000000000000000ffff", // timeoutProposeMs = 65535
            "000000000000000000000000000000000000000000000000000000000000ffff", // timeoutProposeDeltaMs = 65535
            "000000000000000000000000000000000000000000000000000000000000ffff", // timeoutPrevoteMs = 65535
            "000000000000000000000000000000000000000000000000000000000000ffff", // timeoutPrevoteDeltaMs = 65535
            "000000000000000000000000000000000000000000000000000000000000ffff", // timeoutPrecommitMs = 65535
            "000000000000000000000000000000000000000000000000000000000000ffff", // timeoutPrecommitDeltaMs = 65535
            "000000000000000000000000000000000000000000000000000000000000ffff", // timeoutRebroadcastMs = 65535
            "000000000000000000000000000000000000000000000000000000000000ffff", // targetBlockTimeMs = 65535
        ];
        let result = hex::decode(raw_consensus_params.concat()).unwrap();

        let default = ConsensusParams::default();
        let consensus_params = abi_decode_consensus_params(result).unwrap();

        assert_eq!(
            consensus_params.timeouts().propose,
            default.timeouts().propose
        );
        assert_eq!(
            consensus_params.timeouts().propose_delta,
            default.timeouts().propose_delta
        );
        assert_eq!(
            consensus_params.timeouts().prevote,
            default.timeouts().prevote
        );
        assert_eq!(
            consensus_params.timeouts().prevote_delta,
            default.timeouts().prevote_delta
        );
        assert_eq!(
            consensus_params.timeouts().precommit,
            default.timeouts().precommit
        );
        assert_eq!(
            consensus_params.timeouts().precommit_delta,
            default.timeouts().precommit_delta
        );
        assert_eq!(
            consensus_params.timeouts().rebroadcast,
            default.timeouts().rebroadcast
        );
        assert_eq!(
            consensus_params.target_block_time(),
            default.target_block_time()
        );
    }

    #[test]
    fn test_decode_consensus_params_invalid_data() {
        // Test with invalid data (too short)
        let invalid_data =
            hex::decode("0000000000000000000000000000000000000000000000000000000000000000")
                .unwrap();

        let result = abi_decode_consensus_params(invalid_data);
        assert!(result.is_err(), "Expected error for invalid data");
    }
}

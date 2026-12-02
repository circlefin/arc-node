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

//! Shared test fixtures for the `consensus_ready` submodules' unit tests.

use std::sync::Arc;

use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, U256};
use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
use alloy_rpc_types_eth::BlockNumberOrTag;
use mockall::predicate::*;

use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::{ConsensusParams, ValidatorSet, B256};
use arc_eth_engine::capabilities::EngineCapabilities;
use arc_eth_engine::json_structures::ExecutionBlock;
use arc_eth_engine::mocks::{MockEngineAPI, MockEthereumAPI};

use crate::metrics::AppMetrics;

// Helper functions for creating test fixtures
pub(super) fn test_execution_block(height: u64, timestamp: u64) -> ExecutionBlock {
    ExecutionBlock {
        block_hash: B256::repeat_byte((height % 256) as u8),
        block_number: height,
        parent_hash: if height > 0 {
            B256::repeat_byte(((height - 1) % 256) as u8)
        } else {
            B256::ZERO
        },
        timestamp,
    }
}

pub(super) fn test_payload(height: u64, timestamp: u64) -> ArcPayload {
    ArcPayload::Legacy(ExecutionPayloadV3 {
        payload_inner: ExecutionPayloadV2 {
            payload_inner: ExecutionPayloadV1 {
                parent_hash: if height > 0 {
                    B256::repeat_byte(((height - 1) % 256) as u8)
                } else {
                    B256::ZERO
                },
                fee_recipient: AlloyAddress::ZERO,
                state_root: B256::ZERO,
                receipts_root: B256::ZERO,
                logs_bloom: Bloom::default(),
                prev_randao: B256::ZERO,
                block_number: height,
                gas_limit: 30000000,
                gas_used: 0,
                timestamp,
                extra_data: AlloyBytes::default(),
                base_fee_per_gas: U256::from(1u64),
                block_hash: B256::repeat_byte((height % 256) as u8),
                transactions: vec![],
            },
            withdrawals: vec![],
        },
        blob_gas_used: 0,
        excess_blob_gas: 0,
    })
}

pub(super) fn test_validator_set() -> ValidatorSet {
    ValidatorSet {
        validators: Arc::new(vec![]),
    }
}

pub(super) fn test_consensus_params() -> ConsensusParams {
    ConsensusParams::default()
}

pub(super) fn test_metrics() -> AppMetrics {
    AppMetrics::default()
}

pub(super) fn setup_mock_engine_api_success() -> MockEngineAPI {
    let mut engine_api = MockEngineAPI::new();
    engine_api
        .expect_exchange_capabilities()
        .return_once(|| Ok(EngineCapabilities::all()));
    engine_api
}

pub(super) fn setup_mock_ethereum_api_with_block(
    block: ExecutionBlock,
    latest_height: u64,
) -> MockEthereumAPI {
    let mut ethereum_api = MockEthereumAPI::new();
    ethereum_api
        .expect_get_block_by_number()
        .with(eq(BlockNumberOrTag::Latest))
        .returning(move |_| Ok(Some(block)));
    ethereum_api
        .expect_get_signing_validator_set()
        .with(eq(latest_height + 1))
        .returning(|_| Ok(test_validator_set()));
    ethereum_api
        .expect_get_consensus_params()
        .with(eq(latest_height))
        .returning(|_| Ok(test_consensus_params()));
    ethereum_api
}

pub(super) fn setup_mock_ethereum_api_no_block() -> MockEthereumAPI {
    let mut ethereum_api = MockEthereumAPI::new();
    ethereum_api
        .expect_get_block_by_number()
        .with(eq(BlockNumberOrTag::Latest))
        .returning(|_| Ok(None));
    ethereum_api
}

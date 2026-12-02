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

use alloy_primitives::{address, Address as AlloyAddress};

// Engine API method names
pub const ENGINE_NEW_PAYLOAD_V1: &str = "engine_newPayloadV1";
pub const ENGINE_NEW_PAYLOAD_V2: &str = "engine_newPayloadV2";
pub const ENGINE_NEW_PAYLOAD_V3: &str = "engine_newPayloadV3";
pub const ENGINE_NEW_PAYLOAD_V4: &str = "engine_newPayloadV4";

pub const ENGINE_GET_PAYLOAD_V1: &str = "engine_getPayloadV1";
pub const ENGINE_GET_PAYLOAD_V2: &str = "engine_getPayloadV2";
pub const ENGINE_GET_PAYLOAD_V3: &str = "engine_getPayloadV3";
pub const ENGINE_GET_PAYLOAD_V4: &str = "engine_getPayloadV4";
pub const ENGINE_GET_PAYLOAD_V5: &str = "engine_getPayloadV5";

pub const ENGINE_FORKCHOICE_UPDATED_V1: &str = "engine_forkchoiceUpdatedV1";
pub const ENGINE_FORKCHOICE_UPDATED_V2: &str = "engine_forkchoiceUpdatedV2";
pub const ENGINE_FORKCHOICE_UPDATED_V3: &str = "engine_forkchoiceUpdatedV3";

pub const ENGINE_GET_PAYLOAD_BODIES_BY_HASH_V1: &str = "engine_getPayloadBodiesByHashV1";
pub const ENGINE_GET_PAYLOAD_BODIES_BY_RANGE_V1: &str = "engine_getPayloadBodiesByRangeV1";

pub const ENGINE_EXCHANGE_CAPABILITIES: &str = "engine_exchangeCapabilities";

pub const ENGINE_GET_CLIENT_VERSION_V1: &str = "engine_getClientVersionV1";

pub const ENGINE_GET_BLOBS_V1: &str = "engine_getBlobsV1";

// Engine API timeouts.
//
// newPayload, getPayload and forkchoiceUpdated share the proposer's critical
// path (forkchoiceUpdated starts the build, getPayload retrieves the payload,
// newPayload self-validates it), which consensus already bounds with the
// round's propose budget (GetValue timeout, 3s at round 0). These values are
// deliberately equal: they are a sanity backstop against a hung EL, not a
// tuned per-call latency bound — a value below the others (getPayload was 2s)
// makes that call fail spuriously under EL load even though the round budget
// would have allowed more time. `Engine` resolves them as floors: used as-is
// on unbudgeted paths, and extended by the remaining consensus budget on
// budgeted ones (see `EngineDeadline::call_timeout` for why the budget never
// shrinks them).
pub const ENGINE_NEW_PAYLOAD_TIMEOUT: Duration = Duration::from_secs(8);
pub const ENGINE_GET_PAYLOAD_TIMEOUT: Duration = Duration::from_secs(8);
pub const ENGINE_FORKCHOICE_UPDATED_TIMEOUT: Duration = Duration::from_secs(8);
// pub const ENGINE_GET_PAYLOAD_BODIES_TIMEOUT: Duration = Duration::from_secs(10);
pub const ENGINE_EXCHANGE_CAPABILITIES_TIMEOUT: Duration = Duration::from_secs(1);
// pub const ENGINE_GET_CLIENT_VERSION_TIMEOUT: Duration = Duration::from_secs(1);
// pub const ENGINE_GET_BLOBS_TIMEOUT: Duration = Duration::from_secs(1);

// Ethereum API timeouts
pub const ETH_DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);
pub const ETH_BATCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// IPC client-level timeout (upper-bound safety net set at jsonrpsee Client construction)
pub const IPC_CLIENT_TIMEOUT: Duration = Duration::from_secs(60);

// Retry policy for eth_call requests (validator set, consensus params,
// blocklist check).
pub const ETH_CALL_RETRY: backon::FibonacciBuilder = backon::FibonacciBuilder::new()
    .with_max_times(5)
    .with_min_delay(Duration::from_millis(100))
    .with_max_delay(Duration::from_secs(1));

// Retry policy for eth_getBlockByNumber. Same fibonacci bounds as eth_call.
pub const ETH_GET_BLOCK_RETRY: backon::FibonacciBuilder = backon::FibonacciBuilder::new()
    .with_max_times(5)
    .with_min_delay(Duration::from_millis(100))
    .with_max_delay(Duration::from_secs(1));

pub const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(3);

// Engine API retries for IPC -- No need to keep trying forever (already done when connecting to IPC socket).
pub const ENGINE_EXCHANGE_CAPABILITIES_RETRY_IPC: backon::FibonacciBuilder =
    backon::FibonacciBuilder::new()
        .with_min_delay(Duration::from_millis(100))
        .with_max_delay(Duration::from_secs(1))
        .with_max_times(30);

// Retry policy for IPC Engine API calls (newPayload, forkchoiceUpdated).
// Both are idempotent per the Engine API spec. `EngineIPC` also caps the
// complete retry sequence to the caller's timeout (the per-attempt
// timeout does not), so a hung EL cannot occupy consensus for
// ~`max_times * ENGINE_*_TIMEOUT`.
pub const ENGINE_API_RETRY_IPC: backon::FibonacciBuilder = backon::FibonacciBuilder::new()
    .with_min_delay(Duration::from_millis(200))
    .with_max_delay(Duration::from_secs(2))
    .with_max_times(5);

// Engine API methods supported by this implementation
pub static NODE_CAPABILITIES: &[&str] = &[
    // ENGINE_NEW_PAYLOAD_V1,
    // ENGINE_NEW_PAYLOAD_V2,
    // ENGINE_NEW_PAYLOAD_V3,
    ENGINE_NEW_PAYLOAD_V4,
    // ENGINE_GET_PAYLOAD_V1,
    // ENGINE_GET_PAYLOAD_V2,
    // ENGINE_GET_PAYLOAD_V3,
    ENGINE_GET_PAYLOAD_V4,
    ENGINE_GET_PAYLOAD_V5,
    // ENGINE_FORKCHOICE_UPDATED_V1,
    // ENGINE_FORKCHOICE_UPDATED_V2,
    ENGINE_FORKCHOICE_UPDATED_V3,
    // ENGINE_GET_PAYLOAD_BODIES_BY_HASH_V1,
    // ENGINE_GET_PAYLOAD_BODIES_BY_RANGE_V1,
    // ENGINE_GET_CLIENT_VERSION_V1,
    // ENGINE_GET_BLOBS_V1,
];

/// `ValidatorRegistry` proxy address, shared with the execution layer.
pub(crate) use arc_consensus_types::validator_registry::VALIDATOR_REGISTRY_ADDRESS;

/// `ProtocolConfig` is an AdminUpgradeableProxy: the proxy address is fixed even if the
/// implementation behind it changes. See scripts/genesis/addresses.ts.
pub(crate) const PROTOCOL_CONFIG_ADDRESS: AlloyAddress =
    address!("0x3600000000000000000000000000000000000001");

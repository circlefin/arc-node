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

//! HTTP JSON-RPC clients for the Engine API and the `eth_*` namespace.
//!
//! The benchmark drives arbitrary remote nodes over HTTP, which a Unix socket
//! cannot reach, so these clients live here rather than in `arc-eth-engine` —
//! that crate speaks only IPC.

pub mod engine_rpc;
pub mod ethereum_rpc;

mod auth;
mod json_structs;
mod request_builder;

use std::time::Duration;

/// Engine API method names, from the execution-apis specification.
const ENGINE_NEW_PAYLOAD_V4: &str = "engine_newPayloadV4";
const ENGINE_GET_PAYLOAD_V4: &str = "engine_getPayloadV4";
const ENGINE_GET_PAYLOAD_V5: &str = "engine_getPayloadV5";
const ENGINE_FORKCHOICE_UPDATED_V3: &str = "engine_forkchoiceUpdatedV3";
const ENGINE_EXCHANGE_CAPABILITIES: &str = "engine_exchangeCapabilities";

/// Methods the benchmark advertises in `engine_exchangeCapabilities`. Only the
/// versions the benchmark actually calls, so the target node is not asked to
/// confirm support for anything unexercised.
static BENCH_CAPABILITIES: &[&str] = &[
    ENGINE_NEW_PAYLOAD_V4,
    ENGINE_GET_PAYLOAD_V4,
    ENGINE_GET_PAYLOAD_V5,
    ENGINE_FORKCHOICE_UPDATED_V3,
];

/// Bench-local tuning, deliberately independent of the consensus layer's
/// production timeouts.
const EXCHANGE_CAPABILITIES_TIMEOUT: Duration = Duration::from_secs(1);
const EXCHANGE_CAPABILITIES_RETRY_DELAY: Duration = Duration::from_secs(3);

/// Retry `engine_exchangeCapabilities` indefinitely: it runs once at startup
/// against a node that may still be coming up.
const EXCHANGE_CAPABILITIES_RETRY: backon::ConstantBuilder = backon::ConstantBuilder::new()
    .with_delay(EXCHANGE_CAPABILITIES_RETRY_DELAY)
    .without_max_times();

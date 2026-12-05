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

//! Arc EVM Node
//!
//! Implements the core EVM traits that bind all of the execution layer
//! functionality together.

pub mod arc_engine_api;
pub mod engine;
pub mod node;
pub mod payload;
pub mod rebroadcast;
pub mod rpc;
pub mod rpc_convert;
pub mod rpc_middleware;
pub mod rpc_types;

// Re-export commonly used types
pub use arc_execution_payload::ArcEngineTypes;
pub use engine::ArcEngineValidator;
pub use rpc_middleware::{
    ArcRpcLayer, ArcRpcLimits, CallManyLimits, ARC_RPC_MAX_BATCH_ENTRIES_DEFAULT,
    ARC_RPC_MAX_CALL_MANY_CALLS_DEFAULT, ARC_RPC_MAX_CALL_MANY_STATE_OVERRIDES_DEFAULT,
    DEFAULT_TX_RELAY_TIMEOUT,
};

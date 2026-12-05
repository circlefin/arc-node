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

pub mod capabilities;
pub mod deadline;
pub mod engine;
pub mod errors;
pub mod genesis;
pub mod ipc;
pub mod json_structures;
pub mod retry;
pub mod rpc_block;

mod abi_utils;
mod sync_payload;
pub use sync_payload::payload_from_rpc_block;

mod constants;
pub use constants::{
    ENGINE_FORKCHOICE_UPDATED_TIMEOUT, ENGINE_GET_PAYLOAD_TIMEOUT, ENGINE_NEW_PAYLOAD_TIMEOUT,
    INITIAL_RETRY_DELAY,
};

#[cfg(any(test, feature = "mocks"))]
pub mod mocks {
    pub use crate::engine::{MockEngineAPI, MockEthereumAPI};

    pub mod eth_blocks {
        pub use crate::sync_payload::test_utils::{
            decoded, sample_transaction, self_consistent_block, v1_fields, with_tampered_hash,
        };
    }
}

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

//! Arc Network - A custom Reth node implementation
//!
//! This crate demonstrates how to build a custom blockchain node using Reth
//! with custom EVM configuration, precompiles, and transaction pool.

mod args;

pub use args::patch_node_command_defaults;

pub mod metrics;

/// Precompute width used by revm's KZG point evaluation precompile (`0x0a`).
///
/// Must match the width revm passes to `c_kzg::ethereum_kzg_settings`; a different width
/// would fill a different cache slot and leave the one revm reads cold.
const KZG_PRECOMPUTE: u64 = 8;

/// Force-initialize the process-wide KZG trusted setup used by precompile `0x0a`.
///
/// revm loads it lazily, which costs ~2 s on first use. Without this, the first transaction that
/// reaches `0x0a` after a restart pays that cost inside block building or `engine_newPayload`,
/// which can exceed the propose timeout. Call once at startup, on a blocking thread. A `0x0a` call
/// that arrives while this runs waits for it to finish and does not start a second init.
/// Blocking and CPU-bound.
pub fn warm_kzg_settings() {
    let _ = c_kzg::ethereum_kzg_settings(KZG_PRECOMPUTE);
}

// Re-export commonly used types
pub use arc_evm::{ArcEvmConfig, ArcEvmFactory};
pub use arc_evm_node::ArcEngineValidator;
pub use arc_execution_validation::ArcConsensus;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_kzg_settings_leaves_cache_hot() {
        warm_kzg_settings();
        // The slot is now initialized: a second lookup must be far below the ~2 s cold cost.
        let start = std::time::Instant::now();
        let _ = c_kzg::ethereum_kzg_settings(KZG_PRECOMPUTE);
        assert!(start.elapsed() < std::time::Duration::from_millis(100));
    }
}

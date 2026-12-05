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

// Lives here, not crates/evm, so execution-payload can depend on this without arc-evm.
use alloy_evm::block::{state::StateDB, BlockExecutorFactory};
use alloy_evm::eth::EthBlockExecutorFactory;
use alloy_evm::EvmFactory;
use reth_evm::execute::BlockExecutionError;
use revm::Inspector;
use std::sync::Arc;

/// To accommodate revm 40+, which cedes state-hook firing to `State<DB>`.
pub trait FlushBeforeRootFinalize: BlockExecutorFactory {
    /// Flushes pending post-block writes, if any. Default: no-op.
    fn flush_before_root_finalize<'a, DB, I>(
        _executor: &mut Self::Executor<'a, DB, I>,
    ) -> Result<(), BlockExecutionError>
    where
        DB: StateDB,
        I: Inspector<<Self::EvmFactory as EvmFactory>::Context<DB>>,
    {
        Ok(())
    }
}

/// Plain reth Ethereum executors have no deferred post-block writes; the default no-op
/// applies. Used by execution-payload's tests, which build payloads against vanilla
/// `EthEvmConfig` rather than Arc's.
impl FlushBeforeRootFinalize
    for EthBlockExecutorFactory<
        reth_ethereum::evm::RethReceiptBuilder,
        Arc<reth_ethereum::chainspec::ChainSpec>,
    >
{
}

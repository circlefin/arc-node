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

//! Block environment for RPC calls against the pending block and for simulated blocks.

use alloy_consensus::BlockHeader;
use alloy_rpc_types_eth::BlockOverrides;
use reth_evm::{ConfigureEvm, NextBlockEnvAttributes};
use reth_primitives_traits::{HeaderTy, SealedHeader};
use reth_rpc_eth_api::helpers::pending_block::{BuildPendingEnv, PendingEnvBuilder};
use reth_rpc_eth_types::EthApiError;

/// Builds the next block's environment at the requested timestamp, or at the parent's.
///
/// Arc blocks may share their parent's timestamp, so the parent's is always a valid next timestamp.
#[derive(Debug, Default, Clone, Copy)]
pub struct ArcPendingEnvBuilder;

impl<Evm> PendingEnvBuilder<Evm> for ArcPendingEnvBuilder
where
    Evm: ConfigureEvm<NextBlockEnvCtx = NextBlockEnvAttributes>,
{
    fn pending_env_attributes(
        &self,
        parent: &SealedHeader<HeaderTy<Evm::Primitives>>,
        block_overrides: Option<&BlockOverrides>,
    ) -> Result<NextBlockEnvAttributes, EthApiError> {
        let mut attributes = NextBlockEnvAttributes::build_pending_env(parent, block_overrides);
        attributes.timestamp = block_overrides
            .and_then(|overrides| overrides.time)
            .unwrap_or_else(|| parent.timestamp());
        Ok(attributes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256};
    use arc_consensus_types::header::ArcHeader;
    use arc_evm::ArcEvmConfig;

    fn parent() -> SealedHeader<ArcHeader> {
        SealedHeader::new(
            ArcHeader::legacy(Header {
                number: 7,
                timestamp: 1_000,
                gas_limit: 30_000_000,
                beneficiary: Address::repeat_byte(0x11),
                ..Default::default()
            }),
            B256::repeat_byte(0x22),
        )
    }

    fn attributes(overrides: Option<&BlockOverrides>) -> NextBlockEnvAttributes {
        PendingEnvBuilder::<ArcEvmConfig>::pending_env_attributes(
            &ArcPendingEnvBuilder,
            &parent(),
            overrides,
        )
        .expect("builder is infallible")
    }

    #[test]
    fn defaults_to_parent_timestamp() {
        let mut expected = NextBlockEnvAttributes::build_pending_env(&parent(), None);
        expected.timestamp = 1_000;

        let actual = attributes(None);
        // `prev_randao` is random per call.
        expected.prev_randao = actual.prev_randao;
        assert_eq!(actual, expected);
    }

    #[test]
    fn uses_overridden_timestamp() {
        let overrides = BlockOverrides {
            time: Some(1_005),
            ..Default::default()
        };
        assert_eq!(attributes(Some(&overrides)).timestamp, 1_005);
    }
}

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

//! `eth_` RPC conversion for Arc's header type.

use arc_consensus_types::header::ArcHeader;
use arc_consensus_types::rpc_header::ArcRpcHeader;
use reth_primitives_traits::SealedHeader;
use reth_rpc_eth_api::transaction::HeaderConverter;
use std::convert::Infallible;

/// Renders an [`ArcHeader`] as [`ArcRpcHeader`], the `eth_` RPC block header.
///
/// reth's default converter is `()`, which needs the RPC header type to implement
/// `FromConsensusHeader<ArcHeader>`. Only `alloy_rpc_types_eth::Header<ArcHeader>` does, and it
/// `#[serde(flatten)]`s an externally tagged enum, which is not the JSON an
/// `eth_getBlockByNumber` caller expects.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArcHeaderConverter;

impl HeaderConverter<ArcHeader, ArcRpcHeader> for ArcHeaderConverter {
    type Err = Infallible;

    fn convert_header(
        &self,
        header: SealedHeader<ArcHeader>,
        block_size: Option<usize>,
    ) -> Result<ArcRpcHeader, Infallible> {
        Ok(ArcRpcHeader::from_sealed_arc_header(header, block_size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloy_consensus::Header;
    use alloy_network::primitives::HeaderResponse as _;
    use alloy_primitives::{B256, U256};
    use arc_consensus_types::header::{ArcHeaderFieldsV1, EncryptedApsStateRoot};
    use arc_consensus_types::{Address, ForkVersion};

    const BLOCK_SIZE: usize = 512;

    fn inner_header() -> Header {
        Header {
            number: 5,
            timestamp: 1_800_000_000,
            parent_hash: B256::repeat_byte(0xab),
            ..Default::default()
        }
    }

    fn v1_fields() -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: 5,
            fork_id: ForkVersion::default(),
            timestamp_nanos: 1_800_000_000_000_000_000,
            proposer: Address::ZERO,
            encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
            next_block_validator_set_hash: B256::ZERO,
        }
    }

    fn convert(header: ArcHeader) -> ArcRpcHeader {
        let sealed = SealedHeader::new(header.clone(), header.hash_slow());
        ArcHeaderConverter
            .convert_header(sealed, Some(BLOCK_SIZE))
            .expect("conversion is infallible")
    }

    #[test]
    fn legacy_renders_the_standard_header() {
        let inner = inner_header();
        let rpc = convert(ArcHeader::legacy(inner.clone()));

        assert_eq!(rpc.hash(), inner.hash_slow());
        assert_eq!(rpc.inner().inner, inner);
        assert_eq!(rpc.inner().size, Some(U256::from(BLOCK_SIZE)));
        assert_eq!(rpc.fields(), None);
    }

    #[test]
    fn v1_hash_is_derivable_from_the_rendered_header() {
        let inner = inner_header();
        let header = ArcHeader::v1(inner.clone(), v1_fields());
        let rpc = convert(header.clone());

        assert_eq!(rpc.inner().inner, inner);
        assert_eq!(rpc.fields(), Some(v1_fields()));
        assert_eq!(rpc.hash(), header.hash_slow());
        assert_eq!(
            rpc.clone()
                .into_arc_header()
                .expect("a rendered V1 header is consistent")
                .hash_slow(),
            rpc.hash()
        );
        // The V1 hash commits to the Arc fields, so it differs from the standard header's.
        assert_ne!(rpc.hash(), inner.hash_slow());
    }
}

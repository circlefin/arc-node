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

use arc_consensus_types::header::ArcHeader;
use reth_primitives_traits::NodePrimitives;

use crate::{ArcTxEnvelope, ArcTxType};

/// Arc block.
pub type ArcBlock = alloy_consensus::Block<ArcTxEnvelope, ArcHeader>;

/// Arc block body.
pub type ArcBlockBody = alloy_consensus::BlockBody<ArcTxEnvelope, ArcHeader>;

/// Arc transaction receipt.
pub type ArcReceipt = reth_ethereum_primitives::Receipt<ArcTxType>;

/// Specifies Arc's node primitive types.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArcPrimitives;

impl NodePrimitives for ArcPrimitives {
    type Block = ArcBlock;
    type BlockHeader = ArcHeader;
    type BlockBody = ArcBlockBody;
    type SignedTx = ArcTxEnvelope;
    type Receipt = ArcReceipt;
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{EthereumReceipt, TxReceipt, TxType};
    use alloy_eips::eip2718::{Decodable2718, Encodable2718};
    use alloy_primitives::{Address, Bytes, Log};
    use reth_codecs::Compact;
    use reth_primitives_traits::proofs::calculate_receipt_root;
    use reth_primitives_traits::FullSignedTx;

    use super::*;

    #[test]
    fn arc_types_satisfy_reth_primitive_bounds() {
        fn assert_transaction<T: FullSignedTx>() {}
        fn assert_primitives<T: NodePrimitives>() {}

        assert_transaction::<ArcTxEnvelope>();
        assert_primitives::<ArcPrimitives>();
    }

    #[test]
    fn ethereum_receipt_encodings_and_roots_remain_unchanged() {
        for tx_type in [
            TxType::Legacy,
            TxType::Eip2930,
            TxType::Eip1559,
            TxType::Eip4844,
            TxType::Eip7702,
        ] {
            let log = Log::new_unchecked(
                Address::repeat_byte(0x11),
                Vec::new(),
                Bytes::from_static(&[1, 2, 3]),
            );
            let ethereum = EthereumReceipt {
                tx_type,
                success: true,
                cumulative_gas_used: 42_000,
                logs: vec![log.clone()],
            };
            let arc = crate::ArcReceipt {
                tx_type: crate::ArcTxType::Ethereum(tx_type),
                success: true,
                cumulative_gas_used: 42_000,
                logs: vec![log],
            };

            let mut ethereum_compact = Vec::new();
            let ethereum_len = ethereum.to_compact(&mut ethereum_compact);
            let mut arc_compact = Vec::new();
            let arc_len = arc.to_compact(&mut arc_compact);
            assert_eq!(arc_compact, ethereum_compact, "{tx_type:?}");
            assert_eq!(arc_len, ethereum_len, "{tx_type:?}");

            let ethereum_with_bloom = ethereum.into_with_bloom();
            let arc_with_bloom = arc.into_with_bloom();
            assert_eq!(
                arc_with_bloom.encoded_2718(),
                ethereum_with_bloom.encoded_2718(),
                "{tx_type:?}"
            );
            assert_eq!(
                calculate_receipt_root(&[arc_with_bloom]),
                calculate_receipt_root(&[ethereum_with_bloom]),
                "{tx_type:?}"
            );
        }
    }

    #[test]
    fn system_receipt_round_trips_storage_and_typed_encoding() {
        let receipt = crate::ArcReceipt {
            tx_type: crate::ArcTxType::System,
            success: true,
            cumulative_gas_used: 50_000,
            logs: Vec::new(),
        };

        let mut compact = Vec::new();
        let len = receipt.to_compact(&mut compact);
        let (decoded, remaining) = crate::ArcReceipt::from_compact(&compact, len);
        assert!(remaining.is_empty());
        assert_eq!(decoded, receipt);

        let receipt_with_bloom = receipt.into_with_bloom();
        let encoded = receipt_with_bloom.encoded_2718();
        assert_eq!(encoded.first(), Some(&crate::SYSTEM_TX_TYPE));
        assert_eq!(
            alloy_consensus::ReceiptWithBloom::<crate::ArcReceipt>::decode_2718_exact(&encoded)
                .unwrap(),
            receipt_with_bloom
        );
    }
}

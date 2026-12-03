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

//! Full RPC block types used by the consensus-to-execution bridge.
//!
//! `eth_getBlockByNumber` returns full transaction JSON. Alloy's Ethereum RPC transaction type
//! cannot deserialize Arc's `0x77` system transaction, so this module selects the Arc type before
//! delegating all common transaction behavior to the decoded variant.

use alloy_consensus::{Transaction, Typed2718};
use alloy_eips::{eip2718::Encodable2718, eip2930::AccessList, eip7702::SignedAuthorization};
use alloy_primitives::{Bytes, TxKind, B256, U256};
use alloy_rlp::BufMut;
use alloy_rpc_types::Transaction as RpcEthereumTransaction;
use arc_consensus_types::rpc_header::ArcRpcBlock;
use arc_consensus_types::SystemTx;
use serde::{Deserialize, Deserializer};

/// A full transaction object returned by `eth_getBlockByNumber`.
///
/// The trait implementations below let the existing execution-payload conversion operate on
/// either variant without introducing a second conversion path for system transactions.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum RpcTransaction {
    Ethereum(RpcEthereumTransaction),
    System(SystemTx),
}

/// A full RPC block whose header may be V1 and whose transactions may include Arc system
/// transactions.
pub type RpcBlock = ArcRpcBlock<RpcTransaction>;

impl<'de> Deserialize<'de> for RpcTransaction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error;

        // Inspect the type before deserializing because the two variants have different fields.
        let value = serde_json::Value::deserialize(deserializer)?;
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("0x77") => serde_json::from_value(value)
                .map(Self::System)
                .map_err(D::Error::custom),
            _ => serde_json::from_value(value)
                .map(Self::Ethereum)
                .map_err(D::Error::custom),
        }
    }
}

impl Typed2718 for RpcTransaction {
    fn ty(&self) -> u8 {
        match self {
            Self::Ethereum(tx) => tx.ty(),
            Self::System(tx) => tx.ty(),
        }
    }
}

impl Encodable2718 for RpcTransaction {
    fn encode_2718_len(&self) -> usize {
        match self {
            Self::Ethereum(tx) => tx.as_ref().encode_2718_len(),
            Self::System(tx) => tx.encode_2718_len(),
        }
    }

    fn encode_2718(&self, out: &mut dyn BufMut) {
        match self {
            Self::Ethereum(tx) => tx.as_ref().encode_2718(out),
            Self::System(tx) => tx.encode_2718(out),
        }
    }
}

impl Transaction for RpcTransaction {
    fn chain_id(&self) -> Option<u64> {
        match self {
            Self::Ethereum(tx) => tx.chain_id(),
            Self::System(tx) => tx.chain_id(),
        }
    }

    fn nonce(&self) -> u64 {
        match self {
            Self::Ethereum(tx) => tx.nonce(),
            Self::System(tx) => tx.nonce(),
        }
    }

    fn gas_limit(&self) -> u64 {
        match self {
            Self::Ethereum(tx) => tx.gas_limit(),
            Self::System(tx) => tx.gas_limit(),
        }
    }

    fn gas_price(&self) -> Option<u128> {
        match self {
            Self::Ethereum(tx) => Transaction::gas_price(tx),
            Self::System(tx) => Transaction::gas_price(tx),
        }
    }

    fn max_fee_per_gas(&self) -> u128 {
        match self {
            Self::Ethereum(tx) => Transaction::max_fee_per_gas(tx),
            Self::System(tx) => Transaction::max_fee_per_gas(tx),
        }
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        match self {
            Self::Ethereum(tx) => tx.max_priority_fee_per_gas(),
            Self::System(tx) => tx.max_priority_fee_per_gas(),
        }
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        match self {
            Self::Ethereum(tx) => tx.max_fee_per_blob_gas(),
            Self::System(tx) => tx.max_fee_per_blob_gas(),
        }
    }

    fn priority_fee_or_price(&self) -> u128 {
        match self {
            Self::Ethereum(tx) => tx.priority_fee_or_price(),
            Self::System(tx) => tx.priority_fee_or_price(),
        }
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        match self {
            Self::Ethereum(tx) => tx.effective_gas_price(base_fee),
            Self::System(tx) => tx.effective_gas_price(base_fee),
        }
    }

    fn is_dynamic_fee(&self) -> bool {
        match self {
            Self::Ethereum(tx) => tx.is_dynamic_fee(),
            Self::System(tx) => tx.is_dynamic_fee(),
        }
    }

    fn kind(&self) -> TxKind {
        match self {
            Self::Ethereum(tx) => tx.kind(),
            Self::System(tx) => tx.kind(),
        }
    }

    fn is_create(&self) -> bool {
        match self {
            Self::Ethereum(tx) => tx.is_create(),
            Self::System(tx) => tx.is_create(),
        }
    }

    fn value(&self) -> U256 {
        match self {
            Self::Ethereum(tx) => tx.value(),
            Self::System(tx) => tx.value(),
        }
    }

    fn input(&self) -> &Bytes {
        match self {
            Self::Ethereum(tx) => tx.input(),
            Self::System(tx) => tx.input(),
        }
    }

    fn access_list(&self) -> Option<&AccessList> {
        match self {
            Self::Ethereum(tx) => tx.access_list(),
            Self::System(tx) => tx.access_list(),
        }
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        match self {
            Self::Ethereum(tx) => tx.blob_versioned_hashes(),
            Self::System(tx) => tx.blob_versioned_hashes(),
        }
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        match self {
            Self::Ethereum(tx) => tx.authorization_list(),
            Self::System(tx) => tx.authorization_list(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip2718::Decodable2718;
    use alloy_primitives::{address, bytes, TxKind};

    fn system_tx() -> SystemTx {
        SystemTx {
            chain_id: 1337,
            nonce: 9,
            gas_limit: 10_000_000,
            from: address!("fffffffffffffffffffffffffffffffffffffffe"),
            to: TxKind::Call(address!("0000000000000000000000000000000000000004")),
            data: bytes!("616476616e63652065706f6368"),
        }
    }

    #[test]
    fn system_rpc_tx_reconstructs_exact_typed_bytes() {
        let tx = system_tx();
        let mut value = serde_json::to_value(&tx).unwrap();
        value["type"] = serde_json::json!("0x77");
        value["hash"] = serde_json::json!(format!("{:#x}", alloy_primitives::B256::ZERO));

        let decoded: RpcTransaction = serde_json::from_value(value).unwrap();

        assert_eq!(decoded.encoded_2718(), tx.encoded_2718());
        assert_eq!(
            SystemTx::decode_2718_exact(&decoded.encoded_2718()).unwrap(),
            tx
        );
    }

    #[test]
    fn non_system_type_is_not_decoded_as_a_system_tx() {
        let mut value = serde_json::to_value(system_tx()).unwrap();
        value["type"] = serde_json::json!("0x7f");

        assert!(serde_json::from_value::<RpcTransaction>(value).is_err());
    }
}

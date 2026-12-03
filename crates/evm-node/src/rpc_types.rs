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

//! Arc-specific RPC types for the execution node.
//!
//! Ethereum transactions continue through Alloy's standard RPC representation. The wrapper in
//! this module only adapts system transactions where the sender is carried in the unsigned
//! transaction and the effective gas price must be reported as zero.

use alloy_consensus::{
    transaction::Recovered, EthereumReceipt, ReceiptWithBloom, Transaction as TransactionTrait,
    Typed2718,
};
use alloy_eips::{eip2930::AccessList, eip7702::SignedAuthorization};
use alloy_network::TransactionResponse;
use alloy_primitives::{Address, BlockHash, Bytes, ChainId, TxKind, B256, U256};
use alloy_rpc_types_eth::{
    Log, Transaction as EthRpcTransaction, TransactionInfo, TransactionReceipt, TransactionRequest,
};
use arc_consensus_types::rpc_header::ArcRpcHeader;
use arc_execution_config::chainspec::ArcChainSpec;
use arc_primitives::{ArcReceipt, ArcTxEnvelope, ArcTxType};
use reth_node_api::FullNodeComponents;
use reth_primitives_traits::TransactionMeta;
use reth_rpc_eth_api::{FromConsensusTx, RpcConverter, RpcTypes};
use reth_rpc_eth_types::receipt::EthReceiptConverter;
use std::{convert::Infallible, sync::Arc};

use crate::rpc_convert::ArcHeaderConverter;

/// RPC transaction response backed by an [`ArcTxEnvelope`].
///
/// Trait methods delegate to Alloy's Ethereum RPC transaction. Custom Serde only handles the
/// system-transaction differences described in `tx_serde`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(
    try_from = "tx_serde::TransactionSerdeHelper",
    into = "tx_serde::TransactionSerdeHelper"
)]
pub struct ArcRpcTransaction {
    inner: EthRpcTransaction<ArcTxEnvelope>,
}

impl ArcRpcTransaction {
    fn from_transaction(tx: Recovered<ArcTxEnvelope>, info: TransactionInfo) -> Self {
        Self {
            inner: EthRpcTransaction::from_transaction(tx, info),
        }
    }

    /// Consumes the RPC response and returns its consensus transaction.
    pub fn into_inner(self) -> ArcTxEnvelope {
        self.inner.into_inner()
    }
}

impl From<ArcRpcTransaction> for ArcTxEnvelope {
    fn from(tx: ArcRpcTransaction) -> Self {
        tx.into_inner()
    }
}

impl FromConsensusTx<ArcTxEnvelope> for ArcRpcTransaction {
    type TxInfo = TransactionInfo;
    type Err = Infallible;

    fn from_consensus_tx(
        envelope: ArcTxEnvelope,
        signer: Address,
        info: Self::TxInfo,
    ) -> Result<Self, Self::Err> {
        match envelope {
            ArcTxEnvelope::Ethereum(tx) => Ok(Self::from_transaction(
                Recovered::new_unchecked(ArcTxEnvelope::Ethereum(tx), signer),
                info,
            )),
            ArcTxEnvelope::System(tx) => {
                let mut rpc = Self::from_transaction(
                    Recovered::new_unchecked(ArcTxEnvelope::System(tx), signer),
                    info,
                );
                // System transactions do not pay gas, but RPC responses still expose gasPrice.
                rpc.inner.effective_gas_price = Some(0);
                Ok(rpc)
            }
        }
    }
}

impl AsRef<ArcTxEnvelope> for ArcRpcTransaction {
    fn as_ref(&self) -> &ArcTxEnvelope {
        self.inner.as_ref()
    }
}

impl Typed2718 for ArcRpcTransaction {
    fn ty(&self) -> u8 {
        self.inner.ty()
    }
}

impl TransactionTrait for ArcRpcTransaction {
    fn chain_id(&self) -> Option<ChainId> {
        self.inner.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.inner.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.inner.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        TransactionTrait::gas_price(&self.inner)
    }

    fn max_fee_per_gas(&self) -> u128 {
        TransactionTrait::max_fee_per_gas(&self.inner)
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.inner.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.inner.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.inner.priority_fee_or_price()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.inner.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.inner.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.inner.kind()
    }

    fn is_create(&self) -> bool {
        self.inner.is_create()
    }

    fn value(&self) -> U256 {
        self.inner.value()
    }

    fn input(&self) -> &Bytes {
        self.inner.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.inner.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.inner.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.inner.authorization_list()
    }
}

impl TransactionResponse for ArcRpcTransaction {
    fn tx_hash(&self) -> B256 {
        self.inner.tx_hash()
    }

    fn block_hash(&self) -> Option<BlockHash> {
        self.inner.block_hash()
    }

    fn block_number(&self) -> Option<u64> {
        self.inner.block_number()
    }

    fn transaction_index(&self) -> Option<u64> {
        self.inner.transaction_index()
    }

    fn from(&self) -> Address {
        self.inner.from()
    }
}

/// Arc's concrete RPC response and request types installed into Reth.
#[derive(Debug, Clone, Copy, Default)]
pub struct ArcRpcTypes;

impl RpcTypes for ArcRpcTypes {
    type Header = ArcRpcHeader;
    type Receipt = TransactionReceipt<ArcRpcReceipt>;
    type Log = Log;
    type TransactionResponse = ArcRpcTransaction;
    type TransactionRequest = TransactionRequest;
}

/// Ethereum-compatible receipt carrying Arc's extended transaction type.
pub type ArcRpcReceipt = ReceiptWithBloom<EthereumReceipt<ArcTxType, Log>>;

/// Receipt conversion callback used by Reth's generic Ethereum RPC converter.
pub type ArcReceiptBuilder = fn(ArcReceipt, usize, TransactionMeta) -> ArcRpcReceipt;

/// Arc's RPC converter with the standard Ethereum pipeline, Arc receipt builder, and Arc header
/// converter.
pub type ArcRpcConverter<N, NetworkT = ArcRpcTypes> = RpcConverter<
    NetworkT,
    <N as FullNodeComponents>::Evm,
    EthReceiptConverter<ArcChainSpec, ArcReceiptBuilder>,
    ArcHeaderConverter,
>;

pub(crate) fn arc_rpc_converter<N: FullNodeComponents, NetworkT>(
    chain_spec: Arc<ArcChainSpec>,
) -> ArcRpcConverter<N, NetworkT> {
    RpcConverter::<NetworkT, <N as FullNodeComponents>::Evm, _>::new(
        EthReceiptConverter::new(chain_spec).with_builder(build_rpc_receipt as ArcReceiptBuilder),
    )
    .with_header_converter(ArcHeaderConverter)
}

fn build_rpc_receipt(
    receipt: ArcReceipt,
    next_log_index: usize,
    meta: TransactionMeta,
) -> ArcRpcReceipt {
    let mut log_index = next_log_index;
    receipt
        .map_logs(|log| {
            let index = log_index;
            log_index = log_index.saturating_add(1);
            Log {
                inner: log,
                block_hash: Some(meta.block_hash),
                block_number: Some(meta.block_number),
                block_timestamp: Some(meta.timestamp),
                transaction_hash: Some(meta.tx_hash),
                transaction_index: Some(meta.index),
                log_index: Some(index as u64),
                removed: false,
            }
        })
        .into()
}

mod tx_serde {
    //! Adapts Alloy's generic RPC transaction Serde to Arc's unsigned system transaction.
    //!
    //! Ethereum envelopes need the recovered sender flattened as `from`. System transactions
    //! already serialize their protocol-provided sender, so flattening it again would emit a
    //! duplicate field. The same adapter preserves Alloy's conditional `gasPrice` behavior.

    use super::*;
    use serde::{de::Error, Deserialize, Serialize};

    /// Helper for the recovered sender, which is omitted when the system envelope owns `from`.
    #[derive(Serialize, Deserialize)]
    struct MaybeFrom {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<Address>,
    }

    /// Helper struct which will be flattened into the transaction and will only contain `gasPrice`
    /// if the inner [`ArcTxEnvelope`] did not consume it.
    #[derive(Serialize, Deserialize)]
    struct MaybeGasPrice {
        #[serde(default, rename = "gasPrice", skip_serializing_if = "Option::is_none")]
        effective_gas_price: Option<U256>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct TransactionSerdeHelper {
        #[serde(flatten)]
        inner: ArcTxEnvelope,
        #[serde(default)]
        block_hash: Option<BlockHash>,
        #[serde(default, with = "alloy_serde::quantity::opt")]
        block_number: Option<u64>,
        #[serde(default, with = "alloy_serde::quantity::opt")]
        transaction_index: Option<u64>,
        #[serde(flatten)]
        sender: MaybeFrom,
        #[serde(flatten)]
        gas_price: MaybeGasPrice,
        #[serde(
            default,
            with = "alloy_serde::quantity::opt",
            skip_serializing_if = "Option::is_none"
        )]
        block_timestamp: Option<u64>,
    }

    impl From<ArcRpcTransaction> for TransactionSerdeHelper {
        fn from(value: ArcRpcTransaction) -> Self {
            let EthRpcTransaction {
                inner,
                block_hash,
                block_number,
                transaction_index,
                effective_gas_price,
                block_timestamp,
            } = value.inner;
            let (inner, from) = inner.into_parts();

            // SystemTx already serializes its protocol-provided sender as `from`.
            let from = (!inner.is_system_tx()).then_some(from);

            let effective_gas_price = if inner.gas_price().is_none() {
                effective_gas_price.map(U256::from)
            } else {
                // If the inner transaction has its own `gasPrice`, don't serialize it here.
                None
            };

            Self {
                inner,
                block_hash,
                block_number,
                transaction_index,
                sender: MaybeFrom { from },
                gas_price: MaybeGasPrice {
                    effective_gas_price,
                },
                block_timestamp,
            }
        }
    }

    impl TryFrom<TransactionSerdeHelper> for ArcRpcTransaction {
        type Error = serde_json::Error;

        fn try_from(value: TransactionSerdeHelper) -> Result<Self, Self::Error> {
            let TransactionSerdeHelper {
                inner,
                block_hash,
                block_number,
                transaction_index,
                sender,
                gas_price,
                block_timestamp,
            } = value;

            // Only system transactions may omit the outer recovered-sender field.
            let from = sender
                .from
                .or_else(|| inner.as_system().map(|tx| tx.from))
                .ok_or_else(|| serde_json::Error::custom("missing `from` field"))?;

            // Prefer an inner `gasPrice`; otherwise use the outer field, saturating to u128.
            let effective_gas_price = inner.gas_price().or_else(|| {
                gas_price
                    .effective_gas_price
                    .map(|price| price.saturating_to())
            });

            Ok(Self {
                inner: EthRpcTransaction {
                    inner: Recovered::new_unchecked(inner, from),
                    block_hash,
                    block_number,
                    transaction_index,
                    effective_gas_price,
                    block_timestamp,
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{transaction::TxHashRef, Signed, TxLegacy};
    use alloy_primitives::{address, bytes, Bloom, Signature};
    use arc_primitives::SystemTx;

    fn system_tx() -> SystemTx {
        SystemTx {
            chain_id: 1337,
            nonce: 7,
            gas_limit: 50_000,
            from: address!("1111111111111111111111111111111111111111"),
            to: TxKind::Call(address!("2222222222222222222222222222222222222222")),
            data: bytes!("aabb"),
        }
    }

    #[test]
    fn ethereum_transaction_rpc_fields_remain_unchanged() {
        let signer = address!("1111111111111111111111111111111111111111");
        let tx = ArcTxEnvelope::from(Signed::new_unhashed(
            TxLegacy {
                chain_id: Some(1337),
                nonce: 7,
                gas_limit: 21_000,
                ..Default::default()
            },
            Signature::test_signature(),
        ));
        let info = TransactionInfo::default();
        let expected =
            EthRpcTransaction::from_transaction(Recovered::new_unchecked(tx.clone(), signer), info);

        let rpc = ArcRpcTransaction::from_consensus_tx(tx, signer, info).unwrap();

        assert_eq!(
            serde_json::to_value(&rpc).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(
            serde_json::from_str::<ArcRpcTransaction>(&serde_json::to_string(&rpc).unwrap())
                .unwrap(),
            rpc
        );
    }

    #[test]
    fn system_transaction_rpc_fields_are_faithful_to_the_unsigned_envelope() {
        let system_tx = system_tx();
        let from = system_tx.from;
        let tx = ArcTxEnvelope::from(system_tx);
        let expected_hash = *tx.tx_hash();
        let rpc = ArcRpcTransaction::from_consensus_tx(
            tx,
            from,
            TransactionInfo {
                base_fee: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        let json = serde_json::to_string(&rpc).unwrap();
        assert_eq!(json.matches("\"from\"").count(), 1);
        let value = serde_json::to_value(&rpc).unwrap();

        assert_eq!(value["type"], "0x77");
        assert_eq!(value["hash"], format!("{expected_hash:#x}"));
        assert_eq!(value["chainId"], "0x539");
        assert_eq!(value["nonce"], "0x7");
        assert_eq!(value["gas"], "0xc350");
        assert_eq!(value["to"], "0x2222222222222222222222222222222222222222");
        assert_eq!(value["value"], "0x0");
        assert_eq!(value["input"], "0xaabb");
        assert_eq!(value["from"], format!("{from:#x}"));
        assert_eq!(value["gasPrice"], "0x0");
        assert_eq!(value["v"], "0x0");
        assert_eq!(value["r"], "0x0");
        assert_eq!(value["s"], "0x0");
        assert_eq!(value["yParity"], "0x0");

        let decoded: ArcRpcTransaction = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, rpc);
    }

    #[test]
    fn oversized_system_transaction_gas_price_saturates() {
        let tx = ArcTxEnvelope::from(system_tx());
        let mut value = serde_json::to_value(
            ArcRpcTransaction::from_consensus_tx(
                tx,
                address!("1111111111111111111111111111111111111111"),
                TransactionInfo::default(),
            )
            .unwrap(),
        )
        .unwrap();
        value["gasPrice"] =
            serde_json::Value::String("0x100000000000000000000000000000000".to_owned());

        let decoded: ArcRpcTransaction = serde_json::from_value(value).unwrap();

        assert_eq!(decoded.inner.effective_gas_price, Some(u128::MAX));
    }

    #[test]
    fn rpc_transaction_converts_back_to_arc_envelope() {
        let tx = ArcTxEnvelope::from(system_tx());
        let rpc = ArcRpcTransaction::from_consensus_tx(
            tx.clone(),
            address!("3333333333333333333333333333333333333333"),
            TransactionInfo::default(),
        )
        .unwrap();

        assert_eq!(ArcTxEnvelope::from(rpc), tx);
    }

    #[test]
    fn system_receipt_rpc_fields_include_the_arc_transaction_type() {
        let receipt = ArcReceipt {
            tx_type: ArcTxType::System,
            success: true,
            cumulative_gas_used: 50_000,
            logs: Vec::new(),
        };

        let rpc = build_rpc_receipt(receipt, 0, TransactionMeta::default());
        let value = serde_json::to_value(rpc).unwrap();

        assert_eq!(value["type"], "0x77");
        assert_eq!(value["status"], "0x1");
        assert_eq!(value["cumulativeGasUsed"], "0xc350");
        assert_eq!(value["logsBloom"], format!("{:#x}", Bloom::ZERO));
    }
}

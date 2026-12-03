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

//! Arc's protocol-injected system transaction.
//!
//! This module owns the shared transaction shape, its six-field RLP encoding, and generic
//! transaction semantics. Reth-specific envelope and storage codecs live in `arc-primitives`.

use alloy_consensus::{InMemorySize, Transaction};
use alloy_eips::{
    eip2718::{Decodable2718, Eip2718Error, Eip2718Result, Encodable2718, IsTyped2718, Typed2718},
    eip2930::AccessList,
    eip7702::SignedAuthorization,
};
use alloy_primitives::{keccak256, Address, Bytes, Sealable, Signature, TxKind, B256, U256};
use alloy_rlp::{BufMut, Decodable, Encodable, Header};

/// EIP-2718 type byte for Arc system transactions.
pub const SYSTEM_TX_TYPE: u8 = 0x77;

/// A protocol-injected, unsigned system transaction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemTx {
    #[serde(with = "alloy_serde::quantity")]
    pub chain_id: u64,
    #[serde(with = "alloy_serde::quantity")]
    pub nonce: u64,
    #[serde(rename = "gas", with = "alloy_serde::quantity")]
    pub gas_limit: u64,
    pub from: Address,
    #[serde(default)]
    pub to: TxKind,
    #[serde(rename = "input")]
    pub data: Bytes,
}

impl SystemTx {
    /// Calculates a heuristic for this transaction's in-memory size.
    #[inline]
    #[allow(clippy::arithmetic_side_effects)] // allocated data bounds the computed size
    pub fn size(&self) -> usize {
        core::mem::size_of::<Self>() + self.data.len()
    }

    /// Returns the synthetic signature used for RPC compatibility.
    pub const fn signature() -> Signature {
        Signature::new(U256::ZERO, U256::ZERO, false)
    }

    /// Returns the RLP length of the six transaction fields, excluding the list header.
    #[allow(clippy::arithmetic_side_effects)] // encoded fields are bounded by allocated data
    fn rlp_encoded_fields_length(&self) -> usize {
        self.chain_id.length()
            + self.nonce.length()
            + self.gas_limit.length()
            + self.from.length()
            + self.to.length()
            + self.data.length()
    }

    /// Encodes the six transaction fields, excluding the list header.
    fn rlp_encode_fields(&self, out: &mut dyn BufMut) {
        self.chain_id.encode(out);
        self.nonce.encode(out);
        self.gas_limit.encode(out);
        self.from.encode(out);
        self.to.encode(out);
        self.data.encode(out);
    }

    fn rlp_header(&self) -> Header {
        Header {
            list: true,
            payload_length: self.rlp_encoded_fields_length(),
        }
    }

    fn rlp_encode(&self, out: &mut dyn BufMut) {
        self.rlp_header().encode(out);
        self.rlp_encode_fields(out);
    }

    fn rlp_encoded_length(&self) -> usize {
        self.rlp_header().length_with_payload()
    }

    /// Returns the length of the EIP-2718 encoded transaction, including the type byte.
    #[allow(clippy::arithmetic_side_effects)] // the allocated RLP payload leaves room for its tag
    fn eip2718_encoded_length(&self) -> usize {
        self.rlp_encoded_length() + 1
    }

    /// Decodes the six transaction fields after the list header.
    fn rlp_decode_fields(data: &mut &[u8]) -> alloy_rlp::Result<Self> {
        Ok(Self {
            chain_id: Decodable::decode(data)?,
            nonce: Decodable::decode(data)?,
            gas_limit: Decodable::decode(data)?,
            from: Decodable::decode(data)?,
            to: Decodable::decode(data)?,
            data: Decodable::decode(data)?,
        })
    }

    fn rlp_decode(data: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let header = Header::decode(data)?;
        if !header.list {
            return Err(alloy_rlp::Error::UnexpectedString);
        }
        if data.len() < header.payload_length {
            return Err(alloy_rlp::Error::InputTooShort);
        }

        let (payload, rest) = data.split_at(header.payload_length);
        let fields = &mut &*payload;
        let transaction = Self::rlp_decode_fields(fields)?;
        if !fields.is_empty() {
            return Err(alloy_rlp::Error::UnexpectedLength);
        }
        *data = rest;
        Ok(transaction)
    }
}

impl Typed2718 for SystemTx {
    fn ty(&self) -> u8 {
        SYSTEM_TX_TYPE
    }
}

impl IsTyped2718 for SystemTx {
    fn is_type(ty: u8) -> bool {
        ty == SYSTEM_TX_TYPE
    }
}

impl Encodable2718 for SystemTx {
    fn type_flag(&self) -> Option<u8> {
        Some(SYSTEM_TX_TYPE)
    }

    fn encode_2718_len(&self) -> usize {
        self.eip2718_encoded_length()
    }

    fn encode_2718(&self, out: &mut dyn BufMut) {
        out.put_u8(SYSTEM_TX_TYPE);
        self.rlp_encode(out);
    }
}

impl Decodable2718 for SystemTx {
    fn typed_decode(ty: u8, data: &mut &[u8]) -> Eip2718Result<Self> {
        if ty != SYSTEM_TX_TYPE {
            return Err(Eip2718Error::UnexpectedType(ty));
        }
        let tx = Self::decode(data)?;
        Ok(tx)
    }

    fn fallback_decode(_data: &mut &[u8]) -> Eip2718Result<Self> {
        Err(Eip2718Error::UnexpectedType(SYSTEM_TX_TYPE))
    }
}

impl Encodable for SystemTx {
    fn encode(&self, out: &mut dyn BufMut) {
        Header {
            list: true,
            payload_length: self.rlp_encoded_fields_length(),
        }
        .encode(out);
        self.rlp_encode_fields(out);
    }

    #[allow(clippy::arithmetic_side_effects)] // encoded fields are bounded by allocated data
    fn length(&self) -> usize {
        let payload_length = self.rlp_encoded_fields_length();
        Header {
            list: true,
            payload_length,
        }
        .length()
            + payload_length
    }
}

impl Decodable for SystemTx {
    fn decode(data: &mut &[u8]) -> alloy_rlp::Result<Self> {
        Self::rlp_decode(data)
    }
}

impl Sealable for SystemTx {
    fn hash_slow(&self) -> B256 {
        keccak256(self.encoded_2718())
    }
}

impl Transaction for SystemTx {
    #[inline]
    fn chain_id(&self) -> Option<u64> {
        Some(self.chain_id)
    }

    #[inline]
    fn nonce(&self) -> u64 {
        self.nonce
    }

    #[inline]
    fn gas_limit(&self) -> u64 {
        self.gas_limit
    }

    #[inline]
    fn gas_price(&self) -> Option<u128> {
        None
    }

    #[inline]
    fn max_fee_per_gas(&self) -> u128 {
        0
    }

    #[inline]
    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        None
    }

    #[inline]
    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        None
    }

    #[inline]
    fn priority_fee_or_price(&self) -> u128 {
        0
    }

    fn effective_gas_price(&self, _base_fee: Option<u64>) -> u128 {
        0
    }

    #[inline]
    fn is_dynamic_fee(&self) -> bool {
        false
    }

    #[inline]
    fn kind(&self) -> TxKind {
        self.to
    }

    #[inline]
    fn is_create(&self) -> bool {
        self.to.is_create()
    }

    #[inline]
    fn value(&self) -> U256 {
        U256::ZERO
    }

    #[inline]
    fn input(&self) -> &Bytes {
        &self.data
    }

    #[inline]
    fn access_list(&self) -> Option<&AccessList> {
        None
    }

    #[inline]
    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        None
    }

    #[inline]
    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        None
    }
}

impl InMemorySize for SystemTx {
    fn size(&self) -> usize {
        SystemTx::size(self)
    }
}

/// Serializes a system transaction with synthetic zero value and signature RPC fields.
pub fn serde_system_tx_rpc<T: serde::Serialize, S: serde::Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::Serialize;

    #[derive(Serialize)]
    struct SerdeHelper<'a, T> {
        #[serde(flatten)]
        transaction: &'a T,
        value: U256,
        #[serde(flatten)]
        signature: Signature,
    }

    SerdeHelper {
        transaction: value,
        value: U256::ZERO,
        signature: SystemTx::signature(),
    }
    .serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{address, bytes};

    fn system_tx() -> SystemTx {
        SystemTx {
            chain_id: 1337,
            nonce: 9,
            gas_limit: 10_000_000,
            from: address!("fffffffffffffffffffffffffffffffffffffffe"),
            to: TxKind::Call(address!("0000000000000000000000000000000000000004")),
            data: Bytes::from_static(b"advance epoch"),
        }
    }

    fn encoded_transaction() -> Vec<u8> {
        bytes!(
            "77f840820539098398968094fffffffffffffffffffffffffffffffffffffffe94"
            "00000000000000000000000000000000000000048d616476616e63652065706f6368"
        )
        .to_vec()
    }

    fn typed_rlp(payload: &[u8]) -> Vec<u8> {
        let mut encoded = vec![SYSTEM_TX_TYPE];
        Header {
            list: true,
            payload_length: payload.len(),
        }
        .encode(&mut encoded);
        encoded.put_slice(payload);
        encoded
    }

    #[test]
    fn system_transaction_encodes_the_canonical_six_field_payload() {
        let transaction = system_tx();

        assert_eq!(transaction.encoded_2718(), encoded_transaction());
    }

    #[test]
    fn system_transaction_decodes_and_hashes_the_exact_typed_bytes() {
        let encoded = encoded_transaction();
        let decoded = SystemTx::decode_2718_exact(&encoded).expect("decode system transaction");

        assert_eq!(decoded, system_tx());
        assert_eq!(decoded.hash_slow(), keccak256(encoded));
    }

    #[test]
    fn system_transaction_rejects_untyped_rlp_fallback() {
        let transaction = system_tx();
        let mut encoded = Vec::new();
        transaction.encode(&mut encoded);

        assert!(matches!(
            SystemTx::decode_2718_exact(&encoded),
            Err(Eip2718Error::UnexpectedType(SYSTEM_TX_TYPE))
        ));
    }

    #[test]
    fn system_transaction_rejects_invalid_envelope_shapes() {
        let wrong_type = vec![0x76, 0xc0];
        let rlp_string = vec![SYSTEM_TX_TYPE, 0x80];
        let empty_list = typed_rlp(&[]);

        assert!(SystemTx::decode_2718_exact(&wrong_type).is_err());
        assert!(SystemTx::decode_2718_exact(&rlp_string).is_err());
        assert!(SystemTx::decode_2718_exact(&empty_list).is_err());
    }

    #[test]
    fn system_transaction_rejects_incomplete_or_trailing_bytes() {
        let mut truncated = encoded_transaction();
        truncated.pop();

        let mut trailing = encoded_transaction();
        trailing.push(0);

        assert!(SystemTx::decode_2718_exact(&truncated).is_err());
        assert!(SystemTx::decode_2718_exact(&trailing).is_err());
    }

    #[test]
    fn system_transaction_rejects_extra_fields() {
        let mut payload = Vec::new();
        system_tx().rlp_encode_fields(&mut payload);
        Bytes::new().encode(&mut payload);

        assert!(SystemTx::decode_2718_exact(&typed_rlp(&payload)).is_err());
    }

    #[test]
    fn system_transaction_rejects_noncanonical_integer_encoding() {
        let transaction = system_tx();
        let mut payload = Vec::new();
        transaction.chain_id.encode(&mut payload);
        payload.push(0x00);
        transaction.gas_limit.encode(&mut payload);
        transaction.from.encode(&mut payload);
        transaction.to.encode(&mut payload);
        transaction.data.encode(&mut payload);

        assert!(SystemTx::decode_2718_exact(&typed_rlp(&payload)).is_err());
    }

    #[test]
    fn system_transaction_rejects_invalid_address_length() {
        let transaction = system_tx();
        let mut payload = Vec::new();
        transaction.chain_id.encode(&mut payload);
        transaction.nonce.encode(&mut payload);
        transaction.gas_limit.encode(&mut payload);
        Bytes::from(vec![0xff; 19]).encode(&mut payload);
        transaction.to.encode(&mut payload);
        transaction.data.encode(&mut payload);

        assert!(SystemTx::decode_2718_exact(&typed_rlp(&payload)).is_err());
    }

    #[test]
    fn system_transaction_has_zero_fee_call_semantics() {
        let transaction = system_tx();

        assert_eq!(transaction.chain_id(), Some(1337));
        assert_eq!(transaction.nonce(), 9);
        assert_eq!(transaction.gas_limit(), 10_000_000);
        assert_eq!(transaction.kind(), transaction.to);
        assert_eq!(transaction.value(), U256::ZERO);
        assert_eq!(transaction.input(), &transaction.data);
        assert_eq!(transaction.gas_price(), None);
        assert_eq!(transaction.max_fee_per_gas(), 0);
        assert_eq!(transaction.max_priority_fee_per_gas(), None);
    }

    #[test]
    fn system_transaction_implements_in_memory_size() {
        let transaction = system_tx();

        assert_eq!(
            alloy_consensus::InMemorySize::size(&transaction),
            core::mem::size_of::<SystemTx>() + transaction.data.len()
        );
    }

    #[test]
    fn system_transaction_uses_ethereum_json_field_names() {
        let transaction = system_tx();
        let value = serde_json::to_value(&transaction).expect("serialize system transaction");

        assert_eq!(value["chainId"], "0x539");
        assert_eq!(value["nonce"], "0x9");
        assert_eq!(value["gas"], "0x989680");
        assert_eq!(value["from"], "0xfffffffffffffffffffffffffffffffffffffffe");
        assert_eq!(value["to"], "0x0000000000000000000000000000000000000004");
        assert_eq!(value["input"], "0x616476616e63652065706f6368");
        assert_eq!(
            serde_json::from_value::<SystemTx>(value).expect("deserialize system transaction"),
            transaction
        );
    }
}

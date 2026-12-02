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

use alloy_consensus::{
    crypto::RecoveryError, error::ValueError, transaction::TxHashRef, Sealable, Sealed, Signed,
    TransactionEnvelope, TxEip1559, TxEip2930, TxEip7702, TxLegacy, TypedTransaction,
};
use alloy_eips::Typed2718;
use alloy_evm::{FromRecoveredTx, FromTxWithEncoded};
use alloy_network::TxSigner;
use alloy_primitives::{Address, Bytes, Signature, TxHash, TxKind, B256};
use alloy_rpc_types_eth::{Transaction, TransactionRequest};
use reth_codecs::alloy::transaction::{CompactEnvelope, Envelope, FromTxCompact, ToTxCompact};
use reth_codecs::txtype::COMPACT_EXTENDED_IDENTIFIER_FLAG;
use reth_codecs::{Compact, Compress, Decompress, DecompressError};
use reth_ethereum_primitives::{PooledTransactionVariant, TransactionSigned};
use reth_primitives_traits::{InMemorySize, SignerRecoverable};
use reth_rpc_traits::{SignTxRequestError, SignableTxRequest, TryIntoSimTx};
use revm::context::TxEnv;

use crate::{SystemTx, SYSTEM_TX_TYPE};

/// Sender reserved for protocol-injected system transactions.
pub const SYSTEM_ADDRESS: Address = revm::handler::SYSTEM_ADDRESS;

/// Signature reserved for protocol-injected system transactions.
pub const SYSTEM_TX_SIGNATURE: Signature = SystemTx::signature();

/// Gas limit used by protocol-injected system transactions.
pub const SYSTEM_TX_GAS_LIMIT: u64 = 10_000_000;

/// Arc's transaction envelope.
#[derive(Debug, Clone, TransactionEnvelope)]
#[envelope(tx_type_name = ArcTxType)]
pub enum ArcTxEnvelope {
    #[envelope(flatten)]
    Ethereum(TransactionSigned),
    /// Arc's protocol-injected system transaction.
    #[envelope(ty = 0x77)]
    #[serde(serialize_with = "arc_consensus_types::serde_system_tx_rpc")]
    System(Sealed<SystemTx>),
}

impl ArcTxEnvelope {
    /// Creates a protocol-injected system transaction.
    pub fn new_system_tx(chain_id: u64, nonce: u64, to: TxKind, input: Bytes) -> Self {
        SystemTx {
            chain_id,
            nonce,
            gas_limit: SYSTEM_TX_GAS_LIMIT,
            from: SYSTEM_ADDRESS,
            to,
            data: input,
        }
        .into()
    }

    /// Returns whether this is a system transaction.
    pub const fn is_system_tx(&self) -> bool {
        matches!(self, Self::System(_))
    }

    /// Returns the wrapped Ethereum transaction, if present.
    pub const fn as_ethereum(&self) -> Option<&TransactionSigned> {
        match self {
            Self::Ethereum(tx) => Some(tx),
            Self::System(_) => None,
        }
    }

    /// Returns the wrapped system transaction, if present.
    pub const fn as_system(&self) -> Option<&Sealed<SystemTx>> {
        match self {
            Self::Ethereum(_) => None,
            Self::System(tx) => Some(tx),
        }
    }
}

impl SignerRecoverable for ArcTxEnvelope {
    fn recover_signer(&self) -> Result<Address, RecoveryError> {
        match self {
            Self::Ethereum(tx) => tx.recover_signer(),
            Self::System(tx) => Ok(tx.from),
        }
    }

    fn recover_signer_unchecked(&self) -> Result<Address, RecoveryError> {
        match self {
            Self::Ethereum(tx) => tx.recover_signer_unchecked(),
            Self::System(tx) => Ok(tx.from),
        }
    }

    fn recover_unchecked_with_buf(&self, buf: &mut Vec<u8>) -> Result<Address, RecoveryError> {
        match self {
            Self::Ethereum(tx) => tx.recover_unchecked_with_buf(buf),
            Self::System(tx) => Ok(tx.from),
        }
    }
}

impl From<TransactionSigned> for ArcTxEnvelope {
    fn from(tx: TransactionSigned) -> Self {
        Self::Ethereum(tx)
    }
}

impl From<SystemTx> for ArcTxEnvelope {
    fn from(tx: SystemTx) -> Self {
        tx.seal_slow().into()
    }
}

impl From<Sealed<SystemTx>> for ArcTxEnvelope {
    fn from(tx: Sealed<SystemTx>) -> Self {
        Self::System(tx)
    }
}

impl From<Transaction> for ArcTxEnvelope {
    fn from(tx: Transaction) -> Self {
        Self::from(TransactionSigned::from(tx))
    }
}

fn system_tx_env(tx: &SystemTx, caller: Address) -> TxEnv {
    TxEnv {
        tx_type: tx.ty(),
        caller,
        gas_limit: tx.gas_limit,
        kind: tx.to,
        data: tx.data.clone(),
        nonce: tx.nonce,
        chain_id: Some(tx.chain_id),
        ..Default::default()
    }
}

impl FromRecoveredTx<ArcTxEnvelope> for TxEnv {
    fn from_recovered_tx(envelope: &ArcTxEnvelope, sender: Address) -> Self {
        match envelope {
            ArcTxEnvelope::Ethereum(tx) => Self::from_recovered_tx(tx, sender),
            ArcTxEnvelope::System(system_tx) => system_tx_env(system_tx, sender),
        }
    }
}

impl FromTxWithEncoded<ArcTxEnvelope> for TxEnv {
    fn from_encoded_tx(envelope: &ArcTxEnvelope, sender: Address, _encoded: Bytes) -> Self {
        Self::from_recovered_tx(envelope, sender)
    }
}

impl TryFrom<ArcTxEnvelope> for PooledTransactionVariant {
    type Error = ValueError<ArcTxEnvelope>;

    fn try_from(envelope: ArcTxEnvelope) -> Result<Self, Self::Error> {
        let ArcTxEnvelope::Ethereum(tx) = envelope.clone() else {
            return Err(ValueError::new(
                envelope,
                "system transactions are protocol-injected and cannot be pooled",
            ));
        };
        tx.try_into().map_err(ValueError::convert)
    }
}

impl From<PooledTransactionVariant> for ArcTxEnvelope {
    fn from(tx: PooledTransactionVariant) -> Self {
        Self::Ethereum(tx.into())
    }
}

impl TryIntoSimTx<ArcTxEnvelope> for TransactionRequest {
    fn try_into_sim_tx(self) -> Result<ArcTxEnvelope, ValueError<Self>> {
        <Self as TryIntoSimTx<TransactionSigned>>::try_into_sim_tx(self).map(Into::into)
    }
}

impl SignableTxRequest<ArcTxEnvelope> for TransactionRequest {
    async fn try_build_and_sign(
        self,
        signer: impl TxSigner<Signature> + Send,
    ) -> Result<ArcTxEnvelope, SignTxRequestError> {
        let tx = <Self as SignableTxRequest<TransactionSigned>>::try_build_and_sign(self, signer)
            .await?;
        Ok(tx.into())
    }
}

macro_rules! impl_from_signed {
    ($($tx:ty),* $(,)?) => {
        $(
            impl From<Signed<$tx>> for ArcTxEnvelope {
                fn from(tx: Signed<$tx>) -> Self {
                    Self::Ethereum(tx.into())
                }
            }
        )*
    };
}

impl_from_signed!(TxLegacy, TxEip2930, TxEip1559, TxEip7702, TypedTransaction);

impl InMemorySize for ArcTxEnvelope {
    #[allow(clippy::arithmetic_side_effects)] // system tx allocation plus its fixed hash cannot overflow
    fn size(&self) -> usize {
        match self {
            Self::Ethereum(tx) => tx.size(),
            Self::System(tx) => tx.inner().size() + core::mem::size_of::<B256>(),
        }
    }
}

impl InMemorySize for ArcTxType {
    fn size(&self) -> usize {
        core::mem::size_of::<Self>()
    }
}

impl TxHashRef for ArcTxEnvelope {
    fn tx_hash(&self) -> &TxHash {
        match self {
            Self::Ethereum(tx) => tx.tx_hash(),
            Self::System(tx) => tx.hash_ref(),
        }
    }
}

/// Reth compact-codec mirror of [`SystemTx`].
///
/// The shared consensus type intentionally does not depend on Reth's database codec. Keep this
/// mirror field-for-field with `SystemTx` and convert only at the storage boundary.
#[derive(Debug, Clone, Compact)]
#[reth_codecs(crate = "reth_codecs")]
struct CompactSystemTx {
    chain_id: u64,
    nonce: u64,
    gas_limit: u64,
    from: Address,
    to: TxKind,
    data: Bytes,
}

impl From<&SystemTx> for CompactSystemTx {
    fn from(tx: &SystemTx) -> Self {
        Self {
            chain_id: tx.chain_id,
            nonce: tx.nonce,
            gas_limit: tx.gas_limit,
            from: tx.from,
            to: tx.to,
            data: tx.data.clone(),
        }
    }
}

impl From<CompactSystemTx> for SystemTx {
    fn from(tx: CompactSystemTx) -> Self {
        Self {
            chain_id: tx.chain_id,
            nonce: tx.nonce,
            gas_limit: tx.gas_limit,
            from: tx.from,
            to: tx.to,
            data: tx.data,
        }
    }
}

impl Compact for ArcTxEnvelope {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        <Self as CompactEnvelope>::to_compact(self, buf)
    }

    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        <Self as CompactEnvelope>::from_compact(buf, len)
    }
}

impl FromTxCompact for ArcTxEnvelope {
    type TxType = ArcTxType;

    fn from_tx_compact(buf: &[u8], tx_type: Self::TxType, signature: Signature) -> (Self, &[u8]) {
        match tx_type {
            ArcTxType::Ethereum(tx_type) => {
                let (tx, buf) = TransactionSigned::from_tx_compact(buf, tx_type, signature);
                (Self::Ethereum(tx), buf)
            }
            ArcTxType::System => {
                let (tx, buf) = CompactSystemTx::from_compact(buf, buf.len());
                (Self::System(Sealed::new(tx.into())), buf)
            }
        }
    }
}

impl ToTxCompact for ArcTxEnvelope {
    fn to_tx_compact(&self, buf: &mut (impl bytes::BufMut + AsMut<[u8]>)) {
        match self {
            Self::Ethereum(tx) => tx.to_tx_compact(buf),
            Self::System(tx) => {
                CompactSystemTx::from(tx.inner()).to_compact(buf);
            }
        }
    }
}

impl Envelope for ArcTxEnvelope {
    fn signature(&self) -> &Signature {
        match self {
            Self::Ethereum(tx) => tx.signature(),
            Self::System(_) => &SYSTEM_TX_SIGNATURE,
        }
    }

    fn tx_type(&self) -> Self::TxType {
        match self {
            Self::Ethereum(tx) => ArcTxType::Ethereum(tx.tx_type()),
            Self::System(_) => ArcTxType::System,
        }
    }
}

impl Compact for ArcTxType {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        match self {
            Self::Ethereum(tx_type) => tx_type.to_compact(buf),
            Self::System => {
                buf.put_u8(SYSTEM_TX_TYPE);
                COMPACT_EXTENDED_IDENTIFIER_FLAG
            }
        }
    }

    fn from_compact(buf: &[u8], identifier: usize) -> (Self, &[u8]) {
        if identifier == COMPACT_EXTENDED_IDENTIFIER_FLAG && buf.first() == Some(&SYSTEM_TX_TYPE) {
            return (Self::System, &buf[1..]);
        }
        let (tx_type, rest) = alloy_consensus::TxType::from_compact(buf, identifier);
        (Self::Ethereum(tx_type), rest)
    }
}

impl Compress for ArcTxEnvelope {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let _ = Compact::to_compact(self, buf);
    }
}

impl Decompress for ArcTxEnvelope {
    fn decompress(value: &[u8]) -> Result<Self, DecompressError> {
        let (tx, _) = Compact::from_compact(value, value.len());
        Ok(tx)
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{
        transaction::Recovered, SignableTransaction, Signed, Transaction as _, TxEip1559,
        TxEip2930, TxEip7702, TxEnvelope, TxLegacy,
    };
    use alloy_eips::eip2718::{Decodable2718, Encodable2718};
    use alloy_primitives::{address, Address, Signature, TxKind, U256};
    use alloy_rlp::Encodable;
    use alloy_rpc_types_eth::TransactionInfo;
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use arc_consensus_types::{SystemTx, SYSTEM_TX_TYPE};
    use reth_codecs::alloy::transaction::ToTxCompact;
    use reth_codecs::txtype::{
        COMPACT_EXTENDED_IDENTIFIER_FLAG, COMPACT_IDENTIFIER_EIP1559, COMPACT_IDENTIFIER_EIP2930,
        COMPACT_IDENTIFIER_LEGACY,
    };
    use reth_codecs::{Compact, Compress, Decompress};

    use super::*;

    fn legacy_tx() -> TxLegacy {
        TxLegacy {
            chain_id: Some(1337),
            nonce: 2,
            gas_limit: 200_000,
            to: TxKind::Call(Address::ZERO),
            ..Default::default()
        }
    }

    fn signed_txs() -> [TransactionSigned; 4] {
        let signature = Signature::test_signature();
        [
            Signed::new_unhashed(legacy_tx(), signature).into(),
            Signed::new_unhashed(
                TxEip2930 {
                    chain_id: 1337,
                    ..Default::default()
                },
                signature,
            )
            .into(),
            Signed::new_unhashed(
                TxEip1559 {
                    chain_id: 1337,
                    ..Default::default()
                },
                signature,
            )
            .into(),
            Signed::new_unhashed(
                TxEip7702 {
                    chain_id: 1337,
                    ..Default::default()
                },
                signature,
            )
            .into(),
        ]
    }

    fn system_tx() -> ArcTxEnvelope {
        SystemTx {
            chain_id: 1337,
            nonce: 7,
            gas_limit: SYSTEM_TX_GAS_LIMIT,
            from: SYSTEM_ADDRESS,
            to: TxKind::Call(Address::repeat_byte(0x22)),
            data: Bytes::from_static(&[1, 2, 3]),
        }
        .into()
    }

    #[test]
    fn system_transaction_recovers_system_address() {
        let transaction = system_tx();
        let mut buf = Vec::new();

        assert!(transaction.is_system_tx());
        assert_eq!(
            SYSTEM_ADDRESS,
            revm::handler::SYSTEM_ADDRESS,
            "the protocol system sender must match REVM's system address"
        );
        assert_eq!(
            SYSTEM_ADDRESS,
            address!("0xfffffffffffffffffffffffffffffffffffffffe")
        );
        assert_eq!(transaction.recover_signer().unwrap(), SYSTEM_ADDRESS);
        assert_eq!(
            transaction.recover_signer_unchecked().unwrap(),
            SYSTEM_ADDRESS
        );
        assert_eq!(
            transaction.recover_unchecked_with_buf(&mut buf).unwrap(),
            SYSTEM_ADDRESS
        );

        let tx_env = TxEnv::from_recovered_tx(&transaction, SYSTEM_ADDRESS);
        assert_eq!(tx_env.tx_type, SYSTEM_TX_TYPE);
        assert_eq!(tx_env.caller, SYSTEM_ADDRESS);
        assert_eq!(tx_env.nonce, 7);
    }

    #[test]
    fn new_system_tx_builds_the_unsigned_typed_shape() {
        let chain_id = 1337;
        let nonce = 9;
        let to = address!("0000000000000000000000000000000000000004");
        let input = Bytes::from_static(b"advance epoch");

        let transaction =
            ArcTxEnvelope::new_system_tx(chain_id, nonce, TxKind::Call(to), input.clone());
        let transaction = transaction
            .as_system()
            .expect("system transactions must use the custom envelope");

        assert_eq!(transaction.chain_id(), Some(chain_id));
        assert_eq!(transaction.nonce(), nonce);
        assert_eq!(transaction.gas_limit(), 10_000_000);
        assert_eq!(transaction.to(), Some(to));
        assert_eq!(transaction.input(), &input);
        assert_eq!(transaction.gas_price(), None);
        assert!(transaction.value().is_zero());
        assert_eq!(transaction.from, SYSTEM_ADDRESS);
    }

    #[test]
    fn legacy_zero_signature_is_not_a_system_transaction() {
        let transaction = ArcTxEnvelope::from(Signed::new_unhashed(
            legacy_tx(),
            Signature::new(U256::ZERO, U256::ZERO, false),
        ));

        assert!(!transaction.is_system_tx());
        assert!(transaction.recover_signer().is_err());
    }

    #[test]
    fn ordinary_signature_recovers_signer() {
        let signer = PrivateKeySigner::random();
        let transaction = legacy_tx();
        let signature = signer
            .sign_hash_sync(&transaction.signature_hash())
            .unwrap();
        let transaction = ArcTxEnvelope::from(Signed::new_unhashed(transaction, signature));
        let mut buf = Vec::new();

        assert_eq!(transaction.recover_signer().unwrap(), signer.address());
        assert_eq!(
            transaction.recover_signer_unchecked().unwrap(),
            signer.address()
        );
        assert_eq!(
            transaction.recover_unchecked_with_buf(&mut buf).unwrap(),
            signer.address()
        );
    }

    #[test]
    fn converts_rpc_transaction() {
        let signed = Signed::new_unhashed(legacy_tx(), Signature::test_signature());
        let rpc_transaction = Transaction::from_transaction(
            Recovered::new_unchecked(TxEnvelope::from(signed), Address::ZERO),
            TransactionInfo::default(),
        );
        let expected = TransactionSigned::from(rpc_transaction.clone());

        let transaction = ArcTxEnvelope::from(rpc_transaction);

        assert_eq!(transaction.as_ethereum(), Some(&expected));
    }

    #[test]
    fn arc_encoding_is_byte_identical_for_non_blob_transaction_types() {
        for signed_tx in signed_txs() {
            let arc_signed_tx = ArcTxEnvelope::from(signed_tx.clone());
            let tx_type = Envelope::tx_type(&signed_tx);

            let encoded = arc_signed_tx.encoded_2718();
            assert_eq!(encoded, signed_tx.encoded_2718(), "{tx_type:?}");

            let mut arc_rlp = Vec::new();
            let mut signed_tx_rlp = Vec::new();
            Encodable::encode(&arc_signed_tx, &mut arc_rlp);
            Encodable::encode(&signed_tx, &mut signed_tx_rlp);
            assert_eq!(arc_rlp, signed_tx_rlp, "{tx_type:?}");

            let decoded = ArcTxEnvelope::decode_2718_exact(&encoded).unwrap();
            assert_eq!(decoded.as_ethereum(), Some(&signed_tx), "{tx_type:?}");
        }
    }

    #[test]
    fn system_transaction_round_trips_network_rlp() {
        let transaction = system_tx();
        let mut encoded = Vec::new();
        transaction.network_encode(&mut encoded);

        let mut input = encoded.as_slice();
        let decoded = ArcTxEnvelope::network_decode(&mut input).unwrap();

        assert!(input.is_empty());
        assert_eq!(decoded, transaction);
    }

    #[test]
    fn arc_signed_tx_metadata_delegates_to_inner_signed_tx() {
        for signed_tx in signed_txs() {
            let arc_signed_tx = ArcTxEnvelope::from(signed_tx.clone());
            let tx_type = Envelope::tx_type(&signed_tx);

            assert_eq!(arc_signed_tx.as_ethereum(), Some(&signed_tx), "{tx_type:?}");
            assert_eq!(arc_signed_tx.tx_hash(), signed_tx.tx_hash(), "{tx_type:?}");
            assert_eq!(arc_signed_tx.size(), signed_tx.size(), "{tx_type:?}");
            assert_eq!(
                Envelope::signature(&arc_signed_tx),
                Envelope::signature(&signed_tx),
                "{tx_type:?}"
            );
            assert_eq!(
                Envelope::tx_type(&arc_signed_tx),
                ArcTxType::Ethereum(Envelope::tx_type(&signed_tx)),
                "{tx_type:?}"
            );
        }
    }

    #[test]
    fn system_transaction_conversion_uses_reserved_tx_type() {
        let tx = system_tx();

        let recovered = TxEnv::from_recovered_tx(&tx, SYSTEM_ADDRESS);
        let encoded = TxEnv::from_encoded_tx(&tx, SYSTEM_ADDRESS, Bytes::new());

        assert_eq!(recovered.tx_type, SYSTEM_TX_TYPE);
        assert_eq!(encoded.tx_type, SYSTEM_TX_TYPE);
    }

    #[test]
    fn system_transaction_round_trips_compact_storage() {
        let transaction = system_tx();
        let mut encoded = Vec::new();
        let len = Compact::to_compact(&transaction, &mut encoded);
        let (decoded, remaining) = <ArcTxEnvelope as Compact>::from_compact(&encoded, len);

        assert!(remaining.is_empty());
        assert_eq!(decoded, transaction);
        assert_eq!(
            alloy_consensus::TransactionEnvelope::tx_type(&decoded),
            ArcTxType::System
        );
    }

    #[test]
    fn compressed_system_transaction_round_trips_compact_storage() {
        let mut transaction = system_tx().as_system().unwrap().inner().clone();
        transaction.data = Bytes::from(vec![0x42; 64]);
        let transaction = ArcTxEnvelope::from(transaction);

        let compressed = transaction.clone().compress();

        assert_eq!(ArcTxEnvelope::decompress(&compressed).unwrap(), transaction);
    }

    #[test]
    fn system_transaction_size_includes_cached_hash() {
        let transaction = system_tx();
        let system = transaction.as_system().unwrap();

        assert_eq!(
            transaction.size(),
            core::mem::size_of::<SystemTx>() + system.data.len() + core::mem::size_of::<B256>()
        );
    }

    #[test]
    fn evm_conversion_matches_inner_signed_tx() {
        let sender = Address::from([0x11; 20]);

        for signed_tx in signed_txs() {
            let arc_signed_tx = ArcTxEnvelope::from(signed_tx.clone());
            let tx_type = Envelope::tx_type(&signed_tx);

            assert_eq!(
                TxEnv::from_recovered_tx(&arc_signed_tx, sender),
                TxEnv::from_recovered_tx(&signed_tx, sender),
                "{tx_type:?}"
            );

            let encoded = Bytes::from(signed_tx.encoded_2718());
            assert_eq!(
                TxEnv::from_encoded_tx(&arc_signed_tx, sender, encoded.clone()),
                TxEnv::from_encoded_tx(&signed_tx, sender, encoded),
                "{tx_type:?}"
            );
        }
    }

    #[test]
    fn pooled_transaction_round_trips_through_arc_signed_tx() {
        for signed_tx in signed_txs() {
            let arc_signed_tx = ArcTxEnvelope::from(signed_tx);
            let tx_type = Envelope::tx_type(&arc_signed_tx);

            let pooled = PooledTransactionVariant::try_from(arc_signed_tx.clone()).unwrap();
            assert_eq!(ArcTxEnvelope::from(pooled), arc_signed_tx, "{tx_type:?}");
        }
    }

    #[test]
    fn system_transactions_cannot_be_converted_to_pooled_transactions() {
        let canonical = system_tx();
        let mut forged = canonical.as_system().unwrap().inner().clone();
        forged.from = Address::repeat_byte(0x44);

        for transaction in [canonical, forged.into()] {
            let error = PooledTransactionVariant::try_from(transaction)
                .expect_err("system transactions must not enter the pool");
            assert!(error.to_string().contains("protocol-injected"));
        }
    }

    #[test]
    fn compression_round_trips_through_arc_signed_tx() {
        for signed_tx in signed_txs() {
            let arc_signed_tx = ArcTxEnvelope::from(signed_tx);
            let compressed = arc_signed_tx.clone().compress();

            assert_eq!(
                compressed,
                arc_signed_tx.as_ethereum().unwrap().clone().compress()
            );
            assert_eq!(
                ArcTxEnvelope::decompress(&compressed).unwrap(),
                arc_signed_tx
            );
        }
    }

    #[test]
    fn arc_tx_type_compact_round_trips() {
        use alloy_consensus::constants::{EIP4844_TX_TYPE_ID, EIP7702_TX_TYPE_ID};
        use alloy_consensus::TxType;

        let cases = [
            (
                ArcTxType::Ethereum(TxType::Legacy),
                COMPACT_IDENTIFIER_LEGACY,
                Vec::new(),
            ),
            (
                ArcTxType::Ethereum(TxType::Eip2930),
                COMPACT_IDENTIFIER_EIP2930,
                Vec::new(),
            ),
            (
                ArcTxType::Ethereum(TxType::Eip1559),
                COMPACT_IDENTIFIER_EIP1559,
                Vec::new(),
            ),
            (
                ArcTxType::Ethereum(TxType::Eip4844),
                COMPACT_EXTENDED_IDENTIFIER_FLAG,
                vec![EIP4844_TX_TYPE_ID],
            ),
            (
                ArcTxType::Ethereum(TxType::Eip7702),
                COMPACT_EXTENDED_IDENTIFIER_FLAG,
                vec![EIP7702_TX_TYPE_ID],
            ),
            (
                ArcTxType::System,
                COMPACT_EXTENDED_IDENTIFIER_FLAG,
                vec![SYSTEM_TX_TYPE],
            ),
        ];

        for (tx_type, expected_identifier, expected_buf) in cases {
            let mut buf = Vec::new();
            let identifier = tx_type.to_compact(&mut buf);
            assert_eq!(identifier, expected_identifier, "{tx_type:?}");
            assert_eq!(buf, expected_buf, "{tx_type:?}");

            let (decoded, remaining) = ArcTxType::from_compact(&buf, identifier);
            assert!(remaining.is_empty(), "{tx_type:?}");
            assert_eq!(decoded, tx_type);
        }
    }

    #[test]
    fn compact_encoding_round_trips_through_arc_signed_tx() {
        for signed_tx in signed_txs() {
            let arc_signed_tx = ArcTxEnvelope::from(signed_tx);
            let mut encoded = Vec::new();
            let len = Compact::to_compact(&arc_signed_tx, &mut encoded);
            let mut inner_encoded = Vec::new();
            let inner_len =
                Compact::to_compact(arc_signed_tx.as_ethereum().unwrap(), &mut inner_encoded);

            assert_eq!(
                encoded, inner_encoded,
                "compact bytes must remain identical to TransactionSigned"
            );
            assert_eq!(
                len, inner_len,
                "compact transaction-type discriminant must remain unchanged"
            );

            let (decoded, remaining) = <ArcTxEnvelope as Compact>::from_compact(&encoded, len);
            assert!(remaining.is_empty());
            assert_eq!(decoded, arc_signed_tx);
        }
    }

    #[test]
    fn from_tx_compact_round_trips_through_arc_signed_tx() {
        for signed_tx in signed_txs() {
            let arc_signed_tx = ArcTxEnvelope::from(signed_tx.clone());
            let tx_type = Envelope::tx_type(&signed_tx);
            let signature = *Envelope::signature(&signed_tx);

            let mut encoded = Vec::new();
            signed_tx.to_tx_compact(&mut encoded);

            let (decoded, remaining) =
                ArcTxEnvelope::from_tx_compact(&encoded, ArcTxType::Ethereum(tx_type), signature);
            assert!(remaining.is_empty(), "{tx_type:?}");
            assert_eq!(decoded, arc_signed_tx, "{tx_type:?}");
        }
    }
}

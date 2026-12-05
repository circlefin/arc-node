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

use alloy_consensus::{transaction::TxHashRef, Transaction, Typed2718};
use alloy_eips::{
    eip2930::AccessList,
    eip4844::{env_settings::KzgSettings, BlobTransactionValidationError},
    eip7594::BlobTransactionSidecarVariant,
    eip7702::SignedAuthorization,
};
use alloy_primitives::{Address, Bytes, TxHash, TxKind, B256, U256};
use arc_primitives::ArcTxEnvelope;
use reth_ethereum_primitives::PooledTransactionVariant;
use reth_primitives_traits::{InMemorySize, Recovered};
use reth_transaction_pool::{
    EthBlobTransactionSidecar, EthPoolTransaction, EthPooledTransaction, PoolTransaction,
};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArcPooledTransaction(EthPooledTransaction<ArcTxEnvelope>);

impl ArcPooledTransaction {
    pub fn new(transaction: Recovered<ArcTxEnvelope>, encoded_length: usize) -> Self {
        Self(EthPooledTransaction::new(transaction, encoded_length))
    }
}

impl PoolTransaction for ArcPooledTransaction {
    type TryFromConsensusError = <ArcTxEnvelope as TryInto<PooledTransactionVariant>>::Error;
    type Consensus = ArcTxEnvelope;
    type Pooled = PooledTransactionVariant;

    fn clone_into_consensus(&self) -> Recovered<Self::Consensus> {
        self.0.transaction.clone()
    }

    fn consensus_ref(&self) -> Recovered<&Self::Consensus> {
        Recovered::new_unchecked(&*self.0.transaction, self.0.transaction.signer())
    }

    fn into_consensus(self) -> Recovered<Self::Consensus> {
        self.0.transaction
    }

    fn from_pooled(tx: Recovered<Self::Pooled>) -> Self {
        let encoded_length = alloy_eips::eip2718::Encodable2718::encode_2718_len(&tx);
        let (tx, signer) = tx.into_parts();
        let tx = Recovered::new_unchecked(ArcTxEnvelope::from(tx), signer);
        Self(EthPooledTransaction::new(tx, encoded_length))
    }

    fn hash(&self) -> &TxHash {
        self.0.transaction.tx_hash()
    }

    fn sender(&self) -> Address {
        self.0.transaction.signer()
    }

    fn sender_ref(&self) -> &Address {
        self.0.transaction.signer_ref()
    }

    fn cost(&self) -> &U256 {
        &self.0.cost
    }

    fn encoded_length(&self) -> usize {
        self.0.encoded_length
    }
}

impl Typed2718 for ArcPooledTransaction {
    fn ty(&self) -> u8 {
        self.0.ty()
    }
}

impl InMemorySize for ArcPooledTransaction {
    fn size(&self) -> usize {
        self.0.size()
    }
}

impl Transaction for ArcPooledTransaction {
    fn chain_id(&self) -> Option<alloy_primitives::ChainId> {
        self.0.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.0.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.0.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        self.0.gas_price()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.0.max_fee_per_gas()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.0.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.0.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.0.priority_fee_or_price()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.0.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.0.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.0.kind()
    }

    fn is_create(&self) -> bool {
        self.0.is_create()
    }

    fn value(&self) -> U256 {
        self.0.value()
    }

    fn input(&self) -> &Bytes {
        self.0.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.0.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.0.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.0.authorization_list()
    }
}

impl EthPoolTransaction for ArcPooledTransaction {
    fn take_blob(&mut self) -> EthBlobTransactionSidecar {
        if self.is_eip4844() {
            std::mem::replace(&mut self.0.blob_sidecar, EthBlobTransactionSidecar::Missing)
        } else {
            EthBlobTransactionSidecar::None
        }
    }

    fn try_into_pooled_eip4844(
        self,
        _sidecar: Arc<BlobTransactionSidecarVariant>,
    ) -> Option<Recovered<Self::Pooled>> {
        None
    }

    fn try_from_eip4844(
        _tx: Recovered<Self::Consensus>,
        _sidecar: BlobTransactionSidecarVariant,
    ) -> Option<Self> {
        None
    }

    fn validate_blob(
        &self,
        _blob: &BlobTransactionSidecarVariant,
        _settings: &KzgSettings,
    ) -> Result<(), BlobTransactionValidationError> {
        Err(BlobTransactionValidationError::NotBlobTransaction(
            self.ty(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Signed, TxLegacy};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_eips::eip4844::env_settings::EnvKzgSettings;
    use alloy_primitives::Signature;

    fn recovered_legacy() -> Recovered<ArcTxEnvelope> {
        let tx = TxLegacy {
            chain_id: Some(1337),
            nonce: 7,
            gas_price: 11,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0x22)),
            value: U256::from(9),
            input: Bytes::from_static(&[1, 2, 3]),
        };
        let envelope = ArcTxEnvelope::from(Signed::new_unhashed(tx, Signature::test_signature()));
        Recovered::new_unchecked(envelope, Address::repeat_byte(0x11))
    }

    #[test]
    fn delegates_transaction_metadata() {
        let transaction = ArcPooledTransaction::new(recovered_legacy(), 123);

        assert_eq!(transaction.chain_id(), Some(1337));
        assert_eq!(transaction.nonce(), 7);
        assert_eq!(transaction.gas_limit(), 21_000);
        assert_eq!(transaction.gas_price(), Some(11));
        assert_eq!(transaction.max_fee_per_gas(), 11);
        assert_eq!(transaction.max_priority_fee_per_gas(), None);
        assert_eq!(transaction.max_fee_per_blob_gas(), None);
        assert_eq!(transaction.priority_fee_or_price(), 11);
        assert_eq!(transaction.effective_gas_price(Some(7)), 11);
        assert!(!transaction.is_dynamic_fee());
        assert_eq!(transaction.kind(), TxKind::Call(Address::repeat_byte(0x22)));
        assert!(!transaction.is_create());
        assert_eq!(transaction.value(), U256::from(9));
        assert_eq!(transaction.input().as_ref(), &[1, 2, 3]);
        assert_eq!(transaction.access_list(), None);
        assert_eq!(transaction.blob_versioned_hashes(), None);
        assert_eq!(transaction.authorization_list(), None);
        assert_eq!(transaction.sender(), Address::repeat_byte(0x11));
        assert_eq!(transaction.sender_ref(), &Address::repeat_byte(0x11));
        assert_eq!(transaction.cost(), &U256::from(231_009));
        assert_eq!(transaction.encoded_length(), 123);
        assert_eq!(transaction.ty(), 0);
        assert!(transaction.size() > 0);
    }

    #[test]
    fn consensus_conversion_preserves_transaction_and_signer() {
        let recovered = recovered_legacy();
        let expected = recovered.clone();
        let transaction = ArcPooledTransaction::new(recovered, 123);

        assert_eq!(transaction.consensus_ref().signer(), expected.signer());
        assert_eq!(transaction.clone_into_consensus(), expected);
        assert_eq!(transaction.into_consensus(), expected);
    }

    #[test]
    fn pooled_conversion_preserves_transaction_and_encoded_length() {
        let recovered = recovered_legacy();
        let signer = recovered.signer();
        let pooled = PooledTransactionVariant::try_from(recovered.into_inner()).unwrap();
        let expected_length = pooled.encode_2718_len();

        let transaction =
            ArcPooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer));

        assert_eq!(transaction.sender(), signer);
        assert_eq!(transaction.encoded_length(), expected_length);
        assert_eq!(transaction.nonce(), 7);
    }

    #[test]
    fn blob_operations_remain_disabled() {
        let mut transaction = ArcPooledTransaction::new(recovered_legacy(), 123);
        let sidecar = BlobTransactionSidecarVariant::default();

        assert_eq!(transaction.take_blob(), EthBlobTransactionSidecar::None);
        assert!(transaction
            .clone()
            .try_into_pooled_eip4844(Arc::new(sidecar.clone()))
            .is_none());
        assert!(
            ArcPooledTransaction::try_from_eip4844(recovered_legacy(), sidecar.clone()).is_none()
        );
        assert!(matches!(
            transaction.validate_blob(&sidecar, EnvKzgSettings::default().get()),
            Err(BlobTransactionValidationError::NotBlobTransaction(0))
        ));
    }
}

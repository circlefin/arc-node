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

//! Reusable primitives for deriving test accounts and producing signed
//! transactions.
//!
//! The spammer owns the transaction-generation policy (account rotation,
//! nonces, and rate limiting). This module deliberately exposes only the
//! deterministic building, signing, and encoding pieces needed by other Arc
//! tools, such as Quake's transaction-propagation probe.

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::Encodable2718;
use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_signer::Signer;
use alloy_signer_local::{coins_bip39::English, LocalSigner, MnemonicBuilder};
use color_eyre::eyre::{Context, Result};
use k256::ecdsa::SigningKey;

/// Parameters for a native EIP-1559 value transfer.
#[derive(Clone, Debug)]
pub struct Eip1559Transfer {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee_per_gas: u128,
    pub max_fee_per_gas: u128,
    pub gas_limit: u64,
    pub to: Address,
    pub value: U256,
    pub input: Bytes,
}

impl Eip1559Transfer {
    /// Build the unsigned EIP-1559 transaction represented by these parameters.
    pub fn into_transaction(self) -> TxEip1559 {
        TxEip1559 {
            chain_id: self.chain_id,
            nonce: self.nonce,
            max_priority_fee_per_gas: self.max_priority_fee_per_gas,
            max_fee_per_gas: self.max_fee_per_gas,
            gas_limit: self.gas_limit,
            to: TxKind::Call(self.to),
            value: self.value,
            input: self.input,
            access_list: Default::default(),
        }
    }

    /// Sign this transfer and return it as an EIP-2718 transaction envelope.
    pub async fn sign(&self, signer: &LocalSigner<SigningKey>) -> Result<TxEnvelope> {
        let tx = self.clone().into_transaction();
        let signature = signer
            .sign_hash(&tx.signature_hash())
            .await
            .wrap_err("failed to sign EIP-1559 transfer")?;
        Ok(TxEnvelope::Eip1559(tx.into_signed(signature)))
    }
}

/// Derive an Ethereum signer on the localdev extra-account path
/// `m/44'/60'/1'/0/{account_index}`.
pub fn derive_signer(mnemonic: &str, account_index: usize) -> Result<LocalSigner<SigningKey>> {
    derive_signer_at_path(mnemonic, &format!("m/44'/60'/1'/0/{account_index}"))
}

/// Derive an Ethereum signer at an explicit BIP-32 path.
pub fn derive_signer_at_path(
    mnemonic: &str,
    derivation_path: &str,
) -> Result<LocalSigner<SigningKey>> {
    let builder = MnemonicBuilder::<English>::default()
        .phrase(mnemonic)
        .derivation_path(derivation_path)
        .wrap_err_with(|| format!("invalid derivation path {derivation_path}"))?;
    builder
        .build()
        .wrap_err("failed to derive signer from mnemonic")
}

/// Encode a signed transaction for `eth_sendRawTransaction`.
pub fn encode_eip2718(transaction: &TxEnvelope) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(transaction.encode_2718_len());
    transaction.encode_2718(&mut encoded);
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::transaction::SignerRecoverable;

    const TEST_MNEMONIC: &str = "test test test test test test test test test test test junk";

    #[tokio::test]
    async fn signs_and_encodes_native_transfer() {
        let signer = derive_signer(TEST_MNEMONIC, 0).unwrap();
        let transfer = Eip1559Transfer {
            chain_id: 1337,
            nonce: 7,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 2_000_000_000,
            gas_limit: 30_000,
            to: signer.address(),
            value: U256::from(1),
            input: Bytes::default(),
        };

        let transaction = transfer.sign(&signer).await.unwrap();
        assert_eq!(transaction.recover_signer().unwrap(), signer.address());

        let encoded = encode_eip2718(&transaction);
        assert_eq!(encoded.first(), Some(&0x02));
        assert_eq!(encoded.len(), transaction.encode_2718_len());
    }
}

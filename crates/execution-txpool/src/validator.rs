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

//! Arc transaction validator implementation with blocklist and addresses denylist support

use crate::error::ArcTransactionValidatorError;
use alloy_primitives::{Address, TxHash, TxKind, U256};
use arc_execution_config::addresses_denylist::AddressesDenylistConfig;
use arc_execution_validation::{is_denylisted, DenylistError};
use arc_precompiles::{
    native_coin_control::{compute_is_blocklisted_storage_slot, UNBLOCKLISTED_STATUS},
    NATIVE_COIN_CONTROL_ADDRESS,
};
use arc_primitives::SYSTEM_TX_TYPE;
use arc_shared::metrics::blocklist::record_blocklist_rejection;
use arc_shared::metrics::denylist::record_denylist_rejection;
use parking_lot::RwLock;
use reth_chainspec::{ChainSpecProvider, EthereumHardforks};
use reth_ethereum::pool::EthTransactionValidator;
use reth_evm::ConfigureEvm;
use reth_primitives_traits::{BlockTy, SealedBlock};
use reth_provider::StateProviderFactory;
use reth_storage_api::errors::provider::ProviderResult;
use reth_storage_api::BlockNumReader;
use reth_storage_api::StateProvider;
use reth_storage_api::StateProviderBox;
use reth_transaction_pool::{
    error::InvalidPoolTransactionError, EthPoolTransaction, TransactionOrigin,
    TransactionValidationOutcome, TransactionValidator,
};
use schnellru::{ByLength, LruMap};
use std::{marker::PhantomData, sync::Arc};
use tracing::{info, warn};

/// Default capacity for the invalid transaction list when no override is provided.
pub const ARC_INVALID_TX_LIST_DEFAULT_CAP: u32 = 100_000; // 32 bytes * 100_000 = ~3.2 MB (+ LRU overhead)

/// Maximum EIP-7702 authorizations accepted in a single transaction, checked directly rather
/// than inferred from tx size or gas limits — recovery cost is paid before the sender's balance
/// or fee is checked, so this needs to bound the count itself, accurately.
pub const MAX_AUTHORIZATIONS_PER_TX: usize = 100;

/// Configuration for the invalid transaction list.
#[derive(Debug, Clone)]
pub struct InvalidTxListConfig {
    /// Whether the invalid tx list is enabled.
    pub enabled: bool,
    /// Maximum capacity of the invalid tx list LRU cache.
    pub capacity: u32,
}

impl Default for InvalidTxListConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capacity: ARC_INVALID_TX_LIST_DEFAULT_CAP,
        }
    }
}

impl InvalidTxListConfig {
    /// Creates a new InvalidTxListConfig.
    pub fn new(enabled: bool, capacity: u32) -> Self {
        Self { enabled, capacity }
    }
}

static METRICS_LABELS: &[(&str, &str)] = &[("component", "arc_reth_node")];

pub type InvalidTxList = InvalidTxListInner<DefaultInvalidTxListMetrics>;

pub trait InvalidTxListMetricsSink {
    fn hit();
    fn size(len: usize);
    fn inserts(n: usize);
    fn insert_batches();
}

#[derive(Debug, Clone)]
pub struct DefaultInvalidTxListMetrics;

impl InvalidTxListMetricsSink for DefaultInvalidTxListMetrics {
    fn hit() {
        metrics::counter!("arc_invalid_tx_list_hits_total", METRICS_LABELS).increment(1);
    }
    fn size(len: usize) {
        metrics::gauge!("arc_invalid_tx_list_size", METRICS_LABELS).set(len as f64);
    }
    fn inserts(n: usize) {
        metrics::counter!("arc_invalid_tx_list_inserts_total", METRICS_LABELS).increment(n as u64);
    }
    fn insert_batches() {
        metrics::counter!("arc_invalid_tx_list_batch_inserts_total", METRICS_LABELS).increment(1);
    }
}

#[derive(Debug, Clone)]
pub struct InvalidTxListInner<Sink: InvalidTxListMetricsSink>(
    Arc<RwLock<LruMap<TxHash, ()>>>,
    PhantomData<Sink>,
);

impl<Sink> InvalidTxListInner<Sink>
where
    Sink: InvalidTxListMetricsSink,
{
    pub fn new(cap: u32) -> Self {
        let lru = Arc::new(RwLock::new(LruMap::new(ByLength::new(cap))));
        info!(capacity = cap, "Created InvalidTxList");
        Sink::size(0);
        Self(lru, PhantomData)
    }

    pub fn contains(&self, hash: &TxHash) -> bool {
        let hit = { self.0.read().peek(hash).is_some() };
        if hit {
            Sink::hit();
        }
        hit
    }

    pub fn insert_many(&self, hashes: impl IntoIterator<Item = TxHash>) {
        let mut hashes_count = 0usize;
        let mut success = true;
        let len = {
            let mut map = self.0.write();
            for hash in hashes {
                if !map.insert(hash, ()) {
                    success = false;
                }
                // Bounded by the iterator length
                #[allow(clippy::arithmetic_side_effects)]
                {
                    hashes_count += 1;
                }
            }
            map.len()
        };
        if !success {
            info!("The invalid tx list has capacity 0, no TX was inserted")
        }
        Sink::size(len);
        Sink::inserts(hashes_count);
        Sink::insert_batches();
    }

    pub fn len(&self) -> usize {
        self.0.read().len()
    }
}

/// Custom mempool transaction validator that includes blocklist and addresses denylist checks
#[derive(Debug, Clone)]
pub struct ArcTransactionValidator<Client, Tx, Evm> {
    /// The underlying Ethereum validator that handles standard validation logic
    inner: Arc<EthTransactionValidator<Client, Tx, Evm>>,
    invalid_tx_list: Option<InvalidTxList>,
    addresses_denylist_config: AddressesDenylistConfig,
}

impl<Client, Tx, Evm> ArcTransactionValidator<Client, Tx, Evm> {
    /// Create a new [ArcTransactionValidator] wrapping the Ethereum validator
    pub fn new(
        inner: EthTransactionValidator<Client, Tx, Evm>,
        invalid_tx_list: Option<InvalidTxList>,
        addresses_denylist_config: AddressesDenylistConfig,
    ) -> Self {
        Self {
            inner: Arc::new(inner),
            invalid_tx_list,
            addresses_denylist_config,
        }
    }
}

impl<Client, Tx, Evm> ArcTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: EthereumHardforks> + StateProviderFactory + BlockNumReader,
    Tx: EthPoolTransaction,
    Evm: ConfigureEvm,
{
    /// Validates a single transaction against the latest state.
    pub async fn validate_one(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
    ) -> TransactionValidationOutcome<Tx> {
        let mut state: Option<StateProviderBox> = None;
        self.validate_one_with_state(origin, transaction, &mut state)
            .await
    }

    /// Validates a single transaction, reusing the provider in `state` when it is populated and
    /// otherwise opening one on the latest state and storing it there.
    ///
    /// The slot holds a [`StateProviderBox`] rather than the `dyn AccountInfoReader` upstream
    /// erases to, because the blocklist and denylist checks read storage slots.
    pub async fn validate_one_with_state(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        state: &mut Option<StateProviderBox>,
    ) -> TransactionValidationOutcome<Tx> {
        self.validate_one_with_provider(origin, transaction, state, || self.inner.client().latest())
    }

    /// Validates a batch of transactions against a single head, so the balances and nonces
    /// recorded for the batch are mutually consistent.
    fn validate_batch(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Tx)>,
    ) -> Vec<TransactionValidationOutcome<Tx>> {
        let mut state: Option<StateProviderBox> = None;
        self.validate_batch_with_provider(transactions, &mut state, || self.inner.client().latest())
    }

    /// Validates all given transactions against the provider in `state`, opening one via
    /// `state_provider` only if the slot is empty.
    fn validate_batch_with_provider<P, F>(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Tx)>,
        state: &mut Option<P>,
        state_provider: F,
    ) -> Vec<TransactionValidationOutcome<Tx>>
    where
        P: StateProvider,
        F: Fn() -> ProviderResult<P>,
    {
        transactions
            .into_iter()
            .map(|(origin, transaction)| {
                self.validate_one_with_provider(origin, transaction, state, &state_provider)
            })
            .collect()
    }

    /// Validates a single transaction using the provider cached in `state`, falling back to
    /// `state_provider` to open one when the slot is empty.
    fn validate_one_with_provider<P, F>(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        maybe_state: &mut Option<P>,
        state_provider: F,
    ) -> TransactionValidationOutcome<Tx>
    where
        P: StateProvider,
        F: FnOnce() -> ProviderResult<P>,
    {
        // ✅ invalid tx list pre-check: refuse tx by hash immediately
        if let Some(invalid_tx_list) = &self.invalid_tx_list {
            if invalid_tx_list.contains(transaction.hash()) {
                warn!(
                    origin = ?origin,
                    hash = %transaction.hash(),
                    sender = %transaction.sender(),
                    reason = "invalid_tx",
                    "transaction rejected"
                );
                return TransactionValidationOutcome::Invalid(
                    transaction,
                    InvalidPoolTransactionError::other(
                        ArcTransactionValidatorError::InvalidTxError,
                    ),
                );
            }
        }

        if transaction.ty() == SYSTEM_TX_TYPE {
            return TransactionValidationOutcome::Invalid(
                transaction,
                InvalidPoolTransactionError::other(
                    ArcTransactionValidatorError::SystemTransactionError,
                ),
            );
        }

        if let Err(err) = self.inner.validate_stateless(origin, &transaction) {
            return TransactionValidationOutcome::Invalid(transaction, err);
        }

        // Checked before blocklist/denylist below: a transaction over the limit is rejected
        // here even if it would also have failed one of those checks.
        let auth_count = transaction
            .authorization_list()
            .map_or(0, |list| list.len());
        if auth_count > MAX_AUTHORIZATIONS_PER_TX {
            warn!(
                origin = ?origin,
                hash = %transaction.hash(),
                sender = %transaction.sender(),
                count = auth_count,
                limit = MAX_AUTHORIZATIONS_PER_TX,
                reason = "too_many_authorizations",
                "transaction rejected"
            );
            return TransactionValidationOutcome::Invalid(
                transaction,
                InvalidPoolTransactionError::other(
                    ArcTransactionValidatorError::TooManyAuthorizations {
                        count: auth_count,
                        limit: MAX_AUTHORIZATIONS_PER_TX,
                    },
                ),
            );
        }

        // A failed open leaves the slot empty so the next transaction retries, rather than one
        // transient error failing the batch; every transaction that is validated shares one head.
        if maybe_state.is_none() {
            match state_provider() {
                Ok(new_state) => *maybe_state = Some(new_state),
                Err(err) => {
                    return TransactionValidationOutcome::Error(*transaction.hash(), Box::new(err))
                }
            }
        }
        let state = maybe_state.as_ref().expect("provider is set");

        match self.check_for_blocklisted_addresses(&transaction, state) {
            Ok(Some(address)) => {
                record_blocklist_rejection();
                info!(
                    "Rejecting {:?} transaction {} - blocklisted address: {}",
                    origin,
                    transaction.hash(),
                    address
                );
                return TransactionValidationOutcome::Invalid(
                    transaction,
                    InvalidPoolTransactionError::other(
                        ArcTransactionValidatorError::BlocklistedError,
                    ),
                );
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    %err,
                    "blocklist storage read failed — rejecting transaction"
                );
                return TransactionValidationOutcome::Error(*transaction.hash(), Box::new(err));
            }
        }

        // check if transaction's to/from addresses are denylisted
        match self.check_for_denylisted_addresses(&transaction, state) {
            Ok(Some(address)) => {
                record_denylist_rejection();
                warn!(
                    origin = ?origin,
                    address = %address,
                    reason = "denylisted",
                    location = "mempool",
                    "transaction not selected due to denylisted address"
                );
                return TransactionValidationOutcome::Invalid(
                    transaction,
                    InvalidPoolTransactionError::other(
                        ArcTransactionValidatorError::DenylistedAddressError(address),
                    ),
                );
            }
            Ok(None) => {}
            Err(err) => {
                return TransactionValidationOutcome::Error(*transaction.hash(), Box::new(err));
            }
        };

        self.inner.validate_stateful(origin, transaction, state)
    }

    /// If the transaction has a denylisted address, returns Ok(Some(address)); otherwise Ok(None).
    /// If an error occurs, returns Err(boxed TransactionValidationOutcome).
    ///
    /// Checks only authorities whose authorization applies on this chain (chain ID 0 or local),
    /// matching the authorities the inner pool validator tracks.
    fn check_for_denylisted_addresses(
        &self,
        transaction: &Tx,
        state_provider: &dyn StateProvider,
    ) -> ProviderResult<Option<Address>> {
        let chain_id = U256::from(self.inner.chain_id());
        let auth_authorities: Vec<Address> = transaction
            .authorization_list()
            .into_iter()
            .flatten()
            .filter(|auth| auth.chain_id().is_zero() || auth.chain_id() == &chain_id)
            .filter_map(|auth| auth.recover_authority().ok())
            .collect();

        let addresses = std::iter::once(transaction.sender())
            .chain(transaction.to())
            .chain(auth_authorities);

        for address in addresses {
            match is_denylisted(state_provider, &self.addresses_denylist_config, address) {
                Ok(true) => return Ok(Some(address)),
                Ok(false) => {}
                Err(DenylistError::StorageReadFailed(e)) => return Err(e),
            }
        }

        Ok(None)
    }

    /// Returns Ok(Some(address)) if any checked address is blocklisted, Ok(None) if all clear.
    /// Checks the sender unconditionally and the value recipient only for value-bearing
    /// transactions: the `to` address of a call, or the address a contract creation deploys to.
    fn check_for_blocklisted_addresses(
        &self,
        transaction: &Tx,
        state_provider: &dyn StateProvider,
    ) -> ProviderResult<Option<Address>> {
        let has_value = !transaction.value().is_zero();

        let recipient = has_value.then(|| match transaction.kind() {
            TxKind::Call(to) => to,
            TxKind::Create => transaction.sender().create(transaction.nonce()),
        });

        let addresses = std::iter::once(transaction.sender()).chain(recipient);

        for address in addresses {
            if self.is_address_blocklisted(address, state_provider)? {
                return Ok(Some(address));
            }
        }

        Ok(None)
    }

    fn is_address_blocklisted(
        &self,
        address: Address,
        state: &dyn StateProvider,
    ) -> ProviderResult<bool> {
        is_address_blocklisted(address, |addr, slot| state.storage(addr, slot))
    }
}

/// Core blocklist check: reads the blocklist storage slot and fails closed on errors.
/// Extracted as a free function taking a storage reader closure for testability.
fn is_address_blocklisted(
    address: Address,
    read_storage: impl Fn(
        Address,
        alloy_primitives::StorageKey,
    ) -> ProviderResult<Option<alloy_primitives::StorageValue>>,
) -> ProviderResult<bool> {
    let storage_slot = compute_is_blocklisted_storage_slot(address);
    let value = read_storage(NATIVE_COIN_CONTROL_ADDRESS, storage_slot)?;
    Ok(value.is_some_and(|v| v != UNBLOCKLISTED_STATUS))
}

impl<Client, Tx, Evm> TransactionValidator for ArcTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: EthereumHardforks> + StateProviderFactory + BlockNumReader,
    Tx: EthPoolTransaction,
    Evm: ConfigureEvm,
{
    type Transaction = Tx;
    type Block = BlockTy<Evm::Primitives>;

    async fn validate_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        self.validate_one(origin, transaction).await
    }

    async fn validate_transactions(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Self::Transaction), IntoIter: Send>
            + Send,
    ) -> Vec<TransactionValidationOutcome<Self::Transaction>> {
        self.validate_batch(transactions)
    }

    fn on_new_head_block(&self, new_tip_block: &SealedBlock<Self::Block>) {
        self.inner.on_new_head_block(new_tip_block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Transaction;
    use alloy_primitives::{address, Address, Bytes, TxKind, B256, U256};
    use arc_execution_config::addresses_denylist::compute_denylist_storage_slot;
    use arc_execution_config::addresses_denylist::{
        AddressesDenylistConfig, DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
    };
    use arc_precompiles::native_coin_control::BLOCKLISTED_STATUS;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_primitives_traits::Recovered;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_storage_api::errors::provider::ProviderError;
    use reth_transaction_pool::blobstore::InMemoryBlobStore;
    use reth_transaction_pool::{
        test_utils::MockTransaction, validate::EthTransactionValidatorBuilder, PoolTransaction,
    };
    use serial_test::serial;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    /// A denylist config whose contract has no denylisted entries in the mock provider, so every
    /// lookup returns "not denylisted". Used by tests that are not about the denylist itself.
    fn denylist_config_empty() -> AddressesDenylistConfig {
        AddressesDenylistConfig::new(
            Address::from([0x36u8; 20]),
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        )
    }

    /// Tip block for `MockEthProvider`; the pool reads its block gas limit from the tip header.
    fn tip_block() -> reth_ethereum_primitives::Block {
        let mut block = reth_ethereum_primitives::Block::default();
        block.header.gas_limit = 30_000_000;
        block
    }

    /// Helper function
    fn create_arc_validator_for_test(
        provider: MockEthProvider,
    ) -> ArcTransactionValidator<MockEthProvider, MockTransaction, EthEvmConfig> {
        // MockEthProvider needs at least one header for best_block_number() to succeed
        provider.add_block(B256::ZERO, tip_block());
        let blob_store = InMemoryBlobStore::default();
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .no_eip4844()
            .build(blob_store);
        ArcTransactionValidator::new(
            eth_validator,
            Some(InvalidTxList::new(ARC_INVALID_TX_LIST_DEFAULT_CAP)),
            denylist_config_empty(),
        )
    }

    #[derive(Debug)]
    enum ExpectedOutcome {
        Valid,
        Invalid,
    }

    struct BlocklistTestCase {
        name: &'static str,
        tx: MockTransaction,
        sender_blocklisted: bool,
        to_blocklisted: bool,
        expected_outcome: ExpectedOutcome,
    }

    #[tokio::test]
    async fn eoa_self_call_with_calldata_is_valid() {
        let sender = Address::from([0x11u8; 20]);

        let mut tx = MockTransaction::legacy()
            .with_sender(sender)
            .with_gas_limit(30_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::ZERO)
            .with_input("Hello".as_bytes().to_vec().into());

        match &mut tx {
            MockTransaction::Legacy { to, .. } => {
                *to = sender.into();
            }
            _ => unreachable!("expected legacy transaction"),
        }

        let provider = MockEthProvider::default();
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));

        let arc_validator = create_arc_validator_for_test(provider);

        let outcome = arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await;

        assert!(
            matches!(outcome, TransactionValidationOutcome::Valid { .. }),
            "EOA self-call with non-empty calldata should be valid"
        );
    }

    #[tokio::test]
    async fn test_validate_one_with_state() {
        let test_cases = [
            BlocklistTestCase {
                name: "valid_sender_and_recipient",
                tx: MockTransaction::legacy()
                    .with_gas_limit(21_000)
                    .with_gas_price(1_000_000_000)
                    .with_value(U256::from(1000)),
                sender_blocklisted: false,
                to_blocklisted: false,
                expected_outcome: ExpectedOutcome::Valid,
            },
            BlocklistTestCase {
                name: "blocklisted_sender",
                tx: MockTransaction::legacy()
                    .with_gas_limit(21_000)
                    .with_gas_price(1_000_000_000)
                    .with_value(U256::from(1000)),
                sender_blocklisted: true,
                to_blocklisted: false,
                expected_outcome: ExpectedOutcome::Invalid,
            },
            BlocklistTestCase {
                name: "blocklisted_to_with_value",
                tx: MockTransaction::legacy()
                    .with_gas_limit(21_000)
                    .with_gas_price(1_000_000_000)
                    .with_value(U256::from(1000)),
                sender_blocklisted: false,
                to_blocklisted: true,
                expected_outcome: ExpectedOutcome::Invalid,
            },
            BlocklistTestCase {
                name: "blocklisted_to_with_zero_value",
                tx: MockTransaction::legacy()
                    .with_gas_limit(21_000)
                    .with_gas_price(1_000_000_000)
                    .with_value(U256::ZERO),
                sender_blocklisted: false,
                to_blocklisted: true,
                expected_outcome: ExpectedOutcome::Valid,
            },
        ];

        for test_case in test_cases {
            let transaction = test_case.tx;

            let provider = MockEthProvider::default();
            provider.add_block(B256::ZERO, tip_block());
            provider.add_account(transaction.sender(), ExtendedAccount::new(0, U256::MAX));
            if let Some(to_address) = transaction.to() {
                provider.add_account(to_address, ExtendedAccount::new(0, U256::MAX));
            }

            // Set up blocklist storage for the precompile using ExtendedAccount
            if test_case.sender_blocklisted || test_case.to_blocklisted {
                let mut storage = std::collections::HashMap::new();

                if test_case.sender_blocklisted {
                    let sender_slot = compute_is_blocklisted_storage_slot(transaction.sender());
                    storage.insert(sender_slot, U256::from(1));
                }
                if test_case.to_blocklisted {
                    if let Some(to_address) = transaction.to() {
                        let recipient_slot = compute_is_blocklisted_storage_slot(to_address);
                        storage.insert(recipient_slot, U256::from(1));
                    }
                }

                let precompile_account =
                    ExtendedAccount::new(0, U256::ZERO).extend_storage(storage);
                provider.add_account(NATIVE_COIN_CONTROL_ADDRESS, precompile_account);
            }

            let arc_validator = create_arc_validator_for_test(provider);
            let outcome = arc_validator
                .validate_one_with_state(TransactionOrigin::External, transaction, &mut None)
                .await;

            let matches_expectation = matches!(
                (&outcome, &test_case.expected_outcome),
                (
                    TransactionValidationOutcome::Valid { .. },
                    ExpectedOutcome::Valid
                ) | (
                    TransactionValidationOutcome::Invalid(_, _),
                    ExpectedOutcome::Invalid
                )
            );
            assert!(matches_expectation, "Test '{}' failed", test_case.name);
        }
    }

    /// Returns the blocklist rejection count in `snapshotter`; zero when never incremented.
    fn blocklist_rejections(snapshotter: &metrics_util::debugging::Snapshotter) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(key, _, _, value)| match value {
                metrics_util::debugging::DebugValue::Counter(n)
                    if key.key().name() == arc_shared::metrics::blocklist::BLOCKLIST_REJECTION =>
                {
                    Some(n)
                }
                _ => None,
            })
            .unwrap_or(0)
    }

    #[test]
    fn blocklist_rejection_increments_counter() {
        for (sender_blocklisted, expected) in [(false, 0), (true, 1)] {
            let transaction = MockTransaction::legacy()
                .with_gas_limit(21_000)
                .with_gas_price(1_000_000_000)
                .with_value(U256::from(1000));

            let provider = MockEthProvider::default();
            provider.add_account(transaction.sender(), ExtendedAccount::new(0, U256::MAX));
            if sender_blocklisted {
                let slot = compute_is_blocklisted_storage_slot(transaction.sender());
                provider.add_account(
                    NATIVE_COIN_CONTROL_ADDRESS,
                    ExtendedAccount::new(0, U256::ZERO).extend_storage([(slot, U256::from(1))]),
                );
            }
            let arc_validator = create_arc_validator_for_test(provider);

            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            metrics::with_local_recorder(&recorder, || {
                arc_validator.validate_one_with_provider(
                    TransactionOrigin::External,
                    transaction,
                    &mut None,
                    || arc_validator.inner.client().latest(),
                );
            });

            assert_eq!(
                blocklist_rejections(&snapshotter),
                expected,
                "sender_blocklisted = {sender_blocklisted}"
            );
        }
    }

    fn into_create(mut tx: MockTransaction) -> MockTransaction {
        let MockTransaction::Legacy { to, .. } = &mut tx else {
            panic!("expected a legacy mock transaction");
        };
        *to = TxKind::Create;
        tx
    }

    /// A value-bearing CREATE is checked against the address it deploys to.
    #[tokio::test]
    async fn create_to_blocklisted_derived_address() {
        // Derived addresses checked by hand with `cast compute-address <SENDER> --nonce <n>`.
        const SENDER: Address = address!("6ac7ea33f8831ea9dcc53393aaa88b25a785dbf0");
        const CREATED_AT_NONCE_0: Address = address!("cd234a471b72ba2f1ccf0a70fcaba648a5eecd8d");
        const CREATED_AT_NONCE_1: Address = address!("343c43a37d37dff08ae8c4a11544c718abb4fcf8");

        struct Case {
            name: &'static str,
            value: U256,
            tx_nonce: u64,
            blocklisted: Address,
            rejected: bool,
        }

        let cases = [
            Case {
                name: "value_create_to_blocklisted_address",
                value: U256::from(1000),
                tx_nonce: 0,
                blocklisted: CREATED_AT_NONCE_0,
                rejected: true,
            },
            Case {
                // Like a call recipient, the created address is checked only when value is sent.
                name: "zero_value_create_to_blocklisted_address",
                value: U256::ZERO,
                tx_nonce: 0,
                blocklisted: CREATED_AT_NONCE_0,
                rejected: false,
            },
            Case {
                // The account nonce stays 0, so the address must come from the transaction nonce.
                name: "queued_create_to_blocklisted_address",
                value: U256::from(1000),
                tx_nonce: 1,
                blocklisted: CREATED_AT_NONCE_1,
                rejected: true,
            },
            Case {
                name: "create_to_address_of_other_nonce",
                value: U256::from(1000),
                tx_nonce: 1,
                blocklisted: CREATED_AT_NONCE_0,
                rejected: false,
            },
        ];

        for case in cases {
            let tx = into_create(
                MockTransaction::legacy()
                    .with_sender(SENDER)
                    .with_nonce(case.tx_nonce)
                    .with_gas_limit(100_000)
                    .with_gas_price(1_000_000_000)
                    .with_value(case.value),
            );

            let provider = MockEthProvider::default();
            provider.add_account(SENDER, ExtendedAccount::new(0, U256::MAX));
            blocklist_addresses(&provider, &[case.blocklisted]);
            let arc_validator = create_arc_validator_for_test(provider);

            let outcome = arc_validator
                .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
                .await;

            if case.rejected {
                assert_blocklist_rejected(&outcome, case.name);
            } else {
                assert_outcome_valid(&outcome, case.name);
            }
        }
    }

    #[tokio::test]
    async fn system_transaction_type_is_rejected() {
        let provider = MockEthProvider::default();
        provider.add_block(B256::ZERO, tip_block());
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .no_eip4844()
            .build(InMemoryBlobStore::default());
        let arc_validator = ArcTransactionValidator::new(
            eth_validator,
            Some(InvalidTxList::new(ARC_INVALID_TX_LIST_DEFAULT_CAP)),
            denylist_config_empty(),
        );
        let envelope = arc_primitives::ArcTxEnvelope::new_system_tx(
            1337,
            0,
            TxKind::Call(Address::repeat_byte(0x22)),
            Bytes::new(),
        );
        let tx = crate::ArcPooledTransaction::new(
            Recovered::new_unchecked(envelope, Address::repeat_byte(0x11)),
            0,
        );

        let outcome = arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await;
        let TransactionValidationOutcome::Invalid(_, err) = outcome else {
            panic!("expected system transaction rejection");
        };

        assert!(
            err.to_string().contains("System transaction"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn invalid_tx_list_disabled_allows_tx() {
        // Build a validator with invalid_tx_list None and ensure tx is not rejected for invalid_tx reason.
        let tx = MockTransaction::legacy()
            .with_gas_limit(21_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::from(777));
        let provider = MockEthProvider::default();
        provider.add_block(B256::ZERO, tip_block());
        provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::MAX));
        if let Some(to) = tx.to() {
            provider.add_account(to, ExtendedAccount::new(0, U256::MAX));
        }

        let blob_store = InMemoryBlobStore::default();
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .no_eip4844()
            .build(blob_store);
        let arc_validator =
            ArcTransactionValidator::new(eth_validator, None, denylist_config_empty()); // invalid tx list disabled

        let outcome = arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await;

        // Expect a Valid outcome (no invalid tx list pre-check, and no blocklist entries set up).
        assert!(
            matches!(outcome, TransactionValidationOutcome::Valid { .. }),
            "tx should validate when invalid tx list disabled"
        );
    }

    #[tokio::test]
    async fn invalid_tx_hash_is_rejected() {
        let tx = MockTransaction::legacy()
            .with_gas_limit(21_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::from(1234));

        let provider = MockEthProvider::default();
        provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::MAX));
        let to = tx
            .to()
            .expect("legacy mock transaction must have a recipient address");
        provider.add_account(to, ExtendedAccount::new(0, U256::MAX));

        let arc_validator = create_arc_validator_for_test(provider);

        // Pre-insert hash into invalid tx list.
        if let Some(invalid_tx_list) = &arc_validator.invalid_tx_list {
            invalid_tx_list.insert_many([*tx.hash()]);
            assert!(
                invalid_tx_list.contains(tx.hash()),
                "hash should be in invalid tx list"
            );
        } else {
            panic!("invalid tx list unexpectedly disabled in test");
        }

        let outcome = arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await;

        let TransactionValidationOutcome::Invalid(_, err) = &outcome else {
            panic!("expected Invalid outcome with invalid tx error, got {outcome:?}");
        };
        let inner: &ArcTransactionValidatorError = err
            .downcast_other_ref::<ArcTransactionValidatorError>()
            .unwrap();
        assert!(matches!(
            inner,
            ArcTransactionValidatorError::InvalidTxError
        ));
    }

    #[tokio::test]
    async fn denylist_contract_without_entries_accepts_tx() {
        let tx = MockTransaction::legacy()
            .with_gas_limit(21_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::from(100));
        let provider = MockEthProvider::default();
        provider.add_block(B256::ZERO, tip_block());
        provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::MAX));
        if let Some(to) = tx.to() {
            provider.add_account(to, ExtendedAccount::new(0, U256::MAX));
        }
        let blob_store = InMemoryBlobStore::default();
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .no_eip4844()
            .build(blob_store);
        let arc_validator =
            ArcTransactionValidator::new(eth_validator, None, denylist_config_empty());
        let outcome = arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await;
        assert!(
            matches!(outcome, TransactionValidationOutcome::Valid { .. }),
            "tx should be accepted when the denylist contract has no entries"
        );
    }

    #[tokio::test]
    async fn addresses_denylist_enabled_sender_excluded_accepts_tx() {
        // When denylist is enabled but sender is in address exclusions, tx is accepted.
        let tx = MockTransaction::legacy()
            .with_gas_limit(21_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::from(200));
        let sender = tx.sender();
        let contract = Address::from([0x36u8; 20]);
        let config = AddressesDenylistConfig::new(
            contract,
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            vec![sender],
        );
        let provider = MockEthProvider::default();
        provider.add_block(B256::ZERO, tip_block());
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));
        if let Some(to) = tx.to() {
            provider.add_account(to, ExtendedAccount::new(0, U256::MAX));
        }
        let blob_store = InMemoryBlobStore::default();
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .no_eip4844()
            .build(blob_store);
        let arc_validator = ArcTransactionValidator::new(eth_validator, None, config);
        let outcome = arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await;
        assert!(
            matches!(outcome, TransactionValidationOutcome::Valid { .. }),
            "tx should be accepted when sender is in address exclusions"
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn addresses_denylist_denylisted_address_rejected() {
        // When denylist is enabled and sender or recipient is denylisted in contract storage, tx is rejected.
        let tx = MockTransaction::legacy()
            .with_gas_limit(21_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::from(300));
        let contract = Address::from([0x36u8; 20]);
        let config =
            AddressesDenylistConfig::new(contract, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, Vec::new());

        for (name, denylisted_address) in [
            ("denylisted_sender", tx.sender()),
            (
                "denylisted_recipient",
                tx.to().expect("MockTransaction::legacy has a to address"),
            ),
        ] {
            let provider = MockEthProvider::default();
            provider.add_block(B256::ZERO, tip_block());
            provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::MAX));
            if let Some(to) = tx.to() {
                provider.add_account(to, ExtendedAccount::new(0, U256::MAX));
            }
            let slot = compute_denylist_storage_slot(
                denylisted_address,
                DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            );
            let mut denylist_storage = std::collections::HashMap::new();
            denylist_storage.insert(slot, U256::from(1));
            let denylist_account =
                ExtendedAccount::new(0, U256::ZERO).extend_storage(denylist_storage);
            provider.add_account(contract, denylist_account);
            let blob_store = InMemoryBlobStore::default();
            let eth_validator =
                EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
                    .no_eip4844()
                    .build(blob_store);
            let arc_validator = ArcTransactionValidator::new(eth_validator, None, config.clone());
            let outcome = arc_validator
                .validate_one_with_state(TransactionOrigin::External, tx.clone(), &mut None)
                .await;
            let TransactionValidationOutcome::Invalid(_, err) = &outcome else {
                panic!("expected Invalid outcome for {name}, got {outcome:?}");
            };
            let inner: &ArcTransactionValidatorError = err
                .downcast_other_ref::<ArcTransactionValidatorError>()
                .unwrap();
            assert!(
                matches!(inner, ArcTransactionValidatorError::DenylistedAddressError(addr) if *addr == denylisted_address),
                "expected DenylistedAddressError({denylisted_address}) for {name}, got {inner:?}"
            );
        }
        assert!(logs_contain(
            "transaction not selected due to denylisted address"
        ));
        assert!(!logs_contain("transaction rejected"));
    }

    #[tokio::test]
    async fn addresses_denylist_denylisted_to_with_zero_value_rejected() {
        // Denylist is unconditional: a zero-value tx to a denylisted recipient must still be rejected.
        // Unlike the blocklist (which gates the `to` check on has_value), the denylist chains `to`
        // unconditionally — this test pins that asymmetry so a value-gate regression would be caught.
        let tx = MockTransaction::legacy()
            .with_gas_limit(21_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::ZERO);
        let to = tx.to().expect("MockTransaction::legacy has a to address");
        let contract = Address::from([0x36u8; 20]);
        let config =
            AddressesDenylistConfig::new(contract, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, Vec::new());
        let provider = MockEthProvider::default();
        provider.add_block(B256::ZERO, tip_block());
        provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::MAX));
        provider.add_account(to, ExtendedAccount::new(0, U256::MAX));
        let slot = compute_denylist_storage_slot(to, DEFAULT_DENYLIST_ERC7201_BASE_SLOT);
        let mut denylist_storage = std::collections::HashMap::new();
        denylist_storage.insert(slot, U256::from(1));
        let denylist_account = ExtendedAccount::new(0, U256::ZERO).extend_storage(denylist_storage);
        provider.add_account(contract, denylist_account);
        let blob_store = InMemoryBlobStore::default();
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .no_eip4844()
            .build(blob_store);
        let arc_validator = ArcTransactionValidator::new(eth_validator, None, config);
        let outcome = arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await;
        let TransactionValidationOutcome::Invalid(_, err) = &outcome else {
            panic!("expected Invalid outcome for zero-value tx to denylisted to, got {outcome:?}");
        };
        let inner: &ArcTransactionValidatorError = err
            .downcast_other_ref::<ArcTransactionValidatorError>()
            .unwrap();
        assert!(
            matches!(inner, ArcTransactionValidatorError::DenylistedAddressError(addr) if *addr == to),
            "expected DenylistedAddressError({to}), got {inner:?}"
        );
    }

    /// Creates a signed EIP-7702 authorization with a fresh key.
    /// Returns `(authority_address, SignedAuthorization)`.
    fn create_signed_authorization(
        chain_id: u64,
        delegate_address: Address,
        nonce: u64,
    ) -> (Address, alloy_eips::eip7702::SignedAuthorization) {
        use alloy_eips::eip7702::Authorization;
        use alloy_primitives::Signature;
        use k256::ecdsa::SigningKey;

        let key_byte = delegate_address.0[0] | 1; // deterministic, non-zero
        let key_bytes: [u8; 32] = [key_byte; 32];
        let signing_key = SigningKey::from_bytes((&key_bytes).into()).expect("fixed key is valid");
        let auth = Authorization {
            chain_id: U256::from(chain_id),
            address: delegate_address,
            nonce,
        };
        let sig_hash = auth.signature_hash();
        let (sig, recid) = signing_key
            .sign_prehash_recoverable(sig_hash.as_ref())
            .expect("signing must succeed");
        let alloy_sig = Signature::new(
            U256::from_be_slice(&sig.r().to_bytes()),
            U256::from_be_slice(&sig.s().to_bytes()),
            recid.is_y_odd(),
        );
        let signed_auth = auth.into_signed(alloy_sig);
        let authority = signed_auth
            .recover_authority()
            .expect("authority recovery must succeed");
        (authority, signed_auth)
    }

    const DENYLIST_CONTRACT: Address = Address::new([0x36u8; 20]);

    fn eip7702_tx_with_auths(
        auth_list: Vec<alloy_eips::eip7702::SignedAuthorization>,
    ) -> MockTransaction {
        // 21_000 base + up to 25_000 per auth (PER_EMPTY_ACCOUNT_COST, since test authorities
        // never exist in MockEthProvider state), plus margin.
        let gas_limit = 25_000u64
            .saturating_mul(auth_list.len() as u64)
            .saturating_add(71_000);
        let mut tx = MockTransaction::eip7702()
            .with_gas_limit(gas_limit)
            .with_gas_price(1_000_000_000);
        tx.set_authorization_list(auth_list);
        tx
    }

    fn provider_with_funded_accounts(tx: &MockTransaction) -> MockEthProvider {
        let provider = MockEthProvider::default();
        // Post-Prague timestamp so the inner validator accepts EIP-7702 transactions
        let mut block = tip_block();
        block.header.timestamp = 2_000_000_000;
        provider.add_block(B256::ZERO, block);
        provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::MAX));
        provider.add_account(tx.to().unwrap(), ExtendedAccount::new(0, U256::MAX));
        provider
    }

    fn add_denylisted_address(provider: &MockEthProvider, address: Address) {
        let slot = compute_denylist_storage_slot(address, DEFAULT_DENYLIST_ERC7201_BASE_SLOT);
        let mut storage = std::collections::HashMap::new();
        storage.insert(slot, U256::from(1));
        provider.add_account(
            DENYLIST_CONTRACT,
            ExtendedAccount::new(0, U256::ZERO).extend_storage(storage),
        );
    }

    fn denylist_config(exclusions: Vec<Address>) -> AddressesDenylistConfig {
        AddressesDenylistConfig::new(
            DENYLIST_CONTRACT,
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            exclusions,
        )
    }

    async fn validate_eip7702(
        tx: MockTransaction,
        provider: MockEthProvider,
        config: AddressesDenylistConfig,
    ) -> TransactionValidationOutcome<MockTransaction> {
        let blob_store = InMemoryBlobStore::default();
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .no_eip4844()
            .build(blob_store);
        let arc_validator = ArcTransactionValidator::new(eth_validator, None, config);
        arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await
    }

    async fn validate_eip7702_with_max_tx_input_bytes(
        tx: MockTransaction,
        provider: MockEthProvider,
        config: AddressesDenylistConfig,
        max_tx_input_bytes: usize,
    ) -> TransactionValidationOutcome<MockTransaction> {
        let blob_store = InMemoryBlobStore::default();
        let eth_validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .with_max_tx_input_bytes(max_tx_input_bytes)
            .no_eip4844()
            .build(blob_store);
        let arc_validator = ArcTransactionValidator::new(eth_validator, None, config);
        arc_validator
            .validate_one_with_state(TransactionOrigin::External, tx, &mut None)
            .await
    }

    fn assert_denylist_rejected(
        outcome: &TransactionValidationOutcome<MockTransaction>,
        expected_addr: Address,
    ) {
        let TransactionValidationOutcome::Invalid(_, err) = outcome else {
            panic!("expected Invalid outcome, got {outcome:?}");
        };
        let inner: &ArcTransactionValidatorError = err
            .downcast_other_ref::<ArcTransactionValidatorError>()
            .unwrap();
        assert!(
            matches!(inner, ArcTransactionValidatorError::DenylistedAddressError(addr) if *addr == expected_addr),
            "expected DenylistedAddressError({expected_addr}), got {inner:?}"
        );
    }

    fn assert_valid(outcome: &TransactionValidationOutcome<MockTransaction>) {
        assert!(
            matches!(outcome, TransactionValidationOutcome::Valid { .. }),
            "expected Valid outcome, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn eip7702_denylisted_authority_rejected() {
        let (authority, signed_auth) = create_signed_authorization(1, Address::from([0xAA; 20]), 0);
        let tx = eip7702_tx_with_auths(vec![signed_auth]);
        let provider = provider_with_funded_accounts(&tx);
        add_denylisted_address(&provider, authority);

        let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;
        assert_denylist_rejected(&outcome, authority);
    }

    #[tokio::test]
    async fn eip7702_multiple_auths_second_denylisted_rejected() {
        let (_clean, clean_auth) = create_signed_authorization(1, Address::from([0xAA; 20]), 0);
        let (denylisted, denylisted_auth) =
            create_signed_authorization(1, Address::from([0xBB; 20]), 0);
        let tx = eip7702_tx_with_auths(vec![clean_auth, denylisted_auth]);
        let provider = provider_with_funded_accounts(&tx);
        add_denylisted_address(&provider, denylisted);

        let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;
        assert_denylist_rejected(&outcome, denylisted);
    }

    #[tokio::test]
    async fn eip7702_denylist_checks_only_authorizations_valid_on_this_chain() {
        // `EthEvmConfig::mainnet()` validates as chain 1.
        let (universal, universal_auth) =
            create_signed_authorization(0, Address::from([0xA0; 20]), 0);
        let (local, local_auth) = create_signed_authorization(1, Address::from([0xB0; 20]), 0);
        let (foreign, foreign_auth) = create_signed_authorization(2, Address::from([0xC0; 20]), 0);
        let auth_list = vec![universal_auth, local_auth, foreign_auth];

        for (denylisted, rejected) in [(universal, true), (local, true), (foreign, false)] {
            let tx = eip7702_tx_with_auths(auth_list.clone());
            let provider = provider_with_funded_accounts(&tx);
            add_denylisted_address(&provider, denylisted);

            let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;
            if rejected {
                assert_denylist_rejected(&outcome, denylisted);
            } else {
                assert_valid(&outcome);
            }
        }
    }

    #[tokio::test]
    async fn eip7702_foreign_chain_authority_is_not_tracked_as_delegated() {
        // `EthEvmConfig::mainnet()` validates as chain 1.
        let (universal, universal_auth) =
            create_signed_authorization(0, Address::from([0xA0; 20]), 0);
        let (local, local_auth) = create_signed_authorization(1, Address::from([0xB0; 20]), 0);
        let (_foreign, foreign_auth) = create_signed_authorization(2, Address::from([0xC0; 20]), 0);
        let tx = eip7702_tx_with_auths(vec![universal_auth, local_auth, foreign_auth]);
        let provider = provider_with_funded_accounts(&tx);
        provider.add_account(DENYLIST_CONTRACT, ExtendedAccount::new(0, U256::ZERO));

        let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;
        let TransactionValidationOutcome::Valid { authorities, .. } = outcome else {
            panic!("expected Valid outcome, got {outcome:?}");
        };
        assert_eq!(authorities, Some(vec![universal, local]));
    }

    #[tokio::test]
    async fn eip7702_denylisted_authority_excluded_passes() {
        let (authority, signed_auth) = create_signed_authorization(1, Address::from([0xEE; 20]), 0);
        let tx = eip7702_tx_with_auths(vec![signed_auth]);
        let provider = provider_with_funded_accounts(&tx);
        add_denylisted_address(&provider, authority);

        let outcome = validate_eip7702(tx, provider, denylist_config(vec![authority])).await;
        assert_valid(&outcome);
    }

    #[tokio::test]
    async fn eip7702_non_denylisted_authority_passes_denylist_check() {
        let (_authority, signed_auth) =
            create_signed_authorization(1, Address::from([0xBB; 20]), 0);
        let tx = eip7702_tx_with_auths(vec![signed_auth]);
        let provider = provider_with_funded_accounts(&tx);
        provider.add_account(DENYLIST_CONTRACT, ExtendedAccount::new(0, U256::ZERO));

        let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;
        assert_valid(&outcome);
    }

    #[tokio::test]
    async fn oversized_eip7702_rejected_before_denylist_authority_recovery() {
        let max_tx_input_bytes = 128;
        let (authority, signed_auth) = create_signed_authorization(1, Address::from([0xDD; 20]), 0);
        let mut tx = eip7702_tx_with_auths(vec![signed_auth]);
        tx.set_size(max_tx_input_bytes + 1);
        let provider = provider_with_funded_accounts(&tx);
        add_denylisted_address(&provider, authority);

        let outcome = validate_eip7702_with_max_tx_input_bytes(
            tx,
            provider,
            denylist_config(Vec::new()),
            max_tx_input_bytes,
        )
        .await;

        let TransactionValidationOutcome::Invalid(_, err) = &outcome else {
            panic!("expected oversized Invalid outcome, got {outcome:?}");
        };
        assert!(
            matches!(
                err,
                InvalidPoolTransactionError::OversizedData { size, limit }
                    if *size == max_tx_input_bytes + 1 && *limit == max_tx_input_bytes
            ),
            "expected OversizedData before denylist authority recovery, got {err:?}"
        );
    }

    #[tokio::test]
    async fn too_many_authorizations_rejected_before_denylist_authority_recovery() {
        let (authority, signed_auth) = create_signed_authorization(1, Address::from([0xDD; 20]), 0);
        let auth_list: Vec<_> =
            std::iter::repeat_n(signed_auth, MAX_AUTHORIZATIONS_PER_TX + 1).collect();
        let tx = eip7702_tx_with_auths(auth_list);
        let provider = provider_with_funded_accounts(&tx);
        add_denylisted_address(&provider, authority);

        let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;

        let TransactionValidationOutcome::Invalid(_, err) = &outcome else {
            panic!("expected Invalid outcome for too many authorizations, got {outcome:?}");
        };
        let inner: &ArcTransactionValidatorError = err
            .downcast_other_ref::<ArcTransactionValidatorError>()
            .unwrap();
        assert!(
            matches!(
                inner,
                ArcTransactionValidatorError::TooManyAuthorizations { count, limit }
                    if *count == MAX_AUTHORIZATIONS_PER_TX + 1 && *limit == MAX_AUTHORIZATIONS_PER_TX
            ),
            "expected TooManyAuthorizations before denylist authority recovery, got {inner:?}"
        );
    }

    #[tokio::test]
    async fn authorization_count_at_limit_passes() {
        let (_authority, signed_auth) =
            create_signed_authorization(1, Address::from([0xEF; 20]), 0);
        let auth_list: Vec<_> =
            std::iter::repeat_n(signed_auth, MAX_AUTHORIZATIONS_PER_TX).collect();
        let tx = eip7702_tx_with_auths(auth_list);
        let provider = provider_with_funded_accounts(&tx);

        let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;
        assert_valid(&outcome);
    }

    #[tokio::test]
    async fn eip7702_invalid_auth_signature_skipped() {
        // y_parity=2 forces SignatureError::InvalidParity, making recover_authority() return Err
        let invalid_auth = alloy_eips::eip7702::SignedAuthorization::new_unchecked(
            alloy_eips::eip7702::Authorization {
                chain_id: U256::from(1),
                address: Address::from([0xCC; 20]),
                nonce: 0,
            },
            2,
            U256::from(1),
            U256::from(1),
        );
        let tx = eip7702_tx_with_auths(vec![invalid_auth]);
        let provider = provider_with_funded_accounts(&tx);
        provider.add_account(DENYLIST_CONTRACT, ExtendedAccount::new(0, U256::ZERO));

        let outcome = validate_eip7702(tx, provider, denylist_config(Vec::new())).await;
        assert_valid(&outcome);
    }

    static HITS: AtomicU64 = AtomicU64::new(0);
    static SIZE_LAST: AtomicU64 = AtomicU64::new(0);
    static INSERTS: AtomicU64 = AtomicU64::new(0);
    static BATCHES: AtomicU64 = AtomicU64::new(0);

    fn load(a: &AtomicU64) -> u64 {
        a.load(Ordering::Relaxed)
    }
    fn store(a: &AtomicU64, v: u64) {
        a.store(v, Ordering::Relaxed);
    }
    fn inc(a: &AtomicU64, v: u64) {
        a.fetch_add(v, Ordering::Relaxed);
    }

    fn reset_counters() {
        store(&HITS, 0);
        store(&SIZE_LAST, 0);
        store(&INSERTS, 0);
        store(&BATCHES, 0);
    }

    struct TestInvalidTxListMetrics;

    impl InvalidTxListMetricsSink for TestInvalidTxListMetrics {
        fn hit() {
            inc(&HITS, 1);
        }
        fn size(len: usize) {
            store(&SIZE_LAST, len as u64);
        }
        fn inserts(n: usize) {
            inc(&INSERTS, n as u64);
        }
        fn insert_batches() {
            inc(&BATCHES, 1);
        }
    }

    type TestInvalidTxList = InvalidTxListInner<TestInvalidTxListMetrics>;

    #[test]
    #[serial]
    fn reports_size_on_new_is_zero() {
        reset_counters();

        let _deny = TestInvalidTxList::new(8);

        assert_eq!(load(&SIZE_LAST), 0, "constructor should report size = 0");
        assert_eq!(load(&INSERTS), 0, "no inserts yet");
        assert_eq!(load(&BATCHES), 0, "no batches yet");
        assert_eq!(load(&HITS), 0, "no contains() calls yet");
    }

    #[test]
    #[serial]
    fn size_and_counters_after_insert_many() {
        reset_counters();

        let deny = TestInvalidTxList::new(8);

        // h1 duplicated once
        let h1 = TxHash::repeat_byte(1);
        let h2 = TxHash::repeat_byte(2);
        deny.insert_many([h1, h2, h1]);

        assert_eq!(load(&SIZE_LAST), 2, "unique size in LRU");
        assert_eq!(load(&INSERTS), 3, "attempted inserts (incl. dups)");
        assert_eq!(load(&BATCHES), 1, "one batch recorded");
        assert_eq!(load(&HITS), 0, "no contains() hits");
    }

    #[test]
    #[serial]
    fn contains_increments_hits_on_true_hit_only() {
        reset_counters();

        let deny = TestInvalidTxList::new(8);

        // Insert one hash so it will be found later.
        let h1 = TxHash::repeat_byte(42);
        deny.insert_many([h1]);

        // Hit: should increment `hits`.
        assert!(deny.contains(&h1));

        // Miss: should NOT increment `hits`.
        let h2 = TxHash::repeat_byte(99);
        assert!(!deny.contains(&h2));

        assert_eq!(load(&HITS), 1, "only the true hit increments the counter");
        assert_eq!(
            load(&SIZE_LAST),
            1,
            "LRU size should stay 1 after single insert"
        );
        assert_eq!(load(&INSERTS), 1, "one insert attempted");
        assert_eq!(load(&BATCHES), 1, "one batch recorded");
    }

    #[test]
    #[serial]
    fn capacity_is_enforced_and_eviction_occurs() {
        reset_counters();

        let cap = 3u32;
        let deny = TestInvalidTxList::new(cap);

        // Insert more unique hashes than capacity so eviction must happen.
        let keys: Vec<_> = (0u8..10).map(TxHash::repeat_byte).collect();
        deny.insert_many(keys.clone());

        assert_eq!(
            load(&SIZE_LAST),
            cap as u64,
            "size must be capped at capacity"
        );
        assert_eq!(load(&INSERTS), keys.len() as u64, "all attempts counted");
        assert_eq!(load(&BATCHES), 1, "one batch recorded so far");

        assert!(deny.contains(&TxHash::repeat_byte(9))); // hit
        assert!(deny.contains(&TxHash::repeat_byte(8))); // hit
        assert!(!deny.contains(&TxHash::repeat_byte(0))); // miss (evicted long ago)

        assert_eq!(load(&HITS), 2, "only true contains() calls count as hits");
    }

    #[test]
    #[serial]
    fn cap_one_eviction_behavior() {
        reset_counters();

        let deny = TestInvalidTxList::new(1);

        let h1 = TxHash::repeat_byte(1);
        let h2 = TxHash::repeat_byte(2);
        deny.insert_many([h1]);

        // Hit: should increment `hits`.
        assert!(deny.contains(&h1));

        // Should evict a, keep b
        deny.insert_many([h2]);
        assert!(!deny.contains(&h1));
        assert!(deny.contains(&h2));

        assert_eq!(load(&SIZE_LAST), 1, "LRU size should remain 1");
        assert_eq!(load(&INSERTS), 2, "two attempted inserts counted");
        assert_eq!(load(&BATCHES), 2, "two batches recorded");
        assert_eq!(load(&HITS), 2, "two successful contains() hits");
    }

    #[test]
    #[serial]
    fn duplicates_beyond_capacity_accounting() {
        reset_counters();

        let deny = TestInvalidTxList::new(3);

        let keys = [
            TxHash::repeat_byte(1),
            TxHash::repeat_byte(2),
            TxHash::repeat_byte(3),
            TxHash::repeat_byte(2),
            TxHash::repeat_byte(4), // triggers eviction
            TxHash::repeat_byte(3), // may be evicted, duplicate attempt
        ];
        deny.insert_many(keys);

        assert_eq!(
            load(&INSERTS),
            keys.len() as u64,
            "all attempts counted including duplicates"
        );
        assert_eq!(load(&SIZE_LAST), 3, "size capped at capacity");
        assert_eq!(load(&BATCHES), 1, "single batch recorded");
        assert_eq!(load(&HITS), 0, "no contains() calls made");
    }

    #[test]
    #[serial]
    fn cycling_eviction_hits_only_present() {
        reset_counters();

        let cap = 5u32;
        let deny = TestInvalidTxList::new(cap);
        // Cycle through 0..15 twice
        for _ in 0..2 {
            for i in 0u8..15u8 {
                deny.insert_many([TxHash::repeat_byte(i)]);
            }
        }
        // Only last cap keys should remain (10..14)
        for i in 0u8..10u8 {
            assert!(
                !deny.contains(&TxHash::repeat_byte(i)),
                "evicted key {} incorrectly present",
                i
            );
        }
        for i in 10u8..15u8 {
            assert!(
                deny.contains(&TxHash::repeat_byte(i)),
                "expected key {} to be present",
                i
            );
        }
        assert_eq!(load(&SIZE_LAST), cap as u64, "size capped at capacity");
        assert_eq!(load(&INSERTS), 30, "30 total attempted inserts (2 * 15)");
        assert_eq!(
            load(&BATCHES),
            30,
            "each single-item insert counted as a batch"
        );
        assert_eq!(load(&HITS), 5, "hits only for final 5 present keys");
    }

    #[test]
    #[serial]
    fn empty_batch_still_counts_as_batch() {
        reset_counters();

        let deny = TestInvalidTxList::new(8);

        // Insert an empty batch.
        deny.insert_many(std::iter::empty());

        // Metrics: batch counted, no inserts, size unchanged, no hits.
        assert_eq!(
            load(&BATCHES),
            1,
            "even empty insert_many counts as a batch"
        );
        assert_eq!(load(&INSERTS), 0, "no attempted inserts");
        assert_eq!(load(&SIZE_LAST), 0, "LRU size remains zero");
        assert_eq!(load(&HITS), 0, "no contains() hits");
    }
    #[test]
    #[serial]
    fn inserting_same_key_twice_does_not_increase_size() {
        reset_counters();

        let deny = TestInvalidTxList::new(8);
        let h = TxHash::repeat_byte(55);

        deny.insert_many([h]);
        let first_size = load(&SIZE_LAST);

        // Insert the same key again.
        deny.insert_many([h]);
        let second_size = load(&SIZE_LAST);

        assert_eq!(
            first_size, second_size,
            "reinserting same key shouldn't grow size"
        );
        assert_eq!(load(&INSERTS), 2, "two insert attempts counted");
        assert_eq!(load(&BATCHES), 2, "two batches recorded");
        assert_eq!(load(&HITS), 0, "no contains() hits");
    }

    #[test]
    #[serial]
    fn contains_does_not_promote_mru() {
        reset_counters();

        let deny = TestInvalidTxList::new(2);

        let a = TxHash::repeat_byte(1);
        let b = TxHash::repeat_byte(2);
        let c = TxHash::repeat_byte(3);

        // LRU order after these inserts: newest=b, oldest=a
        deny.insert_many([a, b]);
        assert_eq!(load(&SIZE_LAST), 2);

        // contains(a) MUST NOT promote since we use peek()
        assert!(deny.contains(&a)); // hit 1

        // Insert c -> should evict the oldest (which must still be 'a')
        deny.insert_many([c]);
        assert_eq!(load(&SIZE_LAST), 2);

        assert!(!deny.contains(&a)); // miss
        assert!(deny.contains(&b)); // hit 2
        assert!(deny.contains(&c)); // hit 3

        assert_eq!(load(&HITS), 3, "two post-insert hits + one pre-insert hit");
        assert_eq!(load(&INSERTS), 3, "three insert attempts counted");
        assert_eq!(load(&BATCHES), 2, "two batches recorded");
    }

    #[test]
    #[serial]
    fn exactly_at_capacity_no_eviction() {
        reset_counters();

        let cap = 3u32;
        let deny = TestInvalidTxList::new(cap);

        let a = TxHash::repeat_byte(1);
        let b = TxHash::repeat_byte(2);
        let c = TxHash::repeat_byte(3);
        let d = TxHash::repeat_byte(4);
        deny.insert_many([a, b, c]);

        assert_eq!(load(&SIZE_LAST), cap as u64, "size should equal capacity");
        assert_eq!(load(&INSERTS), 3, "three attempted inserts");
        assert_eq!(load(&BATCHES), 1, "one batch");

        assert!(deny.contains(&a));
        assert!(deny.contains(&b));
        assert!(deny.contains(&c));
        assert_eq!(load(&HITS), 3, "three successful contains() calls");
        assert!(!deny.contains(&d));
        assert_eq!(load(&HITS), 3, "still three successful contains() calls");
    }

    #[test]
    #[serial]
    fn duplicate_inserts_beyond_capacity_counts_attempts_and_capped_size() {
        reset_counters();

        let cap = 3;
        let deny = TestInvalidTxList::new(cap);

        let a = TxHash::repeat_byte(1);
        let b = TxHash::repeat_byte(2);
        let c = TxHash::repeat_byte(3);
        let d = TxHash::repeat_byte(4);

        // 6 attempts, with duplicates for a and c.
        deny.insert_many([a, a, b, c, c, d]);

        assert_eq!(load(&INSERTS), 6, "all attempts counted");
        assert_eq!(load(&BATCHES), 1, "one batch recorded");
        assert_eq!(load(&SIZE_LAST), cap as u64, "size capped at capacity");

        assert!(!deny.contains(&a));
        assert!(deny.contains(&b));
        assert!(deny.contains(&c));
        assert!(deny.contains(&d));
        assert_eq!(load(&HITS), 3, "only true hits are counted");
    }

    #[test]
    #[serial]
    fn zero_capacity_discards_everything() {
        reset_counters();

        let deny = TestInvalidTxList::new(0);

        let a = TxHash::repeat_byte(10);
        let b = TxHash::repeat_byte(11);
        let c = TxHash::repeat_byte(12);
        deny.insert_many([a, b, c]);

        assert_eq!(load(&SIZE_LAST), 0, "size must remain zero");
        assert_eq!(load(&INSERTS), 3, "attempts still counted");
        assert_eq!(load(&BATCHES), 1, "one batch recorded");

        // Nothing is present; contains() should miss and not increment hits.
        assert!(!deny.contains(&a));
        assert!(!deny.contains(&b));
        assert!(!deny.contains(&c));
        assert_eq!(load(&HITS), 0, "misses do not increment hits");
    }

    #[test]
    #[serial]
    fn multiple_batches_accumulate_properly() {
        reset_counters();

        let cap = 4u32;
        let deny = TestInvalidTxList::new(cap);

        let a = TxHash::repeat_byte(1);
        let b = TxHash::repeat_byte(2);
        let c = TxHash::repeat_byte(3);
        let d = TxHash::repeat_byte(4);
        let e = TxHash::repeat_byte(5);

        // Batch 1: 2 items
        deny.insert_many([a, b]);
        // Batch 2: 3 more (total uniques 5; size should end at min(5, cap)=4)
        deny.insert_many([c, d, e]);

        assert_eq!(load(&BATCHES), 2, "two batches recorded");
        assert_eq!(load(&INSERTS), 5, "all attempts counted");
        assert_eq!(load(&SIZE_LAST), cap as u64, "size capped at capacity");

        assert!(!deny.contains(&a));
        assert!(deny.contains(&b));
        assert!(deny.contains(&c));
        assert!(deny.contains(&d));
        assert!(deny.contains(&e));
        assert_eq!(load(&HITS), 4, "only hits increment");
    }

    #[test]
    #[serial]
    fn contains_on_missing_emits_no_metrics() {
        reset_counters();

        let deny = TestInvalidTxList::new(8);

        let x = TxHash::repeat_byte(200);
        assert!(!deny.contains(&x));

        assert_eq!(load(&HITS), 0, "miss should not count as a hit");
        assert_eq!(load(&SIZE_LAST), 0, "size still zero");
        assert_eq!(load(&INSERTS), 0, "no inserts attempted");
        assert_eq!(load(&BATCHES), 0, "no batches recorded");
    }

    #[test]
    #[serial]
    fn large_batch_eviction_correct() {
        reset_counters();

        let cap = 5u32;
        let deny = TestInvalidTxList::new(cap);

        let keys: Vec<_> = (0u8..100).map(TxHash::repeat_byte).collect();
        deny.insert_many(keys.clone());

        assert_eq!(load(&SIZE_LAST), cap as u64, "size capped at capacity");
        assert_eq!(load(&INSERTS), 100, "all attempts counted");
        assert_eq!(load(&BATCHES), 1, "one batch recorded");

        // Old ones should miss...
        assert!(!deny.contains(&TxHash::repeat_byte(0)));
        assert!(!deny.contains(&TxHash::repeat_byte(1)));

        // ...last 5 should hit.
        for b in 95u8..100u8 {
            assert!(deny.contains(&TxHash::repeat_byte(b)));
        }

        assert_eq!(load(&HITS), 5, "only the last five are present");
    }

    #[test]
    fn blocklist_storage_error_propagates() {
        let result = is_address_blocklisted(Address::from([0xABu8; 20]), |_, _| {
            Err(ProviderError::BlockHashNotFound(B256::ZERO))
        });
        assert!(result.is_err(), "storage error must propagate");
    }

    #[test]
    fn blocklist_returns_false_when_storage_returns_none() {
        let result = is_address_blocklisted(Address::from([0xABu8; 20]), |_, _| Ok(None));
        assert!(!result.unwrap(), "Ok(None) means not blocklisted");
    }

    #[test]
    fn blocklist_returns_false_for_unblocklisted_status() {
        let result = is_address_blocklisted(Address::from([0xABu8; 20]), |_, _| {
            Ok(Some(UNBLOCKLISTED_STATUS))
        });
        assert!(
            !result.unwrap(),
            "UNBLOCKLISTED_STATUS means not blocklisted"
        );
    }

    #[test]
    fn blocklist_returns_true_for_blocklisted_status() {
        let result = is_address_blocklisted(Address::from([0xABu8; 20]), |_, _| {
            Ok(Some(BLOCKLISTED_STATUS))
        });
        assert!(result.unwrap(), "BLOCKLISTED_STATUS means blocklisted");
    }

    #[test]
    fn blocklist_returns_true_for_other_nonzero_values() {
        for status in [U256::from(2), U256::from(42), U256::MAX] {
            let result =
                is_address_blocklisted(Address::from([0xABu8; 20]), |_, _| Ok(Some(status)));
            assert!(
                result.unwrap(),
                "non-zero value {status} should be treated as blocklisted"
            );
        }
    }

    /// Three legacy transactions with distinct senders, all funded in the returned mock.
    fn funded_batch() -> (MockEthProvider, Vec<MockTransaction>) {
        let provider = MockEthProvider::default();
        let transactions: Vec<MockTransaction> = (0..3)
            .map(|_| {
                MockTransaction::legacy()
                    .with_gas_limit(21_000)
                    .with_gas_price(1_000_000_000)
                    .with_value(U256::from(1000))
            })
            .collect();
        for transaction in &transactions {
            provider.add_account(transaction.sender(), ExtendedAccount::new(0, U256::MAX));
            if let Some(to) = transaction.to() {
                provider.add_account(to, ExtendedAccount::new(0, U256::MAX));
            }
        }
        (provider, transactions)
    }

    /// A frozen copy of `base`'s accounts.
    ///
    /// `MockEthProvider::latest()` hands out a clone that shares the account map, i.e. a live view,
    /// so a snapshot is what makes "the head moved between opens" observable at all.
    fn snapshot(base: &MockEthProvider) -> MockEthProvider {
        let frozen = MockEthProvider::default();
        frozen.extend_accounts(base.accounts.lock().clone());
        frozen
    }

    fn blocklist_addresses(provider: &MockEthProvider, addresses: &[Address]) {
        let storage = addresses
            .iter()
            .map(|address| {
                (
                    compute_is_blocklisted_storage_slot(*address),
                    BLOCKLISTED_STATUS,
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        provider.add_account(
            NATIVE_COIN_CONTROL_ADDRESS,
            ExtendedAccount::new(0, U256::ZERO).extend_storage(storage),
        );
    }

    /// Counts how many times validation opened a state provider, and optionally moves the head
    /// after the first open by blocklisting `blocklisted_after_first_open` in later snapshots.
    struct OpenCounter {
        base: MockEthProvider,
        opens: AtomicUsize,
        blocklisted_after_first_open: Vec<Address>,
    }

    impl OpenCounter {
        fn new(base: MockEthProvider) -> Self {
            Self {
                base,
                opens: AtomicUsize::new(0),
                blocklisted_after_first_open: Vec::new(),
            }
        }

        fn moving_head(base: MockEthProvider, blocklisted_after_first_open: Vec<Address>) -> Self {
            Self {
                base,
                opens: AtomicUsize::new(0),
                blocklisted_after_first_open,
            }
        }

        fn open(&self) -> ProviderResult<StateProviderBox> {
            let previous = self.opens.fetch_add(1, Ordering::Relaxed);
            let state = snapshot(&self.base);
            if previous > 0 {
                blocklist_addresses(&state, &self.blocklisted_after_first_open);
            }
            Ok(Box::new(state))
        }

        fn opens(&self) -> usize {
            self.opens.load(Ordering::Relaxed)
        }
    }

    fn assert_blocklist_rejected(
        outcome: &TransactionValidationOutcome<MockTransaction>,
        context: &str,
    ) {
        let TransactionValidationOutcome::Invalid(_, err) = outcome else {
            panic!("{context}: expected Invalid, got {outcome:?}");
        };
        let inner: &ArcTransactionValidatorError = err
            .downcast_other_ref::<ArcTransactionValidatorError>()
            .unwrap();
        assert!(
            matches!(inner, ArcTransactionValidatorError::BlocklistedError),
            "{context}: expected BlocklistedError, got {inner:?}"
        );
    }

    fn assert_outcome_valid(
        outcome: &TransactionValidationOutcome<MockTransaction>,
        context: &str,
    ) {
        assert!(
            matches!(outcome, TransactionValidationOutcome::Valid { .. }),
            "{context}: expected Valid, got {outcome:?}"
        );
    }

    fn origin_batch(
        transactions: Vec<MockTransaction>,
    ) -> Vec<(TransactionOrigin, MockTransaction)> {
        transactions
            .into_iter()
            .map(|tx| (TransactionOrigin::External, tx))
            .collect()
    }

    /// The property this ticket exists for: a batch opens one provider and every transaction in it
    /// is validated against that head, even when the chain moves on mid-batch.
    #[tokio::test]
    async fn batch_validates_every_transaction_against_one_head() {
        let (client_state, transactions) = funded_batch();
        // Blocklisted only from the second open onwards, so a transaction that opened its own
        // provider would be rejected while one riding the batch's provider stays valid.
        let moved_head = vec![transactions[1].sender(), transactions[2].sender()];
        let opener = OpenCounter::moving_head(client_state.clone(), moved_head);
        let validator = create_arc_validator_for_test(client_state);

        let mut state = None;
        let outcomes =
            validator.validate_batch_with_provider(origin_batch(transactions), &mut state, || {
                opener.open()
            });

        assert_eq!(outcomes.len(), 3);
        for (index, outcome) in outcomes.iter().enumerate() {
            assert_outcome_valid(outcome, &format!("transaction {index}"));
        }
        assert_eq!(opener.opens(), 1, "batch must open exactly one provider");
        assert!(state.is_some(), "the opened provider must be stored");
    }

    /// A single validation opens exactly one provider, and a second call reusing the slot opens
    /// none — the store is load-bearing rather than dead.
    #[tokio::test]
    async fn populated_slot_is_reused_instead_of_reopening() {
        let (client_state, transactions) = funded_batch();
        let opener = OpenCounter::new(client_state.clone());
        let validator = create_arc_validator_for_test(client_state);

        let mut state = None;
        let first = validator.validate_one_with_provider(
            TransactionOrigin::External,
            transactions[0].clone(),
            &mut state,
            || opener.open(),
        );
        assert_outcome_valid(&first, "first transaction");
        assert_eq!(opener.opens(), 1);

        let second = validator.validate_one_with_provider(
            TransactionOrigin::External,
            transactions[1].clone(),
            &mut state,
            || opener.open(),
        );
        assert_outcome_valid(&second, "second transaction");
        assert_eq!(
            opener.opens(),
            1,
            "a populated slot must not open another provider"
        );
    }

    /// The blocklist check reads the provider in the slot, not one it opens itself.
    #[tokio::test]
    async fn blocklist_check_reads_the_supplied_state() {
        let (client_state, transactions) = funded_batch();
        let transaction = transactions[0].clone();
        // The client's own state blocklists nobody; the supplied state blocklists the sender.
        let supplied = snapshot(&client_state);
        blocklist_addresses(&supplied, &[transaction.sender()]);
        let opener = OpenCounter::new(client_state.clone());
        let validator = create_arc_validator_for_test(client_state);

        let mut state: Option<StateProviderBox> = Some(Box::new(supplied));
        let outcome = validator.validate_one_with_provider(
            TransactionOrigin::External,
            transaction,
            &mut state,
            || opener.open(),
        );

        assert_blocklist_rejected(&outcome, "supplied state");
        assert_eq!(opener.opens(), 0, "a populated slot must not be replaced");
    }

    /// The denylist check reads the provider in the slot too.
    #[tokio::test]
    async fn denylist_check_reads_the_supplied_state() {
        let (client_state, transactions) = funded_batch();
        let transaction = transactions[0].clone();
        let supplied = snapshot(&client_state);
        add_denylisted_address(&supplied, transaction.sender());

        client_state.add_block(B256::ZERO, tip_block());
        let eth_validator =
            EthTransactionValidatorBuilder::new(client_state, EthEvmConfig::mainnet())
                .no_eip4844()
                .build(InMemoryBlobStore::default());
        let validator = ArcTransactionValidator::new(
            eth_validator,
            Some(InvalidTxList::new(ARC_INVALID_TX_LIST_DEFAULT_CAP)),
            denylist_config(Vec::new()),
        );

        let mut state: Option<StateProviderBox> = Some(Box::new(supplied));
        let outcome = validator
            .validate_one_with_state(TransactionOrigin::External, transaction.clone(), &mut state)
            .await;

        assert_denylist_rejected(&outcome, transaction.sender());
    }

    /// Both batch entry points on the `TransactionValidator` impl route through the shared
    /// provider path and preserve input order.
    #[tokio::test]
    async fn trait_batch_paths_return_one_ordered_outcome_per_transaction() {
        let (client_state, transactions) = funded_batch();
        blocklist_addresses(&client_state, &[transactions[1].sender()]);
        let validator = create_arc_validator_for_test(client_state);

        let outcomes = validator
            .validate_transactions(origin_batch(transactions.clone()))
            .await;
        assert_eq!(outcomes.len(), 3);
        assert_outcome_valid(&outcomes[0], "validate_transactions[0]");
        assert_blocklist_rejected(&outcomes[1], "validate_transactions[1]");
        assert_outcome_valid(&outcomes[2], "validate_transactions[2]");

        let outcomes = validator
            .validate_transactions_with_origin(TransactionOrigin::Local, transactions)
            .await;
        assert_eq!(outcomes.len(), 3);
        assert_outcome_valid(&outcomes[0], "validate_transactions_with_origin[0]");
        assert_blocklist_rejected(&outcomes[1], "validate_transactions_with_origin[1]");
        assert_outcome_valid(&outcomes[2], "validate_transactions_with_origin[2]");
    }
}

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

//! Periodic transaction rebroadcast.
//!
//! Reth announces each transaction to peers exactly once when it enters the pool.
//! If that single gossip attempt is missed (peer busy, queue full, multi-hop drop),
//! the transaction sits in the local pool forever — valid but invisible to validators.
//!
//! This module adds a background task that periodically broadcasts pending
//! transactions to all peers using `PropagationMode::Forced`, which ignores
//! per-peer LRU seen-caches. This ensures transactions reach validators even
//! when the initial announcement was received but the cache entry hasn't been
//! evicted — critical on permissioned chains with low transaction volume.

use reth_network::primitives::NetworkPrimitives;
use reth_network::transactions::TransactionsHandle;
use reth_transaction_pool::{
    blobstore::BlobStore, identifier::TransactionId, Pool, PoolTransaction, TransactionOrdering,
    TransactionValidator,
};
use std::{
    ops::Bound::{Excluded, Unbounded},
    time::Duration,
};
use tracing::debug;

pub const DEFAULT_REBROADCAST_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum number of transactions to broadcast per rebroadcast round.
pub const MAX_REBROADCAST: usize = 4096;

/// Background task that periodically broadcasts pending pool transactions
/// using `PropagationMode::Forced` to bypass per-peer LRU seen-caches.
pub struct TxRebroadcaster<Pool, N: NetworkPrimitives> {
    pool: Pool,
    transactions_handle: TransactionsHandle<N>,
    interval: Duration,
}

impl<V, T, S, N> TxRebroadcaster<Pool<V, T, S>, N>
where
    V: TransactionValidator,
    T: TransactionOrdering<Transaction = V::Transaction>,
    S: BlobStore,
    N: NetworkPrimitives<BroadcastedTransaction = <V::Transaction as PoolTransaction>::Consensus>,
{
    pub fn new(
        pool: Pool<V, T, S>,
        transactions_handle: TransactionsHandle<N>,
        interval: Duration,
    ) -> Self {
        Self {
            pool,
            transactions_handle,
            interval,
        }
    }

    /// Runs the rebroadcast loop until the task is cancelled.
    pub async fn run(self) {
        let mut interval = tokio::time::interval(self.interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;

        // Last transaction selected, in sender-id/nonce order.
        let mut cursor = None;
        loop {
            interval.tick().await;
            self.rebroadcast_pending(&mut cursor);
        }
    }

    fn rebroadcast_pending(&self, cursor: &mut Option<TransactionId>) {
        let txs = collect_pending_txs(&self.pool, cursor);

        if txs.is_empty() {
            return;
        }

        let count = txs.len();

        // broadcast_transactions uses PropagationMode::Forced, which ignores
        // per-peer LRU seen-caches — every connected peer receives the announcement.
        self.transactions_handle.broadcast_transactions(txs);

        debug!(
            target: "arc::txpool::rebroadcast",
            count,
            "Broadcast pending transactions (Forced mode)"
        );
    }
}

/// Collects up to [`MAX_REBROADCAST`] consensus-format transactions from the pending set.
///
/// Resumes after the last selected (sender-id, nonce) key and wraps at the end, visiting
/// each pending entry at most once per round.
///
/// Only transactions whose `propagate` flag is set are collected. This mirrors the gossip
/// gate reth applies on its own propagation path, so a transaction the pool marks as
/// non-propagatable (a `Private`-origin transaction, or a local transaction when
/// `--txpool.no-local-transactions-propagation` is set) is never re-announced by this task.
pub(crate) fn collect_pending_txs<V, T, S>(
    pool: &Pool<V, T, S>,
    cursor: &mut Option<TransactionId>,
) -> Vec<<V::Transaction as PoolTransaction>::Consensus>
where
    V: TransactionValidator,
    T: TransactionOrdering<Transaction = V::Transaction>,
    S: BlobStore,
{
    let selected = {
        // TransactionPool has no cursor/range API. Use Reth's internal ordered
        // `by_id` map to resume from a TransactionId cursor without cloning
        // the entire pending pool each round.
        let guard = pool.inner().get_pool_data();
        let pending = guard.pending().by_id();
        if pending.is_empty() {
            *cursor = None;
            return Vec::new();
        }

        let last = *cursor;
        let selected: Vec<_> = pending
            .range((last.map_or(Unbounded, Excluded), Unbounded))
            .chain(last.into_iter().flat_map(|key| pending.range(..=key)))
            .map(|(_, entry)| &entry.transaction)
            .filter(|tx| tx.propagate)
            .take(MAX_REBROADCAST)
            .cloned()
            .collect();
        if let Some(tx) = selected.last() {
            *cursor = Some(*tx.id());
        }
        selected
    };
    selected
        .into_iter()
        .map(|tx| tx.transaction.clone_into_consensus().into_inner())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{B256, U256};
    use reth_ethereum::node::EthEvmConfig;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_transaction_pool::{
        blobstore::InMemoryBlobStore, test_utils::MockTransaction,
        validate::EthTransactionValidatorBuilder, CoinbaseTipOrdering, LocalTransactionConfig,
        Pool, PoolConfig, PoolTransaction, TransactionOrigin, TransactionPool,
    };

    type TestPool = Pool<
        reth_transaction_pool::validate::EthTransactionValidator<
            MockEthProvider,
            MockTransaction,
            EthEvmConfig,
        >,
        CoinbaseTipOrdering<MockTransaction>,
        InMemoryBlobStore,
    >;

    fn create_test_pool(provider: &MockEthProvider) -> TestPool {
        create_test_pool_with_local_config(provider, LocalTransactionConfig::default())
    }

    // The `propagate` flag is decided by the validator, which holds its own local config, so the
    // config must be applied to the validator builder — not just to the pool's `PoolConfig`.
    fn create_test_pool_with_local_config(
        provider: &MockEthProvider,
        local_config: LocalTransactionConfig,
    ) -> TestPool {
        // The pool reads its block gas limit from the tip header.
        let mut tip = reth_ethereum_primitives::Block::default();
        tip.header.gas_limit = 30_000_000;
        provider.add_block(B256::ZERO, tip);
        let blob_store = InMemoryBlobStore::default();
        let validator =
            EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                .with_local_transactions_config(local_config.clone())
                .build(blob_store.clone());
        let config = PoolConfig {
            local_transactions_config: local_config,
            ..Default::default()
        };
        Pool::new(
            validator,
            CoinbaseTipOrdering::default(),
            blob_store,
            config,
        )
    }

    fn funded_tx(provider: &MockEthProvider, nonce: u64) -> MockTransaction {
        let tx = MockTransaction::legacy()
            .with_gas_limit(21_000)
            .with_gas_price(1_000_000_000)
            .with_value(U256::from(1000))
            .with_nonce(nonce);
        provider.add_account(tx.sender(), ExtendedAccount::new(nonce, U256::MAX));
        tx
    }

    #[test]
    fn collect_pending_txs_empty_pool() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);
        let mut cursor = Some(TransactionId::new(1_u64.into(), 7));
        let txs = collect_pending_txs(&pool, &mut cursor);
        assert!(txs.is_empty());
        assert_eq!(cursor, None);
    }

    #[tokio::test]
    async fn collect_pending_txs_returns_correct_hashes() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);

        let tx = funded_tx(&provider, 0);
        let expected_hash = *tx.hash();
        pool.add_external_transaction(tx).await.unwrap();

        let txs = collect_pending_txs(&pool, &mut None);
        assert_eq!(txs.len(), 1);
        assert_eq!(*txs[0].tx_hash(), expected_hash);
    }

    #[tokio::test]
    async fn collect_pending_txs_multiple() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);

        let tx1 = funded_tx(&provider, 0);
        let tx2 = funded_tx(&provider, 0);
        assert_ne!(
            tx1.sender(),
            tx2.sender(),
            "different senders for independent nonces"
        );

        pool.add_external_transaction(tx1).await.unwrap();
        pool.add_external_transaction(tx2).await.unwrap();

        let mut cursor = None;
        let txs = collect_pending_txs(&pool, &mut cursor);
        assert_eq!(txs.len(), 2);
        let repeated = collect_pending_txs(&pool, &mut cursor);
        assert_eq!(
            repeated.iter().map(|tx| *tx.tx_hash()).collect::<Vec<_>>(),
            txs.iter().map(|tx| *tx.tx_hash()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn collect_pending_txs_rotates_at_max_and_skips_non_propagatable() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);

        // A private transaction before all external senders must not consume a batch slot.
        let private = funded_tx(&provider, 0);
        pool.add_transaction(TransactionOrigin::Private, private)
            .await
            .unwrap();
        let mut expected = Vec::new();
        for i in 0..(MAX_REBROADCAST + 100) {
            let nonce = (i / 100) as u64;
            let tx = funded_tx(&provider, nonce);
            expected.push(*tx.hash());
            pool.add_external_transaction(tx).await.unwrap();
        }

        let mut cursor = None;
        let first = collect_pending_txs(&pool, &mut cursor);
        let first_hashes: Vec<_> = first.iter().map(|tx| *tx.tx_hash()).collect();
        assert_eq!(first_hashes, expected[..MAX_REBROADCAST]);

        let second = collect_pending_txs(&pool, &mut cursor);
        let second_hashes: Vec<_> = second.iter().map(|tx| *tx.tx_hash()).collect();
        let expected_second: Vec<_> = expected[MAX_REBROADCAST..]
            .iter()
            .chain(expected[..MAX_REBROADCAST].iter())
            .take(MAX_REBROADCAST)
            .copied()
            .collect();
        assert_eq!(second_hashes, expected_second);
        assert_eq!(
            second_hashes
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            MAX_REBROADCAST
        );
    }

    #[tokio::test]
    async fn collect_pending_txs_eventually_covers_all_pending() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);

        let total = 2 * MAX_REBROADCAST + 100;
        let mut all = std::collections::HashSet::new();
        for i in 0..total {
            let nonce = (i / 100) as u64;
            let tx = funded_tx(&provider, nonce);
            all.insert(*tx.hash());
            pool.add_external_transaction(tx).await.unwrap();
        }

        // A pool spanning three batches must be fully covered within three rounds.
        let rounds = total.div_ceil(MAX_REBROADCAST);
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..rounds {
            for tx in collect_pending_txs(&pool, &mut cursor) {
                seen.insert(*tx.tx_hash());
            }
        }

        assert_eq!(
            seen, all,
            "every pending transaction must be rebroadcast within {rounds} rounds"
        );
    }

    #[tokio::test]
    async fn collect_pending_txs_handles_removed_cursor_and_new_transactions() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);
        let first = funded_tx(&provider, 0);
        let first_hash = *first.hash();
        let before_cursor = first.next();
        let before_hash = *before_cursor.hash();
        let last = funded_tx(&provider, 0);
        let last_hash = *last.hash();
        pool.add_external_transaction(first).await.unwrap();
        pool.add_external_transaction(last).await.unwrap();

        let mut cursor = None;
        let initial = collect_pending_txs(&pool, &mut cursor);
        assert_eq!(*initial.last().unwrap().tx_hash(), last_hash);
        assert!(pool.remove_transaction(last_hash).is_some());

        // An existing sender sorts before the cursor; a new sender sorts after it.
        pool.add_external_transaction(before_cursor).await.unwrap();
        let after_cursor = funded_tx(&provider, 0);
        let after_hash = *after_cursor.hash();
        pool.add_external_transaction(after_cursor).await.unwrap();

        let collected = collect_pending_txs(&pool, &mut cursor);
        let hashes: Vec<_> = collected.iter().map(|tx| *tx.tx_hash()).collect();
        assert_eq!(hashes, [after_hash, first_hash, before_hash]);
        assert_eq!(cursor, Some(*pool.get(&before_hash).unwrap().id()));

        // All remaining keys are now below this absent cursor, so selection wraps immediately.
        cursor = Some(TransactionId::new(u64::MAX.into(), u64::MAX));
        let wrapped = collect_pending_txs(&pool, &mut cursor);
        assert_eq!(
            wrapped.iter().map(|tx| *tx.tx_hash()).collect::<Vec<_>>(),
            [first_hash, before_hash, after_hash]
        );
    }

    // A `Private`-origin transaction has `propagate == false` regardless of config and must
    // never be re-announced by the rebroadcast task, even though that origin is reportedly not
    // reachable on this node today.
    #[tokio::test]
    async fn collect_pending_txs_excludes_private() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);

        let external = funded_tx(&provider, 0);
        let external_hash = *external.hash();
        let private = funded_tx(&provider, 0);
        assert_ne!(external.sender(), private.sender(), "independent nonces");

        pool.add_transaction(TransactionOrigin::External, external)
            .await
            .unwrap();
        pool.add_transaction(TransactionOrigin::Private, private)
            .await
            .unwrap();

        let mut cursor = None;
        let txs = collect_pending_txs(&pool, &mut cursor);
        assert_eq!(txs.len(), 1, "private transaction must be filtered out");
        assert_eq!(*txs[0].tx_hash(), external_hash);
        let previous_cursor = cursor;
        pool.remove_transaction(external_hash).unwrap();
        assert!(collect_pending_txs(&pool, &mut cursor).is_empty());
        assert_eq!(cursor, previous_cursor);
    }

    // With `--txpool.no-local-transactions-propagation` (modelled by
    // `propagate_local_transactions = false`), a local transaction carries `propagate == false`
    // and must not be rebroadcast, while external traffic in the same pool is unaffected.
    #[tokio::test]
    async fn collect_pending_txs_excludes_local_when_propagation_disabled() {
        let provider = MockEthProvider::default();
        let local_config = LocalTransactionConfig {
            propagate_local_transactions: false,
            ..Default::default()
        };
        let pool = create_test_pool_with_local_config(&provider, local_config);

        let local = funded_tx(&provider, 0);
        let external = funded_tx(&provider, 0);
        let external_hash = *external.hash();
        assert_ne!(local.sender(), external.sender(), "independent nonces");

        pool.add_transaction(TransactionOrigin::Local, local)
            .await
            .unwrap();
        pool.add_transaction(TransactionOrigin::External, external)
            .await
            .unwrap();

        let txs = collect_pending_txs(&pool, &mut None);
        assert_eq!(
            txs.len(),
            1,
            "non-propagatable local transaction must be filtered out"
        );
        assert_eq!(*txs[0].tx_hash(), external_hash);
    }

    // Regression guard: with propagation at its default (on), a local transaction is still
    // propagatable and must be rebroadcast.
    #[tokio::test]
    async fn collect_pending_txs_includes_local_by_default() {
        let provider = MockEthProvider::default();
        let pool = create_test_pool(&provider);

        let local = funded_tx(&provider, 0);
        let local_hash = *local.hash();
        pool.add_transaction(TransactionOrigin::Local, local)
            .await
            .unwrap();

        let txs = collect_pending_txs(&pool, &mut None);
        assert_eq!(txs.len(), 1);
        assert_eq!(*txs[0].tx_hash(), local_hash);
    }
}

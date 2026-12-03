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

//! Gathering the two telemetry data shapes from the node.
//!
//! Per-height DB records are read straight from the consensus DB. That keeps the
//! sender off the `AppRequest` channel for the hot path, so telemetry can neither
//! be rejected with `AppRequestError::Full` nor add queueing pressure to consensus
//! for every height. redb permits concurrent readers and all store I/O runs on
//! `spawn_blocking`.
//!
//! API records are not persisted per height: consensus/network dumps
//! come from actors, `/status` via `AppRequest`, and `/metrics` via a local
//! HTTP scrape. The once-per-process config snapshot lives on the sender.

mod api;
mod db;

use async_trait::async_trait;
use reqwest::Client;
use tokio::sync::watch;

use arc_consensus_db::{HeightRangePage, RangeQueryResult, Store};
use arc_consensus_types::{Address, Height, ValidatorSet};

use crate::request::TxAppReq;
use crate::rpc::types::{TxConsensusReq, TxNetworkReq};
use crate::state::StatusSnapshot;

use super::bundle::{RecordCategory, TelemetryRecord};

/// Why the delivery cursor is jumping over permanently unavailable heights.
///
/// Single taxonomy for both the sender's proactive window jump and collector
/// leading-skip races. Warn + metric + persist live only in the sender.
///
/// **Not a gap reason:** a `Complete` certificate row with `proposer: None`
/// (pre-v0.6.0 decode compatibility) is unsupported telemetry input and
/// becomes [`CollectError::CommitUnreadable`] — it is never mapped to
/// [`GapReason::Unreadable`] or a leading [`DbBatch::Skip`]. Fresh cursors
/// start at the retained window head, so this is latent on supported networks.
///
/// All gap skips go through the sender's `advance_past_unavailable`
/// (warn + gap metric + persist), including oversize single-height drops.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum GapReason {
    /// Heights below the served certificate window.
    ///
    /// `cursor` / `earliest_retained` are set on the sender's proactive window
    /// jump; both are `None` on collector leading-skip race safety nets.
    Pruned {
        cursor: Option<Height>,
        earliest_retained: Option<Height>,
    },
    /// Leading unreadable/corrupt commit rows at the cursor (`Unavailable`).
    Unreadable,
    /// Single-height DB batch still exceeds `max_bundle_bytes` after shrink.
    Oversize,
}

/// Live API-sourced record kinds (config snapshot is handled by the sender).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ApiRecordKind {
    Consensus,
    Network,
    Status,
    Metrics,
}

impl ApiRecordKind {
    pub(crate) const ALL: [Self; 4] = [Self::Consensus, Self::Network, Self::Status, Self::Metrics];

    pub(crate) fn category(self) -> RecordCategory {
        match self {
            Self::Consensus => RecordCategory::ConsensusState,
            Self::Network => RecordCategory::NetworkState,
            Self::Status => RecordCategory::Status,
            Self::Metrics => RecordCategory::Metrics,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        self.category().as_str()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CollectError {
    #[error("failed to read the consensus database: {0}")]
    Store(#[source] Box<arc_consensus_db::StoreError>),

    #[error("failed to encode a telemetry record: {0}")]
    Encode(#[from] serde_json::Error),

    #[error("API record unavailable")]
    ApiUnavailable,

    /// Commit read failed and is not a leading run we can skip past.
    #[error("commit certificates unreadable")]
    CommitUnreadable,

    /// A range read that must cover its whole request came back paged.
    #[error("range read stopped short at height {0}")]
    RangeTruncated(Height),
}

impl From<arc_consensus_db::StoreError> for CollectError {
    fn from(err: arc_consensus_db::StoreError) -> Self {
        Self::Store(Box::new(err))
    }
}

/// The inclusive range of certificate heights this node serves to telemetry.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct HeightWindow {
    pub earliest: Height,
    pub head: Height,
}

/// Outcome of a per-height DB collect for the delivery cursor.
#[derive(Debug)]
pub(crate) enum DbBatch {
    /// DB records to POST; advance the cursor to `covered_through` after ingest accepts.
    Ready {
        db_records: Vec<TelemetryRecord>,
        covered_through: Height,
    },
    /// Permanently unavailable commits at the cursor; advance without a DB POST.
    Skip { through: Height, reason: GapReason },
    /// No DB heights pending (caught up, or the store has no certificates yet).
    CaughtUp,
}

/// Everything the sender needs from the node.
///
/// Kept behind a trait so the delivery loop (cursor, backoff, HTTP) is testable
/// without a live engine or consensus actor.
#[async_trait]
pub(crate) trait TelemetryCollect: Send + Sync + 'static {
    /// The height range still available locally, or `None` when the node has not
    /// decided anything yet.
    async fn height_window(&self) -> Result<Option<HeightWindow>, CollectError>;

    /// Per-height DB records for heights `from..=from+count-1`.
    async fn db_batch(&self, from: Height, count: u64) -> Result<DbBatch, CollectError>;

    /// A live API record of `kind`, anchored at `height`.
    async fn api_record(
        &self,
        kind: ApiRecordKind,
        height: Height,
    ) -> Result<TelemetryRecord, CollectError>;

    /// Whether `address` is in the current validator set.
    async fn in_current_valset(&self, address: Address) -> Result<bool, CollectError>;
}

/// Unwrap a sparse DB range read: only `Complete` yields rows; anything else
/// (missing range, unavailable) is treated as an empty contribution so the
/// acknowledgeable commit range is not blocked by optional categories.
fn complete_sparse_items<T>(result: Option<RangeQueryResult<T>>) -> Vec<T> {
    match result {
        Some(RangeQueryResult::Complete(items)) => items,
        _ => Vec::new(),
    }
}

/// Unwrap a page that must cover the whole range it was asked for.
///
/// Telemetry advances a durable cursor by the count it requested, so heights a
/// short page left out would never be collected again. Callers pass an
/// unbounded budget; a cursor here means that contract broke.
pub(super) fn whole_range<T>(
    page: Option<HeightRangePage<T>>,
) -> Result<Option<RangeQueryResult<T>>, CollectError> {
    match page.map(HeightRangePage::into_parts) {
        None => Ok(None),
        Some((_, Some(height))) => Err(CollectError::RangeTruncated(height)),
        Some((result, None)) => Ok(Some(result)),
    }
}

/// Map a sparse DB range into telemetry records.
///
/// Optional categories share this pipeline: range read → complete-or-empty →
/// optional filter → encode. Commit certificates stay separate because an
/// incomplete range must block acknowledgment rather than contribute nothing.
fn sparse_db_records<T, F, P>(
    result: Option<RangeQueryResult<T>>,
    mut keep: P,
    encode: F,
) -> Result<Vec<TelemetryRecord>, CollectError>
where
    P: FnMut(&T) -> bool,
    F: FnMut(T) -> Result<TelemetryRecord, CollectError>,
{
    complete_sparse_items(result)
        .into_iter()
        .filter(|item| keep(item))
        .map(encode)
        .collect()
}

pub(crate) struct NodeCollector {
    pub(super) store: Store,
    pub(super) tx_consensus_req: TxConsensusReq,
    pub(super) tx_network_req: TxNetworkReq,
    pub(super) tx_app_req: TxAppReq,
    pub(super) status_rx: watch::Receiver<StatusSnapshot>,
    pub(super) metrics_url: String,
    pub(super) http: Client,
}

impl NodeCollector {
    pub(crate) fn from_deps(deps: &super::TelemetryDeps, http: Client) -> Self {
        Self {
            store: deps.store.clone(),
            tx_consensus_req: deps.tx_consensus_req.clone(),
            tx_network_req: deps.tx_network_req.clone(),
            tx_app_req: deps.tx_app_req.clone(),
            status_rx: deps.status_rx.clone(),
            metrics_url: super::metrics_scrape_url(deps.metrics_listen_addr),
            http,
        }
    }
}

#[async_trait]
impl TelemetryCollect for NodeCollector {
    async fn height_window(&self) -> Result<Option<HeightWindow>, CollectError> {
        let (earliest, head) =
            tokio::try_join!(self.store.history_min_height(), self.store.max_height())?;

        Ok(match (earliest, head) {
            (Some(earliest), Some(head)) => Some(HeightWindow { earliest, head }),
            _ => None,
        })
    }

    async fn db_batch(&self, from: Height, count: u64) -> Result<DbBatch, CollectError> {
        let (mut db_records, covered_through) = match self.commit_records(from, count).await? {
            DbBatch::Ready {
                db_records,
                covered_through,
            } => (db_records, covered_through),
            skipped @ DbBatch::Skip { .. } => return Ok(skipped),
            DbBatch::CaughtUp => return Ok(DbBatch::CaughtUp),
        };

        let sparse_count = covered_through
            .as_u64()
            .saturating_sub(from.as_u64())
            .saturating_add(1);

        let (misbehavior, proposal_monitor, invalid_payloads) = tokio::try_join!(
            self.misbehavior_records(from, sparse_count),
            self.proposal_monitor_records(from, sparse_count),
            self.invalid_payload_records(from, sparse_count),
        )?;
        db_records.extend(misbehavior);
        db_records.extend(proposal_monitor);
        db_records.extend(invalid_payloads);

        Ok(DbBatch::Ready {
            db_records,
            covered_through,
        })
    }

    async fn api_record(
        &self,
        kind: ApiRecordKind,
        height: Height,
    ) -> Result<TelemetryRecord, CollectError> {
        match kind {
            ApiRecordKind::Consensus => self.consensus_state_record(height).await,
            ApiRecordKind::Network => self.network_state_record(height).await,
            ApiRecordKind::Status => self.status_record(height).await,
            ApiRecordKind::Metrics => self.metrics_record(height).await,
        }
    }

    async fn in_current_valset(&self, address: Address) -> Result<bool, CollectError> {
        membership_in_validator_set(&self.status_rx.borrow().validator_set, &address)
    }
}

/// Local ValSet membership for telemetry pause/resume.
///
/// An empty set means consensus has not published membership yet
/// ([`crate::state::State`] starts with [`ValidatorSet::default()`]); that is
/// unknown, not "removed", and must fail open so a slow `ConsensusReady` cannot
/// latch `LeftValSet` and discard the durable Type-1 cursor on rejoin.
fn membership_in_validator_set(
    validator_set: &ValidatorSet,
    address: &Address,
) -> Result<bool, CollectError> {
    if validator_set.is_empty() {
        return Err(CollectError::ApiUnavailable);
    }
    Ok(validator_set.get_by_address(address).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_consensus_db::{DbMetrics, DbUpgrade, RangeQueryResult, CERTIFICATES_TABLE};
    use arc_consensus_types::evidence::StoredMisbehaviorEvidence;
    use arc_consensus_types::signing::PublicKey;
    use arc_consensus_types::{Height, Round, Validator, ValidatorSet};
    use arc_signer::local::PrivateKey;
    use bytesize::ByteSize;
    use rand::rngs::OsRng;
    use std::time::Duration;
    use tempfile::tempdir;

    use crate::utils::sync_state::SyncState;

    /// Telemetry advances its cursor by the count it asked for, so a short page
    /// must fail loudly rather than silently drop the heights it left out.
    #[test]
    fn whole_range_rejects_a_short_page() {
        let page = Some(HeightRangePage::new(
            RangeQueryResult::Complete(vec![StoredMisbehaviorEvidence::empty(Height::new(1))]),
            Some(Height::new(2)),
        ));

        let err = whole_range(page).expect_err("a short page must not pass");
        assert!(matches!(err, CollectError::RangeTruncated(h) if h == Height::new(2)));
    }

    #[test]
    fn whole_range_passes_a_page_covering_its_range() {
        let page = Some(HeightRangePage::new(
            RangeQueryResult::Complete(vec![StoredMisbehaviorEvidence::empty(Height::new(1))]),
            None,
        ));

        let items = complete_sparse_items(whole_range(page).expect("full page passes"));
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn whole_range_passes_an_empty_store_through() {
        let page: Option<HeightRangePage<StoredMisbehaviorEvidence>> = None;
        assert!(whole_range(page)
            .expect("no rows is not a failure")
            .is_none());
    }

    #[test]
    fn sparse_db_omits_empty_misbehavior_rows() {
        let result = Some(RangeQueryResult::Complete(vec![
            StoredMisbehaviorEvidence::empty(Height::new(1)),
            StoredMisbehaviorEvidence::empty(Height::new(2)),
        ]));

        let kept: Vec<_> = complete_sparse_items(result)
            .into_iter()
            .filter(|evidence| !evidence.is_empty())
            .collect();

        assert!(
            kept.is_empty(),
            "empty misbehavior placeholders must not ship"
        );
    }

    #[tokio::test]
    async fn height_window_starts_at_served_history_floor() {
        let dir = tempdir().expect("create temporary directory");
        let path = dir.path().join("store.db");
        {
            let db = redb::Database::builder()
                .create(&path)
                .expect("create database");
            let tx = db.begin_write().expect("begin write transaction");
            {
                let mut certificates = tx
                    .open_table(CERTIFICATES_TABLE)
                    .expect("open certificates table");
                certificates
                    .insert(Height::new(1), vec![1])
                    .expect("insert first certificate");
                certificates
                    .insert(Height::new(20), vec![20])
                    .expect("insert head certificate");
            }
            tx.commit().expect("commit certificates");
        }

        let store = Store::open(
            path,
            DbMetrics::default(),
            DbUpgrade::Skip,
            ByteSize::mib(64),
        )
        .await
        .expect("open store");
        store
            .advance_history_min_height(Height::new(10))
            .await
            .expect("advance history floor");

        let (tx_consensus_req, _rx_consensus_req) = tokio::sync::mpsc::channel(1);
        let (tx_network_req, _rx_network_req) = tokio::sync::mpsc::channel(1);
        let (tx_app_req, _rx_app_req) = tokio::sync::mpsc::channel(1);
        let (public_key, address) = keypair();
        let (_status_tx, status_rx) = watch::channel(StatusSnapshot {
            height: Height::new(20),
            round: Round::new(0),
            proposer: None,
            address,
            public_key,
            previous_block: None,
            validator_set: ValidatorSet::new(vec![Validator::new(public_key, 1)]),
            sync_state: SyncState::InSync,
            sync_catch_up_threshold: Duration::from_millis(1500),
            block_schedule: None,
        });
        let collector = NodeCollector {
            store,
            tx_consensus_req,
            tx_network_req,
            tx_app_req,
            status_rx,
            metrics_url: String::new(),
            http: Client::new(),
        };

        assert_eq!(
            collector.height_window().await.expect("read height window"),
            Some(HeightWindow {
                earliest: Height::new(10),
                head: Height::new(20),
            })
        );
    }

    fn keypair() -> (PublicKey, Address) {
        let sk = PrivateKey::generate(OsRng);
        let pk = sk.public_key();
        let address = Address::from_public_key(&pk);
        (pk, address)
    }

    #[test]
    fn empty_validator_set_is_membership_unavailable() {
        let (_, address) = keypair();
        let err = membership_in_validator_set(&ValidatorSet::default(), &address)
            .expect_err("empty set must not read as left-ValSet");
        assert!(matches!(err, CollectError::ApiUnavailable));
    }

    #[test]
    fn membership_true_when_address_in_set() {
        let (pk, address) = keypair();
        let set = ValidatorSet::new(vec![Validator::new(pk, 1)]);
        assert!(membership_in_validator_set(&set, &address).unwrap());
    }

    #[test]
    fn membership_false_when_address_absent() {
        let (pk, _) = keypair();
        let (_, other) = keypair();
        let set = ValidatorSet::new(vec![Validator::new(pk, 1)]);
        assert!(!membership_in_validator_set(&set, &other).unwrap());
    }
}

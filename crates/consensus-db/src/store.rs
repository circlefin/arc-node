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

use std::collections::BTreeMap;
use std::mem::size_of;
use std::ops::{Range, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::invalid_payloads::InvalidPayload;

use bytesize::ByteSize;
use redb::{ReadableTable, ReadableTableMetadata, TableHandle, WriteTransaction};
use thiserror::Error;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use arc_consensus_types::evidence::StoredMisbehaviorEvidence;
use arc_consensus_types::{
    Address, ArcContext, BlockHash, CommitCertificateType, Height, ProposalParts,
    StoredCommitCertificate,
};
use malachitebft_app_channel::app::types::core::{CommitCertificate, Round};
use malachitebft_core_types::Height as _;
use malachitebft_proto::Error as ProtoError;

use crate::decoder::{
    decode_block, decode_certificate, decode_decided_payload, decode_invalid_payloads,
    decode_misbehavior_evidence, decode_proposal_monitor_data, decode_proposal_parts, DecodeError,
};
use crate::encoder::{
    encode_block, encode_certificate, encode_decided_payload, encode_invalid_payloads,
    encode_misbehavior_evidence, encode_proposal_monitor_data, encode_proposal_parts,
};
use crate::invalid_payloads::StoredInvalidPayloads;
use crate::keys::{HeightKey, PendingPartsKey, PendingPartsRowKey, UndecidedBlockKey};
use crate::metrics::DbMetrics;
use crate::migrations::FormatConflict;
use arc_consensus_types::block::{BlockHashMismatch, ConsensusBlock, DecidedBlock};
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::proposal_monitor::ProposalMonitor;

/// Store error.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("Database error: {0}")]
    Database(#[from] redb::DatabaseError),

    #[error("Database upgrade error: {0}")]
    Upgrade(#[from] redb::UpgradeError),

    #[error("Storage error: {0}")]
    Storage(#[from] redb::StorageError),

    #[error("Table error: {0}")]
    Table(#[from] redb::TableError),

    #[error("Commit error: {0}")]
    Commit(#[from] redb::CommitError),

    #[error("Transaction error: {0}")]
    Transaction(#[from] redb::TransactionError),

    #[error("Failed to encode/decode Protobuf: {0}")]
    Protobuf(#[from] ProtoError),

    #[error("Failed to decode: {0}")]
    Decode(#[from] DecodeError),

    #[error("Inconsistent decided block: {0}")]
    BlockHashMismatch(#[from] BlockHashMismatch),

    #[error("Failed to join on task: {0}")]
    TaskJoin(#[from] tokio::task::JoinError),

    #[error("Migration error: {0}")]
    Migration(String),

    #[error(
        "Migration error: {migrator}: record at {location} is {conflict}; \
         the database cannot be upgraded automatically and needs manual recovery"
    )]
    UnclassifiableRecord {
        migrator: String,
        location: String,
        #[source]
        conflict: FormatConflict,
    },

    #[error("Refusing to overwrite the decided block at height {height}: {detail}")]
    ConflictingDecidedBlock { height: Height, detail: String },

    #[error("Failed to migrate {table} row at height {height}: {source}")]
    MigrateRow {
        table: String,
        height: Height,
        #[source]
        source: Box<StoreError>,
    },

    #[error("Failed to migrate {table} row {key}: {source}")]
    MigrateRowKey {
        table: String,
        key: String,
        #[source]
        source: Box<StoreError>,
    },

    #[error("{0}")]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl StoreError {
    pub fn other<E>(error: E) -> Self
    where
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        StoreError::Other(error.into())
    }
}

/// Decide whether a decided block already stored at `height` is the same
/// decision being stored again, in which case the write is a no-op.
///
/// Payloads are compared decoded rather than as rows: a row written by an
/// earlier release leads with an older version byte, so equal blocks can have
/// unequal bytes. The round is not compared: the same value can be committed in
/// more than one round, and the stored certificate is kept.
fn check_decided_block_matches(
    height: Height,
    stored_payload: &ArcPayload,
    new_payload: &ArcPayload,
    stored_certificate: Option<&CommitCertificate<ArcContext>>,
    new_certificate: &CommitCertificate<ArcContext>,
) -> Result<(), StoreError> {
    let conflict = |detail: String| StoreError::ConflictingDecidedBlock { height, detail };

    if stored_payload != new_payload {
        return Err(conflict(
            "a different execution payload is already stored for this height".to_string(),
        ));
    }

    let Some(stored) = stored_certificate else {
        return Err(conflict(
            "a payload is stored for this height but its certificate is missing".to_string(),
        ));
    };

    if stored.value_id != new_certificate.value_id {
        return Err(conflict(format!(
            "the stored certificate commits to value {}, not {}",
            stored.value_id, new_certificate.value_id
        )));
    }

    Ok(())
}

/// Why one or more heights in a range read from the RPC APIs could not be served.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RangeFailureReason {
    /// The height is above the latest decided height.
    AboveCurrentHead,
    /// The height is below the earliest certificate still on disk.
    Pruned,
    /// The height is below the floor this node serves: inside a gap left by pipeline
    /// sync, or history below the floor that the node no longer advertises.
    BelowHistoryFloor,
    /// The height is within the available window but was never recorded.
    NotRecorded,
    /// The record is missing or undecodable within the available window.
    Internal,
}

/// Result of a multi-height read resolved against one database snapshot.
#[derive(Debug, PartialEq, Eq)]
pub enum RangeQueryResult<T> {
    /// Every height produced an item, in ascending height order.
    Complete(Vec<T>),
    /// One or more heights failed.
    Unavailable {
        /// Failure class of the lowest failed height.
        reason: RangeFailureReason,
        /// All failed heights in the requested range, in ascending order.
        ///
        /// `reason` is the class of the lowest failed height. Later heights
        /// may have a different class; they are still listed so a client can
        /// retry or skip the full unavailable set.
        failed_heights: Vec<Height>,
    },
}

/// A bounded page of per-height records across a range of heights.
///
/// Built only through [`HeightRangePage::new`], so a page reporting an
/// unavailable range can never also carry a cursor to resume from.
#[derive(Debug, PartialEq, Eq)]
pub struct HeightRangePage<T> {
    result: RangeQueryResult<T>,
    next: Option<Height>,
}

impl<T> HeightRangePage<T> {
    /// Pair a result with the height a budget stopped it at, dropping that
    /// height if the range turned out to be unavailable.
    pub fn new(result: RangeQueryResult<T>, next: Option<Height>) -> Self {
        let next = match &result {
            RangeQueryResult::Complete(_) => next,
            RangeQueryResult::Unavailable { .. } => None,
        };
        Self { result, next }
    }

    /// First height the page did not cover, if a budget stopped it short.
    pub fn next(&self) -> Option<Height> {
        self.next
    }

    pub fn into_parts(self) -> (RangeQueryResult<T>, Option<Height>) {
        (self.result, self.next)
    }
}

/// Size at which a range query splits its response into pages.
///
/// Bounds the row bytes decoded and the records held in memory. It counts
/// stored bytes, not the JSON that comes back: base64 signatures and hex
/// addresses make the serialized response larger. Heights past it are reached
/// through the page cursor.
///
/// A page always carries at least one height, so a row larger than this is
/// still served, alone, and the cursor always advances.
pub const MAX_RANGE_QUERY_BYTES: usize = 4 * 1024 * 1024;

fn inclusive_range_end(from: Height, count: u64) -> Result<u64, StoreError> {
    count
        .checked_sub(1)
        .and_then(|offset| from.as_u64().checked_add(offset))
        .ok_or_else(|| {
            StoreError::other(format!("invalid height range: from={from}, count={count}"))
        })
}

/// Certificate-table bounds for the retained height window in `tx`.
fn certificate_height_window(
    tx: &redb::ReadTransaction,
) -> Result<Option<(Height, Height)>, StoreError> {
    // Opening CERTIFICATES_TABLE to know the height window because other tables are sparse.
    let certs = tx.open_table(CERTIFICATES_TABLE)?;
    match (certs.first()?, certs.last()?) {
        (Some((first, _)), Some((last, _))) => Ok(Some((first.value(), last.value()))),
        _ => Ok(None),
    }
}

/// Why `height` falls outside the window `[earliest, head]`, or `None` when it falls inside.
///
/// `earliest` is the floor this node serves, which can sit above `stored_first`, the first row
/// on disk: pipeline sync leaves a permanent gap above the old history. Below `stored_first` the
/// record is gone; between the two it may still exist but is no longer part of the served history.
fn height_outside_window_reason(
    height: Height,
    stored_first: Height,
    earliest: Height,
    head: Height,
) -> Option<RangeFailureReason> {
    if height < stored_first {
        Some(RangeFailureReason::Pruned)
    } else if height < earliest {
        Some(RangeFailureReason::BelowHistoryFloor)
    } else if height > head {
        Some(RangeFailureReason::AboveCurrentHead)
    } else {
        None
    }
}

fn finish_range_query<T>(
    items: Vec<T>,
    failures: Vec<(Height, RangeFailureReason)>,
) -> RangeQueryResult<T> {
    match failures.first() {
        None => RangeQueryResult::Complete(items),
        Some(&(_, reason)) => RangeQueryResult::Unavailable {
            reason,
            failed_heights: failures.into_iter().map(|(height, _)| height).collect(),
        },
    }
}

/// Per-table deletion counts from a rollback operation.
#[derive(Debug, Default)]
pub struct RollbackReport {
    pub certificates: usize,
    pub decided_blocks: usize,
    pub invalid_payloads: usize,
    pub misbehavior_evidence: usize,
    pub proposal_monitor_data: usize,
    pub undecided_blocks: usize,
    pub pending_proposal_parts: usize,
}

/// Number of heights deleted per write transaction during rollback.
pub const ROLLBACK_BATCH_SIZE: u64 = 1000;

/// Roll back all consensus tables to `target_height`, removing entries above it.
///
/// The walk starts at the highest height stored in any rolled-back table, not
/// only the certificate tip, so rows written ahead of the latest certificate
/// are removed too. Tables that were never created stay absent.
///
/// When `dry_run` is true, entries are counted but each batch transaction is
/// aborted so the database remains unchanged.
///
/// Deletions are batched in chunks of [`ROLLBACK_BATCH_SIZE`] heights. Each
/// batch is a single write transaction across the rolled-back tables, so a
/// crash mid-rollback leaves the database consistent at some intermediate
/// height.
///
/// Operates directly on a `redb::Database` so CLI commands can call it without
/// constructing a full `Store`.
pub fn rollback_to_height(
    db: &redb::Database,
    target_height: Height,
    dry_run: bool,
) -> Result<RollbackReport, StoreError> {
    rollback_to_height_inner(db, target_height, ROLLBACK_BATCH_SIZE, dry_run, || true)
}

fn rollback_to_height_inner(
    db: &redb::Database,
    target_height: Height,
    batch_size: u64,
    dry_run: bool,
    mut continue_after_batch: impl FnMut() -> bool,
) -> Result<RollbackReport, StoreError> {
    assert!(batch_size > 0, "batch_size must be > 0");

    let mut report = RollbackReport::default();

    // `target + 1` overflows at the top of the height space, so nothing can lie above it.
    let Some(stop) = target_height.as_u64().checked_add(1).map(Height::new) else {
        return Ok(report);
    };

    let Some(current_height) = highest_stored_height(db)? else {
        return Ok(report);
    };

    if current_height <= target_height {
        return Ok(report);
    }

    // Work from the tip downward so a crash leaves a contiguous prefix, not a gap.
    let mut range_high = current_height.increment();
    while range_high != stop {
        let range_low = range_high.saturating_sub(batch_size).max(stop);
        let height_range = range_low..range_high;
        let composite_range = composite_height_range(height_range.clone());

        info!(
            batch_start = %range_low,
            batch_end = %range_high,
            dry_run,
            "Rolling back height batch"
        );

        let tx = db.begin_write()?;
        let existing: Vec<String> = tx
            .list_tables()?
            .map(|handle| handle.name().to_string())
            .collect();

        // Counter order matches `HEIGHT_KEYED_TABLES` and `COMPOSITE_KEYED_TABLES`.
        retain_above_each(
            &tx,
            &existing,
            &HEIGHT_KEYED_TABLES,
            [
                &mut report.certificates,
                &mut report.decided_blocks,
                &mut report.invalid_payloads,
                &mut report.misbehavior_evidence,
                &mut report.proposal_monitor_data,
            ],
            height_range.clone(),
            dry_run,
        )?;
        retain_above_each(
            &tx,
            &existing,
            &COMPOSITE_KEYED_TABLES,
            [
                &mut report.undecided_blocks,
                &mut report.pending_proposal_parts,
            ],
            composite_range,
            dry_run,
        )?;

        // Rows still above the target sit below this window. Once that span is
        // empty, later windows would delete nothing.
        let span_clear = !height_range_occupied(&tx, &existing, stop..range_low)?;
        // The floor lands on `target + 1`, not `target`. Rows at or below the target
        // were already withheld, and `target` would serve the row kept there.
        // Certificates 1-3 with target 30 land on floor 31. The served window is
        // `[floor, head]`, so a floor above the head serves nothing until catch-up.
        let lowered_floor = if dry_run || !span_clear {
            None
        } else {
            lower_history_min_height(&tx, target_height)?
        };

        if dry_run {
            tx.abort()?;
        } else {
            tx.commit()?;
        }

        info!(
            updated_head = range_low.as_u64().saturating_sub(1),
            dry_run, "Batch committed"
        );

        if let Some(floor) = lowered_floor {
            info!(
                %floor,
                dry_run,
                "Lowered certificate history floor to just above the rollback target"
            );
        }

        let keep_going = continue_after_batch();
        if span_clear || !keep_going {
            break;
        }
        range_high = range_low;
    }

    Ok(report)
}

/// True when any rolled-back table that already exists still holds a row in
/// `height_range`. Skips tables that were never created so the check does not
/// create them.
fn height_range_occupied(
    tx: &WriteTransaction,
    existing: &[String],
    height_range: Range<Height>,
) -> Result<bool, StoreError> {
    if height_range.is_empty() {
        return Ok(false);
    }

    let composite = composite_height_range(height_range.clone());

    for definition in HEIGHT_KEYED_TABLES {
        if table_range_occupied(tx, existing, definition, height_range.clone())? {
            return Ok(true);
        }
    }
    for definition in COMPOSITE_KEYED_TABLES {
        if table_range_occupied(tx, existing, definition, composite.clone())? {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Every composite key whose height lies in `heights`.
///
/// `Round::Nil` serializes to -1 and `BlockHash::ZERO` is all zeros, so the
/// exclusive end at the next height captures every round and hash.
fn composite_height_range(heights: Range<Height>) -> Range<(Height, Round, BlockHash)> {
    (heights.start, Round::Nil, BlockHash::ZERO)..(heights.end, Round::Nil, BlockHash::ZERO)
}

/// True when `definition` already exists and holds a row in `range`.
fn table_range_occupied<'a, K, V, KR>(
    tx: &'a WriteTransaction,
    existing: &[String],
    definition: redb::TableDefinition<'static, K, V>,
    range: impl RangeBounds<KR> + 'a,
) -> Result<bool, StoreError>
where
    K: redb::Key + 'static,
    V: redb::Value + 'static,
    KR: std::borrow::Borrow<<K as redb::Value>::SelfType<'a>> + 'a,
{
    if !table_present(existing, definition) {
        return Ok(false);
    }
    let table = tx.open_table(definition)?;
    Ok(table.range(range)?.next().transpose()?.is_some())
}

fn table_present(existing: &[String], definition: impl TableHandle) -> bool {
    existing.iter().any(|name| name == definition.name())
}

/// Delete every row in `range` from `definition` when that table already exists.
///
/// `open_table` on a write transaction creates a missing table, so the caller
/// passes the names from `list_tables` and this skips a table that was never
/// created. A dry run counts the row and keeps it.
fn retain_above<'a, K, V, KR>(
    tx: &'a redb::WriteTransaction,
    existing: &[String],
    definition: redb::TableDefinition<'static, K, V>,
    range: impl RangeBounds<KR> + 'a,
    dry_run: bool,
    removed: &mut usize,
) -> Result<(), StoreError>
where
    K: redb::Key + 'static,
    V: redb::Value + 'static,
    KR: std::borrow::Borrow<<K as redb::Value>::SelfType<'a>> + 'a,
{
    if !table_present(existing, definition) {
        return Ok(());
    }
    let mut table = tx.open_table(definition)?;
    table.retain_in(range, |_, _| {
        *removed = removed.saturating_add(1);
        dry_run
    })?;
    Ok(())
}

/// Apply [`retain_above`] to each table, recording the removed count in the
/// parallel counter. Both arrays share length `N`, so a new table without a
/// counter fails to compile.
fn retain_above_each<'a, const N: usize, K, V, KR>(
    tx: &'a redb::WriteTransaction,
    existing: &[String],
    tables: &[redb::TableDefinition<'static, K, V>; N],
    counters: [&mut usize; N],
    range: impl RangeBounds<KR> + Clone + 'a,
    dry_run: bool,
) -> Result<(), StoreError>
where
    K: redb::Key + 'static,
    V: redb::Value + 'static,
    KR: std::borrow::Borrow<<K as redb::Value>::SelfType<'a>> + 'a,
{
    for (definition, removed) in tables.iter().copied().zip(counters) {
        retain_above(tx, existing, definition, range.clone(), dry_run, removed)?;
    }
    Ok(())
}

/// A table that was never created holds no rows.
fn open_read_table<K, V>(
    tx: &redb::ReadTransaction,
    definition: redb::TableDefinition<K, V>,
) -> Result<Option<redb::ReadOnlyTable<K, V>>, StoreError>
where
    K: redb::Key + 'static,
    V: redb::Value + 'static,
{
    match tx.open_table(definition) {
        Ok(table) => Ok(Some(table)),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn raise_highest(highest: &mut Option<Height>, candidate: Height) {
    if highest.is_none_or(|current| candidate > current) {
        *highest = Some(candidate);
    }
}

fn note_table_tip<K, V>(
    tx: &redb::ReadTransaction,
    definition: redb::TableDefinition<K, V>,
    highest: &mut Option<Height>,
    height_of: impl for<'a> FnOnce(<K as redb::Value>::SelfType<'a>) -> Height,
) -> Result<(), StoreError>
where
    K: redb::Key + 'static,
    V: redb::Value + 'static,
{
    let Some(table) = open_read_table(tx, definition)? else {
        return Ok(());
    };
    if let Some((key, _)) = table.last()? {
        raise_highest(highest, height_of(key.value()));
    }
    Ok(())
}

/// Highest height present in any table [`rollback_to_height`] deletes from.
pub fn highest_stored_height(db: &redb::Database) -> Result<Option<Height>, StoreError> {
    let tx = db.begin_read()?;
    let mut highest = None;

    for definition in HEIGHT_KEYED_TABLES {
        note_table_tip(&tx, definition, &mut highest, |height| height)?;
    }
    for definition in COMPOSITE_KEYED_TABLES {
        note_table_tip(&tx, definition, &mut highest, |(height, _, _)| height)?;
    }

    Ok(highest)
}

/// Lower the recorded history floor to `target_height + 1` when it sits above, and report the
/// new floor. The caller owns the commit, so the floor moves in the same write as the rows it
/// described. Rollback is the only caller, because the floor never falls on its own.
///
/// The floor stops at `target_height + 1`, not at the surviving tip, so the rows below stay
/// withheld. Consensus refills from `tip + 1`, which is no higher, so the floor cannot
/// over-advertise.
fn lower_history_min_height(
    tx: &redb::WriteTransaction,
    target_height: Height,
) -> Result<Option<Height>, StoreError> {
    let floor = target_height.increment();

    let mut metadata = tx.open_table(HISTORY_METADATA_TABLE)?;
    let current = metadata
        .get(MIN_HISTORY_HEIGHT_KEY)?
        .map(|height| height.value());

    if current.is_none_or(|current| current <= floor) {
        return Ok(None);
    }

    metadata.insert(MIN_HISTORY_HEIGHT_KEY, floor)?;

    Ok(Some(floor))
}

pub const CERTIFICATES_TABLE: redb::TableDefinition<HeightKey, Vec<u8>> =
    redb::TableDefinition::new("certificates");

const HISTORY_METADATA_TABLE: redb::TableDefinition<&str, HeightKey> =
    redb::TableDefinition::new("history_metadata");
const MIN_HISTORY_HEIGHT_KEY: &str = "min_history_height";

pub const DECIDED_BLOCKS_TABLE: redb::TableDefinition<HeightKey, Vec<u8>> =
    redb::TableDefinition::new("decided_blocks");

pub const UNDECIDED_BLOCKS_TABLE: redb::TableDefinition<UndecidedBlockKey, Vec<u8>> =
    redb::TableDefinition::new("undecided_blocks");

pub const PENDING_PROPOSAL_PARTS_TABLE: redb::TableDefinition<PendingPartsKey, Vec<u8>> =
    redb::TableDefinition::new("pending_proposal_parts");

pub const MISBEHAVIOR_EVIDENCE_TABLE: redb::TableDefinition<HeightKey, Vec<u8>> =
    redb::TableDefinition::new("misbehavior_evidence");

pub const INVALID_PAYLOADS_TABLE: redb::TableDefinition<HeightKey, Vec<u8>> =
    redb::TableDefinition::new("invalid_payloads");

pub const PROPOSAL_MONITOR_DATA_TABLE: redb::TableDefinition<HeightKey, Vec<u8>> =
    redb::TableDefinition::new("proposal_monitor_data");

/// Height-keyed tables [`rollback_to_height`] deletes from.
/// [`RollbackReport`] counters follow this order.
const HEIGHT_KEYED_TABLES: [redb::TableDefinition<HeightKey, Vec<u8>>; 5] = [
    CERTIFICATES_TABLE,
    DECIDED_BLOCKS_TABLE,
    INVALID_PAYLOADS_TABLE,
    MISBEHAVIOR_EVIDENCE_TABLE,
    PROPOSAL_MONITOR_DATA_TABLE,
];

/// Composite-keyed tables [`rollback_to_height`] deletes from.
/// [`RollbackReport`] counters follow this order.
const COMPOSITE_KEYED_TABLES: [redb::TableDefinition<UndecidedBlockKey, Vec<u8>>; 2] =
    [UNDECIDED_BLOCKS_TABLE, PENDING_PROPOSAL_PARTS_TABLE];

/// Telemetry sender bookkeeping (ADR-0008). Separate from schema-migration `_metadata`.
pub const TELEMETRY_METADATA_TABLE: redb::TableDefinition<&str, u64> =
    redb::TableDefinition::new("telemetry_metadata");

const TELEMETRY_CURSOR_KEY: &str = "cursor";

#[tracing::instrument(name = "db.monitor", skip_all)]
async fn monitor_db_size(path: PathBuf, metrics: DbMetrics, interval: Duration) {
    let mut interval = tokio::time::interval(interval);

    loop {
        // NOTE: The first tick completes immediately
        interval.tick().await;

        match tokio::fs::metadata(&path).await {
            Ok(metadata) => {
                let size = metadata.len();
                metrics.set_db_size(size);
            }
            Err(e) => {
                error!("Failed to get database size: {e}");
            }
        }
    }
}

struct Db {
    db: redb::Database,
    path: PathBuf,
    metrics: DbMetrics,
}

impl Db {
    /// Number of blocks `reth` is expected to forget upon recovery in the worst case.
    const RETH_AMNESIA_HEIGHT_COUNT: u64 = 10_000;
    /// Maximum number of records to prune per invocation.
    const PRUNE_BATCH_LIMIT: usize = 300;
    /// How many heights before pruning logs info messages.
    const PRUNING_LOG_INFO_HEIGHTS: u64 = 100;

    #[tracing::instrument(name = "db", skip_all)]
    fn new(
        path: impl AsRef<Path>,
        metrics: DbMetrics,
        db_upgrade: DbUpgrade,
        cache_size: ByteSize,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref().to_owned();
        // A 0-byte file (e.g. pre-created before a crash) is not an existing database;
        // treating it as one causes needs_migration to mark it as legacy v0 and fail.
        let db_exists = path.metadata().map(|m| m.len() > 0).unwrap_or(false);

        #[allow(clippy::cast_possible_truncation)] // 32-bit targets won't have multi-GB caches
        let cache_size_bytes = cache_size.as_u64() as usize;
        let mut db = redb::Database::builder()
            .set_cache_size(cache_size_bytes)
            .set_repair_callback(|session| {
                let status = session.progress() * 100.0;
                info!("Database repair in progress: {status:.2}%");
            })
            .create(&path)?;

        info!(path = %path.display(), "Database opened");

        // Upgrade the database file format to v3 for forward compatibility with redb 3.x.
        // This is a one-time operation that makes the database file readable by redb 3.x.
        if db.upgrade()? {
            info!("Upgraded database to v3 file format");
        } else {
            debug!("Database already in v3 file format");
        }

        // Perform schema migration if needed
        let coordinator = crate::migrations::MigrationCoordinator::new(db);

        // Evaluated even when the upgrade is skipped: this touches only the metadata
        // table, and it is what records the version for a new database and refuses
        // one written by a newer binary. Skipping it would let this process open a
        // database holding records it cannot decode — the case the schema version
        // exists to catch.
        let needs_migration = coordinator.needs_migration(db_exists)?;

        if !needs_migration {
            debug!("Database schema is current");
        } else if db_upgrade == DbUpgrade::Skip {
            // Steps that read no records still advance the version, so it matches the
            // format this binary writes and an older binary refuses the database.
            if !coordinator.advance_noop_steps()? {
                warn!("Database schema is outdated but the upgrade was skipped as requested");
            }
        } else {
            info!("Database schema migration required");
            let stats = coordinator.migrate()?;

            info!(
                tables = stats.tables_migrated,
                scanned = stats.records_scanned,
                upgraded = stats.records_upgraded,
                skipped = stats.records_skipped,
                errored = stats.records_errored,
                duration = ?stats.duration,
                "Database upgrade completed successfully"
            );
        }

        // Retrieve the database from the coordinator after migration
        let db = coordinator.into_db();

        Ok(Self { db, path, metrics })
    }

    /// Spawn a background task to monitor the database size at regular intervals.
    fn spawn_monitor(&self, interval: Duration) -> JoinHandle<()> {
        tokio::task::spawn(monitor_db_size(
            self.path.clone(),
            self.metrics.clone(),
            interval,
        ))
    }

    // Metric byte counters accumulate bounded DB record sizes — overflow is not reachable.
    fn get_payload(&self, height: Height) -> Result<Option<ArcPayload>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0;

        let tx = self.db.begin_read()?;

        let table = tx.open_table(DECIDED_BLOCKS_TABLE)?;
        let payload = table.get(&height)?;
        let payload = payload
            .map(|value| {
                let bytes = value.value();
                #[allow(clippy::arithmetic_side_effects)]
                {
                    read_bytes += bytes.len();
                }
                decode_decided_payload(&bytes)
            })
            .transpose()
            .map_err(StoreError::from)?;

        self.update_read_metrics(read_bytes, size_of::<Height>(), start.elapsed());

        Ok(payload)
    }

    /// Bytes one [`Self::recorded_history_min_height`] lookup reads: the key always, the
    /// height value only when a floor is recorded. Returned as `(value, key)`.
    fn history_floor_read_cost(floor: Option<Height>) -> (usize, usize) {
        (
            floor.map_or(0, |_| size_of::<Height>()),
            MIN_HISTORY_HEIGHT_KEY.len(),
        )
    }

    /// Get the commit certificate for the given height.
    /// - height: The height to get the certificate for. If None, get the latest certificate.
    ///
    /// A height below the recorded history floor reads as absent even when the row is still
    /// on disk, so every read path answers the same question as the range APIs and as the
    /// floor advertised to peers. The latest certificate is resolved to its height first and
    /// then gated the same way, so it is withheld too while the floor sits above the tip.
    fn get_certificate(
        &self,
        height: Option<Height>,
    ) -> Result<Option<StoredCommitCertificate>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0usize;

        let tx = self.db.begin_read()?;
        let floor = Self::recorded_history_min_height(&tx)?;
        let (floor_bytes, floor_key_bytes) = Self::history_floor_read_cost(floor);
        read_bytes = read_bytes.saturating_add(floor_bytes);

        let table = tx.open_table(CERTIFICATES_TABLE)?;

        let bytes = match height {
            Some(height) if floor.is_none_or(|floor| height >= floor) => {
                table.get(&height)?.map(|v| v.value())
            }
            None => table.last()?.and_then(|(key, value)| {
                floor
                    .is_none_or(|floor| key.value() >= floor)
                    .then(|| value.value())
            }),
            _ => None,
        };

        let result = bytes
            .map(|bytes| {
                read_bytes = read_bytes.saturating_add(bytes.len());
                decode_certificate(&bytes)
            })
            .transpose()
            .map_err(StoreError::from)?;

        self.update_read_metrics(
            read_bytes,
            size_of::<Height>().saturating_add(floor_key_bytes),
            start.elapsed(),
        );

        Ok(result)
    }

    /// Get the decided block for the given height.
    fn get_decided_block(&self, height: Height) -> Result<Option<DecidedBlock>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0;

        let tx = self.db.begin_read()?;

        let payload = {
            let table = tx.open_table(DECIDED_BLOCKS_TABLE)?;
            let payload = table.get(&height)?.map(|value| value.value());
            payload
                .map(|bytes| {
                    #[allow(clippy::arithmetic_side_effects)]
                    {
                        read_bytes += bytes.len();
                    }
                    decode_decided_payload(&bytes)
                })
                .transpose()
                .map_err(StoreError::from)?
        };

        let certificate = if payload.is_some() {
            let table = tx.open_table(CERTIFICATES_TABLE)?;
            table
                .get(&height)?
                .map(|value| {
                    let bytes = value.value();
                    #[allow(clippy::arithmetic_side_effects)]
                    {
                        read_bytes += bytes.len();
                    }
                    decode_certificate(&bytes)
                })
                .transpose()
                .map_err(StoreError::from)?
        } else {
            None
        };

        self.update_read_metrics(read_bytes, size_of::<Height>(), start.elapsed());

        // Both rows come from one snapshot, so a mismatch means the two tables disagree.
        // A corrupt row surfaces as an error rather than taking down the reader.
        let decided_block = payload
            .zip(certificate)
            .map(|(execution_payload, cert)| DecidedBlock::new(execution_payload, cert.certificate))
            .transpose()?;

        Ok(decided_block)
    }

    /// Store the decided block and its certificate.
    ///
    /// A height is decided once. Re-storing the same decision is a no-op, and
    /// storing a different one is refused: overwriting would replace the
    /// payload, drop signatures a later `extend_certificate` added, and
    /// downgrade the stored certificate type.
    fn insert_decided_block(
        &self,
        decided_block: DecidedBlock,
        proposer: Address,
    ) -> Result<(), StoreError> {
        let start = Instant::now();
        let mut write_bytes = 0;

        let height = decided_block.height();
        let tx = self.db.begin_write()?;

        let block_bytes = encode_decided_payload(&decided_block.execution_payload);

        {
            let mut blocks = tx.open_table(DECIDED_BLOCKS_TABLE)?;

            if let Some(existing) = blocks.get(&height)? {
                let stored_payload = decode_decided_payload(&existing.value())?;
                drop(existing);

                let stored = {
                    let certificates = tx.open_table(CERTIFICATES_TABLE)?;
                    certificates
                        .get(&height)?
                        .map(|value| decode_certificate(&value.value()))
                        .transpose()?
                };

                check_decided_block_matches(
                    height,
                    &stored_payload,
                    &decided_block.execution_payload,
                    stored.as_ref().map(|s| &s.certificate),
                    &decided_block.certificate,
                )?;

                return Ok(());
            }

            #[allow(clippy::arithmetic_side_effects)]
            {
                write_bytes += block_bytes.len();
            }
            blocks.insert(height, block_bytes)?;
        }

        let certificate_bytes = self.insert_certificate(
            &tx,
            decided_block.certificate,
            CommitCertificateType::Minimal,
            Some(proposer),
        )?;
        #[allow(clippy::arithmetic_side_effects)]
        {
            write_bytes += certificate_bytes;
        }

        tx.commit()?;

        self.update_write_metrics(write_bytes, start.elapsed());

        Ok(())
    }

    /// Extend an existing commit certificate with additional precommit signatures collected during finalization.
    fn extend_certificate(
        &self,
        certificate: CommitCertificate<ArcContext>,
    ) -> Result<(), StoreError> {
        let height = certificate.height;
        let tx = self.db.begin_write()?;

        // Check that a certificate already exists for this height and only allow insert if it does.
        let existing = {
            let table = tx.open_table(CERTIFICATES_TABLE)?;
            let bytes = table.get(&height)?.map(|v| v.value()).ok_or_else(||
                StoreError::other(format!(
                    "Cannot extend certificate for height {height} because no existing certificate was found"
                )))?;

            decode_certificate(&bytes).map_err(|e| {
                StoreError::other(format!(
                    "Failed to decode existing certificate for height {height}: {e}"
                ))
            })?
        };

        // Check that the new certificate is a valid extension of the existing one:
        // same height, same round, same value, superset of commit signatures.

        if certificate.height != existing.certificate.height {
            return Err(StoreError::other(format!(
                "Cannot extend certificate for height {height} because existing certificate has different height {}",
                existing.certificate.height
            )));
        }

        if certificate.round != existing.certificate.round {
            return Err(StoreError::other(format!(
                "Cannot extend certificate for height {height} because existing certificate has different round {}",
                existing.certificate.round
            )));
        }

        if certificate.value_id != existing.certificate.value_id {
            return Err(StoreError::other(format!(
                "Cannot extend certificate for height {height} because existing certificate has different value_id {}",
                existing.certificate.value_id
            )));
        }

        for signature in &existing.certificate.commit_signatures {
            if !certificate.commit_signatures.contains(signature) {
                return Err(StoreError::other(format!(
                    "Cannot extend certificate for height {height} because existing \
                    commit signature from validator {} is missing in the new certificate",
                    signature.address
                )));
            }
        }

        let start = Instant::now();
        let write_bytes = self.insert_certificate(
            &tx,
            certificate,
            CommitCertificateType::Extended,
            existing.proposer,
        )?;

        tx.commit()?;

        // Measure through the commit: for redb the commit is where the durable
        // write (fsync) cost lives, and `insert_decided_block` records its write
        // the same way, so both paths feed `write_time` with the same scope.
        self.update_write_metrics(write_bytes, start.elapsed());

        Ok(())
    }

    /// Encode and insert `certificate` into the certificates table within the
    /// caller's write transaction, returning the number of bytes written.
    ///
    /// This intentionally does not record write metrics: the caller owns and
    /// commits the transaction, so it records a single write observation once
    /// the commit succeeds. That keeps a decided block (block + certificate
    /// committed together) counted as one write instead of two.
    fn insert_certificate(
        &self,
        tx: &WriteTransaction,
        certificate: CommitCertificate<ArcContext>,
        certificate_type: CommitCertificateType,
        proposer: Option<Address>,
    ) -> Result<usize, StoreError> {
        let height = certificate.height;

        let stored = StoredCommitCertificate {
            certificate,
            certificate_type,
            proposer,
        };

        let encoded_certificate = encode_certificate(&stored)?;
        let write_bytes = encoded_certificate.len();

        {
            let mut certificates = tx.open_table(CERTIFICATES_TABLE)?;
            certificates.insert(height, encoded_certificate)?;
        }

        Ok(write_bytes)
    }

    /// Store misbehavior evidence for a given height.
    fn insert_misbehavior_evidence(
        &self,
        evidence: StoredMisbehaviorEvidence,
    ) -> Result<(), StoreError> {
        let start = Instant::now();

        let height = evidence.height;
        let tx = self.db.begin_write()?;

        let encoded = encode_misbehavior_evidence(&evidence)?;
        let write_bytes = encoded.len();

        {
            let mut table = tx.open_table(MISBEHAVIOR_EVIDENCE_TABLE)?;
            table.insert(height, encoded)?;
        }

        tx.commit()?;

        self.update_write_metrics(write_bytes, start.elapsed());

        Ok(())
    }

    /// Store or update proposal monitor data for a given height.
    fn insert_proposal_monitor_data(&self, data: ProposalMonitor) -> Result<(), StoreError> {
        let start = Instant::now();

        let height = data.height;
        let tx = self.db.begin_write()?;

        let encoded = encode_proposal_monitor_data(&data)?;
        let write_bytes = encoded.len();

        {
            let mut table = tx.open_table(PROPOSAL_MONITOR_DATA_TABLE)?;
            table.insert(height, encoded)?;
        }

        tx.commit()?;

        self.update_write_metrics(write_bytes, start.elapsed());

        Ok(())
    }

    /// Get proposal monitor data for the given height.
    /// - height: The height to get the data for. If None, get the latest.
    ///
    /// A height below the history floor reads as absent even when the row is still on disk,
    /// matching the range reader and the other single-height getters.
    fn get_proposal_monitor_data(
        &self,
        height: Option<Height>,
    ) -> Result<Option<ProposalMonitor>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0usize;

        let tx = self.db.begin_read()?;
        let floor = Self::recorded_history_min_height(&tx)?;
        let (floor_bytes, floor_key_bytes) = Self::history_floor_read_cost(floor);
        read_bytes = read_bytes.saturating_add(floor_bytes);

        let table = tx.open_table(PROPOSAL_MONITOR_DATA_TABLE)?;

        let resolved = match height {
            Some(height) => Some(height),
            None => table.last()?.map(|(key, _)| key.value()),
        };

        let bytes = match resolved {
            Some(height) if floor.is_none_or(|floor| height >= floor) => {
                table.get(&height)?.map(|v| v.value())
            }
            _ => None,
        };

        let data = bytes
            .map(|bytes| {
                read_bytes = read_bytes.saturating_add(bytes.len());
                decode_proposal_monitor_data(&bytes)
            })
            .transpose()
            .map_err(StoreError::from)?;

        self.update_read_metrics(
            read_bytes,
            size_of::<Height>().saturating_add(floor_key_bytes),
            start.elapsed(),
        );

        Ok(data)
    }

    /// Get misbehavior evidence for the given height.
    /// - height: The height when the evidence was collected. If None, use the latest height.
    ///
    /// An absent row inside the served history means the node observed no misbehavior, so it
    /// reads as empty evidence. Below the history floor that claim cannot be made: the node
    /// never held the height, so it reads as absent instead.
    fn get_misbehavior_evidence(
        &self,
        height: Option<Height>,
    ) -> Result<Option<StoredMisbehaviorEvidence>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0usize;
        let mut key_read_bytes = 0usize;

        let tx = self.db.begin_read()?;
        let max_height = {
            let certificates = tx.open_table(CERTIFICATES_TABLE)?;
            let Some((height, certificate)) = certificates.last()? else {
                // No blocks yet
                return Ok(None);
            };
            read_bytes = read_bytes.saturating_add(certificate.value().len());
            key_read_bytes = key_read_bytes.saturating_add(size_of::<Height>());
            height.value()
        };

        // Determine the effective height to query
        let height = match height {
            Some(height) if height > max_height => {
                self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());
                return Ok(None);
            }
            Some(height) => height,
            None => max_height,
        };

        let floor = Self::recorded_history_min_height(&tx)?;
        let (floor_bytes, floor_key_bytes) = Self::history_floor_read_cost(floor);
        read_bytes = read_bytes.saturating_add(floor_bytes);
        key_read_bytes = key_read_bytes.saturating_add(floor_key_bytes);

        if floor.is_some_and(|floor| height < floor) {
            self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());

            return Ok(None);
        }

        let table = tx.open_table(MISBEHAVIOR_EVIDENCE_TABLE)?;

        let bytes = table.get(&height)?.map(|v| v.value());
        key_read_bytes = key_read_bytes.saturating_add(size_of::<Height>());

        let evidence = bytes
            .map(|bytes| {
                read_bytes = read_bytes.saturating_add(bytes.len());
                decode_misbehavior_evidence(&bytes)
            })
            .transpose()
            .map_err(StoreError::from)?;

        self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());

        // Return empty evidence if no record found
        Ok(Some(evidence.unwrap_or_else(|| {
            StoredMisbehaviorEvidence::empty(height)
        })))
    }

    /// Get invalid payloads for the given height.
    ///
    /// - height: The height to get the invalid payloads for. If None, use the latest height.
    ///
    /// An absent row inside the served history means the node recorded no invalid payload, so
    /// it reads as empty. Below the history floor that claim cannot be made: the node never
    /// held the height, so it reads as absent instead.
    fn get_invalid_payloads(
        &self,
        height: Option<Height>,
    ) -> Result<Option<StoredInvalidPayloads>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0usize;
        let mut key_read_bytes = 0usize;

        let tx = self.db.begin_read()?;
        let max_height = {
            let certificates = tx.open_table(CERTIFICATES_TABLE)?;
            let Some((height, certificate)) = certificates.last()? else {
                // No blocks yet
                return Ok(None);
            };
            read_bytes = read_bytes.saturating_add(certificate.value().len());
            key_read_bytes = key_read_bytes.saturating_add(size_of::<Height>());
            height.value()
        };

        // Determine the effective height to query
        let height = match height {
            Some(height) if height > max_height => {
                self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());
                return Ok(None);
            }
            Some(height) => height,
            None => max_height,
        };

        let floor = Self::recorded_history_min_height(&tx)?;
        let (floor_bytes, floor_key_bytes) = Self::history_floor_read_cost(floor);
        read_bytes = read_bytes.saturating_add(floor_bytes);
        key_read_bytes = key_read_bytes.saturating_add(floor_key_bytes);

        if floor.is_some_and(|floor| height < floor) {
            self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());

            return Ok(None);
        }

        let table = tx.open_table(INVALID_PAYLOADS_TABLE)?;

        let bytes = table.get(&height)?.map(|v| v.value());
        key_read_bytes = key_read_bytes.saturating_add(size_of::<Height>());

        let payloads = bytes
            .map(|bytes| {
                read_bytes = read_bytes.saturating_add(bytes.len());
                decode_invalid_payloads(&bytes)
            })
            .transpose()
            .map_err(StoreError::from)?;

        self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());

        // Return empty payloads if no record found
        Ok(Some(
            payloads.unwrap_or_else(|| StoredInvalidPayloads::empty(height)),
        ))
    }

    /// Atomically appends an invalid payload to the stored collection for its
    /// height, creating the collection if none exists yet.
    ///
    /// The read and write happen inside a single redb write transaction, so
    /// concurrent appends for the same height cannot lose data.
    fn append_invalid_payload(&self, invalid_payload: InvalidPayload) -> Result<(), StoreError> {
        let start = Instant::now();
        let height = invalid_payload.height;
        let tx = self.db.begin_write()?;

        let mut stored = {
            let table = tx.open_table(INVALID_PAYLOADS_TABLE)?;
            match table.get(&height)? {
                Some(v) => decode_invalid_payloads(&v.value())?,
                None => StoredInvalidPayloads {
                    height,
                    payloads: vec![],
                },
            }
        };

        if !stored.add_invalid_payload(invalid_payload) {
            // Height is already at the per-height cap; skip the rewrite so the
            // stored value and the write-lock hold time stay bounded.
            debug!(%height, "invalid-payload record dropped: per-height cap reached");
            return Ok(());
        }
        let encoded = encode_invalid_payloads(&stored)?;
        let write_bytes = encoded.len();

        {
            let mut table = tx.open_table(INVALID_PAYLOADS_TABLE)?;
            table.insert(height, encoded)?;
        }

        tx.commit()?;
        self.update_write_metrics(write_bytes, start.elapsed());
        Ok(())
    }

    /// Read heights `from..=from+count-1` from `table`, classifying each
    /// height against the available window.
    ///
    /// The window `[earliest, head]` comes from the certificates table in
    /// the same read transaction, so the window and the data rows are one
    /// consistent snapshot. `earliest` is the floor this node serves, not the
    /// first row on disk: pipeline sync leaves a permanent gap above the old
    /// history, and heights inside it are unavailable however many rows sit
    /// below them.
    ///
    /// `on_missing` decides what an absent row inside the window means for
    /// the queried table: a synthesized item or a failure. Pass `None` to
    /// skip holes (sparse present-rows reads).
    fn read_height_range<T>(
        &self,
        table: redb::TableDefinition<HeightKey, Vec<u8>>,
        from: Height,
        count: u64,
        max_bytes: usize,
        decode: impl Fn(&[u8]) -> Result<T, DecodeError>,
        on_missing: impl Fn(Height) -> Result<T, RangeFailureReason>,
    ) -> Result<Option<HeightRangePage<T>>, StoreError> {
        self.read_height_range_inner(table, from, count, max_bytes, decode, Some(on_missing))
    }

    /// Like [`Self::read_height_range`], but absent rows inside the window are
    /// skipped (sparse tables such as proposal-monitor for telemetry).
    fn read_present_height_range<T>(
        &self,
        table: redb::TableDefinition<HeightKey, Vec<u8>>,
        from: Height,
        count: u64,
        max_bytes: usize,
        decode: impl Fn(&[u8]) -> Result<T, DecodeError>,
    ) -> Result<Option<HeightRangePage<T>>, StoreError> {
        self.read_height_range_inner(
            table,
            from,
            count,
            max_bytes,
            decode,
            None::<fn(Height) -> Result<T, RangeFailureReason>>,
        )
    }

    /// Reads rows until they reach `max_bytes`, then stops and reports the
    /// first height left unread. Each row is measured before it is decoded,
    /// so a row beyond the budget is never expanded.
    fn read_height_range_inner<T, F>(
        &self,
        table: redb::TableDefinition<HeightKey, Vec<u8>>,
        from: Height,
        count: u64,
        max_bytes: usize,
        decode: impl Fn(&[u8]) -> Result<T, DecodeError>,
        on_missing: Option<F>,
    ) -> Result<Option<HeightRangePage<T>>, StoreError>
    where
        F: Fn(Height) -> Result<T, RangeFailureReason>,
    {
        let start = Instant::now();
        let mut read_bytes = 0usize;
        let mut key_read_bytes = 0usize;

        let to = inclusive_range_end(from, count)?;
        let tx = self.db.begin_read()?;
        let recorded_floor = Self::recorded_history_min_height(&tx)?;
        let (floor_bytes, floor_key_bytes) = Self::history_floor_read_cost(recorded_floor);
        read_bytes = read_bytes.saturating_add(floor_bytes);
        key_read_bytes = key_read_bytes.saturating_add(floor_key_bytes);

        let Some((stored_first, head)) = certificate_height_window(&tx)? else {
            return Ok(None);
        };
        let earliest = recorded_floor.map_or(stored_first, |floor| floor.max(stored_first));

        let table = tx.open_table(table)?;
        let mut items = Vec::new();
        let mut failures: Vec<(Height, RangeFailureReason)> = Vec::new();
        let mut budget = max_bytes;
        let mut next = None;

        for h in from.as_u64()..=to {
            let height = Height::new(h);
            if let Some(reason) = height_outside_window_reason(height, stored_first, earliest, head)
            {
                failures.push((height, reason));
                continue;
            }

            key_read_bytes = key_read_bytes.saturating_add(size_of::<Height>());
            let Some(value) = table.get(&height)? else {
                // No `on_missing` means a sparse read: skip the hole.
                if let Some(map) = &on_missing {
                    match map(height) {
                        Ok(item) => items.push(item),
                        Err(reason) => failures.push((height, reason)),
                    }
                }
                continue;
            };

            let bytes = value.value();
            read_bytes = read_bytes.saturating_add(bytes.len());

            // Leave a row that cannot fit to the next page rather than decoding it.
            if !items.is_empty() && bytes.len() > budget {
                next = Some(height);
                break;
            }

            match decode(&bytes) {
                Err(_) => failures.push((height, RangeFailureReason::Internal)),
                Ok(item) => {
                    budget = budget.saturating_sub(bytes.len());
                    items.push(item);
                }
            }
        }

        self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());

        Ok(Some(HeightRangePage::new(
            finish_range_query(items, failures),
            next,
        )))
    }

    /// Get commit certificates for heights `from..=from+count-1`.
    /// Returns `Ok(None)` when the store has no certificates at all.
    fn get_certificate_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<StoredCommitCertificate>>, StoreError> {
        self.read_height_range(
            CERTIFICATES_TABLE,
            from,
            count,
            max_bytes,
            decode_certificate,
            |_| Err(RangeFailureReason::Internal),
        )
    }

    /// Get misbehavior evidence for heights `from..=from+count-1`.
    /// Heights inside the window without a record yield empty evidence.
    fn get_misbehavior_evidence_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<StoredMisbehaviorEvidence>>, StoreError> {
        self.read_height_range(
            MISBEHAVIOR_EVIDENCE_TABLE,
            from,
            count,
            max_bytes,
            decode_misbehavior_evidence,
            |height| Ok(StoredMisbehaviorEvidence::empty(height)),
        )
    }

    /// Get proposal monitor data for heights `from..=from+count-1`.
    /// Heights inside the window without a record are permanent holes.
    fn get_proposal_monitor_data_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<ProposalMonitor>>, StoreError> {
        self.read_height_range(
            PROPOSAL_MONITOR_DATA_TABLE,
            from,
            count,
            max_bytes,
            decode_proposal_monitor_data,
            |_| Err(RangeFailureReason::NotRecorded),
        )
    }

    /// Present proposal-monitor rows in `from..=from+count-1`.
    ///
    /// Unlike [`Self::get_proposal_monitor_data_range`], holes inside the
    /// retained window are skipped rather than making the whole range
    /// `Unavailable`. Pruned, above-head, and undecodable heights still fail
    /// the range (same classification as the dense reader).
    fn get_proposal_monitor_data_present(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<ProposalMonitor>>, StoreError> {
        self.read_present_height_range(
            PROPOSAL_MONITOR_DATA_TABLE,
            from,
            count,
            max_bytes,
            decode_proposal_monitor_data,
        )
    }

    /// Get invalid payloads for heights `from..=from+count-1`.
    /// Heights inside the window without a record yield empty payloads.
    fn get_invalid_payloads_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<StoredInvalidPayloads>>, StoreError> {
        self.read_height_range(
            INVALID_PAYLOADS_TABLE,
            from,
            count,
            max_bytes,
            decode_invalid_payloads,
            |height| Ok(StoredInvalidPayloads::empty(height)),
        )
    }

    /// Get the undecided block for the given height, round, and block hash.
    #[tracing::instrument(skip(self))]
    pub fn get_undecided_block(
        &self,
        height: Height,
        round: Round,
        block_hash: BlockHash,
    ) -> Result<Option<ConsensusBlock>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0;

        let tx = self.db.begin_read()?;
        let table = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;

        let value = if let Some(value) = table.get(&(height, round, block_hash))? {
            let bytes = value.value();
            #[allow(clippy::arithmetic_side_effects)]
            {
                read_bytes += bytes.len();
            }

            let block = decode_block(&bytes)?;
            Some(block)
        } else {
            None
        };

        self.update_read_metrics(
            read_bytes,
            size_of::<(Height, Round, BlockHash)>(),
            start.elapsed(),
        );

        Ok(value)
    }

    #[tracing::instrument(skip(self))]
    pub fn get_undecided_block_by_height_and_block_hash(
        &self,
        height: Height,
        block_hash: BlockHash,
    ) -> Result<Option<ConsensusBlock>, StoreError> {
        self.find_undecided_block_by_height_and_block_hash(height, block_hash, |_| true)
    }

    #[tracing::instrument(skip(self))]
    pub fn get_valid_undecided_block_by_height_and_block_hash(
        &self,
        height: Height,
        block_hash: BlockHash,
    ) -> Result<Option<ConsensusBlock>, StoreError> {
        self.find_undecided_block_by_height_and_block_hash(height, block_hash, |block| {
            block.validity.is_valid()
        })
    }

    fn find_undecided_block_by_height_and_block_hash(
        &self,
        height: Height,
        block_hash: BlockHash,
        predicate: impl Fn(&ConsensusBlock) -> bool,
    ) -> Result<Option<ConsensusBlock>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0;

        let tx = self.db.begin_read()?;
        let table = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;

        // Round::Nil serializes to -1 and BlockHash::ZERO is all zeros, so these are
        // the minimum (round, hash) values — the range covers every entry at `height`
        // regardless of round or block hash, bounding the scan to that height.
        let range_start = (height, Round::Nil, BlockHash::ZERO);
        let range_end = (height.increment(), Round::Nil, BlockHash::ZERO);

        let mut block = None;
        for result in table.range(range_start..range_end)? {
            let (key, value) = result?;
            let (key_height, _key_round, key_block_hash) = key.value();
            debug_assert_eq!(key_height, height);

            if key_block_hash == block_hash {
                let bytes = value.value();
                #[allow(clippy::arithmetic_side_effects)]
                {
                    read_bytes += bytes.len();
                }

                let decoded = decode_block(&bytes)?;
                if predicate(&decoded) {
                    block = Some(decoded);
                    break;
                }
            }
        }

        self.update_read_metrics(
            read_bytes,
            size_of::<(Height, Round, BlockHash)>(),
            start.elapsed(),
        );

        Ok(block)
    }

    /// Get all undecided blocks for a given height and round (sync version)
    fn get_undecided_blocks(
        &self,
        height: Height,
        round: Round,
    ) -> Result<Vec<ConsensusBlock>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0;

        let tx = self.db.begin_read()?;
        let table = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;

        let mut blocks = Vec::new();

        // Iterate through all entries that start with (height, round, *)
        let range_start = (height, round, BlockHash::new([0; 32]));
        #[allow(clippy::arithmetic_side_effects)] // round + 1 for range upper bound
        let range_end = (
            height,
            Round::from(round.as_i64() + 1),
            BlockHash::new([0; 32]),
        );

        for result in table.range(range_start..range_end)? {
            let (key, value) = result?;
            let key_tuple = key.value();

            // Only include entries that match exactly height and round
            if key_tuple.0 == height && key_tuple.1 == round {
                let bytes = value.value();
                #[allow(clippy::arithmetic_side_effects)]
                {
                    read_bytes += bytes.len();
                }

                let proposal = decode_block(&bytes)?;
                blocks.push(proposal);
            }
        }

        #[allow(clippy::arithmetic_side_effects)]
        let key_bytes = size_of::<(Height, Round, BlockHash)>() * blocks.len();
        self.update_read_metrics(read_bytes, key_bytes, start.elapsed());

        Ok(blocks)
    }

    /// Return the hashes of the undecided blocks stored for `height` and `round`,
    /// without reading the blocks.
    fn get_undecided_block_hashes(
        &self,
        height: Height,
        round: Round,
    ) -> Result<Vec<BlockHash>, StoreError> {
        let start = Instant::now();

        let tx = self.db.begin_read()?;
        let table = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;

        let range =
            (height, round, BlockHash::ZERO)..=(height, round, BlockHash::repeat_byte(u8::MAX));
        let hashes = table
            .range(range)?
            .map(|result| result.map(|(key, _)| key.value().2))
            .collect::<Result<Vec<_>, _>>()?;

        let key_bytes = size_of::<(Height, Round, BlockHash)>().saturating_mul(hashes.len());
        self.update_read_metrics(0, key_bytes, start.elapsed());

        Ok(hashes)
    }

    /// Return the round and hash of every undecided block stored for `height`,
    /// without reading the blocks.
    fn get_undecided_block_keys(
        &self,
        height: Height,
    ) -> Result<Vec<(Round, BlockHash)>, StoreError> {
        let start = Instant::now();

        let tx = self.db.begin_read()?;
        let table = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;

        let range = (height, Round::Nil, BlockHash::ZERO)
            ..=(
                height,
                Round::new(u32::MAX),
                BlockHash::repeat_byte(u8::MAX),
            );
        let keys = table
            .range(range)?
            .map(|result| {
                result.map(|(key, _)| {
                    let (_, round, hash) = key.value();
                    (round, hash)
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let key_bytes = size_of::<(Height, Round, BlockHash)>().saturating_mul(keys.len());
        self.update_read_metrics(0, key_bytes, start.elapsed());

        Ok(keys)
    }

    fn insert_undecided_block(
        &self,
        tx: &mut WriteTransaction,
        block: ConsensusBlock,
    ) -> Result<(), StoreError> {
        let start = Instant::now();

        let key = (block.height, block.round, block.self_reported_block_hash());
        let value = encode_block(&block);

        {
            let mut table = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;
            table.insert(key, value.to_vec())?;
        }

        self.update_write_metrics(value.len(), start.elapsed());

        Ok(())
    }

    fn remove_pending_proposal_parts(
        &self,
        tx: &mut WriteTransaction,
        key: PendingPartsRowKey,
    ) -> Result<(), StoreError> {
        let start = Instant::now();

        {
            let mut table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;
            table.remove(key)?;
        }

        self.update_delete_metrics(start.elapsed());

        Ok(())
    }

    fn height_range<Table>(
        &self,
        table: &Table,
        range: impl RangeBounds<Height>,
        limit: usize,
    ) -> Result<Vec<Height>, StoreError>
    where
        Table: redb::ReadableTable<HeightKey, Vec<u8>>,
    {
        Ok(table
            .range(range)?
            .take(limit)
            .flatten()
            .map(|(key, _)| key.value())
            .collect::<Vec<_>>())
    }

    /// Return the keys of the pending rows stored for `height` and `round`,
    /// without reading their values.
    fn get_pending_proposal_parts_keys(
        &self,
        height: Height,
        round: Round,
    ) -> Result<Vec<PendingPartsRowKey>, StoreError> {
        let start = Instant::now();

        let tx = self.db.begin_read()?;
        let table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;

        let range =
            (height, round, BlockHash::ZERO)..=(height, round, BlockHash::repeat_byte(u8::MAX));
        let keys = table
            .range(range)?
            .map(|result| result.map(|(key, _)| key.value()))
            .collect::<Result<Vec<_>, _>>()?;

        let key_bytes = size_of::<PendingPartsRowKey>().saturating_mul(keys.len());
        self.update_read_metrics(0, key_bytes, start.elapsed());

        Ok(keys)
    }

    /// Read and decode the pending row stored under `key`, or `None` if there is none.
    fn get_pending_proposal_parts_row(
        &self,
        key: PendingPartsRowKey,
    ) -> Result<Option<ProposalParts>, StoreError> {
        let start = Instant::now();

        let tx = self.db.begin_read()?;
        let table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;

        let Some(value) = table.get(&key)? else {
            return Ok(None);
        };
        let bytes = value.value();
        let parts = decode_proposal_parts(&bytes)?;

        self.update_read_metrics(
            bytes.len(),
            size_of::<PendingPartsRowKey>(),
            start.elapsed(),
        );

        Ok(Some(parts))
    }

    /// Return the total number of stored pending proposal parts.
    fn get_pending_proposal_parts_count(&self) -> Result<usize, StoreError> {
        let start = Instant::now();
        let tx = self.db.begin_read()?;
        let table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;

        // redb returns u64; table won't exceed usize on any supported target
        #[allow(clippy::cast_possible_truncation)]
        let count = table.len()? as usize;

        self.update_read_metrics(0, 0, start.elapsed());

        Ok(count)
    }

    /// Return the number of stored pending proposal parts grouped by height.
    /// Each entry in the returned vector contains the height and the count of
    /// proposal parts currently stored in `PENDING_PROPOSAL_PARTS_TABLE` for that
    /// height.
    fn get_pending_proposal_parts_counts(&self) -> Result<Vec<(Height, usize)>, StoreError> {
        let start = Instant::now();
        let mut read_bytes = 0usize;
        let mut counts = BTreeMap::new();
        let mut total_keys = 0usize;

        let tx = self.db.begin_read()?;
        let table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;

        for result in table.iter()? {
            let (key, value) = result?;
            let (height, _, _) = key.value();

            let bytes = value.value();
            #[allow(clippy::arithmetic_side_effects)]
            {
                read_bytes += bytes.len();
                *counts.entry(height).or_insert(0) += 1;
                total_keys += 1;
            }
        }

        #[allow(clippy::arithmetic_side_effects)]
        let key_bytes = size_of::<(Height, Round, BlockHash)>() * total_keys;
        self.update_read_metrics(read_bytes, key_bytes, start.elapsed());

        Ok(counts.into_iter().collect())
    }

    fn insert_pending_proposal_parts(
        &self,
        parts: ProposalParts,
        max_pending_parts: usize,
        current_height: Height,
    ) -> Result<bool, StoreError> {
        let start = Instant::now();

        // Calculate max allowed height (inclusive).
        // For current_height=10 and max_pending_parts=4, we allow heights 10, 11, 12, 13.
        let max_allowed_height = current_height.increment_by(
            max_pending_parts
                .checked_sub(1)
                .expect("max_pending_parts must be > 0") as u64,
        );

        // Do not insert if proposal is outside the allowed range (too far in the future)
        if parts.height() > max_allowed_height {
            return Ok(false);
        }

        let mut inserted = false;

        let key = parts.pending_key();
        let value = encode_proposal_parts(&parts)?;

        // Insert the proposal if there is room in the table
        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;

            #[allow(clippy::cast_possible_truncation)]
            let count = table.len()? as usize;

            if count < max_pending_parts {
                table.insert(key, value.to_vec())?;
                inserted = true;
            }
        }
        tx.commit()?;

        if inserted {
            self.update_write_metrics(value.len(), start.elapsed());
        }

        Ok(inserted)
    }

    /// Enforce pending proposals limit on startup.
    /// Called during Store::open to clean up any excess proposals from previous runs.
    /// Removes all proposals outside the valid range and trims to max_pending_proposals.
    fn enforce_pending_proposals_limit(
        &self,
        max_pending_proposals: usize,
        current_height: Height,
    ) -> Result<Vec<(Height, Round, BlockHash)>, StoreError> {
        let tx = self.db.begin_write()?;

        let removed = {
            let mut table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;

            // Calculate max allowed height (inclusive).
            // For current_height=10 and max_pending_parts=4, we allow heights 10, 11, 12, 13.
            let max_allowed_height = current_height.increment_by(
                max_pending_proposals
                    .checked_sub(1)
                    .expect("max_pending_proposals must be > 0") as u64,
            );

            // Collect all keys, categorize as: stale, within_range, or too_far
            // Keys are sorted by (height, round, hash) ascending
            let (stale, within_range, too_far) = table
                .iter()?
                .filter_map(|result| result.ok().map(|(k, _)| k.value()))
                .fold(
                    (vec![], vec![], vec![]),
                    |(mut stale, mut within, mut far), key| {
                        let (height, _, _) = key;
                        if height < current_height {
                            stale.push(key);
                        } else if height <= max_allowed_height {
                            within.push(key);
                        } else {
                            far.push(key);
                        }
                        (stale, within, far)
                    },
                );

            // Determine keys to remove:
            // - all stale entries from previous heights
            // - all entries that are too far in the future
            // - entries beyond max_pending_proposals within valid range (keep lowest, remove highest)
            let mut keys_to_remove = stale;
            keys_to_remove.extend(too_far);

            if within_range.len() > max_pending_proposals {
                // within_range is sorted by (height, round, hash) ascending
                // Keep first max_pending_proposals, remove the rest (highest heights/rounds)
                keys_to_remove.extend(within_range.iter().skip(max_pending_proposals).copied());
            }

            if !keys_to_remove.is_empty() {
                info!(
                    entries_to_remove = keys_to_remove.len(),
                    max_pending_proposals,
                    current_height = %current_height,
                    %max_allowed_height,
                    "Cleaning proposals on startup"
                );

                for key_to_remove in &keys_to_remove {
                    table.remove(key_to_remove)?;
                }
            }

            keys_to_remove
        };

        tx.commit()?;

        Ok(removed)
    }

    /// Clean up undecided blocks and pending proposals for heights <= current_height.
    /// This should always run when committing a block, regardless of pruning configuration.
    fn clean_stale_consensus_data(&self, current_height: Height) -> Result<(), StoreError> {
        let start = Instant::now();

        let tx = self.db.begin_write()?;

        {
            // Remove all undecided blocks with height <= current_height
            let mut undecided = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;
            undecided.retain(|k, _| k.0 > current_height)?;

            // Remove all pending proposals with height <= current_height
            let mut pending = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;
            pending.retain(|k, _| k.0 > current_height)?;
        }

        tx.commit()?;

        self.metrics.observe_delete_time(start.elapsed());

        Ok(())
    }

    /// Prune up to `PRUNE_BATCH_LIMIT` entries below `retain_height` from a height-keyed table.
    /// Reads the batch of stale keys in a read transaction, then deletes them in a short
    /// write transaction.
    fn prune_height_table_batch(
        &self,
        retain_height: Height,
        table: redb::TableDefinition<HeightKey, Vec<u8>>,
        label: &str,
    ) -> Result<Vec<Height>, StoreError> {
        self.prune_height_table_batch_with(retain_height, table, label, |_| Ok(()))
    }

    /// As [`Self::prune_height_table_batch`], with `with_removals` run against the pruning
    /// write transaction once the batch has been removed and its table handle released.
    /// State derived from the removals commits with them rather than paying for a second
    /// durable commit. Not called when the batch is empty, since nothing was removed.
    fn prune_height_table_batch_with(
        &self,
        retain_height: Height,
        table: redb::TableDefinition<HeightKey, Vec<u8>>,
        label: &str,
        with_removals: impl FnOnce(&redb::WriteTransaction) -> Result<(), StoreError>,
    ) -> Result<Vec<Height>, StoreError> {
        let start = Instant::now();

        let curr_height = self.max_height()?.unwrap_or_default();
        let log_info = curr_height.as_u64() % Self::PRUNING_LOG_INFO_HEIGHTS == 0;

        let keys = {
            let tx_read = self.db.begin_read()?;
            let t = tx_read.open_table(table)?;
            self.height_range(&t, ..retain_height, Self::PRUNE_BATCH_LIMIT)?
        };

        if keys.is_empty() {
            if log_info {
                info!(%retain_height, %curr_height, table = label, "No entries to prune in this batch");
            } else {
                debug!(%retain_height, %curr_height, table = label, "No entries to prune in this batch");
            }
            self.update_delete_metrics(start.elapsed());
            return Ok(keys);
        }

        let tx_write = self.db.begin_write()?;
        {
            let mut t = tx_write.open_table(table)?;
            for h in &keys {
                let _ = t.remove(h)?;
            }
        }
        with_removals(&tx_write)?;
        tx_write.commit()?;

        let first_pruned = keys.first().expect("'keys' should not be empty").as_u64();
        let last_pruned = keys.last().expect("'keys' should not be empty").as_u64();
        if log_info {
            info!(
                pruned_count = keys.len(),
                %retain_height,
                current_height = %curr_height,
                %first_pruned,
                %last_pruned,
                table = label,
                "Pruned entries batch"
            );
        } else {
            debug!(
                pruned_count = keys.len(),
                %retain_height,
                current_height = %curr_height,
                %first_pruned,
                %last_pruned,
                table = label,
                "Pruned entries batch"
            );
        }

        self.update_delete_metrics(start.elapsed());

        Ok(keys)
    }

    /// Prune up to PRUNE_BATCH_LIMIT historical certificates below retain_height.
    /// This should only run when pruning is enabled.
    fn prune_historical_certs(&self, retain_height: Height) -> Result<Vec<Height>, StoreError> {
        self.prune_height_table_batch_with(
            retain_height,
            CERTIFICATES_TABLE,
            "certificates",
            |tx| {
                // A batch can stop short of retain_height, so the floor is the first
                // certificate still stored. retain_height only applies once the table
                // has been emptied.
                let floor = {
                    let certificates = tx.open_table(CERTIFICATES_TABLE)?;
                    certificates
                        .first()?
                        .map(|(height, _)| height.value())
                        .unwrap_or(retain_height)
                };

                if Self::raise_history_min_height(tx, floor)? {
                    self.metrics.add_write_bytes(size_of::<Height>() as u64);
                }

                Ok(())
            },
        )
    }

    /// Prune up to PRUNE_BATCH_LIMIT blocks below (current_height - `RETH_AMNESIA_HEIGHT_COUNT`).
    /// This should run regardless of whether pruning is enabled.
    fn prune_blocks(&self) -> Result<Vec<Height>, StoreError> {
        let curr_height = self.max_height()?.unwrap_or_default();
        let retain_height = curr_height.saturating_sub(Self::RETH_AMNESIA_HEIGHT_COUNT);
        self.prune_height_table_batch(retain_height, DECIDED_BLOCKS_TABLE, "decided_blocks")
    }

    /// Prune up to PRUNE_BATCH_LIMIT proposal-monitor records below retain_height.
    /// This should only run when pruning is enabled.
    fn prune_proposal_monitor_data(
        &self,
        retain_height: Height,
    ) -> Result<Vec<Height>, StoreError> {
        self.prune_height_table_batch(
            retain_height,
            PROPOSAL_MONITOR_DATA_TABLE,
            "proposal_monitor_data",
        )
    }

    /// Prune up to PRUNE_BATCH_LIMIT misbehavior-evidence records below retain_height.
    /// This should only run when pruning is enabled.
    fn prune_misbehavior_evidence(&self, retain_height: Height) -> Result<Vec<Height>, StoreError> {
        self.prune_height_table_batch(
            retain_height,
            MISBEHAVIOR_EVIDENCE_TABLE,
            "misbehavior_evidence",
        )
    }

    /// Prune up to PRUNE_BATCH_LIMIT invalid-payload records below retain_height.
    /// This should only run when pruning is enabled.
    fn prune_invalid_payloads(&self, retain_height: Height) -> Result<Vec<Height>, StoreError> {
        self.prune_height_table_batch(retain_height, INVALID_PAYLOADS_TABLE, "invalid_payloads")
    }

    fn limit_height(&self, min: bool) -> Result<Option<Height>, StoreError> {
        let start = Instant::now();
        let tx = self.db.begin_read()?;
        let table = tx.open_table(CERTIFICATES_TABLE)?;

        let maybe_key = if min { table.first()? } else { table.last()? };
        if let Some((key, block)) = maybe_key {
            self.update_read_metrics(block.value().len(), size_of::<Height>(), start.elapsed());

            return Ok(Some(key.value()));
        }

        Ok(None)
    }

    /// Last acknowledged telemetry height, or `None` if unset / table missing.
    fn get_telemetry_cursor(&self) -> Result<Option<Height>, StoreError> {
        let tx = self.db.begin_read()?;
        let table = match tx.open_table(TELEMETRY_METADATA_TABLE) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(table
            .get(TELEMETRY_CURSOR_KEY)?
            .map(|v| Height::new(v.value())))
    }

    fn set_telemetry_cursor(&self, height: Height) -> Result<(), StoreError> {
        // ADR-0008: non-durable so telemetry avoids a blocking fsync. Made durable
        // by the next consensus Immediate commit (parasitic durability); unclean
        // shutdown may roll the cursor back and resend per-height records (at-least-once).
        let mut tx = self.db.begin_write()?;
        tx.set_durability(redb::Durability::None);
        {
            let mut table = tx.open_table(TELEMETRY_METADATA_TABLE)?;
            table.insert(TELEMETRY_CURSOR_KEY, height.as_u64())?;
        }
        tx.commit()?;
        Ok(())
    }

    fn clear_telemetry_cursor(&self) -> Result<(), StoreError> {
        // Startup-only path (discard when telemetry is disabled). Keep default
        // Immediate durability so an unclean shutdown cannot resurrect a stale
        // cursor and defeat the no-backfill-on-re-enable guarantee.
        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(TELEMETRY_METADATA_TABLE)?;
            table.remove(TELEMETRY_CURSOR_KEY)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn min_height(&self) -> Result<Option<Height>, StoreError> {
        self.limit_height(true)
    }

    fn recorded_history_min_height(
        tx: &redb::ReadTransaction,
    ) -> Result<Option<Height>, StoreError> {
        let metadata = tx.open_table(HISTORY_METADATA_TABLE)?;

        Ok(metadata
            .get(MIN_HISTORY_HEIGHT_KEY)?
            .map(|height| height.value()))
    }

    fn history_min_height(&self) -> Result<Option<Height>, StoreError> {
        let start = Instant::now();
        let tx = self.db.begin_read()?;
        let recorded_min = Self::recorded_history_min_height(&tx)?;
        let stored_min = tx
            .open_table(CERTIFICATES_TABLE)?
            .first()?
            .map(|(height, _)| height.value());
        let result = recorded_min.max(stored_min);

        // Only the recorded floor is deserialised; the certificate is read for its key alone.
        let read_bytes = recorded_min.map_or(0, |_| size_of::<Height>());
        let key_read_bytes = MIN_HISTORY_HEIGHT_KEY
            .len()
            .saturating_add(size_of::<Height>());
        self.update_read_metrics(read_bytes, key_read_bytes, start.elapsed());

        Ok(result)
    }

    /// Raise the recorded certificate-history floor to `height` within `tx`, reporting
    /// whether it moved. The caller owns the commit, so the floor can ride along with the
    /// write that caused it to move.
    fn raise_history_min_height(
        tx: &redb::WriteTransaction,
        height: Height,
    ) -> Result<bool, StoreError> {
        let mut metadata = tx.open_table(HISTORY_METADATA_TABLE)?;
        let current = metadata
            .get(MIN_HISTORY_HEIGHT_KEY)?
            .map(|height| height.value());

        if current.is_some_and(|current| height <= current) {
            return Ok(false);
        }

        metadata.insert(MIN_HISTORY_HEIGHT_KEY, height)?;

        Ok(true)
    }

    /// Raise the recorded certificate-history floor to `height` if it is above the current one.
    /// Called after pipeline sync; pruning raises the floor inside its own transaction.
    /// The unchanged case is settled without a commit.
    fn advance_history_min_height(&self, height: Height) -> Result<(), StoreError> {
        let start = Instant::now();

        let recorded = {
            let tx = self.db.begin_read()?;
            Self::recorded_history_min_height(&tx)?
        };

        // Return before opening a write transaction when the floor already holds: redb
        // commits durably even when no table changed, and this runs once per decided block.
        if recorded.is_some_and(|current| height <= current) {
            self.update_read_metrics(
                size_of::<Height>(),
                MIN_HISTORY_HEIGHT_KEY.len(),
                start.elapsed(),
            );

            return Ok(());
        }

        let tx = self.db.begin_write()?;

        if !Self::raise_history_min_height(&tx, height)? {
            self.update_read_metrics(
                size_of::<Height>(),
                MIN_HISTORY_HEIGHT_KEY.len(),
                start.elapsed(),
            );

            return Ok(());
        }

        tx.commit()?;

        self.update_write_metrics(size_of::<Height>(), start.elapsed());

        Ok(())
    }

    fn max_height(&self) -> Result<Option<Height>, StoreError> {
        self.limit_height(false)
    }

    /// Create a savepoint in the database to ensure the allocator state table is up to date.
    /// Doing this before shutting down the database can help avoid repair on next startup.
    #[tracing::instrument(name = "db::savepoint", skip_all)]
    fn savepoint(&self) {
        if self.ensure_allocator_state_table().is_err() {
            warn!("Failed to write allocator state table. Repair may be required at restart.");
        }
    }

    /// Make a new quick-repair commit to update the allocator state table
    fn ensure_allocator_state_table(&self) -> Result<(), StoreError> {
        debug!("Writing allocator state table");

        let mut tx = self.db.begin_write()?;
        tx.set_quick_repair(true);
        tx.commit()?;

        Ok(())
    }

    fn create_tables(&self) -> Result<(), StoreError> {
        let tx = self.db.begin_write()?;

        // Implicitly creates the tables if they do not exist yet
        let _ = tx.open_table(CERTIFICATES_TABLE)?;
        let _ = tx.open_table(DECIDED_BLOCKS_TABLE)?;
        let _ = tx.open_table(UNDECIDED_BLOCKS_TABLE)?;
        let _ = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE)?;
        let _ = tx.open_table(PROPOSAL_MONITOR_DATA_TABLE)?;
        let _ = tx.open_table(MISBEHAVIOR_EVIDENCE_TABLE)?;
        let _ = tx.open_table(INVALID_PAYLOADS_TABLE)?;
        let _ = tx.open_table(TELEMETRY_METADATA_TABLE)?;
        let _ = tx.open_table(HISTORY_METADATA_TABLE)?;

        tx.commit()?;

        Ok(())
    }

    fn update_read_metrics(&self, read_bytes: usize, key_read_bytes: usize, read_time: Duration) {
        self.metrics.add_read_bytes(read_bytes as u64);
        self.metrics.add_key_read_bytes(key_read_bytes as u64);
        self.metrics.observe_read_time(read_time);
    }

    fn update_write_metrics(&self, write_bytes: usize, write_time: Duration) {
        self.metrics.add_write_bytes(write_bytes as u64);
        self.metrics.observe_write_time(write_time);
    }

    fn update_delete_metrics(&self, delete_time: Duration) {
        self.metrics.observe_delete_time(delete_time);
    }
}

/// Whether to convert existing records to a newer format on startup. The schema
/// version is checked either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DbUpgrade {
    /// Leave existing records as they are. Upgrades that only change the version
    /// number still run, up to the first one that would convert records.
    Skip,

    /// Perform database schema upgrade on startup if needed.
    #[default]
    Perform,
}

/// Internal store for the application data.
#[derive(Clone)]
pub struct Store {
    db: Arc<Db>,
}

impl Store {
    /// Open the store.
    /// - path: The path to the store.
    /// - metrics: The metrics to use for the store.
    /// - db_upgrade: Whether to convert existing records to a newer format; see [`DbUpgrade`].
    /// - cache_size: Cache size in bytes for the database page cache.
    pub async fn open(
        path: impl AsRef<Path>,
        metrics: DbMetrics,
        db_upgrade: DbUpgrade,
        cache_size: ByteSize,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref().to_owned();
        tokio::task::spawn_blocking(move || {
            let db = Db::new(path, metrics, db_upgrade, cache_size)?;
            db.create_tables()?;
            Ok(Self { db: Arc::new(db) })
        })
        .await?
    }

    /// Spawn a background task to monitor the database size at regular intervals.
    pub fn spawn_monitor(&self, interval: Duration) -> JoinHandle<()> {
        self.db.spawn_monitor(interval)
    }

    /// Get the minimum height in the DB.
    pub async fn min_height(&self) -> Result<Option<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.min_height()).await?
    }

    /// Get the minimum height available for certificate history.
    pub async fn history_min_height(&self) -> Result<Option<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.history_min_height()).await?
    }

    /// Advance the minimum height available for certificate history.
    pub async fn advance_history_min_height(&self, height: Height) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.advance_history_min_height(height)).await?
    }

    /// Get the maximum height in the DB.
    pub async fn max_height(&self) -> Result<Option<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.max_height()).await?
    }

    /// Last acknowledged telemetry height (ADR-0008), or `None` if unset.
    pub async fn get_telemetry_cursor(&self) -> Result<Option<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_telemetry_cursor()).await?
    }

    pub async fn set_telemetry_cursor(&self, height: Height) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.set_telemetry_cursor(height)).await?
    }

    /// Discard the telemetry cursor, so a later re-enable starts from the
    /// current height instead of backfilling history.
    pub async fn clear_telemetry_cursor(&self) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.clear_telemetry_cursor()).await?
    }

    /// Get the execution layer payload for the given height.
    /// - height: The height to get the EL payload for.
    pub async fn get_payload(&self, height: Height) -> Result<Option<ArcPayload>, StoreError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || db.get_payload(height)).await?
    }

    /// Get the commit certificate for the given height.
    /// - height: The height to get the commit certificate for. If None, get the latest certificate.
    pub async fn get_certificate(
        &self,
        height: Option<Height>,
    ) -> Result<Option<StoredCommitCertificate>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_certificate(height)).await?
    }

    /// Get the decided block for the given height.
    /// - height: The height to get the decided block for.
    pub async fn get_decided_block(
        &self,
        height: Height,
    ) -> Result<Option<DecidedBlock>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_decided_block(height)).await?
    }

    /// Store the decided block.
    /// - certificate: The certificate for the decided value.
    /// - block: The block to store.
    pub async fn store_decided_block(
        &self,
        certificate: CommitCertificate<ArcContext>,
        execution_payload: ArcPayload,
        proposer: Address,
    ) -> Result<(), StoreError> {
        let decided_block = DecidedBlock::new(execution_payload, certificate)?;

        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.insert_decided_block(decided_block, proposer))
            .await?
    }

    /// Extend an existing commit certificate with additional precommit signatures collected during finalization.
    /// - certificate: The extended certificate to store.
    ///   Must have the same height as the existing certificate and a superset of commit signatures.
    pub async fn extend_certificate(
        &self,
        certificate: CommitCertificate<ArcContext>,
    ) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.extend_certificate(certificate)).await?
    }

    /// Store misbehavior evidence for a given height.
    /// - evidence: The misbehavior evidence to store.
    pub async fn store_misbehavior_evidence(
        &self,
        evidence: StoredMisbehaviorEvidence,
    ) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.insert_misbehavior_evidence(evidence)).await?
    }

    /// Get the misbehavior evidence for the given height.
    /// - height: The height to get the misbehavior evidence for. If None, use the latest height.
    ///
    /// Returns:
    /// - `Some(evidence)` with actual or empty evidence for finalized heights
    /// - `None` if the requested height was not yet finalized
    pub async fn get_misbehavior_evidence(
        &self,
        height: Option<Height>,
    ) -> Result<Option<StoredMisbehaviorEvidence>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_misbehavior_evidence(height)).await?
    }

    /// Store proposal monitor data for a given height.
    /// - data: The proposal monitor data to store.
    pub async fn store_proposal_monitor_data(
        &self,
        data: ProposalMonitor,
    ) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.insert_proposal_monitor_data(data)).await?
    }

    /// Get the proposal monitor data for the given height.
    /// - height: The height to get the data for. If None, get the latest.
    pub async fn get_proposal_monitor_data(
        &self,
        height: Option<Height>,
    ) -> Result<Option<ProposalMonitor>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_proposal_monitor_data(height)).await?
    }

    /// Get invalid payloads for the given height.
    ///
    /// - height: The height to get the invalid payloads for. If None, use the latest height.
    pub async fn get_invalid_payloads(
        &self,
        height: Option<Height>,
    ) -> Result<Option<StoredInvalidPayloads>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_invalid_payloads(height)).await?
    }

    /// Get commit certificates for heights `from..=from+count-1`, resolved
    /// against one database snapshot.
    ///
    /// Returns `Ok(None)` when the store has no certificates at all.
    pub async fn get_certificate_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<StoredCommitCertificate>>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_certificate_range(from, count, max_bytes))
            .await?
    }

    /// Get misbehavior evidence for heights `from..=from+count-1`, resolved
    /// against one database snapshot. Heights inside the available window
    /// without a record yield empty evidence.
    ///
    /// Returns `Ok(None)` when the store has no certificates at all.
    pub async fn get_misbehavior_evidence_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<StoredMisbehaviorEvidence>>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            db.get_misbehavior_evidence_range(from, count, max_bytes)
        })
        .await?
    }

    /// Get proposal monitor data for heights `from..=from+count-1`, resolved
    /// against one database snapshot. Heights inside the available window
    /// without a record fail as permanently unrecorded.
    ///
    /// Returns `Ok(None)` when the store has no certificates at all.
    pub async fn get_proposal_monitor_data_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<ProposalMonitor>>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            db.get_proposal_monitor_data_range(from, count, max_bytes)
        })
        .await?
    }

    /// Present proposal-monitor rows in `from..=from+count-1`.
    ///
    /// Holes inside the retained window are omitted. Prefer this for
    /// telemetry; use [`Self::get_proposal_monitor_data_range`] when a dense
    /// RPC response must surface `NotRecorded` gaps.
    ///
    /// Returns `Ok(None)` when the store has no certificates at all.
    pub async fn get_proposal_monitor_data_present(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<ProposalMonitor>>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            db.get_proposal_monitor_data_present(from, count, max_bytes)
        })
        .await?
    }

    /// Get invalid payloads for heights `from..=from+count-1`, resolved
    /// against one database snapshot. Heights inside the available window
    /// without a record yield empty payloads.
    ///
    /// Returns `Ok(None)` when the store has no certificates at all.
    pub async fn get_invalid_payloads_range(
        &self,
        from: Height,
        count: u64,
        max_bytes: usize,
    ) -> Result<Option<HeightRangePage<StoredInvalidPayloads>>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_invalid_payloads_range(from, count, max_bytes))
            .await?
    }

    /// Appends an invalid payload to the stored collection for its height, creating
    /// the collection if none exists yet.
    ///
    /// The underlying read-modify-write runs inside a single
    /// redb write transaction, so concurrent calls for the
    /// same height are serialised by the database and cannot
    /// lose data.
    pub async fn append_invalid_payload(
        &self,
        invalid_payload: InvalidPayload,
    ) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.append_invalid_payload(invalid_payload)).await?
    }

    /// Store the undecided block.
    /// - block: The block to store.
    pub async fn store_undecided_block(&self, block: ConsensusBlock) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let mut tx = db.db.begin_write()?;
            db.insert_undecided_block(&mut tx, block)?;
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    /// Get the undecided block for the given height and round.
    /// - height: The height to get the undecided block for.
    /// - round: The round to get the undecided block for.
    pub async fn get_undecided_block(
        &self,
        height: Height,
        round: Round,
        block_hash: BlockHash,
    ) -> Result<Option<ConsensusBlock>, StoreError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || db.get_undecided_block(height, round, block_hash))
            .await?
    }

    /// Get the undecided block for the given height and block hash (ignoring round).
    /// Returns the first undecided block found that matches the height and block hash.
    /// - height: The height to get the undecided block for.
    /// - block_hash: The block hash to get the undecided block for.
    pub async fn get_undecided_block_by_height_and_block_hash(
        &self,
        height: Height,
        block_hash: BlockHash,
    ) -> Result<Option<ConsensusBlock>, StoreError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || {
            db.get_undecided_block_by_height_and_block_hash(height, block_hash)
        })
        .await?
    }

    /// Get a valid undecided block for the given height and block hash (ignoring round).
    /// - height: The height to get the undecided block for.
    /// - block_hash: The block hash to get the undecided block for.
    pub async fn get_valid_undecided_block_by_height_and_block_hash(
        &self,
        height: Height,
        block_hash: BlockHash,
    ) -> Result<Option<ConsensusBlock>, StoreError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || {
            db.get_valid_undecided_block_by_height_and_block_hash(height, block_hash)
        })
        .await?
    }

    /// Retrieves all undecided blocks for a given height and round.
    /// Called by the application when starting a new round and existing blocks need to be replayed.
    pub async fn get_undecided_blocks(
        &self,
        height: Height,
        round: Round,
    ) -> Result<Vec<ConsensusBlock>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_undecided_blocks(height, round)).await?
    }

    /// Lists the hashes of the undecided blocks stored for the given height and round.
    ///
    /// Pair with [`Self::get_undecided_block`] to load the blocks one at a time.
    pub async fn get_undecided_block_hashes(
        &self,
        height: Height,
        round: Round,
    ) -> Result<Vec<BlockHash>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_undecided_block_hashes(height, round)).await?
    }

    /// Lists the round and hash of every undecided block stored for the given height,
    /// in key order, without reading the blocks.
    pub async fn get_undecided_block_keys(
        &self,
        height: Height,
    ) -> Result<Vec<(Round, BlockHash)>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_undecided_block_keys(height)).await?
    }

    /// Stores a pending proposal
    /// Called by the application when receiving new proposals from peers.
    ///
    /// ## Returns
    /// Whether or not the proposal was stored (may be rejected if limit is reached).
    pub async fn store_pending_proposal_parts(
        &self,
        value: ProposalParts,
        max_pending_proposals: usize,
        current_height: Height,
    ) -> Result<bool, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            db.insert_pending_proposal_parts(value, max_pending_proposals, current_height)
        })
        .await?
    }

    /// Enforce limits on the pending proposals table.
    ///
    /// Called at application at startup to clean up any excess proposals from previous runs.
    /// Uses the provided current_height to determine which proposals to keep.
    ///
    /// ## Returns
    /// A list of removed proposals, identified by their height, round, and block_hash.
    pub async fn enforce_pending_proposals_limit(
        &self,
        max_pending_proposals: usize,
        current_height: Height,
    ) -> Result<Vec<(Height, Round, BlockHash)>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            db.enforce_pending_proposals_limit(max_pending_proposals, current_height)
        })
        .await?
    }

    /// Lists the keys of the pending rows stored for the given height and round.
    ///
    /// Pair with [`Self::get_pending_proposal_parts_row`] to load the rows one at a
    /// time, so memory is bounded by one row rather than by everything peers stored.
    ///
    /// Remove a row under its listed key rather than a recomputed one:
    /// [`ProposalParts::pending_key`] mixes in `pol_round`, which decoding pins to
    /// [`Round::Nil`], so a row written by a build that stored a non-nil value is keyed
    /// by a digest its decoded parts do not reproduce.
    pub async fn get_pending_proposal_parts_keys(
        &self,
        height: Height,
        round: Round,
    ) -> Result<Vec<PendingPartsRowKey>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_pending_proposal_parts_keys(height, round))
            .await?
    }

    /// Reads the pending row stored under `key`, or `None` if it has been removed.
    pub async fn get_pending_proposal_parts_row(
        &self,
        key: PendingPartsRowKey,
    ) -> Result<Option<ProposalParts>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_pending_proposal_parts_row(key)).await?
    }

    /// Return the total number of stored pending proposal parts.
    pub async fn get_pending_proposal_parts_count(&self) -> Result<usize, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_pending_proposal_parts_count()).await?
    }

    /// Return the number of stored pending proposal parts grouped by height.
    /// Each entry in the returned vector contains the height and the count of
    /// proposal parts currently stored in `PENDING_PROPOSAL_PARTS_TABLE` for that
    /// height.
    pub async fn get_pending_proposal_parts_counts(
        &self,
    ) -> Result<Vec<(Height, usize)>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.get_pending_proposal_parts_counts()).await?
    }

    /// Removes a pending proposal parts row without storing an undecided block.
    /// Used when the parts are rejected for good and will never be reprocessed.
    ///
    /// Takes a key from [`Self::get_pending_proposal_parts_keys`], so that a row keyed on
    /// a non-nil `pol_round` is removed under the key it was stored with.
    pub async fn remove_pending_proposal_parts(
        &self,
        key: PendingPartsRowKey,
    ) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            let mut tx = db.db.begin_write()?;
            db.remove_pending_proposal_parts(&mut tx, key)?;
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    /// Atomically removes a pending proposal parts row and stores the undecided block.
    /// This ensures that if the process fails, the parts are not lost.
    pub async fn remove_pending_parts_and_store_undecided_block(
        &self,
        key: PendingPartsRowKey,
        block: ConsensusBlock,
    ) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            let mut tx = db.db.begin_write()?;
            db.remove_pending_proposal_parts(&mut tx, key)?;
            db.insert_undecided_block(&mut tx, block)?;
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    /// Clean up stale consensus data (undecided blocks and pending proposals) for committed heights.
    /// Should always be called when committing a block, regardless of pruning configuration.
    /// - current_height: All undecided/pending data with height <= current_height will be removed
    pub async fn clean_stale_consensus_data(
        &self,
        current_height: Height,
    ) -> Result<(), StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.clean_stale_consensus_data(current_height)).await?
    }

    /// Prune historical certificates.
    /// Should only be called when pruning is enabled.
    /// - retain_height: The minimum height to retain for certificates.
    pub async fn prune_historical_certs(
        &self,
        retain_height: Height,
    ) -> Result<Vec<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.prune_historical_certs(retain_height)).await?
    }

    /// Prune decided blocks.
    /// Should be called regardless of whether pruning is enabled.
    /// As historical decided blocks are fetched from EL, we just keep a minimum number of blocks
    /// in the DB to help with EL's amnesia upon recovery.
    pub async fn prune_blocks(&self) -> Result<Vec<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.prune_blocks()).await?
    }

    /// Prune historical proposal-monitor records.
    /// Should only be called when pruning is enabled.
    /// - retain_height: The minimum height to retain.
    pub async fn prune_proposal_monitor_data(
        &self,
        retain_height: Height,
    ) -> Result<Vec<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.prune_proposal_monitor_data(retain_height)).await?
    }

    /// Prune historical misbehavior-evidence records.
    /// Should only be called when pruning is enabled.
    /// - retain_height: The minimum height to retain.
    pub async fn prune_misbehavior_evidence(
        &self,
        retain_height: Height,
    ) -> Result<Vec<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.prune_misbehavior_evidence(retain_height)).await?
    }

    /// Prune historical invalid-payload records.
    /// Should only be called when pruning is enabled.
    /// - retain_height: The minimum height to retain.
    pub async fn prune_invalid_payloads(
        &self,
        retain_height: Height,
    ) -> Result<Vec<Height>, StoreError> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.prune_invalid_payloads(retain_height)).await?
    }

    /// Create a savepoint in the database to ensure the allocator state table is up to date.
    /// Doing this before shutting down the database can help avoid repair on next startup.
    pub fn savepoint(&self) {
        info!("Creating database savepoint...");
        self.db.savepoint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    use alloy_rpc_types_engine::ExecutionPayloadV3;
    use arbitrary::Unstructured;
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::payload::{ArcPayloadV1, EncryptedApsStateRoot};
    use arc_consensus_types::signing::Signature;
    use arc_consensus_types::{
        proto, Address, CommitSignature, ProposalData, ProposalFin, ProposalInit, ProposalPart,
        ValueId, Vote, B256,
    };
    use arc_shared::assertions::{assert_err_matches, assert_none, assert_ok, assert_some};
    use bytes::Bytes;
    use malachitebft_app_channel::app::types::core::Validity;
    use malachitebft_proto::Protobuf;
    use prost::Message as _;
    use ssz::Encode;
    use tempfile::tempdir;

    use crate::migrations::METADATA_TABLE;
    use crate::versions::{ExecutionPayloadVersion, InvalidPayloadsVersion, SchemaVersion};

    const TEST_CACHE_SIZE: ByteSize = ByteSize::mib(64);

    async fn create_store() -> Store {
        let dir = tempdir().unwrap();
        Store::open(
            dir.path().join("db"),
            DbMetrics::default(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn test_skip_upgrade_still_refuses_a_newer_schema() {
        use crate::migrations::METADATA_TABLE;
        use crate::versions::DB_SCHEMA_VERSION;

        let dir = tempdir().unwrap();
        let path = dir.path().join("db");

        // Stamp a schema version from the future, as a newer binary would leave it.
        {
            let db = redb::Database::builder().create(&path).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut meta = tx.open_table(METADATA_TABLE).unwrap();
                meta.insert("schema_version", DB_SCHEMA_VERSION.next())
                    .unwrap();
            }
            tx.commit().unwrap();
        }

        // Skipping the upgrade must not skip the version check: opening a database
        // this binary cannot decode has to fail here rather than mid-read.
        let result = Store::open(
            &path,
            DbMetrics::default(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .err()
        .expect("opening a newer schema must fail even with the upgrade skipped");

        assert!(
            matches!(result, StoreError::Decode(DecodeError::UnsupportedVersion(v)) if v == DB_SCHEMA_VERSION.next().as_u8()),
            "expected UnsupportedVersion, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_skip_upgrade_records_the_version_for_a_new_database() {
        use crate::versions::DB_SCHEMA_VERSION;

        let dir = tempdir().unwrap();
        let path = dir.path().join("db");

        // A fresh database opened with the upgrade skipped must still record its
        // version, otherwise a later run reads it as unversioned and migrates from v0.
        {
            let _store = Store::open(
                &path,
                DbMetrics::default(),
                DbUpgrade::Skip,
                TEST_CACHE_SIZE,
            )
            .await
            .unwrap();
        }

        let db = redb::Database::builder().open(&path).unwrap();
        let tx = db.begin_read().unwrap();
        let meta = tx.open_table(crate::migrations::METADATA_TABLE).unwrap();
        assert_eq!(
            meta.get("schema_version").unwrap().map(|v| v.value()),
            Some(DB_SCHEMA_VERSION)
        );
    }

    async fn schema_version_after_skipped_upgrade(
        stamp: Option<SchemaVersion>,
    ) -> Option<SchemaVersion> {
        use crate::migrations::METADATA_TABLE;

        let dir = tempdir().unwrap();
        let path = dir.path().join("db");

        {
            let db = redb::Database::builder().create(&path).unwrap();
            if let Some(version) = stamp {
                let tx = db.begin_write().unwrap();
                {
                    let mut meta = tx.open_table(METADATA_TABLE).unwrap();
                    meta.insert("schema_version", version).unwrap();
                }
                tx.commit().unwrap();
            }
        }

        let store = Store::open(
            &path,
            DbMetrics::default(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap();
        drop(store);

        let db = redb::Database::builder().open(&path).unwrap();
        let tx = db.begin_read().unwrap();
        let meta = tx.open_table(METADATA_TABLE).unwrap();
        meta.get("schema_version").unwrap().map(|v| v.value())
    }

    #[tokio::test]
    async fn test_skip_upgrade_advances_through_steps_with_nothing_to_migrate() {
        // v1 -> v2 reads no records, so skipping the upgrade still records v2: this
        // binary writes v2 evidence, and an older binary must refuse the database.
        assert_eq!(
            schema_version_after_skipped_upgrade(Some(SchemaVersion::V1)).await,
            Some(SchemaVersion::V2)
        );
    }

    #[tokio::test]
    async fn test_skip_upgrade_stops_at_a_step_with_records_to_migrate() {
        // An unversioned database is v0, and v0 -> v1 rewrites records.
        assert_eq!(
            schema_version_after_skipped_upgrade(None).await,
            Some(SchemaVersion::V0)
        );
    }

    #[tokio::test]
    async fn test_open_succeeds_on_empty_preexisting_file() {
        // A 0-byte file at the DB path (e.g. created by the OS before the process crashed)
        // must be treated as a new database, not a legacy v0 database requiring migration.
        // Previously needs_migration set the schema to V0, then migrate_certificates failed
        // because no tables existed yet, leaving the DB permanently stuck.
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("db");
        std::fs::File::create(&db_path).unwrap();
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().len(),
            0,
            "precondition: file is empty"
        );

        let result = Store::open(
            &db_path,
            DbMetrics::default(),
            DbUpgrade::Perform,
            TEST_CACHE_SIZE,
        )
        .await;
        assert!(
            result.is_ok(),
            "Store::open must succeed on an empty pre-existing file: {:?}",
            result.err()
        );
    }

    async fn create_test_proposal_parts(
        height: Height,
        round: Round,
        proposer: Address,
    ) -> ProposalParts {
        // Create a dummy signature for testing
        let signature = Signature::from_bytes([0u8; 64]);

        let parts = vec![
            ProposalPart::Init(ProposalInit::new(height, round, Round::Nil, proposer)),
            ProposalPart::Data(ProposalData::new(Bytes::from_static(b"test data"))),
            ProposalPart::Fin(ProposalFin::new(signature)),
        ];

        ProposalParts::new(parts).unwrap()
    }

    async fn load_pending_parts(store: &Store, height: Height, round: Round) -> Vec<ProposalParts> {
        let mut pending = Vec::new();
        for key in store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap()
        {
            let parts = store.get_pending_proposal_parts_row(key).await.unwrap();
            pending.push(parts.expect("listed row must load"));
        }
        pending
    }

    fn arbitrary_inner_payload() -> ExecutionPayloadV3 {
        Unstructured::new(&[0xab; 1024])
            .arbitrary::<ExecutionPayloadV3>()
            .unwrap()
    }

    fn arbitrary_legacy_payload() -> ArcPayload {
        ArcPayload::Legacy(arbitrary_inner_payload())
    }

    /// The V1 counterpart of [`arbitrary_legacy_payload`], over the same inner execution
    /// payload, so the two differ only in the variant.
    fn arbitrary_v1_payload(height: u64) -> ArcPayload {
        ArcPayload::V1(ArcPayloadV1::new(
            arbitrary_inner_payload(),
            ArcHeaderFieldsV1 {
                height,
                fork_id: 0,
                timestamp_nanos: 0,
                proposer: Address::new([0u8; 20]),
                encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
                next_block_validator_set_hash: B256::ZERO,
            },
        ))
    }

    fn consensus_block_at(height: Height, payload: ArcPayload) -> ConsensusBlock {
        ConsensusBlock {
            height,
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            validity: Validity::Valid,
            execution_payload: payload,
            signature: None,
        }
    }

    /// A Legacy payload and a V1 payload in the decided-payloads table, each read back through
    /// the store.
    #[tokio::test]
    async fn decided_payloads_table_holds_both_variants() {
        let store = create_store().await;

        let rows = [
            (Height::new(1), arbitrary_legacy_payload()),
            (Height::new(2), arbitrary_v1_payload(2)),
        ];

        for (height, payload) in &rows {
            let cert = CommitCertificate::<ArcContext>::new(
                *height,
                Round::new(0),
                ValueId::new(payload.block_hash()),
                vec![],
            );
            assert_ok!(
                store
                    .store_decided_block(cert, payload.clone(), Address::new([0u8; 20]))
                    .await
            );
        }

        for (height, payload) in &rows {
            let stored = assert_some!(assert_ok!(store.get_payload(*height).await));
            assert_eq!(&stored, payload);
        }
    }

    /// Same mixed read for the undecided-blocks table, whose rows name the payload shape in a
    /// second head byte.
    #[tokio::test]
    async fn undecided_blocks_table_holds_both_variants() {
        let store = create_store().await;

        let blocks = [
            consensus_block_at(Height::new(1), arbitrary_legacy_payload()),
            consensus_block_at(Height::new(2), arbitrary_v1_payload(2)),
        ];

        for block in &blocks {
            assert_ok!(store.store_undecided_block(block.clone()).await);
        }

        for block in &blocks {
            let stored = assert_ok!(store.get_undecided_blocks(block.height, block.round).await);
            assert_eq!(stored, vec![block.clone()]);
        }
    }

    /// Same mixed read for the invalid-payloads table, where the tag rides inside the
    /// protobuf's opaque payload field.
    #[tokio::test]
    async fn invalid_payloads_table_holds_both_variants() {
        let store = create_store().await;

        let blocks = [
            consensus_block_at(Height::new(1), arbitrary_legacy_payload()),
            consensus_block_at(Height::new(2), arbitrary_v1_payload(2)),
        ];

        for block in &blocks {
            // Reads of this table are bounded by the decided height window, so each height
            // needs a decided block before its invalid payloads can be read back.
            store_block_at_height(&store, block.height).await;
            assert_ok!(
                store
                    .append_invalid_payload(InvalidPayload::new_from_block(block, "bad payload"))
                    .await
            );
        }

        for block in &blocks {
            let stored = assert_some!(assert_ok!(
                store.get_invalid_payloads(Some(block.height)).await
            ));
            assert_eq!(stored.payloads.len(), 1);
            assert_eq!(
                stored.payloads[0].payload.as_ref(),
                Some(&block.execution_payload)
            );
        }
    }

    /// A datadir from an earlier release carried through the schema upgrade: its V1 invalid-payloads
    /// row is migrated to V2, and later appends keep it at V2.
    ///
    /// The carried-over entry's payload has no version byte. The migration reads it through the V1
    /// decode arm (bare execution-payload SSZ), so `parent_hash[0]` is never mistaken for a version
    /// and the entry survives the reframe.
    #[tokio::test]
    async fn schema_upgrade_migrates_invalid_payloads_row_to_v2() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        let height = Height::new(1);
        let before_upgrade = invalid_payload_at(height, 0, arbitrary_legacy_payload());
        let legacy_append = invalid_payload_at(height, 1, arbitrary_legacy_payload());
        let v1_append = invalid_payload_at(height, 2, arbitrary_v1_payload(height.as_u64()));

        {
            let store = open_store(&path, DbUpgrade::Skip).await;
            // The decided block puts the height inside the readable window. Its rows have the
            // same shape under either schema version, so the encoder writes them faithfully.
            store_block_at_height(&store, height).await;
            insert_v1_invalid_payloads_row(&store, &before_upgrade);
            set_schema_version(&store, SchemaVersion::V1);
        }

        let store = open_store(&path, DbUpgrade::Perform).await;
        assert_eq!(schema_version(&store), Some(SchemaVersion::V3));
        assert_eq!(
            invalid_payloads_row_version(&store, height),
            InvalidPayloadsVersion::V2 as u8
        );
        let read_back = read_invalid_payloads(&store, height).await;
        assert_eq!(read_back, vec![before_upgrade.clone()]);

        // The encoder only writes V2, so appends leave the row at V2.
        assert_ok!(store.append_invalid_payload(legacy_append.clone()).await);
        let read_back = read_invalid_payloads(&store, height).await;
        assert_eq!(
            read_back,
            vec![before_upgrade.clone(), legacy_append.clone()]
        );
        assert_eq!(
            invalid_payloads_row_version(&store, height),
            InvalidPayloadsVersion::V2 as u8
        );

        assert_ok!(store.append_invalid_payload(v1_append.clone()).await);
        let read_back = read_invalid_payloads(&store, height).await;
        assert_eq!(read_back, vec![before_upgrade, legacy_append, v1_append]);
        assert_eq!(
            invalid_payloads_row_version(&store, height),
            InvalidPayloadsVersion::V2 as u8
        );
    }

    async fn open_store(path: &Path, upgrade: DbUpgrade) -> Store {
        assert_ok!(Store::open(path, DbMetrics::default(), upgrade, TEST_CACHE_SIZE).await)
    }

    /// Entries for one height, told apart by round, payload variant and reason.
    fn invalid_payload_at(height: Height, round: u32, payload: ArcPayload) -> InvalidPayload {
        InvalidPayload {
            height,
            round: Round::new(round),
            proposer_address: Address::new([1u8; 20]),
            payload: Some(payload),
            reason: format!("invalid at round {round}"),
        }
    }

    async fn read_invalid_payloads(store: &Store, height: Height) -> Vec<InvalidPayload> {
        assert_some!(assert_ok!(store.get_invalid_payloads(Some(height)).await)).payloads
    }

    /// Writes the pre-change row shape, which the current encoder cannot produce: `[V1][proto]`,
    /// with the nested payload as bare execution-payload SSZ.
    fn insert_v1_invalid_payloads_row(store: &Store, payload: &InvalidPayload) {
        let proto = proto::ProtoInvalidPayloads {
            height: payload.height.as_u64(),
            payloads: vec![proto::ProtoInvalidPayload {
                height: payload.height.as_u64(),
                round: assert_some!(payload.round.as_u32()),
                proposer_address: Some(assert_ok!(payload.proposer_address.to_proto())),
                payload: payload
                    .payload
                    .as_ref()
                    .map(|p| Bytes::from(assert_ok!(p.try_as_legacy()).as_ssz_bytes())),
                reason: payload.reason.clone(),
            }],
        };

        let mut row = vec![InvalidPayloadsVersion::V1 as u8];
        row.extend_from_slice(&proto.encode_to_vec());

        let tx = assert_ok!(store.db.db.begin_write());
        {
            let mut table = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
            assert_ok!(table.insert(payload.height, row));
        }
        assert_ok!(tx.commit());
    }

    /// The stored row's leading [`InvalidPayloadsVersion`] byte, read straight from the table.
    fn invalid_payloads_row_version(store: &Store, height: Height) -> u8 {
        let tx = assert_ok!(store.db.db.begin_read());
        let table = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
        let row = assert_some!(assert_ok!(table.get(&height))).value();
        assert_some!(row.first().copied())
    }

    fn set_schema_version(store: &Store, version: SchemaVersion) {
        let tx = assert_ok!(store.db.db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", version));
        }
        assert_ok!(tx.commit());
    }

    fn schema_version(store: &Store) -> Option<SchemaVersion> {
        let tx = assert_ok!(store.db.db.begin_read());
        let meta = assert_ok!(tx.open_table(METADATA_TABLE));
        assert_ok!(meta.get("schema_version")).map(|v| v.value())
    }

    #[tokio::test]
    async fn test_telemetry_cursor_absent_by_default() {
        let store = create_store().await;
        assert_eq!(store.get_telemetry_cursor().await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_telemetry_cursor_round_trip_and_clear() {
        let store = create_store().await;

        store.set_telemetry_cursor(Height::new(42)).await.unwrap();
        assert_eq!(
            store.get_telemetry_cursor().await.unwrap(),
            Some(Height::new(42))
        );

        store.set_telemetry_cursor(Height::new(99)).await.unwrap();
        assert_eq!(
            store.get_telemetry_cursor().await.unwrap(),
            Some(Height::new(99))
        );

        store.clear_telemetry_cursor().await.unwrap();
        assert_eq!(store.get_telemetry_cursor().await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_telemetry_cursor_survives_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");

        let store = Store::open(
            path.clone(),
            DbMetrics::default(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap();
        store.set_telemetry_cursor(Height::new(7)).await.unwrap();
        drop(store);

        let reopened = Store::open(path, DbMetrics::default(), DbUpgrade::Skip, TEST_CACHE_SIZE)
            .await
            .unwrap();
        assert_eq!(
            reopened.get_telemetry_cursor().await.unwrap(),
            Some(Height::new(7))
        );
    }

    /// An outdated database opened with [`DbUpgrade::Skip`] stays at V0 while the node
    /// writes records that already hold a version byte. The next `Perform` open runs
    /// the v0 -> v1 step over them, and they must survive unchanged.
    #[tokio::test]
    async fn test_records_written_under_skip_survive_a_later_upgrade() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");

        // A datadir from before the schema was versioned: its tables exist but it
        // carries no version, so the next open stamps it V0.
        {
            let db = redb::Database::builder().create(&path).unwrap();
            let tx = db.begin_write().unwrap();
            let _ = tx.open_table(CERTIFICATES_TABLE).unwrap();
            let _ = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
            tx.commit().unwrap();
        }

        let height = Height::new(1);
        let round = Round::new(0);
        let proposer = Address::new([7u8; 20]);
        let payload = arbitrary_legacy_payload();
        let block_hash = payload.block_hash();
        let value_id = ValueId::new(block_hash);
        let certificate = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);
        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer,
            validity: Validity::Valid,
            execution_payload: payload.clone(),
            signature: None,
        };
        let parts = create_test_proposal_parts(height, round, proposer).await;

        let store = Store::open(
            path.clone(),
            DbMetrics::default(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap();

        store
            .store_decided_block(certificate.clone(), payload.clone(), proposer)
            .await
            .unwrap();
        store.store_undecided_block(block.clone()).await.unwrap();
        store
            .store_pending_proposal_parts(parts.clone(), 10, height)
            .await
            .unwrap();
        drop(store);

        {
            let db = redb::Database::builder().create(&path).unwrap();
            let coordinator = crate::migrations::MigrationCoordinator::new(db);
            assert_eq!(
                coordinator.current_schema_version().unwrap(),
                Some(crate::versions::SchemaVersion::V0),
                "the skipped open must leave the v0 -> v1 step for the next open"
            );
        }

        let upgraded = Store::open(
            path.clone(),
            DbMetrics::default(),
            DbUpgrade::Perform,
            TEST_CACHE_SIZE,
        )
        .await
        .expect("an upgrade over already-versioned records must succeed");

        let decided = upgraded
            .get_decided_block(height)
            .await
            .unwrap()
            .expect("decided block should survive the upgrade");
        assert_eq!(decided.execution_payload, payload);
        assert_eq!(decided.certificate.height, certificate.height);

        assert_eq!(
            upgraded.get_payload(height).await.unwrap(),
            Some(payload.clone())
        );

        assert_eq!(
            upgraded
                .get_undecided_block(height, round, block_hash)
                .await
                .unwrap(),
            Some(block)
        );

        let keys = upgraded
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(
            upgraded
                .get_pending_proposal_parts_row(keys[0])
                .await
                .unwrap(),
            Some(parts)
        );

        drop(upgraded);

        let db = redb::Database::builder().create(&path).unwrap();
        let coordinator = crate::migrations::MigrationCoordinator::new(db);
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(crate::versions::DB_SCHEMA_VERSION),
        );
    }

    #[tokio::test]
    async fn test_store_and_get_decided_block() {
        let store = create_store().await;

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_legacy_payload();
        let block_hash = payload.block_hash();
        let value_id = ValueId::new(block_hash);
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);
        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            validity: Validity::Valid,
            execution_payload: payload,
            signature: None,
        };

        store
            .store_decided_block(
                cert.clone(),
                block.execution_payload.clone(),
                block.proposer,
            )
            .await
            .unwrap();

        let retrieved = store.get_decided_block(height).await.unwrap();

        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.execution_payload, block.execution_payload);
        assert_eq!(retrieved.certificate.height, cert.height);

        let retrieved_payload = store.get_payload(height).await.unwrap();
        assert!(retrieved_payload.is_some());
        let retrieved_payload = retrieved_payload.unwrap();
        assert_eq!(retrieved.execution_payload, retrieved_payload);
    }

    /// A height is decided once. Replaying the same decision — a crash between
    /// the store and the reply, for instance — must not fail.
    #[tokio::test]
    async fn store_decided_block_is_idempotent_for_the_same_decision() {
        let store = create_store().await;

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_legacy_payload();
        let value_id = ValueId::new(payload.block_hash());
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);
        let proposer = Address::new([7u8; 20]);

        store
            .store_decided_block(cert.clone(), payload.clone(), proposer)
            .await
            .unwrap();
        store
            .store_decided_block(cert, payload.clone(), proposer)
            .await
            .expect("re-storing the same decision is a no-op");

        let retrieved = store.get_decided_block(height).await.unwrap().unwrap();
        assert_eq!(retrieved.execution_payload, payload);
    }

    #[tokio::test]
    async fn store_decided_block_keeps_the_stored_certificate_for_the_same_block_from_another_round(
    ) {
        let store = create_store().await;

        let height = Height::new(1);
        let payload = arbitrary_legacy_payload();
        let value_id = ValueId::new(payload.block_hash());
        let proposer = Address::new([7u8; 20]);

        store
            .store_decided_block(
                CommitCertificate::<ArcContext>::new(height, Round::new(0), value_id, vec![]),
                payload.clone(),
                proposer,
            )
            .await
            .unwrap();
        store
            .store_decided_block(
                CommitCertificate::<ArcContext>::new(height, Round::new(1), value_id, vec![]),
                payload.clone(),
                proposer,
            )
            .await
            .expect("the same block from another round is not a conflict");

        let stored = store.get_certificate(Some(height)).await.unwrap().unwrap();
        assert_eq!(stored.certificate.round, Round::new(0));
    }

    /// A row carrying an older version tag holds the same block, so replaying
    /// its decision is still a replay. Those rows are read, never rewritten.
    #[tokio::test]
    async fn store_decided_block_is_idempotent_across_payload_row_versions() {
        let store = create_store().await;

        let height = Height::new(1);
        let round = Round::new(0);
        let inner = arbitrary_inner_payload();
        let payload = ArcPayload::Legacy(inner.clone());
        let value_id = ValueId::new(payload.block_hash());
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);
        let proposer = Address::new([7u8; 20]);

        store
            .store_decided_block(cert.clone(), payload.clone(), proposer)
            .await
            .unwrap();

        let mut v3_row = vec![ExecutionPayloadVersion::V3 as u8];
        inner.ssz_append(&mut v3_row);
        {
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut blocks = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
                blocks.insert(height, v3_row).unwrap();
            }
            tx.commit().unwrap();
        }

        store
            .store_decided_block(cert, payload.clone(), proposer)
            .await
            .expect("re-storing the same decision is a no-op");

        let retrieved = store.get_decided_block(height).await.unwrap().unwrap();
        assert_eq!(retrieved.execution_payload, payload);
    }

    /// The second write of a decided height must never win: doing so would
    /// replace a block the node has already advertised to its peers.
    #[tokio::test]
    async fn store_decided_block_refuses_a_different_payload_at_a_decided_height() {
        let store = create_store().await;

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_legacy_payload();
        let value_id = ValueId::new(payload.block_hash());
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);

        store
            .store_decided_block(cert.clone(), payload.clone(), Address::new([1u8; 20]))
            .await
            .unwrap();

        let mut fork_inner = arbitrary_inner_payload();
        fork_inner.payload_inner.payload_inner.block_hash = B256::repeat_byte(0xFE);
        let fork = ArcPayload::Legacy(fork_inner);
        let fork_value_id = ValueId::new(fork.block_hash());
        let fork_cert = CommitCertificate::<ArcContext>::new(height, round, fork_value_id, vec![]);

        let error = store
            .store_decided_block(fork_cert, fork, Address::new([2u8; 20]))
            .await
            .expect_err("a conflicting decision must be refused");

        assert!(
            matches!(error, StoreError::ConflictingDecidedBlock { .. }),
            "got: {error}",
        );

        let retrieved = store.get_decided_block(height).await.unwrap().unwrap();
        assert_eq!(
            retrieved.execution_payload, payload,
            "the first decision must survive"
        );
    }

    /// The signatures `extend_certificate` collects during finalization must
    /// not be dropped, and `Extended` must not fall back to `Minimal`.
    #[tokio::test]
    async fn store_decided_block_does_not_downgrade_an_extended_certificate() {
        use malachitebft_core_types::{NilOrVal, SignedMessage};

        let store = create_store().await;

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_legacy_payload();
        let value_id = ValueId::new(payload.block_hash());
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);

        store
            .store_decided_block(cert.clone(), payload.clone(), Address::new([1u8; 20]))
            .await
            .unwrap();

        let vote = Vote::new_precommit(
            height,
            round,
            NilOrVal::Val(value_id),
            Address::new([4u8; 20]),
        );
        let extended = CommitCertificate::<ArcContext>::new(
            height,
            round,
            value_id,
            vec![SignedMessage::new(vote, Signature::from_bytes([0xcd; 64]))],
        );
        store.extend_certificate(extended).await.unwrap();

        store
            .store_decided_block(cert, payload, Address::new([1u8; 20]))
            .await
            .expect("re-storing the same decision is a no-op");

        let stored = store.get_certificate(Some(height)).await.unwrap().unwrap();
        assert_eq!(stored.certificate_type, CommitCertificateType::Extended);
        assert_eq!(stored.certificate.commit_signatures.len(), 1);
    }

    #[tokio::test]
    async fn store_decided_block_reports_a_payload_certificate_hash_mismatch() {
        let store = create_store().await;

        let height = Height::new(1);
        let payload = arbitrary_legacy_payload();
        let disagreeing = ValueId::new(BlockHash::repeat_byte(0x99));
        assert_ne!(payload.block_hash(), disagreeing.block_hash());

        let cert = CommitCertificate::<ArcContext>::new(height, Round::new(0), disagreeing, vec![]);

        assert_err_matches!(
            store
                .store_decided_block(cert, payload, Address::new([0u8; 20]))
                .await,
            StoreError::BlockHashMismatch(_)
        );

        // Rejected before any write, so the height stays absent rather than half-written.
        assert_none!(assert_ok!(store.get_decided_block(height).await));
    }

    /// A partly restored or corrupt database can hold two rows that disagree. The reader
    /// reports that rather than panicking on it.
    #[tokio::test]
    async fn get_decided_block_reports_a_payload_certificate_hash_mismatch() {
        let store = create_store().await;

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_legacy_payload();
        let agreeing = ValueId::new(payload.block_hash());
        assert_ok!(
            store
                .store_decided_block(
                    CommitCertificate::<ArcContext>::new(height, round, agreeing, vec![]),
                    payload.clone(),
                    Address::new([0u8; 20]),
                )
                .await
        );

        // Replace the certificate row alone, leaving the payload row as it was.
        let disagreeing = ValueId::new(BlockHash::repeat_byte(0x99));
        assert_ne!(payload.block_hash(), disagreeing.block_hash());
        let tx = assert_ok!(store.db.db.begin_write());
        assert_ok!(store.db.insert_certificate(
            &tx,
            CommitCertificate::<ArcContext>::new(height, round, disagreeing, vec![]),
            CommitCertificateType::Minimal,
            None,
        ));
        assert_ok!(tx.commit());

        assert_err_matches!(
            store.get_decided_block(height).await,
            StoreError::BlockHashMismatch(_)
        );
    }

    #[tokio::test]
    async fn store_decided_block_counts_a_single_write() {
        // Regression for #142: insert_decided_block observed the write metrics
        // twice — once for the block and once inside insert_certificate — which
        // double-counted the certificate write in the write_count and write_time
        // metrics. A decided block is a single committed transaction, so it must
        // be counted exactly once.
        let dir = tempdir().unwrap();
        let metrics = DbMetrics::default();
        let store = Store::open(
            dir.path().join("db"),
            metrics.clone(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap();

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_payload();
        let block_hash = payload.payload_inner.payload_inner.block_hash;
        let value_id = ValueId::new(block_hash);
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);
        let proposer = Address::new([0u8; 20]);

        let writes_before = metrics.write_count();
        store
            .store_decided_block(cert, payload, proposer)
            .await
            .unwrap();

        assert_eq!(
            metrics.write_count(),
            writes_before + 1,
            "a decided block is one committed transaction and must be counted once"
        );
    }

    #[tokio::test]
    async fn test_store_extended_certificate() {
        use malachitebft_core_types::{NilOrVal, SignedMessage};

        let store = create_store().await;

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_legacy_payload();
        let block_hash = payload.block_hash();
        let value_id = ValueId::new(block_hash);

        // Create signed precommits
        let signature = Signature::from_bytes([0xab; 64]);
        let addresses = [
            Address::new([1u8; 20]),
            Address::new([2u8; 20]),
            Address::new([3u8; 20]),
        ];
        let commits: Vec<_> = addresses
            .iter()
            .map(|addr| {
                let vote = Vote::new_precommit(height, round, NilOrVal::Val(value_id), *addr);
                SignedMessage::new(vote, signature)
            })
            .collect();

        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, commits);

        // First store a decided block to create the initial minimal certificate
        store
            .store_decided_block(cert.clone(), payload, Address::new([0u8; 20]))
            .await
            .unwrap();

        let mut stored = store.get_certificate(Some(height)).await.unwrap().unwrap();

        assert_eq!(stored.certificate_type, CommitCertificateType::Minimal);
        assert_eq!(stored.certificate.commit_signatures.len(), 3);

        // Add one more signature to the certificate to simulate extension during finalization
        let additional_commit_signature = {
            let signature = Signature::from_bytes([0xcd; 64]);
            let address = Address::new([4u8; 20]);
            CommitSignature::new(address, signature)
        };
        stored
            .certificate
            .commit_signatures
            .push(additional_commit_signature);

        // Store the extended certificate
        store
            .extend_certificate(stored.certificate.clone())
            .await
            .unwrap();

        // Retrieve and verify
        let retrieved = store.get_certificate(Some(height)).await.unwrap().unwrap();
        assert_eq!(retrieved.certificate_type, CommitCertificateType::Extended);
        assert_eq!(retrieved.certificate.height, cert.height);
        assert_eq!(retrieved.certificate.round, cert.round);
        assert_eq!(retrieved.certificate.value_id, cert.value_id);
        assert_eq!(retrieved.certificate.commit_signatures.len(), 4);
    }

    #[tokio::test]
    async fn extend_certificate_counts_a_single_write() {
        use malachitebft_core_types::{NilOrVal, SignedMessage};

        // extend_certificate is the other path whose metric ownership this change
        // touches (it now records the write itself instead of relying on
        // insert_certificate). A certificate extension is one committed
        // transaction, so it must be counted exactly once.
        let dir = tempdir().unwrap();
        let metrics = DbMetrics::default();
        let store = Store::open(
            dir.path().join("db"),
            metrics.clone(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap();

        let height = Height::new(1);
        let round = Round::new(0);
        let payload = arbitrary_payload();
        let block_hash = payload.payload_inner.payload_inner.block_hash;
        let value_id = ValueId::new(block_hash);

        let signature = Signature::from_bytes([0xab; 64]);
        let vote =
            Vote::new_precommit(height, round, NilOrVal::Val(value_id), Address::new([1u8; 20]));
        let cert = CommitCertificate::<ArcContext>::new(
            height,
            round,
            value_id,
            vec![SignedMessage::new(vote, signature)],
        );

        store
            .store_decided_block(cert, payload, Address::new([0u8; 20]))
            .await
            .unwrap();

        let mut stored = store.get_certificate(Some(height)).await.unwrap().unwrap();
        stored.certificate.commit_signatures.push(CommitSignature::new(
            Address::new([4u8; 20]),
            Signature::from_bytes([0xcd; 64]),
        ));

        let writes_before = metrics.write_count();
        store.extend_certificate(stored.certificate).await.unwrap();

        assert_eq!(
            metrics.write_count(),
            writes_before + 1,
            "extending a certificate is one committed transaction and must be counted once"
        );
    }

    #[tokio::test]
    async fn test_extend_certificate_without_existing_fails() {
        let store = create_store().await;
        let height = Height::new(1);
        let round = Round::new(0);
        let value_id = ValueId::new(B256::random());
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);

        let result = store.extend_certificate(cert).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_get_certificate_not_found() {
        let store = create_store().await;

        // Height was never stored
        let result = store.get_certificate(Some(Height::new(999))).await.unwrap();
        assert!(result.is_none());

        let result = store.get_certificate(None).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_get_certificate_distinguishes_undecodable_from_absence() {
        let store = create_store().await;

        // A present row whose leading version byte (0xff) is not a valid
        // CommitCertificateVersion, so the stored record fails to decode.
        {
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
                table.insert(Height::new(3), vec![0xffu8; 4]).unwrap();
            }
            tx.commit().unwrap();
        }

        // Present-but-undecodable bytes surface as an error, not absence.
        let undecodable = store.get_certificate(Some(Height::new(3))).await;
        assert!(matches!(undecodable, Err(StoreError::Decode(_))));

        // A height that was never stored is absence.
        let absent = store.get_certificate(Some(Height::new(4))).await.unwrap();
        assert!(absent.is_none());
    }

    #[tokio::test]
    async fn test_get_latest_certificate_reports_undecodable() {
        let store = create_store().await;

        // The only stored certificate fails to decode.
        {
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
                table.insert(Height::new(7), vec![0xffu8; 4]).unwrap();
            }
            tx.commit().unwrap();
        }

        // The latest-certificate read (height = None) surfaces the error rather than absence.
        let result = store.get_certificate(None).await;
        assert!(matches!(result, Err(StoreError::Decode(_))));
    }

    #[tokio::test]
    async fn test_get_decided_block_reports_undecodable_certificate() {
        let store = create_store().await;
        store_block_at_height(&store, Height::new(5)).await;

        // Overwrite only the certificate row with undecodable bytes; the payload row stays valid.
        {
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
                table.insert(Height::new(5), vec![0xffu8; 4]).unwrap();
            }
            tx.commit().unwrap();
        }

        let result = store.get_decided_block(Height::new(5)).await;
        assert!(matches!(result, Err(StoreError::Decode(_))));
    }

    #[tokio::test]
    async fn test_get_decided_block_skips_certificate_without_payload() {
        let store = create_store().await;
        let height = Height::new(6);

        // Store an undecodable certificate without its corresponding payload.
        {
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
                table.insert(height, vec![0xffu8; 4]).unwrap();
            }
            tx.commit().unwrap();
        }

        assert!(matches!(
            store.get_certificate(Some(height)).await,
            Err(StoreError::Decode(_))
        ));
        assert!(store.get_decided_block(height).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_store_misbehavior_evidence() {
        use arc_consensus_types::evidence::{
            DoubleVote, StoredMisbehaviorEvidence, ValidatorEvidence,
        };
        use malachitebft_core_types::{NilOrVal, SignedMessage};

        let store = create_store().await;

        let height = Height::new(5);
        let round = Round::new(0);
        let signature = Signature::from_bytes([0xab; 64]);
        let address = Address::new([1u8; 20]);

        // Store a block at the height first (to establish max_height)
        store_block_at_height(&store, height).await;

        // Create two conflicting signed votes
        let value_id_1 = ValueId::new(BlockHash::repeat_byte(0x11));
        let value_id_2 = ValueId::new(BlockHash::repeat_byte(0x22));

        let vote1 = Vote::new_precommit(height, round, NilOrVal::Val(value_id_1), address);
        let vote2 = Vote::new_precommit(height, round, NilOrVal::Val(value_id_2), address);

        let signed_vote1 = SignedMessage::new(vote1, signature);
        let signed_vote2 = SignedMessage::new(vote2, signature);

        let double_vote = DoubleVote {
            first: signed_vote1,
            second: signed_vote2,
        };

        let validator_evidence = ValidatorEvidence {
            address,
            double_votes: vec![double_vote],
            double_proposals: vec![],
            public_key: None,
        };

        let evidence = StoredMisbehaviorEvidence {
            height,
            validators: vec![validator_evidence],
        };

        // Store the evidence
        store
            .store_misbehavior_evidence(evidence.clone())
            .await
            .unwrap();

        // Retrieve and verify
        let retrieved = store
            .get_misbehavior_evidence(Some(height))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(retrieved.height, evidence.height);
        assert_eq!(retrieved.validators.len(), 1);
        assert_eq!(retrieved.validators[0].address, address);
        assert_eq!(retrieved.validators[0].double_votes.len(), 1);
        assert!(retrieved.validators[0].double_proposals.is_empty());
    }

    #[tokio::test]
    async fn test_store_misbehavior_evidence_preserves_the_signer_key() {
        use arc_consensus_types::evidence::{
            DoubleVote, StoredMisbehaviorEvidence, ValidatorEvidence,
        };
        use arc_consensus_types::signing::PrivateKey;
        use malachitebft_core_types::{NilOrVal, SignedMessage};

        let store = create_store().await;
        let height = Height::new(6);
        let round = Round::new(0);

        // The encoder/decoder round trip is covered directly in decoder.rs; this
        // exercises the store write and read that a served response actually uses.
        let public_key = PrivateKey::from([0x5c; 32]).public_key();
        let address = Address::from_public_key(&public_key);
        let signature = Signature::from_bytes([0xcd; 64]);

        store_block_at_height(&store, height).await;

        let vote = |byte: u8| {
            SignedMessage::new(
                Vote::new_precommit(
                    height,
                    round,
                    NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(byte))),
                    address,
                ),
                signature,
            )
        };

        let evidence = StoredMisbehaviorEvidence {
            height,
            validators: vec![ValidatorEvidence {
                address,
                double_votes: vec![DoubleVote {
                    first: vote(0x11),
                    second: vote(0x22),
                }],
                double_proposals: vec![],
                public_key: Some(public_key),
            }],
        };

        store
            .store_misbehavior_evidence(evidence.clone())
            .await
            .unwrap();

        let retrieved = store
            .get_misbehavior_evidence(Some(height))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(retrieved, evidence);
        assert_eq!(retrieved.validators[0].public_key, Some(public_key));
        assert!(
            retrieved.validators[0].is_verifiable(),
            "a key read back from the store must still derive the reported address"
        );
    }

    #[tokio::test]
    async fn test_get_misbehavior_evidence_not_found() {
        let store = create_store().await;

        // Height was never stored
        let result = store
            .get_misbehavior_evidence(Some(Height::new(9999)))
            .await
            .unwrap();
        assert!(result.is_none());

        let result = store.get_misbehavior_evidence(None).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_store_and_get_undecided_block() {
        let store = create_store().await;

        let height = Height::new(2);
        let round = Round::new(1);
        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            validity: Validity::Valid,
            execution_payload: arbitrary_legacy_payload(),
            signature: None,
        };

        store.store_undecided_block(block.clone()).await.unwrap();

        let retrieved = store
            .get_undecided_block(height, round, block.self_reported_block_hash())
            .await
            .unwrap();

        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap(), block);
    }

    #[tokio::test]
    async fn get_undecided_block_returns_none_when_the_key_is_absent() {
        let store = create_store().await;

        let retrieved = store
            .get_undecided_block(Height::new(2), Round::new(1), BlockHash::repeat_byte(0x11))
            .await
            .expect("a missing row is not a read failure");

        assert!(retrieved.is_none());
    }

    #[tokio::test]
    async fn test_get_undecided_block_by_height_and_block_hash_matches_across_rounds() {
        let store = create_store().await;

        let height = Height::new(2);
        let cases = [
            (Round::new(0), 0x11u8),
            (Round::new(1), 0x22u8),
            (Round::new(2), 0x33u8),
        ];

        let mut blocks = Vec::new();
        for (round, seed) in cases {
            let mut inner = arbitrary_inner_payload();
            inner.payload_inner.payload_inner.block_hash = BlockHash::repeat_byte(seed);
            let payload = ArcPayload::Legacy(inner);
            let block = ConsensusBlock {
                height,
                round,
                valid_round: Round::Nil,
                proposer: Address::new([seed; 20]),
                validity: Validity::Valid,
                execution_payload: payload,
                signature: None,
            };
            store.store_undecided_block(block.clone()).await.unwrap();
            blocks.push(block);
        }

        // Every block at the height is retrievable by its hash, whatever its round.
        for block in &blocks {
            let retrieved = store
                .get_undecided_block_by_height_and_block_hash(
                    height,
                    block.self_reported_block_hash(),
                )
                .await
                .unwrap();
            assert_eq!(retrieved.as_ref(), Some(block));
        }

        // An unknown hash at a populated height returns None.
        let unknown = store
            .get_undecided_block_by_height_and_block_hash(height, BlockHash::repeat_byte(0xff))
            .await
            .unwrap();
        assert!(unknown.is_none());

        // A hash present at another height is not returned for this one.
        let other_height = store
            .get_undecided_block_by_height_and_block_hash(
                Height::new(3),
                blocks[0].self_reported_block_hash(),
            )
            .await
            .unwrap();
        assert!(other_height.is_none());
    }

    #[tokio::test]
    async fn test_get_undecided_block_hashes_lists_one_round() {
        let store = create_store().await;

        let height = Height::new(2);
        let round = Round::new(1);
        let cases = [
            (height, round, 0x22u8),
            (height, round, 0x11u8),
            (height, Round::new(0), 0x33u8),
            (height, Round::new(2), 0x44u8),
            (Height::new(1), round, 0x55u8),
            (Height::new(3), round, 0x66u8),
        ];
        for (height, round, seed) in cases {
            let mut inner = arbitrary_inner_payload();
            inner.payload_inner.payload_inner.block_hash = BlockHash::repeat_byte(seed);
            let payload = ArcPayload::Legacy(inner);
            let block = ConsensusBlock {
                height,
                round,
                valid_round: Round::Nil,
                proposer: Address::new([seed; 20]),
                validity: Validity::Valid,
                execution_payload: payload,
                signature: None,
            };
            store.store_undecided_block(block).await.unwrap();
        }

        let hashes = store
            .get_undecided_block_hashes(height, round)
            .await
            .unwrap();
        assert_eq!(
            hashes,
            vec![BlockHash::repeat_byte(0x11), BlockHash::repeat_byte(0x22)],
            "only the requested round, in key order"
        );
    }

    #[tokio::test]
    async fn test_get_undecided_block_keys_lists_every_round_of_one_height() {
        let store = create_store().await;

        let height = Height::new(2);
        let cases = [
            (height, Round::new(1), 0x22u8),
            (height, Round::new(1), 0x11u8),
            (height, Round::new(0), 0x33u8),
            (height, Round::new(5), 0x44u8),
            (Height::new(1), Round::new(1), 0x55u8),
            (Height::new(3), Round::new(0), 0x66u8),
        ];
        for (height, round, seed) in cases {
            let mut inner = arbitrary_inner_payload();
            inner.payload_inner.payload_inner.block_hash = BlockHash::repeat_byte(seed);
            let payload = ArcPayload::Legacy(inner);
            let block = ConsensusBlock {
                height,
                round,
                valid_round: Round::Nil,
                proposer: Address::new([seed; 20]),
                validity: Validity::Valid,
                execution_payload: payload,
                signature: None,
            };
            store.store_undecided_block(block).await.unwrap();
        }

        let keys = store.get_undecided_block_keys(height).await.unwrap();
        assert_eq!(
            keys,
            vec![
                (Round::new(0), BlockHash::repeat_byte(0x33)),
                (Round::new(1), BlockHash::repeat_byte(0x11)),
                (Round::new(1), BlockHash::repeat_byte(0x22)),
                (Round::new(5), BlockHash::repeat_byte(0x44)),
            ],
            "every round of the requested height, in key order"
        );
        assert!(store
            .get_undecided_block_keys(Height::new(4))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_get_valid_undecided_block_by_height_and_block_hash_skips_invalid_match() {
        let store = create_store().await;

        let height = Height::new(2);
        let block_hash = BlockHash::repeat_byte(0x11);
        let mut inner = arbitrary_inner_payload();
        inner.payload_inner.payload_inner.block_hash = block_hash;
        let payload = ArcPayload::Legacy(inner);

        let invalid_block = ConsensusBlock {
            height,
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer: Address::new([0x11; 20]),
            validity: Validity::Invalid,
            execution_payload: payload,
            signature: None,
        };
        store
            .store_undecided_block(invalid_block.clone())
            .await
            .unwrap();

        let valid = store
            .get_valid_undecided_block_by_height_and_block_hash(height, block_hash)
            .await
            .unwrap();
        assert!(valid.is_none());

        let valid_block = ConsensusBlock {
            round: Round::new(1),
            proposer: Address::new([0x22; 20]),
            validity: Validity::Valid,
            ..invalid_block.clone()
        };
        store
            .store_undecided_block(valid_block.clone())
            .await
            .unwrap();

        let first = store
            .get_undecided_block_by_height_and_block_hash(height, block_hash)
            .await
            .unwrap();
        assert_eq!(first, Some(invalid_block));

        let valid = store
            .get_valid_undecided_block_by_height_and_block_hash(height, block_hash)
            .await
            .unwrap();
        assert_eq!(valid, Some(valid_block));
    }

    #[tokio::test]
    #[allow(clippy::arithmetic_side_effects, clippy::cast_possible_truncation)]
    async fn test_pending_proposal_parts_counts() {
        // no proposal parts
        let store = create_store().await;
        let counts = store.get_pending_proposal_parts_counts().await.unwrap();
        assert!(counts.is_empty());

        // proposal parts exist in multiple heights
        let height_a = Height::new(3);
        for r in 0..3 {
            let round = Round::new(r);
            let proposer = Address::new([r as u8; 20]);
            let parts = create_test_proposal_parts(height_a, round, proposer).await;
            let inserted = store
                .store_pending_proposal_parts(parts, 100, Height::new(1))
                .await
                .unwrap();

            assert!(inserted, "Proposal parts should be inserted successfully");
        }

        let height_b = Height::new(7);
        for r in 0..2 {
            let round = Round::new(10 + r);
            let proposer = Address::new([(10 + r) as u8; 20]);
            let parts = create_test_proposal_parts(height_b, round, proposer).await;
            let inserted = store
                .store_pending_proposal_parts(parts, 100, Height::new(1))
                .await
                .unwrap();

            assert!(inserted, "Proposal parts should be inserted successfully");
        }

        let counts = store.get_pending_proposal_parts_counts().await.unwrap();
        assert_eq!(counts, vec![(height_a, 3), (height_b, 2)]);
    }

    #[tokio::test]
    async fn test_pending_parts_different_proposer_get_distinct_keys() {
        let store = create_store().await;
        let height = Height::new(5);
        let round = Round::new(0);

        let parts_a = create_test_proposal_parts(height, round, Address::new([1u8; 20])).await;
        let parts_b = create_test_proposal_parts(height, round, Address::new([2u8; 20])).await;

        let inserted_a = store
            .store_pending_proposal_parts(parts_a, 100, Height::new(1))
            .await
            .unwrap();
        let inserted_b = store
            .store_pending_proposal_parts(parts_b, 100, Height::new(1))
            .await
            .unwrap();

        assert!(inserted_a);
        assert!(inserted_b);

        let pending = load_pending_parts(&store, height, round).await;

        let mut proposers = pending
            .iter()
            .map(|parts| parts.proposer().into_inner())
            .collect::<Vec<_>>();
        proposers.sort_unstable();
        assert_eq!(proposers, vec![[1u8; 20], [2u8; 20]]);
    }

    #[tokio::test]
    async fn test_pending_parts_keys_list_one_round_and_rows_load_by_key() {
        let store = create_store().await;
        let height = Height::new(5);
        let round = Round::new(1);

        let wanted = [
            create_test_proposal_parts(height, round, Address::new([1u8; 20])).await,
            create_test_proposal_parts(height, round, Address::new([2u8; 20])).await,
        ];
        let neighbours = [
            create_test_proposal_parts(height, Round::new(0), Address::new([3u8; 20])).await,
            create_test_proposal_parts(height, Round::new(2), Address::new([4u8; 20])).await,
            create_test_proposal_parts(Height::new(4), round, Address::new([5u8; 20])).await,
            create_test_proposal_parts(Height::new(6), round, Address::new([6u8; 20])).await,
        ];
        for parts in wanted.iter().chain(&neighbours) {
            assert!(store
                .store_pending_proposal_parts(parts.clone(), 100, Height::new(1))
                .await
                .unwrap());
        }

        let keys = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();
        let mut expected_keys = wanted.iter().map(|p| p.pending_key()).collect::<Vec<_>>();
        expected_keys.sort_unstable();
        assert_eq!(
            keys, expected_keys,
            "only the requested round, in key order"
        );

        for key in &keys {
            let parts = store
                .get_pending_proposal_parts_row(*key)
                .await
                .unwrap()
                .expect("listed row must load");
            assert_eq!(parts.pending_key(), *key);
            assert!(wanted.contains(&parts));
        }

        store.remove_pending_proposal_parts(keys[0]).await.unwrap();
        assert_eq!(
            store.get_pending_proposal_parts_row(keys[0]).await.unwrap(),
            None,
            "a removed row must read as absent"
        );
    }

    /// Two encodings of one stream differing only in `pol_round` decode to the same
    /// pending key, so they cannot each take a row.
    #[tokio::test]
    #[allow(deprecated)] // exercises the deprecated pol_round wire field on purpose
    async fn test_pending_parts_wire_pol_round_variants_share_one_key() {
        use arc_consensus_types::codec::proto::{decode_proposal_parts, encode_proposal_parts};

        let store = create_store().await;
        let height = Height::new(5);
        let round = Round::new(2);
        let proposer = Address::new([1u8; 20]);
        let signature = Signature::from_bytes([0u8; 64]);

        let parts = ProposalParts::new(vec![
            ProposalPart::Init(ProposalInit::new(height, round, Round::Nil, proposer)),
            ProposalPart::Data(ProposalData::new(Bytes::from_static(b"test data"))),
            ProposalPart::Fin(ProposalFin::new(signature)),
        ])
        .unwrap();

        let proto = encode_proposal_parts(&parts).unwrap();
        assert_eq!(proto.init.as_ref().unwrap().pol_round, None);

        let mut mutated = proto.clone();
        mutated.init.as_mut().unwrap().pol_round = Some(0);

        let parts_a = decode_proposal_parts(proto).unwrap();
        let parts_b = decode_proposal_parts(mutated).unwrap();

        assert_eq!(parts_b.init().pol_round, Round::Nil);
        assert_eq!(parts_a.pending_key(), parts_b.pending_key());

        let inserted = store
            .store_pending_proposal_parts(parts_a, 100, Height::new(1))
            .await
            .unwrap();
        assert!(inserted);

        // Shares parts_a's key, so the write upserts that row instead of taking a new one.
        // The return value only reports spare capacity, so the row count below is the signal.
        let _ = store
            .store_pending_proposal_parts(parts_b, 100, Height::new(1))
            .await
            .unwrap();

        let pending = store
            .get_pending_proposal_parts_keys(height, round)
            .await
            .unwrap();

        assert_eq!(pending.len(), 1);
    }

    /// A row written before `pol_round` normalization is keyed by a digest the decoded
    /// parts no longer reproduce. Removal goes by the stored key, so such a row still
    /// releases its slot in the capped table once the round replays it.
    #[tokio::test]
    async fn test_legacy_pending_rows_do_not_block_capacity_after_replay() {
        let store = create_store().await;
        let current_height = Height::new(5);
        let legacy_height = Height::new(6);
        let round = Round::new(0);
        let proposer = Address::new([1u8; 20]);
        let signature = Signature::from_bytes([0u8; 64]);
        let max_pending_parts = 2;

        // Rows as the previous build wrote them: keyed on a non-nil pol_round.
        for pol_round in [Round::new(0), Round::new(1)] {
            let parts = ProposalParts::new(vec![
                ProposalPart::Init(ProposalInit::new(legacy_height, round, pol_round, proposer)),
                ProposalPart::Data(ProposalData::new(Bytes::from_static(b"legacy data"))),
                ProposalPart::Fin(ProposalFin::new(signature)),
            ])
            .unwrap();

            let key = parts.pending_key();
            let value = encode_proposal_parts(&parts).unwrap();
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
                table.insert(key, value).unwrap();
            }
            tx.commit().unwrap();
        }

        assert_eq!(store.get_pending_proposal_parts_count().await.unwrap(), 2);

        // Startup keeps both rows: they sit within the allowed height range and the
        // count is exactly the cap.
        let removed = store
            .enforce_pending_proposals_limit(max_pending_parts, current_height)
            .await
            .unwrap();
        assert!(removed.is_empty());

        let keys = store
            .get_pending_proposal_parts_keys(legacy_height, round)
            .await
            .unwrap();
        let replayed = load_pending_parts(&store, legacy_height, round).await;
        assert_eq!(replayed.len(), 2);
        assert!(replayed
            .iter()
            .all(|parts| parts.init().pol_round == Round::Nil));

        // The decoded parts of both rows now hash to one key, so only the listed key
        // tells the two rows apart.
        assert_eq!(replayed[0].pending_key(), replayed[1].pending_key());
        assert_ne!(keys[0], keys[1]);

        for key in keys {
            store.remove_pending_proposal_parts(key).await.unwrap();
        }

        assert_eq!(store.get_pending_proposal_parts_count().await.unwrap(), 0);

        let next =
            create_test_proposal_parts(legacy_height, Round::new(1), Address::new([9u8; 20])).await;
        assert!(
            store
                .store_pending_proposal_parts(next, max_pending_parts, current_height)
                .await
                .unwrap(),
            "replayed legacy rows must release pending-table capacity"
        );
    }

    #[tokio::test]
    async fn test_pending_parts_exact_duplicate_is_idempotent() {
        let store = create_store().await;
        let height = Height::new(5);
        let round = Round::new(0);
        let proposer = Address::new([1u8; 20]);

        let parts = create_test_proposal_parts(height, round, proposer).await;

        let inserted_first = store
            .store_pending_proposal_parts(parts.clone(), 100, Height::new(1))
            .await
            .unwrap();
        let inserted_second = store
            .store_pending_proposal_parts(parts, 100, Height::new(1))
            .await
            .unwrap();

        assert!(inserted_first);
        assert!(inserted_second);

        let pending = load_pending_parts(&store, height, round).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].proposer(), proposer);
    }

    #[tokio::test]
    async fn test_pending_parts_different_signature_get_distinct_keys() {
        let store = create_store().await;
        let height = Height::new(5);
        let round = Round::new(0);
        let proposer = Address::new([1u8; 20]);

        let build = |signature| {
            ProposalParts::new(vec![
                ProposalPart::Init(ProposalInit::new(height, round, Round::Nil, proposer)),
                ProposalPart::Data(ProposalData::new(Bytes::from_static(b"test data"))),
                ProposalPart::Fin(ProposalFin::new(signature)),
            ])
            .unwrap()
        };

        let parts_a = build(Signature::from_bytes([1u8; 64]));
        let parts_b = build(Signature::from_bytes([2u8; 64]));

        assert!(store
            .store_pending_proposal_parts(parts_a, 100, Height::new(1))
            .await
            .unwrap());
        assert!(store
            .store_pending_proposal_parts(parts_b, 100, Height::new(1))
            .await
            .unwrap());

        let pending = load_pending_parts(&store, height, round).await;

        let mut signatures = pending
            .iter()
            .map(|parts| parts.fin().signature.to_bytes())
            .collect::<Vec<_>>();
        signatures.sort_unstable();
        assert_eq!(signatures, vec![[1u8; 64], [2u8; 64]]);
    }

    /// At capacity, a later variant is declined rather than displacing the entry
    /// already held for the same height and round.
    #[tokio::test]
    async fn test_pending_parts_variant_cannot_displace_entry_at_capacity() {
        let store = create_store().await;
        let height = Height::new(1);
        let round = Round::new(0);
        let first_proposer = Address::new([1u8; 20]);

        let first = create_test_proposal_parts(height, round, first_proposer).await;
        let variant = create_test_proposal_parts(height, round, Address::new([2u8; 20])).await;

        // Capacity of one: the first entry fills the table.
        assert!(store
            .store_pending_proposal_parts(first, 1, height)
            .await
            .unwrap());
        assert!(
            !store
                .store_pending_proposal_parts(variant, 1, height)
                .await
                .unwrap(),
            "table is full, the variant must be declined"
        );

        let pending = load_pending_parts(&store, height, round).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].proposer(),
            first_proposer,
            "the entry already held must survive"
        );
    }

    #[tokio::test]
    async fn test_prune_historical_certs() {
        let store = create_store().await;

        // Insert dummy values at heights 1 to 4.
        store_blocks_at_heights(&store, &[1, 2, 3, 4]).await;

        let pruned = store.prune_historical_certs(Height::new(3)).await.unwrap();
        assert_eq!(pruned.len(), 2);
        assert_eq!(pruned, vec![Height::new(1), Height::new(2)]);

        // Verify certificates are pruned but blocks remain.
        for h in 1..=4 {
            let height = Height::new(h);
            let cert_exists = store.get_certificate(Some(height)).await.unwrap().is_some();
            let block_exists = store.get_payload(height).await.unwrap().is_some();

            if h < 3 {
                assert!(!cert_exists, "Certificate at height {} should be pruned", h);
                assert!(block_exists, "Block at height {} should still exist", h);
            } else {
                assert!(
                    cert_exists,
                    "Certificate at height {} should be retained",
                    h
                );
                assert!(block_exists, "Block at height {} should still exist", h);
            }
        }

        assert_eq!(store.min_height().await.unwrap().unwrap().as_u64(), 3);
        assert_eq!(store.max_height().await.unwrap().unwrap().as_u64(), 4);
    }

    #[tokio::test]
    async fn test_prune_certs_then_blocks() {
        let store = create_store().await;

        let retain_height = 50u64;
        let heights_to_insert = vec![1, 29, 30, 49, 50, 51, 129, 130];
        let max_height = heights_to_insert.iter().max().unwrap().to_owned();
        let heights_to_retain = heights_to_insert
            .iter()
            .filter(|&h| *h >= retain_height)
            .map(|&h| Height::new(h))
            .collect::<Vec<_>>();
        let heights_to_prune = heights_to_insert
            .iter()
            .filter(|&h| *h < retain_height)
            .map(|&h| Height::new(h))
            .collect::<Vec<_>>();

        store_blocks_at_heights(&store, &heights_to_insert).await;

        // Verify all blocks exist before pruning.
        for h in heights_to_insert.iter() {
            let height = Height::new(*h);
            assert!(
                store.get_payload(height).await.unwrap().is_some(),
                "Block at height {} should exist before pruning",
                h
            );
            assert!(
                store.get_certificate(Some(height)).await.unwrap().is_some(),
                "Certificate at height {} should exist before pruning",
                h
            );
        }

        // Prune historical certificates up to retain_height.
        let pruned_certs = store
            .prune_historical_certs(Height::new(retain_height))
            .await
            .unwrap();
        assert_eq!(pruned_certs, heights_to_prune);

        // After cert pruning, blocks are still there.
        for h in heights_to_prune.iter() {
            assert!(
                store.get_certificate(Some(*h)).await.unwrap().is_none(),
                "Certificate at height {} should be pruned (< retain_height)",
                h
            );
            assert!(
                store.get_payload(*h).await.unwrap().is_some(),
                "Block at height {} should still exist after cert pruning",
                h
            );
        }
        for h in heights_to_retain.iter() {
            assert!(
                store.get_certificate(Some(*h)).await.unwrap().is_some(),
                "Certificate at height {} should be retained (>= retain_height)",
                h
            );
            assert!(
                store.get_payload(*h).await.unwrap().is_some(),
                "Block at height {} should still exist",
                h
            );
        }

        assert_eq!(
            store.min_height().await.unwrap().unwrap().as_u64(),
            retain_height
        );
        assert_eq!(
            store.max_height().await.unwrap().unwrap().as_u64(),
            max_height
        );

        let amnesia_retain_height = heights_to_insert
            .iter()
            .max()
            .unwrap()
            .to_owned()
            .saturating_sub(Db::RETH_AMNESIA_HEIGHT_COUNT);
        let amn_heights_to_retain: Vec<Height> = heights_to_insert
            .iter()
            .filter(|&h| *h >= amnesia_retain_height)
            .map(|&h| Height::new(h))
            .collect();
        let amn_heights_to_prune: Vec<Height> = heights_to_insert
            .iter()
            .filter(|&h| *h < amnesia_retain_height)
            .map(|&h| Height::new(h))
            .collect();

        let pruned_blocks = store.prune_blocks().await.unwrap();
        assert_eq!(pruned_blocks, amn_heights_to_prune);

        // Verify blocks below 30 are pruned; 30 and above retained.
        for h in amn_heights_to_prune.iter() {
            assert!(
                store.get_payload(*h).await.unwrap().is_none(),
                "Block at height {} should be pruned (< 30)",
                h
            );
        }
        for h in amn_heights_to_retain.iter() {
            assert!(
                store.get_payload(*h).await.unwrap().is_some(),
                "Block at height {} should be retained (>= 30)",
                h
            );
        }

        // Certificates still define bounds.
        assert_eq!(
            store.min_height().await.unwrap().unwrap().as_u64(),
            retain_height
        );
        assert_eq!(
            store.max_height().await.unwrap().unwrap().as_u64(),
            max_height
        );
    }

    #[tokio::test]
    async fn test_prune_blocks() {
        let store = create_store().await;

        let retain_height = 50u64;
        let max_height = retain_height + Db::RETH_AMNESIA_HEIGHT_COUNT;

        let heights_to_insert = vec![
            retain_height.saturating_sub(2),
            retain_height.saturating_sub(1),
            retain_height,
            retain_height + 1,
            retain_height + 10,
            max_height,
        ];

        let heights_to_retain = heights_to_insert
            .iter()
            .filter(|&h| *h >= retain_height)
            .map(|&h| Height::new(h))
            .collect::<Vec<_>>();
        let heights_to_prune = heights_to_insert
            .iter()
            .filter(|&h| *h < retain_height)
            .map(|&h| Height::new(h))
            .collect::<Vec<_>>();

        store_blocks_at_heights(&store, &heights_to_insert).await;

        // Verify all blocks exist before pruning.
        for &h in heights_to_insert.iter() {
            let height = Height::new(h);
            assert!(
                store.get_payload(height).await.unwrap().is_some(),
                "Block at height {} should exist before pruning",
                h
            );
        }

        let pruned = store.prune_blocks().await.unwrap();

        assert_eq!(pruned.len(), heights_to_prune.len(),
            "Expected {} blocks to be pruned, but {} were pruned. retain_height={}, RETH_AMNESIA_HEIGHT_COUNT={}",
            heights_to_prune.len(), pruned.len(), retain_height, Db::RETH_AMNESIA_HEIGHT_COUNT);
        assert_eq!(pruned, heights_to_prune);

        for height in heights_to_prune.iter() {
            assert!(
                store.get_payload(*height).await.unwrap().is_none(),
                "Block at height {} should be pruned (< retain_height {})",
                height,
                retain_height,
            );
        }

        for height in heights_to_retain.iter() {
            assert!(
                store.get_payload(*height).await.unwrap().is_some(),
                "Block at height {} should be retained (>= retain_height {})",
                height,
                retain_height,
            );
        }

        assert_eq!(
            store.min_height().await.unwrap().unwrap().as_u64(),
            *heights_to_insert.iter().min().unwrap() // min height is based on certificates, which are not pruned here
        );
        assert_eq!(
            store.max_height().await.unwrap().unwrap(),
            Height::new(max_height)
        );
    }

    #[tokio::test]
    async fn test_prune_blocks_with_empty_store() {
        let store = create_store().await;

        let pruned = store.prune_blocks().await.unwrap();
        assert!(pruned.is_empty());

        assert_eq!(store.min_height().await.unwrap(), None);
        assert_eq!(store.max_height().await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_prune_blocks_with_few_blocks() {
        let store = create_store().await;

        let max_test_height = Db::RETH_AMNESIA_HEIGHT_COUNT / 2;

        let heights = (1..=max_test_height).collect::<Vec<_>>();
        store_blocks_at_heights(&store, &heights).await;

        let pruned = store.prune_blocks().await.unwrap();
        assert!(
            pruned.is_empty(),
            "No blocks should be pruned when max_height < RETH_AMNESIA_HEIGHT_COUNT (max_height={}, RETH_AMNESIA_HEIGHT_COUNT={})",
            max_test_height, Db::RETH_AMNESIA_HEIGHT_COUNT
        );

        for h in 1..=max_test_height {
            let height = Height::new(h);
            assert!(
                store.get_payload(height).await.unwrap().is_some(),
                "Block at height {} should be retained",
                h
            );
        }
    }

    #[tokio::test]
    async fn test_prune_historical_certs_batch_cap() {
        let store = create_store().await;

        let limit = Db::PRUNE_BATCH_LIMIT as u64;
        let retain_height = limit + 50; // more than the limit
        let curr_height = retain_height + 2;

        let mut heights = Vec::new();
        heights.extend(1..=curr_height); // insert some above retain_height

        store_blocks_at_heights(&store, &heights).await;

        let pruned1 = store
            .prune_historical_certs(Height::new(retain_height))
            .await
            .unwrap();
        assert_eq!(pruned1.len() as u64, limit);
        let expected1 = (1..=limit).map(Height::new).collect::<Vec<_>>();
        assert_eq!(expected1, pruned1);

        let pruned2 = store
            .prune_historical_certs(Height::new(retain_height))
            .await
            .unwrap();
        assert_eq!(pruned2.len() as u64, retain_height - 1 - limit);
        let expected2 = ((limit + 1)..retain_height)
            .map(Height::new)
            .collect::<Vec<_>>();
        assert_eq!(pruned2, expected2);

        assert_eq!(
            store.min_height().await.unwrap().unwrap(),
            Height::new(retain_height)
        );
        assert_eq!(
            store.max_height().await.unwrap().unwrap(),
            Height::new(retain_height + 2)
        );

        for h in 1..retain_height {
            let height = Height::new(h);
            assert!(
                store.get_payload(height).await.unwrap().is_some(),
                "Block at height {} should still exist after cert pruning",
                h
            );
        }
    }

    #[tokio::test]
    async fn test_prune_blocks_batch_cap() {
        let store = create_store().await;

        let limit = Db::PRUNE_BATCH_LIMIT as u64;
        let curr_height = limit + Db::RETH_AMNESIA_HEIGHT_COUNT + 10; // more than one batch
        let retain_height = curr_height - Db::RETH_AMNESIA_HEIGHT_COUNT;

        let mut heights = Vec::new();
        heights.extend(1..=curr_height);

        store_blocks_at_heights(&store, &heights).await;

        let pruned1 = store.prune_blocks().await.unwrap();
        assert_eq!(pruned1.len() as u64, limit);
        let expected1 = (1..=limit).map(Height::new).collect::<Vec<_>>();
        assert_eq!(pruned1, expected1);

        let pruned2 = store.prune_blocks().await.unwrap();
        assert_eq!(pruned2.len() as u64, retain_height - 1 - limit);
        let expected2 = ((limit + 1)..retain_height)
            .map(Height::new)
            .collect::<Vec<_>>();
        assert_eq!(pruned2, expected2);

        for h in 1..retain_height {
            let height = Height::new(h);
            assert!(
                store.get_payload(height).await.unwrap().is_none(),
                "Block at height {} should be pruned (< retain_height {})",
                h,
                retain_height
            );
        }
        for h in retain_height..=curr_height {
            let height = Height::new(h);
            assert!(
                store.get_payload(height).await.unwrap().is_some(),
                "Block at height {} should be retained (>= retain_height {})",
                h,
                retain_height
            );
        }

        // Certificates still define bounds, unchanged by block pruning
        assert_eq!(store.min_height().await.unwrap().unwrap(), Height::new(1));
        assert_eq!(
            store.max_height().await.unwrap().unwrap(),
            Height::new(curr_height)
        );
    }

    async fn store_proposal_monitor_at_height(store: &Store, height: Height) {
        let monitor = ProposalMonitor::new(height, Address::new([0u8; 20]), SystemTime::now());
        store.store_proposal_monitor_data(monitor).await.unwrap();
    }

    async fn store_empty_misbehavior_evidence_at_height(store: &Store, height: Height) {
        store
            .store_misbehavior_evidence(StoredMisbehaviorEvidence::empty(height))
            .await
            .unwrap();
    }

    async fn append_invalid_payload_at_height(store: &Store, height: Height) {
        append_invalid_payload_with_reason(store, height, 0, "test").await;
    }

    async fn append_invalid_payload_with_reason(
        store: &Store,
        height: Height,
        round: u32,
        reason: &str,
    ) {
        let payload = InvalidPayload::new_without_payload(
            height,
            Round::new(round),
            Address::new([0u8; 20]),
            reason,
        );
        store.append_invalid_payload(payload).await.unwrap();
    }

    fn payload_reasons(stored: &StoredInvalidPayloads) -> Vec<String> {
        stored.payloads.iter().map(|p| p.reason.clone()).collect()
    }

    #[tokio::test]
    async fn test_prune_proposal_monitor_data() {
        let store = create_store().await;

        let heights = [1u64, 2, 3, 4];
        for h in heights.iter() {
            store_block_at_height(&store, Height::new(*h)).await;
            store_proposal_monitor_at_height(&store, Height::new(*h)).await;
        }

        let pruned = store
            .prune_proposal_monitor_data(Height::new(3))
            .await
            .unwrap();
        assert_eq!(pruned, vec![Height::new(1), Height::new(2)]);

        for h in heights.iter() {
            let height = Height::new(*h);
            let exists = store
                .get_proposal_monitor_data(Some(height))
                .await
                .unwrap()
                .is_some();
            if *h < 3 {
                assert!(!exists, "Proposal monitor at height {h} should be pruned");
            } else {
                assert!(exists, "Proposal monitor at height {h} should be retained");
            }
        }
    }

    #[tokio::test]
    async fn test_prune_misbehavior_evidence() {
        let store = create_store().await;

        let heights = [1u64, 2, 3, 4];
        for h in heights.iter() {
            store_block_at_height(&store, Height::new(*h)).await;
            store_empty_misbehavior_evidence_at_height(&store, Height::new(*h)).await;
        }

        let pruned = store
            .prune_misbehavior_evidence(Height::new(3))
            .await
            .unwrap();
        assert_eq!(pruned, vec![Height::new(1), Height::new(2)]);

        // Re-running with the same retain_height must be a no-op once rows are gone.
        let pruned_again = store
            .prune_misbehavior_evidence(Height::new(3))
            .await
            .unwrap();
        assert!(pruned_again.is_empty());

        // Raising retain_height must still find the remaining rows at heights 3 and 4.
        let pruned_more = store
            .prune_misbehavior_evidence(Height::new(5))
            .await
            .unwrap();
        assert_eq!(pruned_more, vec![Height::new(3), Height::new(4)]);
    }

    #[tokio::test]
    async fn test_prune_invalid_payloads() {
        let store = create_store().await;

        let heights = [1u64, 2, 3, 4];
        for h in heights.iter() {
            store_block_at_height(&store, Height::new(*h)).await;
            append_invalid_payload_at_height(&store, Height::new(*h)).await;
        }

        let pruned = store.prune_invalid_payloads(Height::new(3)).await.unwrap();
        assert_eq!(pruned, vec![Height::new(1), Height::new(2)]);

        let pruned_again = store.prune_invalid_payloads(Height::new(3)).await.unwrap();
        assert!(pruned_again.is_empty());

        let pruned_more = store.prune_invalid_payloads(Height::new(5)).await.unwrap();
        assert_eq!(pruned_more, vec![Height::new(3), Height::new(4)]);
    }

    #[tokio::test]
    async fn test_append_invalid_payload_caps_per_height() {
        use crate::invalid_payloads::MAX_INVALID_PAYLOADS_PER_HEIGHT;

        let store = create_store().await;
        let height = Height::new(1);
        store_block_at_height(&store, height).await;

        // Append well past the cap at a single height.
        for _ in 0..MAX_INVALID_PAYLOADS_PER_HEIGHT.saturating_add(5) {
            append_invalid_payload_at_height(&store, height).await;
        }

        let stored = store
            .get_invalid_payloads(Some(height))
            .await
            .unwrap()
            .expect("height should have invalid payloads");
        assert_eq!(stored.payloads.len(), MAX_INVALID_PAYLOADS_PER_HEIGHT);
    }

    #[tokio::test]
    async fn test_prune_proposal_monitor_data_batch_cap() {
        let store = create_store().await;

        let limit = Db::PRUNE_BATCH_LIMIT as u64;
        let retain_height = limit + 50;
        let curr_height = retain_height + 2;

        for h in 1..=curr_height {
            let height = Height::new(h);
            store_block_at_height(&store, height).await;
            store_proposal_monitor_at_height(&store, height).await;
        }

        let pruned1 = store
            .prune_proposal_monitor_data(Height::new(retain_height))
            .await
            .unwrap();
        assert_eq!(pruned1.len() as u64, limit);
        let expected1 = (1..=limit).map(Height::new).collect::<Vec<_>>();
        assert_eq!(pruned1, expected1);

        let pruned2 = store
            .prune_proposal_monitor_data(Height::new(retain_height))
            .await
            .unwrap();
        assert_eq!(pruned2.len() as u64, retain_height - 1 - limit);
        let expected2 = ((limit + 1)..retain_height)
            .map(Height::new)
            .collect::<Vec<_>>();
        assert_eq!(pruned2, expected2);

        for h in 1..retain_height {
            let exists = store
                .get_proposal_monitor_data(Some(Height::new(h)))
                .await
                .unwrap()
                .is_some();
            assert!(!exists, "Proposal monitor at height {h} should be pruned");
        }
        for h in retain_height..=curr_height {
            let exists = store
                .get_proposal_monitor_data(Some(Height::new(h)))
                .await
                .unwrap()
                .is_some();
            assert!(exists, "Proposal monitor at height {h} should be retained");
        }
    }

    async fn store_block_at_height(store: &Store, height: Height) {
        let round = Round::new(0);
        let payload = arbitrary_legacy_payload();
        let block_hash = payload.block_hash();
        let value_id = ValueId::new(block_hash);
        let cert = CommitCertificate::<ArcContext>::new(height, round, value_id, vec![]);
        let block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer: Address::new([0u8; 20]),
            validity: Validity::Valid,
            execution_payload: payload,
            signature: None,
        };
        store
            .store_decided_block(cert, block.execution_payload, block.proposer)
            .await
            .unwrap();
    }

    /// Helper function to store blocks at multiple heights
    async fn store_blocks_at_heights(store: &Store, heights: &[u64]) {
        for &h in heights {
            store_block_at_height(store, Height::new(h)).await;
        }
    }

    #[tokio::test]
    async fn test_min_decided_value_height() {
        let store = create_store().await;

        let heights = [Height::new(42), Height::new(10), Height::new(99)];

        for &h in &heights {
            store_block_at_height(&store, h).await;
        }

        let min_height = store.min_height().await;
        assert!(min_height.is_ok());
        assert_eq!(min_height.unwrap(), Some(Height::new(10)));
    }

    #[tokio::test]
    async fn test_history_min_height_is_absent_on_empty_store() {
        let store = create_store().await;

        assert_eq!(store.history_min_height().await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_history_min_height_defaults_to_first_certificate() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[10, 11, 12]).await;

        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(10))
        );
    }

    #[tokio::test]
    async fn test_history_min_height_uses_pipeline_sync_floor() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[10, 11, 50, 51, 52]).await;
        store
            .advance_history_min_height(Height::new(50))
            .await
            .unwrap();

        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(50))
        );
    }

    #[tokio::test]
    async fn test_history_min_height_only_advances() {
        let store = create_store().await;
        store
            .advance_history_min_height(Height::new(50))
            .await
            .unwrap();
        store
            .advance_history_min_height(Height::new(40))
            .await
            .unwrap();

        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(50))
        );
    }

    #[tokio::test]
    async fn test_history_min_height_holds_when_pruning_empties_certificates() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[10, 11, 12]).await;

        store.prune_historical_certs(Height::new(20)).await.unwrap();

        assert_eq!(store.min_height().await.unwrap(), None);
        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(20))
        );
    }

    #[tokio::test]
    async fn test_history_min_height_follows_partially_pruned_certificates() {
        let store = create_store().await;
        let limit = Db::PRUNE_BATCH_LIMIT as u64;
        let retain_height = limit + 50; // more than the limit
        store_blocks_at_heights(&store, &(1..=(retain_height + 2)).collect::<Vec<_>>()).await;

        // A single batch caps out below retain_height, leaving certificates in between.
        store
            .prune_historical_certs(Height::new(retain_height))
            .await
            .unwrap();

        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(limit + 1))
        );
    }

    #[tokio::test]
    async fn test_max_decided_value_height() {
        let store = create_store().await;

        let heights = [Height::new(2), Height::new(100), Height::new(99)];

        for &h in &heights {
            store_block_at_height(&store, h).await;
        }

        let max_height = store.max_height().await;
        assert!(max_height.is_ok());
        assert_eq!(max_height.unwrap(), Some(Height::new(100)));
    }

    #[tokio::test]
    async fn test_clean_stale_consensus_data() {
        let store = create_store().await;

        // Create undecided blocks at height 2 for rounds 1 and 2
        let height = Height::new(2);
        let payload = arbitrary_legacy_payload();
        for r in 1..=2 {
            let round = Round::new(r as u32);
            let block = ConsensusBlock {
                height,
                round,
                valid_round: Round::Nil,
                proposer: Address::new([r; 20]),
                validity: Validity::Valid,
                execution_payload: payload.clone(),
                signature: None,
            };
            store.store_undecided_block(block).await.unwrap();

            // Check undecided blocks exist
            let undecided_blocks = store.get_undecided_blocks(height, round).await.unwrap();
            assert!(
                undecided_blocks.len() == 1,
                "1 undecided block should exist at height {} and round {}",
                height,
                r
            );
        }

        let height = Height::new(3);
        // Create two pending proposal parts at height 3 for rounds 1 and 2
        for p in 1..=2 {
            let proposer = Address::new([p; 20]);
            let round = Round::new(p as u32);
            let parts = create_test_proposal_parts(height, round, proposer).await;
            let inserted = store
                .store_pending_proposal_parts(parts, 100, Height::new(1))
                .await
                .unwrap();
            assert!(
                inserted,
                "Proposal parts should be inserted successfully at height {} and round {}",
                height, round
            );

            // Check pending parts exist
            let pending_parts = store
                .get_pending_proposal_parts_keys(height, round)
                .await
                .unwrap();
            assert!(
                pending_parts.len() == 1,
                "1 pending part should exist at height {} and round {}",
                height,
                round
            );
        }

        // Clean stale data up to height 2
        // Simulates decision at height 2, undecided blocks at height 2 should be removed, pending parts at height 3 should be kept
        store
            .clean_stale_consensus_data(Height::new(2))
            .await
            .unwrap();

        // Check undecided blocks are removed
        for r in 1..=2 {
            let undecided_blocks = store
                .get_undecided_blocks(Height::new(2), Round::new(r as u32))
                .await
                .unwrap();
            assert!(
                undecided_blocks.is_empty(),
                "Undecided block should be removed at height {} and round {}",
                height,
                r
            );
        }

        // Check pending parts are kept
        for r in 1..=2 {
            let pending_parts = store
                .get_pending_proposal_parts_keys(Height::new(3), Round::new(r as u32))
                .await
                .unwrap();
            assert!(
                pending_parts.len() == 1,
                "1 pending part should exist at height {} and round {}",
                height,
                r
            );
        }
    }

    async fn test_enforce_pending_limit_on_insert(
        max_pending: usize,
        current_height: u64,
        proposals_to_insert: Vec<(u64, u32)>,
        proposal_to_reject: (u64, u32),
    ) {
        let dir = tempdir().unwrap();
        let store = Store::open(
            dir.path().join("db"),
            DbMetrics::default(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap();

        let current_height = Height::new(current_height);
        let proposer = Address::new([1; 20]);

        // Fill the table with proposals
        for (h, r) in &proposals_to_insert {
            let height = Height::new(*h);
            let round = Round::new(*r);
            let parts = create_test_proposal_parts(height, round, proposer).await;
            let inserted = store
                .store_pending_proposal_parts(parts, max_pending, current_height)
                .await
                .unwrap();
            assert!(
                inserted,
                "Proposal at height {h} and round {r} should be inserted",
            );
        }

        // Verify we have max_pending entries
        let counts = store.get_pending_proposal_parts_counts().await.unwrap();
        let total: usize = counts.iter().map(|(_, count)| count).sum();
        assert_eq!(
            total, max_pending,
            "Should have exactly {} entries",
            max_pending
        );

        // Try to add one more proposal (should be rejected)
        let height_reject = Height::new(proposal_to_reject.0);
        let round_reject = Round::new(proposal_to_reject.1);
        let parts_reject = create_test_proposal_parts(height_reject, round_reject, proposer).await;
        let inserted = store
            .store_pending_proposal_parts(parts_reject, max_pending, current_height)
            .await
            .unwrap();
        assert!(
            !inserted,
            "Proposal at height {} and round {} should be rejected",
            proposal_to_reject.0, proposal_to_reject.1
        );

        // Verify the extra proposal was NOT added (still max_pending entries)
        let counts = store.get_pending_proposal_parts_counts().await.unwrap();
        let total: usize = counts.iter().map(|(_, count)| count).sum();
        assert_eq!(
            total, max_pending,
            "Should still have exactly {} entries, extra was rejected",
            max_pending
        );

        // Verify that the rejected proposal is not in the table
        let parts_at_reject = store
            .get_pending_proposal_parts_keys(height_reject, round_reject)
            .await
            .unwrap();
        assert_eq!(
            parts_at_reject.len(),
            0,
            "Proposal at height {} and round {} should not be stored",
            proposal_to_reject.0,
            proposal_to_reject.1
        );

        // Verify all original proposals are still there
        for (h, r) in &proposals_to_insert {
            let height = Height::new(*h);
            let round = Round::new(*r);
            let parts = store
                .get_pending_proposal_parts_keys(height, round)
                .await
                .unwrap();
            assert_eq!(
                parts.len(),
                1,
                "Proposal at height {h} and round {r} should be stored",
            );
        }

        drop(store);
        dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_enforce_pending_limit_on_insert_cases() {
        // Test with new proposal at height further in the future than max_pending
        test_enforce_pending_limit_on_insert(
            4,
            10,
            vec![(10, 0), (11, 0), (12, 0), (13, 0)],
            (14, 0),
        )
        .await;

        // Test with new proposal at height within max_pending range, rejected due to multiple proposals at the same height
        test_enforce_pending_limit_on_insert(
            4,
            20,
            vec![(20, 0), (20, 1), (21, 0), (22, 0)],
            (23, 0),
        )
        .await;
    }

    #[allow(clippy::arithmetic_side_effects)]
    async fn test_enforce_pending_limit_on_startup(
        initial_proposals: Vec<(u64, u32)>,
        current_height: u64,
        max_pending: usize,
        expected_remaining: Vec<(u64, u32)>,
    ) {
        let dir = tempdir().unwrap();
        let store = Store::open(
            dir.path().join("db"),
            DbMetrics::default(),
            DbUpgrade::Skip,
            TEST_CACHE_SIZE,
        )
        .await
        .unwrap();

        let proposer = Address::new([1; 20]);

        // Insert initial proposals (without any limit enforcement)
        for (h, r) in &initial_proposals {
            let height = Height::new(*h);
            let round = Round::new(*r);
            let parts = create_test_proposal_parts(height, round, proposer).await;
            // Use a very high max_pending to bypass limit during insertion
            let inserted = store
                .store_pending_proposal_parts(parts, 1000, Height::new(0))
                .await
                .unwrap();
            assert!(
                inserted,
                "Proposal at height {h} and round {r} should be inserted",
            );
        }

        // Verify all proposals were inserted
        let counts = store.get_pending_proposal_parts_counts().await.unwrap();
        let total: usize = counts.iter().map(|(_, count)| count).sum();
        assert_eq!(
            total,
            initial_proposals.len(),
            "Should have {} initial entries",
            initial_proposals.len()
        );

        // Enforce limit on startup
        let current_height = Height::new(current_height);
        let removed = store
            .enforce_pending_proposals_limit(max_pending, current_height)
            .await
            .unwrap();

        // Verify the number of removed proposals matches expectation
        let expected_removed_count = initial_proposals.len() - expected_remaining.len();
        assert_eq!(
            removed.len(),
            expected_removed_count,
            "Should have removed {} entries",
            expected_removed_count
        );

        // Verify the correct number of proposals remain
        let counts = store.get_pending_proposal_parts_counts().await.unwrap();
        let total: usize = counts.iter().map(|(_, count)| count).sum();
        assert_eq!(
            total,
            expected_remaining.len(),
            "Should have {} entries after cleanup",
            expected_remaining.len()
        );

        // Verify that expected proposals are present
        for (h, r) in &expected_remaining {
            let height = Height::new(*h);
            let round = Round::new(*r);
            let parts = store
                .get_pending_proposal_parts_keys(height, round)
                .await
                .unwrap();
            assert_eq!(
                parts.len(),
                1,
                "Expected proposal at height {} round {} should be present",
                h,
                r
            );
        }

        // Verify that non-expected proposals are absent
        for (h, r) in &initial_proposals {
            if !expected_remaining.contains(&(*h, *r)) {
                let height = Height::new(*h);
                let round = Round::new(*r);
                let parts = store
                    .get_pending_proposal_parts_keys(height, round)
                    .await
                    .unwrap();
                assert_eq!(
                    parts.len(),
                    0,
                    "Unexpected proposal at height {} round {} should be removed",
                    h,
                    r
                );
            }
        }

        drop(store);
        dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_enforce_pending_limit_on_startup_cases() {
        // Remove stale entries (height < current_height)
        // current_height=10 means processing height 10
        // Stale: height < 10 (so 8, 9)
        // Keep (10, 0), (11, 0), (12, 0)
        test_enforce_pending_limit_on_startup(
            vec![(8, 0), (9, 0), (10, 0), (11, 0), (12, 0)],
            10,
            5,
            vec![(10, 0), (11, 0), (12, 0)],
        )
        .await;

        // Remove entries too far in the future
        // current_height=10, max_pending=3 allows to keep (10, 0), (11, 0), (12, 0)
        test_enforce_pending_limit_on_startup(
            vec![(10, 0), (11, 0), (12, 0), (13, 0), (20, 0)],
            10,
            3,
            vec![(10, 0), (11, 0), (12, 0)],
        )
        .await;

        // Trim to max_pending when within range but exceeds limit
        // current_height=10, max_pending=3 allows to keep (10, 0), (11, 0), (12, 0)
        test_enforce_pending_limit_on_startup(
            vec![(10, 0), (11, 0), (12, 0), (13, 0), (14, 0)],
            10,
            3,
            vec![(10, 0), (11, 0), (12, 0)],
        )
        .await;

        // Mixed scenario - stale, within range, and too far
        // current_height=10, max_pending=3 allows to keep (10, 0), (11, 0), (12, 0)
        test_enforce_pending_limit_on_startup(
            vec![
                (5, 0),  // stale (height < 10)
                (9, 0),  // stale (height < 10)
                (10, 0), // within range
                (11, 0), // within range
                (12, 0), // within range
                (13, 0), // too far (> 10 + 3 - 1 = 12)
                (20, 0), // too far
            ],
            10,
            3,
            vec![(10, 0), (11, 0), (12, 0)],
        )
        .await;

        // Same height, different rounds
        // current_height=10, max_pending=3 allows to keep (10, 0), (10, 1), (10, 2)
        test_enforce_pending_limit_on_startup(
            vec![(10, 0), (10, 1), (10, 2), (10, 3), (10, 4)],
            10,
            3,
            vec![(10, 0), (10, 1), (10, 2)],
        )
        .await;
    }

    /// Drop the page wrapper from a read given an unbounded budget, asserting
    /// it really did cover the whole range.
    fn unpaged<T>(page: Option<HeightRangePage<T>>) -> Option<RangeQueryResult<T>> {
        page.map(|page| {
            assert!(page.next.is_none(), "an unbounded read must not page");
            page.result
        })
    }

    /// An unavailable range has no partial page, so it never carries a cursor,
    /// however the caller pairs the two.
    #[test]
    fn height_range_page_drops_the_cursor_when_unavailable() {
        let page = HeightRangePage::<u8>::new(
            RangeQueryResult::Unavailable {
                reason: RangeFailureReason::AboveCurrentHead,
                failed_heights: vec![Height::new(9)],
            },
            Some(Height::new(5)),
        );
        assert_eq!(page.next, None);

        let page =
            HeightRangePage::new(RangeQueryResult::Complete(vec![1u8]), Some(Height::new(5)));
        assert_eq!(page.next, Some(Height::new(5)));
    }

    #[tokio::test]
    async fn test_get_certificate_range_complete() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=10).collect::<Vec<_>>()).await;

        let result = store
            .get_certificate_range(Height::new(3), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Complete(certs)) = result else {
            panic!("expected complete range");
        };
        let heights: Vec<u64> = certs
            .iter()
            .map(|c| c.certificate.height.as_u64())
            .collect();
        assert_eq!(heights, vec![3, 4, 5, 6, 7]);
    }

    #[tokio::test]
    async fn test_get_certificate_range_above_head() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=10).collect::<Vec<_>>()).await;

        let result = store
            .get_certificate_range(Height::new(8), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::AboveCurrentHead);
        assert_eq!(failed_heights, vec![Height::new(11), Height::new(12)]);
    }

    #[tokio::test]
    async fn test_get_certificate_range_below_head() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=10).collect::<Vec<_>>()).await;
        store.prune_historical_certs(Height::new(5)).await.unwrap();

        let result = store
            .get_certificate_range(Height::new(3), 6, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::Pruned);
        assert_eq!(failed_heights, vec![Height::new(3), Height::new(4)]);
    }

    #[tokio::test]
    async fn test_get_certificate_range_mixed_reports_all_unavailable_heights() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=10).collect::<Vec<_>>()).await;
        store.prune_historical_certs(Height::new(5)).await.unwrap();

        // Height 4 is pruned and heights 11-12 are above head. `reason` stays
        // the first class (pruned); every unavailable height is still listed.
        let result = store
            .get_certificate_range(Height::new(4), 9, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::Pruned);
        assert_eq!(
            failed_heights,
            vec![Height::new(4), Height::new(11), Height::new(12)]
        );
    }

    #[tokio::test]
    async fn test_get_certificate_range_empty_store() {
        let store = create_store().await;

        let result = store
            .get_certificate_range(Height::new(1), 3, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_get_certificate_range_count_one_matches_single_getter() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=5).collect::<Vec<_>>()).await;

        let single = store
            .get_certificate(Some(Height::new(3)))
            .await
            .unwrap()
            .unwrap();
        let result = store
            .get_certificate_range(Height::new(3), 1, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Complete(certs)) = result else {
            panic!("expected complete range");
        };
        assert_eq!(certs, vec![single]);
    }

    #[tokio::test]
    async fn test_get_certificate_range_count_zero_is_error() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1]).await;

        let result = store
            .get_certificate_range(Height::new(1), 0, usize::MAX)
            .await;

        assert!(result.is_err());
    }

    /// Certificates at 1-3 and 50-52 with the floor at 50: the shape a node has
    /// after pipeline sync skipped 4-49 and never backfilled them.
    async fn create_store_with_history_gap() -> Store {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2, 3, 50, 51, 52]).await;
        store
            .advance_history_min_height(Height::new(50))
            .await
            .unwrap();
        store
    }

    #[tokio::test]
    async fn test_get_certificate_range_across_history_gap_is_below_history_floor() {
        let store = create_store_with_history_gap().await;

        let result = store
            .get_certificate_range(Height::new(48), 4, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::BelowHistoryFloor);
        assert_eq!(failed_heights, vec![Height::new(48), Height::new(49)]);
    }

    #[tokio::test]
    async fn test_get_certificate_range_below_floor_is_not_internal() {
        let store = create_store_with_history_gap().await;

        // Heights 1-3 hold certificates but sit below the floor, so they read as
        // withheld history rather than as a missing-row invariant violation.
        let result = store
            .get_certificate_range(Height::new(1), 3, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::BelowHistoryFloor);
        assert_eq!(
            failed_heights,
            vec![Height::new(1), Height::new(2), Height::new(3)]
        );
    }

    #[tokio::test]
    async fn test_get_certificate_range_at_floor_is_complete() {
        let store = create_store_with_history_gap().await;

        let result = store
            .get_certificate_range(Height::new(50), 3, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Complete(certs)) = result else {
            panic!("expected complete range");
        };
        let heights: Vec<u64> = certs
            .iter()
            .map(|c| c.certificate.height.as_u64())
            .collect();
        assert_eq!(heights, vec![50, 51, 52]);
    }

    #[tokio::test]
    async fn test_get_certificate_range_distinguishes_pruned_from_history_floor() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=10).collect::<Vec<_>>()).await;
        store.prune_historical_certs(Height::new(5)).await.unwrap();

        // Pruning removes 1-4 and raises the floor to 5, so heights below the first
        // remaining row report the record as gone rather than as withheld.
        let result = store
            .get_certificate_range(Height::new(3), 4, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::Pruned);
        assert_eq!(failed_heights, vec![Height::new(3), Height::new(4)]);
    }

    #[tokio::test]
    async fn test_get_misbehavior_evidence_range_across_history_gap_does_not_synthesize() {
        let store = create_store_with_history_gap().await;

        // Absent rows are normally synthesized as empty evidence. Inside the gap that
        // would assert the node observed no misbehavior at heights it never held.
        let result = store
            .get_misbehavior_evidence_range(Height::new(48), 4, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::BelowHistoryFloor);
        assert_eq!(failed_heights, vec![Height::new(48), Height::new(49)]);
    }

    #[tokio::test]
    async fn test_get_invalid_payloads_range_across_history_gap_does_not_synthesize() {
        let store = create_store_with_history_gap().await;

        let page = store
            .get_invalid_payloads_range(Height::new(48), 4, usize::MAX)
            .await
            .unwrap();

        let Some(HeightRangePage {
            result:
                RangeQueryResult::Unavailable {
                    reason,
                    failed_heights,
                },
            next,
        }) = page
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::BelowHistoryFloor);
        assert_eq!(failed_heights, vec![Height::new(48), Height::new(49)]);
        assert!(next.is_none());
    }

    #[tokio::test]
    async fn test_get_certificate_range_reports_lowest_class_when_floor_exceeds_head() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2, 3]).await;
        // Pipeline sync raises the floor before the first new height is decided.
        store
            .advance_history_min_height(Height::new(50))
            .await
            .unwrap();

        let result = store
            .get_certificate_range(Height::new(1), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::BelowHistoryFloor);
        assert_eq!(
            failed_heights,
            vec![
                Height::new(1),
                Height::new(2),
                Height::new(3),
                Height::new(4),
                Height::new(5),
            ]
        );
    }

    #[tokio::test]
    async fn test_get_certificate_below_history_floor_reads_as_absent() {
        let store = create_store_with_history_gap().await;

        assert!(store
            .get_certificate(Some(Height::new(2)))
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get_certificate(Some(Height::new(50)))
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn test_get_latest_certificate_is_served_when_tip_is_at_or_above_floor() {
        let store = create_store_with_history_gap().await;

        let latest = store.get_certificate(None).await.unwrap().unwrap();

        assert_eq!(latest.certificate.height, Height::new(52));
    }

    /// The tip resolved for a `None` query is gated like an explicit height, so the two
    /// forms of the endpoint cannot disagree while the floor sits above the tip.
    #[tokio::test]
    async fn test_get_latest_certificate_is_withheld_when_floor_exceeds_tip() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2, 3]).await;
        store
            .advance_history_min_height(Height::new(50))
            .await
            .unwrap();

        assert!(store.get_certificate(None).await.unwrap().is_none());
        assert!(store
            .get_certificate(Some(Height::new(3)))
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn highest_stored_height_is_none_on_an_empty_database() {
        let dir = tempdir().unwrap();
        let db = redb::Database::builder()
            .create(dir.path().join("store.db"))
            .unwrap();

        assert_eq!(highest_stored_height(&db).unwrap(), None);
    }

    #[test]
    fn highest_stored_height_skips_tables_that_were_never_created() {
        let dir = tempdir().unwrap();
        let db = redb::Database::builder()
            .create(dir.path().join("store.db"))
            .unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut certificates = tx.open_table(CERTIFICATES_TABLE).unwrap();
            certificates.insert(Height::new(2), vec![2]).unwrap();
            let mut undecided = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
            undecided
                .insert((Height::new(4), Round::Nil, BlockHash::ZERO), vec![4])
                .unwrap();
        }
        tx.commit().unwrap();

        assert_eq!(highest_stored_height(&db).unwrap(), Some(Height::new(4)));
    }

    #[tokio::test]
    async fn rollback_removes_rows_above_the_certificate_tip() {
        let store = create_store().await;
        store_block_at_height(&store, Height::new(5)).await;

        let future = ConsensusBlock {
            height: Height::new(20),
            round: Round::new(1),
            valid_round: Round::Nil,
            proposer: Address::new([1; 20]),
            validity: Validity::Valid,
            execution_payload: arbitrary_legacy_payload(),
            signature: None,
        };
        store.store_undecided_block(future).await.unwrap();

        rollback_to_height(&store.db.db, Height::new(5), false).unwrap();

        let remaining = store
            .get_undecided_blocks(Height::new(20), Round::new(1))
            .await
            .unwrap();
        assert!(remaining.is_empty());
        assert!(store
            .get_certificate(Some(Height::new(5)))
            .await
            .unwrap()
            .is_some());
    }

    /// Heights 1-7, target 2, and a batch of 2. The last window is height 3 alone,
    /// so it stops at `target + 1` and leaves 1-2 in place.
    #[tokio::test]
    async fn rollback_last_window_clamps_at_the_height_above_the_target() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2, 3, 4, 5, 6, 7]).await;
        let mut batches = 0u32;

        let report = rollback_to_height_inner(&store.db.db, Height::new(2), 2, false, || {
            batches = batches.saturating_add(1);
            true
        })
        .unwrap();

        assert_eq!(batches, 3);
        assert_eq!(report.certificates, 5);
        assert_eq!(store.max_height().await.unwrap(), Some(Height::new(2)));
        assert!(store
            .get_certificate(Some(Height::new(1)))
            .await
            .unwrap()
            .is_some());
        assert!(store
            .get_certificate(Some(Height::new(2)))
            .await
            .unwrap()
            .is_some());
        assert!(store
            .get_certificate(Some(Height::new(3)))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn rollback_clears_rows_above_the_target_across_a_history_gap() {
        let store = create_store().await;
        let mut heights = vec![1, 2, 3];
        heights.extend(50..=69);
        store_blocks_at_heights(&store, &heights).await;
        store
            .advance_history_min_height(Height::new(50))
            .await
            .unwrap();

        let undecided = ConsensusBlock {
            height: Height::new(80),
            round: Round::new(1),
            valid_round: Round::Nil,
            proposer: Address::new([1; 20]),
            validity: Validity::Valid,
            execution_payload: arbitrary_legacy_payload(),
            signature: None,
        };
        store.store_undecided_block(undecided).await.unwrap();

        let report = rollback_to_height(&store.db.db, Height::new(30), false).unwrap();

        assert_eq!(report.certificates, 20);
        assert_eq!(report.undecided_blocks, 1);
        assert_eq!(store.max_height().await.unwrap(), Some(Height::new(3)));
        assert!(store
            .get_undecided_blocks(Height::new(80), Round::new(1))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(31))
        );
    }

    #[test]
    fn rollback_leaves_missing_tables_missing() {
        let dir = tempdir().unwrap();
        let db = redb::Database::builder()
            .create(dir.path().join("store.db"))
            .unwrap();
        {
            let tx = db.begin_write().unwrap();
            {
                let mut certificates = tx.open_table(CERTIFICATES_TABLE).unwrap();
                certificates.insert(Height::new(1), vec![1]).unwrap();
                certificates.insert(Height::new(3), vec![3]).unwrap();
            }
            tx.commit().unwrap();
        }

        let report = rollback_to_height(&db, Height::new(1), false).unwrap();
        assert_eq!(report.certificates, 1);
        assert_eq!(report.decided_blocks, 0);

        let tx = db.begin_read().unwrap();
        assert!(matches!(
            tx.open_table(DECIDED_BLOCKS_TABLE),
            Err(redb::TableError::TableDoesNotExist(_))
        ));
        assert!(matches!(
            tx.open_table(UNDECIDED_BLOCKS_TABLE),
            Err(redb::TableError::TableDoesNotExist(_))
        ));
        let certificates = tx.open_table(CERTIFICATES_TABLE).unwrap();
        assert_eq!(
            certificates
                .last()
                .unwrap()
                .map(|(height, _)| height.value()),
            Some(Height::new(1))
        );
    }

    /// Each table holds a different number of rows above the target, in report-field order.
    #[test]
    fn rollback_report_counts_each_table_on_its_own() {
        let dir = tempdir().unwrap();
        let db = redb::Database::builder()
            .create(dir.path().join("store.db"))
            .unwrap();
        let target = Height::new(1);
        {
            let tx = db.begin_write().unwrap();
            {
                let mut certificates = tx.open_table(CERTIFICATES_TABLE).unwrap();
                let mut decided = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
                let mut invalid = tx.open_table(INVALID_PAYLOADS_TABLE).unwrap();
                let mut misbehavior = tx.open_table(MISBEHAVIOR_EVIDENCE_TABLE).unwrap();
                let mut proposal_monitor = tx.open_table(PROPOSAL_MONITOR_DATA_TABLE).unwrap();
                let mut undecided = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
                let mut pending = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();

                certificates.insert(target, vec![0]).unwrap();
                for offset in 1..=1 {
                    certificates
                        .insert(Height::new(target.as_u64() + offset), vec![1])
                        .unwrap();
                }
                for offset in 1..=2 {
                    decided
                        .insert(Height::new(target.as_u64() + offset), vec![2])
                        .unwrap();
                }
                for offset in 1..=3 {
                    invalid
                        .insert(Height::new(target.as_u64() + offset), vec![3])
                        .unwrap();
                }
                for offset in 1..=4 {
                    misbehavior
                        .insert(Height::new(target.as_u64() + offset), vec![4])
                        .unwrap();
                }
                for offset in 1..=5 {
                    proposal_monitor
                        .insert(Height::new(target.as_u64() + offset), vec![5])
                        .unwrap();
                }
                for offset in 1..=6 {
                    undecided
                        .insert(
                            (
                                Height::new(target.as_u64() + offset),
                                Round::Nil,
                                BlockHash::ZERO,
                            ),
                            vec![6],
                        )
                        .unwrap();
                }
                for offset in 1..=7 {
                    pending
                        .insert(
                            (
                                Height::new(target.as_u64() + offset),
                                Round::Nil,
                                BlockHash::ZERO,
                            ),
                            vec![7],
                        )
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }

        let report = rollback_to_height(&db, target, false).unwrap();
        assert_eq!(report.certificates, 1);
        assert_eq!(report.decided_blocks, 2);
        assert_eq!(report.invalid_payloads, 3);
        assert_eq!(report.misbehavior_evidence, 4);
        assert_eq!(report.proposal_monitor_data, 5);
        assert_eq!(report.undecided_blocks, 6);
        assert_eq!(report.pending_proposal_parts, 7);

        let tx = db.begin_read().unwrap();
        let certificates = tx.open_table(CERTIFICATES_TABLE).unwrap();
        assert_eq!(
            certificates
                .last()
                .unwrap()
                .map(|(height, _)| height.value()),
            Some(target)
        );
    }

    #[tokio::test]
    async fn rollback_commits_each_height_batch_before_lowering_the_floor() {
        let store = create_store_with_history_gap().await;
        // One height per batch: 52 is removed and the floor stays at 50.
        let mut batches = 0u32;
        rollback_to_height_inner(&store.db.db, Height::new(30), 1, false, || {
            batches = batches.saturating_add(1);
            false
        })
        .unwrap();
        assert_eq!(batches, 1);
        assert!(store
            .get_certificate(Some(Height::new(52)))
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get_certificate(Some(Height::new(51)))
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(50))
        );

        rollback_to_height(&store.db.db, Height::new(30), false).unwrap();
        assert_eq!(store.max_height().await.unwrap(), Some(Height::new(3)));
        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(31))
        );

        // Heights 50..=52 sit above the target, then a gap. One height per batch
        // stops after those three, rather than once per height down to 31.
        let gapped = create_store_with_history_gap().await;
        let mut gapped_batches = 0u32;
        rollback_to_height_inner(&gapped.db.db, Height::new(30), 1, false, || {
            gapped_batches = gapped_batches.saturating_add(1);
            true
        })
        .unwrap();
        assert_eq!(gapped_batches, 3);
        assert_eq!(gapped.max_height().await.unwrap(), Some(Height::new(3)));
        assert_eq!(
            gapped.history_min_height().await.unwrap(),
            Some(Height::new(31))
        );
    }

    #[tokio::test]
    async fn test_rollback_below_the_floor_lowers_it_to_just_above_the_target() {
        let store = create_store_with_history_gap().await;

        // Removes the post-sync range, leaving only the rows below the gap.
        rollback_to_height(&store.db.db, Height::new(30), false).unwrap();

        // Just above the target, not down to the surviving tip of 3: the rows below stay
        // withheld, and the node resumes serving at 31 instead of the old floor of 50.
        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(31))
        );

        // The surviving rows stay withheld, which is what the lowered floor does not change.
        assert!(store
            .get_certificate(Some(Height::new(2)))
            .await
            .unwrap()
            .is_none());
        assert!(matches!(
            store
                .get_certificate_range(Height::new(1), 3, usize::MAX)
                .await
                .map(unpaged)
                .unwrap(),
            Some(RangeQueryResult::Unavailable {
                reason: RangeFailureReason::BelowHistoryFloor,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn test_rollback_above_the_floor_leaves_it_unchanged() {
        let store = create_store_with_history_gap().await;

        rollback_to_height(&store.db.db, Height::new(51), false).unwrap();

        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(50))
        );
    }

    #[tokio::test]
    async fn test_rollback_dry_run_leaves_the_floor_unchanged() {
        let store = create_store_with_history_gap().await;

        rollback_to_height(&store.db.db, Height::new(30), true).unwrap();

        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(50))
        );
    }

    /// Batch size 1 walks certificates 50-52 as three windows. A dry run counts
    /// those three rows and leaves the store as it was.
    #[tokio::test]
    async fn rollback_dry_run_over_several_windows_counts_rows_without_deleting() {
        let store = create_store_with_history_gap().await;
        let mut batches = 0u32;

        let report = rollback_to_height_inner(&store.db.db, Height::new(30), 1, true, || {
            batches = batches.saturating_add(1);
            true
        })
        .unwrap();

        assert_eq!(batches, 3);
        assert_eq!(report.certificates, 3);
        assert_eq!(store.max_height().await.unwrap(), Some(Height::new(52)));
        assert_eq!(
            store.history_min_height().await.unwrap(),
            Some(Height::new(50))
        );
        // Heights 1-3 sit below the floor, so the read API withholds them. The table
        // still holds every certificate the dry run counted.
        let tx = store.db.db.begin_read().unwrap();
        let certs = tx.open_table(CERTIFICATES_TABLE).unwrap();
        for height in [1_u64, 2, 3, 50, 51, 52] {
            assert!(
                certs.get(Height::new(height)).unwrap().is_some(),
                "height {height} should still be stored"
            );
        }
    }

    #[tokio::test]
    async fn test_get_misbehavior_evidence_below_floor_reads_as_absent() {
        let store = create_store_with_history_gap().await;

        // Inside the served history an absent row means "no misbehavior observed"; below
        // the floor the node never held the height and must not make that claim.
        assert!(store
            .get_misbehavior_evidence(Some(Height::new(48)))
            .await
            .unwrap()
            .is_none());

        let served = store
            .get_misbehavior_evidence(Some(Height::new(51)))
            .await
            .unwrap()
            .unwrap();
        assert!(served.is_empty());
        assert_eq!(served.height, Height::new(51));
    }

    #[tokio::test]
    async fn test_get_proposal_monitor_data_below_floor_reads_as_absent() {
        let store = create_store_with_history_gap().await;
        // A real row below the floor, so this pins the gate rather than a missing row.
        store_proposal_monitor_at_height(&store, Height::new(2)).await;
        store_proposal_monitor_at_height(&store, Height::new(51)).await;

        assert!(store
            .get_proposal_monitor_data(Some(Height::new(2)))
            .await
            .unwrap()
            .is_none());
        assert!(store
            .get_proposal_monitor_data(Some(Height::new(51)))
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn test_get_invalid_payloads_below_floor_reads_as_absent() {
        let store = create_store_with_history_gap().await;

        assert!(store
            .get_invalid_payloads(Some(Height::new(48)))
            .await
            .unwrap()
            .is_none());

        let served = store
            .get_invalid_payloads(Some(Height::new(51)))
            .await
            .unwrap()
            .unwrap();
        assert!(served.payloads.is_empty());
        assert_eq!(served.height, Height::new(51));
    }

    #[tokio::test]
    async fn test_get_certificate_range_missing_row_is_internal() {
        let store = create_store().await;
        // Heights 1-3 and 5 are stored; height 4 is a hole inside [1, 5].
        // A certificate must exist for every decided height, so the hole
        // is an invariant violation reported as Internal, not a synthesized
        // empty record.
        store_blocks_at_heights(&store, &[1, 2, 3, 5]).await;

        let result = store
            .get_certificate_range(Height::new(1), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::Internal);
        assert_eq!(failed_heights, vec![Height::new(4)]);
    }

    #[tokio::test]
    async fn test_get_certificate_range_undecodable_row_is_internal() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=5).collect::<Vec<_>>()).await;

        // Overwrite height 3's row with bytes whose leading version byte
        // (0xff) is not a valid CommitCertificateVersion, simulating on-disk
        // corruption. The key stays valid, so the window remains [1, 5] and
        // the present-but-undecodable row classifies as Internal.
        {
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
                table.insert(Height::new(3), vec![0xffu8; 4]).unwrap();
            }
            tx.commit().unwrap();
        }

        let result = store
            .get_certificate_range(Height::new(1), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::Internal);
        assert_eq!(failed_heights, vec![Height::new(3)]);
    }

    #[tokio::test]
    async fn test_get_misbehavior_evidence_range_synthesizes_empty() {
        use arc_consensus_types::evidence::ValidatorEvidence;

        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=5).collect::<Vec<_>>()).await;

        // A real (non-empty) record only at height 3.
        let evidence = StoredMisbehaviorEvidence {
            height: Height::new(3),
            validators: vec![ValidatorEvidence {
                address: Address::new([7u8; 20]),
                double_votes: vec![],
                double_proposals: vec![],
                public_key: None,
            }],
        };
        store.store_misbehavior_evidence(evidence).await.unwrap();

        let result = store
            .get_misbehavior_evidence_range(Height::new(1), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Complete(items)) = result else {
            panic!("expected complete range");
        };
        let heights: Vec<u64> = items.iter().map(|e| e.height.as_u64()).collect();
        assert_eq!(heights, vec![1, 2, 3, 4, 5]);
        assert!(!items[2].is_empty(), "stored record should be returned");
        assert!(
            items.iter().all(|e| e.height.as_u64() == 3 || e.is_empty()),
            "recordless heights should synthesize empty evidence"
        );
    }

    #[tokio::test]
    async fn test_get_invalid_payloads_range_synthesizes_empty() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=5).collect::<Vec<_>>()).await;
        append_invalid_payload_at_height(&store, Height::new(2)).await;

        let page = store
            .get_invalid_payloads_range(Height::new(1), 5, usize::MAX)
            .await
            .unwrap();

        let Some(HeightRangePage {
            result: RangeQueryResult::Complete(items),
            next,
        }) = page
        else {
            panic!("expected complete range");
        };
        assert!(next.is_none());
        let heights: Vec<u64> = items.iter().map(|p| p.height.as_u64()).collect();
        assert_eq!(heights, vec![1, 2, 3, 4, 5]);
        assert_eq!(items[1].payloads.len(), 1);
        assert!(
            items
                .iter()
                .all(|p| p.height.as_u64() == 2 || p.payloads.is_empty()),
            "recordless heights should synthesize empty payloads"
        );
    }

    #[tokio::test]
    async fn test_get_invalid_payloads_page_stops_at_byte_budget() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2, 3]).await;
        for h in 1..=3 {
            append_invalid_payload_with_reason(&store, Height::new(h), 0, &format!("h{h}")).await;
        }

        // A budget of one byte admits the first row and stops before the second.
        let page = store
            .get_invalid_payloads_range(Height::new(1), 3, 1)
            .await
            .unwrap()
            .unwrap();

        let RangeQueryResult::Complete(items) = page.result else {
            panic!("expected complete range");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(payload_reasons(&items[0]), vec!["h1"]);
        assert_eq!(page.next, Some(Height::new(2)));
    }

    /// The budget is a property of the shared range reader, not of one table.
    #[tokio::test]
    async fn test_get_certificate_range_stops_at_byte_budget() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=3).collect::<Vec<_>>()).await;

        let page = store
            .get_certificate_range(Height::new(1), 3, 1)
            .await
            .unwrap()
            .unwrap();

        let RangeQueryResult::Complete(certs) = page.result else {
            panic!("expected complete range");
        };
        let heights: Vec<u64> = certs
            .iter()
            .map(|c| c.certificate.height.as_u64())
            .collect();
        assert_eq!(heights, vec![1], "budget admits only the first row");
        assert_eq!(page.next, Some(Height::new(2)));
    }

    #[tokio::test]
    async fn test_get_misbehavior_evidence_range_stops_at_byte_budget() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=3).collect::<Vec<_>>()).await;
        for h in 1..=3 {
            store_empty_misbehavior_evidence_at_height(&store, Height::new(h)).await;
        }

        let page = store
            .get_misbehavior_evidence_range(Height::new(1), 3, 1)
            .await
            .unwrap()
            .unwrap();

        let RangeQueryResult::Complete(items) = page.result else {
            panic!("expected complete range");
        };
        let heights: Vec<u64> = items.iter().map(|e| e.height.as_u64()).collect();
        assert_eq!(heights, vec![1], "budget admits only the first row");
        assert_eq!(page.next, Some(Height::new(2)));
    }

    /// A row larger than the whole budget is still served, alone, so walking
    /// the cursor always advances.
    #[tokio::test]
    async fn test_a_row_over_the_whole_budget_is_served_alone() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2]).await;
        for h in 1..=2 {
            append_invalid_payload_with_reason(&store, Height::new(h), 0, &format!("h{h}")).await;
        }

        // Zero budget: nothing can fit, yet the first row must still come back.
        let page = store
            .get_invalid_payloads_range(Height::new(1), 2, 0)
            .await
            .unwrap()
            .unwrap();

        let RangeQueryResult::Complete(items) = page.result else {
            panic!("expected complete range");
        };
        assert_eq!(payload_reasons(&items[0]), vec!["h1"]);
        assert_eq!(
            page.next,
            Some(Height::new(2)),
            "cursor must advance past the row it served"
        );
    }

    #[tokio::test]
    async fn test_get_invalid_payloads_page_cursor_walks_every_height_once() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2, 3]).await;
        for h in 1..=3 {
            append_invalid_payload_with_reason(&store, Height::new(h), 0, &format!("h{h}")).await;
        }

        let mut seen = Vec::new();
        let mut pages = 0;
        let mut cursor = Height::new(1);
        loop {
            let count = 4u64.saturating_sub(cursor.as_u64());
            let page = store
                .get_invalid_payloads_range(cursor, count, 1)
                .await
                .unwrap()
                .unwrap();
            let RangeQueryResult::Complete(items) = page.result else {
                panic!("expected complete range");
            };
            pages += 1;
            seen.extend(items.iter().flat_map(payload_reasons));
            match page.next {
                Some(next) => cursor = next,
                None => break,
            }
        }

        assert_eq!(seen, vec!["h1", "h2", "h3"]);
        assert_eq!(pages, 3, "a one-byte budget gives each height its own page");
    }

    #[tokio::test]
    async fn test_get_invalid_payloads_page_undecodable_row_is_internal() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &[1, 2, 3]).await;

        {
            let tx = store.db.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(INVALID_PAYLOADS_TABLE).unwrap();
                table.insert(Height::new(2), vec![0xffu8; 4]).unwrap();
            }
            tx.commit().unwrap();
        }

        let page = store
            .get_invalid_payloads_range(Height::new(1), 3, usize::MAX)
            .await
            .unwrap()
            .unwrap();

        let RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        } = page.result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::Internal);
        assert_eq!(failed_heights, vec![Height::new(2)]);
        assert!(page.next.is_none());
    }

    #[tokio::test]
    async fn test_get_proposal_monitor_range_with_gap() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=5).collect::<Vec<_>>()).await;
        for h in [1u64, 2, 4, 5] {
            store_proposal_monitor_at_height(&store, Height::new(h)).await;
        }

        let result = store
            .get_proposal_monitor_data_range(Height::new(1), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Unavailable {
            reason,
            failed_heights,
        }) = result
        else {
            panic!("expected unavailable range");
        };
        assert_eq!(reason, RangeFailureReason::NotRecorded);
        assert_eq!(failed_heights, vec![Height::new(3)]);
    }

    #[tokio::test]
    async fn test_get_proposal_monitor_present_skips_holes() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=5).collect::<Vec<_>>()).await;
        for h in [1u64, 2, 4, 5] {
            store_proposal_monitor_at_height(&store, Height::new(h)).await;
        }

        let result = store
            .get_proposal_monitor_data_present(Height::new(1), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        let Some(RangeQueryResult::Complete(items)) = result else {
            panic!("expected complete present-rows range");
        };
        let heights: Vec<u64> = items.iter().map(|m| m.height.as_u64()).collect();
        assert_eq!(heights, vec![1, 2, 4, 5]);
    }

    #[tokio::test]
    async fn test_get_proposal_monitor_range_complete() {
        let store = create_store().await;
        store_blocks_at_heights(&store, &(1..=5).collect::<Vec<_>>()).await;
        for h in 1u64..=5 {
            store_proposal_monitor_at_height(&store, Height::new(h)).await;
        }

        let result = store
            .get_proposal_monitor_data_range(Height::new(1), 5, usize::MAX)
            .await
            .map(unpaged)
            .unwrap();

        // Proposal-monitor is the only sparse table whose on_missing
        // returns Err, so a gap-free range is the only path that reaches
        // Complete for it.
        let Some(RangeQueryResult::Complete(items)) = result else {
            panic!("expected complete range");
        };
        let heights: Vec<u64> = items.iter().map(|m| m.height.as_u64()).collect();
        assert_eq!(heights, vec![1, 2, 3, 4, 5]);
    }
}

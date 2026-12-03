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

use std::time::{Duration, Instant};

use arc_consensus_types::Height;
use redb::{ReadableTable, TableDefinition, TableHandle};
use tracing::{debug, info, warn};

use crate::versions::SchemaVersion;

use crate::decoder::DecodeError;
use crate::keys::{BlockHashKey, HeightKey, RoundKey};
use crate::store::{
    StoreError, CERTIFICATES_TABLE, DECIDED_BLOCKS_TABLE, INVALID_PAYLOADS_TABLE,
    PENDING_PROPOSAL_PARTS_TABLE, UNDECIDED_BLOCKS_TABLE,
};
use crate::versions::DB_SCHEMA_VERSION;

mod migrators;
use migrators::MigratorSet;

/// Metadata table to track database schema version
pub const METADATA_TABLE: TableDefinition<&str, SchemaVersion> = TableDefinition::new("_metadata");

const SCHEMA_VERSION_KEY: &str = "schema_version";

/// How far each table has been rewritten for a schema step, keyed by
/// `(target schema version, table name)`.
///
/// The table name is the one redb itself reports, so a progress row and the table it
/// describes cannot drift apart.
///
/// Written in the same transaction as the records it describes, so progress and
/// data can never disagree.
const MIGRATION_PROGRESS_TABLE: TableDefinition<(u8, &str), MigrationProgress> =
    TableDefinition::new("_migration_progress");

/// Whether a stored record still has to be rewritten by a migration step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordState {
    /// The record is in the source format and must be rewritten.
    Pending,
    /// The record is already in the target format and must be left alone.
    Migrated,
}

/// A record that cannot be attributed to either side of a migration step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FormatConflict {
    /// Valid in both the source and the target format, so applying the step again
    /// cannot be distinguished from having applied it already.
    #[error("valid in both the source and the target format")]
    Ambiguous,
    /// Valid in neither format.
    #[error("valid in neither the source nor the target format")]
    Unrecognized,
}

/// How far a table has been rewritten for one schema step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigrationProgress {
    /// Every record below this height has been rewritten.
    Resume(u64),
    /// The whole table has been rewritten.
    Complete,
}

impl MigrationProgress {
    const COMPLETE_TAG: u8 = 0;
    const RESUME_TAG: u8 = 1;
    const ENCODED_LEN: usize = 9;
}

impl redb::Value for MigrationProgress {
    type SelfType<'a>
        = MigrationProgress
    where
        Self: 'a;

    type AsBytes<'a>
        = [u8; Self::ENCODED_LEN]
    where
        Self: 'a;

    fn fixed_width() -> Option<usize> {
        Some(Self::ENCODED_LEN)
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        // Anything this does not recognize replays the table from the start, which
        // repeated migration steps tolerate.
        let Some((&tag, height)) = data.split_first() else {
            return MigrationProgress::Resume(0);
        };

        match (tag, <[u8; 8]>::try_from(height)) {
            (Self::COMPLETE_TAG, _) => MigrationProgress::Complete,
            (Self::RESUME_TAG, Ok(height)) => MigrationProgress::Resume(u64::from_le_bytes(height)),
            _ => MigrationProgress::Resume(0),
        }
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'b,
    {
        let mut encoded = [0u8; Self::ENCODED_LEN];

        match value {
            MigrationProgress::Complete => encoded[0] = Self::COMPLETE_TAG,
            MigrationProgress::Resume(height) => {
                encoded[0] = Self::RESUME_TAG;
                encoded[1..].copy_from_slice(&height.to_le_bytes());
            }
        }

        encoded
    }

    fn type_name() -> redb::TypeName {
        redb::TypeName::new("MigrationProgress")
    }
}

/// Migration result with statistics
#[derive(Debug, Default)]
pub struct MigrationStats {
    pub tables_migrated: usize,
    pub records_scanned: usize,
    pub records_upgraded: usize,
    pub records_skipped: usize,
    pub records_errored: usize,
    pub duration: Duration,
}

impl MigrationStats {
    // Migration counters are bounded by total DB records — overflow is not reachable.
    #[allow(clippy::arithmetic_side_effects)]
    fn merge(&mut self, other: MigrationStats) {
        self.tables_migrated += other.tables_migrated;
        self.records_scanned += other.records_scanned;
        self.records_upgraded += other.records_upgraded;
        self.records_skipped += other.records_skipped;
        self.records_errored += other.records_errored;
    }

    /// `skipped` is whatever remains after upgraded and errored are taken out of scanned.
    #[allow(clippy::arithmetic_side_effects)]
    fn set_skipped_remainder(&mut self) {
        self.records_skipped = self.records_scanned - self.records_upgraded - self.records_errored;
    }
}

/// Trait for migrating a specific data type from one version to another.
///
/// The schema step a migrator runs in comes from its slot in a `MigratorSet`, so the trait
/// carries no source or target version. The byte a migrator matches on is a per-table row
/// version, which each table numbers on its own and which is not a `SchemaVersion`.
pub trait Migrator: Send + Sync {
    /// The name of this migrator (for logging)
    fn name(&self) -> &str;

    /// Migrate a single record from old format to new format
    fn migrate(&self, old_bytes: &[u8]) -> Result<Vec<u8>, StoreError>;

    /// Decide whether a record still has to be rewritten.
    ///
    /// Implementations must separate a source-format record from a target-format
    /// one, so that re-running a step leaves records it already rewrote alone. A
    /// record matching both formats or neither is reported rather than rewritten.
    fn classify(&self, bytes: &[u8]) -> Result<RecordState, FormatConflict>;

    /// Whether this migrator can never have work to do, so its table can be left
    /// unread. A migrator that returns true must classify every input as
    /// [`RecordState::Migrated`].
    fn is_noop(&self) -> bool {
        false
    }
}

/// How a table migration loop treats a table the datadir does not have.
#[derive(Copy, Clone, Debug)]
enum MissingTablePolicy {
    /// Abort the migration. Absence means a malformed datadir rather than an old one.
    Fail,
    /// Treat as empty. Migration runs before `create_tables` and `db migrate` never creates tables,
    /// so a table the datadir predates, or one holding only state a node rebuilds, is legitimately
    /// absent.
    Empty,
}

/// How a table migration loop treats a row the migrator cannot rewrite.
#[derive(Copy, Clone, Debug)]
enum UnreadableRowPolicy {
    /// Abort the migration. Used by the primary tables, whose rows must all convert.
    Fail,
    /// Log, count as [`MigrationStats::records_errored`], and leave the row in place. Used by the
    /// forensic invalid-payloads table, whose writer already swallows every error and whose decode
    /// path still reads the old framing.
    Skip,
}

/// Result of applying one migrator to one row.
enum RowMigration {
    Unchanged,
    Upgraded(Vec<u8>),
    SkippedUnreadable,
}

/// Result of processing one height-keyed batch.
struct HeightKeyedBatch {
    next_height: Height,
    reached_end: bool,
    stats: MigrationStats,
}

/// Opens `table` for reading, returning `None` when it is absent and `on_missing` allows that.
///
/// Absence has to be established on a read transaction: `open_table` on a write transaction creates
/// the table instead of reporting it missing.
fn open_if_present<K: redb::Key + 'static>(
    read: &redb::ReadTransaction,
    table: TableDefinition<K, Vec<u8>>,
    on_missing: MissingTablePolicy,
) -> Result<Option<redb::ReadOnlyTable<K, Vec<u8>>>, StoreError> {
    match read.open_table(table) {
        Ok(t) => Ok(Some(t)),
        Err(e @ redb::TableError::TableDoesNotExist(_)) => match on_missing {
            MissingTablePolicy::Empty => Ok(None),
            MissingTablePolicy::Fail => Err(e.into()),
        },
        Err(e) => Err(e.into()),
    }
}

/// Migration coordinator
pub struct MigrationCoordinator {
    db: redb::Database,
}

impl MigrationCoordinator {
    const BATCH_SIZE: usize = 1000;

    pub fn new(db: redb::Database) -> Self {
        Self { db }
    }

    pub fn into_db(self) -> redb::Database {
        self.db
    }

    /// Check current schema version
    pub fn current_schema_version(&self) -> Result<Option<SchemaVersion>, StoreError> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(METADATA_TABLE)?;
        Ok(table.get(SCHEMA_VERSION_KEY)?.map(|v| v.value()))
    }

    /// Set schema version
    fn set_schema_version(&self, version: SchemaVersion) -> Result<(), StoreError> {
        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(METADATA_TABLE)?;
            table.insert(SCHEMA_VERSION_KEY, version)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Check if migration is needed
    ///
    /// Arguments:
    /// - db_exists: true if the database file exists, false if it doesn't
    ///
    /// Returns:
    /// - true if migration is needed, false if not
    /// - Err if the database version is unsupported
    pub fn needs_migration(&self, db_exists: bool) -> Result<bool, StoreError> {
        self.ensure_metadata_table_exists()?;

        let current = self.current_schema_version()?;
        let target = DB_SCHEMA_VERSION;

        match current {
            None if db_exists => {
                info!("Database has no schema version, setting to v0");
                self.set_schema_version(SchemaVersion::V0)?;
                Ok(true)
            }
            None => {
                info!("New database created, setting to current version {target}");
                self.set_schema_version(target)?;
                Ok(false)
            }
            Some(v) if v < target => {
                info!("Database schema {v} is outdated, current is {target}");
                Ok(true)
            }
            Some(v) if v > target => {
                warn!("Database schema {v} is newer than supported {target}");
                Err(StoreError::Decode(DecodeError::UnsupportedVersion(
                    v.as_u8(),
                )))
            }
            Some(_) => {
                debug!("Database schema is up to date");
                Ok(false)
            }
        }
    }

    /// Perform full migration
    ///
    /// Panics if the database schema version is not set.
    pub fn migrate(&self) -> Result<MigrationStats, StoreError> {
        let start = Instant::now();
        let mut stats = MigrationStats::default();

        let from_version = self
            .current_schema_version()?
            .expect("Database schema version should be set");
        let to_version = DB_SCHEMA_VERSION;

        info!(
            from = %from_version,
            to = %to_version,
            "Starting database migration"
        );

        // Build migration chain
        let migration_chain = self.build_migration_chain(from_version, to_version)?;

        if migration_chain.is_empty() {
            info!("No migrations needed");
            return Ok(stats);
        }

        // Migrate each table with appropriate strategy
        for (schema_version, migrators) in migration_chain {
            info!("Migrating to schema version {}", schema_version);

            stats.merge(self.migrate_step(schema_version, &migrators, false)?);

            self.complete_schema_step(schema_version)?;
            info!("Successfully migrated to schema version {}", schema_version);
        }

        stats.duration = start.elapsed();

        Ok(stats)
    }

    /// Record the schema steps that read no records, up to the first step with work
    /// to do. Returns true if the schema is now current.
    pub fn advance_noop_steps(&self) -> Result<bool, StoreError> {
        let from_version = self.current_schema_version()?.ok_or_else(|| {
            StoreError::Migration(
                "database schema version is not set; cannot advance it".to_owned(),
            )
        })?;

        for (schema_version, migrators) in
            self.build_migration_chain(from_version, DB_SCHEMA_VERSION)?
        {
            if !migrators.is_noop() {
                return Ok(false);
            }
            self.complete_schema_step(schema_version)?;
            info!("Advanced to schema version {schema_version}; nothing to migrate");
        }

        Ok(true)
    }

    /// Scan what [`Self::migrate`] would apply without persisting: schema steps, per-table
    /// migrator names, and record counts. Uses the same code path as migration (including
    /// write transactions) but aborts each transaction instead of committing.
    pub fn preview_migrate(&self) -> Result<MigrationStats, StoreError> {
        let start = Instant::now();
        let mut stats = MigrationStats::default();

        let from_version = self.current_schema_version()?.ok_or_else(|| {
            StoreError::Migration(
                "database schema version is not set; cannot preview migration".to_owned(),
            )
        })?;
        let to_version = DB_SCHEMA_VERSION;

        info!(
            from = %from_version,
            to = %to_version,
            "Dry-run: scanning pending database migrations (no commits)"
        );

        let migration_chain = self.build_migration_chain(from_version, to_version)?;

        if migration_chain.is_empty() {
            info!("Dry-run: no schema steps in migration chain");
            stats.duration = start.elapsed();
            return Ok(stats);
        }

        for (schema_version, migrators) in &migration_chain {
            info!(schema_version = %schema_version, "Would migrate to schema version (dry-run)");
            info!(
                certificates = migrators.certificate.name(),
                decided_blocks = migrators.decided_block.name(),
                undecided_blocks = migrators.undecided_block.name(),
                pending_parts = migrators.pending_parts.name(),
                invalid_payloads = migrators.invalid_payloads.name(),
                "Pending migrators for this step"
            );

            stats.merge(self.migrate_step(*schema_version, migrators, true)?);
        }

        stats.duration = start.elapsed();

        Ok(stats)
    }

    /// Ensure the metadata table exists by creating it if necessary
    fn ensure_metadata_table_exists(&self) -> Result<(), StoreError> {
        let tx = self.db.begin_write()?;
        {
            let _ = tx.open_table(METADATA_TABLE)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Build chain of migrations from source to target version
    fn build_migration_chain(
        &self,
        from: SchemaVersion,
        to: SchemaVersion,
    ) -> Result<Vec<(SchemaVersion, MigratorSet)>, StoreError> {
        let mut chain = Vec::new();

        for version in from.next().as_u8()..=to.as_u8() {
            let version = SchemaVersion::new(version);
            let migrators = self.get_migrators_for_version(version)?;
            chain.push((version, migrators));
        }

        Ok(chain)
    }

    /// Get migrators for a specific target version
    fn get_migrators_for_version(&self, version: SchemaVersion) -> Result<MigratorSet, StoreError> {
        match version {
            SchemaVersion::V1 => Ok(MigratorSet::v1()),
            SchemaVersion::V2 => Ok(MigratorSet::v2()),
            SchemaVersion::V3 => Ok(MigratorSet::v3()),
            v => Err(StoreError::Decode(DecodeError::UnsupportedVersion(
                v.as_u8(),
            ))),
        }
    }

    /// Run every table's migrator for one schema step. A table whose migrator is a
    /// no-op is left unread rather than scanned.
    fn migrate_step(
        &self,
        step: SchemaVersion,
        migrators: &MigratorSet,
        dry_run: bool,
    ) -> Result<MigrationStats, StoreError> {
        let mut stats = MigrationStats::default();

        if !Self::skips_table(migrators.certificate.as_ref(), "certificates") {
            stats.merge(self.migrate_height_keyed_table(
                CERTIFICATES_TABLE,
                step,
                migrators.certificate.as_ref(),
                dry_run,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )?);
        }
        if !Self::skips_table(migrators.decided_block.as_ref(), "decided blocks") {
            stats.merge(self.migrate_height_keyed_table(
                DECIDED_BLOCKS_TABLE,
                step,
                migrators.decided_block.as_ref(),
                dry_run,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )?);
        }
        if !Self::skips_table(migrators.undecided_block.as_ref(), "undecided blocks") {
            stats.merge(self.migrate_composite_keyed_table(
                UNDECIDED_BLOCKS_TABLE,
                step,
                migrators.undecided_block.as_ref(),
                dry_run,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )?);
        }
        if !Self::skips_table(migrators.pending_parts.as_ref(), "pending proposal parts") {
            stats.merge(self.migrate_composite_keyed_table(
                PENDING_PROPOSAL_PARTS_TABLE,
                step,
                migrators.pending_parts.as_ref(),
                dry_run,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )?);
        }
        if !Self::skips_table(migrators.invalid_payloads.as_ref(), "invalid payloads") {
            stats.merge(self.migrate_height_keyed_table(
                INVALID_PAYLOADS_TABLE,
                step,
                migrators.invalid_payloads.as_ref(),
                dry_run,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Skip,
            )?);
        }

        Ok(stats)
    }

    /// Whether a table can be left unread for this step.
    fn skips_table(migrator: &dyn Migrator, table: &str) -> bool {
        if migrator.is_noop() {
            info!(
                migrator = migrator.name(),
                "Skipping {table} table; nothing to migrate"
            );
            return true;
        }

        false
    }

    /// Read how far a table got for a schema step.
    fn table_progress(
        &self,
        step: SchemaVersion,
        table_name: &str,
    ) -> Result<Option<MigrationProgress>, StoreError> {
        let tx = self.db.begin_read()?;

        match tx.open_table(MIGRATION_PROGRESS_TABLE) {
            Ok(table) => Ok(table.get((step.as_u8(), table_name))?.map(|v| v.value())),
            // Nothing has been recorded yet, so no table has started.
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Record the schema version and discard the step's progress together, so a
    /// stamped version is never accompanied by stale progress.
    fn complete_schema_step(&self, version: SchemaVersion) -> Result<(), StoreError> {
        let tx = self.db.begin_write()?;
        {
            let mut metadata = tx.open_table(METADATA_TABLE)?;
            metadata.insert(SCHEMA_VERSION_KEY, version)?;

            // Drop whichever tables this step recorded, rather than a fixed list that
            // a later step's migrator set could outgrow.
            let mut progress = tx.open_table(MIGRATION_PROGRESS_TABLE)?;
            progress.retain(|(step, _), _| step != version.as_u8())?;
        }
        tx.commit()?;

        Ok(())
    }

    /// Classify a record, naming where it came from if it cannot be attributed.
    fn classify_record(
        migrator: &dyn Migrator,
        bytes: &[u8],
        location: impl Fn() -> String,
    ) -> Result<RecordState, StoreError> {
        migrator
            .classify(bytes)
            .map_err(|conflict| StoreError::UnclassifiableRecord {
                migrator: migrator.name().to_owned(),
                location: location(),
                conflict,
            })
    }

    /// The height a table should be scanned from, or `None` once the step has
    /// finished it. With no recorded progress the scan starts at height 0, which
    /// reaches every record.
    fn resume_point(
        &self,
        step: SchemaVersion,
        table_name: &str,
    ) -> Result<Option<Height>, StoreError> {
        let from = match self.table_progress(step, table_name)? {
            Some(MigrationProgress::Complete) => return Ok(None),
            Some(MigrationProgress::Resume(height)) => Height::new(height),
            None => Height::new(0),
        };

        Ok(Some(from))
    }

    /// Rewrite up to [`Self::BATCH_SIZE`] records from `from`, leaving the caller to
    /// commit or abort the transaction the changes were staged in.
    #[allow(clippy::arithmetic_side_effects)] // counter arithmetic bounded by DB record counts
    fn migrate_batch(
        tx: &redb::WriteTransaction,
        table_def: TableDefinition<HeightKey, Vec<u8>>,
        table_name: &str,
        migrator: &dyn Migrator,
        from: Height,
        dry_run: bool,
        on_unreadable: UnreadableRowPolicy,
    ) -> Result<HeightKeyedBatch, StoreError> {
        let mut table = tx.open_table(table_def)?;

        let mut stats = MigrationStats::default();
        let mut next_height = from;

        // collect records to migrate in this batch
        let mut batch = Vec::with_capacity(Self::BATCH_SIZE);
        // iterate over BATCH_SIZE records
        for entry in table.range(from..)?.take(Self::BATCH_SIZE) {
            let (key, value) = entry?;
            let height = key.value();
            stats.records_scanned += 1;
            next_height = height.increment();

            let row = Self::migrate_row(
                migrator,
                &value.value(),
                on_unreadable,
                || format!("{table_name} height {height}"),
                |source| StoreError::MigrateRow {
                    table: table_name.to_owned(),
                    height,
                    source: Box::new(source),
                },
            )?;

            match row {
                RowMigration::Unchanged => {}
                RowMigration::Upgraded(bytes) => batch.push((height, bytes)),
                RowMigration::SkippedUnreadable => stats.records_errored += 1,
            }
        }

        stats.records_upgraded = batch.len();
        if !dry_run {
            for (key, value) in batch {
                table.insert(key, value)?;
            }
        }

        Ok(HeightKeyedBatch {
            next_height,
            reached_end: stats.records_scanned < Self::BATCH_SIZE,
            stats,
        })
    }

    /// Apply `migrator` to one row and enforce its unreadable-row policy.
    ///
    /// A row the migrator cannot attribute is as unreadable as one it cannot rewrite, so both
    /// take the same policy: fatal for the primary tables, skipped and counted for the forensic
    /// ones. `location` names the row and `migrate_error` wraps a rewrite failure in the error
    /// its table reports.
    fn migrate_row(
        migrator: &dyn Migrator,
        bytes: &[u8],
        on_unreadable: UnreadableRowPolicy,
        location: impl Fn() -> String,
        migrate_error: impl FnOnce(StoreError) -> StoreError,
    ) -> Result<RowMigration, StoreError> {
        let migrated = match Self::classify_record(migrator, bytes, &location) {
            Ok(RecordState::Migrated) => return Ok(RowMigration::Unchanged),
            Ok(RecordState::Pending) => migrator.migrate(bytes).map_err(migrate_error),
            Err(e) => Err(e),
        };

        match (migrated, on_unreadable) {
            (Ok(bytes), _) => Ok(RowMigration::Upgraded(bytes)),
            (Err(source), UnreadableRowPolicy::Fail) => Err(source),
            (Err(source), UnreadableRowPolicy::Skip) => {
                warn!(
                    row = %location(),
                    error = %source,
                    "Skipping unreadable row during migration; leaving it unmigrated"
                );
                Ok(RowMigration::SkippedUnreadable)
            }
        }
    }

    /// Migrate a height-keyed table in batches, recording the resume point in the
    /// same transaction as each batch.
    ///
    /// When `dry_run` is true, uses the same write transaction and iteration path as a real
    /// migration but aborts each batch without persisting changes.
    #[allow(clippy::arithmetic_side_effects)] // counter arithmetic bounded by DB record counts
    fn migrate_height_keyed_table(
        &self,
        table_def: TableDefinition<HeightKey, Vec<u8>>,
        step: SchemaVersion,
        migrator: &dyn Migrator,
        dry_run: bool,
        on_missing: MissingTablePolicy,
        on_unreadable: UnreadableRowPolicy,
    ) -> Result<MigrationStats, StoreError> {
        // The name redb itself reports, so a log line, a progress row and a
        // `TableDoesNotExist` all name the same table.
        let table_name = table_def.name();

        info!(dry_run, table = table_name, "Processing table");

        let mut stats = MigrationStats::default();

        {
            let read = self.db.begin_read()?;
            if open_if_present(&read, table_def, on_missing)?.is_none() {
                stats.tables_migrated += 1;
                return Ok(stats);
            }
        }

        let Some(mut next_height) = self.resume_point(step, table_name)? else {
            info!(table = table_name, "Table already migrated for this step");
            stats.tables_migrated += 1;
            return Ok(stats);
        };

        loop {
            let tx = self.db.begin_write()?;
            let batch = Self::migrate_batch(
                &tx,
                table_def,
                table_name,
                migrator,
                next_height,
                dry_run,
                on_unreadable,
            )?;
            next_height = batch.next_height;

            if dry_run {
                tx.abort()?;
            } else {
                let progress = if batch.reached_end {
                    MigrationProgress::Complete
                } else {
                    MigrationProgress::Resume(next_height.as_u64())
                };
                tx.open_table(MIGRATION_PROGRESS_TABLE)?
                    .insert((step.as_u8(), table_name), progress)?;
                tx.commit()?;
            }
            debug!("{} records in batch", batch.stats.records_upgraded);

            let reached_end = batch.reached_end;
            stats.merge(batch.stats);

            if reached_end {
                break;
            }
        }

        stats.set_skipped_remainder();
        stats.tables_migrated += 1;

        info!(
            dry_run,
            table = table_name,
            scanned = stats.records_scanned,
            upgraded = stats.records_upgraded,
            skipped = stats.records_skipped,
            errored = stats.records_errored,
            "Finished table"
        );

        Ok(stats)
    }

    /// Migrate a table keyed by height, round and block hash.
    ///
    /// These tables hold transient data and stay small, so the whole table and its
    /// progress are rewritten in a single transaction.
    ///
    /// When `dry_run` is true, uses the same write transaction but aborts without
    /// applying updates.
    #[allow(clippy::arithmetic_side_effects)] // counter arithmetic bounded by DB record counts
    fn migrate_composite_keyed_table(
        &self,
        table_def: TableDefinition<(HeightKey, RoundKey, BlockHashKey), Vec<u8>>,
        step: SchemaVersion,
        migrator: &dyn Migrator,
        dry_run: bool,
        on_missing: MissingTablePolicy,
        on_unreadable: UnreadableRowPolicy,
    ) -> Result<MigrationStats, StoreError> {
        let table_name = table_def.name();

        info!(dry_run, table = table_name, "Processing table");

        let mut stats = MigrationStats::default();

        {
            let read = self.db.begin_read()?;
            if open_if_present(&read, table_def, on_missing)?.is_none() {
                stats.tables_migrated += 1;
                return Ok(stats);
            }
        }

        if self.table_progress(step, table_name)? == Some(MigrationProgress::Complete) {
            info!(table = table_name, "Table already migrated for this step");
            stats.tables_migrated += 1;
            return Ok(stats);
        }

        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(table_def)?;

            let mut to_migrate = Vec::new();
            for entry in table.iter()? {
                let (key, value) = entry?;
                let key = key.value();
                stats.records_scanned += 1;

                let row = Self::migrate_row(
                    migrator,
                    &value.value(),
                    on_unreadable,
                    || format!("{table_name} key {key:?}"),
                    |source| StoreError::MigrateRowKey {
                        table: table_name.to_owned(),
                        key: format!("{key:?}"),
                        source: Box::new(source),
                    },
                )?;

                match row {
                    RowMigration::Unchanged => {}
                    RowMigration::Upgraded(bytes) => to_migrate.push((key, bytes)),
                    RowMigration::SkippedUnreadable => stats.records_errored += 1,
                }
            }

            stats.records_upgraded = to_migrate.len();
            if !dry_run {
                for (key, value) in to_migrate {
                    table.insert(key, value)?;
                }
            }
        }

        if !dry_run {
            tx.open_table(MIGRATION_PROGRESS_TABLE)?
                .insert((step.as_u8(), table_name), MigrationProgress::Complete)?;
        }

        if dry_run {
            tx.abort()?;
        } else {
            tx.commit()?;
        }

        stats.set_skipped_remainder();
        stats.tables_migrated += 1;

        info!(
            dry_run,
            table = table_name,
            scanned = stats.records_scanned,
            upgraded = stats.records_upgraded,
            skipped = stats.records_skipped,
            errored = stats.records_errored,
            "Finished table"
        );

        Ok(stats)
    }
}

/// Builds an invalid-payloads row in V1 framing whose single entry carries `nested_payload` as its
/// payload field. The encoder only writes V2, so the bytes are assembled here to seed a
/// pre-migration row.
///
/// Lives on the parent module rather than in `tests` so the migrators tests share it: the migrator
/// and the coordinator have to be handed the same framing to exercise the same rewrite.
#[cfg(test)]
fn v1_invalid_payloads_row_with_nested(
    height: arc_consensus_types::Height,
    nested_payload: Vec<u8>,
) -> Vec<u8> {
    use crate::versions::InvalidPayloadsVersion;
    use arc_consensus_types::{proto, Address};
    use arc_shared::assertions::assert_ok;
    use bytes::Bytes;
    use malachitebft_proto::Protobuf;
    use prost::Message;

    let proto = proto::ProtoInvalidPayloads {
        height: height.as_u64(),
        payloads: vec![proto::ProtoInvalidPayload {
            height: height.as_u64(),
            round: 0,
            proposer_address: Some(assert_ok!(Address::new([1u8; 20]).to_proto())),
            payload: Some(Bytes::from(nested_payload)),
            reason: "bad payload".to_string(),
        }],
    };
    let proto_bytes = proto.encode_to_vec();
    let mut bytes = Vec::with_capacity(proto_bytes.len().saturating_add(1));
    bytes.push(InvalidPayloadsVersion::V1 as u8);
    bytes.extend_from_slice(&proto_bytes);
    bytes
}

/// A V1 row whose nested payload is bare execution-payload SSZ, the V1 nested framing.
#[cfg(test)]
fn v1_invalid_payloads_row(
    height: arc_consensus_types::Height,
    payload: alloy_rpc_types_engine::ExecutionPayloadV3,
) -> Vec<u8> {
    use ssz::Encode;
    v1_invalid_payloads_row_with_nested(height, payload.as_ssz_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::{
        decode_block, decode_certificate, decode_decided_payload, decode_proposal_parts,
    };
    use crate::encoder;
    use crate::test_fixtures;
    use crate::versions::{
        CommitCertificateVersion, ConsensusBlockVersion, ExecutionPayloadVersion,
        ProposalPartsVersion,
    };
    use arc_consensus_types::{BlockHash, Height};
    use arc_shared::assertions::{
        assert_err, assert_err_matches, assert_matches, assert_ok, assert_some,
    };
    use malachitebft_app_channel::app::types::core::Round;
    use redb::TableHandle;
    use tempfile::tempdir;

    /// Composite key shared by the undecided-block and pending-parts fixtures.
    fn composite_key() -> (Height, Round, BlockHash) {
        (Height::new(1), Round::new(0), BlockHash::from([1u8; 32]))
    }

    /// Populate every table the v0 -> v1 step rewrites with one record in schema-v0
    /// form: the row that step produces, minus its leading version byte.
    fn seed_schema_v0_records(db: &redb::Database) {
        let certificate =
            encoder::encode_certificate(&test_fixtures::stored_commit_certificate()).unwrap();
        let payload = test_fixtures::v1_decided_payload_row();
        let block = test_fixtures::v1_block_row();
        let parts = encoder::encode_proposal_parts(&test_fixtures::proposal_parts()).unwrap();

        let tx = db.begin_write().unwrap();
        {
            let mut meta = tx.open_table(METADATA_TABLE).unwrap();
            meta.insert(SCHEMA_VERSION_KEY, SchemaVersion::V0).unwrap();

            let mut certificates = tx.open_table(CERTIFICATES_TABLE).unwrap();
            certificates
                .insert(Height::new(1), certificate[1..].to_vec())
                .unwrap();

            let mut decided = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
            decided
                .insert(Height::new(1), payload[1..].to_vec())
                .unwrap();

            let mut undecided = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
            undecided
                .insert(composite_key(), block[1..].to_vec())
                .unwrap();

            let mut pending = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
            pending
                .insert(composite_key(), parts[1..].to_vec())
                .unwrap();
        }
        tx.commit().unwrap();
    }

    /// Every seeded record decodes at its current version.
    fn assert_seeded_records_decode(db: &redb::Database) {
        let tx = db.begin_read().unwrap();

        let certificates = tx.open_table(CERTIFICATES_TABLE).unwrap();
        let certificate = certificates.get(Height::new(1)).unwrap().unwrap();
        decode_certificate(&certificate.value()).expect("certificate should decode");

        let decided = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
        let payload = decided.get(Height::new(1)).unwrap().unwrap();
        decode_decided_payload(&payload.value()).expect("execution payload should decode");

        let undecided = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
        let block = undecided.get(composite_key()).unwrap().unwrap();
        decode_block(&block.value()).expect("consensus block should decode");

        let pending = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
        let parts = pending.get(composite_key()).unwrap().unwrap();
        decode_proposal_parts(&parts.value()).expect("proposal parts should decode");
    }

    /// Raw bytes of the seeded certificate record.
    fn stored_certificate(db: &redb::Database) -> Vec<u8> {
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(CERTIFICATES_TABLE).unwrap();
        let value = table.get(Height::new(1)).unwrap().unwrap();
        value.value()
    }

    /// Migrator that stops rewriting records once it has produced `limit` of them.
    struct FailAfter {
        inner: Box<dyn Migrator>,
        limit: usize,
        produced: std::sync::atomic::AtomicUsize,
    }

    impl FailAfter {
        fn new(inner: Box<dyn Migrator>, limit: usize) -> Self {
            Self {
                inner,
                limit,
                produced: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl Migrator for FailAfter {
        fn name(&self) -> &str {
            self.inner.name()
        }

        fn classify(&self, bytes: &[u8]) -> Result<RecordState, FormatConflict> {
            self.inner.classify(bytes)
        }

        fn migrate(&self, old_bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
            if self
                .produced
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                >= self.limit
            {
                return Err(StoreError::Migration("interrupted".to_owned()));
            }

            self.inner.migrate(old_bytes)
        }
    }

    #[test]
    fn test_retry_after_interrupted_schema_stamp_keeps_records_decodable() {
        let (db, _path) = create_test_db();
        seed_schema_v0_records(&db);

        let coordinator = MigrationCoordinator::new(db);

        // The record batches commit before the schema version does; losing the stamp
        // is the state a process leaves behind when it stops between the two.
        for _ in 0..3 {
            coordinator.migrate().unwrap();
            assert_seeded_records_decode(&coordinator.db);
            coordinator.set_schema_version(SchemaVersion::V0).unwrap();
        }

        coordinator.migrate().unwrap();
        assert_seeded_records_decode(&coordinator.db);
    }

    /// The v2 -> v3 step rewrites invalid-payloads rows, so its retry can see a
    /// half-converted table. Rows the first attempt rewrote must be left alone, and
    /// every row must end up readable at V2.
    #[test]
    fn test_retry_of_the_invalid_payloads_step_leaves_rewritten_rows_alone() {
        use crate::decoder::decode_invalid_payloads;
        use crate::versions::InvalidPayloadsVersion;

        let (db, _path) = create_test_db();
        let row_count = MigrationCoordinator::BATCH_SIZE + 1;

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert(SCHEMA_VERSION_KEY, SchemaVersion::V2));

            let mut invalid = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
            for height in 1..=row_count as u64 {
                let height = Height::new(height);
                assert_ok!(invalid.insert(
                    height,
                    v1_invalid_payloads_row(height, test_fixtures::execution_payload())
                ));
            }
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);

        // Stop in the second batch, after the first has committed its rewrites.
        let interrupted = FailAfter::new(
            Box::new(migrators::InvalidPayloadsMigratorV1ToV2),
            MigrationCoordinator::BATCH_SIZE,
        );
        assert_err!(coordinator.migrate_height_keyed_table(
            INVALID_PAYLOADS_TABLE,
            SchemaVersion::V3,
            &interrupted,
            false,
            MissingTablePolicy::Empty,
            UnreadableRowPolicy::Fail,
        ));

        assert_ok!(coordinator.migrate());

        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(DB_SCHEMA_VERSION)
        );

        let tx = assert_ok!(coordinator.db.begin_read());
        for height in 1..=row_count as u64 {
            let height = Height::new(height);
            let row = stored_row(&tx, INVALID_PAYLOADS_TABLE, height);

            assert_eq!(
                row[0],
                InvalidPayloadsVersion::V2 as u8,
                "row at {height} should have converged on V2"
            );
            assert_eq!(assert_ok!(decode_invalid_payloads(&row)).height, height);
        }
    }

    #[test]
    fn test_interrupted_batch_resumes_from_the_recorded_point() {
        let (db, _path) = create_test_db();

        let certificate =
            encoder::encode_certificate(&test_fixtures::stored_commit_certificate()).unwrap();
        let source_record = certificate[1..].to_vec();
        let record_count = MigrationCoordinator::BATCH_SIZE + 1;

        let tx = db.begin_write().unwrap();
        {
            let mut meta = tx.open_table(METADATA_TABLE).unwrap();
            meta.insert(SCHEMA_VERSION_KEY, SchemaVersion::V0).unwrap();

            let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
            for height in 1..=record_count as u64 {
                table
                    .insert(Height::new(height), source_record.clone())
                    .unwrap();
            }

            // Present so a full preview of the chain reaches the certificates.
            let _ = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Stop in the second batch, after the first has committed.
        let interrupted = FailAfter::new(
            MigratorSet::v1().certificate,
            MigrationCoordinator::BATCH_SIZE,
        );
        assert!(coordinator
            .migrate_height_keyed_table(
                CERTIFICATES_TABLE,
                SchemaVersion::V1,
                &interrupted,
                false,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )
            .is_err());

        assert_eq!(
            coordinator
                .table_progress(SchemaVersion::V1, CERTIFICATES_TABLE.name())
                .unwrap(),
            Some(MigrationProgress::Resume(record_count as u64)),
            "the committed batch should have recorded where to resume"
        );

        let preview = coordinator.preview_migrate().unwrap();
        assert_eq!(
            (preview.records_scanned, preview.records_upgraded),
            (1, 1),
            "a preview should report only the work left after the interruption"
        );
        assert_eq!(
            coordinator
                .table_progress(SchemaVersion::V1, CERTIFICATES_TABLE.name())
                .unwrap(),
            Some(MigrationProgress::Resume(record_count as u64)),
            "a preview must leave the recorded progress alone"
        );

        let resumed = coordinator
            .migrate_height_keyed_table(
                CERTIFICATES_TABLE,
                SchemaVersion::V1,
                MigratorSet::v1().certificate.as_ref(),
                false,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(
            resumed.records_scanned, 1,
            "records committed by the first batch should not be read again"
        );
        assert_eq!(
            coordinator
                .table_progress(SchemaVersion::V1, CERTIFICATES_TABLE.name())
                .unwrap(),
            Some(MigrationProgress::Complete)
        );

        let rerun = coordinator
            .migrate_height_keyed_table(
                CERTIFICATES_TABLE,
                SchemaVersion::V1,
                MigratorSet::v1().certificate.as_ref(),
                false,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();
        assert_eq!(
            rerun.records_scanned, 0,
            "a table marked complete should not be read again"
        );

        let tx = coordinator.db.begin_read().unwrap();
        let table = tx.open_table(CERTIFICATES_TABLE).unwrap();
        for height in 1..=record_count as u64 {
            let stored = table.get(Height::new(height)).unwrap().unwrap();
            decode_certificate(&stored.value())
                .unwrap_or_else(|e| panic!("certificate at height {height} should decode: {e}"));
        }
    }

    #[test]
    fn test_completed_table_is_not_reprocessed() {
        let (db, _path) = create_test_db();
        seed_schema_v0_records(&db);

        let coordinator = MigrationCoordinator::new(db);
        let migrators = MigratorSet::v1();

        let first = coordinator
            .migrate_composite_keyed_table(
                UNDECIDED_BLOCKS_TABLE,
                SchemaVersion::V1,
                migrators.undecided_block.as_ref(),
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();
        assert_eq!(first.records_upgraded, 1);

        let second = coordinator
            .migrate_composite_keyed_table(
                UNDECIDED_BLOCKS_TABLE,
                SchemaVersion::V1,
                migrators.undecided_block.as_ref(),
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(
            second.records_scanned, 0,
            "a table marked complete should not be read again"
        );
        assert_eq!(second.tables_migrated, 1);
    }

    #[test]
    fn test_schema_stamp_and_progress_are_cleared_together() {
        let (db, _path) = create_test_db();
        seed_schema_v0_records(&db);

        let coordinator = MigrationCoordinator::new(db);
        coordinator.migrate().unwrap();

        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(DB_SCHEMA_VERSION)
        );
        for table_name in [
            CERTIFICATES_TABLE.name(),
            DECIDED_BLOCKS_TABLE.name(),
            UNDECIDED_BLOCKS_TABLE.name(),
            PENDING_PROPOSAL_PARTS_TABLE.name(),
            INVALID_PAYLOADS_TABLE.name(),
        ] {
            assert_eq!(
                coordinator
                    .table_progress(SchemaVersion::V1, table_name)
                    .unwrap(),
                None,
                "{table_name} progress should be discarded once the step is stamped"
            );
        }
    }

    #[test]
    fn test_interruption_between_tables_leaves_the_finished_table_alone() {
        let (db, _path) = create_test_db();
        seed_schema_v0_records(&db);

        let coordinator = MigrationCoordinator::new(db);

        // Certificates finish and commit; decided blocks then stop before committing.
        let mut interrupted = MigratorSet::v1();
        interrupted.decided_block = Box::new(FailAfter::new(MigratorSet::v1().decided_block, 0));

        assert!(coordinator
            .migrate_step(SchemaVersion::V1, &interrupted, false)
            .is_err());

        assert_eq!(
            coordinator
                .table_progress(SchemaVersion::V1, CERTIFICATES_TABLE.name())
                .unwrap(),
            Some(MigrationProgress::Complete),
            "the table finished before the interruption should be recorded complete"
        );
        assert_eq!(
            coordinator
                .table_progress(SchemaVersion::V1, DECIDED_BLOCKS_TABLE.name())
                .unwrap(),
            None,
            "the interrupted table should have committed nothing"
        );

        let resumed = coordinator
            .migrate_step(SchemaVersion::V1, &MigratorSet::v1(), false)
            .unwrap();

        assert_eq!(
            resumed.records_scanned, 3,
            "the completed certificates table should not be read again"
        );

        coordinator.complete_schema_step(SchemaVersion::V1).unwrap();
        assert_seeded_records_decode(&coordinator.db);
    }

    #[test]
    fn test_mixed_source_and_target_records_both_survive_migration() {
        let (db, _path) = create_test_db();

        seed_schema_v0_records(&db);

        // Alongside the seeded schema-v0 record, one that is already at the target.
        let certificate =
            encoder::encode_certificate(&test_fixtures::stored_commit_certificate()).unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
            table.insert(Height::new(2), certificate.clone()).unwrap();
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);
        coordinator.migrate().unwrap();

        let tx = coordinator.db.begin_read().unwrap();
        let table = tx.open_table(CERTIFICATES_TABLE).unwrap();

        let migrated = table.get(Height::new(1)).unwrap().unwrap();
        decode_certificate(&migrated.value()).expect("source record should have been rewritten");

        let untouched = table.get(Height::new(2)).unwrap().unwrap();
        assert_eq!(
            untouched.value(),
            certificate,
            "a record already in the target format should be left byte-for-byte alone"
        );
    }

    #[test]
    fn test_unattributable_record_fails_without_rewriting_it() {
        let (db, _path) = create_test_db();

        seed_schema_v0_records(&db);

        let certificate =
            encoder::encode_certificate(&test_fixtures::stored_commit_certificate()).unwrap();
        let mut doubly_prefixed = vec![certificate[0]];
        doubly_prefixed.extend_from_slice(&certificate);

        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
            table
                .insert(Height::new(1), doubly_prefixed.clone())
                .unwrap();
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);
        let error = coordinator.migrate().unwrap_err();

        assert!(
            matches!(
                error,
                StoreError::UnclassifiableRecord {
                    conflict: FormatConflict::Unrecognized,
                    ..
                }
            ),
            "expected an unclassifiable-record error, got {error:?}"
        );
        assert_eq!(
            stored_certificate(&coordinator.db),
            doubly_prefixed,
            "a record that cannot be attributed must not be rewritten"
        );
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(SchemaVersion::V0),
            "a failed migration must not stamp the target version"
        );
    }

    /// Helper to create a test database
    fn create_test_db() -> (redb::Database, std::path::PathBuf) {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = redb::Database::builder()
            .create(&db_path)
            .expect("Failed to create test database");
        (db, db_path)
    }

    /// A fixture that runs the whole chain must create these: [`MissingTablePolicy::Fail`] reads
    /// their absence as a malformed datadir.
    fn create_primary_tables(tx: &redb::WriteTransaction) {
        let _ = assert_ok!(tx.open_table(CERTIFICATES_TABLE));
        let _ = assert_ok!(tx.open_table(DECIDED_BLOCKS_TABLE));
    }

    /// Test migrator that adds a version byte if missing
    struct TestMigrator {
        from: SchemaVersion,
        to: SchemaVersion,
    }

    impl TestMigrator {
        const NAME: &str = "TestMigrator";
    }

    impl Migrator for TestMigrator {
        fn name(&self) -> &str {
            Self::NAME
        }

        fn migrate(&self, old_bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
            if old_bytes.is_empty() {
                return Err(StoreError::Decode(DecodeError::EmptyVersion));
            }

            // If already has target version, return as-is
            if old_bytes[0] == self.to.as_u8() {
                return Ok(old_bytes.to_vec());
            }

            // Otherwise, replace version byte
            let mut result = Vec::with_capacity(old_bytes.len());
            result.push(self.to.as_u8());
            result.extend_from_slice(&old_bytes[1..]);
            Ok(result)
        }

        fn classify(&self, bytes: &[u8]) -> Result<RecordState, FormatConflict> {
            match bytes.first() {
                Some(&v) if v == self.to.as_u8() => Ok(RecordState::Migrated),
                Some(&v) if v == self.from.as_u8() => Ok(RecordState::Pending),
                _ => Err(FormatConflict::Unrecognized),
            }
        }
    }

    #[test]
    fn test_metadata_table_operations() {
        let (db, _path) = create_test_db();

        // Create metadata table
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(METADATA_TABLE).unwrap();
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Initially no version
        assert_eq!(coordinator.current_schema_version().unwrap(), None);

        // Set version
        coordinator
            .set_schema_version(SchemaVersion::new(1))
            .unwrap();
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(SchemaVersion::new(1))
        );

        // Update version
        coordinator
            .set_schema_version(SchemaVersion::new(2))
            .unwrap();
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(SchemaVersion::new(2))
        );
    }

    #[test]
    fn test_needs_migration_new_database() {
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        // New database should not need migration, it gets initialized with current version
        // needs_migration() will create the metadata table if it doesn't exist
        let needs = coordinator.needs_migration(false).unwrap();
        assert!(
            !needs,
            "New database should be initialized with current version"
        );

        // Version should be set to current
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(DB_SCHEMA_VERSION)
        );
    }

    #[test]
    fn test_needs_migration_outdated() {
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        // Set an old version
        let old_version = DB_SCHEMA_VERSION.previous().expect("non-zero version");
        if old_version > SchemaVersion::V0 {
            coordinator.set_schema_version(old_version).unwrap();

            // Now check if migration is needed
            let needs = coordinator.needs_migration(true).unwrap();
            assert!(needs, "Should need migration when version is outdated");
        }
    }

    #[test]
    fn test_needs_migration_newer_version() {
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        // Set a newer version
        coordinator
            .set_schema_version(DB_SCHEMA_VERSION.next())
            .unwrap();

        // Should error on newer version
        let result = coordinator.needs_migration(true);
        assert!(
            result.is_err(),
            "Should error when database version is newer than supported"
        );
    }

    #[test]
    fn test_migration_stats() {
        let mut stats1 = MigrationStats {
            tables_migrated: 1,
            records_scanned: 100,
            records_upgraded: 50,
            records_skipped: 40,
            records_errored: 10,
            duration: Duration::from_secs(1),
        };

        let stats2 = MigrationStats {
            tables_migrated: 2,
            records_scanned: 200,
            records_upgraded: 100,
            records_skipped: 97,
            records_errored: 3,
            duration: Duration::from_secs(2),
        };

        stats1.merge(stats2);

        assert_eq!(stats1.tables_migrated, 3);
        assert_eq!(stats1.records_scanned, 300);
        assert_eq!(stats1.records_upgraded, 150);
        assert_eq!(stats1.records_skipped, 137);
        assert_eq!(stats1.records_errored, 13);
    }

    #[test]
    fn test_version_byte_classification() {
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };

        // Source version -> still to rewrite
        assert_eq!(migrator.classify(&[0, 1, 2, 3]), Ok(RecordState::Pending));

        // Target version -> leave alone
        assert_eq!(migrator.classify(&[1, 1, 2, 3]), Ok(RecordState::Migrated));

        // Belongs to neither side of this step
        assert_eq!(
            migrator.classify(&[2, 1, 2, 3]),
            Err(FormatConflict::Unrecognized)
        );
        assert_eq!(migrator.classify(&[]), Err(FormatConflict::Unrecognized));
    }

    #[test]
    fn test_migrator_migrate() {
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };

        // Empty bytes -> error
        let result = migrator.migrate(&[]);
        assert!(result.is_err());

        // Migrate from version 0
        let data = vec![0, 10, 20, 30];
        let result = migrator.migrate(&data).unwrap();
        assert_eq!(result, vec![1, 10, 20, 30]);

        // Already at target version -> return as-is
        let data = vec![1, 10, 20, 30];
        let result = migrator.migrate(&data).unwrap();
        assert_eq!(result, vec![1, 10, 20, 30]);
    }

    #[test]
    fn test_build_migration_chain() {
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        // Chain from 0 to current version
        let chain = coordinator
            .build_migration_chain(SchemaVersion::V0, DB_SCHEMA_VERSION)
            .unwrap();
        assert_eq!(chain.len(), DB_SCHEMA_VERSION.as_u8() as usize);

        // Chain from current to current (no migrations)
        let chain = coordinator
            .build_migration_chain(DB_SCHEMA_VERSION, DB_SCHEMA_VERSION)
            .unwrap();
        assert_eq!(chain.len(), 0);
    }

    #[test]
    fn test_v1_to_v2_step_rewrites_no_records() {
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        let chain = coordinator
            .build_migration_chain(SchemaVersion::V1, SchemaVersion::V2)
            .unwrap();
        assert_eq!(chain.len(), 1);

        // v2 only added an evidence encoding version; the five migrated tables are
        // untouched, so each migrator reports itself a no-op and classifies every
        // record as already migrated.
        let (_, migrators) = &chain[0];
        for migrator in [
            &migrators.certificate,
            &migrators.decided_block,
            &migrators.undecided_block,
            &migrators.pending_parts,
            &migrators.invalid_payloads,
        ] {
            assert!(migrator.is_noop());
            assert!(matches!(
                migrator.classify(&[SchemaVersion::V1.as_u8(), 0xaa]),
                Ok(RecordState::Migrated)
            ));
        }
    }

    #[test]
    fn test_noop_step_leaves_records_unread() {
        // A no-op step must not read the table at all: on a populated database the
        // v1 -> v2 step reports zero records scanned.
        let (db, _path) = create_test_db();
        let tx = db.begin_write().unwrap();
        {
            let mut meta = tx.open_table(METADATA_TABLE).unwrap();
            meta.insert(SCHEMA_VERSION_KEY, SchemaVersion::V1).unwrap();
            let mut certs = tx.open_table(CERTIFICATES_TABLE).unwrap();
            for height in 1u64..=10 {
                certs
                    .insert(Height::new(height), vec![SchemaVersion::V1.as_u8(), 0xaa])
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);
        let stats = coordinator.migrate().unwrap();

        assert_eq!(stats.records_scanned, 0, "no table should have been read");
        assert_eq!(stats.records_upgraded, 0);
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(DB_SCHEMA_VERSION),
            "the schema version still advances"
        );
    }

    #[test]
    fn test_preview_migrate_stats_match_migrate() {
        let (db, _path) = create_test_db();
        seed_schema_v0_records(&db);

        let coordinator = MigrationCoordinator::new(db);
        let before = stored_certificate(&coordinator.db);

        let preview = coordinator.preview_migrate().unwrap();

        // Dry-run must not commit: schema version, record data and progress unchanged.
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(SchemaVersion::V0),
            "preview_migrate must not alter schema version"
        );
        assert_eq!(
            stored_certificate(&coordinator.db),
            before,
            "preview_migrate must not alter record data"
        );
        assert_eq!(
            coordinator
                .table_progress(SchemaVersion::V1, CERTIFICATES_TABLE.name())
                .unwrap(),
            None,
            "preview_migrate must not record progress"
        );

        let migrated = coordinator.migrate().unwrap();

        assert_eq!(preview.records_scanned, migrated.records_scanned);
        assert_eq!(preview.records_upgraded, migrated.records_upgraded);
        assert_eq!(preview.records_skipped, migrated.records_skipped);
        assert_eq!(preview.records_errored, migrated.records_errored);
        assert_eq!(preview.tables_migrated, migrated.tables_migrated);
    }

    #[test]
    fn test_preview_migrate_already_current() {
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        // Initialize DB at current schema version (simulates a node that is already up to date).
        coordinator.needs_migration(false).unwrap();
        assert_eq!(
            coordinator.current_schema_version().unwrap(),
            Some(DB_SCHEMA_VERSION)
        );

        let stats = coordinator
            .preview_migrate()
            .expect("preview_migrate must not error when already at current version");

        assert_eq!(stats.tables_migrated, 0);
        assert_eq!(stats.records_scanned, 0);
        assert_eq!(stats.records_upgraded, 0);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.records_errored, 0);
    }

    /// preview_migrate is the only path that decodes an invalid-payloads row before the real run
    /// touches anything, so it must scan a populated table without persisting the rewrite. The
    /// other preview tests seed no row here and hit the absent-table early return, leaving the
    /// dry-run decode path uncovered.
    #[test]
    fn preview_migrate_scans_invalid_payloads_without_rewriting() {
        use crate::versions::InvalidPayloadsVersion;
        use alloy_rpc_types_engine::ExecutionPayloadV3;
        use arbitrary::Unstructured;

        let (db, _path) = create_test_db();
        let height = Height::new(1);
        let inner = assert_ok!(Unstructured::new(&[0xab; 1024]).arbitrary::<ExecutionPayloadV3>());
        let v1_row = v1_invalid_payloads_row(height, inner);
        assert_eq!(v1_row[0], InvalidPayloadsVersion::V1 as u8);

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", SchemaVersion::V1));
            let mut invalid = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
            assert_ok!(invalid.insert(height, v1_row.clone()));
            create_primary_tables(&tx);
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let preview = assert_ok!(coordinator.preview_migrate());

        // The step decodes the one row and would rewrite it; the dry run counts it but keeps
        // nothing.
        assert_eq!(preview.records_scanned, 1);
        assert_eq!(preview.records_upgraded, 1);
        assert_eq!(preview.records_skipped, 0);
        assert_eq!(preview.records_errored, 0);
        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(SchemaVersion::V1),
            "preview_migrate must not alter schema version"
        );
        let tx = assert_ok!(coordinator.db.begin_read());
        assert_eq!(
            stored_row(&tx, INVALID_PAYLOADS_TABLE, height),
            v1_row,
            "preview_migrate must leave the row at V1"
        );
    }

    /// The v1->v3 chain leaves the certificate, decided-block, undecided-block, and pending-parts
    /// rows byte-for-byte: each v1 row is already a valid v3 row. The invalid-payloads table is
    /// the exception, rewritten at v3 and guarded by
    /// `migration_converts_v1_invalid_payloads_rows_to_v2`, so this test never creates it. Each
    /// seeded row leads with the version byte its table wrote at v1.
    #[test]
    fn migration_to_v3_rewrites_no_row_outside_invalid_payloads() {
        let (db, _path) = create_test_db();

        let height = Height::new(1);
        let undecided_key = (height, Round::new(0), BlockHash::repeat_byte(0xaa));
        let pending_key = (height, Round::new(0), BlockHash::repeat_byte(0xbb));

        let certificate_row = vec![CommitCertificateVersion::V1 as u8, 1, 2, 3];
        let decided_row = vec![ExecutionPayloadVersion::V3 as u8, 4, 5, 6];
        let undecided_row = vec![ConsensusBlockVersion::V1 as u8, 7, 8, 9];
        let pending_row = vec![ProposalPartsVersion::V1 as u8, 10, 11, 12];

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", SchemaVersion::V1));
            let mut certificates = assert_ok!(tx.open_table(CERTIFICATES_TABLE));
            assert_ok!(certificates.insert(height, certificate_row.clone()));
            let mut decided = assert_ok!(tx.open_table(DECIDED_BLOCKS_TABLE));
            assert_ok!(decided.insert(height, decided_row.clone()));
            let mut undecided = assert_ok!(tx.open_table(UNDECIDED_BLOCKS_TABLE));
            assert_ok!(undecided.insert(undecided_key, undecided_row.clone()));
            let mut pending = assert_ok!(tx.open_table(PENDING_PROPOSAL_PARTS_TABLE));
            assert_ok!(pending.insert(pending_key, pending_row.clone()));
        }
        assert_ok!(tx.commit());

        // The setup never creates the invalid-payloads table, so this test is the cover for the
        // migration's TableDoesNotExist arm. Pin the precondition: if setup later creates the
        // table, this fails rather than silently dropping that arm's cover.
        {
            let read = assert_ok!(db.begin_read());
            assert_matches!(
                read.open_table(INVALID_PAYLOADS_TABLE),
                Err(redb::TableError::TableDoesNotExist(_))
            );
        }

        let coordinator = MigrationCoordinator::new(db);
        let stats = assert_ok!(coordinator.migrate());

        // Both steps leave the four seeded tables unread. The only table visited is the absent
        // invalid-payloads table, which takes the TableDoesNotExist arm: a visited table with no
        // scanned rows.
        assert_eq!(stats.tables_migrated, 1);
        assert_eq!(stats.records_scanned, 0);
        assert_eq!(stats.records_upgraded, 0);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.records_errored, 0);
        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(SchemaVersion::V3)
        );

        let tx = assert_ok!(coordinator.db.begin_read());
        assert_eq!(stored_row(&tx, CERTIFICATES_TABLE, height), certificate_row);
        assert_eq!(stored_row(&tx, DECIDED_BLOCKS_TABLE, height), decided_row);
        assert_eq!(
            stored_row(&tx, UNDECIDED_BLOCKS_TABLE, undecided_key),
            undecided_row
        );
        assert_eq!(
            stored_row(&tx, PENDING_PROPOSAL_PARTS_TABLE, pending_key),
            pending_row
        );
    }

    fn stored_row<'k, K: redb::Key + 'static>(
        tx: &redb::ReadTransaction,
        definition: TableDefinition<K, Vec<u8>>,
        key: impl std::borrow::Borrow<K::SelfType<'k>>,
    ) -> Vec<u8> {
        let table = assert_ok!(tx.open_table(definition));
        assert_some!(assert_ok!(table.get(key))).value()
    }

    #[test]
    fn migration_converts_v1_invalid_payloads_rows_to_v2() {
        use crate::decoder::decode_invalid_payloads;
        use crate::versions::InvalidPayloadsVersion;
        use alloy_rpc_types_engine::ExecutionPayloadV3;
        use arbitrary::Unstructured;
        use arc_consensus_types::payload::ArcPayload;

        let (db, _path) = create_test_db();
        let height = Height::new(1);
        let inner = assert_ok!(Unstructured::new(&[0xab; 1024]).arbitrary::<ExecutionPayloadV3>());
        let payload = ArcPayload::from(inner.clone());
        let v1_row = v1_invalid_payloads_row(height, inner);
        assert_eq!(v1_row[0], InvalidPayloadsVersion::V1 as u8);

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", SchemaVersion::V1));
            let mut invalid = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
            assert_ok!(invalid.insert(height, v1_row));
            create_primary_tables(&tx);
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let stats = assert_ok!(coordinator.migrate());

        assert_eq!(stats.records_scanned, 1);
        assert_eq!(stats.records_upgraded, 1);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.records_errored, 0);
        assert_eq!(stats.tables_migrated, 1);
        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(SchemaVersion::V3)
        );

        let tx = assert_ok!(coordinator.db.begin_read());
        let stored_bytes = stored_row(&tx, INVALID_PAYLOADS_TABLE, height);
        assert_eq!(stored_bytes[0], InvalidPayloadsVersion::V2 as u8);

        let decoded = assert_ok!(decode_invalid_payloads(&stored_bytes));
        assert_eq!(decoded.height, height);
        assert_eq!(decoded.payloads.len(), 1);
        assert_eq!(decoded.payloads[0].payload, Some(payload.clone()));
        drop(tx);

        // The row write and the schema-version bump commit in separate transactions, so a crash
        // between them re-runs the v2->v3 step on the next start. Force that by rewinding the
        // schema and re-running: the migrator keys off the version byte, so the already-V2 row is
        // skipped and nothing is rewritten a second time.
        assert_ok!(coordinator.set_schema_version(SchemaVersion::V2));
        let rerun = assert_ok!(coordinator.migrate());
        assert_eq!(rerun.records_scanned, 1);
        assert_eq!(rerun.records_upgraded, 0);
        assert_eq!(rerun.records_skipped, 1);
        assert_eq!(rerun.records_errored, 0);

        let tx = assert_ok!(coordinator.db.begin_read());
        let after_rerun = stored_row(&tx, INVALID_PAYLOADS_TABLE, height);
        assert_eq!(after_rerun, stored_bytes);
        let decoded = assert_ok!(decode_invalid_payloads(&after_rerun));
        assert_eq!(decoded.payloads[0].payload, Some(payload));
    }

    /// A silent pass would stamp the current schema on a datadir holding no consensus data.
    #[test]
    fn migration_fails_when_a_primary_table_is_missing() {
        let (db, _path) = create_test_db();

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", SchemaVersion::V0));
            // Every table except certificates.
            let _ = assert_ok!(tx.open_table(DECIDED_BLOCKS_TABLE));
            let _ = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        assert_err_matches!(
            coordinator.migrate(),
            StoreError::Table(redb::TableError::TableDoesNotExist(_))
        );
        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(SchemaVersion::V0),
            "a failed migration must leave the schema version where it was"
        );
    }

    /// A datadir predating the table is old rather than broken, so the chain must still reach V3.
    #[test]
    fn migration_treats_an_absent_invalid_payloads_table_as_empty() {
        let (db, _path) = create_test_db();

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", SchemaVersion::V1));
            create_primary_tables(&tx);
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let stats = assert_ok!(coordinator.migrate());

        assert_eq!(stats.records_scanned, 0);
        assert_eq!(stats.records_errored, 0);
        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(SchemaVersion::V3)
        );

        // The absent table is read as empty, not created on the way past.
        let read = assert_ok!(coordinator.db.begin_read());
        assert_matches!(
            read.open_table(INVALID_PAYLOADS_TABLE),
            Err(redb::TableError::TableDoesNotExist(_))
        );
    }

    /// A fatal error here would fail every restart, since the same row is hit on each boot. The
    /// table is forensic only, so the row stays at V1 and the schema advances.
    #[test]
    fn migration_skips_an_unreadable_invalid_payloads_row() {
        use crate::versions::InvalidPayloadsVersion;

        let (db, _path) = create_test_db();
        let height = Height::new(1);
        // Too short for a Legacy ExecutionPayloadV3, so the V1 decode arm fails on this row.
        let bad_row = v1_invalid_payloads_row_with_nested(height, vec![0x00]);
        assert_eq!(bad_row[0], InvalidPayloadsVersion::V1 as u8);

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", SchemaVersion::V1));
            let mut invalid = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
            assert_ok!(invalid.insert(height, bad_row.clone()));
            create_primary_tables(&tx);
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let stats = assert_ok!(coordinator.migrate());

        // The rewrite fails and counts as errored rather than skipped.
        assert_eq!(stats.records_scanned, 1);
        assert_eq!(stats.records_upgraded, 0);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.records_errored, 1);
        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(SchemaVersion::V3)
        );

        let tx = assert_ok!(coordinator.db.begin_read());
        assert_eq!(stored_row(&tx, INVALID_PAYLOADS_TABLE, height), bad_row);
    }

    /// A tool reading the error has to tell a malformed row from a redb fault, so the cause stays
    /// in the chain instead of being flattened into the message.
    #[test]
    fn fatal_row_failure_reports_the_row_and_keeps_the_cause() {
        let (db, _path) = create_test_db();
        let height = Height::new(7);

        let tx = assert_ok!(db.begin_write());
        {
            let mut certificates = assert_ok!(tx.open_table(CERTIFICATES_TABLE));
            // An empty row belongs to neither format, so it is reported rather than rewritten.
            assert_ok!(certificates.insert(height, Vec::new()));
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let error = assert_err!(coordinator.migrate_height_keyed_table(
            CERTIFICATES_TABLE,
            SchemaVersion::V1,
            &migrator,
            false,
            MissingTablePolicy::Fail,
            UnreadableRowPolicy::Fail,
        ));

        assert_matches!(
            &error,
            StoreError::UnclassifiableRecord {
                migrator,
                location,
                conflict,
            } if migrator.as_str() == TestMigrator::NAME
                && location.as_str() == format!("{} height {height}", CERTIFICATES_TABLE.name())
                && *conflict == FormatConflict::Unrecognized
        );
        assert_some!(std::error::Error::source(&error));
    }

    /// The scratch tables hold one round of consensus state, so an absent one says nothing about
    /// the datadir. Migration reads them as empty and, unlike a node boot, leaves them uncreated.
    #[test]
    fn migration_treats_absent_scratch_tables_as_empty() {
        let (db, _path) = create_test_db();

        let tx = assert_ok!(db.begin_write());
        {
            let mut meta = assert_ok!(tx.open_table(METADATA_TABLE));
            assert_ok!(meta.insert("schema_version", SchemaVersion::V0));
            create_primary_tables(&tx);
            let _ = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let stats = assert_ok!(coordinator.migrate());

        assert_eq!(stats.records_scanned, 0);
        assert_eq!(
            assert_ok!(coordinator.current_schema_version()),
            Some(SchemaVersion::V3)
        );

        let read = assert_ok!(coordinator.db.begin_read());
        assert_matches!(
            read.open_table(UNDECIDED_BLOCKS_TABLE),
            Err(redb::TableError::TableDoesNotExist(_))
        );
        assert_matches!(
            read.open_table(PENDING_PROPOSAL_PARTS_TABLE),
            Err(redb::TableError::TableDoesNotExist(_))
        );
    }

    /// Same contract as the height-keyed loop, with the composite key rendered into the message
    /// because the helper cannot type it.
    #[test]
    fn fatal_scratch_row_failure_reports_the_row_and_keeps_the_cause() {
        let (db, _path) = create_test_db();
        let key = (Height::new(7), Round::new(1), BlockHash::from([9u8; 32]));

        let tx = assert_ok!(db.begin_write());
        {
            let mut undecided = assert_ok!(tx.open_table(UNDECIDED_BLOCKS_TABLE));
            // An empty row belongs to neither format, so it is reported rather than rewritten.
            assert_ok!(undecided.insert(key, Vec::new()));
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let error = assert_err!(coordinator.migrate_composite_keyed_table(
            UNDECIDED_BLOCKS_TABLE,
            SchemaVersion::V1,
            &migrator,
            false,
            MissingTablePolicy::Empty,
            UnreadableRowPolicy::Fail,
        ));

        assert_matches!(
            &error,
            StoreError::UnclassifiableRecord {
                migrator,
                location,
                conflict,
            } if migrator.as_str() == TestMigrator::NAME
                && location.as_str()
                    == format!("{} key {key:?}", UNDECIDED_BLOCKS_TABLE.name())
                && *conflict == FormatConflict::Unrecognized
        );
        assert_some!(std::error::Error::source(&error));
    }

    /// An unreadable row must not abort the rest of the table: it is counted as errored and left
    /// at V1, and a later readable V1 row in the same table is still rewritten to V2.
    #[test]
    fn migrate_invalid_payloads_counts_errored_rows_and_leaves_them_unmigrated() {
        use crate::decoder::decode_invalid_payloads;
        use crate::versions::InvalidPayloadsVersion;
        use alloy_rpc_types_engine::ExecutionPayloadV3;
        use arbitrary::Unstructured;
        use arc_consensus_types::payload::ArcPayload;

        let (db, _path) = create_test_db();
        let bad_height = Height::new(1);
        let good_height = Height::new(2);
        let inner = assert_ok!(Unstructured::new(&[0xcd; 1024]).arbitrary::<ExecutionPayloadV3>());
        let payload = ArcPayload::from(inner.clone());
        let bad_row = v1_invalid_payloads_row_with_nested(bad_height, vec![0x00]);
        let good_row = v1_invalid_payloads_row(good_height, inner);
        assert_eq!(bad_row[0], InvalidPayloadsVersion::V1 as u8);
        assert_eq!(good_row[0], InvalidPayloadsVersion::V1 as u8);

        let tx = assert_ok!(db.begin_write());
        {
            let mut invalid = assert_ok!(tx.open_table(INVALID_PAYLOADS_TABLE));
            assert_ok!(invalid.insert(bad_height, bad_row.clone()));
            assert_ok!(invalid.insert(good_height, good_row));
        }
        assert_ok!(tx.commit());

        let coordinator = MigrationCoordinator::new(db);
        let stats = assert_ok!(coordinator.migrate_height_keyed_table(
            INVALID_PAYLOADS_TABLE,
            SchemaVersion::V3,
            &migrators::InvalidPayloadsMigratorV1ToV2,
            false,
            MissingTablePolicy::Empty,
            UnreadableRowPolicy::Skip,
        ));

        assert_eq!(stats.records_scanned, 2);
        assert_eq!(stats.records_upgraded, 1);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.records_errored, 1);

        let tx = assert_ok!(coordinator.db.begin_read());
        let stored_bad = stored_row(&tx, INVALID_PAYLOADS_TABLE, bad_height);
        assert_eq!(stored_bad, bad_row);
        assert_eq!(stored_bad[0], InvalidPayloadsVersion::V1 as u8);

        let stored_good = stored_row(&tx, INVALID_PAYLOADS_TABLE, good_height);
        assert_eq!(stored_good[0], InvalidPayloadsVersion::V2 as u8);
        let decoded = assert_ok!(decode_invalid_payloads(&stored_good));
        assert_eq!(decoded.height, good_height);
        assert_eq!(decoded.payloads.len(), 1);
        assert_eq!(decoded.payloads[0].payload, Some(payload));
    }

    #[test]
    fn test_certificate_table_migration() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(CERTIFICATES_TABLE).unwrap();
        tx.commit().unwrap();

        // Insert some test data with old version (0)
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
            table.insert(Height::new(1), vec![0, 1, 2, 3, 4]).unwrap();
            table.insert(Height::new(2), vec![0, 5, 6, 7, 8]).unwrap();
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_height_keyed_table(
                CERTIFICATES_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 2);
        assert_eq!(stats.records_upgraded, 2);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.tables_migrated, 1);

        let db = coordinator.into_db();

        // Verify data was migrated
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(CERTIFICATES_TABLE).unwrap();
        let value = table.get(Height::new(1)).unwrap().unwrap();
        assert_eq!(value.value(), vec![1, 1, 2, 3, 4]);
    }

    #[test]
    fn test_no_migration_when_already_upgraded() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
        tx.commit().unwrap();

        // Insert data already at target version
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
            table.insert(Height::new(1), vec![1, 1, 2, 3, 4]).unwrap();
            table.insert(Height::new(2), vec![1, 5, 6, 7, 8]).unwrap();
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_height_keyed_table(
                DECIDED_BLOCKS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 2);
        assert_eq!(stats.records_upgraded, 0);
        assert_eq!(stats.records_skipped, 2);
    }

    #[test]
    fn test_mixed_versions_in_table() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
        tx.commit().unwrap();

        // Insert mixed version data
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();
            table.insert(Height::new(1), vec![0, 1, 2, 3]).unwrap(); // old version
            table.insert(Height::new(2), vec![1, 5, 6, 7]).unwrap(); // new version
            table.insert(Height::new(3), vec![0, 8, 9, 10]).unwrap(); // old version
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_height_keyed_table(
                DECIDED_BLOCKS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 3);
        assert_eq!(stats.records_upgraded, 2);
        assert_eq!(stats.records_skipped, 1);

        let db = coordinator.into_db();

        // Verify all data is now at version 1
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(DECIDED_BLOCKS_TABLE).unwrap();

        let value1 = table.get(Height::new(1)).unwrap().unwrap();
        assert_eq!(value1.value()[0], 1);

        let value2 = table.get(Height::new(2)).unwrap().unwrap();
        assert_eq!(value2.value()[0], 1);

        let value3 = table.get(Height::new(3)).unwrap().unwrap();
        assert_eq!(value3.value()[0], 1);
    }

    #[test]
    fn test_full_migration_flow() {
        let (db, _path) = create_test_db();

        // Create metadata table
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(METADATA_TABLE).unwrap();
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Check if migration is needed first (this initializes the schema version for a new database)
        let needs = coordinator.needs_migration(false).unwrap();
        assert!(!needs, "New database should not need migration");

        // Now migration should complete successfully with no data to migrate
        let result = coordinator.migrate();

        // Since we start at current version, no migration should be needed
        assert!(
            result.is_ok(),
            "Migration should succeed: {:?}",
            result.err()
        );
        let stats = result.unwrap();
        assert_eq!(
            stats.tables_migrated, 0,
            "No tables should be migrated when already at current version"
        );
    }

    #[test]
    fn test_needs_migration_without_metadata_table() {
        // Create old database without metadata table
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        // Should handle missing metadata table gracefully
        coordinator
            .ensure_metadata_table_exists()
            .expect("Should create metadata table");

        // Simulate old database that exists
        let needs = coordinator
            .needs_migration(true)
            .expect("Should check migration status");
        assert!(needs, "Old database with no version should need migration");

        // Verify it was set to v0
        let version = coordinator
            .current_schema_version()
            .expect("Should read version");
        assert_eq!(
            version,
            Some(SchemaVersion::V0),
            "Should be set to v0 after check"
        );
    }

    #[test]
    fn test_metadata_table_exists_idempotent() {
        let (db, _path) = create_test_db();
        let coordinator = MigrationCoordinator::new(db);

        // Call multiple times - should be idempotent
        coordinator
            .ensure_metadata_table_exists()
            .expect("First call should succeed");
        coordinator
            .ensure_metadata_table_exists()
            .expect("Second call should succeed");
        coordinator
            .ensure_metadata_table_exists()
            .expect("Third call should succeed");

        // Verify table is still accessible
        assert!(
            coordinator.current_schema_version().is_ok(),
            "Table should be accessible after multiple ensure calls"
        );
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn test_certificate_migration_batch_size_plus_one() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(CERTIFICATES_TABLE).unwrap();
        tx.commit().unwrap();

        // Insert BATCH_SIZE + 1 records with old version (0)
        // This tests that batch processing correctly handles the boundary
        let num_records = MigrationCoordinator::BATCH_SIZE + 1;
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(CERTIFICATES_TABLE).unwrap();
            for i in 1..=num_records {
                // Store height i with data [0, i_low, i_high, ...] where i is encoded as u16
                let mut data = vec![0]; // version 0
                data.push((i & 0xFF) as u8); // low byte of i
                data.push(((i >> 8) & 0xFF) as u8); // high byte of i
                table.insert(Height::new(i as u64), data).unwrap();
            }
        }
        tx.commit().unwrap();

        // Verify we have BATCH_SIZE + 1 records before migration
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(CERTIFICATES_TABLE).unwrap();
        let count = table.iter().unwrap().count();
        assert_eq!(
            count, num_records,
            "Should have BATCH_SIZE+1 records before migration"
        );
        drop(table);
        drop(tx);

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_height_keyed_table(
                CERTIFICATES_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Fail,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        // Verify all records were scanned and upgraded
        assert_eq!(
            stats.records_scanned, num_records,
            "Should scan all BATCH_SIZE+1 records"
        );
        assert_eq!(
            stats.records_upgraded, num_records,
            "Should upgrade all BATCH_SIZE+1 records"
        );
        assert_eq!(stats.records_skipped, 0, "Should not skip any records");
        assert_eq!(stats.tables_migrated, 1);

        let db = coordinator.into_db();

        // Verify all records were migrated correctly
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(CERTIFICATES_TABLE).unwrap();

        for i in 1..=num_records {
            let value = table.get(Height::new(i as u64)).unwrap().unwrap();
            let bytes = value.value();

            // Should be version 1 now
            assert_eq!(
                bytes[0], 1,
                "Record at height {} should be version 1 after migration",
                i
            );

            // Data should be preserved (low byte, high byte)
            assert_eq!(
                bytes[1],
                (i & 0xFF) as u8,
                "Record at height {} should have correct low byte",
                i
            );
            assert_eq!(
                bytes[2],
                ((i >> 8) & 0xFF) as u8,
                "Record at height {} should have correct high byte",
                i
            );
        }

        // Verify count is still correct
        let count = table.iter().unwrap().count();
        assert_eq!(
            count, num_records,
            "Should still have BATCH_SIZE+1 records after migration"
        );
    }

    #[test]
    fn test_undecided_blocks_migration() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
        tx.commit().unwrap();

        // Create test block hashes
        let hash1 = BlockHash::from([1u8; 32]);
        let hash2 = BlockHash::from([2u8; 32]);
        let hash3 = BlockHash::from([3u8; 32]);

        // Insert some test data with old version (0)
        // Using composite keys (height, round, block_hash) as per table definition
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
            table
                .insert((Height::new(1), Round::new(0), hash1), vec![0, 1, 2, 3, 4])
                .unwrap();
            table
                .insert((Height::new(1), Round::new(1), hash2), vec![0, 5, 6, 7, 8])
                .unwrap();
            table
                .insert(
                    (Height::new(2), Round::new(0), hash3),
                    vec![0, 9, 10, 11, 12],
                )
                .unwrap();
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_composite_keyed_table(
                UNDECIDED_BLOCKS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 3);
        assert_eq!(stats.records_upgraded, 3);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.tables_migrated, 1);

        let db = coordinator.into_db();

        // Verify data was migrated
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
        let value = table
            .get((Height::new(1), Round::new(0), hash1))
            .unwrap()
            .unwrap();
        assert_eq!(value.value(), vec![1, 1, 2, 3, 4]);

        let value = table
            .get((Height::new(1), Round::new(1), hash2))
            .unwrap()
            .unwrap();
        assert_eq!(value.value(), vec![1, 5, 6, 7, 8]);

        let value = table
            .get((Height::new(2), Round::new(0), hash3))
            .unwrap()
            .unwrap();
        assert_eq!(value.value(), vec![1, 9, 10, 11, 12]);
    }

    #[test]
    fn test_undecided_blocks_migration_empty_table() {
        let (db, _path) = create_test_db();

        // Create empty table
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration on empty table
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_composite_keyed_table(
                UNDECIDED_BLOCKS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 0);
        assert_eq!(stats.records_upgraded, 0);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.tables_migrated, 1);
    }

    #[test]
    fn test_undecided_blocks_migration_mixed_versions() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
        tx.commit().unwrap();

        // Create test block hashes
        let hash1 = BlockHash::from([1u8; 32]);
        let hash2 = BlockHash::from([2u8; 32]);
        let hash3 = BlockHash::from([3u8; 32]);

        // Insert mixed version data
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();
            table
                .insert((Height::new(1), Round::new(0), hash1), vec![0, 1, 2, 3])
                .unwrap(); // old version
            table
                .insert((Height::new(1), Round::new(1), hash2), vec![1, 5, 6, 7])
                .unwrap(); // new version
            table
                .insert((Height::new(2), Round::new(0), hash3), vec![0, 8, 9, 10])
                .unwrap(); // old version
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_composite_keyed_table(
                UNDECIDED_BLOCKS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 3);
        assert_eq!(stats.records_upgraded, 2);
        assert_eq!(stats.records_skipped, 1);

        let db = coordinator.into_db();

        // Verify all data is now at version 1
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(UNDECIDED_BLOCKS_TABLE).unwrap();

        let value1 = table
            .get((Height::new(1), Round::new(0), hash1))
            .unwrap()
            .unwrap();
        assert_eq!(value1.value()[0], 1);

        let value2 = table
            .get((Height::new(1), Round::new(1), hash2))
            .unwrap()
            .unwrap();
        assert_eq!(value2.value()[0], 1);

        let value3 = table
            .get((Height::new(2), Round::new(0), hash3))
            .unwrap()
            .unwrap();
        assert_eq!(value3.value()[0], 1);
    }

    #[test]
    fn test_pending_parts_migration() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
        tx.commit().unwrap();

        // Create test block hashes
        let hash1 = BlockHash::from([1u8; 32]);
        let hash2 = BlockHash::from([2u8; 32]);
        let hash3 = BlockHash::from([3u8; 32]);
        let hash4 = BlockHash::from([4u8; 32]);

        // Insert some test data with old version (0)
        // Using composite keys (height, round, block_hash) as per table definition
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
            table
                .insert((Height::new(1), Round::new(0), hash1), vec![0, 1, 2, 3, 4])
                .unwrap();
            table
                .insert((Height::new(1), Round::new(0), hash2), vec![0, 5, 6, 7, 8])
                .unwrap();
            table
                .insert(
                    (Height::new(1), Round::new(1), hash3),
                    vec![0, 9, 10, 11, 12],
                )
                .unwrap();
            table
                .insert(
                    (Height::new(2), Round::new(0), hash4),
                    vec![0, 13, 14, 15, 16],
                )
                .unwrap();
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_composite_keyed_table(
                PENDING_PROPOSAL_PARTS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 4);
        assert_eq!(stats.records_upgraded, 4);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.tables_migrated, 1);

        let db = coordinator.into_db();

        // Verify data was migrated
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();

        let value = table
            .get((Height::new(1), Round::new(0), hash1))
            .unwrap()
            .unwrap();
        assert_eq!(value.value(), vec![1, 1, 2, 3, 4]);

        let value = table
            .get((Height::new(1), Round::new(0), hash2))
            .unwrap()
            .unwrap();
        assert_eq!(value.value(), vec![1, 5, 6, 7, 8]);

        let value = table
            .get((Height::new(1), Round::new(1), hash3))
            .unwrap()
            .unwrap();
        assert_eq!(value.value(), vec![1, 9, 10, 11, 12]);

        let value = table
            .get((Height::new(2), Round::new(0), hash4))
            .unwrap()
            .unwrap();
        assert_eq!(value.value(), vec![1, 13, 14, 15, 16]);
    }

    #[test]
    fn test_pending_parts_migration_empty_table() {
        let (db, _path) = create_test_db();

        // Create empty table
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration on empty table
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_composite_keyed_table(
                PENDING_PROPOSAL_PARTS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 0);
        assert_eq!(stats.records_upgraded, 0);
        assert_eq!(stats.records_skipped, 0);
        assert_eq!(stats.tables_migrated, 1);
    }

    #[test]
    fn test_pending_parts_migration_mixed_versions() {
        let (db, _path) = create_test_db();

        // Create tables
        let tx = db.begin_write().unwrap();
        let _ = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
        tx.commit().unwrap();

        // Create test block hashes
        let hash1 = BlockHash::from([1u8; 32]);
        let hash2 = BlockHash::from([2u8; 32]);
        let hash3 = BlockHash::from([3u8; 32]);
        let hash4 = BlockHash::from([4u8; 32]);

        // Insert mixed version data
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();
            table
                .insert((Height::new(1), Round::new(0), hash1), vec![0, 1, 2, 3])
                .unwrap(); // old version
            table
                .insert((Height::new(1), Round::new(0), hash2), vec![1, 5, 6, 7])
                .unwrap(); // new version
            table
                .insert((Height::new(1), Round::new(1), hash3), vec![0, 8, 9, 10])
                .unwrap(); // old version
            table
                .insert((Height::new(2), Round::new(0), hash4), vec![1, 11, 12, 13])
                .unwrap(); // new version
        }
        tx.commit().unwrap();

        let coordinator = MigrationCoordinator::new(db);

        // Run migration
        let migrator = TestMigrator {
            from: SchemaVersion::V0,
            to: SchemaVersion::V1,
        };
        let stats = coordinator
            .migrate_composite_keyed_table(
                PENDING_PROPOSAL_PARTS_TABLE,
                SchemaVersion::V1,
                &migrator,
                false,
                MissingTablePolicy::Empty,
                UnreadableRowPolicy::Fail,
            )
            .unwrap();

        assert_eq!(stats.records_scanned, 4);
        assert_eq!(stats.records_upgraded, 2);
        assert_eq!(stats.records_skipped, 2);

        let db = coordinator.into_db();

        // Verify all data is now at version 1
        let tx = db.begin_read().unwrap();
        let table = tx.open_table(PENDING_PROPOSAL_PARTS_TABLE).unwrap();

        let value1 = table
            .get((Height::new(1), Round::new(0), hash1))
            .unwrap()
            .unwrap();
        assert_eq!(value1.value()[0], 1);

        let value2 = table
            .get((Height::new(1), Round::new(0), hash2))
            .unwrap()
            .unwrap();
        assert_eq!(value2.value()[0], 1);

        let value3 = table
            .get((Height::new(1), Round::new(1), hash3))
            .unwrap()
            .unwrap();
        assert_eq!(value3.value()[0], 1);

        let value4 = table
            .get((Height::new(2), Round::new(0), hash4))
            .unwrap()
            .unwrap();
        assert_eq!(value4.value()[0], 1);
    }
}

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

use super::{FormatConflict, Migrator, RecordState};
use crate::decoder::{
    decode_block, decode_certificate, decode_decided_payload, decode_invalid_payloads,
    decode_proposal_parts, DecodeError,
};
use crate::encoder::encode_invalid_payloads;
use crate::store::StoreError;
use crate::versions::{
    CommitCertificateVersion, ConsensusBlockVersion, ExecutionPayloadVersion,
    InvalidPayloadsVersion, ProposalPartsVersion,
};

/// Set of migrators for all tables at a specific schema version
pub struct MigratorSet {
    pub certificate: Box<dyn Migrator>,
    pub decided_block: Box<dyn Migrator>,
    pub undecided_block: Box<dyn Migrator>,
    pub pending_parts: Box<dyn Migrator>,
    pub invalid_payloads: Box<dyn Migrator>,
}

impl MigratorSet {
    /// Get migrators for schema version 1.
    ///
    /// Schema v0 records carry no version byte; this step adds one to each.
    pub fn v1() -> Self {
        Self {
            certificate: Box::new(AddVersionPrefix::new(
                "CommitCertificate v0->v1",
                CommitCertificateVersion::V1 as u8,
                |bytes| decode_certificate(bytes).is_ok(),
            )),
            decided_block: Box::new(AddVersionPrefix::new(
                "ExecutionPayload v0->v3",
                ExecutionPayloadVersion::V3 as u8,
                |bytes| decode_decided_payload(bytes).is_ok(),
            )),
            undecided_block: Box::new(AddVersionPrefix::new(
                "ConsensusBlock v0->v1",
                ConsensusBlockVersion::V1 as u8,
                |bytes| decode_block(bytes).is_ok(),
            )),
            pending_parts: Box::new(AddVersionPrefix::new(
                "ProposalParts v0->v1",
                ProposalPartsVersion::V1 as u8,
                |bytes| decode_proposal_parts(bytes).is_ok(),
            )),
            // The invalid-payloads table postdates the v0 (unversioned) schema, so a v0->v1
            // datadir has no rows here to touch.
            invalid_payloads: Box::new(UnchangedTable::new("InvalidPayloads v0->v1 (untouched)")),
        }
    }

    /// Get migrators for schema version 2.
    ///
    /// v2 only introduced `MisbehaviorEvidenceVersion::V2`, which the migration
    /// coordinator does not cover — evidence rows are read through a decoder that
    /// accepts both versions, so nothing needs rewriting. None of the five tables
    /// below changed shape, so each is left unread: `UnchangedTable` reports
    /// itself a no-op and the coordinator skips iterating it entirely.
    pub fn v2() -> Self {
        Self {
            certificate: Box::new(UnchangedTable::new("CommitCertificate v1->v2")),
            decided_block: Box::new(UnchangedTable::new("ExecutionPayload v1->v2")),
            undecided_block: Box::new(UnchangedTable::new("ConsensusBlock v1->v2")),
            pending_parts: Box::new(UnchangedTable::new("ProposalParts v1->v2")),
            invalid_payloads: Box::new(UnchangedTable::new("InvalidPayloads v1->v2 (untouched)")),
        }
    }

    /// Get migrators for schema version 3, where the payload tables hold either
    /// [`ArcPayload`][arc_consensus_types::payload::ArcPayload] variant.
    ///
    /// The payload tables need no rewrite: an `ExecutionPayloadVersion::V3` decided row and a
    /// `ConsensusBlockVersion::V1` undecided row are both read as they stand. The invalid-payloads
    /// table is the exception: its V1 rows are rewritten to V2 by [`InvalidPayloadsMigratorV1ToV2`].
    pub fn v3() -> Self {
        Self {
            certificate: Box::new(UnchangedTable::new("CommitCertificate v2->v3 (untouched)")),
            decided_block: Box::new(UnchangedTable::new("ExecutionPayload v2->v3 (untouched)")),
            undecided_block: Box::new(UnchangedTable::new("ConsensusBlock v2->v3 (untouched)")),
            pending_parts: Box::new(UnchangedTable::new("ProposalParts v2->v3 (untouched)")),
            invalid_payloads: Box::new(InvalidPayloadsMigratorV1ToV2),
        }
    }

    /// Whether every table's migrator is a no-op, so the step reads no records.
    pub fn is_noop(&self) -> bool {
        [
            &self.certificate,
            &self.decided_block,
            &self.undecided_block,
            &self.pending_parts,
            &self.invalid_payloads,
        ]
        .iter()
        .all(|migrator| migrator.is_noop())
    }
}

/// Migrator for a table whose encoding did not change in this schema step.
///
/// Reports itself a no-op, so the coordinator skips the table without reading or
/// rewriting any record.
pub struct UnchangedTable {
    name: &'static str,
}

impl UnchangedTable {
    pub fn new(name: &'static str) -> Self {
        Self { name }
    }
}

impl Migrator for UnchangedTable {
    fn name(&self) -> &str {
        self.name
    }

    fn migrate(&self, old_bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
        Ok(old_bytes.to_vec())
    }

    /// Every record is already in its final shape for this step, whatever byte it starts with.
    fn classify(&self, _bytes: &[u8]) -> Result<RecordState, FormatConflict> {
        Ok(RecordState::Migrated)
    }

    fn is_noop(&self) -> bool {
        true
    }
}

/// Rewrites an invalid-payloads row from V1 framing (nested payload is bare SSZ, assumed Legacy)
/// to V2 framing (nested payload leads with its own payload version byte).
///
/// Source and target rows carry distinct leading bytes, so the byte alone separates them.
pub struct InvalidPayloadsMigratorV1ToV2;

impl Migrator for InvalidPayloadsMigratorV1ToV2 {
    fn name(&self) -> &str {
        "InvalidPayloads v1->v2"
    }

    fn migrate(&self, old_bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
        let stored = decode_invalid_payloads(old_bytes).map_err(StoreError::Decode)?;
        encode_invalid_payloads(&stored).map_err(StoreError::Protobuf)
    }

    fn classify(&self, bytes: &[u8]) -> Result<RecordState, FormatConflict> {
        match bytes.first() {
            Some(&v) if v == InvalidPayloadsVersion::V2 as u8 => Ok(RecordState::Migrated),
            Some(&v) if v == InvalidPayloadsVersion::V1 as u8 => Ok(RecordState::Pending),
            _ => Err(FormatConflict::Unrecognized),
        }
    }
}

/// Migrator for a step that prefixes a previously unversioned encoding with a
/// version byte, leaving the encoded body untouched.
///
/// Source and target records differ only by that leading byte, so the byte alone
/// cannot separate them — an unversioned body may itself begin with the target
/// version. They are told apart by decoding instead.
pub struct AddVersionPrefix {
    name: &'static str,
    target: u8,
    decodes: fn(&[u8]) -> bool,
}

impl AddVersionPrefix {
    fn new(name: &'static str, target: u8, decodes: fn(&[u8]) -> bool) -> Self {
        Self {
            name,
            target,
            decodes,
        }
    }

    #[allow(clippy::arithmetic_side_effects)] // 1 + slice.len() cannot overflow usize
    fn with_prefix(&self, bytes: &[u8]) -> Vec<u8> {
        let mut prefixed = Vec::with_capacity(1 + bytes.len());
        prefixed.push(self.target);
        prefixed.extend_from_slice(bytes);
        prefixed
    }
}

impl Migrator for AddVersionPrefix {
    fn name(&self) -> &str {
        self.name
    }

    fn migrate(&self, old_bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
        if old_bytes.is_empty() {
            return Err(StoreError::Decode(DecodeError::EmptyVersion));
        }

        Ok(self.with_prefix(old_bytes))
    }

    fn classify(&self, bytes: &[u8]) -> Result<RecordState, FormatConflict> {
        if bytes.is_empty() {
            return Err(FormatConflict::Unrecognized);
        }

        let decodes = self.decodes;

        match (decodes(bytes), decodes(&self.with_prefix(bytes))) {
            (true, false) => Ok(RecordState::Migrated),
            (false, true) => Ok(RecordState::Pending),
            (true, true) => Err(FormatConflict::Ambiguous),
            (false, false) => Err(FormatConflict::Unrecognized),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder;
    use crate::migrations::{v1_invalid_payloads_row, v1_invalid_payloads_row_with_nested};
    use crate::test_fixtures;
    use arc_consensus_types::payload::ArcPayload;
    use arc_consensus_types::Height;
    use arc_shared::assertions::{assert_err, assert_ok};

    /// The four prefixing migrators paired with a record each one accepts, in the
    /// v1 row encoding (version byte included).
    fn migrators_with_target_records() -> Vec<(Box<dyn Migrator>, Vec<u8>)> {
        let set = MigratorSet::v1();

        vec![
            (
                set.certificate,
                encoder::encode_certificate(&test_fixtures::stored_commit_certificate()).unwrap(),
            ),
            (set.decided_block, test_fixtures::v1_decided_payload_row()),
            (set.undecided_block, test_fixtures::v1_block_row()),
            (
                set.pending_parts,
                encoder::encode_proposal_parts(&test_fixtures::proposal_parts()).unwrap(),
            ),
        ]
    }

    #[test]
    fn test_migrator_set_v1() {
        let migrators = MigratorSet::v1();

        assert_eq!(migrators.certificate.name(), "CommitCertificate v0->v1");
        assert_eq!(migrators.decided_block.name(), "ExecutionPayload v0->v3");
        assert_eq!(migrators.undecided_block.name(), "ConsensusBlock v0->v1");
        assert_eq!(migrators.pending_parts.name(), "ProposalParts v0->v1");
        assert_eq!(
            migrators.invalid_payloads.name(),
            "InvalidPayloads v0->v1 (untouched)"
        );
    }

    /// A dry run prints one line per step per table and identifies the step by migrator name, so
    /// a name shared by two slots hides which of them rewrites rows.
    #[test]
    fn migrator_names_are_unique_across_the_chain() {
        let sets = [MigratorSet::v1(), MigratorSet::v2(), MigratorSet::v3()];
        let mut names: Vec<&str> = sets
            .iter()
            .flat_map(|set| {
                [
                    set.certificate.name(),
                    set.decided_block.name(),
                    set.undecided_block.name(),
                    set.pending_parts.name(),
                    set.invalid_payloads.name(),
                ]
            })
            .collect();
        names.sort_unstable();

        let duplicates: Vec<&str> = names
            .windows(2)
            .filter(|w| w[0] == w[1])
            .map(|w| w[0])
            .collect();
        assert!(
            duplicates.is_empty(),
            "duplicate migrator names: {duplicates:?}"
        );
    }

    #[test]
    fn invalid_payloads_migrator_only_lands_in_v3() {
        let v1_row = [InvalidPayloadsVersion::V1 as u8, 0, 1, 2];

        assert_eq!(
            MigratorSet::v1().invalid_payloads.classify(&v1_row),
            Ok(RecordState::Migrated)
        );
        assert_eq!(
            MigratorSet::v2().invalid_payloads.classify(&v1_row),
            Ok(RecordState::Migrated)
        );

        assert_eq!(
            MigratorSet::v3().invalid_payloads.name(),
            "InvalidPayloads v1->v2"
        );
        // A V1 row is picked up.
        assert_eq!(
            MigratorSet::v3().invalid_payloads.classify(&v1_row),
            Ok(RecordState::Pending)
        );
        // V2 rows are already converged; the step must leave them alone.
        assert_eq!(
            MigratorSet::v3().invalid_payloads.classify(&[
                InvalidPayloadsVersion::V2 as u8,
                0,
                1,
                2
            ]),
            Ok(RecordState::Migrated)
        );
    }

    #[test]
    fn test_invalid_payloads_migrator_migrate() {
        let height = Height::new(7);

        let migrator = InvalidPayloadsMigratorV1ToV2;
        let inner = test_fixtures::execution_payload();
        let payload = ArcPayload::from(inner.clone());
        let v1_row = v1_invalid_payloads_row(height, inner);
        assert_eq!(v1_row[0], InvalidPayloadsVersion::V1 as u8);

        // The rewrite re-frames the row to V2 and round-trips to the same payload.
        let migrated = assert_ok!(migrator.migrate(&v1_row));
        assert_eq!(migrated[0], InvalidPayloadsVersion::V2 as u8);
        let decoded = assert_ok!(decode_invalid_payloads(&migrated));
        assert_eq!(decoded.height, height);
        assert_eq!(decoded.payloads.len(), 1);
        assert_eq!(decoded.payloads[0].payload, Some(payload));

        // A nested payload too short for Legacy SSZ surfaces as an error, not a silent rewrite.
        assert_err!(migrator.migrate(&v1_invalid_payloads_row_with_nested(height, vec![0x00])));
    }

    #[test]
    fn test_migrate_prepends_target_version_and_preserves_body() {
        for (migrator, target_record) in migrators_with_target_records() {
            let source_record = &target_record[1..];

            let migrated = migrator.migrate(source_record).unwrap();

            assert_eq!(
                migrated,
                target_record,
                "{} should reproduce the current encoding",
                migrator.name()
            );
        }
    }

    #[test]
    fn test_migrate_rejects_empty_record() {
        for (migrator, _) in migrators_with_target_records() {
            assert!(matches!(
                migrator.migrate(&[]),
                Err(StoreError::Decode(DecodeError::EmptyVersion))
            ));
        }
    }

    #[test]
    fn test_classify_reports_source_records_as_pending() {
        for (migrator, target_record) in migrators_with_target_records() {
            assert_eq!(
                migrator.classify(&target_record[1..]),
                Ok(RecordState::Pending),
                "{} should recognize an unversioned record",
                migrator.name()
            );
        }
    }

    #[test]
    fn test_classify_reports_target_records_as_migrated() {
        for (migrator, target_record) in migrators_with_target_records() {
            assert_eq!(
                migrator.classify(&target_record),
                Ok(RecordState::Migrated),
                "{} should recognize an already migrated record",
                migrator.name()
            );
        }
    }

    #[test]
    fn test_classify_rejects_a_record_carrying_two_version_prefixes() {
        for (migrator, target_record) in migrators_with_target_records() {
            let doubly_prefixed = migrator.migrate(&target_record).unwrap();

            assert_eq!(
                migrator.classify(&doubly_prefixed),
                Err(FormatConflict::Unrecognized),
                "{} should refuse a record it cannot attribute",
                migrator.name()
            );
        }
    }

    #[test]
    fn test_classify_rejects_empty_record() {
        for (migrator, _) in migrators_with_target_records() {
            assert_eq!(migrator.classify(&[]), Err(FormatConflict::Unrecognized));
        }
    }

    #[test]
    fn test_classify_rejects_arbitrary_bytes() {
        for (migrator, _) in migrators_with_target_records() {
            assert_eq!(
                migrator.classify(&[5, 10, 20, 30]),
                Err(FormatConflict::Unrecognized),
                "{} should refuse a record it cannot attribute",
                migrator.name()
            );
        }
    }
}

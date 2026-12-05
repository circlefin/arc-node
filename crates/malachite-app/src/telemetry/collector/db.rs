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

//! Per-height consensus-DB collection (commits + sparse optional categories).

use std::collections::BTreeSet;

use tracing::warn;

use arc_consensus_db::{RangeFailureReason, RangeQueryResult};
use arc_consensus_types::{Height, StoredCommitCertificate};

use crate::request::CommitCertificateInfo;
use crate::rpc::types::{RpcInvalidPayloads, RpcMisbehaviorEvidence, RpcProposalMonitorData};

use super::super::bundle::{RecordCategory, TelemetryRecord};
use super::super::records::TelemetryCommitCertificate;
use super::{sparse_db_records, whole_range, CollectError, DbBatch, GapReason, NodeCollector};

/// Telemetry reads whole heights, never a page of them; see [`whole_range`].
/// The sender's bundle budget is what bounds the export instead.
const NO_PAGE_BUDGET: usize = usize::MAX;

impl NodeCollector {
    /// Commit certificates for the delivery cursor (proposer is stored on each
    /// certificate).
    ///
    /// Within the retained height window certificates are dense: every height
    /// has a row. Telemetry only requests heights inside that window (the sender
    /// clamps to `head` and jumps past prune gaps before collecting), so an
    /// `Unavailable` result always leads at `from` — prune gap at the cursor,
    /// corrupt/undecodable row at the cursor, etc. Mid-range holes are not
    /// expected and become [`CollectError::CommitUnreadable`].
    ///
    /// A leading failure yields [`DbBatch::Skip`] (no warn here — the sender's
    /// gap path owns the single operator surface).
    /// That skip is intentional and permanent. Transient `Internal` blips that
    /// look like a contiguous leading failure are treated the same as
    /// corruption. Retrying would only stall delivery until pruning outran the
    /// cursor, at which point the sender's prune-gap path would jump ahead with
    /// a larger gap — pruning is already independent of this cursor (ADR-0008).
    ///
    /// Collector `Pruned` leading skips are a race safety net after the sender's
    /// proactive window jump; both use [`GapReason::Pruned`].
    pub(super) async fn commit_records(
        &self,
        from: Height,
        count: u64,
    ) -> Result<DbBatch, CollectError> {
        let Some(result) = whole_range(
            self.store
                .get_certificate_range(from, count, NO_PAGE_BUDGET)
                .await?,
        )?
        else {
            return Ok(DbBatch::CaughtUp);
        };

        let stored = match result {
            RangeQueryResult::Complete(certs) => certs,
            RangeQueryResult::Unavailable {
                reason,
                failed_heights,
            } => {
                return handle_commit_unavailable(from, count, reason, &failed_heights);
            }
        };

        encode_commit_batch(from, count, stored)
    }

    pub(super) async fn misbehavior_records(
        &self,
        from: Height,
        count: u64,
    ) -> Result<Vec<TelemetryRecord>, CollectError> {
        sparse_db_records(
            whole_range(
                self.store
                    .get_misbehavior_evidence_range(from, count, NO_PAGE_BUDGET)
                    .await?,
            )?,
            |evidence| !evidence.is_empty(),
            |evidence| {
                let height = evidence.height.as_u64();
                TelemetryRecord::new(
                    RecordCategory::MisbehaviorEvidence,
                    height,
                    &RpcMisbehaviorEvidence::from(evidence),
                )
                .map_err(CollectError::from)
            },
        )
    }

    pub(super) async fn proposal_monitor_records(
        &self,
        from: Height,
        count: u64,
    ) -> Result<Vec<TelemetryRecord>, CollectError> {
        // Present-rows range: holes are omitted (unlike the RPC range API, which
        // treats NotRecorded as Unavailable for the whole window).
        sparse_db_records(
            whole_range(
                self.store
                    .get_proposal_monitor_data_present(from, count, NO_PAGE_BUDGET)
                    .await?,
            )?,
            |_| true,
            |data| {
                let height = data.height.as_u64();
                TelemetryRecord::new(
                    RecordCategory::ProposalMonitor,
                    height,
                    &RpcProposalMonitorData::from(data),
                )
                .map_err(CollectError::from)
            },
        )
    }

    pub(super) async fn invalid_payload_records(
        &self,
        from: Height,
        count: u64,
    ) -> Result<Vec<TelemetryRecord>, CollectError> {
        // Store synthesizes empty rows for untouched heights; ship only real ones.
        sparse_db_records(
            whole_range(
                self.store
                    .get_invalid_payloads_range(from, count, NO_PAGE_BUDGET)
                    .await?,
            )?,
            |stored| !stored.payloads.is_empty(),
            |stored| {
                let height = stored.height.as_u64();
                let payloads = RpcInvalidPayloads::from(stored);
                TelemetryRecord::new(RecordCategory::InvalidPayloads, height, &payloads)
                    .map_err(CollectError::from)
            },
        )
    }
}

/// Encode a dense `Complete` certificate range. Every row must carry a proposer
/// (`insert_decided_block` always writes `Some` since v0.6.0 / #1012).
///
/// **Policy:** `proposer: None` is decode compatibility for pre-v0.6.0 rows only.
/// Telemetry does not skip or salvage those heights — the batch fails with
/// [`CollectError::CommitUnreadable`] (see [`GapReason`] docs: not a gap skip).
fn encode_commit_batch(
    from: Height,
    count: u64,
    stored: Vec<StoredCommitCertificate>,
) -> Result<DbBatch, CollectError> {
    let mut records = Vec::with_capacity(stored.len());
    for item in stored {
        let height = item.certificate.height.as_u64();
        let Some(proposer) = item.proposer else {
            // Deliberate: unsupported pre-v0.6.0 row, not a leading Skip.
            return Err(CollectError::CommitUnreadable);
        };
        records.push(TelemetryRecord::new(
            RecordCategory::Commit,
            height,
            &TelemetryCommitCertificate::from(CommitCertificateInfo {
                certificate: item.certificate,
                certificate_type: item.certificate_type,
                proposer,
            }),
        )?);
    }
    Ok(DbBatch::Ready {
        db_records: records,
        covered_through: Height::new(from.as_u64().saturating_add(count.saturating_sub(1))),
    })
}

fn gap_reason(reason: RangeFailureReason) -> GapReason {
    match reason {
        RangeFailureReason::Pruned | RangeFailureReason::BelowHistoryFloor => GapReason::Pruned {
            cursor: None,
            earliest_retained: None,
        },
        _ => GapReason::Unreadable,
    }
}

fn handle_commit_unavailable(
    from: Height,
    count: u64,
    reason: RangeFailureReason,
    failed_heights: &[Height],
) -> Result<DbBatch, CollectError> {
    // Leading contiguous failures skip permanently on first observation (see
    // `commit_records` docs). Mid-range Unavailable is not expected for dense
    // certificates inside the retained window.
    let Some(skip_through) = leading_skip_through(from, failed_heights) else {
        warn!(
            ?reason,
            failed = failed_heights.len(),
            %from,
            count,
            "telemetry: unexpected non-leading commit Unavailable; failing collect"
        );
        return Err(CollectError::CommitUnreadable);
    };

    Ok(DbBatch::Skip {
        through: skip_through,
        reason: gap_reason(reason),
    })
}

/// End of the contiguous failed-height run starting at `from`, if any.
fn leading_skip_through(from: Height, failed_heights: &[Height]) -> Option<Height> {
    if failed_heights.is_empty() {
        return None;
    }

    let heights: BTreeSet<u64> = failed_heights.iter().map(Height::as_u64).collect();

    if heights.first().copied()? != from.as_u64() {
        return None;
    }

    let mut through = from.as_u64();
    for &height in heights.iter().skip(1) {
        if height == through.saturating_add(1) {
            through = height;
        } else {
            break;
        }
    }

    Some(Height::new(through))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_consensus_db::RangeFailureReason;
    use arc_consensus_types::{
        Address, BlockHash, CommitCertificate, CommitCertificateType, Height, Round,
        StoredCommitCertificate, ValueId,
    };

    fn stored_cert(height: u64, proposer: Option<Address>) -> StoredCommitCertificate {
        StoredCommitCertificate {
            certificate: CommitCertificate::new(
                Height::new(height),
                Round::new(0),
                ValueId::new(BlockHash::new([0xAA; 32])),
                vec![],
            ),
            certificate_type: CommitCertificateType::Minimal,
            proposer,
        }
    }

    #[test]
    fn encode_commit_batch_rejects_missing_proposer_at_cursor() {
        let from = Height::new(10);
        let err = encode_commit_batch(from, 3, vec![stored_cert(10, None)])
            .expect_err("pre-v0.6.0 row without proposer is unsupported");
        assert!(matches!(err, CollectError::CommitUnreadable));
    }

    #[test]
    fn encode_commit_batch_rejects_missing_proposer_mid_range() {
        let from = Height::new(10);
        let proposer = Address::new([0x42; 20]);
        let err = encode_commit_batch(
            from,
            3,
            vec![
                stored_cert(10, Some(proposer)),
                stored_cert(11, None),
                stored_cert(12, Some(proposer)),
            ],
        )
        .expect_err("any None proposer fails the batch; no prefix salvage");
        assert!(matches!(err, CollectError::CommitUnreadable));
    }

    #[test]
    fn encode_commit_batch_ready_when_every_row_has_proposer() {
        let from = Height::new(10);
        let proposer = Address::new([0x42; 20]);
        let batch = encode_commit_batch(
            from,
            3,
            vec![
                stored_cert(10, Some(proposer)),
                stored_cert(11, Some(proposer)),
                stored_cert(12, Some(proposer)),
            ],
        )
        .expect("v0.6.0+ rows encode");
        let DbBatch::Ready {
            db_records,
            covered_through,
        } = batch
        else {
            panic!("dense v0.6.0+ range must encode as Ready");
        };
        assert_eq!(covered_through, Height::new(12));
        assert_eq!(
            db_records.iter().map(|r| r.height).collect::<Vec<_>>(),
            vec![10, 11, 12],
            "one Commit record per height, in range order"
        );
    }

    #[test]
    fn leading_skip_through_skips_only_the_contiguous_leading_run() {
        let from = Height::new(100);
        assert_eq!(
            leading_skip_through(from, &[Height::new(100), Height::new(101)]),
            Some(Height::new(101))
        );
        assert_eq!(leading_skip_through(from, &[Height::new(163)]), None);
        assert_eq!(
            leading_skip_through(from, &[Height::new(100), Height::new(102)]),
            Some(Height::new(100))
        );
    }

    #[test]
    fn leading_skip_carries_gap_reason() {
        let from = Height::new(10);
        let failed = [Height::new(10), Height::new(11)];

        for reason in [
            RangeFailureReason::Pruned,
            RangeFailureReason::BelowHistoryFloor,
        ] {
            let batch = handle_commit_unavailable(from, 5, reason, &failed).expect("skip");
            assert!(matches!(
                batch,
                DbBatch::Skip {
                    through,
                    reason: GapReason::Pruned {
                        cursor: None,
                        earliest_retained: None,
                    },
                } if through == Height::new(11)
            ));
        }

        for reason in [
            RangeFailureReason::AboveCurrentHead,
            RangeFailureReason::NotRecorded,
            RangeFailureReason::Internal,
        ] {
            let batch = handle_commit_unavailable(from, 5, reason, &failed).expect("skip");
            assert!(
                matches!(
                    batch,
                    DbBatch::Skip {
                        through,
                        reason: GapReason::Unreadable,
                    } if through == Height::new(11)
                ),
                "non-Pruned leading skip must be Unreadable ({reason:?})"
            );
        }
    }

    #[test]
    fn mixed_class_contiguous_run_is_labeled_with_leading_reason() {
        // `failed_heights` can now include later heights that failed for a
        // different class than `reason`. The skip still spans the contiguous
        // leading run and is labeled with the lowest height's class.
        let from = Height::new(10);
        let failed = [Height::new(10), Height::new(11), Height::new(12)];
        let batch = handle_commit_unavailable(from, 5, RangeFailureReason::Pruned, &failed)
            .expect("contiguous mixed-class run still skips");
        assert!(matches!(
            batch,
            DbBatch::Skip {
                through,
                reason: GapReason::Pruned {
                    cursor: None,
                    earliest_retained: None,
                },
            } if through == Height::new(12)
        ));
    }

    #[test]
    fn non_leading_unavailable_is_unreadable() {
        let err = handle_commit_unavailable(
            Height::new(10),
            5,
            RangeFailureReason::Internal,
            &[Height::new(12)],
        )
        .expect_err("mid-range Unavailable must not skip");
        assert!(matches!(err, CollectError::CommitUnreadable));
    }
}

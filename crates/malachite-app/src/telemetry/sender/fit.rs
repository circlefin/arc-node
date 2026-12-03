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

//! In-memory fit policy for `max_bundle_bytes` (ADR-0008).
//!
//! Callers pass DB-only record slices from `db_batch`; these helpers do not
//! re-filter by category. Oversize shrink order is owned here:
//! `DeferApi` → `Halve` → `DropHeight`.

use itertools::{Itertools, MinMaxResult};

use arc_consensus_types::Height;

use super::super::bundle::TelemetryRecord;

/// Next shrink step after a candidate fails the compressed-size probe.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum OversizeAction {
    /// Drop API records / config snapshot from this tick and retry DB records alone.
    DeferApi,
    /// Keep the lower half of the DB height window.
    Halve { new_through: Height },
    /// Single-height DB batch still oversize — advance the cursor past it.
    DropHeight { through: Height },
    /// No further shrink is possible (empty candidate or missing window).
    /// Caller must idle — do not loop.
    Abandon,
}

/// Decide the next shrink step for an oversize candidate.
///
/// Pure function of the candidate: prefer deferring API records before
/// bisecting DB heights. API/config-only candidates take [`OversizeAction::DeferApi`]
/// (caller then idles when DB is empty).
pub(crate) fn oversize_action(
    db_records: &[TelemetryRecord],
    covered_through: Option<Height>,
    api_records_count: usize,
) -> OversizeAction {
    if api_records_count > 0 {
        return OversizeAction::DeferApi;
    }

    let Some(through) = covered_through else {
        // Empty / missing window must not panic the bare spawned sender task.
        // Returning DeferApi here would infinite-loop (api_records_count is already 0).
        return OversizeAction::Abandon;
    };

    let Some((min, max)) = height_bounds(db_records) else {
        return OversizeAction::Abandon;
    };
    let span = max.saturating_sub(min).saturating_add(1);
    if span <= 1 {
        OversizeAction::DropHeight { through }
    } else {
        OversizeAction::Halve {
            new_through: halve_window(Height::new(min), through),
        }
    }
}

/// Inclusive `(min, max)` heights of a non-empty DB batch.
fn height_bounds(db_records: &[TelemetryRecord]) -> Option<(u64, u64)> {
    match db_records.iter().map(|r| r.height).minmax() {
        MinMaxResult::NoElements => None,
        MinMaxResult::OneElement(h) => Some((h, h)),
        MinMaxResult::MinMax(min, max) => Some((min, max)),
    }
}

pub(crate) fn shrink_to_through(db_records: &mut Vec<TelemetryRecord>, through: Height) {
    let cap = through.as_u64();
    db_records.retain(|r| r.height <= cap);
}

fn halve_window(from: Height, through: Height) -> Height {
    let count = through
        .as_u64()
        .saturating_sub(from.as_u64())
        .saturating_add(1);
    let new_count = count.div_ceil(2).max(1);
    Height::new(from.as_u64().saturating_add(new_count.saturating_sub(1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use super::super::super::bundle::RecordCategory;

    fn commit(height: u64) -> TelemetryRecord {
        TelemetryRecord::new(RecordCategory::Commit, height, &json!({ "height": height }))
            .expect("encode")
    }

    #[test]
    fn halve_three_height_window_keeps_lower_two() {
        let from = Height::new(6);
        let through = Height::new(8);
        assert_eq!(halve_window(from, through), Height::new(7));
    }

    #[test]
    fn halve_single_height_stays_put() {
        assert_eq!(halve_window(Height::new(6), Height::new(6)), Height::new(6));
    }

    #[test]
    fn halve_two_height_window_keeps_lower() {
        assert_eq!(halve_window(Height::new(6), Height::new(7)), Height::new(6));
    }

    #[test]
    fn shrink_drops_upper_heights_only() {
        let mut db_records = vec![commit(6), commit(7), commit(8)];
        shrink_to_through(&mut db_records, Height::new(7));
        assert_eq!(db_records.len(), 2);
        assert!(db_records.iter().all(|r| r.height <= 7));
    }

    #[test]
    fn height_bounds_covers_empty_and_span() {
        assert_eq!(height_bounds(&[]), None);
        assert_eq!(
            height_bounds(&[commit(6), commit(8), commit(7)]),
            Some((6, 8))
        );
    }

    #[test]
    fn oversize_prefers_defer_api_before_halving() {
        let db_records = vec![commit(6), commit(7)];
        assert_eq!(
            oversize_action(&db_records, Some(Height::new(7)), 2),
            OversizeAction::DeferApi
        );
    }

    #[test]
    fn oversize_halves_when_api_already_deferred() {
        let db_records = vec![commit(6), commit(7), commit(8)];
        assert_eq!(
            oversize_action(&db_records, Some(Height::new(8)), 0),
            OversizeAction::Halve {
                new_through: Height::new(7)
            }
        );
    }

    #[test]
    fn oversize_drops_single_height_db() {
        let db_records = vec![commit(6)];
        assert_eq!(
            oversize_action(&db_records, Some(Height::new(6)), 0),
            OversizeAction::DropHeight {
                through: Height::new(6)
            }
        );
    }

    #[test]
    fn oversize_empty_api_and_db_abandons() {
        assert_eq!(oversize_action(&[], None, 0), OversizeAction::Abandon);
    }

    #[test]
    fn oversize_missing_covered_through_abandons_instead_of_panicking() {
        let db_records = vec![commit(6)];
        assert_eq!(
            oversize_action(&db_records, None, 0),
            OversizeAction::Abandon
        );
    }
}

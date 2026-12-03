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

//! ValSet pause / resume gate for the telemetry sender (ADR-0008).
//!
//! Keeps membership probing and ingest-403 pause out of the delivery path so
//! [`super::TelemetrySender::try_tick`] stays: pending → gate → plan → execute.

use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use super::super::collector::TelemetryCollect;
use super::{is_due, SendError, TelemetrySender};

/// Why outbound telemetry is paused.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ValSetPauseKind {
    /// Local membership false; discard DB backlog on rejoin.
    LeftValSet,
    /// Ingest 403; keep cursor (local membership may still be true).
    IngestRejected,
}

/// Pause flags and membership-probe cadence.
#[derive(Debug, Default)]
pub(crate) struct ValSetGate {
    paused: Option<ValSetPauseKind>,
    /// When the ValSet membership probe last ran (Ok or Err).
    last_check: Option<Instant>,
}

impl ValSetGate {
    pub(crate) fn is_paused(&self) -> bool {
        self.paused.is_some()
    }

    pub(crate) fn enter_ingest_rejected(&mut self) {
        self.paused = Some(ValSetPauseKind::IngestRejected);
    }

    fn check_due(&self, interval: Duration) -> bool {
        // Always re-check while paused; otherwise share the poll-interval helper
        // used for API records.
        self.paused.is_some() || is_due(self.last_check, Instant::now(), interval)
    }
}

impl<C: TelemetryCollect> TelemetrySender<C> {
    /// Slow membership re-check interval (ADR-0008).
    ///
    /// Uses `api_poll_interval` so membership is not re-evaluated on every
    /// `db_poll_interval` tick. When API records are disabled
    /// (`api_poll_interval == 0`), fall back to `backoff_max` (validated `> 0`).
    fn valset_recheck_interval(&self) -> Duration {
        if self.config.api_poll_interval.is_zero() {
            self.config.backoff_max
        } else {
            self.config.api_poll_interval
        }
    }

    /// `true` when this tick should stay paused (no POST).
    pub(super) async fn valset_pause_this_tick(&mut self) -> Result<bool, SendError> {
        if !self.valset.check_due(self.valset_recheck_interval()) {
            return Ok(self.valset.is_paused());
        }

        // Stamp Ok and Err so a failing probe cannot re-run every db tick.
        let membership = self
            .collector
            .in_current_valset(self.identity.consensus_address)
            .await;
        self.valset.last_check = Some(Instant::now());

        let in_set = match membership {
            Ok(in_set) => in_set,
            Err(e) => {
                debug!(
                    error = %e,
                    "telemetry: ValSet membership unreadable; assuming unchanged"
                );
                return Ok(self.valset.is_paused());
            }
        };

        if in_set {
            match self.valset.paused {
                Some(ValSetPauseKind::LeftValSet) => {
                    self.resume_after_left_valset().await?;
                }
                Some(ValSetPauseKind::IngestRejected) => {
                    self.clear_ingest_rejection_pause();
                }
                None => {}
            }
            return Ok(false);
        }

        if self.valset.paused != Some(ValSetPauseKind::LeftValSet) {
            warn!(
                validator = %self.identity.consensus_address,
                "telemetry: consensus address left the ValSet; pausing until it rejoins"
            );
        }
        self.valset.paused = Some(ValSetPauseKind::LeftValSet);
        self.pending = None;
        Ok(true)
    }

    fn clear_ingest_rejection_pause(&mut self) {
        self.pending = None;
        self.valset.paused = None;
        info!(
            validator = %self.identity.consensus_address,
            "telemetry: clearing ingest-rejection pause; retrying from existing cursor"
        );
    }

    /// Discard DB backlog from the out-of-ValSet window; resume at `window.head`.
    async fn resume_after_left_valset(&mut self) -> Result<(), SendError> {
        self.pending = None;
        self.valset.paused = None;

        let Some(window) = self.collector.height_window().await? else {
            info!(
                validator = %self.identity.consensus_address,
                "telemetry: consensus address rejoined the ValSet; resuming (no decided heights yet)"
            );
            return Ok(());
        };

        let skipped = match self
            .store
            .get_telemetry_cursor()
            .await
            .map_err(SendError::Cursor)?
        {
            Some(cursor) if window.head.as_u64() > cursor.as_u64() => {
                window.head.as_u64().saturating_sub(cursor.as_u64())
            }
            _ => 0,
        };
        info!(
            validator = %self.identity.consensus_address,
            height = %window.head,
            skipped_heights = skipped,
            "telemetry: consensus address rejoined the ValSet; discarding paused backlog and resuming from current height"
        );
        if skipped > 0 {
            self.metrics
                .telemetry()
                .inc_gap_skipped_heights_count(skipped);
        }
        self.persist_cursor(window.head).await?;
        Ok(())
    }
}

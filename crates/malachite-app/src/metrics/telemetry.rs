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

//! Call-home telemetry Prometheus metrics (ADR-0008).

use std::sync::atomic::AtomicU64;
use std::time::Duration;

use malachitebft_app_channel::app::metrics::prometheus::encoding::EncodeLabelSet;
use malachitebft_app_channel::app::metrics::prometheus::metrics::counter::Counter;
use malachitebft_app_channel::app::metrics::prometheus::metrics::family::Family;
use malachitebft_app_channel::app::metrics::prometheus::metrics::gauge::Gauge;
use malachitebft_app_channel::app::metrics::prometheus::metrics::histogram::{
    exponential_buckets_range, Histogram,
};
use malachitebft_app_channel::app::metrics::prometheus::registry::Registry;

/// Stage label for failed telemetry bundle metrics.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum TelemetryFailureStage {
    Collect,
    Sign,
    Encode,
    Transport,
    Status,
    Cursor,
    Api,
}

impl TelemetryFailureStage {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Collect => "collect",
            Self::Sign => "sign",
            Self::Encode => "encode",
            Self::Transport => "transport",
            Self::Status => "status",
            Self::Cursor => "cursor",
            Self::Api => "api",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TelemetryFailureLabel {
    stage: &'static str,
}

impl TelemetryFailureLabel {
    fn new(stage: TelemetryFailureStage) -> Self {
        Self {
            stage: stage.as_str(),
        }
    }
}

/// Prometheus instruments for call-home telemetry (ADR-0008).
#[derive(Debug)]
pub struct TelemetryMetrics {
    bundles_sent_count: Counter,
    bundles_failed_count: Family<TelemetryFailureLabel, Counter>,
    records_sent_count: Counter,
    cursor_height: Gauge<u64, AtomicU64>,
    /// Number of heights the telemetry sender skipped without shipping (pruned
    /// before send, unreadable commits, oversize drop, or ValSet-rejoin
    /// backlog discard — see ADR-0008 "Pruning vs. cursor").
    gap_skipped_heights_count: Counter,
    /// Heights dropped because a single-height sealed body exceeded
    /// `max_bundle_bytes` (ADR-0008).
    oversize_height_skipped_count: Counter,
    /// API records omitted this tick because they exceeded `max_bundle_bytes`
    /// (ADR-0008). Includes a config snapshot only when it was deferred *with*
    /// API records (retried later). A config snapshot that never fits on its
    /// own is counted by `telemetry_oversize_config_abandoned_count`.
    oversize_api_records_deferred_count: Counter,
    /// Once-per-process config snapshot abandoned because it alone exceeded
    /// `max_bundle_bytes` (permanent loss for this process).
    oversize_config_abandoned_count: Counter,
    send_time: Histogram,
}

impl TelemetryMetrics {
    pub fn new() -> Self {
        Self {
            bundles_sent_count: Counter::default(),
            bundles_failed_count: Family::default(),
            records_sent_count: Counter::default(),
            cursor_height: Gauge::default(),
            gap_skipped_heights_count: Counter::default(),
            oversize_height_skipped_count: Counter::default(),
            oversize_api_records_deferred_count: Counter::default(),
            oversize_config_abandoned_count: Counter::default(),
            send_time: Histogram::new(exponential_buckets_range(0.001, 60.0, 12)),
        }
    }

    pub fn register(&self, registry: &mut Registry) {
        registry.register(
            "telemetry_bundles_sent_count",
            "Number of telemetry bundles acknowledged by the ingest service",
            self.bundles_sent_count.clone(),
        );

        registry.register(
            "telemetry_bundles_failed_count",
            "Number of failed telemetry bundles, labelled by the stage that failed",
            self.bundles_failed_count.clone(),
        );

        registry.register(
            "telemetry_records_sent_count",
            "Number of telemetry records acknowledged by the ingest service",
            self.records_sent_count.clone(),
        );

        registry.register(
            "telemetry_cursor_height",
            "Last height acknowledged by the telemetry ingest service",
            self.cursor_height.clone(),
        );

        registry.register(
            "telemetry_gap_skipped_heights_count",
            "Number of heights the telemetry sender skipped without shipping (pruned before send, unreadable, oversize drop, or ValSet-rejoin backlog discard)",
            self.gap_skipped_heights_count.clone(),
        );

        registry.register(
            "telemetry_oversize_height_skipped_count",
            "Number of heights dropped because a single-height sealed body exceeded max_bundle_bytes",
            self.oversize_height_skipped_count.clone(),
        );

        registry.register(
            "telemetry_oversize_api_records_deferred_count",
            "Number of API record categories omitted because they exceeded max_bundle_bytes (config snapshot counted here only when deferred with API records)",
            self.oversize_api_records_deferred_count.clone(),
        );

        registry.register(
            "telemetry_oversize_config_abandoned_count",
            "Number of times the once-per-process config snapshot was abandoned because it alone exceeded max_bundle_bytes",
            self.oversize_config_abandoned_count.clone(),
        );

        registry.register(
            "telemetry_send_time",
            "Time taken by a single telemetry bundle POST, in seconds",
            self.send_time.clone(),
        );
    }

    pub fn observe_bundle_sent(&self, records: u64, elapsed: Duration) {
        self.bundles_sent_count.inc();
        self.records_sent_count.inc_by(records);
        self.send_time.observe(elapsed.as_secs_f64());
    }

    pub fn inc_bundles_failed_count(&self, stage: TelemetryFailureStage) {
        self.bundles_failed_count
            .get_or_create(&TelemetryFailureLabel::new(stage))
            .inc();
    }

    #[cfg(test)]
    pub fn get_bundles_failed_count(&self, stage: TelemetryFailureStage) -> u64 {
        self.bundles_failed_count
            .get_or_create(&TelemetryFailureLabel::new(stage))
            .get()
    }

    #[cfg(test)]
    pub fn get_bundles_sent_count(&self) -> u64 {
        self.bundles_sent_count.get()
    }

    pub fn set_cursor_height(&self, height: u64) {
        self.cursor_height.set(height);
    }

    pub fn inc_gap_skipped_heights_count(&self, heights: u64) {
        self.gap_skipped_heights_count.inc_by(heights);
    }

    pub fn inc_oversize_height_skipped_count(&self) {
        self.oversize_height_skipped_count.inc();
    }

    pub fn inc_oversize_api_records_deferred_count(&self, categories: u64) {
        if categories == 0 {
            return;
        }
        self.oversize_api_records_deferred_count.inc_by(categories);
    }

    pub fn inc_oversize_config_abandoned_count(&self) {
        self.oversize_config_abandoned_count.inc();
    }

    #[cfg(test)]
    pub fn get_gap_skipped_heights_count(&self) -> u64 {
        self.gap_skipped_heights_count.get()
    }

    #[cfg(test)]
    pub fn get_oversize_height_skipped_count(&self) -> u64 {
        self.oversize_height_skipped_count.get()
    }

    #[cfg(test)]
    pub fn get_oversize_api_records_deferred_count(&self) -> u64 {
        self.oversize_api_records_deferred_count.get()
    }

    #[cfg(test)]
    pub fn get_oversize_config_abandoned_count(&self) -> u64 {
        self.oversize_config_abandoned_count.get()
    }
}

impl Default for TelemetryMetrics {
    fn default() -> Self {
        Self::new()
    }
}

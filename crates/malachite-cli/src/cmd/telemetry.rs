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

//! Call-home telemetry CLI knobs (ADR-0008).
//!
//! Flattened into [`super::start::StartCmd`]. Serde field names keep the
//! historical flat `telemetry_*` keys so quake TOML merges stay compatible.
//! Millisecond defaults are sourced from [`TelemetryConfig`] so clap, this
//! struct's [`Default`], and the runtime config cannot drift.

use std::time::Duration;

use arc_consensus_types::TelemetryConfig;
use clap::Args;
use serde::{Deserialize, Serialize};

#[derive(Args, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryCli {
    /// Enable the call-home telemetry sender.
    ///
    /// Disabled by default. When enabled, the node periodically signs and
    /// POSTs diagnostic bundles to the built-in per-network ingest URL, or to
    /// `--telemetry.endpoint` when set (staging / private nets / local tests).
    #[clap(
        long = "telemetry",
        default_value_t = false,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry")]
    pub enabled: bool,

    /// Optional HTTPS ingest URL override (ADR-0008).
    ///
    /// When omitted, the node uses the built-in URL for mainnet / testnet /
    /// devnet. Required for localdev and other chains without a built-in host.
    #[clap(
        long = "telemetry.endpoint",
        id = "telemetry_endpoint",
        value_name = "URL",
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_endpoint")]
    pub endpoint: Option<String>,

    /// How often to poll the consensus DB for new height-keyed (per-height) records.
    ///
    /// May be lower than `--telemetry.api-poll-interval-ms`: DB reads are cheaper
    /// than the HTTP/API footprint of API records.
    #[clap(
        long = "telemetry.db-poll-interval-ms",
        value_name = "MILLIS",
        default_value_t = TelemetryConfig::DEFAULT_DB_POLL_INTERVAL_MS,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_db_poll_interval_ms")]
    pub db_poll_interval_ms: u64,

    /// How often to capture all API-sourced records
    /// (`/consensus-state`, `/network-state`, `/status`, `/metrics`).
    /// 0 disables API records (the once-per-process config snapshot is still sent).
    #[clap(
        long = "telemetry.api-poll-interval-ms",
        value_name = "MILLIS",
        default_value_t = TelemetryConfig::DEFAULT_API_POLL_INTERVAL_MS,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_api_poll_interval_ms")]
    pub api_poll_interval_ms: u64,

    /// Maximum number of heights carried by a single telemetry bundle.
    #[clap(
        long = "telemetry.max-heights-per-bundle",
        value_name = "COUNT",
        default_value_t = TelemetryConfig::DEFAULT_MAX_HEIGHTS_PER_BUNDLE,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_max_heights_per_bundle")]
    pub max_heights_per_bundle: u64,

    /// Maximum compressed telemetry POST body size in bytes (ADR-0008).
    #[clap(
        long = "telemetry.max-bundle-bytes",
        value_name = "BYTES",
        default_value_t = TelemetryConfig::DEFAULT_MAX_BUNDLE_BYTES,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_max_bundle_bytes")]
    pub max_bundle_bytes: u64,

    /// HTTP request timeout for a single telemetry bundle POST.
    #[clap(
        long = "telemetry.request-timeout-ms",
        value_name = "MILLIS",
        default_value_t = TelemetryConfig::DEFAULT_REQUEST_TIMEOUT_MS,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_request_timeout_ms")]
    pub request_timeout_ms: u64,

    /// Initial delay of the exponential backoff applied after a failed send.
    #[clap(
        long = "telemetry.backoff-initial-ms",
        value_name = "MILLIS",
        default_value_t = TelemetryConfig::DEFAULT_BACKOFF_INITIAL_MS,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_backoff_initial_ms")]
    pub backoff_initial_ms: u64,

    /// Upper bound of the exponential backoff applied after a failed send.
    #[clap(
        long = "telemetry.backoff-max-ms",
        value_name = "MILLIS",
        default_value_t = TelemetryConfig::DEFAULT_BACKOFF_MAX_MS,
        help_heading = "Telemetry"
    )]
    #[serde(rename = "telemetry_backoff_max_ms")]
    pub backoff_max_ms: u64,
}

impl Default for TelemetryCli {
    fn default() -> Self {
        let config = TelemetryConfig::default();
        Self {
            enabled: config.enabled,
            endpoint: config.endpoint,
            db_poll_interval_ms: duration_millis(config.db_poll_interval),
            api_poll_interval_ms: duration_millis(config.api_poll_interval),
            max_heights_per_bundle: config.max_heights_per_bundle,
            max_bundle_bytes: config.max_bundle_bytes,
            request_timeout_ms: duration_millis(config.request_timeout),
            backoff_initial_ms: duration_millis(config.backoff_initial),
            backoff_max_ms: duration_millis(config.backoff_max),
        }
    }
}

impl TelemetryCli {
    /// Map CLI millis knobs into the runtime [`TelemetryConfig`].
    pub fn to_config(&self) -> TelemetryConfig {
        TelemetryConfig {
            enabled: self.enabled,
            endpoint: self.endpoint.clone(),
            db_poll_interval: Duration::from_millis(self.db_poll_interval_ms),
            api_poll_interval: Duration::from_millis(self.api_poll_interval_ms),
            max_heights_per_bundle: self.max_heights_per_bundle,
            max_bundle_bytes: self.max_bundle_bytes,
            request_timeout: Duration::from_millis(self.request_timeout_ms),
            backoff_initial: Duration::from_millis(self.backoff_initial_ms),
            backoff_max: Duration::from_millis(self.backoff_max_ms),
        }
    }

    pub(crate) fn push_cli_flags(&self, defaults: &Self, flags: &mut Vec<String>) {
        if self.enabled {
            flags.push("--telemetry".to_string());
        }
        if let Some(ref endpoint) = self.endpoint {
            flags.push(format!("--telemetry.endpoint={endpoint}"));
        }
        push_flag_if_ne(
            flags,
            "--telemetry.db-poll-interval-ms",
            self.db_poll_interval_ms,
            defaults.db_poll_interval_ms,
        );
        push_flag_if_ne(
            flags,
            "--telemetry.api-poll-interval-ms",
            self.api_poll_interval_ms,
            defaults.api_poll_interval_ms,
        );
        push_flag_if_ne(
            flags,
            "--telemetry.max-heights-per-bundle",
            self.max_heights_per_bundle,
            defaults.max_heights_per_bundle,
        );
        push_flag_if_ne(
            flags,
            "--telemetry.max-bundle-bytes",
            self.max_bundle_bytes,
            defaults.max_bundle_bytes,
        );
        push_flag_if_ne(
            flags,
            "--telemetry.request-timeout-ms",
            self.request_timeout_ms,
            defaults.request_timeout_ms,
        );
        push_flag_if_ne(
            flags,
            "--telemetry.backoff-initial-ms",
            self.backoff_initial_ms,
            defaults.backoff_initial_ms,
        );
        push_flag_if_ne(
            flags,
            "--telemetry.backoff-max-ms",
            self.backoff_max_ms,
            defaults.backoff_max_ms,
        );
    }
}

fn push_flag_if_ne(flags: &mut Vec<String>, flag: &str, value: u64, default: u64) {
    if value != default {
        flags.push(format!("{flag}={value}"));
    }
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    use crate::cmd::start::StartCmd;

    #[test]
    fn telemetry_defaults_match_runtime_config() {
        let cli = TelemetryCli::default();
        let config = TelemetryConfig::default();
        assert_eq!(cli.to_config(), config);
        assert!(!cli.enabled);
        assert!(cli.endpoint.is_none());
        assert_eq!(
            cli.db_poll_interval_ms,
            TelemetryConfig::DEFAULT_DB_POLL_INTERVAL_MS
        );
        assert_eq!(
            cli.api_poll_interval_ms,
            TelemetryConfig::DEFAULT_API_POLL_INTERVAL_MS
        );
    }

    #[test]
    fn telemetry_alone_parses_without_endpoint() {
        let args = vec![
            "arc-node-consensus",
            "--moniker",
            "test",
            "--p2p.addr",
            "/ip4/127.0.0.1/tcp/27000",
            "--telemetry",
        ];
        let cmd = StartCmd::try_parse_from(args).unwrap();
        assert!(cmd.telemetry.enabled);
        assert!(cmd.telemetry.endpoint.is_none());
    }

    #[test]
    fn telemetry_flags_parse() {
        let args = vec![
            "arc-node-consensus",
            "--moniker",
            "test",
            "--p2p.addr",
            "/ip4/127.0.0.1/tcp/27000",
            "--telemetry",
            "--telemetry.endpoint",
            "https://ingest.example.com/v1",
            "--telemetry.db-poll-interval-ms",
            "2500",
            "--telemetry.api-poll-interval-ms",
            "15000",
            "--telemetry.max-heights-per-bundle",
            "8",
        ];
        let cmd = StartCmd::try_parse_from(args).unwrap();
        assert!(cmd.telemetry.enabled);
        assert_eq!(
            cmd.telemetry.endpoint.as_deref(),
            Some("https://ingest.example.com/v1")
        );
        assert_eq!(cmd.telemetry.db_poll_interval_ms, 2500);
        assert_eq!(cmd.telemetry.api_poll_interval_ms, 15000);
        assert_eq!(cmd.telemetry.max_heights_per_bundle, 8);
    }
}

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

use eyre::{bail, eyre};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;
use url::{Host, Url};

use arc_shared::chain_ids::{DEVNET_CHAIN_ID, MAINNET_CHAIN_ID, TESTNET_CHAIN_ID};

/// Call-home telemetry configuration (ADR-0008).
///
/// Default: disabled. Nothing is collected, signed, or sent unless an operator
/// explicitly opts in by setting `enabled`. When enabled, the node selects the
/// ingest URL for its network from a built-in map, or from [`Self::endpoint`]
/// when set (staging / private nets / local testing).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TelemetryConfig {
    /// Enable the telemetry sender.
    pub enabled: bool,

    /// Optional override for the ingest HTTPS URL.
    ///
    /// When unset, [`Self::resolve_endpoint`] uses the built-in per-network
    /// hostname (ADR-0008). Set this for staging, private nets, or loopback
    /// tests.
    pub endpoint: Option<String>,

    /// How often the sender polls the consensus DB for new height-keyed
    /// (per-height) records.
    ///
    /// May be set lower than [`Self::api_poll_interval`]: DB reads are cheaper
    /// than the HTTP/API footprint of API records.
    #[serde(with = "humantime_serde")]
    pub db_poll_interval: Duration,

    /// How often all API-sourced records are captured
    /// (`/consensus-state`, `/network-state`, `/status`, `/metrics`).
    /// Zero disables API records (the once-per-process config snapshot is
    /// still allowed).
    #[serde(with = "humantime_serde")]
    pub api_poll_interval: Duration,

    /// Maximum number of heights read and sent in a single bundle.
    pub max_heights_per_bundle: u64,

    /// Maximum compressed POST body size in bytes (ADR-0008).
    pub max_bundle_bytes: u64,

    /// HTTP request timeout for a single bundle POST.
    #[serde(with = "humantime_serde")]
    pub request_timeout: Duration,

    /// Initial delay of the exponential backoff applied after a failed send.
    #[serde(with = "humantime_serde")]
    pub backoff_initial: Duration,

    /// Upper bound of the exponential backoff applied after a failed send.
    #[serde(with = "humantime_serde")]
    pub backoff_max: Duration,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: None,
            db_poll_interval: Duration::from_millis(Self::DEFAULT_DB_POLL_INTERVAL_MS),
            api_poll_interval: Duration::from_millis(Self::DEFAULT_API_POLL_INTERVAL_MS),
            max_heights_per_bundle: Self::DEFAULT_MAX_HEIGHTS_PER_BUNDLE,
            max_bundle_bytes: Self::DEFAULT_MAX_BUNDLE_BYTES,
            request_timeout: Duration::from_millis(Self::DEFAULT_REQUEST_TIMEOUT_MS),
            backoff_initial: Duration::from_millis(Self::DEFAULT_BACKOFF_INITIAL_MS),
            backoff_max: Duration::from_millis(Self::DEFAULT_BACKOFF_MAX_MS),
        }
    }
}

/// True when `endpoint` is plain HTTP to a loopback authority (`127.0.0.1`,
/// `[::1]`, or `localhost`). Parses with `url::Url` so userinfo tricks such as
/// `http://127.0.0.1:8080@evil.com/v1` cannot bypass HTTPS validation.
fn is_http_loopback_endpoint(endpoint: &str) -> bool {
    let url = match Url::parse(endpoint) {
        Ok(url) => url,
        Err(_) => return false,
    };

    if url.scheme() != "http" {
        return false;
    }

    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }

    matches!(
        url.host(),
        Some(Host::Ipv4(Ipv4Addr::LOCALHOST))
            | Some(Host::Ipv6(Ipv6Addr::LOCALHOST))
            | Some(Host::Domain("localhost"))
    )
}

/// Strip userinfo, query, and fragment for logs and validation errors.
///
/// Returns `"<invalid-endpoint>"` when the input does not parse as a URL, or
/// when username/password cannot be cleared (cannot-be-a-base URLs), so raw
/// credentials are never echoed.
pub fn redact_endpoint_for_log(endpoint: &str) -> String {
    let Ok(mut url) = Url::parse(endpoint) else {
        return "<invalid-endpoint>".to_string();
    };
    if url.set_username("").is_err() || url.set_password(None).is_err() {
        return "<invalid-endpoint>".to_string();
    }
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

impl TelemetryConfig {
    /// Default DB poll interval in milliseconds (also used by CLI clap defaults).
    pub const DEFAULT_DB_POLL_INTERVAL_MS: u64 = 5_000;
    /// Default API record poll interval in milliseconds.
    pub const DEFAULT_API_POLL_INTERVAL_MS: u64 = 10_000;
    /// Default maximum heights per telemetry bundle.
    pub const DEFAULT_MAX_HEIGHTS_PER_BUNDLE: u64 = 64;
    /// Default maximum compressed POST body size in bytes (1 MiB).
    pub const DEFAULT_MAX_BUNDLE_BYTES: u64 = 1 << 20;
    /// Default HTTP request timeout in milliseconds.
    pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 10_000;
    /// Default initial backoff delay in milliseconds.
    pub const DEFAULT_BACKOFF_INITIAL_MS: u64 = 1_000;
    /// Default maximum backoff delay in milliseconds.
    pub const DEFAULT_BACKOFF_MAX_MS: u64 = 300_000;

    /// Built-in ingest URL for a public network (ADR-0008), if any.
    pub fn default_endpoint_for_chain(chain_id: u64) -> Option<&'static str> {
        match chain_id {
            MAINNET_CHAIN_ID => Some("https://telemetry.mainnet.arc.io/v1/telemetry"),
            TESTNET_CHAIN_ID => Some("https://telemetry.testnet.arc.io/v1/telemetry"),
            DEVNET_CHAIN_ID => Some("https://telemetry.devnet.arc.io/v1/telemetry"),
            // Localdev and unknown chains have no Circle ingest; require override.
            _ => None,
        }
    }

    /// Effective ingest URL: config override if set, else the built-in map.
    pub fn resolve_endpoint(&self, chain_id: u64) -> eyre::Result<String> {
        if let Some(endpoint) = self.endpoint.as_ref() {
            return Ok(endpoint.clone());
        }
        Self::default_endpoint_for_chain(chain_id)
            .map(str::to_owned)
            .ok_or_else(|| {
                eyre!(
                    "telemetry.endpoint must be set when telemetry is enabled on chain_id {chain_id} \
                     (no built-in ingest URL for this network)"
                )
            })
    }

    fn validate_endpoint_url(endpoint: &str) -> eyre::Result<()> {
        if endpoint.starts_with("https://") {
            return Ok(());
        }
        // ADR-0008 requires the bundle to travel over TLS. Tests point the
        // sender at a local wiremock server, which is plain HTTP, so the
        // check is relaxed for loopback HTTP. Match only at an authority
        // boundary so `http://localhost.evil.com` cannot bypass HTTPS.
        if is_http_loopback_endpoint(endpoint) {
            return Ok(());
        }
        bail!(
            "telemetry.endpoint must be an https:// URL, got {}",
            redact_endpoint_for_log(endpoint)
        );
    }

    pub(crate) fn validate(&self) -> eyre::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        // Endpoint may be omitted: resolved later from chain_id (ADR-0008).
        if let Some(endpoint) = self.endpoint.as_deref() {
            Self::validate_endpoint_url(endpoint)?;
        }
        if self.request_timeout.is_zero() {
            bail!("telemetry.request_timeout must be greater than 0");
        }
        if self.db_poll_interval.is_zero() {
            bail!("telemetry.db_poll_interval must be greater than 0");
        }
        if self.max_heights_per_bundle == 0 {
            bail!("telemetry.max_heights_per_bundle must be greater than 0");
        }
        if self.max_bundle_bytes == 0 {
            bail!("telemetry.max_bundle_bytes must be greater than 0");
        }
        if self.backoff_initial.is_zero() {
            bail!("telemetry.backoff_initial must be greater than 0");
        }
        if self.backoff_max.is_zero() {
            bail!("telemetry.backoff_max must be greater than 0");
        }
        if self.backoff_max < self.backoff_initial {
            bail!("telemetry.backoff_max must be >= telemetry.backoff_initial");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{redact_endpoint_for_log, TelemetryConfig};
    use crate::config::Config;
    use arc_shared::chain_ids::{DEVNET_CHAIN_ID, MAINNET_CHAIN_ID, TESTNET_CHAIN_ID};
    use std::time::Duration;

    #[test]
    fn telemetry_is_disabled_by_default() {
        let config = Config::default();
        assert!(!config.telemetry.enabled);
        assert!(config.telemetry.endpoint.is_none());
        assert_eq!(config.telemetry.db_poll_interval, Duration::from_secs(5));
        assert_eq!(config.telemetry.api_poll_interval, Duration::from_secs(10));
    }

    #[test]
    fn disabled_telemetry_skips_validation() {
        let mut config = Config::default();
        // Nonsense values are tolerated while disabled: nothing reads them.
        config.telemetry.endpoint = Some("not-a-url".to_string());
        config.telemetry.db_poll_interval = Duration::ZERO;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn enabled_telemetry_allows_omitted_endpoint() {
        let mut config = Config::default();
        config.telemetry.enabled = true;
        assert!(
            config.validate().is_ok(),
            "endpoint is resolved from chain_id at start"
        );
    }

    #[test]
    fn resolve_endpoint_uses_built_in_map() {
        let config = TelemetryConfig {
            enabled: true,
            ..TelemetryConfig::default()
        };
        assert_eq!(
            config.resolve_endpoint(MAINNET_CHAIN_ID).unwrap(),
            "https://telemetry.mainnet.arc.io/v1/telemetry"
        );
        assert_eq!(
            config.resolve_endpoint(TESTNET_CHAIN_ID).unwrap(),
            "https://telemetry.testnet.arc.io/v1/telemetry"
        );
        assert_eq!(
            config.resolve_endpoint(DEVNET_CHAIN_ID).unwrap(),
            "https://telemetry.devnet.arc.io/v1/telemetry"
        );
        let err = config.resolve_endpoint(1337).unwrap_err().to_string();
        assert!(
            err.contains("telemetry.endpoint must be set"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn resolve_endpoint_prefers_override() {
        let config = TelemetryConfig {
            enabled: true,
            endpoint: Some("https://staging.example.com/v1".to_string()),
            ..TelemetryConfig::default()
        };
        assert_eq!(
            config.resolve_endpoint(MAINNET_CHAIN_ID).unwrap(),
            "https://staging.example.com/v1"
        );
    }

    #[test]
    fn enabled_telemetry_requires_https_endpoint() {
        let mut config = Config::default();
        config.telemetry.enabled = true;
        config.telemetry.endpoint = Some("http://ingest.example.com".to_string());

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("must be an https:// URL"), "unexpected: {err}");

        config.telemetry.endpoint = Some("https://ingest.example.com".to_string());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn endpoint_validation_errors_omit_credentials() {
        let mut config = Config::default();
        config.telemetry.enabled = true;
        config.telemetry.endpoint =
            Some("http://user:s3cret@ingest.example.com/v1?token=abc".to_string());

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("must be an https:// URL"), "unexpected: {err}");
        assert!(
            !err.contains("s3cret") && !err.contains("user:") && !err.contains("token=abc"),
            "validation error must not embed credentials: {err}"
        );
        assert!(
            err.contains("http://ingest.example.com/v1"),
            "redacted URL should still identify the host: {err}"
        );
    }

    #[test]
    fn built_in_endpoints_pass_https_validation() {
        for chain_id in [MAINNET_CHAIN_ID, TESTNET_CHAIN_ID, DEVNET_CHAIN_ID] {
            let endpoint = TelemetryConfig::default_endpoint_for_chain(chain_id)
                .expect("public networks have a built-in ingest URL");
            TelemetryConfig::validate_endpoint_url(endpoint).unwrap_or_else(|e| {
                panic!("built-in endpoint for chain_id {chain_id} must be valid HTTPS: {e}")
            });
        }
    }

    #[test]
    fn redact_endpoint_for_log_strips_userinfo_and_query() {
        assert_eq!(
            redact_endpoint_for_log("https://user:secret@ingest.example/v1?token=abc#frag"),
            "https://ingest.example/v1"
        );
        assert_eq!(
            redact_endpoint_for_log("https://ingest.example/v1/telemetry"),
            "https://ingest.example/v1/telemetry"
        );
        assert_eq!(redact_endpoint_for_log("not a url"), "<invalid-endpoint>");
    }

    #[test]
    fn enabled_telemetry_allows_loopback_http_for_tests() {
        let mut config = Config::default();
        config.telemetry.enabled = true;
        for endpoint in [
            "http://127.0.0.1:8080/v1",
            "http://[::1]:8080/v1",
            "http://localhost:8080/v1",
            "http://localhost",
            "http://localhost/v1",
        ] {
            config.telemetry.endpoint = Some(endpoint.to_string());
            assert!(config.validate().is_ok(), "should accept {endpoint}");
        }
    }

    #[test]
    fn enabled_telemetry_rejects_loopback_lookalike_http() {
        let mut config = Config::default();
        config.telemetry.enabled = true;
        for endpoint in [
            "http://localhost.evil.com/v1",
            "http://127.0.0.1.evil.com/v1",
            "http://localhostx:8080/v1",
        ] {
            config.telemetry.endpoint = Some(endpoint.to_string());
            let err = config.validate().unwrap_err().to_string();
            assert!(
                err.contains("must be an https:// URL"),
                "should reject {endpoint}, got: {err}"
            );
        }
    }

    #[test]
    fn enabled_telemetry_rejects_loopback_userinfo_bypass() {
        let mut config = Config::default();
        config.telemetry.enabled = true;
        for endpoint in [
            "http://127.0.0.1:8080@evil.com/v1",
            "http://localhost:8080@evil.com/v1",
            "http://127.0.0.1:@evil.com/v1",
        ] {
            config.telemetry.endpoint = Some(endpoint.to_string());
            let err = config.validate().unwrap_err().to_string();
            assert!(
                err.contains("must be an https:// URL"),
                "should reject {endpoint}, got: {err}"
            );
        }
    }

    #[test]
    fn enabled_telemetry_rejects_degenerate_intervals_and_backoff() {
        let base = || {
            let mut c = Config::default();
            c.telemetry.enabled = true;
            c.telemetry.endpoint = Some("https://ingest.example.com".to_string());
            c
        };

        let mut config = base();
        config.telemetry.request_timeout = Duration::ZERO;
        assert!(config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("request_timeout"),);

        let mut config = base();
        config.telemetry.db_poll_interval = Duration::ZERO;
        assert!(config.validate().is_err());

        let mut config = base();
        config.telemetry.max_heights_per_bundle = 0;
        assert!(config.validate().is_err());

        let mut config = base();
        config.telemetry.max_bundle_bytes = 0;
        assert!(config.validate().is_err());

        let mut config = base();
        config.telemetry.api_poll_interval = Duration::ZERO;
        assert!(
            config.validate().is_ok(),
            "api_poll_interval of zero disables API records and is allowed"
        );

        let mut config = base();
        config.telemetry.backoff_initial = Duration::ZERO;
        assert!(config.validate().is_err());

        let mut config = base();
        config.telemetry.backoff_max = Duration::ZERO;
        // Relational check alone would accept max==0 with initial==0, but
        // initial is already rejected; pin the direct never-zero guard.
        config.telemetry.backoff_initial = Duration::from_millis(1);
        assert!(config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("backoff_max must be greater than 0"),);

        let mut config = base();
        config.telemetry.backoff_initial = Duration::from_secs(10);
        config.telemetry.backoff_max = Duration::from_secs(5);
        assert!(config.validate().is_err());
    }
}

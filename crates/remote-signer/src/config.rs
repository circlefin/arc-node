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

//! Configuration types for consensus remote signing

use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};

use arc_consensus_types::config::{
    tls_transport_endpoint, ReplicaName, SignerProtocolVersion, DEFAULT_REMOTE_SIGNING_TIMEOUT,
};
use arc_consensus_types::signing::PublicKey;

/// Upgrade `http://` to `https://` when TLS is enabled so tonic does not
/// silently stay on plaintext.
pub(crate) fn transport_endpoint(endpoint: &str, enable_tls: bool) -> String {
    tls_transport_endpoint(endpoint, enable_tls)
}

/// Configuration for the consensus remote signing client
#[derive(Debug, Clone)]
pub struct RemoteSigningConfig {
    pub endpoint: String,
    pub timeout: Duration,
    pub retry_config: RetryConfig,
    pub enable_tls: bool,
    pub tls_cert_path: Option<String>,
    pub allow_insecure_http: bool,
    pub protocol_version: SignerProtocolVersion,
    pub replica_name: Option<ReplicaName>,
    /// Public key that the signer must report at startup, when set.
    pub expected_public_key: Option<PublicKey>,
}

impl Default for RemoteSigningConfig {
    fn default() -> Self {
        Self {
            endpoint: "http://127.0.0.1:10340".to_string(),
            timeout: DEFAULT_REMOTE_SIGNING_TIMEOUT,
            retry_config: RetryConfig::default(),
            enable_tls: false,
            tls_cert_path: None,
            allow_insecure_http: false,
            protocol_version: SignerProtocolVersion::default(),
            replica_name: None,
            expected_public_key: None,
        }
    }
}

impl RemoteSigningConfig {
    pub fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            ..Default::default()
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_retry_config(mut self, retry_config: RetryConfig) -> Self {
        self.retry_config = retry_config;
        self
    }

    pub fn with_tls(mut self, cert_path: Option<impl ToString>) -> Self {
        self.enable_tls = true;
        self.tls_cert_path = cert_path.map(|p| p.to_string());
        self
    }

    pub fn with_protocol_version(mut self, protocol_version: SignerProtocolVersion) -> Self {
        self.protocol_version = protocol_version;
        self
    }

    pub fn with_replica_name(mut self, replica_name: ReplicaName) -> Self {
        self.replica_name = Some(replica_name);
        self
    }

    pub fn with_expected_public_key(mut self, expected_public_key: PublicKey) -> Self {
        self.expected_public_key = Some(expected_public_key);
        self
    }

    /// Endpoint tonic actually dials.
    ///
    /// Tonic picks plaintext vs TLS from the URL scheme. An `http://` endpoint
    /// stays plaintext even when `ClientTlsConfig` is set, so upgrade the
    /// scheme whenever TLS is enabled.
    pub fn transport_endpoint(&self) -> String {
        transport_endpoint(&self.endpoint, self.enable_tls)
    }

    /// Returns `true` when the endpoint uses plaintext HTTP to a host that is
    /// not `localhost`, a loopback IP, or an unspecified IP. These are the
    /// endpoints that `allow_insecure_http` makes valid.
    pub fn is_plaintext_non_loopback(&self) -> bool {
        url::Url::parse(&self.transport_endpoint()).is_ok_and(|endpoint| {
            endpoint.scheme() == "http" && !is_loopback(&endpoint) && !is_unspecified(&endpoint)
        })
    }

    /// Validate the whole configuration and return the normalized URL to dial.
    pub(crate) fn validate_and_resolve_endpoint(&self) -> Result<url::Url, String> {
        if self.enable_tls && self.tls_cert_path.is_none() {
            return Err("TLS enabled but no certificate path provided".to_string());
        }
        if !self.enable_tls && self.tls_cert_path.is_some() {
            return Err("TLS certificate path provided but TLS is not enabled".to_string());
        }

        // The v2 signer refuses every Sign without one, so fail at startup instead.
        if self.protocol_version == SignerProtocolVersion::V2 && self.replica_name.is_none() {
            return Err("protocol version v2 requires a replica name".to_string());
        }

        self.retry_config.validate()?;

        self.resolve_endpoint()
    }

    /// Parse the URL that tonic dials and check its host and scheme.
    fn resolve_endpoint(&self) -> Result<url::Url, String> {
        let transport_endpoint = self.transport_endpoint();
        let endpoint = url::Url::parse(&transport_endpoint)
            .map_err(|e| format!("Invalid remote signer endpoint URL: {e}"))?;

        if endpoint.host().is_none() {
            return Err("Remote signer endpoint must include a host".to_string());
        }

        if is_unspecified(&endpoint) {
            return Err(format!(
                "Remote signer endpoint {} uses an unspecified address (0.0.0.0 or [::]), which \
                 is not a valid destination. Use the signer's address, for example 127.0.0.1",
                self.endpoint
            ));
        }

        match endpoint.scheme() {
            "https" if !self.enable_tls => {
                Err("HTTPS remote signer endpoint requires TLS to be enabled".to_string())
            }
            "https" => Ok(endpoint),
            "http" if is_loopback(&endpoint) || self.allow_insecure_http => Ok(endpoint),
            "http" => Err(format!(
                "Remote signer endpoint {} uses plaintext HTTP to a host that is not localhost \
                 or a loopback IP. Enable TLS, or explicitly allow insecure HTTP",
                self.endpoint
            )),
            scheme => Err(format!(
                "Remote signer endpoint must use http or https, got {scheme}"
            )),
        }
    }
}

/// Returns `true` when the host of `endpoint` is `0.0.0.0` or `[::]`.
fn is_unspecified(endpoint: &url::Url) -> bool {
    match endpoint.host() {
        Some(url::Host::Ipv4(address)) => address.is_unspecified(),
        Some(url::Host::Ipv6(address)) => address.is_unspecified(),
        Some(url::Host::Domain(_)) | None => false,
    }
}

/// Returns `true` when the host of `endpoint` is `localhost` or a loopback IP.
fn is_loopback(endpoint: &url::Url) -> bool {
    match endpoint.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// Retry configuration for gRPC calls
#[derive(Debug, Copy, Clone)]
pub struct RetryConfig {
    pub max_retries: usize,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub backoff_multiplier: f32,
}

impl RetryConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.initial_backoff >= self.max_backoff {
            return Err("initial_backoff must be less than max_backoff".to_string());
        }

        if !self.backoff_multiplier.is_finite() || self.backoff_multiplier < 1.0 {
            return Err("backoff_multiplier must be a finite number at least 1.0".to_string());
        }

        Ok(())
    }
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(5),
            backoff_multiplier: 2.0,
        }
    }
}

impl BackoffBuilder for RetryConfig {
    type Backoff = <ExponentialBuilder as BackoffBuilder>::Backoff;

    fn build(self) -> Self::Backoff {
        ExponentialBuilder::new()
            .with_max_times(self.max_retries)
            .with_min_delay(self.initial_backoff)
            .with_max_delay(self.max_backoff)
            .with_factor(self.backoff_multiplier)
            .build()
    }
}

impl RetryConfig {
    pub fn new(max_retries: usize, initial_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            max_retries,
            initial_backoff,
            max_backoff,
            backoff_multiplier: 2.0,
        }
    }

    pub fn with_backoff_multiplier(mut self, multiplier: f32) -> Self {
        self.backoff_multiplier = multiplier;
        self
    }
}

impl From<arc_consensus_types::RemoteSigningConfig> for RemoteSigningConfig {
    fn from(config: arc_consensus_types::RemoteSigningConfig) -> Self {
        Self {
            endpoint: config.endpoint,
            timeout: config.timeout,
            retry_config: config.retry.into(),
            enable_tls: config.enable_tls,
            tls_cert_path: config.tls_cert_path,
            allow_insecure_http: config.allow_insecure_http,
            protocol_version: config.protocol_version,
            replica_name: config.replica_name,
            expected_public_key: config.expected_public_key,
        }
    }
}

impl From<arc_consensus_types::RetryConfig> for RetryConfig {
    fn from(config: arc_consensus_types::RetryConfig) -> Self {
        Self {
            max_retries: config.max_retries,
            initial_backoff: config.initial_backoff,
            max_backoff: config.max_backoff,
            backoff_multiplier: config.backoff_multiplier,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_validation() {
        let config = RemoteSigningConfig::default();
        assert!(config.validate_and_resolve_endpoint().is_ok());
        assert_eq!(config.endpoint, "http://127.0.0.1:10340");
    }

    #[test]
    fn test_invalid_endpoint() {
        let config = RemoteSigningConfig {
            endpoint: "invalid_url".to_string(),
            ..Default::default()
        };
        assert!(config.validate_and_resolve_endpoint().is_err());
    }

    #[test]
    fn test_tls_without_cert_path() {
        let config = RemoteSigningConfig {
            enable_tls: true,
            tls_cert_path: None,
            ..Default::default()
        };
        assert!(config.validate_and_resolve_endpoint().is_err());
    }

    #[test]
    fn certificate_path_requires_tls() {
        let config = RemoteSigningConfig {
            tls_cert_path: Some("path/to/cert.pem".to_string()),
            ..Default::default()
        };

        assert!(config.validate_and_resolve_endpoint().is_err());
    }

    #[test]
    fn test_valid_tls_config() {
        for endpoint in [
            "http://signer.example:10340",
            "https://signer.example:10340",
        ] {
            let config = RemoteSigningConfig {
                endpoint: endpoint.to_string(),
                enable_tls: true,
                tls_cert_path: Some("path/to/cert.pem".to_string()),
                ..Default::default()
            };
            assert!(
                config.validate_and_resolve_endpoint().is_ok(),
                "{endpoint} should be valid"
            );
        }
    }

    #[test]
    fn v2_requires_a_replica_name() {
        let config =
            RemoteSigningConfig::default().with_protocol_version(SignerProtocolVersion::V2);
        assert!(config.validate_and_resolve_endpoint().is_err());

        let name: ReplicaName = "node-a".parse().expect("valid name");
        assert!(config
            .with_replica_name(name)
            .validate_and_resolve_endpoint()
            .is_ok());
    }

    #[test]
    fn v1_needs_no_replica_name() {
        let config =
            RemoteSigningConfig::default().with_protocol_version(SignerProtocolVersion::V1);
        assert!(config.validate_and_resolve_endpoint().is_ok());
    }

    #[test]
    fn transport_endpoint_upgrades_http_when_tls_enabled() {
        assert_eq!(
            transport_endpoint("http://signer:10340", true),
            "https://signer:10340"
        );
        assert_eq!(
            transport_endpoint("https://signer:10340", true),
            "https://signer:10340"
        );
        assert_eq!(
            transport_endpoint("http://signer:10340", false),
            "http://signer:10340"
        );
        assert_eq!(
            transport_endpoint("HTTP://signer:10340", true),
            "https://signer:10340"
        );
    }

    #[test]
    fn plaintext_loopback_endpoints_are_valid() {
        for endpoint in [
            "http://localhost:10340",
            "http://127.0.0.1:10340",
            "http://127.1.2.3:10340",
            "http://[::1]:10340",
        ] {
            let config = RemoteSigningConfig::new(endpoint.to_string());
            assert!(
                config.validate_and_resolve_endpoint().is_ok(),
                "{endpoint} should be valid"
            );
        }
    }

    #[test]
    fn noncanonical_numeric_loopback_endpoint_is_normalized() {
        let config = RemoteSigningConfig::new("http://0177.0.0.1:10340".to_string());

        assert_eq!(
            config
                .validate_and_resolve_endpoint()
                .expect("loopback endpoint should be valid")
                .as_str(),
            "http://127.0.0.1:10340/"
        );
    }

    #[test]
    fn plaintext_non_loopback_endpoints_are_invalid_by_default() {
        for endpoint in [
            "http://signer:10340",
            "http://10.0.0.1:10340",
            "http://192.168.1.1:10340",
            "http://example.com:10340",
        ] {
            let config = RemoteSigningConfig::new(endpoint.to_string());
            assert!(
                config.validate_and_resolve_endpoint().is_err(),
                "{endpoint} should be invalid"
            );
        }
    }

    #[test]
    fn plaintext_non_loopback_error_names_the_endpoint() {
        let error = RemoteSigningConfig::new("http://signer:10340".to_string())
            .validate_and_resolve_endpoint()
            .expect_err("plaintext non-loopback endpoint should be invalid");

        assert!(error.contains("http://signer:10340"), "{error}");
        assert!(error.contains("Enable TLS"), "{error}");
    }

    #[test]
    fn plaintext_non_loopback_detection() {
        for (endpoint, enable_tls, expected) in [
            ("http://signer:10340", false, true),
            ("http://10.0.0.1:10340", false, true),
            ("http://localhost:10340", false, false),
            ("http://127.0.0.1:10340", false, false),
            ("http://[::1]:10340", false, false),
            ("http://0.0.0.0:10340", false, false),
            ("http://[::]:10340", false, false),
            ("http://signer:10340", true, false),
            ("https://signer:10340", true, false),
            ("not a url", false, false),
        ] {
            let config = RemoteSigningConfig {
                endpoint: endpoint.to_string(),
                enable_tls,
                ..Default::default()
            };
            assert_eq!(
                config.is_plaintext_non_loopback(),
                expected,
                "{endpoint} (TLS: {enable_tls})"
            );
        }
    }

    #[test]
    fn plaintext_non_loopback_endpoint_can_be_explicitly_allowed() {
        let config = RemoteSigningConfig {
            endpoint: "http://signer:10340".to_string(),
            allow_insecure_http: true,
            ..Default::default()
        };

        assert!(config.validate_and_resolve_endpoint().is_ok());
    }

    #[test]
    fn unspecified_endpoints_are_invalid() {
        for endpoint in ["http://0.0.0.0:10340", "http://[::]:10340"] {
            let config = RemoteSigningConfig {
                endpoint: endpoint.to_string(),
                allow_insecure_http: true,
                ..Default::default()
            };
            let error = config
                .validate_and_resolve_endpoint()
                .expect_err("unspecified endpoint should be invalid");
            assert!(error.contains(endpoint), "{error}");
            assert!(error.contains("unspecified address"), "{error}");
        }
    }

    #[test]
    fn unsupported_endpoint_schemes_are_invalid() {
        let config = RemoteSigningConfig::new("ftp://localhost:10340".to_string());
        assert!(config.validate_and_resolve_endpoint().is_err());
    }

    #[test]
    fn https_endpoint_requires_tls_configuration() {
        let config = RemoteSigningConfig::new("https://signer.example:10340".to_string());
        assert!(config.validate_and_resolve_endpoint().is_err());
    }

    #[test]
    fn shared_config_conversion_preserves_insecure_http_override() {
        let shared = arc_consensus_types::RemoteSigningConfig {
            allow_insecure_http: true,
            ..Default::default()
        };

        assert!(RemoteSigningConfig::from(shared).allow_insecure_http);
    }

    #[test]
    fn test_config_builder_pattern() {
        let config = RemoteSigningConfig::default()
            .with_timeout(Duration::from_secs(10))
            .with_retry_config(RetryConfig::new(
                2,
                Duration::from_millis(50),
                Duration::from_secs(1),
            ));

        assert_eq!(config.endpoint, "http://127.0.0.1:10340");
        assert_eq!(config.timeout, Duration::from_secs(10));
        assert_eq!(config.retry_config.max_retries, 2);
    }

    #[test]
    fn test_retry_config_validation() {
        let retry_config = RetryConfig::new(5, Duration::from_millis(100), Duration::from_secs(10))
            .with_backoff_multiplier(1.5);

        assert_eq!(retry_config.max_retries, 5);
        assert_eq!(retry_config.initial_backoff, Duration::from_millis(100));
        assert_eq!(retry_config.max_backoff, Duration::from_secs(10));
        assert_eq!(retry_config.backoff_multiplier, 1.5);
    }

    #[test]
    fn remote_signing_config_rejects_initial_backoff_gte_max_backoff() {
        let retry_config = RetryConfig::new(3, Duration::from_secs(5), Duration::from_secs(5));
        let config = RemoteSigningConfig::default().with_retry_config(retry_config);
        let err = config.validate_and_resolve_endpoint().unwrap_err();
        assert!(err.contains("initial_backoff must be less than max_backoff"));
    }

    #[test]
    fn remote_signing_config_rejects_backoff_multiplier_below_one() {
        let retry_config = RetryConfig::new(3, Duration::from_millis(100), Duration::from_secs(5))
            .with_backoff_multiplier(0.5);
        let config = RemoteSigningConfig::default().with_retry_config(retry_config);
        let err = config.validate_and_resolve_endpoint().unwrap_err();
        assert!(err.contains("backoff_multiplier must be a finite number at least 1.0"));
    }

    #[test]
    fn remote_signing_config_rejects_initial_backoff_above_max_backoff() {
        let retry_config = RetryConfig::new(3, Duration::from_secs(6), Duration::from_secs(5));
        let config = RemoteSigningConfig::default().with_retry_config(retry_config);
        let err = config.validate_and_resolve_endpoint().unwrap_err();
        assert!(err.contains("initial_backoff must be less than max_backoff"));
    }

    #[test]
    fn remote_signing_config_accepts_unit_backoff_multiplier() {
        let retry_config = RetryConfig::new(3, Duration::from_millis(100), Duration::from_secs(5))
            .with_backoff_multiplier(1.0);
        let config = RemoteSigningConfig::default().with_retry_config(retry_config);
        assert!(config.validate_and_resolve_endpoint().is_ok());
    }

    #[test]
    fn remote_signing_config_rejects_non_finite_backoff_multiplier() {
        let retry_config = RetryConfig::new(3, Duration::from_millis(100), Duration::from_secs(5))
            .with_backoff_multiplier(f32::NAN);
        let config = RemoteSigningConfig::default().with_retry_config(retry_config);
        let err = config.validate_and_resolve_endpoint().unwrap_err();
        assert!(err.contains("backoff_multiplier must be a finite number at least 1.0"));
    }
}

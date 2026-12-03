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

use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{exponential_buckets_range, Histogram};
use prometheus_client::registry::Registry;

use arc_consensus_types::signing::SigningMetadata;

use crate::error::RemoteSigningError;

/// Label carrying the v2 message kind, so operators can see the request mix and
/// which kind a watermark refusal landed on.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct KindLabel {
    pub kind: &'static str,
}

/// Metrics for remote signing operations
///
/// - `sign_request_count`: Total number of sign requests received
/// - `sign_request_errors`: Total number of sign request errors
/// - `sign_request_latency_total`: Latency of sign requests in seconds (including retries)
/// - `sign_request_latency_single`: Latency of sign requests in seconds (excluding retries)
/// - `sign_request_retries`: Total number of sign request retries
/// - `signer_healthy`: Whether the last remote-signer request succeeded (1) or failed (0)
#[derive(Clone, Debug)]
pub struct RemoteSigningMetrics(Arc<Inner>);

impl Deref for RemoteSigningMetrics {
    type Target = Inner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Default for RemoteSigningMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteSigningMetrics {
    pub fn new() -> Self {
        Self(Arc::new(Inner::default()))
    }

    pub fn register(&self, registry: &mut Registry) {
        registry.register(
            "sign_requests_count",
            "Total number of sign requests received",
            self.sign_request_count.clone(),
        );

        registry.register(
            "sign_request_errors",
            "Total number of sign request errors",
            self.sign_request_errors.clone(),
        );

        registry.register(
            "sign_request_retries",
            "Total number of sign request retries",
            self.sign_request_retries.clone(),
        );

        registry.register(
            "sign_request_latency_total",
            "Latency of sign requests in seconds (including retries)",
            self.sign_request_latency_total.clone(),
        );

        registry.register(
            "sign_request_latency_single",
            "Latency of sign requests in seconds (excluding retries)",
            self.sign_request_latency_single.clone(),
        );

        registry.register(
            "signer_healthy",
            "Whether the last remote-signer request succeeded (1) or failed (0)",
            self.signer_healthy.clone(),
        );

        registry.register(
            "sign_requests_by_kind",
            "Total number of sign requests, by message kind; equivalent to \
             sign_requests_count broken down by kind",
            self.sign_requests_by_kind.clone(),
        );

        registry.register(
            "watermark_violations",
            "Sign requests refused because the signer holds a different message at the \
             same height and round, or because the request breaks the vote order",
            self.watermark_violations.clone(),
        );

        registry.register(
            "watermark_stale_refusals",
            "Sign requests refused as below the stored watermark. Common after a \
             failover promotion; the signer cannot tell whether the request would \
             have equivocated",
            self.watermark_stale.clone(),
        );

        registry.register(
            "watermark_other_replica_signed_refusals",
            "Sign requests refused because a different replica already signed \
             at this height or above. Expected after a failover promotion",
            self.watermark_other_replica_signed.clone(),
        );
    }

    /// Count a consensus sign request against its message kind.
    pub fn inc_sign_requests_by_kind(&self, metadata: &SigningMetadata) {
        self.sign_requests_by_kind
            .get_or_create(&KindLabel {
                kind: metadata.kind_label(),
            })
            .inc();
    }

    /// Record a watermark refusal, if that is what this error is.
    ///
    /// Counted apart because they carry different evidence, not different severity:
    /// a violation is a proven conflict at the same tuple or a break of the vote
    /// order, a stale request sits below the watermark, where the signer no longer
    /// holds bytes to compare against, and other-replica-signed is the node
    /// identity check. Every decision path treats the three identically.
    pub fn record_watermark_outcome(&self, error: &RemoteSigningError) {
        match error {
            RemoteSigningError::WatermarkViolation(_) => {
                self.watermark_violations.inc();
            }
            RemoteSigningError::WatermarkStale(_) => {
                self.watermark_stale.inc();
            }
            RemoteSigningError::OtherReplicaSigned(_) => {
                self.watermark_other_replica_signed.inc();
            }
            _ => {}
        }
    }

    /// Increment the sign requests counter
    pub fn inc_sign_requests(&self) {
        self.sign_request_count.inc();
    }

    /// Increment the sign request errors counter
    pub fn inc_sign_request_errors(&self) {
        self.sign_request_errors.inc();
    }

    /// Increment the sign request retries counter
    pub fn inc_sign_request_retries(&self) {
        self.sign_request_retries.inc();
    }

    /// Observe the latency of a sign request (including retries)
    pub fn observe_sign_request_latency_total(&self, latency: Duration) {
        self.sign_request_latency_total
            .observe(latency.as_secs_f64());
    }

    /// Observe the latency of a sign request (excluding retries)
    pub fn observe_sign_request_latency_single(&self, latency: Duration) {
        self.sign_request_latency_single
            .observe(latency.as_secs_f64());
    }

    /// Record whether the most recent remote-signer request succeeded.
    ///
    /// Surfaces a 0/1 liveness signal operators can alert on during a signer
    /// outage, distinct from the cumulative error counter.
    pub fn set_signer_healthy(&self, healthy: bool) {
        self.signer_healthy.set(healthy as i64);
    }

    /// Track an in-flight request so cancellation records the signer as unhealthy.
    pub(crate) fn signer_health_guard(&self) -> SignerHealthGuard<'_> {
        SignerHealthGuard {
            metrics: self,
            completed: false,
        }
    }
}

pub(crate) struct SignerHealthGuard<'a> {
    metrics: &'a RemoteSigningMetrics,
    completed: bool,
}

impl SignerHealthGuard<'_> {
    pub(crate) fn complete(mut self, healthy: bool) {
        self.metrics.set_signer_healthy(healthy);
        self.completed = true;
    }
}

impl Drop for SignerHealthGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.metrics.set_signer_healthy(false);
        }
    }
}

#[derive(Debug)]
pub struct Inner {
    /// Number of sign requests received
    pub sign_request_count: Counter,

    /// Number of sign request errors
    pub sign_request_errors: Counter,

    /// Number of sign request retries
    pub sign_request_retries: Counter,

    /// Latency of sign requests in seconds
    pub sign_request_latency_total: Histogram,

    /// Latency of sign requests in seconds (excluding retries)
    pub sign_request_latency_single: Histogram,

    /// Whether the last remote-signer request succeeded (1) or failed (0)
    pub signer_healthy: Gauge,

    /// Consensus sign requests by v2 message kind
    pub sign_requests_by_kind: Family<KindLabel, Counter>,

    /// Sign requests refused as an equivocation attempt
    pub watermark_violations: Counter,

    /// Sign requests refused as below the stored watermark
    pub watermark_stale: Counter,

    /// Sign requests refused because another replica owns the height
    pub watermark_other_replica_signed: Counter,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            sign_request_count: Counter::default(),
            sign_request_errors: Counter::default(),
            sign_request_retries: Counter::default(),
            sign_request_latency_total: Histogram::new(exponential_buckets_range(
                0.001, // 1ms
                10.0,  // 10s
                10,
            )),
            sign_request_latency_single: Histogram::new(exponential_buckets_range(
                0.001, // 1ms
                10.0,  // 10s
                10,
            )),
            signer_healthy: Gauge::default(),
            sign_requests_by_kind: Family::default(),
            watermark_violations: Counter::default(),
            watermark_stale: Counter::default(),
            watermark_other_replica_signed: Counter::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_watermark_outcome_counts_the_right_series() {
        // Transposing two arms would report caught equivocations as routine
        // failover activity, and nothing else would notice.
        let metrics = RemoteSigningMetrics::new();
        let counts = |m: &RemoteSigningMetrics| {
            (
                m.watermark_violations.get(),
                m.watermark_stale.get(),
                m.watermark_other_replica_signed.get(),
            )
        };

        metrics.record_watermark_outcome(&RemoteSigningError::WatermarkStale("below".into()));
        assert_eq!(counts(&metrics), (0, 1, 0));

        metrics.record_watermark_outcome(&RemoteSigningError::WatermarkViolation("clash".into()));
        assert_eq!(counts(&metrics), (1, 1, 0));

        metrics.record_watermark_outcome(&RemoteSigningError::OtherReplicaSigned("owner".into()));
        assert_eq!(counts(&metrics), (1, 1, 1));

        // The wildcard arm must not count anything.
        metrics.record_watermark_outcome(&RemoteSigningError::Timeout("slow".into()));
        assert_eq!(counts(&metrics), (1, 1, 1));
    }

    #[test]
    fn signer_healthy_gauge_reflects_last_request() {
        let metrics = RemoteSigningMetrics::new();
        assert_eq!(
            metrics.signer_healthy.get(),
            0,
            "defaults to 0 until first use"
        );

        metrics.signer_health_guard().complete(true);
        assert_eq!(metrics.signer_healthy.get(), 1);

        metrics.signer_health_guard().complete(false);
        assert_eq!(metrics.signer_healthy.get(), 0);
    }

    #[tokio::test]
    async fn timed_out_request_marks_signer_unhealthy() {
        let metrics = RemoteSigningMetrics::new();
        metrics.set_signer_healthy(true);

        let request = async {
            let _guard = metrics.signer_health_guard();
            std::future::pending::<()>().await;
        };

        assert!(tokio::time::timeout(Duration::ZERO, request).await.is_err());
        assert_eq!(metrics.signer_healthy.get(), 0);
    }
}

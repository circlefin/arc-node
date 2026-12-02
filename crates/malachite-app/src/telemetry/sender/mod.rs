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

//! The telemetry delivery loop.
//!
//! Delivery is at-least-once. The persisted cursor advances only after the
//! ingest service answers `200 OK`, so a crash or a failed send replays the
//! range; the ingest side deduplicates on
//! `(consensus_address, height, category)` (API records also key on category;
//! see ADR-0008).

mod fit;
mod valset;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use reqwest::{
    header::{HeaderMap, CONTENT_ENCODING, CONTENT_TYPE, RETRY_AFTER},
    Client, StatusCode,
};
use sha2::{Digest, Sha256};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use arc_consensus_db::{Store, StoreError};
use arc_consensus_types::{Address, Height, TelemetryConfig};
use arc_signer::Signature;

use self::valset::ValSetGate;

use crate::metrics::{AppMetrics, TelemetryFailureStage};

use super::backoff::Backoff;
use super::bundle::{
    NodeVersion, RecordCategory, SignedTelemetryBundle, TelemetryBundle, TelemetryRecord,
    TELEMETRY_SCHEMA_VERSION,
};
use super::collector::{
    ApiRecordKind, CollectError, DbBatch, GapReason, HeightWindow, TelemetryCollect,
};
use super::records::TelemetryConfigSnapshot;
use super::redact_endpoint_for_log;
use super::signing::{SignError, TelemetryBundleSigner};

/// zstd's own default. Telemetry bundles are small and highly repetitive JSON,
/// where higher levels buy little and cost CPU on the consensus host.
const ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// Who the bundle is attributed to, fixed for the lifetime of the process.
#[derive(Clone, Debug)]
pub(crate) struct SenderIdentity {
    pub consensus_address: Address,
    pub chain_id: u64,
}

/// Where bundles go and the client that takes them there.
pub(crate) struct Transport {
    pub endpoint: String,
    pub client: Client,
}

/// Construction inputs for [`TelemetrySender`] other than the collector.
pub(crate) struct SenderDeps {
    pub config: TelemetryConfig,
    pub transport: Transport,
    pub store: Store,
    pub signer: TelemetryBundleSigner,
    pub metrics: AppMetrics,
    pub identity: SenderIdentity,
    pub config_snapshot: Option<TelemetryConfigSnapshot>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum TickOutcome {
    Idle,
    /// Advanced the cursor past unreadable or oversize heights without a successful POST.
    Skipped,
    /// Not in the current ValSet, or ingest returned 403 (ADR-0008 pause).
    Paused,
    Sent,
    Failed,
}

/// What a tick will do once the height window and cursor are known.
enum DeliveryPlan {
    Idle,
    InitCursor { height: Height },
    Deliver { anchor: Height, batch: DbBatch },
}

#[derive(Clone, Copy, Debug, Default)]
struct DueApiRecordsDelivery {
    included_api: bool,
    included_config: bool,
}

struct DueApiRecords {
    records: Vec<TelemetryRecord>,
    delivery: DueApiRecordsDelivery,
}

/// Sealed zstd wire body retained after a successful sign so retriable failures
/// re-POST without another `sign_bytes` (ADR-0008).
struct PendingDelivery {
    body: Bytes,
    record_count: u64,
    covered_through: Option<Height>,
    due_api_records_delivery: DueApiRecordsDelivery,
}

#[derive(Debug, thiserror::Error)]
enum SendError {
    #[error(transparent)]
    Collect(#[from] CollectError),

    #[error("failed to sign telemetry bundle: {0}")]
    Sign(#[from] SignError),

    #[error("failed to encode telemetry bundle: {0}")]
    Encode(#[source] serde_json::Error),

    #[error("failed to compress telemetry bundle: {0}")]
    Compress(#[source] std::io::Error),

    #[error("failed to POST telemetry bundle: {0}")]
    Transport(#[source] reqwest::Error),

    #[error("telemetry ingest returned {status}")]
    Status {
        status: StatusCode,
        retry_after: Option<Duration>,
    },

    #[error("failed to access the telemetry cursor: {0}")]
    Cursor(#[source] StoreError),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PostDisposition {
    RetrySealed,
    EnterValSetPause,
    /// Terminal 4xx: drop the sealed body so the next tick rebuilds and re-signs.
    DiscardSealed,
}

impl SendError {
    fn stage(&self) -> TelemetryFailureStage {
        match self {
            Self::Collect(_) => TelemetryFailureStage::Collect,
            Self::Sign(_) => TelemetryFailureStage::Sign,
            Self::Encode(_) | Self::Compress(_) => TelemetryFailureStage::Encode,
            Self::Transport(_) => TelemetryFailureStage::Transport,
            Self::Status { .. } => TelemetryFailureStage::Status,
            Self::Cursor(_) => TelemetryFailureStage::Cursor,
        }
    }

    fn post_disposition(&self) -> PostDisposition {
        match self {
            Self::Status { status, .. } if *status == StatusCode::FORBIDDEN => {
                PostDisposition::EnterValSetPause
            }
            Self::Status { status, .. }
                if status.is_client_error()
                    && *status != StatusCode::TOO_MANY_REQUESTS
                    && *status != StatusCode::REQUEST_TIMEOUT =>
            {
                PostDisposition::DiscardSealed
            }
            _ => PostDisposition::RetrySealed,
        }
    }
}

/// Result of probing / sealing a candidate bundle for delivery.
enum DeliverAttempt {
    /// Sealed POST finished (or became a tick outcome such as pause).
    Completed(TickOutcome),
    /// Compressed size exceeds `max_bundle_bytes` (before or after sign).
    Oversize,
}

/// Outcome of one oversize shrink step in [`TelemetrySender::send_with_due_api_records`].
enum ShrinkStep {
    /// Candidate was shrunk; retry deliver.
    Retry,
    /// No further shrink / height dropped; stop the tick.
    Done(TickOutcome),
}

/// Drives collection, signing, and delivery of telemetry bundles.
pub(crate) struct TelemetrySender<C: TelemetryCollect> {
    config: TelemetryConfig,
    transport: Transport,
    store: Store,
    signer: TelemetryBundleSigner,
    collector: C,
    metrics: AppMetrics,
    identity: SenderIdentity,
    node_version: NodeVersion,
    backoff: Backoff,
    /// Last time API records were successfully delivered (Accepted).
    api_records_last_delivery_time: Option<Instant>,
    /// Redacted config snapshot; cleared after the first accepted delivery that
    /// carried it.
    config_snapshot: Option<TelemetryConfigSnapshot>,
    /// In-flight sealed POST body awaiting `200` (or terminal discard).
    pending: Option<PendingDelivery>,
    valset: ValSetGate,
}

impl<C: TelemetryCollect> TelemetrySender<C> {
    pub(crate) fn new(deps: SenderDeps, collector: C) -> Self {
        let backoff = Backoff::new(deps.config.backoff_initial, deps.config.backoff_max);

        Self {
            config: deps.config,
            transport: deps.transport,
            store: deps.store,
            signer: deps.signer,
            collector,
            metrics: deps.metrics,
            identity: deps.identity,
            node_version: NodeVersion::current(),
            backoff,
            api_records_last_delivery_time: None,
            config_snapshot: deps.config_snapshot,
            pending: None,
            valset: ValSetGate::default(),
        }
    }

    /// Poll, build, sign, and send until cancelled.
    pub(crate) async fn run(mut self, cancel: CancellationToken) {
        info!(
            endpoint = %redact_endpoint_for_log(&self.transport.endpoint),
            db_poll_interval = ?self.config.db_poll_interval,
            api_poll_interval = ?self.config.api_poll_interval,
            validator = %self.identity.consensus_address,
            "telemetry sender started"
        );

        let mut delay = self.config.db_poll_interval;

        loop {
            let tick = async {
                sleep(delay).await;
                self.tick().await
            };

            delay = tokio::select! {
                _ = cancel.cancelled() => {
                    info!("telemetry sender stopped");
                    return;
                }
                outcome = tick => {
                    let next = self.delay_after_outcome(outcome);
                    if matches!(outcome, TickOutcome::Failed) {
                        debug!(backoff = ?next, "telemetry: backing off after a failed send");
                    }
                    next
                },
            };
        }
    }

    /// Next sleep after a tick. Success clears backoff; pause uses jittered `backoff_max`.
    fn delay_after_outcome(&mut self, outcome: TickOutcome) -> Duration {
        match outcome {
            TickOutcome::Failed => self
                .backoff
                .current()
                .unwrap_or(self.config.db_poll_interval),
            TickOutcome::Paused => {
                self.backoff.reset();
                // Jitter avoids synchronized re-POST waves after correlated 403s
                // (ADR-0008); LeftValSet pauses are uncorrelated but share this path.
                self.backoff.jittered_max_delay()
            }
            TickOutcome::Sent | TickOutcome::Idle | TickOutcome::Skipped => {
                self.backoff.reset();
                self.config.db_poll_interval
            }
        }
    }

    /// One collect-sign-send cycle. Never propagates: telemetry failures must not
    /// affect node operation.
    pub(crate) async fn tick(&mut self) -> TickOutcome {
        match self.try_tick().await {
            Ok(outcome) => outcome,
            Err(e) => {
                let stage = e.stage();
                warn!(error = %e, ?stage, "telemetry: send failed");
                self.metrics.telemetry().inc_bundles_failed_count(stage);
                let delay = self.schedule_retry(&e);
                debug!(?delay, "telemetry: scheduled retry delay");
                TickOutcome::Failed
            }
        }
    }

    async fn try_tick(&mut self) -> Result<TickOutcome, SendError> {
        // Replay sealed bodies before the membership probe (ADR-0008).
        if let Some(pending) = self.pending.take() {
            return self.deliver_sealed(pending).await;
        }
        if self.valset_pause_this_tick().await? {
            return Ok(TickOutcome::Paused);
        }

        let plan = self.plan().await?;
        self.execute(plan).await
    }

    async fn plan(&mut self) -> Result<DeliveryPlan, SendError> {
        let Some(window) = self.collector.height_window().await? else {
            debug!("telemetry: no decided heights yet");
            return Ok(DeliveryPlan::Idle);
        };

        let Some(cursor) = self
            .store
            .get_telemetry_cursor()
            .await
            .map_err(SendError::Cursor)?
        else {
            return Ok(DeliveryPlan::InitCursor {
                height: window.head,
            });
        };

        let next = self.skip_pruned_heights(cursor, window).await?;
        let batch = self.collect_batch(next, window.head).await?;

        Ok(DeliveryPlan::Deliver {
            anchor: window.head,
            batch,
        })
    }

    async fn collect_batch(&self, next: Height, head: Height) -> Result<DbBatch, SendError> {
        let max_heights = self.config.max_heights_per_bundle.max(1);
        let count = if next > head {
            0
        } else {
            head.as_u64()
                .saturating_sub(next.as_u64())
                .saturating_add(1)
                .min(max_heights)
        };

        if count == 0 {
            return Ok(DbBatch::CaughtUp);
        }

        Ok(self.collector.db_batch(next, count).await?)
    }

    async fn execute(&mut self, plan: DeliveryPlan) -> Result<TickOutcome, SendError> {
        match plan {
            DeliveryPlan::Idle => Ok(TickOutcome::Idle),
            DeliveryPlan::InitCursor { height } => {
                info!(
                    height = %height,
                    "telemetry: initializing cursor at the current height; no historical backfill"
                );
                self.persist_cursor(height).await?;
                Ok(TickOutcome::Idle)
            }
            DeliveryPlan::Deliver { anchor, batch } => self.execute_delivery(anchor, batch).await,
        }
    }

    async fn execute_delivery(
        &mut self,
        anchor: Height,
        batch: DbBatch,
    ) -> Result<TickOutcome, SendError> {
        let (db_records, covered_through, empty_outcome) = match batch {
            DbBatch::Skip { through, reason } => {
                self.acknowledge_skip(through, reason).await?;
                (Vec::new(), None, TickOutcome::Skipped)
            }
            DbBatch::Ready {
                db_records,
                covered_through,
            } => (db_records, Some(covered_through), TickOutcome::Idle),
            DbBatch::CaughtUp => (Vec::new(), None, TickOutcome::Idle),
        };
        self.send_with_due_api_records(anchor, db_records, covered_through, empty_outcome)
            .await
    }

    /// Attach due API records and POST, shrinking in memory to fit `max_bundle_bytes`.
    ///
    /// Oversize policy is a single loop driven by [`fit::oversize_action`]:
    /// `DeferApi` → `Halve` → `DropHeight`.
    async fn send_with_due_api_records(
        &mut self,
        anchor: Height,
        mut db_records: Vec<TelemetryRecord>,
        mut covered_through: Option<Height>,
        empty_outcome: TickOutcome,
    ) -> Result<TickOutcome, SendError> {
        let due_api_records = self.collect_due_api_records(anchor).await;

        if db_records.is_empty() && due_api_records.records.is_empty() {
            return Ok(empty_outcome);
        }

        let max_bytes = self.config.max_bundle_bytes.max(1);
        let mut api_records = due_api_records.records;
        let mut due_api_records_delivery = due_api_records.delivery;

        loop {
            match self
                .attempt_deliver(
                    anchor,
                    &db_records,
                    &api_records,
                    covered_through,
                    due_api_records_delivery,
                    max_bytes,
                )
                .await?
            {
                DeliverAttempt::Completed(outcome) => return Ok(outcome),
                DeliverAttempt::Oversize => {
                    match self
                        .shrink_oversize_candidate(
                            &mut db_records,
                            &mut api_records,
                            &mut covered_through,
                            &mut due_api_records_delivery,
                            max_bytes,
                        )
                        .await?
                    {
                        ShrinkStep::Retry => continue,
                        ShrinkStep::Done(outcome) => return Ok(outcome),
                    }
                }
            }
        }
    }

    /// Apply one [`fit::OversizeAction`] and either retry delivery or end the tick.
    async fn shrink_oversize_candidate(
        &mut self,
        db_records: &mut Vec<TelemetryRecord>,
        api_records: &mut Vec<TelemetryRecord>,
        covered_through: &mut Option<Height>,
        due_api_records_delivery: &mut DueApiRecordsDelivery,
        max_bytes: u64,
    ) -> Result<ShrinkStep, SendError> {
        match fit::oversize_action(db_records, *covered_through, api_records.len()) {
            fit::OversizeAction::DeferApi => {
                let omitted = api_records.len();
                warn!(
                    max_bundle_bytes = max_bytes,
                    omitted,
                    api_config_only = db_records.is_empty(),
                    "telemetry: sealed body exceeds max_bundle_bytes; deferring API records this tick"
                );
                let abandoning_config_alone = db_records.is_empty()
                    && due_api_records_delivery.included_config
                    && !due_api_records_delivery.included_api;
                if !abandoning_config_alone {
                    self.metrics
                        .telemetry()
                        .inc_oversize_api_records_deferred_count(
                            u64::try_from(omitted).unwrap_or(u64::MAX),
                        );
                }
                self.note_api_records_deferred(*due_api_records_delivery);
                self.abandon_oversized_config_if_alone(
                    max_bytes,
                    db_records.is_empty(),
                    *due_api_records_delivery,
                );
                api_records.clear();
                *due_api_records_delivery = DueApiRecordsDelivery::default();
                if db_records.is_empty() {
                    return Ok(ShrinkStep::Done(TickOutcome::Idle));
                }
                Ok(ShrinkStep::Retry)
            }
            fit::OversizeAction::Halve { new_through } => {
                warn!(
                    max_bundle_bytes = max_bytes,
                    new_through = %new_through,
                    "telemetry: sealed body exceeds max_bundle_bytes; halving DB height window"
                );
                *covered_through = Some(new_through);
                fit::shrink_to_through(db_records, new_through);
                Ok(ShrinkStep::Retry)
            }
            fit::OversizeAction::DropHeight { through } => {
                // Oversize-specific counter plus the shared gap-skip surface
                // (warn + gap metric + persist).
                self.metrics.telemetry().inc_oversize_height_skipped_count();
                self.advance_past_unavailable(1, through, GapReason::Oversize)
                    .await?;
                Ok(ShrinkStep::Done(TickOutcome::Skipped))
            }
            fit::OversizeAction::Abandon => {
                debug_assert!(
                    db_records.is_empty() || covered_through.is_none(),
                    "Abandon is only for empty / missing-window candidates"
                );
                debug!("telemetry: oversize shrink abandoned; idling this tick");
                Ok(ShrinkStep::Done(TickOutcome::Idle))
            }
        }
    }

    /// Advance the API records interval without a successful API POST
    /// (omit/defer this interval so oversize API records cannot hot-loop).
    fn note_api_records_deferred(&mut self, delivery: DueApiRecordsDelivery) {
        if delivery.included_api {
            self.api_records_last_delivery_time = Some(Instant::now());
        }
    }

    /// Drop a never-fitting once-per-process config snapshot so the next tick
    /// does not hot-loop. Keep config when API records shared the oversize
    /// bundle — deferral lets the next tick probe config alone.
    fn abandon_oversized_config_if_alone(
        &mut self,
        max_bytes: u64,
        db_empty: bool,
        due_api_records_delivery: DueApiRecordsDelivery,
    ) {
        if db_empty
            && due_api_records_delivery.included_config
            && !due_api_records_delivery.included_api
        {
            self.config_snapshot = None;
            warn!(
                max_bundle_bytes = max_bytes,
                "telemetry: config snapshot alone exceeds max_bundle_bytes; abandoning it for this process"
            );
            self.metrics
                .telemetry()
                .inc_oversize_config_abandoned_count();
        }
    }

    /// Seal and POST when records fit `max_bytes`; [`DeliverAttempt::Oversize`] otherwise.
    /// Probes wire size before signing so fit shrinks skip the consensus signer.
    async fn attempt_deliver(
        &mut self,
        anchor: Height,
        db_records: &[TelemetryRecord],
        api_records: &[TelemetryRecord],
        covered_through: Option<Height>,
        due_api_records_delivery: DueApiRecordsDelivery,
        max_bytes: u64,
    ) -> Result<DeliverAttempt, SendError> {
        let total_records = db_records.len().saturating_add(api_records.len());
        let mut records = Vec::with_capacity(total_records);
        records.extend_from_slice(db_records);
        records.extend_from_slice(api_records);
        if records.is_empty() {
            // Surface as Oversize so the fit policy can Abandon → Idle rather
            // than panicking on a missing covered_through.
            return Ok(DeliverAttempt::Oversize);
        }

        let bundle_bytes = self
            .build_bundle(anchor, records)
            .to_bytes()
            .map_err(SendError::Encode)?;
        if wire_size_exceeds(self.probe_wire_size(&bundle_bytes).await?, max_bytes) {
            return Ok(DeliverAttempt::Oversize);
        }

        let body = self.seal_bundle_bytes(bundle_bytes).await?;
        if wire_size_exceeds(body.len(), max_bytes) {
            return Ok(DeliverAttempt::Oversize);
        }

        let record_count = u64::try_from(total_records).unwrap_or(u64::MAX);
        Ok(DeliverAttempt::Completed(
            self.deliver_sealed(PendingDelivery {
                body,
                record_count,
                covered_through,
                due_api_records_delivery,
            })
            .await?,
        ))
    }

    /// POST a sealed body; retain it for ADR-0008 replay on retriable failure.
    /// Send-latency metrics cover the POST only (not sign/compress).
    async fn deliver_sealed(&mut self, pending: PendingDelivery) -> Result<TickOutcome, SendError> {
        let started = Instant::now();
        // `Bytes::clone` is Arc-only; reqwest takes ownership of the request body.
        match self.post_wire_body(pending.body.clone()).await {
            Ok(()) => {
                self.acknowledge_accepted(&pending, started.elapsed())
                    .await?;
                Ok(TickOutcome::Sent)
            }
            Err(e) => match e.post_disposition() {
                PostDisposition::EnterValSetPause => {
                    warn!(
                        validator = %self.identity.consensus_address,
                        "telemetry: ingest rejected as not in current ValSet (403); pausing"
                    );
                    self.metrics
                        .telemetry()
                        .inc_bundles_failed_count(TelemetryFailureStage::Status);
                    self.valset.enter_ingest_rejected();
                    Ok(TickOutcome::Paused)
                }
                PostDisposition::DiscardSealed => Err(e),
                PostDisposition::RetrySealed => {
                    self.pending = Some(pending);
                    Err(e)
                }
            },
        }
    }

    /// Compressed wire size with an incompressible placeholder signature (no sign).
    ///
    /// The placeholder must be high-entropy: base64 of a constant byte pattern
    /// compresses away, which would under-estimate the sealed body.
    async fn probe_wire_size(&self, bundle_bytes: &[u8]) -> Result<usize, SendError> {
        let mut placeholder_bytes = [0u8; 64];
        for (i, b) in placeholder_bytes.iter_mut().enumerate() {
            let i = u8::try_from(i).expect("placeholder index fits in u8");
            *b = i.wrapping_mul(167).wrapping_add(11) % 251;
        }
        let placeholder = Signature::from_bytes(placeholder_bytes);
        let signed = SignedTelemetryBundle::new(bundle_bytes, &placeholder);
        Ok(compress_signed_envelope(&signed).await?.len())
    }

    async fn seal_bundle_bytes(&self, bundle_bytes: Vec<u8>) -> Result<Bytes, SendError> {
        let digest: [u8; 32] = Sha256::digest(&bundle_bytes).into();
        let signature = self.signer.sign(&digest).await?;
        let signed = SignedTelemetryBundle::new(&bundle_bytes, &signature);
        let compressed = compress_signed_envelope(&signed).await?;
        Ok(Bytes::from(compressed))
    }

    /// Persist a cursor advance past permanently unavailable commit heights.
    async fn acknowledge_skip(
        &mut self,
        through: Height,
        reason: GapReason,
    ) -> Result<(), SendError> {
        let next = match self
            .store
            .get_telemetry_cursor()
            .await
            .map_err(SendError::Cursor)?
        {
            Some(cursor) => Height::new(cursor.as_u64().saturating_add(1)),
            None => through,
        };
        let skipped = through
            .as_u64()
            .saturating_sub(next.as_u64())
            .saturating_add(1)
            .max(1);
        self.advance_past_unavailable(skipped, through, reason)
            .await
    }

    /// Single operator surface for gap skips: warn, count, persist.
    ///
    /// Used by the proactive window prune jump, collector leading skips
    /// (including prune-at-cursor races), and oversize single-height drops
    /// ([`GapReason::Oversize`]). Callers may also bump a reason-specific
    /// counter (e.g. `inc_oversize_height_skipped_count`) before calling.
    async fn advance_past_unavailable(
        &mut self,
        skipped: u64,
        new_cursor: Height,
        reason: GapReason,
    ) -> Result<(), SendError> {
        match reason {
            GapReason::Pruned {
                cursor: Some(cursor),
                earliest_retained: Some(earliest_retained),
            } => warn!(
                skipped_heights = skipped,
                cursor = %cursor,
                earliest_retained = %earliest_retained,
                "telemetry: heights were pruned before they could be sent; skipping ahead"
            ),
            GapReason::Pruned { .. } => warn!(
                skipped_heights = skipped,
                through = %new_cursor,
                "telemetry: heights were pruned before they could be sent; skipping ahead"
            ),
            GapReason::Unreadable => warn!(
                skipped_heights = skipped,
                through = %new_cursor,
                "telemetry: unreadable commit heights; skipping ahead"
            ),
            GapReason::Oversize => warn!(
                height = %new_cursor,
                skipped_heights = skipped,
                max_bundle_bytes = self.config.max_bundle_bytes,
                "telemetry: single-height DB sealed body exceeds max_bundle_bytes; dropping height"
            ),
        }
        self.metrics
            .telemetry()
            .inc_gap_skipped_heights_count(skipped);
        self.persist_cursor(new_cursor).await
    }

    async fn acknowledge_accepted(
        &mut self,
        pending: &PendingDelivery,
        elapsed: Duration,
    ) -> Result<(), SendError> {
        self.metrics
            .telemetry()
            .observe_bundle_sent(pending.record_count, elapsed);
        if pending.due_api_records_delivery.included_config {
            self.config_snapshot = None;
        }
        if pending.due_api_records_delivery.included_api {
            self.api_records_last_delivery_time = Some(Instant::now());
        }
        if let Some(covered_through) = pending.covered_through {
            self.persist_cursor(covered_through).await?;
        }
        Ok(())
    }

    /// The next height to send, skipping ahead when pruning has outrun the cursor.
    ///
    /// ADR-0008 deliberately does not gate pruning on this cursor: a stuck or
    /// misconfigured sender would then grow the database without bound, turning a
    /// telemetry outage into a node outage. The cost is that pruning can delete
    /// heights telemetry never sent. When that happens the gap is made loud (a
    /// warning plus a counter) and the cursor jumps to the earliest retained
    /// height, because a cursor pointing below the retained window can never
    /// catch up and would wedge the sender permanently.
    ///
    /// Collector leading `Pruned` is only a race safety net after this jump;
    /// both share [`GapReason::Pruned`] and this warn site.
    async fn skip_pruned_heights(
        &mut self,
        cursor: Height,
        window: HeightWindow,
    ) -> Result<Height, SendError> {
        let next = Height::new(cursor.as_u64().saturating_add(1));

        if next >= window.earliest {
            return Ok(next);
        }

        let skipped = window.earliest.as_u64().saturating_sub(next.as_u64());
        // Persist before send so a failed POST does not re-report the same gap.
        // Cursor lands at earliest-1 so the next collect starts at earliest.
        self.advance_past_unavailable(
            skipped,
            window.earliest.saturating_sub(1),
            GapReason::Pruned {
                cursor: Some(cursor),
                earliest_retained: Some(window.earliest),
            },
        )
        .await?;

        Ok(window.earliest)
    }

    /// Collect due API records and the once-per-process config snapshot.
    ///
    /// When a sealed body is retained after a retriable failure, API records
    /// ride that envelope until it is accepted or discarded — they are not
    /// recaptured on each retry (ADR-0008). Config stays pending until ingest
    /// accepts a bundle that carried it.
    async fn collect_due_api_records(&mut self, anchor: Height) -> DueApiRecords {
        let now = Instant::now();
        let api_due = is_due(
            self.api_records_last_delivery_time,
            now,
            self.config.api_poll_interval,
        );
        let mut records = Vec::new();

        let mut included_api = false;
        if api_due {
            let captures = futures::future::join_all(
                ApiRecordKind::ALL.map(|kind| self.collector.api_record(kind, anchor)),
            )
            .await;
            for (kind, result) in ApiRecordKind::ALL.into_iter().zip(captures) {
                match result {
                    Ok(record) => {
                        records.push(record);
                        included_api = true;
                    }
                    Err(e) => {
                        debug!(error = %e, kind = kind.as_str(), "telemetry: API record skipped");
                        self.metrics
                            .telemetry()
                            .inc_bundles_failed_count(TelemetryFailureStage::Api);
                    }
                }
            }

            // Collection ran but every API record was unavailable: advance the interval
            // so a missing actor cannot hot-loop on every DB tick.
            if !included_api {
                self.api_records_last_delivery_time = Some(now);
            }
        }

        let mut included_config = false;
        if let Some(snapshot) = self.config_snapshot.as_ref() {
            match TelemetryRecord::new(RecordCategory::Config, anchor.as_u64(), snapshot) {
                Ok(record) => {
                    records.push(record);
                    included_config = true;
                }
                Err(e) => {
                    debug!(error = %e, "telemetry: config snapshot encode failed; will retry");
                }
            }
        }

        DueApiRecords {
            records,
            delivery: DueApiRecordsDelivery {
                included_api,
                included_config,
            },
        }
    }

    fn build_bundle(&self, anchor: Height, records: Vec<TelemetryRecord>) -> TelemetryBundle {
        let signed_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        TelemetryBundle {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            consensus_address: self.identity.consensus_address,
            chain_id: self.identity.chain_id,
            height: anchor.as_u64(),
            signed_at_unix,
            node_version: self.node_version.clone(),
            records,
        }
    }

    async fn post_wire_body(&self, body: Bytes) -> Result<(), SendError> {
        let response = self
            .transport
            .client
            .post(&self.transport.endpoint)
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_ENCODING, "zstd")
            .body(body)
            .send()
            .await
            // Strip the request URL so Display cannot leak userinfo/query from
            // the configured ingest endpoint.
            .map_err(|e| SendError::Transport(e.without_url()))?;

        // ADR-0008: only 200 advances the cursor (not 202 / 3xx).
        // Drop the response without reading the body — ingest bodies are unused,
        // the ingest client keeps no idle pool connections
        // (`pool_max_idle_per_host(0)`), and we refuse an unbounded read from a
        // remote we do not control.
        let status = response.status();
        let retry_after = parse_retry_after(response.headers());
        drop(response);
        if status != StatusCode::OK {
            return Err(SendError::Status {
                status,
                retry_after,
            });
        }

        Ok(())
    }

    fn schedule_retry(&mut self, err: &SendError) -> Duration {
        match err.post_disposition() {
            PostDisposition::DiscardSealed => self.backoff.delay_for(self.backoff.max_delay()),
            // 403 is converted to Ok(TickOutcome::Paused) in deliver_sealed and
            // is not expected here; back off to max rather than panicking, so a
            // future call site cannot take the telemetry task down.
            PostDisposition::EnterValSetPause => {
                debug_assert!(false, "403 EnterValSetPause is handled in deliver_sealed");
                self.backoff.delay_for(self.backoff.max_delay())
            }
            PostDisposition::RetrySealed => match err {
                SendError::Status {
                    status: StatusCode::TOO_MANY_REQUESTS,
                    retry_after: Some(delay),
                } => self.backoff.delay_for(*delay),
                _ => self.backoff.next_delay(),
            },
        }
    }

    async fn persist_cursor(&self, height: Height) -> Result<(), SendError> {
        self.store
            .set_telemetry_cursor(height)
            .await
            .map_err(SendError::Cursor)?;
        self.metrics.telemetry().set_cursor_height(height.as_u64());
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn current_backoff(&self) -> Option<Duration> {
        self.backoff.current()
    }

    #[cfg(test)]
    pub(crate) fn delay_after_outcome_for_test(&mut self, outcome: TickOutcome) -> Duration {
        self.delay_after_outcome(outcome)
    }

    #[cfg(test)]
    pub(crate) fn signer(&self) -> &TelemetryBundleSigner {
        &self.signer
    }
}

async fn compress_signed_envelope(signed: &SignedTelemetryBundle) -> Result<Vec<u8>, SendError> {
    let json = serde_json::to_vec(signed).map_err(SendError::Encode)?;
    tokio::task::spawn_blocking(move || zstd::encode_all(json.as_slice(), ZSTD_COMPRESSION_LEVEL))
        .await
        .map_err(|e| SendError::Compress(std::io::Error::other(e)))?
        .map_err(SendError::Compress)
}

fn wire_size_exceeds(len: usize, max_bytes: u64) -> bool {
    u64::try_from(len).unwrap_or(u64::MAX) > max_bytes
}

/// Shared poll-cadence helper for API records and ValSet membership checks.
///
/// A zero `interval` disables the cadence for that caller (never due). Otherwise
/// the first call is always due, then elapsed time vs `interval` decides.
pub(super) fn is_due(last: Option<Instant>, now: Instant, interval: Duration) -> bool {
    if interval.is_zero() {
        return false;
    }

    match last {
        None => true,
        Some(last) => now.duration_since(last) >= interval,
    }
}

/// Prefer delta-seconds `Retry-After`; HTTP-date forms are ignored (caller
/// falls back to exponential backoff).
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    value.parse::<u64>().ok().map(Duration::from_secs)
}

#[cfg(test)]
#[path = "../sender_tests/mod.rs"]
mod tests;

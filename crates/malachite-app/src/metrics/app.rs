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

use std::collections::HashSet;
use std::fmt::Write;
use std::ops::Deref;
use std::sync::atomic::AtomicU64;
use std::sync::RwLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_consensus_types::ConsensusParams;
use arc_consensus_types::{Address, ValidatorSet};
use malachitebft_app_channel::app::metrics::prometheus::encoding::{
    EncodeLabelSet, EncodeLabelValue, LabelValueEncoder,
};
use malachitebft_app_channel::app::metrics::prometheus::metrics::counter::Counter;
use malachitebft_app_channel::app::metrics::prometheus::metrics::family::Family;
use malachitebft_app_channel::app::metrics::prometheus::metrics::gauge::Gauge;
use malachitebft_app_channel::app::metrics::prometheus::metrics::histogram::{
    exponential_buckets, exponential_buckets_range, Histogram,
};
use malachitebft_app_channel::app::metrics::prometheus::metrics::info::Info;
use malachitebft_app_channel::app::metrics::SharedRegistry;

use super::telemetry::TelemetryMetrics;
use crate::streaming::{StreamLimitEvents, StreamLimitReason};
use crate::utils::sync_state::SyncState;

/// Metrics for the database.
/// Metrics for the application.
#[derive(Clone, Debug)]
pub struct AppMetrics(Arc<Inner>);

impl Deref for AppMetrics {
    type Target = Inner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Inner struct for database metrics.
/// Inner struct for application metrics.
#[derive(Debug)]
pub struct Inner {
    /// Time between two blocks
    block_time: Histogram,

    /// Time taken to finalize a block
    block_finalize_time: Histogram,

    /// Time taken to build a block
    block_build_time: Histogram,

    /// Number of transactions in each finalized block
    block_transactions_count: Histogram,

    /// Size of each finalized block in bytes
    block_size_bytes: Histogram,

    /// Gas used in each finalized block
    block_gas_used: Histogram,

    /// Total number of transactions finalized since start
    total_transactions_count: Counter,

    /// Total size of all finalized blocks in bytes since start
    total_chain_bytes: Counter,

    /// Size of the validator set
    validators_count: Gauge,

    /// Total voting power of the validator set
    validators_total_voting_power: Gauge,

    /// Voting power of each validator
    validator_voting_power: Family<AddressLabel, Gauge>,

    /// Time taken to process a message
    msg_process_time: Family<ProcessMsgLabel, Histogram>,

    /// Time taken for each Engine API call
    engine_api_time: Family<EngineApiLabel, Histogram>,

    /// Time taken to serve RPC requests
    rpc_request_time: Family<RpcEndpointLabel, Histogram>,

    /// Number of app requests rejected because the app request channel was full
    app_request_full_count: Family<AppRequestLabel, Counter>,

    /// Number of app requests skipped because the caller dropped the reply
    /// before handling started.
    app_request_skipped_count: Family<AppRequestLabel, Counter>,

    /// Time an app request spends waiting before its handler starts
    app_request_queue_time: Family<AppRequestLabel, Histogram>,

    /// Time taken to process app requests
    app_request_process_time: Family<AppRequestLabel, Histogram>,

    /// Set to 1 once the execution layer has rejected an already-decided block.
    /// Latches: the node halts at that point and never clears it.
    finalization_rejected: Gauge,

    /// Number of times the node fell behind and transitioned from InSync to CatchingUp
    sync_fell_behind_count: Counter,

    /// Last sync classification published to `sync_fell_behind_count`, with the
    /// block timestamp it was computed from. `0` means no block has been seen.
    /// A snapshot older than that timestamp cannot move the record.
    sync_classification: Mutex<(SyncState, u64)>,

    /// Number of invalid payloads observed and persisted for forensics,
    /// labelled by source (engine reject, assembly failure, sync decode).
    invalid_payloads_count: Family<InvalidPayloadSourceLabel, Counter>,

    /// Number of prevotes downgraded to nil because the proposer's header
    /// timestamp was too far ahead of local time, labelled by the path that saw
    /// the proposal (live arrival vs buffered/round-start).
    clock_skew_nil_vote_count: Family<SkewNilVoteSourceLabel, Counter>,

    /// Number of payload validations that yielded no verdict (transient engine
    /// error), labelled by source.
    transient_validation_errors_count: Family<TransientValidationSourceLabel, Counter>,

    /// Number of proposed values neither validated nor stored because consensus
    /// would not keep them at its per-round cap, labelled by source.
    value_admission_refused_count: Family<ValueAdmissionRefusalSourceLabel, Counter>,

    /// Number of engine verdict flips observed when re-validating a block whose
    /// verdict is already stored, labelled by direction. An `invalid_to_valid`
    /// flip is accepted; a `valid_to_invalid` flip is a chain anomaly that halts
    /// the node.
    verdict_flip_count: Family<VerdictFlipLabel, Counter>,

    /// Number of times the node stopped because a payload was not bound to its
    /// place in the chain, labelled by the path that found it. Any non-zero value
    /// is an alert, and the label says where to start reading.
    binding_halt_count: Family<BindingHaltLabel, Counter>,

    /// Number of pending proposal parts waiting to be processed at a future height or round
    pending_proposal_parts_count: Gauge,

    /// Proposal-part stream limit events (per-peer / global / age eviction, and
    /// parts dropped above the pending-proposal height window), labelled by reason.
    proposal_part_stream_limit_count: Family<ProposalPartStreamLimitLabel, Counter>,

    /// Number of accepted connections each consensus-layer HTTP server currently
    /// holds, labelled by server.
    http_open_connections: Family<HttpServerLabel, Gauge>,

    /// Consensus parameters
    consensus_params: Family<ConsensusParamsLabel, Gauge<f64, AtomicU64>>,

    /// Number of blocks replayed from CL to EL during startup handshake
    handshake_replay_blocks: Gauge<u64, AtomicU64>,

    /// Number of consensus rounds that failed to decide before advancing to the next round
    consensus_round_missed: Family<RoundMissedLabel, Counter>,

    /// Call-home telemetry instruments (ADR-0008).
    telemetry: TelemetryMetrics,

    /// Terminal outcome of each startup EL pipeline-sync attempt, labelled by
    /// a low-cardinality outcome string (`synced`, `gap_below_min`,
    /// `gap_not_shrinking`, `peer_probe_timeout`, `no_peer_tip`,
    /// `forkchoice_rejected`). Fatal in-flight failures are not counted: the
    /// process exits before a scrape.
    pipeline_sync_outcome_count: Family<PipelineSyncOutcomeLabel, Counter>,

    /// Number of blocks the EL advanced via the last startup pipeline-sync run.
    pipeline_sync_blocks: Gauge<u64, AtomicU64>,

    /// Seconds a proposed block's timestamp runs ahead of local time at the
    /// moment the proposal is first observed, clamped to 0 when at or behind,
    /// labelled by proposer.
    proposed_timestamp_skew_seconds: Family<ProposerLabel, Histogram>,

    /// The block-time schedule offset `e`: a height's start minus its parent's schedule slot, in
    /// seconds. Signed; the steady state sits in `[0, target]`, and a sustained large positive
    /// value is a node pacing behind its schedule.
    block_time_schedule_offset_seconds: Gauge<f64, AtomicU64>,

    /// Internal state recording the previous validator set.
    /// Useful field to manage validators' metrics.
    /// This field is only accessible internally, and is not a metrics itself.
    previous_validator_set: RwLock<HashSet<AddressLabel>>,
}

impl Inner {
    /// Create a new `Inner` struct.
    pub fn new() -> Self {
        Self {
            block_time: Histogram::new(block_duration_buckets()),
            block_finalize_time: Histogram::new(block_duration_buckets()),
            block_build_time: Histogram::new(block_duration_buckets()),
            block_transactions_count: Histogram::new(exponential_buckets(1.0, 2.0, 15)), // 1, 2, 4, .. , 16384 txs
            block_size_bytes: Histogram::new(exponential_buckets(1000.0, 2.0, 21)), // 1KB, 2KB, 4KB, .. , 1GB
            block_gas_used: Histogram::new(exponential_buckets(1000.0, 2.0, 16)), // 1K, 2K, 4K, .. , 32M gas (fixed: was 15, now 16 buckets)
            total_transactions_count: Counter::default(),
            total_chain_bytes: Counter::default(),
            validators_count: Gauge::default(),
            validators_total_voting_power: Gauge::default(),
            validator_voting_power: Family::default(),
            previous_validator_set: RwLock::new(HashSet::new()),
            msg_process_time: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets_range(0.01, 2.0, 10))
            }),
            engine_api_time: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets_range(0.001, 2.0, 10))
            }),
            rpc_request_time: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets_range(0.001, 2.0, 16))
            }),
            app_request_full_count: Family::default(),
            app_request_skipped_count: Family::default(),
            app_request_queue_time: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets_range(0.001, 2.0, 16))
            }),
            app_request_process_time: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets_range(0.001, 2.0, 16))
            }),
            finalization_rejected: Gauge::default(),
            sync_fell_behind_count: Counter::default(),
            sync_classification: Mutex::new((SyncState::CatchingUp, 0)),
            invalid_payloads_count: Family::default(),
            clock_skew_nil_vote_count: Family::default(),
            transient_validation_errors_count: Family::default(),
            value_admission_refused_count: Family::default(),
            verdict_flip_count: Family::default(),
            binding_halt_count: Family::default(),
            pending_proposal_parts_count: Gauge::default(),
            proposal_part_stream_limit_count: Family::default(),
            http_open_connections: Family::default(),
            consensus_params: Family::default(),
            handshake_replay_blocks: Gauge::default(),
            consensus_round_missed: Family::default(),
            telemetry: TelemetryMetrics::new(),
            pipeline_sync_outcome_count: Family::default(),
            pipeline_sync_blocks: Gauge::default(),
            proposed_timestamp_skew_seconds: Family::new_with_constructor(|| {
                Histogram::new(proposed_timestamp_skew_buckets())
            }),
            block_time_schedule_offset_seconds: Gauge::default(),
        }
    }
}

fn block_duration_buckets() -> Vec<f64> {
    exponential_buckets_range(0.01, 2.0, 10)
        .chain([5.0, 10.0, 20.0, 30.0, 60.0, 120.0])
        .collect()
}

/// Buckets for the proposed-timestamp skew histogram, in seconds.
///
/// The consensus-layer skew gate (`crate::handlers::skew_gate`) nil-votes a
/// proposal whose timestamp is more than `ARC_PROPOSER_CLOCK_SKEW_THRESHOLD_SECS`
/// (30) seconds ahead of local time, so the 25..=32 range carries one-second
/// resolution to let a warn/page threshold be drawn either side of that cliff.
/// Only the ahead direction is recorded (see `observe_proposed_timestamp_skew`);
/// proposals at or behind local time fall into the `0` bucket, keeping every
/// exported value non-negative so `_sum` remains a valid counter.
fn proposed_timestamp_skew_buckets() -> Vec<f64> {
    vec![
        0.0, 1.0, 2.0, 3.0, 5.0, 10.0, 20.0, 25.0, 26.0, 27.0, 28.0, 29.0, 30.0, 31.0, 32.0, 45.0,
        60.0,
    ]
}

/// Seconds a proposal's timestamp runs *ahead* of local time, clamped to 0 when
/// it is at or behind. Clamping keeps every observation non-negative so the
/// histogram's `_sum` stays a valid counter; Unix epoch seconds are far
/// below the 2^53 f64-exactness bound, so the cast is lossless.
#[allow(clippy::cast_precision_loss)]
fn seconds_ahead(payload_timestamp: u64, now: u64) -> f64 {
    payload_timestamp.saturating_sub(now) as f64
}

impl Default for Inner {
    fn default() -> Self {
        Self::new()
    }
}

impl AppMetrics {
    /// Create a new `AppMetrics` struct.
    pub fn new() -> Self {
        let metrics = Self(Arc::new(Inner::new()));
        // Exports every source at zero before the first invalid payload.
        for source in InvalidPayloadSource::ALL {
            let _ = metrics
                .invalid_payloads_count
                .get_or_create(&InvalidPayloadSourceLabel::new(source));
        }
        metrics
    }

    /// Register the metrics with the given registry.
    pub fn register(registry: &SharedRegistry) -> Self {
        let metrics = Self::new();

        registry.with_prefix("arc_malachite_app", |registry| {
            registry.register(
                "block_time",
                "Interval between two blocks, in seconds",
                metrics.block_time.clone(),
            );

            registry.register(
                "block_finalize_time",
                "Time taken to finalize a block, in seconds",
                metrics.block_finalize_time.clone(),
            );

            registry.register(
                "block_build_time",
                "Time taken to build a block, in seconds",
                metrics.block_build_time.clone(),
            );

            registry.register(
                "block_transactions_count",
                "Number of transactions in each finalized block",
                metrics.block_transactions_count.clone(),
            );

            registry.register(
                "block_size_bytes",
                "Size of each finalized block in bytes",
                metrics.block_size_bytes.clone(),
            );

            registry.register(
                "block_gas_used",
                "Gas used in each finalized block",
                metrics.block_gas_used.clone(),
            );

            registry.register(
                "total_transactions_count",
                "Total number of transactions finalized since start",
                metrics.total_transactions_count.clone(),
            );

            registry.register(
                "total_chain_bytes",
                "Total size of all finalized blocks in bytes since start",
                metrics.total_chain_bytes.clone(),
            );

            registry.register(
                "validators_count",
                "Number of validators in the current validator set",
                metrics.validators_count.clone(),
            );

            registry.register(
                "validators_total_voting_power",
                "Total voting power of the current validator set",
                metrics.validators_total_voting_power.clone(),
            );

            registry.register(
                "validator_voting_power",
                "Voting power of each validator",
                metrics.validator_voting_power.clone(),
            );

            registry.register(
                "consensus_params",
                "Consensus parameters",
                metrics.consensus_params.clone(),
            );

            registry.register(
                "msg_process_time",
                "Time taken to process a message, in seconds",
                metrics.msg_process_time.clone(),
            );

            registry.register(
                "engine_api_time",
                "Time taken for each Engine API call, in seconds",
                metrics.engine_api_time.clone(),
            );

            registry.register(
                "rpc_request_time",
                "Time taken to serve RPC requests, in seconds",
                metrics.rpc_request_time.clone(),
            );

            registry.register(
                "app_request_full_count",
                "Number of app requests rejected because the app request channel was full",
                metrics.app_request_full_count.clone(),
            );

            registry.register(
                "app_request_skipped_count",
                "Number of app requests skipped because the caller dropped the reply before handling started",
                metrics.app_request_skipped_count.clone(),
            );

            registry.register(
                "app_request_queue_time",
                "Time an app request spends waiting before its handler starts, in seconds",
                metrics.app_request_queue_time.clone(),
            );

            registry.register(
                "app_request_process_time",
                "Time taken to process app requests, in seconds",
                metrics.app_request_process_time.clone(),
            );

            registry.register(
                "finalization_rejected",
                "1 once the execution layer rejected an already-decided block and the node halted",
                metrics.finalization_rejected.clone(),
            );

            registry.register(
                "sync_fell_behind_count",
                "Number of times the node fell behind and transitioned from InSync to CatchingUp",
                metrics.sync_fell_behind_count.clone(),
            );

            registry.register(
                "invalid_payloads_count",
                "Number of invalid payloads observed and persisted for forensics",
                metrics.invalid_payloads_count.clone(),
            );

            registry.register(
                "clock_skew_nil_vote_count",
                "Number of prevotes downgraded to nil for a too-far-future proposer timestamp, labelled by path",
                metrics.clock_skew_nil_vote_count.clone(),
            );

            registry.register(
                "verdict_flip_count",
                "Number of engine verdict flips on re-validation, labelled by direction",
                metrics.verdict_flip_count.clone(),
            );

            registry.register(
                "binding_halt_count",
                "Number of node halts caused by a payload not bound to its place in the chain, labelled by site",
                metrics.binding_halt_count.clone(),
            );

            registry.register(
                "transient_validation_errors_count",
                "Number of transient (no-verdict) payload validation errors, labelled by source",
                metrics.transient_validation_errors_count.clone(),
            );

            registry.register(
                "value_admission_refused_count",
                "Number of proposed values not validated or stored because consensus would not keep them at its per-round cap, labelled by source",
                metrics.value_admission_refused_count.clone(),
            );

            registry.register(
                "pending_proposal_parts_count",
                "Number of pending proposal parts waiting to be processed at a future height or round",
                metrics.pending_proposal_parts_count.clone(),
            );

            registry.register(
                "proposal_part_stream_limit_count",
                "Proposal-part stream limit events, labelled by reason. per_peer_evict, global_evict, and age_evict count streams; beyond_window counts parts above the pending-proposal window",
                metrics.proposal_part_stream_limit_count.clone(),
            );

            registry.register(
                "http_open_connections",
                "Number of accepted connections each consensus-layer HTTP server currently holds, labelled by server; equal to the connection limit while the server is saturated",
                metrics.http_open_connections.clone(),
            );

            registry.register(
                "handshake_replay_blocks",
                "Number of blocks replayed from CL to EL during startup handshake",
                metrics.handshake_replay_blocks.clone(),
            );

            registry.register(
                "consensus_round_missed",
                "Number of consensus rounds that failed to decide before advancing to the next round",
                metrics.consensus_round_missed.clone(),
            );

            metrics.telemetry.register(registry);

            registry.register(
                "pipeline_sync_outcome_count",
                "Terminal outcome of each startup EL pipeline-sync attempt, labelled by outcome",
                metrics.pipeline_sync_outcome_count.clone(),
            );

            registry.register(
                "pipeline_sync_blocks",
                "Number of blocks the EL advanced via the last startup pipeline-sync run",
                metrics.pipeline_sync_blocks.clone(),
            );

            registry.register(
                "proposed_timestamp_skew_seconds",
                "Seconds a proposed block's timestamp runs ahead of local time when the proposal is first observed (clamped to 0 when at or behind), labelled by proposer",
                metrics.proposed_timestamp_skew_seconds.clone(),
            );

            registry.register(
                "block_time_schedule_offset_seconds",
                "A height's start minus its parent's schedule slot in seconds (the pacing offset e); steady state 0..target, a sustained large positive value means the node is pacing behind its schedule",
                metrics.block_time_schedule_offset_seconds.clone(),
            );

            // Register version info as a separate Info metric
            let version_info = Info::new(VersionInfoLabel {
                version: arc_version::SHORT_VERSION,
                git_commit: arc_version::GIT_COMMIT_HASH,
            });
            registry.register(
                "version", // NOTE: The Prometheus exporter will add an `_info` suffix automatically
                "Version information for the consensus layer",
                version_info,
            );

        });

        metrics
    }

    /// Observe the time between two blocks, in seconds.
    pub fn observe_block_time(&self, seconds: f64) {
        self.block_time.observe(seconds);
    }

    /// Observe the time taken to finalize a block, in seconds.
    pub fn observe_block_finalize_time(&self, seconds: f64) {
        self.block_finalize_time.observe(seconds);
    }

    /// Observe the time taken to build a block, in seconds.
    pub fn observe_block_build_time(&self, seconds: f64) {
        self.block_build_time.observe(seconds);
    }

    /// Observe the number of transactions in a finalized block.
    pub fn observe_block_transactions_count(&self, count: u64) {
        self.block_transactions_count.observe(count as f64);
    }

    /// Observe the size of a finalized block in bytes.
    pub fn observe_block_size_bytes(&self, size: u64) {
        self.block_size_bytes.observe(size as f64);
    }

    /// Observe the gas used in a finalized block.
    pub fn observe_block_gas_used(&self, gas: u64) {
        self.block_gas_used.observe(gas as f64);
    }

    /// Increment the total number of transactions finalized.
    pub fn inc_total_transactions_count(&self, count: u64) {
        self.total_transactions_count.inc_by(count);
    }

    /// Increment the total size of all finalized blocks in bytes.
    pub fn inc_total_chain_bytes(&self, size: u64) {
        self.total_chain_bytes.inc_by(size);
    }

    /// Update metrics related to the active validator set.
    pub fn update_validator_set(&self, validator_set: &ValidatorSet) {
        self.validators_count.set(validator_set.len() as i64);

        self.validators_total_voting_power
            .set(validator_set.total_voting_power() as i64);

        // Update the voting power of the current validator set
        let mut current_validators = HashSet::new();
        for validator in validator_set.iter() {
            let label = AddressLabel::new(validator.address);

            current_validators.insert(label);

            self.validator_voting_power
                .get_or_create(&label)
                .set(validator.voting_power as i64);
        }

        // Set the validator power of validators that are no longer in the validator
        // set to 0.
        let mut prev_validators = self
            .previous_validator_set
            .write()
            .expect("lock poisoning is unrecoverable");
        for removed_validator in prev_validators.difference(&current_validators) {
            self.validator_voting_power
                .get_or_create(removed_validator)
                .set(0);
        }

        *prev_validators = current_validators;
    }

    /// Update consensus parameters
    pub fn update_consensus_params(&self, p: &ConsensusParams) {
        let data = [
            ("timeout_propose", p.timeouts().propose),
            ("timeout_propose_delta", p.timeouts().propose_delta),
            ("timeout_prevote", p.timeouts().prevote),
            ("timeout_prevote_delta", p.timeouts().prevote_delta),
            ("timeout_precommit", p.timeouts().precommit),
            ("timeout_precommit_delta", p.timeouts().precommit_delta),
            ("timeout_rebroadcast", p.timeouts().rebroadcast),
            ("timeout_max", p.timeouts().max_timeout),
            (
                "target_block_time",
                p.target_block_time().unwrap_or_default(),
            ),
        ];

        for (param, duration) in data.iter() {
            self.consensus_params
                .get_or_create(&ConsensusParamsLabel { param })
                .set(duration.as_secs_f64());
        }
    }

    /// Start a timer for processing a message.
    ///
    /// The returned guard will record the time taken to process the message when dropped.
    #[must_use]
    pub fn start_msg_process_timer(&self, msg: &'static str) -> MetricsGuard {
        MetricsGuard::new(self.clone(), msg, |metrics, msg, elapsed| {
            metrics
                .msg_process_time
                .get_or_create(&ProcessMsgLabel::new(msg))
                .observe(elapsed.as_secs_f64());
        })
    }

    /// Start a timer for an Engine API call.
    ///
    /// The returned guard will record the time taken for the API call when dropped.
    #[must_use]
    pub fn start_engine_api_timer(&self, api: &'static str) -> MetricsGuard {
        MetricsGuard::new(self.clone(), api, |metrics, api, elapsed| {
            metrics
                .engine_api_time
                .get_or_create(&EngineApiLabel::new(api))
                .observe(elapsed.as_secs_f64());
        })
    }

    /// Start a timer for an RPC request.
    ///
    /// The returned guard will record the time taken for the request when dropped.
    #[must_use]
    pub fn start_rpc_request_timer(&self, endpoint: &'static str) -> MetricsGuard {
        MetricsGuard::new(self.clone(), endpoint, |metrics, endpoint, elapsed| {
            metrics
                .rpc_request_time
                .get_or_create(&RpcEndpointLabel::new(endpoint))
                .observe(elapsed.as_secs_f64());
        })
    }

    /// Increment the number of app requests rejected by a full app request channel.
    pub fn inc_app_request_full_count(&self, request: &'static str) {
        self.app_request_full_count
            .get_or_create(&AppRequestLabel::new(request))
            .inc();
    }

    /// Number of full-channel rejections recorded for a request label.
    #[cfg(test)]
    pub fn get_app_request_full_count(&self, request: &'static str) -> u64 {
        self.app_request_full_count
            .get_or_create(&AppRequestLabel::new(request))
            .get()
    }

    /// Increment the number of app requests skipped because the caller dropped
    /// the reply before handling started.
    pub fn inc_app_request_skipped_count(&self, request: &'static str) {
        self.app_request_skipped_count
            .get_or_create(&AppRequestLabel::new(request))
            .inc();
    }

    /// Observe the time an app request spent waiting before its handler started.
    pub fn observe_app_request_queue_time(&self, request: &'static str, seconds: f64) {
        self.app_request_queue_time
            .get_or_create(&AppRequestLabel::new(request))
            .observe(seconds);
    }

    /// Start a timer for app request processing.
    ///
    /// The returned guard will record processing time when dropped.
    #[must_use]
    pub fn start_app_request_process_timer(&self, request: &'static str) -> MetricsGuard {
        MetricsGuard::new(self.clone(), request, |metrics, request, elapsed| {
            metrics
                .app_request_process_time
                .get_or_create(&AppRequestLabel::new(request))
                .observe(elapsed.as_secs_f64());
        })
    }

    /// Record that the execution layer rejected an already-decided block.
    ///
    /// Only the rejection is published, because it is the only finalization
    /// failure the node survives: it halts, so the value stays scrapeable. The
    /// other classes exit the process within milliseconds of failing, long
    /// before any scrape, and are observed through the restart they cause.
    pub fn set_finalization_rejected(&self) {
        self.finalization_rejected.set(1);
    }

    #[cfg(test)]
    pub fn get_finalization_rejected(&self) -> i64 {
        self.finalization_rejected.get()
    }

    /// Increment the number of times the node fell behind (transitioned from InSync to CatchingUp)
    pub fn inc_sync_fell_behind_count(&self) {
        self.sync_fell_behind_count.inc();
    }

    /// Record a sync classification and count an `InSync` to `CatchingUp` transition once.
    ///
    /// Record one classification per decided block. Status and `/ready` must not call this.
    ///
    /// `block_timestamp` is the block the classification was computed from.
    /// `None` means no decided block yet. A classification from an older block
    /// is ignored so an out-of-order observe cannot reverse a newer record.
    pub fn observe_sync_classification(
        &self,
        classification: SyncState,
        block_timestamp: Option<u64>,
    ) {
        let timestamp = block_timestamp.unwrap_or(0);
        let mut recorded = self
            .sync_classification
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (previous, previous_timestamp) = *recorded;
        if timestamp < previous_timestamp
            || (timestamp == previous_timestamp && classification == previous)
        {
            return;
        }
        *recorded = (classification, timestamp);
        let fell_behind = SyncState::fell_behind(previous, classification);
        drop(recorded);
        if fell_behind {
            tracing::debug!("Node fell behind: transitioned from InSync to CatchingUp");
            self.inc_sync_fell_behind_count();
        }
    }

    /// Times the node has fallen behind. Test-only read of the counter.
    #[cfg(test)]
    pub fn sync_fell_behind_count(&self) -> u64 {
        self.sync_fell_behind_count.get()
    }

    /// Increment the invalid-payload counter for the given source.
    pub fn inc_invalid_payloads_count(&self, source: InvalidPayloadSource) {
        self.invalid_payloads_count
            .get_or_create(&InvalidPayloadSourceLabel::new(source))
            .inc();
    }

    /// Total number of invalid payloads across all sources.
    #[cfg(test)]
    pub fn get_invalid_payloads_count(&self) -> u64 {
        InvalidPayloadSource::ALL
            .iter()
            .map(|source| self.get_invalid_payloads_count_by_source(*source))
            .sum()
    }

    /// Number of invalid payloads recorded for a specific source.
    #[cfg(test)]
    pub fn get_invalid_payloads_count_by_source(&self, source: InvalidPayloadSource) -> u64 {
        self.invalid_payloads_count
            .get_or_create(&InvalidPayloadSourceLabel::new(source))
            .get()
    }

    /// Increment the clock-skew nil-vote counter for the given path.
    pub fn inc_clock_skew_nil_vote_count(&self, source: SkewNilVoteSource) {
        self.clock_skew_nil_vote_count
            .get_or_create(&SkewNilVoteSourceLabel::new(source))
            .inc();
    }

    /// Number of clock-skew nil-votes recorded for a specific path.
    #[cfg(test)]
    pub fn get_clock_skew_nil_vote_count_by_source(&self, source: SkewNilVoteSource) -> u64 {
        self.clock_skew_nil_vote_count
            .get_or_create(&SkewNilVoteSourceLabel::new(source))
            .get()
    }

    /// Call-home telemetry instruments (ADR-0008).
    pub(crate) fn telemetry(&self) -> &TelemetryMetrics {
        &self.0.telemetry
    }

    /// Increment the transient-validation-error counter for the given source.
    pub fn inc_transient_validation_errors_count(&self, source: TransientValidationSource) {
        self.transient_validation_errors_count
            .get_or_create(&TransientValidationSourceLabel::new(source))
            .inc();
    }

    /// Total number of transient validation errors across all sources.
    #[cfg(test)]
    pub fn get_transient_validation_errors_count(&self) -> u64 {
        TransientValidationSource::ALL
            .iter()
            .map(|source| self.get_transient_validation_errors_count_by_source(*source))
            .sum()
    }

    /// Number of transient validation errors recorded for a specific source.
    #[cfg(test)]
    pub fn get_transient_validation_errors_count_by_source(
        &self,
        source: TransientValidationSource,
    ) -> u64 {
        self.transient_validation_errors_count
            .get_or_create(&TransientValidationSourceLabel::new(source))
            .get()
    }

    /// Increment the value-admission refusal counter for the given source.
    pub fn inc_value_admission_refused_count(&self, source: ValueAdmissionRefusalSource) {
        self.value_admission_refused_count
            .get_or_create(&ValueAdmissionRefusalSourceLabel::new(source))
            .inc();
    }

    /// Number of value-admission refusals recorded for a specific source.
    #[cfg(test)]
    pub fn get_value_admission_refused_count(&self, source: ValueAdmissionRefusalSource) -> u64 {
        self.value_admission_refused_count
            .get_or_create(&ValueAdmissionRefusalSourceLabel::new(source))
            .get()
    }

    /// Increment the verdict-flip counter for the given direction.
    pub fn inc_verdict_flip_count(&self, flip: VerdictFlip) {
        self.verdict_flip_count
            .get_or_create(&VerdictFlipLabel::new(flip))
            .inc();
    }

    /// Number of verdict flips recorded for a specific direction.
    #[cfg(test)]
    pub fn get_verdict_flip_count(&self, flip: VerdictFlip) -> u64 {
        self.verdict_flip_count
            .get_or_create(&VerdictFlipLabel::new(flip))
            .get()
    }

    /// Increment the binding-halt counter for the path that found the break.
    pub fn inc_binding_halt_count(&self, site: BindingHaltSite) {
        self.binding_halt_count
            .get_or_create(&BindingHaltLabel::new(site))
            .inc();
    }

    /// Number of binding halts recorded at a specific site.
    #[cfg(test)]
    pub fn get_binding_halt_count(&self, site: BindingHaltSite) -> u64 {
        self.binding_halt_count
            .get_or_create(&BindingHaltLabel::new(site))
            .get()
    }

    /// Observe the number of pending proposal parts
    pub fn observe_pending_proposal_parts_count(&self, count: usize) {
        self.pending_proposal_parts_count.set(count as i64);
    }

    /// Record stream-limit events drained from the proposal-part stream map.
    pub fn observe_proposal_part_stream_limits(&self, events: StreamLimitEvents) {
        for reason in StreamLimitReason::ALL {
            let n = events.count(reason);
            if n > 0 {
                self.proposal_part_stream_limit_count
                    .get_or_create(&ProposalPartStreamLimitLabel::new(reason.as_str()))
                    .inc_by(n);
            }
        }
    }

    /// Test helper: value of `proposal_part_stream_limit_count` for `reason`.
    #[cfg(test)]
    pub fn get_proposal_part_stream_limit_count(&self, reason: StreamLimitReason) -> u64 {
        self.proposal_part_stream_limit_count
            .get_or_create(&ProposalPartStreamLimitLabel::new(reason.as_str()))
            .get()
    }

    /// Gauge of the accepted connections `server` currently holds.
    pub fn http_open_connections(&self, server: HttpServer) -> Gauge {
        self.http_open_connections
            .get_or_create(&HttpServerLabel::new(server))
            .clone()
    }

    /// Set the number of blocks replayed during the startup handshake.
    pub fn set_handshake_replay_blocks(&self, count: u64) {
        self.handshake_replay_blocks.set(count);
    }

    /// Get the number of blocks replayed during the startup handshake.
    #[cfg(test)]
    pub fn get_handshake_replay_blocks(&self) -> u64 {
        self.handshake_replay_blocks.get()
    }

    /// Record that a consensus round failed to decide before advancing.
    pub fn inc_consensus_round_missed(&self, proposer: Address) {
        self.consensus_round_missed
            .get_or_create(&RoundMissedLabel::new(proposer))
            .inc();
    }

    /// Total number of missed consensus rounds since start.
    #[cfg(test)]
    pub fn get_consensus_round_missed_count(&self, proposer: Address) -> u64 {
        self.consensus_round_missed
            .get_or_create(&RoundMissedLabel::new(proposer))
            .get()
    }

    /// Record the terminal outcome of a startup EL pipeline-sync attempt.
    ///
    /// `outcome` is a low-cardinality, stable string: `synced` on success, or a
    /// skip reason such as `gap_below_min`, `gap_not_shrinking`, `peer_probe_timeout`,
    /// `no_peer_tip`, or `forkchoice_rejected`. Every recorded value means the node is still
    /// running. A drive that fails after the EL accepted the forkchoice, or
    /// after the forkchoice call never returned a status, is not counted: the
    /// process exits before a scrape, so alert on the error log.
    pub fn inc_pipeline_sync_outcome(&self, outcome: &'static str) {
        self.pipeline_sync_outcome_count
            .get_or_create(&PipelineSyncOutcomeLabel { outcome })
            .inc();
    }

    /// Number of pipeline-sync attempts recorded for a specific outcome.
    #[cfg(test)]
    pub fn get_pipeline_sync_outcome_count(&self, outcome: &'static str) -> u64 {
        self.pipeline_sync_outcome_count
            .get_or_create(&PipelineSyncOutcomeLabel { outcome })
            .get()
    }

    /// Set the number of blocks the EL advanced via the last pipeline-sync run.
    pub fn set_pipeline_sync_blocks(&self, count: u64) {
        self.pipeline_sync_blocks.set(count);
    }

    /// Get the number of blocks the EL advanced via the last pipeline-sync run.
    #[cfg(test)]
    pub fn get_pipeline_sync_blocks(&self) -> u64 {
        self.pipeline_sync_blocks.get()
    }

    /// Set the block-time schedule offset `e` (a height's start minus its parent's slot), in seconds.
    pub fn set_block_time_schedule_offset_seconds(&self, offset_seconds: f64) {
        self.block_time_schedule_offset_seconds.set(offset_seconds);
    }

    /// Get the block-time schedule offset `e`, in seconds.
    #[cfg(test)]
    pub fn get_block_time_schedule_offset_seconds(&self) -> f64 {
        self.block_time_schedule_offset_seconds.get()
    }

    /// Observe how far a proposed block's timestamp runs *ahead* of local time,
    /// at the moment the proposal is first observed.
    ///
    /// `payload_timestamp` and `now` are both Unix epoch seconds; the recorded
    /// value is `max(0, payload_timestamp - now)`, so a proposer at or behind
    /// local time records 0. Beyond `ARC_PROPOSER_CLOCK_SKEW_THRESHOLD_SECS`
    /// (30s) ahead the consensus-layer skew gate nil-votes the proposal.
    ///
    /// Only call this where a proposal is *first* seen. Re-observing a stored
    /// block (sync ingestion, undecided-block re-validation) measures how long
    /// the block has been held rather than the proposer's clock, and would
    /// double-count proposals already recorded here.
    pub fn observe_proposed_timestamp_skew(
        &self,
        proposer: Address,
        payload_timestamp: u64,
        now: u64,
    ) {
        self.proposed_timestamp_skew_seconds
            .get_or_create(&ProposerLabel::new(proposer))
            .observe(seconds_ahead(payload_timestamp, now));
    }

    /// Renders just the RPC request-time histogram as Prometheus text.
    ///
    /// `Histogram` exposes no getter, so tests assert against the exported
    /// representation — `_count` and the `endpoint` label.
    #[cfg(test)]
    pub fn encode_rpc_request_time(&self) -> String {
        use prometheus_client::encoding::text::encode;
        use prometheus_client::registry::Registry;

        let mut registry = Registry::default();
        registry.register(
            "arc_malachite_app_rpc_request_time",
            "Time taken to serve RPC requests, in seconds",
            self.rpc_request_time.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).expect("encoding into a String cannot fail");
        buf
    }

    /// Renders the app-request queue and process histograms as Prometheus text.
    #[cfg(test)]
    pub fn encode_app_request_times(&self) -> String {
        use prometheus_client::encoding::text::encode;
        use prometheus_client::registry::Registry;

        let mut registry = Registry::default();
        registry.register(
            "arc_malachite_app_app_request_queue_time",
            "Time app requests spend waiting in the app request channel, in seconds",
            self.app_request_queue_time.clone(),
        );
        registry.register(
            "arc_malachite_app_app_request_process_time",
            "Time taken to process app requests, in seconds",
            self.app_request_process_time.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).expect("encoding into a String cannot fail");
        buf
    }

    /// Renders just the proposed-timestamp skew histogram as Prometheus text.
    ///
    /// `Histogram` exposes no getter, so tests assert against the exported
    /// representation — bucket counts, `_count`, and the `proposer` label.
    #[cfg(test)]
    pub fn encode_proposed_timestamp_skew(&self) -> String {
        use prometheus_client::encoding::text::encode;
        use prometheus_client::registry::Registry;

        let mut registry = Registry::default();
        registry.register(
            "arc_malachite_app_proposed_timestamp_skew_seconds",
            "Seconds a proposed block's timestamp runs ahead of local time (clamped to 0 when at or behind)",
            self.proposed_timestamp_skew_seconds.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).expect("encoding into a String cannot fail");
        buf
    }

    /// Whether any proposed-timestamp skew observation has been recorded.
    ///
    /// A `Family` only materialises a series once a label set is observed, so an
    /// untouched histogram encodes with no sample lines at all.
    #[cfg(test)]
    pub fn has_proposed_timestamp_skew_observations(&self) -> bool {
        self.encode_proposed_timestamp_skew().contains("_bucket{")
    }

    /// Whether any app-request queue-time observation has been recorded for `request`.
    ///
    /// A `Family` only materialises a series once a label set is observed.
    #[cfg(test)]
    pub fn has_app_request_queue_time_observation(&self, request: &str) -> bool {
        use prometheus_client::encoding::text::encode;
        use prometheus_client::registry::Registry;

        let mut registry = Registry::default();
        registry.register(
            "app_request_queue_time",
            "Time an app request spends waiting before its handler starts, in seconds",
            self.app_request_queue_time.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).expect("encoding into a String cannot fail");
        buf.contains(&format!("request=\"{request}\""))
    }

    /// How many times `request` was skipped before handling started.
    #[cfg(test)]
    pub fn app_request_skipped_count(&self, request: &'static str) -> u64 {
        self.app_request_skipped_count
            .get_or_create(&AppRequestLabel::new(request))
            .get()
    }
}

impl Default for AppMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// This wrapper allows us to derive `AsLabelValue` for any type without running into Rust orphan rules.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct AsLabelValue<T>(T);

impl EncodeLabelValue for AsLabelValue<Address> {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        // Preserve legacy uppercase-no-prefix format for Prometheus label continuity
        for byte in self.0.into_inner() {
            encoder.write_fmt(format_args!("{byte:02X}"))?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct AddressLabel {
    address: AsLabelValue<Address>,
}

impl AddressLabel {
    fn new(address: Address) -> Self {
        Self {
            address: AsLabelValue(address),
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RoundMissedLabel {
    proposer: AsLabelValue<Address>,
}

impl RoundMissedLabel {
    fn new(proposer: Address) -> Self {
        Self {
            proposer: AsLabelValue(proposer),
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ProposerLabel {
    proposer: AsLabelValue<Address>,
}

impl ProposerLabel {
    fn new(proposer: Address) -> Self {
        Self {
            proposer: AsLabelValue(proposer),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ProcessMsgLabel {
    msg: &'static str,
}

impl ProcessMsgLabel {
    fn new(msg: &'static str) -> Self {
        Self { msg }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct EngineApiLabel {
    api: &'static str,
}

impl EngineApiLabel {
    fn new(api: &'static str) -> Self {
        Self { api }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RpcEndpointLabel {
    endpoint: &'static str,
}

impl RpcEndpointLabel {
    fn new(endpoint: &'static str) -> Self {
        Self { endpoint }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct AppRequestLabel {
    request: &'static str,
}

impl AppRequestLabel {
    fn new(request: &'static str) -> Self {
        Self { request }
    }
}

/// Consensus-layer HTTP server, used to label its connection gauge.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum HttpServer {
    /// The REST API.
    Rpc,
    /// The metrics endpoint.
    Metrics,
}

impl HttpServer {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Rpc => "rpc",
            Self::Metrics => "metrics",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HttpServerLabel {
    server: &'static str,
}

impl HttpServerLabel {
    fn new(server: HttpServer) -> Self {
        Self {
            server: server.as_str(),
        }
    }
}

/// Source of an invalid-payload record, used to label the counter.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum InvalidPayloadSource {
    /// Execution engine rejected the payload.
    EngineReject,
    /// Assembling a block from proposal parts failed (malformed parts or SSZ
    /// decode error on the concatenated data).
    AssemblyFailure,
    /// SSZ decode of a value received via sync failed.
    SyncDecode,
    /// The payload block number is not the consensus height. This is a property
    /// of the payload alone, so the sender is answerable for it.
    PayloadHeight,
    /// The payload does not extend the block finalized at the previous height.
    /// This one compares the payload against local state, so it also rises when
    /// this node's view of that height is the one that is wrong.
    PayloadParent,
    /// The proposer a V1 payload commits to is not the round's proposer. This is
    /// a property of the payload alone, so the sender is answerable for it.
    PayloadProposer,
}

impl InvalidPayloadSource {
    pub(super) const ALL: [InvalidPayloadSource; 6] = [
        Self::EngineReject,
        Self::AssemblyFailure,
        Self::SyncDecode,
        Self::PayloadHeight,
        Self::PayloadParent,
        Self::PayloadProposer,
    ];

    fn as_str(&self) -> &'static str {
        match self {
            Self::EngineReject => "engine_reject",
            Self::AssemblyFailure => "assembly_failure",
            Self::SyncDecode => "sync_decode",
            Self::PayloadHeight => "payload_height",
            Self::PayloadParent => "payload_parent",
            Self::PayloadProposer => "payload_proposer",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct InvalidPayloadSourceLabel {
    source: &'static str,
}

impl InvalidPayloadSourceLabel {
    fn new(source: InvalidPayloadSource) -> Self {
        Self {
            source: source.as_str(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ProposalPartStreamLimitLabel {
    reason: &'static str,
}

impl ProposalPartStreamLimitLabel {
    fn new(reason: &'static str) -> Self {
        Self { reason }
    }
}

/// The path on which a clock-skew nil-vote was recorded, used to label the
/// counter so isolated local drift can be told apart from a broader problem.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum SkewNilVoteSource {
    /// A proposal that arrived live for the current round.
    ReceivedProposal,
    /// A proposal whose parts were buffered and re-offered at round start.
    StartedRound,
}

impl SkewNilVoteSource {
    fn as_str(&self) -> &'static str {
        match self {
            Self::ReceivedProposal => "received_proposal_part",
            Self::StartedRound => "started_round",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct SkewNilVoteSourceLabel {
    path: &'static str,
}

impl SkewNilVoteSourceLabel {
    fn new(source: SkewNilVoteSource) -> Self {
        Self {
            path: source.as_str(),
        }
    }
}

/// Direction of an engine verdict flip observed on re-validation, used to label
/// the counter.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum VerdictFlip {
    /// Stored `Valid` re-validated to `Invalid` — a chain anomaly.
    ValidToInvalid,
    /// Stored `Invalid` re-validated to `Valid` — permitted.
    InvalidToValid,
}

impl VerdictFlip {
    fn as_str(&self) -> &'static str {
        match self {
            Self::ValidToInvalid => "valid_to_invalid",
            Self::InvalidToValid => "invalid_to_valid",
        }
    }
}

/// Path that found a payload not bound to its place in the chain and stopped the
/// node, used to label the counter.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum BindingHaltSite {
    /// A decided payload, found before it could be finalized.
    Decided,
    /// A block this node built for an earlier attempt at the same height.
    ReusedBlock,
    /// The node's own previous block, which is not the predecessor of the height
    /// it is about to propose at.
    PreviousBlock,
    /// A stored payload the handshake replays to bring the execution client
    /// forward. This one stops the node at startup, and the process aborts within
    /// milliseconds. A scrape usually misses it, so an absent `replay` count is no
    /// evidence either way: go to the startup logs.
    Replay,
}

impl BindingHaltSite {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Decided => "decided",
            Self::ReusedBlock => "reused_block",
            Self::PreviousBlock => "previous_block",
            Self::Replay => "replay",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct BindingHaltLabel {
    site: &'static str,
}

impl BindingHaltLabel {
    fn new(site: BindingHaltSite) -> Self {
        Self {
            site: site.as_str(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct VerdictFlipLabel {
    direction: &'static str,
}

impl VerdictFlipLabel {
    fn new(flip: VerdictFlip) -> Self {
        Self {
            direction: flip.as_str(),
        }
    }
}

/// Handler path that produced a transient (no-verdict) validation error, used
/// to label the counter.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum TransientValidationSource {
    /// Validating freshly assembled proposal parts when a round starts.
    StartedRoundPending,
    /// Re-validating already-stored undecided blocks when a round starts.
    StartedRoundRevalidation,
}

impl TransientValidationSource {
    #[cfg(test)]
    pub(super) const ALL: [TransientValidationSource; 2] =
        [Self::StartedRoundPending, Self::StartedRoundRevalidation];

    fn as_str(&self) -> &'static str {
        match self {
            Self::StartedRoundPending => "started_round_pending",
            Self::StartedRoundRevalidation => "started_round_revalidation",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct TransientValidationSourceLabel {
    source: &'static str,
}

impl TransientValidationSourceLabel {
    fn new(source: TransientValidationSource) -> Self {
        Self {
            source: source.as_str(),
        }
    }
}

/// Handler path that skipped a proposed value consensus would not keep, used to
/// label the counter.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum ValueAdmissionRefusalSource {
    /// A value assembled from proposal parts received for the current round.
    ReceivedProposalPart,
    /// A value assembled from pending proposal parts when its round starts.
    StartedRoundPending,
}

impl ValueAdmissionRefusalSource {
    fn as_str(&self) -> &'static str {
        match self {
            Self::ReceivedProposalPart => "received_proposal_part",
            Self::StartedRoundPending => "started_round_pending",
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ValueAdmissionRefusalSourceLabel {
    source: &'static str,
}

impl ValueAdmissionRefusalSourceLabel {
    fn new(source: ValueAdmissionRefusalSource) -> Self {
        Self {
            source: source.as_str(),
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PipelineSyncOutcomeLabel {
    outcome: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct VersionInfoLabel {
    pub version: &'static str,
    pub git_commit: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ConsensusParamsLabel {
    pub param: &'static str,
}

pub struct MetricsGuard {
    inner: AppMetrics,
    label: &'static str,
    callback: fn(&AppMetrics, &'static str, Duration),
    start_time: Instant,
}

impl MetricsGuard {
    fn new(
        inner: AppMetrics,
        label: &'static str,
        callback: fn(&AppMetrics, &'static str, Duration),
    ) -> Self {
        Self {
            inner,
            label,
            callback,
            start_time: Instant::now(),
        }
    }
}

impl Drop for MetricsGuard {
    fn drop(&mut self) {
        let elapsed = self.start_time.elapsed();

        (self.callback)(&self.inner, self.label, elapsed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use malachitebft_core_types::LinearTimeouts;
    use prometheus_client::encoding::text::encode;
    use prometheus_client::metrics::gauge::Gauge;
    use prometheus_client::registry::Registry;

    /// The health checks parse this series out of raw exposition text, matching
    /// on the bare metric name. Pin the rendering they depend on: a gauge takes
    /// no `_total` suffix, and an integer gauge renders as `1`, not `1.0`.
    #[test]
    fn finalization_rejected_renders_as_an_unsuffixed_integer() {
        let metrics = AppMetrics::new();
        metrics.set_finalization_rejected();

        let mut registry = Registry::default();
        registry.register(
            "arc_malachite_app_finalization_rejected",
            "1 once the execution layer rejected an already-decided block and the node halted",
            metrics.finalization_rejected.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).unwrap();

        assert!(
            buf.contains("\narc_malachite_app_finalization_rejected 1\n"),
            "expected an unsuffixed integer gauge line: {buf}"
        );
    }

    #[test]
    fn update_consensus_params_exports_timeout_max() {
        let metrics = AppMetrics::new();
        let params = ConsensusParams::new(
            Some(Duration::from_secs(1)),
            LinearTimeouts {
                max_timeout: Duration::from_secs(42),
                ..LinearTimeouts::default()
            },
        );

        metrics.update_consensus_params(&params);

        let mut registry = Registry::default();
        registry.register(
            "arc_malachite_app_consensus_params",
            "Consensus parameters",
            metrics.consensus_params.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).unwrap();

        assert!(
            buf.contains("param=\"timeout_max\""),
            "expected timeout_max param label: {buf}"
        );
        assert!(
            buf.contains("param=\"timeout_max\"} 42.0\n"),
            "expected timeout_max gauge value 42.0: {buf}"
        );
        assert!(
            buf.contains("param=\"timeout_propose\""),
            "expected existing timeout_propose param to remain exported: {buf}"
        );
    }

    #[test]
    fn test_address_label_preserves_legacy_format() {
        let address = Address::new([
            0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC,
        ]);

        let mut registry = Registry::default();
        let family = prometheus_client::metrics::family::Family::<AddressLabel, Gauge>::default();
        registry.register("test_metric", "test", family.clone());

        family.get_or_create(&AddressLabel::new(address)).set(1);

        let mut buf = String::new();
        encode(&mut buf, &registry).unwrap();

        // Prometheus labels must use legacy uppercase-no-prefix format, quoted
        assert!(
            buf.contains("\"123456789ABCDEF0112233445566778899AABBCC\""),
            "Expected uppercase-no-prefix address in metrics, got: {buf}"
        );
        // No 0x prefix anywhere in the output
        assert!(
            !buf.contains("0x"),
            "Metrics should not contain 0x prefix: {buf}"
        );
    }

    #[test]
    fn http_open_connections_exports_one_series_per_server() {
        let metrics = AppMetrics::new();

        let rpc = metrics.http_open_connections(HttpServer::Rpc);
        rpc.inc();
        rpc.inc();
        metrics.http_open_connections(HttpServer::Metrics).inc();

        let mut registry = Registry::default();
        registry.register(
            "arc_malachite_app_http_open_connections",
            "test",
            metrics.http_open_connections.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).unwrap();

        assert!(
            buf.contains("{server=\"rpc\"} 2\n"),
            "expected rpc series at 2: {buf}"
        );
        assert!(
            buf.contains("{server=\"metrics\"} 1\n"),
            "expected metrics series at 1: {buf}"
        );
    }

    #[test]
    fn test_consensus_round_missed_counter() {
        let metrics = AppMetrics::new();
        let proposer = Address::new([0xAA; 20]);

        metrics.inc_consensus_round_missed(proposer);
        metrics.inc_consensus_round_missed(proposer);
        metrics.inc_consensus_round_missed(proposer);

        assert_eq!(metrics.get_consensus_round_missed_count(proposer), 3);
    }

    #[test]
    fn pipeline_sync_outcome_count_increments_per_outcome() {
        let metrics = AppMetrics::new();

        metrics.inc_pipeline_sync_outcome("synced");
        metrics.inc_pipeline_sync_outcome("gap_below_min");
        metrics.inc_pipeline_sync_outcome("gap_below_min");

        assert_eq!(metrics.get_pipeline_sync_outcome_count("synced"), 1);
        assert_eq!(metrics.get_pipeline_sync_outcome_count("gap_below_min"), 2);
        // Unseen outcomes report zero.
        assert_eq!(metrics.get_pipeline_sync_outcome_count("no_peer_tip"), 0);
    }

    #[test]
    fn pipeline_sync_blocks_gauge_records_last_run() {
        let metrics = AppMetrics::new();

        metrics.set_pipeline_sync_blocks(512);
        assert_eq!(metrics.get_pipeline_sync_blocks(), 512);

        // Gauge reflects only the most recent run.
        metrics.set_pipeline_sync_blocks(0);
        assert_eq!(metrics.get_pipeline_sync_blocks(), 0);
    }

    #[test]
    fn block_time_schedule_offset_gauge_records_signed_offset() {
        let metrics = AppMetrics::new();

        metrics.set_block_time_schedule_offset_seconds(-0.120);
        assert_eq!(
            metrics.get_block_time_schedule_offset_seconds().to_bits(),
            (-0.120_f64).to_bits()
        );

        metrics.set_block_time_schedule_offset_seconds(0.300);
        assert_eq!(
            metrics.get_block_time_schedule_offset_seconds().to_bits(),
            0.300_f64.to_bits()
        );
    }

    #[test]
    fn invalid_payloads_count_exports_every_source_at_zero() {
        let metrics = AppMetrics::new();

        let mut registry = Registry::default();
        registry.register(
            "arc_malachite_app_invalid_payloads_count",
            "Number of invalid payloads observed and persisted for forensics",
            metrics.invalid_payloads_count.clone(),
        );

        let mut buf = String::new();
        encode(&mut buf, &registry).unwrap();

        assert!(
            buf.contains("# TYPE arc_malachite_app_invalid_payloads_count counter\n"),
            "expected the counter family to be exported: {buf}"
        );
        for source in InvalidPayloadSource::ALL {
            let line = format!(
                "arc_malachite_app_invalid_payloads_count_total{{source=\"{}\"}} 0\n",
                source.as_str()
            );
            assert!(buf.contains(&line), "expected {line:?} in: {buf}");
        }
    }

    #[test]
    fn transient_validation_errors_count_registers_and_increments_per_source() {
        let registry = SharedRegistry::global().with_moniker("transient_validation_errors_test");
        let metrics = AppMetrics::register(&registry);

        metrics
            .inc_transient_validation_errors_count(TransientValidationSource::StartedRoundPending);
        metrics
            .inc_transient_validation_errors_count(TransientValidationSource::StartedRoundPending);
        metrics.inc_transient_validation_errors_count(
            TransientValidationSource::StartedRoundRevalidation,
        );

        assert_eq!(
            metrics.get_transient_validation_errors_count_by_source(
                TransientValidationSource::StartedRoundPending
            ),
            2,
        );
        assert_eq!(
            metrics.get_transient_validation_errors_count_by_source(
                TransientValidationSource::StartedRoundRevalidation
            ),
            1,
        );
        assert_eq!(metrics.get_transient_validation_errors_count(), 3);
    }

    /// Cumulative bucket line as the Prometheus text encoder renders it: the
    /// histogram's own `le` label precedes the family's `proposer` label.
    fn skew_bucket_line(proposer: u8, le: &str, cumulative: u64) -> String {
        let hex = format!("{proposer:02X}").repeat(20);
        format!("_bucket{{le=\"{le}\",proposer=\"{hex}\"}} {cumulative}")
    }

    #[test]
    fn proposed_timestamp_skew_clamps_behind_to_zero() {
        let metrics = AppMetrics::new();
        let proposer = Address::new([0xAA; 20]);

        // Proposer 5s ahead of us, then 5s behind us.
        metrics.observe_proposed_timestamp_skew(proposer, 1_000_005, 1_000_000);
        metrics.observe_proposed_timestamp_skew(proposer, 999_995, 1_000_000);

        let buf = metrics.encode_proposed_timestamp_skew();

        // The behind observation is clamped to 0, so le="0.0" counts exactly it —
        // there is no negative bucket for it to fall into.
        let clamped = skew_bucket_line(0xAA, "0.0", 1);
        assert!(
            buf.contains(&clamped),
            "expected the behind observation clamped into the le=0.0 bucket: {buf}"
        );
        // Buckets are cumulative, so le="5.0" has counted both observations.
        let both = skew_bucket_line(0xAA, "5.0", 2);
        assert!(
            buf.contains(&both),
            "expected both observations at or below +5s: {buf}"
        );
        assert!(
            buf.contains("_count{proposer=\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"} 2"),
            "expected exactly two observations: {buf}"
        );
        // _sum is the invariant the clamp protects: here 5 (5 + 0), whereas an
        // un-clamped signed -5 would make it 0 (and a lone behind proposal negative).
        assert!(
            buf.contains("_sum{proposer=\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"} 5.0"),
            "expected _sum to reflect the clamp (5, not 0): {buf}"
        );
    }

    #[test]
    fn proposed_timestamp_skew_behind_keeps_sum_non_negative() {
        let metrics = AppMetrics::new();
        let proposer = Address::new([0xEE; 20]);

        // A proposer 10s behind local time clamps to 0, so _sum must be 0.0 — a
        // negative _sum is exactly what breaks the OpenMetrics scrape.
        metrics.observe_proposed_timestamp_skew(proposer, 999_990, 1_000_000);

        let buf = metrics.encode_proposed_timestamp_skew();
        assert!(
            buf.contains("_sum{proposer=\"EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE\"} 0.0"),
            "a behind proposal must clamp to a non-negative _sum: {buf}"
        );
    }

    #[test]
    fn proposed_timestamp_skew_resolves_one_second_around_rejection_bound() {
        let metrics = AppMetrics::new();
        let proposer = Address::new([0xBB; 20]);

        // 29s ahead is still within the skew gate's 30s bound; 31s ahead is past
        // it. The two must land in distinct buckets or a threshold cannot tell
        // them apart.
        metrics.observe_proposed_timestamp_skew(proposer, 1_000_029, 1_000_000);
        metrics.observe_proposed_timestamp_skew(proposer, 1_000_031, 1_000_000);

        let buf = metrics.encode_proposed_timestamp_skew();

        for (le, cumulative) in [("29.0", 1), ("30.0", 1), ("31.0", 2)] {
            let line = skew_bucket_line(0xBB, le, cumulative);
            assert!(
                buf.contains(&line),
                "expected le={le} to have cumulative count {cumulative}: {buf}"
            );
        }
    }

    #[test]
    fn proposed_timestamp_skew_separates_proposers() {
        let metrics = AppMetrics::new();
        let drifting = Address::new([0xCC; 20]);
        let healthy = Address::new([0xDD; 20]);

        metrics.observe_proposed_timestamp_skew(drifting, 1_000_028, 1_000_000);
        metrics.observe_proposed_timestamp_skew(healthy, 1_000_000, 1_000_000);

        let buf = metrics.encode_proposed_timestamp_skew();

        // The drifting proposer's observation must not be attributed to the
        // healthy one — attribution is the point of the label.
        let drifted = skew_bucket_line(0xCC, "28.0", 1);
        assert!(
            buf.contains(&drifted),
            "expected the drifting proposer at +28s: {buf}"
        );
        let on_time = skew_bucket_line(0xDD, "0.0", 1);
        assert!(
            buf.contains(&on_time),
            "expected the healthy proposer at 0s: {buf}"
        );
        // The drifting proposer's +28s must not appear under the healthy series.
        let healthy_at_28 = skew_bucket_line(0xDD, "28.0", 2);
        assert!(
            !buf.contains(&healthy_at_28),
            "the drifting proposer's observation leaked into the healthy series: {buf}"
        );
    }

    #[test]
    fn proposed_timestamp_skew_buckets_are_monotonic_and_straddle_the_bound() {
        let buckets = proposed_timestamp_skew_buckets();

        assert!(
            buckets.windows(2).all(|w| w[0] < w[1]),
            "Prometheus requires strictly increasing bucket bounds: {buckets:?}"
        );
        assert!(
            buckets.iter().all(|b| *b >= 0.0),
            "buckets must be non-negative so _sum stays a valid counter: {buckets:?}"
        );
        assert!(
            buckets.contains(&0.0),
            "a 0 bucket is needed to count at-or-behind proposals: {buckets:?}"
        );
        // One-second steps across the rejection bound.
        for edge in [27.0, 28.0, 29.0, 30.0, 31.0, 32.0] {
            assert!(
                buckets.contains(&edge),
                "missing {edge}s bucket around the 30s rejection bound: {buckets:?}"
            );
        }
    }

    #[test]
    fn block_duration_histograms_export_extended_tail_buckets() {
        let metrics = AppMetrics::new();
        let mut registry = Registry::default();

        registry.register(
            "arc_malachite_app_block_time",
            "test",
            metrics.block_time.clone(),
        );
        registry.register(
            "arc_malachite_app_block_finalize_time",
            "test",
            metrics.block_finalize_time.clone(),
        );
        registry.register(
            "arc_malachite_app_block_build_time",
            "test",
            metrics.block_build_time.clone(),
        );

        metrics.observe_block_time(65.0);
        metrics.observe_block_finalize_time(65.0);
        metrics.observe_block_build_time(65.0);

        let mut buf = String::new();
        encode(&mut buf, &registry).unwrap();

        for metric in [
            "arc_malachite_app_block_time",
            "arc_malachite_app_block_finalize_time",
            "arc_malachite_app_block_build_time",
        ] {
            assert!(
                buf.contains(&format!("{metric}_bucket{{le=\"60.0\"}} 0")),
                "expected {metric} to keep a finite 60s bucket: {buf}"
            );
            assert!(
                buf.contains(&format!("{metric}_bucket{{le=\"120.0\"}} 1")),
                "expected {metric} to keep a finite 120s bucket: {buf}"
            );
            assert!(
                buf.contains(&format!("{metric}_bucket{{le=\"+Inf\"}} 1")),
                "expected {metric} to still export +Inf bucket: {buf}"
            );
        }
    }

    #[test]
    fn observe_sync_classification_counts_each_fall_behind_once() {
        let metrics = AppMetrics::new();

        metrics.observe_sync_classification(SyncState::CatchingUp, None);
        assert_eq!(metrics.sync_fell_behind_count(), 0);

        metrics.observe_sync_classification(SyncState::InSync, Some(100));
        assert_eq!(metrics.sync_fell_behind_count(), 0);

        metrics.observe_sync_classification(SyncState::CatchingUp, Some(100));
        assert_eq!(metrics.sync_fell_behind_count(), 1);

        metrics.observe_sync_classification(SyncState::CatchingUp, Some(100));
        assert_eq!(metrics.sync_fell_behind_count(), 1);

        metrics.observe_sync_classification(SyncState::InSync, Some(200));
        metrics.observe_sync_classification(SyncState::CatchingUp, Some(200));
        assert_eq!(metrics.sync_fell_behind_count(), 2);
    }

    #[test]
    fn observe_sync_classification_ignores_an_older_block() {
        let metrics = AppMetrics::new();
        metrics.observe_sync_classification(SyncState::InSync, Some(200));

        metrics.observe_sync_classification(SyncState::CatchingUp, Some(100));

        assert_eq!(metrics.sync_fell_behind_count(), 0);
    }

    #[test]
    fn observe_sync_classification_counts_one_concurrent_transition() {
        let metrics = AppMetrics::new();
        metrics.observe_sync_classification(SyncState::InSync, Some(50));

        let left = metrics.clone();
        let right = metrics.clone();
        let left_thread = std::thread::spawn(move || {
            left.observe_sync_classification(SyncState::CatchingUp, Some(50));
        });
        let right_thread = std::thread::spawn(move || {
            right.observe_sync_classification(SyncState::CatchingUp, Some(50));
        });
        left_thread.join().expect("left observe thread finished");
        right_thread.join().expect("right observe thread finished");

        assert_eq!(metrics.sync_fell_behind_count(), 1);
    }
}

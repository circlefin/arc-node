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

use axum::extract::FromRef;
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Utc};
use itertools::Itertools;
use serde::Serialize;
use serde_json::json;
use serde_with::{base64::Base64, serde_as};
use std::collections::BTreeMap;
use std::time::UNIX_EPOCH;
use tokio::sync::mpsc::Sender;
use tracing::error;

use arc_consensus_types::{
    commit_http::HttpCommitCertificate,
    evidence::{
        key_derives, DoubleProposal, DoubleVote, StoredMisbehaviorEvidence, ValidatorEvidence,
    },
    signing::PublicKey,
    Address, ArcContext, BlockHash, Height, Validator, ValidatorSet, Value, ValueId,
};
use malachitebft_app_channel::app::engine::{
    consensus::state_dump::{types::VotePerRound, StateDump, VoteKeeperState},
    network::NetworkStateDump,
};
use malachitebft_app_channel::app::net::{Multiaddr, PeerId};
use malachitebft_app_channel::ConsensusRequest;
use malachitebft_app_channel::ConsensusRequestError;
use malachitebft_app_channel::NetworkRequest;
use malachitebft_core_state_machine::state::{RoundValue, State as MState};
use malachitebft_core_types::{NilOrVal, SignedProposal, SignedVote, VoteType};
use malachitebft_network::PersistentPeerError;

use crate::metrics::AppMetrics;
use crate::request::{AppRequestError, CommitCertificateInfo, Status, TxAppReq};
use crate::utils::sync_state::SyncState;

use arc_consensus_db::invalid_payloads::{InvalidPayload, StoredInvalidPayloads};
use arc_consensus_db::RangeFailureReason;
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::proposal_monitor::ProposalMonitor;

pub(crate) type TxConsensusReq = Sender<ConsensusRequest<ArcContext>>;
pub(crate) type TxNetworkReq = Sender<NetworkRequest>;

#[derive(Clone, FromRef)]
pub(crate) struct RpcState {
    pub tx_consensus_req: TxConsensusReq,
    pub tx_app_req: TxAppReq,
    pub tx_network_req: TxNetworkReq,
    pub metrics: AppMetrics,
}

pub(crate) struct RouteDef {
    pub method: &'static str,
    pub path: &'static str,
    pub handler: fn() -> axum::routing::MethodRouter<RpcState>,
    pub doc: EndpointInfo,
    /// Admin routes. Mounted only when the admin RPC is enabled.
    pub admin: bool,
}

macro_rules! method_str {
    (get) => {
        "GET"
    };
    (post) => {
        "POST"
    };
    (delete) => {
        "DELETE"
    };
}

macro_rules! routes {
    ( $( $route_def:expr ),* $(,)? ) => {
        fn build_routes() -> Vec<crate::rpc::types::RouteDef> {
            vec![ $( $route_def ),* ]
        }
    };
}

macro_rules! route {
    // Read-only routes must be GET. A non-GET route without the `admin` marker
    // is rejected by the catch-all arm below, so a state-mutating route cannot
    // be registered as publicly reachable by forgetting to tag it.
    (get, $path:expr, $handler_fn:path, $desc:expr) => {
        route!(@build get, $path, $handler_fn, $desc, None, false)
    };
    (get, $path:expr, $handler_fn:path, $desc:expr, params = { $( $pkey:expr => $pval:expr ),* $(,)? }) => {
        route!(@build get, $path, $handler_fn, $desc, Some(::std::collections::BTreeMap::from([ $( ($pkey, $pval) ),* ])), false)
    };
    // Admin routes use any method but must opt in explicitly via `admin`.
    (admin $method:ident, $path:expr, $handler_fn:path, $desc:expr) => {
        route!(@build $method, $path, $handler_fn, $desc, None, true)
    };
    (admin $method:ident, $path:expr, $handler_fn:path, $desc:expr, params = { $( $pkey:expr => $pval:expr ),* $(,)? }) => {
        route!(@build $method, $path, $handler_fn, $desc, Some(::std::collections::BTreeMap::from([ $( ($pkey, $pval) ),* ])), true)
    };
    (@build $method:ident, $path:expr, $handler_fn:path, $desc:expr, $params:expr, $admin:expr) => {
        crate::rpc::types::RouteDef {
            method: method_str!($method),
            path: $path,
            handler: || axum::routing::$method($handler_fn),
            doc: crate::rpc::types::EndpointInfo {
                desc: $desc,
                params: $params,
            },
            admin: $admin,
        }
    };
    // Any non-admin route that is not GET is almost certainly an oversight: it
    // would expose a non-read-only endpoint without the admin gate. Reject it.
    ($method:ident, $($rest:tt)*) => {
        compile_error!(concat!(
            "non-admin RPC route `",
            stringify!($method),
            "` must be GET; mark state-mutating routes with the `admin` keyword (e.g. `admin ",
            stringify!($method),
            "`)"
        ))
    };
}

#[derive(serde::Serialize)]
pub(crate) struct EndpointInfo {
    pub desc: &'static str,
    pub params: Option<BTreeMap<&'static str, &'static str>>,
}

#[derive(Serialize)]
pub(crate) struct RpcVersion {
    pub git_version: &'static str,
    pub git_commit: &'static str,
    pub git_short_hash: &'static str,
    pub cargo_version: &'static str,
}

#[derive(Serialize)]
pub(crate) struct RpcNetworkStateDump {
    pub(crate) local_node: RpcLocalNodeInfo,
    pub(crate) peers: Vec<RpcPeerInfo>,
    pub(crate) persistent_peer_ids: Vec<PeerId>,
    pub(crate) persistent_peer_addrs: Vec<Multiaddr>,
    pub(crate) validator_set: RpcNwValidatorSet,
}

#[derive(Serialize)]
pub(crate) struct RpcLocalNodeInfo {
    pub(crate) moniker: String,
    pub(crate) peer_id: PeerId,
    pub(crate) listen_addr: Multiaddr,
    pub(crate) consensus_address: Option<String>,
    pub(crate) is_validator: bool,
    pub(crate) persistent_peers_only: bool,
    pub(crate) subscribed_topics: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct RpcPeerInfo {
    pub(crate) peer_id: PeerId,
    pub(crate) p2p_address: Multiaddr,
    pub(crate) consensus_address: Option<String>,
    pub(crate) moniker: String,
    pub(crate) peer_type: String,
    pub(crate) connection_direction: Option<String>,
    pub(crate) score: f64,
    pub(crate) topics: Vec<String>,
}

impl From<NetworkStateDump> for RpcNetworkStateDump {
    fn from(s: NetworkStateDump) -> Self {
        let local_node = RpcLocalNodeInfo {
            moniker: s.local_node.moniker,
            peer_id: s.local_node.peer_id,
            listen_addr: s.local_node.listen_addr,
            consensus_address: s.local_node.consensus_address,
            is_validator: s.local_node.is_validator,
            persistent_peers_only: s.local_node.persistent_peers_only,
            subscribed_topics: {
                let mut v = s
                    .local_node
                    .subscribed_topics
                    .into_iter()
                    .collect::<Vec<_>>();
                v.sort();
                v
            },
        };

        let peers = s
            .peers
            .into_iter()
            .map(|(peer_id, info)| RpcPeerInfo {
                peer_id,
                p2p_address: info.address,
                consensus_address: info.consensus_address,
                moniker: info.moniker,
                peer_type: info.peer_type.primary_type_str().to_string(),
                connection_direction: info.connection_direction.map(|d| d.as_str().to_string()),
                score: info.score,
                topics: {
                    let mut t = info.topics.iter().cloned().collect::<Vec<_>>();
                    t.sort();
                    t
                },
            })
            .sorted_by_key(|p| (p.peer_type.clone(), p.moniker.clone()))
            .collect::<Vec<_>>();

        let validator_pairs = s
            .validator_set
            .into_iter()
            .map(|v| (v.address, v.voting_power))
            .collect::<Vec<_>>();
        let validator_set = build_network_validator_set(&validator_pairs);

        RpcNetworkStateDump {
            local_node,
            peers,
            persistent_peer_ids: s.persistent_peer_ids,
            persistent_peer_addrs: s.persistent_peer_addrs,
            validator_set,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct RpcNwValidatorSet {
    pub(crate) total_voting_power: u64,
    pub(crate) count: usize,
    pub(crate) validators: Vec<RpcNwValidatorInfo>,
}

#[derive(Serialize)]
pub(crate) struct RpcNwValidatorInfo {
    pub(crate) address: String,
    pub(crate) voting_power: u64,
}

pub(crate) fn build_network_validator_set(vs: &[(String, u64)]) -> RpcNwValidatorSet {
    // Voting powers are small protocol values; sum fits in u64
    #[allow(clippy::arithmetic_side_effects)]
    let total_voting_power: u64 = vs.iter().map(|(_, vp)| *vp).sum();
    let validators = vs
        .iter()
        .map(|(addr, vp)| RpcNwValidatorInfo {
            address: addr.clone(),
            voting_power: *vp,
        })
        .collect();
    RpcNwValidatorSet {
        total_voting_power,
        count: vs.len(),
        validators,
    }
}

/// Query parameters shared by the height-range observability endpoints
/// (`/commit`, `/misbehavior-evidence`, `/proposal-monitor`,
/// `/invalid-payloads`): an optional anchor `height` and an optional `count`
/// of consecutive heights to return.
#[derive(serde::Deserialize)]
pub(crate) struct HeightRangeParams {
    pub height: Option<Height>,
    pub count: Option<u64>,
}

#[derive(serde::Deserialize)]
pub(crate) struct AddOrRemovePersistentPeerBody {
    pub addr: String,
}

#[derive(Serialize)]
pub(crate) struct RpcProposalMonitorData {
    pub height: u64,
    pub proposer: Address,
    pub start_time: DateTime<Utc>,
    pub proposal_receive_time: Option<DateTime<Utc>>,
    pub value_id: Option<ValueId>,
    pub successful: Option<bool>,
    pub synced: bool,
    pub proposal_delay_ms: Option<i64>,
}

impl From<ProposalMonitor> for RpcProposalMonitorData {
    fn from(data: ProposalMonitor) -> Self {
        let start_time: DateTime<Utc> = data.start_time.into();
        let proposal_receive_time: Option<DateTime<Utc>> =
            data.proposal_receive_time.map(Into::into);

        // It can be negative
        #[allow(clippy::cast_possible_truncation, clippy::arithmetic_side_effects)]
        let proposal_delay_ms = data.proposal_receive_time.map(|receive| {
            let start_ms = data
                .start_time
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let receive_ms = receive
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            receive_ms - start_ms
        });

        RpcProposalMonitorData {
            height: data.height.as_u64(),
            proposer: data.proposer,
            start_time,
            proposal_receive_time,
            value_id: data.value_id,
            successful: data.successful.to_bool(),
            synced: data.synced,
            proposal_delay_ms,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct RpcAppStatus {
    pub(crate) height: u64,
    pub(crate) round: i64,
    pub(crate) address: Address,
    pub(crate) public_key: String,
    pub(crate) proposer: Address,
    pub(crate) height_start_time: DateTime<Utc>,
    pub(crate) prev_payload_hash: Option<BlockHash>,
    pub(crate) db_latest_height: u64,
    pub(crate) db_earliest_height: u64,
    pub(crate) history_min_height: u64,
    pub(crate) undecided_blocks_count: usize,
    pub(crate) pending_proposal_parts: Vec<RpcPendingProposalParts>,
    pub(crate) validator_set: RpcValidatorSet,
    pub(crate) sync_state: SyncState,
}

impl From<Status> for RpcAppStatus {
    fn from(status: Status) -> Self {
        RpcAppStatus {
            height: status.height.as_u64(),
            round: status.round.as_i64(),
            address: status.address,
            public_key: format!("0x{}", hex::encode(status.public_key.as_bytes())),
            proposer: status.proposer.unwrap_or_else(|| Address::repeat_byte(0)),
            height_start_time: status.height_start_time.into(),
            prev_payload_hash: status.prev_payload_hash,
            db_latest_height: status.db_latest_height.as_u64(),
            db_earliest_height: status.db_earliest_height.as_u64(),
            history_min_height: status.history_min_height.as_u64(),
            validator_set: RpcValidatorSet::from(&status.validator_set),
            undecided_blocks_count: status.undecided_blocks_count,
            pending_proposal_parts: status
                .pending_proposal_parts
                .into_iter()
                .map(|(height, count)| RpcPendingProposalParts {
                    height: height.as_u64(),
                    count,
                })
                .collect(),
            sync_state: status.sync_state,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct RpcPendingProposalParts {
    pub(crate) height: u64,
    pub(crate) count: usize,
}

#[derive(Serialize)]
pub(crate) struct RpcCommitCertificate {
    #[serde(flatten)]
    inner: HttpCommitCertificate,
    proposer: Address,
    extended: bool,
}

impl From<CommitCertificateInfo> for RpcCommitCertificate {
    fn from(info: CommitCertificateInfo) -> Self {
        RpcCommitCertificate {
            inner: HttpCommitCertificate {
                height: info.certificate.height.as_u64(),
                round: info.certificate.round.as_i64(),
                block_hash: info.certificate.value_id,
                signatures: info
                    .certificate
                    .commit_signatures
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            },
            proposer: info.proposer,
            extended: info.certificate_type.is_extended(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct RpcConsensusStateDump {
    address: Address,
    proposer: Option<Address>,
    validator_set: RpcValidatorSet,
    consensus: RpcConsensus,
    vote_keeper: RpcVoteKeeperState,
}

#[derive(Serialize)]
pub(crate) struct RpcValidatorSet {
    pub(crate) total_voting_power: u64,
    pub(crate) count: usize,
    pub(crate) validators: Vec<RpcValidator>,
}

#[derive(Serialize)]
pub(crate) struct RpcValidator {
    pub(crate) address: Address,
    pub(crate) voting_power: u64,
    pub(crate) public_key: PublicKey,
    pub(crate) public_key_hex: String,
}

#[derive(Serialize)]
struct RpcConsensus {
    height: u64,
    round: i64,
    step: String,
    locked: Option<RpcRoundValue>,
    valid: Option<RpcRoundValue>,
    decision: Option<RpcRoundValue>,
}

#[derive(Serialize)]
struct RpcRoundVotes {
    round: i64,
    prevotes: VoteData,
    precommits: VoteData,
}

#[derive(Serialize)]
struct RpcVoteKeeperState {
    total_validators: usize,
    rounds: Vec<RpcRoundVotes>,
}

impl RpcVoteKeeperState {
    fn new(vk: &VoteKeeperState<ArcContext>, val_set: &ValidatorSet) -> Self {
        let rounds = vk
            .votes
            .iter()
            .map(|(round, per_round)| {
                let prevotes = VoteData::new(val_set, per_round, VoteType::Prevote);
                let precommits = VoteData::new(val_set, per_round, VoteType::Precommit);

                RpcRoundVotes {
                    round: round.as_i64(),
                    prevotes,
                    precommits,
                }
            })
            .collect();

        Self {
            total_validators: val_set.len(),
            rounds,
        }
    }
}

#[derive(Serialize)]
struct VoteData {
    votes: Vec<RpcVote>,
    #[serde(flatten)]
    details: VotesDetails,
}

#[derive(Serialize)]
struct RpcVote {
    address: Address,
    value: Option<ValueId>,
}

#[derive(Serialize)]
struct VotesDetails {
    total_validators_count: usize,
    total_voting_power: u64,
    validators_count: usize,
    voting_power: u64,
    fraction: f64,
    bit_array: String,
}

impl VotesDetails {
    #[allow(clippy::arithmetic_side_effects, clippy::cast_possible_truncation)]
    fn new(val_set: &ValidatorSet, voted: &[RpcVote]) -> Self {
        const X_GROUP: usize = 5;

        let total_validators_count = val_set.len();
        let total_voting_power = val_set.total_voting_power();

        let mut voting_power = 0u64;
        let mut bit_array =
            String::with_capacity(total_validators_count + total_validators_count / X_GROUP);

        for (i, v) in val_set.iter().enumerate() {
            if i > 0 && i % X_GROUP == 0 {
                bit_array.push(' ');
            }
            if voted.iter().any(|d| d.address == v.address) {
                bit_array.push('X');
                voting_power += v.voting_power;
            } else {
                bit_array.push('_');
            }
        }

        let fraction = if total_voting_power > 0 {
            voting_power as f64 / total_voting_power as f64
        } else {
            0.0
        };

        Self {
            total_validators_count,
            total_voting_power,
            validators_count: voted.len(),
            voting_power,
            fraction,
            bit_array,
        }
    }
}

impl VoteData {
    fn new(
        val_set: &ValidatorSet,
        per_round: &VotePerRound<ArcContext>,
        vote_type: VoteType,
    ) -> Self {
        let to_option = |v: NilOrVal<ValueId>| match v {
            NilOrVal::Nil => None,
            NilOrVal::Val(val) => Some(val),
        };

        let votes = per_round
            .received_votes()
            .iter()
            .filter(|sv| sv.typ == vote_type)
            .map(|sv| RpcVote {
                address: sv.validator_address,
                value: to_option(sv.value),
            })
            .collect::<Vec<_>>();

        let details = VotesDetails::new(val_set, &votes);

        Self { votes, details }
    }
}

#[derive(Serialize)]
struct RpcRoundValue {
    value: Value,
    round: i64,
}

impl From<&StateDump<ArcContext>> for RpcConsensusStateDump {
    fn from(s: &StateDump<ArcContext>) -> Self {
        RpcConsensusStateDump {
            address: s.address,
            proposer: s.proposer,
            validator_set: RpcValidatorSet::from(&s.validator_set),
            consensus: RpcConsensus::from(&s.consensus),
            vote_keeper: RpcVoteKeeperState::new(&s.vote_keeper, &s.validator_set),
        }
    }
}

impl From<&ValidatorSet> for RpcValidatorSet {
    fn from(vs: &ValidatorSet) -> Self {
        RpcValidatorSet {
            total_voting_power: vs.total_voting_power(),
            count: vs.len(),
            validators: vs.iter().map(RpcValidator::from).collect(),
        }
    }
}

impl From<&Validator> for RpcValidator {
    fn from(v: &Validator) -> Self {
        RpcValidator {
            address: v.address,
            voting_power: v.voting_power,
            public_key_hex: format!("0x{}", hex::encode(v.public_key.as_bytes())),
            public_key: v.public_key,
        }
    }
}

impl From<&MState<ArcContext>> for RpcConsensus {
    fn from(c: &MState<ArcContext>) -> Self {
        RpcConsensus {
            height: c.height.as_u64(),
            round: c.round.as_i64(),
            step: format!("{:?}", c.step),
            locked: c.locked.as_ref().map(RpcRoundValue::from),
            valid: c.valid.as_ref().map(RpcRoundValue::from),
            decision: c.decision.as_ref().map(RpcRoundValue::from),
        }
    }
}

impl From<&RoundValue<Value>> for RpcRoundValue {
    fn from(rv: &RoundValue<Value>) -> Self {
        RpcRoundValue {
            value: rv.value.clone(),
            round: rv.round.as_i64(),
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum RequestError {
    Full,
    Closed,
    Recv,
}

impl From<AppRequestError> for RequestError {
    fn from(e: AppRequestError) -> Self {
        match e {
            AppRequestError::Full => RequestError::Full,
            AppRequestError::Closed => RequestError::Closed,
            AppRequestError::Recv => RequestError::Recv,
        }
    }
}

impl From<ConsensusRequestError> for RequestError {
    fn from(e: ConsensusRequestError) -> Self {
        match e {
            ConsensusRequestError::Full => RequestError::Full,
            ConsensusRequestError::Closed => RequestError::Closed,
            ConsensusRequestError::Recv => RequestError::Recv,
        }
    }
}

/// Why a range query could not be served, as rendered on the wire.
///
/// `OverLimit` is RPC-layer policy (the request never reaches the store); the
/// other five map one-to-one from the store's [`RangeFailureReason`].
#[derive(Serialize, Copy, Clone)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RpcRangeReason {
    AboveCurrentHead,
    Pruned,
    BelowHistoryFloor,
    NotRecorded,
    Internal,
    OverLimit,
}

impl RpcRangeReason {
    /// HTTP status for this range failure.
    ///
    /// `AboveCurrentHead` is transient: the client should retry once the node
    /// has the missing heights. `Internal` is a server fault. The rest are
    /// permanent for this request (wrong range, pruned, never recorded).
    pub(crate) fn status_code(self) -> StatusCode {
        match self {
            Self::AboveCurrentHead => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Pruned | Self::BelowHistoryFloor | Self::NotRecorded | Self::OverLimit => {
                StatusCode::BAD_REQUEST
            }
        }
    }
}

impl From<RangeFailureReason> for RpcRangeReason {
    fn from(reason: RangeFailureReason) -> Self {
        match reason {
            RangeFailureReason::AboveCurrentHead => Self::AboveCurrentHead,
            RangeFailureReason::Pruned => Self::Pruned,
            RangeFailureReason::BelowHistoryFloor => Self::BelowHistoryFloor,
            RangeFailureReason::NotRecorded => Self::NotRecorded,
            RangeFailureReason::Internal => Self::Internal,
        }
    }
}

/// The inclusive height range the client asked for (`from..=to`), echoed back
/// in the error so a failed poll can be retried without re-deriving the bounds.
#[derive(Serialize)]
struct RequestedRange {
    from: u64,
    to: u64,
}

/// Structured body for a range query that cannot be fully served.
///
/// Uniform across all four endpoints so the polling client handles failures
/// identically and retries only `failed_heights`. HTTP status depends on
/// [`RpcRangeReason::status_code`].
#[derive(Serialize)]
pub(crate) struct RangeError {
    error: &'static str,
    requested: RequestedRange,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failed_heights: Vec<u64>,
    reason: RpcRangeReason,
}

/// Build the structured error for an unavailable or over-limit range.
///
/// `failed_heights` is empty for `over_limit` (the range is never evaluated).
pub(crate) fn range_error(
    from: u64,
    to: u64,
    reason: RpcRangeReason,
    failed_heights: Vec<Height>,
) -> (StatusCode, Json<RangeError>) {
    (
        reason.status_code(),
        Json(RangeError {
            error: "partial range unavailable",
            requested: RequestedRange { from, to },
            failed_heights: failed_heights.iter().map(Height::as_u64).collect(),
            reason,
        }),
    )
}

pub(crate) fn request_error_to_response(
    err: impl Into<RequestError>,
) -> (StatusCode, Json<serde_json::Value>) {
    match err.into() {
        RequestError::Full => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": "Too many requests. Please retry later."})),
        ),
        RequestError::Closed => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Request channel is closed"})),
        ),
        RequestError::Recv => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Failed to receive response"})),
        ),
    }
}

pub(crate) fn persistent_peer_error_to_response(
    err: PersistentPeerError,
) -> (StatusCode, Json<serde_json::Value>) {
    match err {
        PersistentPeerError::AlreadyExists => (
            StatusCode::CONFLICT,
            Json(json!({"error": "Persistent peer already exists"})),
        ),
        PersistentPeerError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Persistent peer not found"})),
        ),
        err @ PersistentPeerError::PeerIdRequired(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        ),
        err @ PersistentPeerError::AmbiguousTransportAddress(_) => (
            StatusCode::CONFLICT,
            Json(json!({"error": err.to_string()})),
        ),
        PersistentPeerError::NetworkStopped => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Network not started"})),
        ),
        PersistentPeerError::InternalError(msg) => {
            error!(%msg, "Persistent peer operation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
        }
        err => {
            error!(%err, "Persistent peer operation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
        }
    }
}

/// Version of the V2 evidence envelope itself, independent of the API version.
const EVIDENCE_FORMAT_VERSION: u32 = 2;

/// Identifies how `sign_bytes` was produced, so a verifier can pin the encoding
/// it reimplements. Matches the SSZ schema under `crates/types/src/ssz/v1`.
const SIGN_BYTES_FORMAT: &str = "ssz/v1";

#[derive(Serialize)]
pub(crate) struct RpcMisbehaviorEvidence {
    height: u64,
    validators: Vec<RpcValidatorEvidence>,
}

#[derive(Serialize)]
struct RpcValidatorEvidence {
    address: Address,
    double_votes: Vec<RpcDoubleVote>,
    double_proposals: Vec<RpcDoubleProposal>,
}

#[serde_as]
#[derive(Serialize)]
struct RpcDoubleVote {
    height: u64,
    round: i64,
    vote_type: String,
    #[serde_as(as = "Base64")]
    first_signature: Vec<u8>,
    #[serde_as(as = "Base64")]
    second_signature: Vec<u8>,
    first_value_id: Option<ValueId>,
    second_value_id: Option<ValueId>,
}

#[serde_as]
#[derive(Serialize)]
struct RpcDoubleProposal {
    height: u64,
    round: i64,
    #[serde_as(as = "Base64")]
    first_signature: Vec<u8>,
    #[serde_as(as = "Base64")]
    second_signature: Vec<u8>,
    first_value_id: ValueId,
    second_value_id: ValueId,
}

impl From<StoredMisbehaviorEvidence> for RpcMisbehaviorEvidence {
    fn from(e: StoredMisbehaviorEvidence) -> Self {
        RpcMisbehaviorEvidence {
            height: e.height.as_u64(),
            validators: e.validators.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<ValidatorEvidence> for RpcValidatorEvidence {
    fn from(e: ValidatorEvidence) -> Self {
        RpcValidatorEvidence {
            address: e.address,
            double_votes: e.double_votes.into_iter().map(Into::into).collect(),
            double_proposals: e.double_proposals.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<DoubleVote> for RpcDoubleVote {
    fn from(v: DoubleVote) -> Self {
        RpcDoubleVote {
            height: v.first.message.height.as_u64(),
            round: v.first.message.round.as_i64(),
            vote_type: format!("{:?}", v.first.message.typ),
            first_signature: v.first.signature.to_bytes().to_vec(),
            second_signature: v.second.signature.to_bytes().to_vec(),
            first_value_id: match v.first.message.value {
                NilOrVal::Nil => None,
                NilOrVal::Val(id) => Some(id),
            },
            second_value_id: match v.second.message.value {
                NilOrVal::Nil => None,
                NilOrVal::Val(id) => Some(id),
            },
        }
    }
}

impl From<DoubleProposal> for RpcDoubleProposal {
    fn from(p: DoubleProposal) -> Self {
        RpcDoubleProposal {
            height: p.first.message.height.as_u64(),
            round: p.first.message.round.as_i64(),
            first_signature: p.first.signature.to_bytes().to_vec(),
            second_signature: p.second.signature.to_bytes().to_vec(),
            first_value_id: p.first.message.value.id(),
            second_value_id: p.second.message.value.id(),
        }
    }
}

/// Step of the consensus round a vote belongs to.
///
/// A documented wire enum rather than a `Debug` rendering of the internal type, so
/// the string is a contract that does not move with a refactor.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum RpcVoteType {
    Prevote,
    Precommit,
}

impl From<VoteType> for RpcVoteType {
    fn from(typ: VoteType) -> Self {
        match typ {
            VoteType::Prevote => Self::Prevote,
            VoteType::Precommit => Self::Precommit,
        }
    }
}

/// Self-contained misbehavior evidence for one height.
///
/// Each signed message carries the exact bytes its signature covers plus the key
/// that signed them, so a consumer can verify the pair without database access.
#[derive(Serialize)]
pub(crate) struct RpcMisbehaviorEvidenceV2 {
    evidence_format_version: u32,
    sign_bytes_format: &'static str,
    height: u64,
    validators: Vec<RpcValidatorEvidenceV2>,
}

#[derive(Serialize)]
struct RpcValidatorEvidenceV2 {
    address: Address,
    double_votes: Vec<RpcDoubleVoteV2>,
    double_proposals: Vec<RpcDoubleProposalV2>,
}

#[derive(Serialize)]
struct RpcDoubleVoteV2 {
    first: RpcSignedVote,
    second: RpcSignedVote,
}

#[derive(Serialize)]
struct RpcDoubleProposalV2 {
    first: RpcSignedProposal,
    second: RpcSignedProposal,
}

/// Fields shared by every signed message: what was signed, and by whom.
#[serde_as]
#[derive(Serialize)]
struct RpcSignedEnvelope {
    /// Exact bytes the Ed25519 signature covers, per `sign_bytes_format`.
    #[serde_as(as = "Base64")]
    sign_bytes: Vec<u8>,
    #[serde_as(as = "Base64")]
    signature: Vec<u8>,
    /// `None` on records stored before the signer key was recorded.
    public_key: Option<String>,
    /// Whether `public_key` is present and derives `validator_address`.
    verifiable: bool,
    validator_address: Address,
}

impl RpcSignedEnvelope {
    fn new(
        sign_bytes: Vec<u8>,
        signature: Vec<u8>,
        validator_address: Address,
        public_key: Option<PublicKey>,
    ) -> Self {
        Self {
            sign_bytes,
            signature,
            public_key: public_key.map(|key| format!("0x{}", hex::encode(key.as_bytes()))),
            verifiable: public_key.is_some_and(|key| key_derives(&key, &validator_address)),
            validator_address,
        }
    }
}

#[derive(Serialize)]
struct RpcSignedVote {
    #[serde(flatten)]
    envelope: RpcSignedEnvelope,
    height: u64,
    round: i64,
    vote_type: RpcVoteType,
    /// `None` for a nil vote.
    value_id: Option<ValueId>,
}

#[derive(Serialize)]
struct RpcSignedProposal {
    #[serde(flatten)]
    envelope: RpcSignedEnvelope,
    height: u64,
    round: i64,
    /// Round of the proof-of-lock this proposal carries. Serialized as `null`
    /// when nil rather than skipped, so the key is always present.
    pol_round: Option<u32>,
    value_id: ValueId,
}

impl From<StoredMisbehaviorEvidence> for RpcMisbehaviorEvidenceV2 {
    fn from(evidence: StoredMisbehaviorEvidence) -> Self {
        Self {
            evidence_format_version: EVIDENCE_FORMAT_VERSION,
            sign_bytes_format: SIGN_BYTES_FORMAT,
            height: evidence.height.as_u64(),
            validators: evidence
                .validators
                .into_iter()
                .map(RpcValidatorEvidenceV2::from)
                .collect(),
        }
    }
}

impl From<ValidatorEvidence> for RpcValidatorEvidenceV2 {
    fn from(e: ValidatorEvidence) -> Self {
        let key = e.public_key;

        let vote = |signed: SignedVote<ArcContext>| RpcSignedVote {
            envelope: RpcSignedEnvelope::new(
                signed.message.to_sign_bytes().to_vec(),
                signed.signature.to_bytes().to_vec(),
                signed.message.validator_address,
                key,
            ),
            height: signed.message.height.as_u64(),
            round: signed.message.round.as_i64(),
            vote_type: signed.message.typ.into(),
            value_id: match signed.message.value {
                NilOrVal::Nil => None,
                NilOrVal::Val(id) => Some(id),
            },
        };

        let proposal = |signed: SignedProposal<ArcContext>| RpcSignedProposal {
            envelope: RpcSignedEnvelope::new(
                signed.message.to_sign_bytes().to_vec(),
                signed.signature.to_bytes().to_vec(),
                signed.message.validator_address,
                key,
            ),
            height: signed.message.height.as_u64(),
            round: signed.message.round.as_i64(),
            pol_round: signed.message.pol_round.as_u32(),
            value_id: signed.message.value.id(),
        };

        RpcValidatorEvidenceV2 {
            address: e.address,
            double_votes: e
                .double_votes
                .into_iter()
                .map(|dv| RpcDoubleVoteV2 {
                    first: vote(dv.first),
                    second: vote(dv.second),
                })
                .collect(),
            double_proposals: e
                .double_proposals
                .into_iter()
                .map(|dp| RpcDoubleProposalV2 {
                    first: proposal(dp.first),
                    second: proposal(dp.second),
                })
                .collect(),
        }
    }
}

/// Where a range query stopped, so a caller can resume from it.
#[derive(Serialize)]
pub(crate) struct RpcRangeCursor {
    height: u64,
}

/// The body every range query returns: the per-height records it covered, and
/// where to resume.
///
/// `next` is absent once the range is exhausted; otherwise it names the first
/// height the page did not cover. Only endpoints that bound their response by
/// size can leave a range unexhausted.
#[derive(Serialize)]
pub(crate) struct RpcRangePage<T> {
    items: Vec<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<RpcRangeCursor>,
}

impl<T> RpcRangePage<T> {
    pub(crate) fn new<S>(items: impl IntoIterator<Item = S>, next: Option<Height>) -> Self
    where
        T: From<S>,
    {
        Self {
            items: items.into_iter().map(T::from).collect(),
            next: next.map(|height| RpcRangeCursor {
                height: height.as_u64(),
            }),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct RpcInvalidPayloads {
    height: u64,
    payloads: Vec<RpcInvalidPayload>,
}

#[derive(Serialize)]
struct RpcInvalidPayload {
    height: u64,
    round: i64,
    proposer_address: Address,
    payload: Option<ArcPayload>,
    reason: String,
}

impl From<StoredInvalidPayloads> for RpcInvalidPayloads {
    fn from(s: StoredInvalidPayloads) -> Self {
        RpcInvalidPayloads {
            height: s.height.as_u64(),
            payloads: s.payloads.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<InvalidPayload> for RpcInvalidPayload {
    fn from(p: InvalidPayload) -> Self {
        RpcInvalidPayload {
            height: p.height.as_u64(),
            round: p.round.as_i64(),
            proposer_address: p.proposer_address,
            payload: p.payload,
            reason: p.reason,
        }
    }
}

#[cfg(test)]
mod tests_rendering {
    use super::*;
    use arc_consensus_types::signing::PrivateKey;
    use malachitebft_core_types::Round;
    use rand::rngs::OsRng;
    use std::time::SystemTime;

    #[test]
    fn rpc_validator_renders_public_key_as_0x_lowercase_hex() {
        let private_key = PrivateKey::generate(OsRng);
        let public_key = private_key.public_key();
        let key_bytes = public_key.as_bytes().to_vec();
        let validator = Validator::new(public_key, 100);

        let rpc = RpcValidator::from(&validator);

        // Renders as `0x` + lowercase hex (hex::encode is lowercase by construction).
        let expected = format!("0x{}", hex::encode(&key_bytes));
        assert_eq!(rpc.public_key_hex, expected);
    }

    #[test]
    fn rpc_app_status_renders_public_key_as_0x_lowercase_hex() {
        let private_key = PrivateKey::generate(OsRng);
        let public_key = private_key.public_key();
        let key_bytes = public_key.as_bytes().to_vec();

        let status = Status {
            height: Height::new(1),
            round: Round::new(0),
            address: Address::from_public_key(&public_key),
            public_key,
            proposer: None,
            height_start_time: SystemTime::UNIX_EPOCH,
            prev_payload_hash: None,
            db_latest_height: Height::default(),
            db_earliest_height: Height::default(),
            history_min_height: Height::default(),
            undecided_blocks_count: 0,
            pending_proposal_parts: Vec::new(),
            validator_set: ValidatorSet::default(),
            sync_state: SyncState::InSync,
        };

        let rpc = RpcAppStatus::from(status);

        // Renders as `0x` + lowercase hex (hex::encode is lowercase by construction).
        let expected = format!("0x{}", hex::encode(&key_bytes));
        assert_eq!(rpc.public_key, expected);
    }
}

#[cfg(test)]
mod tests_network {
    use super::*;

    #[test]
    fn test_network_validator_set_empty() {
        let vs: Vec<(String, u64)> = vec![];
        let rpc = build_network_validator_set(&vs);
        assert_eq!(rpc.total_voting_power, 0);
        assert_eq!(rpc.count, 0);
        assert!(rpc.validators.is_empty());
    }

    #[test]
    fn test_network_validator_set_basic() {
        let vs = vec![
            ("addr1".to_string(), 10),
            ("addr2".to_string(), 20),
            ("addr3".to_string(), 30),
        ];

        let rpc = build_network_validator_set(&vs);

        assert_eq!(rpc.total_voting_power, 60);
        assert_eq!(rpc.count, 3);
        assert_eq!(rpc.validators.len(), 3);

        assert_eq!(rpc.validators[0].address, "addr1");
        assert_eq!(rpc.validators[0].voting_power, 10);
        assert_eq!(rpc.validators[1].address, "addr2");
        assert_eq!(rpc.validators[1].voting_power, 20);
        assert_eq!(rpc.validators[2].address, "addr3");
        assert_eq!(rpc.validators[2].voting_power, 30);
    }
}

#[cfg(test)]
mod tests_errors {
    use super::*;

    #[test]
    fn test_request_error_full_maps_to_429() {
        let (status, body) = request_error_to_response(RequestError::Full);
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            body.0,
            json!({"error": "Too many requests. Please retry later."})
        );
    }

    #[test]
    fn test_request_error_closed_maps_to_500() {
        let (status, body) = request_error_to_response(RequestError::Closed);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0, json!({"error": "Request channel is closed"}));
    }

    #[test]
    fn test_request_error_recv_maps_to_500() {
        let (status, body) = request_error_to_response(RequestError::Recv);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0, json!({"error": "Failed to receive response"}));
    }
}

#[cfg(test)]
mod tests_misbehavior_evidence {
    use super::*;
    use alloy_primitives::Address as AlloyAddress;
    use arc_consensus_types::signing::Signature;
    use arc_consensus_types::{Address, Height, Round, Value, Vote};
    use malachitebft_core_types::{NilOrVal, SignedMessage, SignedProposal};

    fn create_test_vote(
        height: Height,
        round: Round,
        value: NilOrVal<ValueId>,
        address: Address,
        sig_byte: u8,
    ) -> SignedMessage<ArcContext, Vote> {
        let vote = Vote::new_precommit(height, round, value, address);
        let signature = Signature::from_bytes([sig_byte; 64]);
        SignedMessage::new(vote, signature)
    }

    fn create_test_proposal(
        height: Height,
        round: Round,
        value: Value,
        address: Address,
        sig_byte: u8,
    ) -> SignedProposal<ArcContext> {
        let proposal =
            arc_consensus_types::Proposal::new(height, round, value, Round::Nil, address);
        let signature = Signature::from_bytes([sig_byte; 64]);
        SignedProposal::new(proposal, signature)
    }

    #[test]
    fn test_empty_evidence_conversion() {
        let evidence = StoredMisbehaviorEvidence {
            height: Height::new(100),
            validators: vec![],
        };

        let rpc: RpcMisbehaviorEvidence = evidence.into();

        assert_eq!(rpc.height, 100);
        assert!(rpc.validators.is_empty());
    }

    #[test]
    fn test_evidence_with_double_votes() {
        let height = Height::new(42);
        let round = Round::new(1);
        let address = Address::from(AlloyAddress::from([0xaa; 20]));

        let value_id_1 = ValueId::new(BlockHash::repeat_byte(0x11));
        let value_id_2 = ValueId::new(BlockHash::repeat_byte(0x22));

        let vote1 = create_test_vote(height, round, NilOrVal::Val(value_id_1), address, 0x01);
        let vote2 = create_test_vote(height, round, NilOrVal::Val(value_id_2), address, 0x02);

        let double_vote = DoubleVote {
            first: vote1,
            second: vote2,
        };

        let validator_evidence = ValidatorEvidence {
            address,
            double_votes: vec![double_vote],
            double_proposals: vec![],
            public_key: None,
        };

        let evidence = StoredMisbehaviorEvidence {
            height,
            validators: vec![validator_evidence],
        };

        let rpc: RpcMisbehaviorEvidence = evidence.into();

        assert_eq!(rpc.height, 42);
        assert_eq!(rpc.validators.len(), 1);
        assert_eq!(rpc.validators[0].address, address);
        assert_eq!(rpc.validators[0].double_votes.len(), 1);
        assert!(rpc.validators[0].double_proposals.is_empty());

        let dv = &rpc.validators[0].double_votes[0];
        assert_eq!(dv.round, 1);
        assert_eq!(dv.vote_type, "Precommit");
        assert_eq!(dv.first_signature, vec![0x01; 64]);
        assert_eq!(dv.second_signature, vec![0x02; 64]);
        assert_eq!(dv.first_value_id, Some(value_id_1));
        assert_eq!(dv.second_value_id, Some(value_id_2));
    }

    #[test]
    fn test_evidence_with_nil_votes() {
        let height = Height::new(50);
        let round = Round::new(2);
        let address = Address::from(AlloyAddress::from([0xbb; 20]));

        let value_id = ValueId::new(BlockHash::repeat_byte(0x33));

        // One vote for a value, one nil vote
        let vote1 = create_test_vote(height, round, NilOrVal::Val(value_id), address, 0x03);
        let vote2 = create_test_vote(height, round, NilOrVal::Nil, address, 0x04);

        let double_vote = DoubleVote {
            first: vote1,
            second: vote2,
        };

        let validator_evidence = ValidatorEvidence {
            address,
            double_votes: vec![double_vote],
            double_proposals: vec![],
            public_key: None,
        };

        let evidence = StoredMisbehaviorEvidence {
            height,
            validators: vec![validator_evidence],
        };

        let rpc: RpcMisbehaviorEvidence = evidence.into();

        let dv = &rpc.validators[0].double_votes[0];
        assert_eq!(dv.first_value_id, Some(value_id));
        assert_eq!(dv.second_value_id, None);
    }

    #[test]
    fn test_evidence_with_double_proposals() {
        let height = Height::new(99);
        let round = Round::new(0);
        let address = Address::from(AlloyAddress::from([0xcc; 20]));

        let value1 = Value::new(BlockHash::repeat_byte(0x44));
        let value2 = Value::new(BlockHash::repeat_byte(0x55));

        let proposal1 = create_test_proposal(height, round, value1.clone(), address, 0x05);
        let proposal2 = create_test_proposal(height, round, value2.clone(), address, 0x06);

        let double_proposal = DoubleProposal {
            first: proposal1,
            second: proposal2,
        };

        let validator_evidence = ValidatorEvidence {
            address,
            double_votes: vec![],
            double_proposals: vec![double_proposal],
            public_key: None,
        };

        let evidence = StoredMisbehaviorEvidence {
            height,
            validators: vec![validator_evidence],
        };

        let rpc: RpcMisbehaviorEvidence = evidence.into();

        assert_eq!(rpc.height, 99);
        assert_eq!(rpc.validators.len(), 1);
        assert!(rpc.validators[0].double_votes.is_empty());
        assert_eq!(rpc.validators[0].double_proposals.len(), 1);

        let dp = &rpc.validators[0].double_proposals[0];
        assert_eq!(dp.round, 0);
        assert_eq!(dp.first_signature, vec![0x05; 64]);
        assert_eq!(dp.second_signature, vec![0x06; 64]);
        assert_eq!(dp.first_value_id, value1.id());
        assert_eq!(dp.second_value_id, value2.id());
    }

    #[test]
    fn test_evidence_with_multiple_validators() {
        let height = Height::new(200);
        let round = Round::new(3);

        let addr1 = Address::from(AlloyAddress::from([0xdd; 20]));
        let addr2 = Address::from(AlloyAddress::from([0xee; 20]));

        let value_id_1 = ValueId::new(BlockHash::repeat_byte(0x66));
        let value_id_2 = ValueId::new(BlockHash::repeat_byte(0x77));

        // First validator with vote equivocation
        let vote1 = create_test_vote(height, round, NilOrVal::Val(value_id_1), addr1, 0x07);
        let vote2 = create_test_vote(height, round, NilOrVal::Val(value_id_2), addr1, 0x08);

        let double_vote = DoubleVote {
            first: vote1,
            second: vote2,
        };

        let validator1 = ValidatorEvidence {
            address: addr1,
            double_votes: vec![double_vote],
            double_proposals: vec![],
            public_key: None,
        };

        // Second validator with proposal equivocation
        let value1 = Value::new(BlockHash::repeat_byte(0x88));
        let value2 = Value::new(BlockHash::repeat_byte(0x99));

        let proposal1 = create_test_proposal(height, round, value1, addr2, 0x09);
        let proposal2 = create_test_proposal(height, round, value2, addr2, 0x0a);

        let double_proposal = DoubleProposal {
            first: proposal1,
            second: proposal2,
        };

        let validator2 = ValidatorEvidence {
            address: addr2,
            double_votes: vec![],
            double_proposals: vec![double_proposal],
            public_key: None,
        };

        let evidence = StoredMisbehaviorEvidence {
            height,
            validators: vec![validator1, validator2],
        };

        let rpc: RpcMisbehaviorEvidence = evidence.into();

        assert_eq!(rpc.height, 200);
        assert_eq!(rpc.validators.len(), 2);

        // First validator
        assert_eq!(rpc.validators[0].address, addr1);
        assert_eq!(rpc.validators[0].double_votes.len(), 1);
        assert!(rpc.validators[0].double_proposals.is_empty());

        // Second validator
        assert_eq!(rpc.validators[1].address, addr2);
        assert!(rpc.validators[1].double_votes.is_empty());
        assert_eq!(rpc.validators[1].double_proposals.len(), 1);
    }
}

#[cfg(test)]
mod tests_misbehavior_evidence_v2 {
    use super::*;
    use arc_consensus_types::signing::PrivateKey;
    use arc_consensus_types::{Address, Height, Proposal, Round, Value, Vote};
    use arc_signer::local::LocalSigningProvider;
    use base64::Engine;
    use malachitebft_core_types::{NilOrVal, SignedMessage};

    fn signer() -> LocalSigningProvider {
        LocalSigningProvider::new(PrivateKey::from([0x21; 32]))
    }

    /// Two conflicting precommits and two conflicting proposals, all genuinely
    /// signed by `signer`, from the validator that signed them.
    fn signed_evidence(pol_round: Round, vote_value: NilOrVal<ValueId>) -> ValidatorEvidence {
        let signer = signer();
        let key = signer.public_key();
        let address = Address::from_public_key(&key);
        let height = Height::new(42);
        let round = Round::new(3);

        let vote = |value: NilOrVal<ValueId>| {
            let vote = Vote::new_precommit(height, round, value, address);
            let signature = signer.sign(&vote.to_sign_bytes());
            SignedMessage::new(vote, signature)
        };

        let proposal = |byte: u8| {
            let proposal = Proposal::new(
                height,
                round,
                Value::new(BlockHash::repeat_byte(byte)),
                pol_round,
                address,
            );
            let signature = signer.sign(&proposal.to_sign_bytes());
            SignedProposal::new(proposal, signature)
        };

        ValidatorEvidence {
            address,
            double_votes: vec![DoubleVote {
                first: vote(vote_value),
                second: vote(NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x22)))),
            }],
            double_proposals: vec![DoubleProposal {
                first: proposal(0x33),
                second: proposal(0x44),
            }],
            public_key: Some(key),
        }
    }

    fn response_json(validators: Vec<ValidatorEvidence>) -> serde_json::Value {
        let evidence = StoredMisbehaviorEvidence {
            height: Height::new(42),
            validators,
        };
        serde_json::to_value(RpcMisbehaviorEvidenceV2::from(evidence)).unwrap()
    }

    fn json_public_key(message: &serde_json::Value) -> PublicKey {
        let key_hex = message["public_key"].as_str().unwrap();
        let key_bytes: [u8; 32] = hex::decode(key_hex.trim_start_matches("0x"))
            .unwrap()
            .try_into()
            .unwrap();
        PublicKey::from_bytes(key_bytes).unwrap()
    }

    /// Verify one message purely from its JSON, the way an external consumer would.
    fn verify_from_json(message: &serde_json::Value) -> bool {
        let sign_bytes = base64::engine::general_purpose::STANDARD
            .decode(message["sign_bytes"].as_str().unwrap())
            .unwrap();
        let signature_bytes: [u8; 64] = base64::engine::general_purpose::STANDARD
            .decode(message["signature"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();

        let key = json_public_key(message);
        let signature = arc_consensus_types::signing::Signature::from_bytes(signature_bytes);

        signer().verify(&sign_bytes, &signature, &key)
    }

    fn all_messages(json: &serde_json::Value) -> Vec<serde_json::Value> {
        let validator = &json["validators"][0];
        let mut out = Vec::new();
        for pair in ["double_votes", "double_proposals"] {
            for entry in validator[pair].as_array().unwrap() {
                out.push(entry["first"].clone());
                out.push(entry["second"].clone());
            }
        }
        out
    }

    #[test]
    fn every_signature_in_a_pair_verifies_from_the_response_alone() {
        let json = response_json(vec![signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);

        let messages = all_messages(&json);
        assert_eq!(messages.len(), 4, "both messages of both pairs are emitted");

        for message in &messages {
            assert!(
                verify_from_json(message),
                "message must verify from JSON alone: {message}"
            );
            assert_eq!(message["verifiable"], serde_json::json!(true));
        }
    }

    #[test]
    fn flipping_a_sign_bytes_byte_fails_verification() {
        let json = response_json(vec![signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);

        let mut message = all_messages(&json).remove(0);
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(message["sign_bytes"].as_str().unwrap())
            .unwrap();
        bytes[0] ^= 0x01;
        message["sign_bytes"] =
            serde_json::json!(base64::engine::general_purpose::STANDARD.encode(&bytes));

        assert!(!verify_from_json(&message));
    }

    #[test]
    fn pol_round_is_emitted_for_both_nil_and_a_concrete_round() {
        let nil = response_json(vec![signed_evidence(Round::Nil, NilOrVal::Nil)]);
        let proposal = &nil["validators"][0]["double_proposals"][0]["first"];
        assert!(
            proposal.get("pol_round").is_some(),
            "pol_round must be present even when nil"
        );
        assert_eq!(proposal["pol_round"], serde_json::Value::Null);

        let some = response_json(vec![signed_evidence(
            Round::new(2),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);
        assert_eq!(
            some["validators"][0]["double_proposals"][0]["first"]["pol_round"],
            serde_json::json!(2)
        );
    }

    #[test]
    fn nil_prevote_reports_a_null_value_id() {
        let json = response_json(vec![signed_evidence(Round::new(1), NilOrVal::Nil)]);
        let vote = &json["validators"][0]["double_votes"][0]["first"];
        assert_eq!(vote["value_id"], serde_json::Value::Null);
        assert!(verify_from_json(vote));
    }

    #[test]
    fn vote_type_is_a_documented_string_not_a_debug_rendering() {
        let json = response_json(vec![signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);
        assert_eq!(
            json["validators"][0]["double_votes"][0]["first"]["vote_type"],
            serde_json::json!("precommit")
        );
    }

    #[test]
    fn every_message_carries_its_own_height_round_and_address() {
        let json = response_json(vec![signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);

        // The equivocation predicate is only checkable if the second message
        // reports its own height and round rather than inheriting the first's.
        for message in all_messages(&json) {
            assert_eq!(message["height"], serde_json::json!(42));
            assert_eq!(message["round"], serde_json::json!(3));
            assert!(message["validator_address"].is_string());
        }
    }

    #[test]
    fn envelope_carries_the_format_versions() {
        let json = response_json(vec![signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);

        assert_eq!(json["evidence_format_version"], serde_json::json!(2));
        assert_eq!(json["sign_bytes_format"], serde_json::json!("ssz/v1"));

        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "evidence_format_version",
                "height",
                "sign_bytes_format",
                "validators"
            ]
        );
    }

    #[test]
    fn a_record_without_a_key_is_reported_unverifiable() {
        let mut evidence = signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        );
        evidence.public_key = None;

        let json = response_json(vec![evidence]);
        for message in all_messages(&json) {
            assert_eq!(message["public_key"], serde_json::Value::Null);
            assert_eq!(message["verifiable"], serde_json::json!(false));
        }
    }

    #[test]
    fn verifiable_follows_each_messages_own_signed_address() {
        let mut evidence = signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        );

        // Rewrite the second vote's signed address so it no longer matches the
        // stored key, while the parent record still does. The flag sits beside the
        // per-message address, so it has to follow that address and not the parent.
        let stranger = Address::new([0x5a; 20]);
        evidence.double_votes[0].second.message.validator_address = stranger;

        let json = response_json(vec![evidence]);
        let pair = &json["validators"][0]["double_votes"][0];

        assert_eq!(pair["first"]["verifiable"], serde_json::json!(true));
        assert_eq!(pair["second"]["verifiable"], serde_json::json!(false));
        assert_eq!(
            pair["second"]["validator_address"],
            serde_json::to_value(stranger).unwrap()
        );
    }

    #[test]
    fn a_key_that_does_not_derive_the_address_is_reported_unverifiable() {
        let mut evidence = signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        );
        // Key present but belonging to someone else: must not be taken on trust.
        evidence.public_key = Some(PrivateKey::from([0x99; 32]).public_key());

        let json = response_json(vec![evidence]);
        for message in all_messages(&json) {
            assert_eq!(message["verifiable"], serde_json::json!(false));
        }
    }

    /// Golden payload for V1. V1 is a shipped contract, so this pins the whole
    /// document, not just its field names: a change to signature encoding, address
    /// rendering, or a number becoming a string has to fail here.
    ///
    /// `signed_evidence` is deterministic (fixed key, height, round and value
    /// bytes), so the literal below is stable.
    #[test]
    fn v1_payload_is_unchanged_by_the_v2_work() {
        let evidence = StoredMisbehaviorEvidence {
            height: Height::new(42),
            validators: vec![signed_evidence(
                Round::new(1),
                NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
            )],
        };

        let json = serde_json::to_value(RpcMisbehaviorEvidence::from(evidence)).unwrap();

        assert_eq!(
            json,
            serde_json::json!({
                "height": 42,
                "validators": [{
                    "address": "0x1226988ab93582764d7573cf21b72e1d8f05211f",
                    "double_votes": [{
                        "height": 42,
                        "round": 3,
                        "vote_type": "Precommit",
                        "first_signature": "W1XSb76aQpctcTYOI1J0dHURQubLw5JYjJiI31GJ3FR3pOKZrJ4E/Ui6wQ0kFA07Gv68vITxvciAENVO1JEnCQ==",
                        "second_signature": "e/NVNIc6Cv9wptab82fPIhxSqr31jFYk/q/HSnuirAJ06qYzj1Iib4+MGA+62UlqVyvcHKPfr23/3MIP45DGDQ==",
                        "first_value_id": "0x1111111111111111111111111111111111111111111111111111111111111111",
                        "second_value_id": "0x2222222222222222222222222222222222222222222222222222222222222222",
                    }],
                    "double_proposals": [{
                        "height": 42,
                        "round": 3,
                        "first_signature": "Bg5h+0WtsBueckh3rashtD7Vyzahp7PnR2xPNaVg1Db/1HbTMcaJV42IuBM6ZwiPhkkYO0hfpRdr975vaLzjAQ==",
                        "second_signature": "adHugnDb0aHwgmx3PpkzhJfSs1qJLG0BGMGOWh/pnyrQhDzM/1WSI6kHjo+0TuXXpZ6cICGfLxeEyDnFrWtMAA==",
                        "first_value_id": "0x3333333333333333333333333333333333333333333333333333333333333333",
                        "second_value_id": "0x4444444444444444444444444444444444444444444444444444444444444444",
                    }],
                }],
            }),
        );
    }

    /// The JSON `height` / `round` / `vote_type` / `value_id` fields are unsigned
    /// copies of what `sign_bytes` encodes. This pins that following the documented
    /// recipe — decode `sign_bytes` and judge the predicate there — rejects a pair
    /// whose JSON was re-labelled to look like a conflict.
    #[test]
    fn rewritten_json_fields_do_not_make_a_conflict() {
        use arc_consensus_types::Vote;

        let signer = signer();
        let key = signer.public_key();
        let address = Address::from_public_key(&key);
        let round = Round::new(3);

        // Two honest precommits at DIFFERENT heights: not an equivocation.
        let signed = |height: Height, byte: u8| {
            let vote = Vote::new_precommit(
                height,
                round,
                NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(byte))),
                address,
            );
            let signature = signer.sign(&vote.to_sign_bytes());
            SignedMessage::new(vote, signature)
        };

        let evidence = ValidatorEvidence {
            address,
            double_votes: vec![DoubleVote {
                first: signed(Height::new(42), 0x11),
                second: signed(Height::new(43), 0x22),
            }],
            double_proposals: vec![],
            public_key: Some(key),
        };

        let mut json = response_json(vec![evidence]);
        let pair = &mut json["validators"][0]["double_votes"][0];

        // A serving node re-labels the second message's JSON height to match
        // the first, leaving sign_bytes untouched.
        pair["second"]["height"] = serde_json::json!(42);

        assert_eq!(pair["first"]["height"], pair["second"]["height"]);

        let messages = [pair["first"].clone(), pair["second"].clone()];

        // Step 3 of the recipe still passes: the signatures were never touched.
        for message in &messages {
            assert!(
                verify_from_json(message),
                "signatures must still verify over the untouched sign_bytes"
            );
        }

        // Step 5 — the predicate on the decoded bytes — rejects it.
        let decoded = messages.map(|message| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(message["sign_bytes"].as_str().unwrap())
                .unwrap();
            Vote::from_sign_bytes(&bytes).expect("sign_bytes decode as a Vote")
        });

        assert_ne!(
            decoded[0].height, decoded[1].height,
            "the signed heights differ, so this is not a same-step conflict"
        );
        assert_eq!(
            decoded[1].height,
            Height::new(43),
            "the decoded height must be the signed one, not the JSON label"
        );
    }

    /// Steps 1–4 of the documented recipe for one vote, from its JSON alone.
    /// Returns the decoded vote when every step passes.
    fn checked_vote(message: &serde_json::Value) -> Option<Vote> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(message["sign_bytes"].as_str()?)
            .ok()?;
        let vote = Vote::from_sign_bytes(&bytes).ok()?;
        let key_derives_signed_address =
            Address::from_public_key(&json_public_key(message)) == vote.validator_address;

        (message["verifiable"] == serde_json::json!(true)
            && verify_from_json(message)
            && key_derives_signed_address)
            .then_some(vote)
    }

    /// Step 5 of the documented recipe, judged on the decoded votes.
    fn is_equivocation(first: &Vote, second: &Vote) -> bool {
        first.validator_address == second.validator_address
            && first.height == second.height
            && first.round == second.round
            && first.typ == second.typ
            && first.value != second.value
    }

    /// A precommit at height 42, round 3 naming `address`, signed by `signer`, as
    /// the response renders it.
    fn precommit_json(
        signer: &LocalSigningProvider,
        address: Address,
        value: u8,
    ) -> serde_json::Value {
        let vote = Vote::new_precommit(
            Height::new(42),
            Round::new(3),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(value))),
            address,
        );
        let signature = signer.sign(&vote.to_sign_bytes());
        let signed = SignedMessage::new(vote, signature);
        let json = response_json(vec![ValidatorEvidence {
            address,
            double_votes: vec![DoubleVote {
                first: signed.clone(),
                second: signed,
            }],
            double_proposals: vec![],
            public_key: Some(signer.public_key()),
        }]);
        json["validators"][0]["double_votes"][0]["first"].clone()
    }

    #[test]
    fn the_documented_recipe_accepts_a_genuine_pair() {
        let json = response_json(vec![signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);
        let pair = &json["validators"][0]["double_votes"][0];

        let first = checked_vote(&pair["first"]).expect("first passes steps 1–4");
        let second = checked_vote(&pair["second"]).expect("second passes steps 1–4");
        assert!(is_equivocation(&first, &second));
    }

    #[test]
    fn differing_votes_from_two_validators_are_not_an_equivocation() {
        // Ordinary consensus traffic: two validators precommitting different values
        // at the same step. Each message checks out on its own.
        let precommit = |signer: &LocalSigningProvider, value: u8| {
            let address = Address::from_public_key(&signer.public_key());
            checked_vote(&precommit_json(signer, address, value)).expect("passes steps 1–4")
        };
        let first = precommit(&signer(), 0x11);
        let second = precommit(
            &LocalSigningProvider::new(PrivateKey::from([0x42; 32])),
            0x22,
        );

        assert_eq!(
            (&first.height, &first.round, &first.typ),
            (&second.height, &second.round, &second.typ)
        );
        assert_ne!(first.value, second.value);
        assert!(
            !is_equivocation(&first, &second),
            "votes from two validators are not one validator equivocating"
        );
    }

    #[test]
    fn the_key_must_derive_the_signed_address_not_the_json_copy() {
        let signer = signer();
        let key = signer.public_key();

        // Signed by this key, but naming another validator inside the signed bytes.
        let mut message = precommit_json(&signer, Address::new([0x5a; 20]), 0x11);

        // A serving node re-labels the JSON copy to the key's own address and marks
        // the message verifiable.
        message["validator_address"] = serde_json::json!(Address::from_public_key(&key));
        message["verifiable"] = serde_json::json!(true);

        assert!(
            verify_from_json(&message),
            "the signature over sign_bytes is untouched"
        );
        assert!(
            checked_vote(&message).is_none(),
            "step 4 must compare the key against the signed address"
        );
    }

    #[test]
    fn public_key_renders_as_lowercase_0x_hex() {
        let json = response_json(vec![signed_evidence(
            Round::new(1),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0x11))),
        )]);

        let rendered = all_messages(&json)[0]["public_key"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            rendered,
            format!("0x{}", hex::encode(signer().public_key().as_bytes()))
        );
        assert_eq!(rendered, rendered.to_lowercase());
    }
}

#[cfg(test)]
mod tests_rpc_commit_certificate {
    use super::*;
    use arc_consensus_types::commit_http::HttpCommitSignature;

    /// Pins the `GET /commit` response shape: the 4 common fields come from
    /// `HttpCommitCertificate` via `#[serde(flatten)]`, and `proposer` /
    /// `extended` are appended at the top level (no `inner` wrapper).
    #[test]
    fn serializes_with_flat_fields() {
        let cert = RpcCommitCertificate {
            inner: HttpCommitCertificate {
                height: 42,
                round: 3,
                block_hash: ValueId::new(BlockHash::ZERO),
                signatures: vec![HttpCommitSignature {
                    address: Address::default(),
                    signature: vec![0u8; 64],
                }],
            },
            proposer: Address::default(),
            extended: true,
        };
        let value = serde_json::to_value(&cert).unwrap();
        let obj = value.as_object().unwrap();

        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "block_hash",
                "extended",
                "height",
                "proposer",
                "round",
                "signatures"
            ]
        );
        assert!(
            !obj.contains_key("inner"),
            "flatten must inline inner fields"
        );

        let sigs = obj["signatures"].as_array().unwrap();
        assert_eq!(sigs.len(), 1);
        let mut sig_keys: Vec<&str> = sigs[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        sig_keys.sort();
        assert_eq!(sig_keys, vec!["address", "signature"]);
    }

    #[test]
    fn range_reason_http_status_distinguishes_retryable() {
        assert_eq!(
            RpcRangeReason::AboveCurrentHead.status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            RpcRangeReason::Internal.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            RpcRangeReason::Pruned.status_code(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            RpcRangeReason::OverLimit.status_code(),
            StatusCode::BAD_REQUEST
        );
    }
}

#[cfg(test)]
mod tests_rpc_invalid_payload {
    use super::*;
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::payload::{ArcPayloadV1, EncryptedApsStateRoot};
    use arc_consensus_types::B256;
    use arc_shared::assertions::{assert_ok, assert_some};
    use malachitebft_core_types::Round;

    /// Past 2^53, so the golden pins a value a double-based parser would round. Floors to
    /// [`inner_payload`]'s execution timestamp.
    const TIMESTAMP_NANOS: u64 = 1_700_000_123_456_789_012;

    fn inner_payload() -> ExecutionPayloadV3 {
        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::repeat_byte(0x11),
                    fee_recipient: alloy_primitives::Address::repeat_byte(0x22),
                    state_root: B256::repeat_byte(0x33),
                    receipts_root: B256::repeat_byte(0x44),
                    logs_bloom: Default::default(),
                    prev_randao: B256::repeat_byte(0x55),
                    block_number: 9,
                    gas_limit: 30_000_000,
                    gas_used: 21_000,
                    timestamp: 1_700_000_123,
                    extra_data: Default::default(),
                    base_fee_per_gas: alloy_primitives::U256::from(7u64),
                    block_hash: B256::repeat_byte(0x66),
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        }
    }

    fn rendered(payload: ArcPayload) -> serde_json::Value {
        let rpc = RpcInvalidPayload::from(InvalidPayload {
            height: Height::new(5),
            round: Round::new(1),
            proposer_address: Address::new([0x77; 20]),
            payload: Some(payload),
            reason: "engine rejected".to_string(),
        });
        assert_ok!(serde_json::to_value(&rpc))
    }

    /// Pins the `GET /invalid-payloads` entry shape.
    #[test]
    fn entry_exposes_exactly_the_documented_fields() {
        let value = rendered(ArcPayload::Legacy(inner_payload()));
        let mut keys: Vec<&str> = assert_some!(value.as_object())
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["height", "payload", "proposer_address", "reason", "round"]
        );
    }

    #[test]
    fn legacy_payload_renders_as_a_bare_execution_payload_v3() {
        let inner = inner_payload();
        let value = rendered(ArcPayload::Legacy(inner.clone()));

        assert_eq!(value["payload"], assert_ok!(serde_json::to_value(&inner)));

        // No variant key wraps the payload, and no `version` key appears.
        let payload = assert_some!(value["payload"].as_object());
        assert!(!payload.contains_key("Legacy"));
        assert!(!payload.contains_key("version"));
        assert!(payload.contains_key("parentHash"));
    }

    #[test]
    fn v1_payload_renders_execution_fields_flat_beside_its_arc_fields() {
        let inner = inner_payload();
        let fields = ArcHeaderFieldsV1 {
            height: 5,
            fork_id: 2,
            timestamp_nanos: TIMESTAMP_NANOS,
            proposer: Address::new([0x77; 20]),
            encrypted_aps_state_root: EncryptedApsStateRoot::repeat_byte(0xcd),
            next_block_validator_set_hash: B256::repeat_byte(0x88),
        };
        let value = rendered(ArcPayload::V1(ArcPayloadV1::new(inner.clone(), fields)));
        let payload = assert_some!(value["payload"].as_object());

        assert!(!payload.contains_key("V1"));
        assert!(!payload.contains_key("inner"));
        assert_eq!(payload["version"], serde_json::json!("0x1"));

        let arc_fields = assert_ok!(serde_json::to_value(fields));
        let arc_fields = assert_some!(arc_fields.as_object());
        for (key, expected) in arc_fields {
            assert_eq!(payload.get(key), Some(expected), "Arc field {key} moved");
        }

        // Every execution key a Legacy payload exposes is still at the top level with the
        // same value.
        let legacy = rendered(ArcPayload::Legacy(inner));
        let legacy = assert_some!(legacy["payload"].as_object());
        for (key, expected) in legacy {
            assert_eq!(
                payload.get(key),
                Some(expected),
                "execution field {key} moved"
            );
        }
        assert_eq!(payload.len(), legacy.len() + arc_fields.len() + 1);
    }

    /// The whole `GET /invalid-payloads` entry for a `V1` payload.
    ///
    /// A field renamed in `arc-consensus-types`, a casing change, or a byte blob that stops
    /// rendering as `0x` hex all reach this public response without touching this file. The
    /// golden is what makes them fail.
    #[test]
    fn v1_payload_rendering_is_stable() {
        let fields = ArcHeaderFieldsV1 {
            height: 5,
            fork_id: 2,
            timestamp_nanos: TIMESTAMP_NANOS,
            proposer: Address::new([0x77; 20]),
            encrypted_aps_state_root: EncryptedApsStateRoot::repeat_byte(0xcd),
            next_block_validator_set_hash: B256::repeat_byte(0x88),
        };

        goldie::assert_json!(rendered(ArcPayload::V1(ArcPayloadV1::new(
            inner_payload(),
            fields
        ))));
    }

    #[test]
    fn missing_payload_renders_as_null() {
        let rpc = RpcInvalidPayload::from(InvalidPayload::new_without_payload(
            Height::new(5),
            Round::new(1),
            Address::new([0x77; 20]),
            "decode failed",
        ));
        let value = assert_ok!(serde_json::to_value(&rpc));
        assert!(value["payload"].is_null());
    }
}

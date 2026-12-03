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

//! Telemetry-side record types.
//!
//! Most per-height DB categories reuse the CL RPC response types verbatim
//! (ADR-0008 "Payload format"), including `invalid-payloads` with full
//! `ExecutionPayloadV3` (`transactions` / `withdrawals`). A few cannot:
//! - `commit` — the RPC type carries per-vote Ed25519 signature blobs; telemetry
//!   ships signer addresses only (bundle auth is the envelope signature).
//! - `network-state` / `status` — omit `validator_set` (carried only by
//!   `consensus-state`) via typed allowlists, not JSON redaction.
//!
//! This module holds those telemetry-side replacements.

use chrono::{DateTime, Utc};
use malachitebft_app_channel::app::net::{Multiaddr, PeerId};
use serde::{Deserialize, Serialize};

use arc_consensus_types::{
    Address, BlockHash, ConsensusConfig, ExecutionConfig, PruningConfig, RuntimeConfig, ValueId,
    ValueSyncConfig,
};

use crate::request::CommitCertificateInfo;
use crate::rpc::types::{
    RpcAppStatus, RpcLocalNodeInfo, RpcNetworkStateDump, RpcPeerInfo, RpcPendingProposalParts,
};
use crate::utils::sync_state::SyncState;

/// Commit certificate for telemetry: participation without per-vote signatures.
///
/// Mirrors `/commit` except `signatures[{address, signature}]` is replaced by
/// `signers: [Address]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct TelemetryCommitCertificate {
    pub height: u64,
    pub round: i64,
    pub block_hash: ValueId,
    pub proposer: Address,
    pub extended: bool,
    pub signers: Vec<Address>,
}

impl From<CommitCertificateInfo> for TelemetryCommitCertificate {
    fn from(info: CommitCertificateInfo) -> Self {
        Self {
            height: info.certificate.height.as_u64(),
            round: info.certificate.round.as_i64(),
            block_hash: info.certificate.value_id,
            proposer: info.proposer,
            extended: info.certificate_type.is_extended(),
            signers: info
                .certificate
                .commit_signatures
                .into_iter()
                .map(|sig| sig.address)
                .collect(),
        }
    }
}

/// Local CL `/metrics` scrape body shipped as an API record record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct TelemetryMetricsScrape {
    pub body: String,
}

/// Signing backend kind for the config snapshot (no endpoints or TLS paths).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TelemetrySigningMode {
    Local,
    Remote,
}

/// Runtime config snapshot (once per process start).
///
/// Omits secrets: remote-signer endpoints/TLS paths and the telemetry ingest
/// endpoint. Consensus P2P settings (including listen address and persistent
/// peers) are included as configured.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct TelemetryConfigSnapshot {
    pub moniker: String,
    pub prune: PruningConfig,
    pub signing_mode: TelemetrySigningMode,
    pub execution: ExecutionConfig,
    pub consensus: ConsensusConfig,
    pub value_sync: ValueSyncConfig,
    pub runtime: RuntimeConfig,
}

/// `/network-state` for telemetry: same shape as the RPC dump without
/// `validator_set` (sole carrier is `consensus-state`).
#[derive(Serialize)]
pub(crate) struct TelemetryNetworkState {
    pub local_node: RpcLocalNodeInfo,
    pub peers: Vec<RpcPeerInfo>,
    pub persistent_peer_ids: Vec<PeerId>,
    pub persistent_peer_addrs: Vec<Multiaddr>,
}

impl From<RpcNetworkStateDump> for TelemetryNetworkState {
    fn from(dump: RpcNetworkStateDump) -> Self {
        Self {
            local_node: dump.local_node,
            peers: dump.peers,
            persistent_peer_ids: dump.persistent_peer_ids,
            persistent_peer_addrs: dump.persistent_peer_addrs,
        }
    }
}

/// `/status` for telemetry: same shape as the RPC status without `validator_set`.
#[derive(Serialize)]
pub(crate) struct TelemetryAppStatus {
    pub height: u64,
    pub round: i64,
    pub address: Address,
    pub public_key: String,
    pub proposer: Address,
    pub height_start_time: DateTime<Utc>,
    pub prev_payload_hash: Option<BlockHash>,
    pub db_latest_height: u64,
    pub db_earliest_height: u64,
    pub history_min_height: u64,
    pub undecided_blocks_count: usize,
    pub pending_proposal_parts: Vec<RpcPendingProposalParts>,
    pub sync_state: SyncState,
}

impl From<RpcAppStatus> for TelemetryAppStatus {
    fn from(status: RpcAppStatus) -> Self {
        Self {
            height: status.height,
            round: status.round,
            address: status.address,
            public_key: status.public_key,
            proposer: status.proposer,
            height_start_time: status.height_start_time,
            prev_payload_hash: status.prev_payload_hash,
            db_latest_height: status.db_latest_height,
            db_earliest_height: status.db_earliest_height,
            history_min_height: status.history_min_height,
            undecided_blocks_count: status.undecided_blocks_count,
            pending_proposal_parts: status.pending_proposal_parts,
            sync_state: status.sync_state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_and_status_telemetry_omit_validator_set() {
        use std::str::FromStr;

        let network = TelemetryNetworkState {
            local_node: RpcLocalNodeInfo {
                moniker: "v0".into(),
                peer_id: PeerId::random(),
                listen_addr: Multiaddr::from_str("/ip4/127.0.0.1/tcp/27000").unwrap(),
                consensus_address: None,
                is_validator: true,
                persistent_peers_only: false,
                subscribed_topics: vec![],
            },
            peers: vec![],
            persistent_peer_ids: vec![],
            persistent_peer_addrs: vec![],
        };
        let network_json = serde_json::to_value(&network).unwrap();
        assert!(network_json.get("validator_set").is_none());
        assert!(network_json.get("local_node").is_some());

        let status = TelemetryAppStatus {
            height: 1,
            round: 0,
            address: Address::new([0x11; 20]),
            public_key: "0xab".into(),
            proposer: Address::new([0x22; 20]),
            height_start_time: Utc::now(),
            prev_payload_hash: None,
            db_latest_height: 1,
            db_earliest_height: 1,
            history_min_height: 1,
            undecided_blocks_count: 0,
            pending_proposal_parts: vec![],
            sync_state: SyncState::InSync,
        };
        let status_json = serde_json::to_value(&status).unwrap();
        assert!(status_json.get("validator_set").is_none());
        assert_eq!(status_json.get("height"), Some(&serde_json::json!(1)));
    }

    #[test]
    fn commit_certificate_ships_signers_without_signature_blobs() {
        use arc_consensus_types::{
            signing::Signature, BlockHash, CommitCertificateType, Height, Round,
        };
        use malachitebft_core_types::{CommitCertificate, CommitSignature};

        let address = Address::new([0x42; 20]);
        let info = CommitCertificateInfo {
            certificate: CommitCertificate {
                height: Height::new(10),
                round: Round::new(0),
                value_id: ValueId::new(BlockHash::repeat_byte(0xcd)),
                commit_signatures: vec![CommitSignature::new(address, Signature::test())],
            },
            certificate_type: CommitCertificateType::Minimal,
            proposer: Address::new([0x11; 20]),
        };

        let telemetry = TelemetryCommitCertificate::from(info);
        assert_eq!(telemetry.signers, vec![address]);
        assert_eq!(telemetry.height, 10);
        assert_eq!(telemetry.proposer, Address::new([0x11; 20]));
        assert!(!telemetry.extended);

        let json = serde_json::to_string(&telemetry).unwrap();
        assert!(
            !json.contains("\"signature\""),
            "per-vote signature blobs must not appear: {json}"
        );
        assert!(json.contains("\"signers\""));
    }

    #[test]
    fn invalid_payloads_record_ships_full_execution_payload_bytes() {
        use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, B256, U256};
        use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
        use arc_consensus_db::invalid_payloads::{InvalidPayload, StoredInvalidPayloads};
        use arc_consensus_types::payload::ArcPayload;
        use arc_consensus_types::{Height, Round};

        use crate::rpc::types::RpcInvalidPayloads;
        use crate::telemetry::bundle::{RecordCategory, TelemetryRecord};

        let tx = AlloyBytes::from_static(b"pending-calldata-marker");
        let payload = ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: B256::ZERO,
                    fee_recipient: AlloyAddress::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: 1,
                    gas_limit: 30_000_000,
                    gas_used: 21_000,
                    timestamp: 1,
                    extra_data: AlloyBytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::ZERO,
                    transactions: vec![tx],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        };

        let stored = StoredInvalidPayloads {
            height: Height::new(42),
            payloads: vec![InvalidPayload {
                height: Height::new(42),
                round: Round::new(0),
                proposer_address: Address::new([0xaa; 20]),
                payload: Some(ArcPayload::Legacy(payload)),
                reason: "engine rejected".into(),
            }],
        };
        let rpc = RpcInvalidPayloads::from(stored);
        let record =
            TelemetryRecord::new(RecordCategory::InvalidPayloads, 42, &rpc).expect("encode");
        let json = serde_json::to_string(&record).unwrap();
        let tx_hex = hex::encode(b"pending-calldata-marker");
        assert!(
            json.contains(&tx_hex),
            "ADR-0008 requires full tx bytes in invalid-payloads: {json}"
        );
        assert!(
            json.contains("\"transactions\""),
            "transactions field must be present: {json}"
        );

        let absent = StoredInvalidPayloads {
            height: Height::new(43),
            payloads: vec![InvalidPayload {
                height: Height::new(43),
                round: Round::new(1),
                proposer_address: Address::new([0xbb; 20]),
                payload: None,
                reason: "missing payload".into(),
            }],
        };
        let absent_json = serde_json::to_string(
            &TelemetryRecord::new(
                RecordCategory::InvalidPayloads,
                43,
                &RpcInvalidPayloads::from(absent),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            absent_json.contains("\"payload\":null"),
            "absent payload must stay absent: {absent_json}"
        );
    }
}

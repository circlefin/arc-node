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

//! The telemetry bundle: its wire shape, sender JSON octets, and the preimage
//! that gets signed.

use arc_consensus_types::Address;
use base64::prelude::{Engine as _, BASE64_STANDARD};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use sha2::{Digest, Sha256};

use arc_signer::Signature;

/// Monotonic integer schema version carried by every bundle (ADR-0008).
///
/// Bump when the envelope or any record shape changes in a way the ingest
/// service must distinguish.
pub(crate) const TELEMETRY_SCHEMA_VERSION: u32 = 1;

/// Which observability stream a record belongs to. Values match the CL RPC
/// route names so the ingest service can route by category without a mapping
/// table.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RecordCategory {
    Commit,
    ProposalMonitor,
    MisbehaviorEvidence,
    InvalidPayloads,
    ConsensusState,
    NetworkState,
    Status,
    Metrics,
    Config,
}

impl RecordCategory {
    /// API record categories upsert on `(validator address, height, category)`.
    /// Per-height DB (record) categories are append-only. The DB cursor advances
    /// only when a bundle carrying commit certificates is accepted
    /// (`DbBatch::Ready.covered_through`). Config is a snapshot category but is retried until
    /// accepted and does not move the cursor.
    #[cfg(test)]
    pub(crate) fn is_api_record(&self) -> bool {
        matches!(
            self,
            Self::ConsensusState | Self::NetworkState | Self::Status | Self::Metrics
        )
    }

    /// Once-per-process config snapshot category.
    #[cfg(test)]
    pub(crate) fn is_snapshot(&self) -> bool {
        matches!(self, Self::Config)
    }

    /// Wire / log name (`kebab-case`, same as serde).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::ProposalMonitor => "proposal-monitor",
            Self::MisbehaviorEvidence => "misbehavior-evidence",
            Self::InvalidPayloads => "invalid-payloads",
            Self::ConsensusState => "consensus-state",
            Self::NetworkState => "network-state",
            Self::Status => "status",
            Self::Metrics => "metrics",
            Self::Config => "config",
        }
    }
}

/// One per-height record. `payload` carries the same JSON shape the
/// corresponding CL RPC endpoint serves (ADR-0008 "Payload format"), with
/// documented exceptions — see [`super::records`] (`commit` thins vote
/// signatures; `metrics` wraps the scrape body in `{"body": "..."}`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TelemetryRecord {
    pub category: RecordCategory,
    pub height: u64,
    pub payload: serde_json::Value,
}

impl TelemetryRecord {
    pub(crate) fn new<T: Serialize>(
        category: RecordCategory,
        height: u64,
        payload: &T,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self {
            category,
            height,
            payload: serde_json::to_value(payload)?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct NodeVersion {
    pub version: String,
    pub git_commit: String,
}

impl NodeVersion {
    pub(crate) fn current() -> Self {
        Self {
            version: arc_version::SHORT_VERSION.to_string(),
            git_commit: arc_version::GIT_COMMIT_HASH.to_string(),
        }
    }
}

/// The unsigned bundle envelope.
///
/// The signature anchors `(consensus_address, chain_id, height, schema_version,
/// signed_at_unix)` so a bundle cannot be replayed onto another network or
/// attributed to another validator. V1 has no `node_id`; ingest partitions and
/// dedups on `consensus_address`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TelemetryBundle {
    pub schema_version: u32,

    pub consensus_address: Address,
    pub chain_id: u64,
    /// Highest height covered by the records; also selects the verifying validator set.
    pub height: u64,
    /// Unix seconds at sign/build time (ADR-0008 freshness / anti-replay).
    pub signed_at_unix: u64,
    pub node_version: NodeVersion,
    pub records: Vec<TelemetryRecord>,
}

impl TelemetryBundle {
    /// Compact JSON bytes as serialized by this sender.
    ///
    /// These octets are hashed and signed as-is. Ingest verifies the signature
    /// over the sealed bytes and must not re-serialize for a digest (no
    /// cross-language key-order contract).
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    /// `sha256(to_bytes())` — test helper; production hashes in the sender.
    #[cfg(test)]
    pub(crate) fn digest(&self) -> Result<[u8; 32], serde_json::Error> {
        Ok(Sha256::digest(self.to_bytes()?).into())
    }
}

/// Wire envelope: Base64(bundle JSON bytes) + Base64(signature).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SignedTelemetryBundle {
    pub bundle: String,
    pub signature: String,
}

impl SignedTelemetryBundle {
    pub(crate) fn new(bundle_bytes: &[u8], signature: &Signature) -> Self {
        Self {
            bundle: BASE64_STANDARD.encode(bundle_bytes),
            signature: BASE64_STANDARD.encode(signature.to_bytes()),
        }
    }

    /// Decode the Base64 bundle field back to JSON bytes.
    #[cfg(test)]
    pub(crate) fn decode_bundle_bytes(&self) -> Option<Vec<u8>> {
        BASE64_STANDARD.decode(&self.bundle).ok()
    }

    /// Decode and parse the bundle JSON.
    #[cfg(test)]
    pub(crate) fn decode_bundle(&self) -> Option<TelemetryBundle> {
        let bytes = self.decode_bundle_bytes()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Decode the base64 signature back into a [`Signature`].
    #[cfg(test)]
    pub(crate) fn decode_signature(&self) -> Option<Signature> {
        let bytes = BASE64_STANDARD.decode(&self.signature).ok()?;
        let bytes: [u8; 64] = bytes.try_into().ok()?;
        Some(Signature::from_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn test_bundle() -> TelemetryBundle {
        TelemetryBundle {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            consensus_address: Address::new([0x11; 20]),
            chain_id: 1337,
            height: 42,
            signed_at_unix: 1_700_000_000,
            node_version: NodeVersion {
                version: "0.8.0".to_string(),
                git_commit: "deadbeef".to_string(),
            },
            records: vec![TelemetryRecord {
                category: RecordCategory::Commit,
                height: 42,
                payload: json!({"height": 42, "round": 0}),
            }],
        }
    }

    #[test]
    fn to_bytes_are_compact_sender_octets() {
        let bundle = test_bundle();
        let bytes = bundle.to_bytes().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();

        assert_eq!(bytes, serde_json::to_vec(&bundle).unwrap());
        assert!(!text.contains('\n'), "sender octets carry no whitespace");
        // Struct field declaration order (not lexicographic).
        assert!(
            text.find("\"schema_version\"").unwrap() < text.find("\"consensus_address\"").unwrap()
        );
        assert!(
            text.find("\"height\"").unwrap() < text.find("\"signed_at_unix\"").unwrap(),
            "signed_at_unix follows height in sender field order"
        );
        assert!(
            !text.contains("\"node_id\""),
            "V1 must not ship node_id: {text}"
        );
    }

    #[test]
    fn digest_survives_a_serialize_deserialize_round_trip() {
        let bundle = test_bundle();
        let digest = bundle.digest().unwrap();

        let wire = bundle.to_bytes().unwrap();
        let decoded: TelemetryBundle = serde_json::from_slice(&wire).unwrap();

        assert_eq!(
            decoded.digest().unwrap(),
            digest,
            "re-serializing the logical bundle after parse must stay stable"
        );
    }

    #[test]
    fn changing_any_anchored_field_changes_the_digest() {
        let base = test_bundle().digest().unwrap();

        let mut other = test_bundle();
        other.chain_id = 5042;
        assert_ne!(other.digest().unwrap(), base, "chain_id must be anchored");

        let mut other = test_bundle();
        other.consensus_address = Address::new([0x22; 20]);
        assert_ne!(
            other.digest().unwrap(),
            base,
            "consensus_address must be anchored"
        );

        let mut other = test_bundle();
        other.height = 43;
        assert_ne!(other.digest().unwrap(), base, "height must be anchored");

        let mut other = test_bundle();
        other.schema_version = 2;
        assert_ne!(
            other.digest().unwrap(),
            base,
            "schema_version must be anchored"
        );

        let mut other = test_bundle();
        other.signed_at_unix = 1_700_000_001;
        assert_ne!(
            other.digest().unwrap(),
            base,
            "signed_at_unix must be anchored"
        );

        let mut other = test_bundle();
        other.records.clear();
        assert_ne!(other.digest().unwrap(), base, "records must be anchored");
    }

    #[test]
    fn api_and_snapshot_categories_are_classified_correctly() {
        assert!(RecordCategory::ConsensusState.is_api_record());
        assert!(RecordCategory::NetworkState.is_api_record());
        assert!(RecordCategory::Status.is_api_record());
        assert!(RecordCategory::Metrics.is_api_record());
        assert!(!RecordCategory::Config.is_api_record());
        assert!(RecordCategory::Config.is_snapshot());
        assert!(!RecordCategory::ConsensusState.is_snapshot());
        assert!(!RecordCategory::Commit.is_api_record());
        assert!(!RecordCategory::Commit.is_snapshot());
        assert!(!RecordCategory::ProposalMonitor.is_api_record());
        assert!(!RecordCategory::MisbehaviorEvidence.is_api_record());
        assert!(!RecordCategory::InvalidPayloads.is_api_record());
    }

    #[test]
    fn categories_render_as_the_rpc_route_names() {
        let rendered = |c: RecordCategory| serde_json::to_string(&c).unwrap();
        assert_eq!(rendered(RecordCategory::Commit), "\"commit\"");
        assert_eq!(
            rendered(RecordCategory::ProposalMonitor),
            "\"proposal-monitor\""
        );
        assert_eq!(
            rendered(RecordCategory::MisbehaviorEvidence),
            "\"misbehavior-evidence\""
        );
        assert_eq!(
            rendered(RecordCategory::InvalidPayloads),
            "\"invalid-payloads\""
        );
        assert_eq!(
            rendered(RecordCategory::ConsensusState),
            "\"consensus-state\""
        );
        assert_eq!(rendered(RecordCategory::NetworkState), "\"network-state\"");
        assert_eq!(rendered(RecordCategory::Status), "\"status\"");
        assert_eq!(rendered(RecordCategory::Metrics), "\"metrics\"");
        assert_eq!(rendered(RecordCategory::Config), "\"config\"");
    }
}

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

//! Wire mapping for the `arc.signer.v2` watermark contract.
//!
//! The domain type [`SigningMetadata`] lives in `arc-consensus-types`, so the
//! consensus layer can name a signing request without depending on this crate.
//! This module is only the translation to the generated proto.

use arc_consensus_types::signing::{
    is_telemetry_sign_bytes, SigningMetadata, WatermarkTuple, TELEMETRY_SIGN_BYTES_LEN,
};

use crate::error::RemoteSigningError;
use crate::proto::v2::{self as proto_v2, SigningMetadata as WireMetadata};

fn kind_of(metadata: SigningMetadata) -> proto_v2::MessageKind {
    match metadata {
        SigningMetadata::Prevote(_) => proto_v2::MessageKind::Prevote,
        SigningMetadata::Precommit(_) => proto_v2::MessageKind::Precommit,
        SigningMetadata::Proposal(_) => proto_v2::MessageKind::Proposal,
        SigningMetadata::ProposalParts(_) => proto_v2::MessageKind::ProposalParts,
        SigningMetadata::ValidatorProof => proto_v2::MessageKind::ValidatorProof,
        SigningMetadata::Telemetry => proto_v2::MessageKind::Telemetry,
    }
}

/// Translate signing metadata to its wire form.
///
/// Presence is the subtle part: the signer reads round presence to tell "round 0"
/// from "no round", so the tuple maps through `Option` and never through a plain
/// `u64` that would flatten `Some(0)` into an absent field.
pub(crate) fn to_proto(metadata: SigningMetadata) -> WireMetadata {
    let tuple = metadata.tuple();

    WireMetadata {
        kind: kind_of(metadata).into(),
        height: tuple.map(WatermarkTuple::height),
        round: tuple.map(WatermarkTuple::round),
    }
}

/// Refuse a message whose shape the v2 signer would reject for its kind.
///
/// Only telemetry has a shape: the domain tag and a 32-byte digest. Caught here so a
/// malformed request fails as a client defect without a round trip.
pub(crate) fn check_message(
    message: &[u8],
    metadata: SigningMetadata,
) -> Result<(), RemoteSigningError> {
    if matches!(metadata, SigningMetadata::Telemetry) && !is_telemetry_sign_bytes(message) {
        return Err(RemoteSigningError::InvalidMetadata(format!(
            "telemetry message must be the telemetry domain tag and a 32-byte digest \
             ({TELEMETRY_SIGN_BYTES_LEN} bytes), got {} bytes",
            message.len()
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use arc_consensus_types::signing::telemetry_sign_bytes;

    use super::*;

    fn tuple(height: u64, round: i64) -> WatermarkTuple {
        WatermarkTuple::new(height, round).expect("valid tuple")
    }

    #[test]
    fn round_zero_is_present_not_absent() {
        // Round 0 is the first round of every height. Encoding it as an absent
        // field would fail the signer's validation on most requests.
        let proto = to_proto(SigningMetadata::Prevote(tuple(7, 0)));

        assert_eq!(proto.round, Some(0));
        assert_eq!(proto.height, Some(7));
    }

    #[test]
    fn unwatermarked_kinds_carry_no_tuple() {
        for (metadata, kind) in [
            (
                SigningMetadata::ValidatorProof,
                proto_v2::MessageKind::ValidatorProof,
            ),
            (SigningMetadata::Telemetry, proto_v2::MessageKind::Telemetry),
        ] {
            let proto = to_proto(metadata);

            assert_eq!(proto.kind, kind as i32);
            assert_eq!(proto.height, None, "{}", metadata.kind_label());
            assert_eq!(proto.round, None, "{}", metadata.kind_label());
        }
    }

    #[test]
    fn every_kind_maps_to_its_wire_value() {
        let cases = [
            (
                SigningMetadata::Prevote(tuple(1, 0)),
                proto_v2::MessageKind::Prevote,
                "prevote",
            ),
            (
                SigningMetadata::Precommit(tuple(1, 0)),
                proto_v2::MessageKind::Precommit,
                "precommit",
            ),
            (
                SigningMetadata::Proposal(tuple(1, 0)),
                proto_v2::MessageKind::Proposal,
                "proposal",
            ),
            (
                SigningMetadata::ProposalParts(tuple(1, 0)),
                proto_v2::MessageKind::ProposalParts,
                "proposal_parts",
            ),
            (
                SigningMetadata::ValidatorProof,
                proto_v2::MessageKind::ValidatorProof,
                "validator_proof",
            ),
            (
                SigningMetadata::Telemetry,
                proto_v2::MessageKind::Telemetry,
                "telemetry",
            ),
        ];

        for (metadata, expected_kind, expected_label) in cases {
            assert_eq!(metadata.kind_label(), expected_label);
            assert_eq!(to_proto(metadata).kind, expected_kind as i32);
        }
    }

    #[test]
    fn watermarked_kinds_always_carry_a_tuple() {
        let watermarked = [
            SigningMetadata::Prevote(tuple(9, 3)),
            SigningMetadata::Precommit(tuple(9, 3)),
            SigningMetadata::Proposal(tuple(9, 3)),
            SigningMetadata::ProposalParts(tuple(9, 3)),
        ];

        for metadata in watermarked {
            let proto = to_proto(metadata);
            assert_eq!(proto.height, Some(9), "{}", metadata.kind_label());
            assert_eq!(proto.round, Some(3), "{}", metadata.kind_label());
        }
    }

    #[test]
    fn telemetry_must_have_the_signer_shape() {
        assert!(check_message(
            &telemetry_sign_bytes(&[0xab; 32]),
            SigningMetadata::Telemetry
        )
        .is_ok());

        let err = check_message(b"telemetry digest", SigningMetadata::Telemetry)
            .expect_err("a bare message is not telemetry-shaped");
        assert!(
            matches!(err, RemoteSigningError::InvalidMetadata(_)),
            "{err}"
        );
    }

    #[test]
    fn only_telemetry_has_a_message_shape() {
        for metadata in [
            SigningMetadata::Prevote(tuple(1, 0)),
            SigningMetadata::Precommit(tuple(1, 0)),
            SigningMetadata::Proposal(tuple(1, 0)),
            SigningMetadata::ProposalParts(tuple(1, 0)),
            SigningMetadata::ValidatorProof,
        ] {
            assert!(
                check_message(b"opaque", metadata).is_ok(),
                "{}",
                metadata.kind_label()
            );
        }
    }

    #[test]
    fn kind_wire_values_match_the_frozen_contract() {
        // Pinned against the authoritative enum. A renumbering here would
        // silently mis-namespace watermarks on the signer.
        assert_eq!(proto_v2::MessageKind::Unspecified as i32, 0);
        assert_eq!(proto_v2::MessageKind::Prevote as i32, 1);
        assert_eq!(proto_v2::MessageKind::Precommit as i32, 2);
        assert_eq!(proto_v2::MessageKind::Proposal as i32, 3);
        assert_eq!(proto_v2::MessageKind::ProposalParts as i32, 4);
        assert_eq!(proto_v2::MessageKind::ValidatorProof as i32, 5);
        assert_eq!(proto_v2::MessageKind::Telemetry as i32, 6);
    }
}

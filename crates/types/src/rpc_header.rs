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

//! [`ArcRpcHeader`]: how an [`ArcHeader`] is rendered over `eth_` RPC.
//!
//! Arc serves two header shapes on the same endpoints: [`Legacy`][ArcHeader::Legacy], a stock
//! Ethereum header, and [`V1`][ArcHeader::V1], which hashes a version and six
//! [`ArcHeaderFieldsV1`] commitments into its preimage. One RPC type carries both, so a client can
//! recompute `hash` from the response it was served either way.
//!
//! ## JSON
//!
//! The standard [`alloy_rpc_types_eth::Header`] keys flattened, plus, on a V1 block, a top-level
//! `version` and an `arc` object holding the six commitments under the camelCase of their Rust
//! field names. Nesting them keeps generic names like `height` and `proposer` from colliding with a
//! future standard header field. A Legacy block carries neither key, so its JSON is byte-identical
//! to the standard header's.
//!
//! ## Decode accepts any shape, conversion validates
//!
//! A response can arrive as neither shape: a `version` without the commitments, commitments
//! without a `version`, part of the bundle. `Deserialize` accepts any subset, and
//! [`into_arc_header`][ArcRpcHeader::into_arc_header] is where a header has to be a valid Legacy
//! or V1, so the rejection names the keys that disagree. Falling back to Legacy instead would
//! re-derive a different hash, moving the failure to a hash mismatch on the sync path or a stalled
//! follower on the debug import path.
//!
//! Accepting any subset also keeps follow mode from panicking: it imports blocks through reth code
//! that does `serde_json::from_value(json).expect("Block deserialization cannot fail")` in a
//! critical task. An unknown `version` byte is the one shape that still fails to decode, since
//! [`ArcHeaderVersion`] has no variant to hold it.
//!
//! [`ArcPayload`][crate::payload::ArcPayload] validates in `Deserialize` instead, because it
//! decodes an Engine API parameter where an error is returnable.

use alloy_consensus::BlockHeader;
use alloy_network_primitives::HeaderResponse;
use alloy_primitives::{BlockNumber, Bloom, Bytes, Sealed, B64, U256};
use core::ops::Deref;
use reth_primitives_traits::SealedHeader;
use serde::{Deserialize, Serialize};

use crate::header::{
    ArcHeader, ArcHeaderFieldsV1, ArcHeaderVersion, MissingArcFields, OptionalArcFields,
};
use crate::B256;

/// The standard `eth_` RPC block header.
type StandardRpcHeader = alloy_rpc_types_eth::Header<alloy_consensus::Header>;

/// An `eth_` RPC block over [`ArcRpcHeader`], with transactions of type `T`.
///
/// Named here rather than in an execution crate so the integration layer can deserialize an
/// `eth_` block without depending on one.
pub type ArcRpcBlock<T = alloy_rpc_types_eth::Transaction> =
    alloy_rpc_types_eth::Block<T, ArcRpcHeader>;

/// Why [`into_arc_header`][ArcRpcHeader::into_arc_header] rejected a header. It is not Legacy (it
/// carries a `version` or some Arc commitments) yet does not form a valid V1, which needs a
/// `version` and all six commitments. Names the ones this header lacks: a version-only header lists
/// all six, a commitments-only header lists `version`, a partial header lists whatever is absent.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "an Arc V1 RPC header requires a version and all six commitments (height, forkId, \
     timestampNanos, proposer, encryptedApsStateRoot, nextBlockValidatorSetHash); missing {0}"
)]
pub struct ArcHeaderConversionError(MissingArcFields);

/// Validates the wire parts into the bundle a V1 header commits to, or names what a valid V1 needs
/// that these parts lack. Only reached past an `is_legacy_shape` short-circuit, so the missing set
/// is never empty on the error path.
fn v1_bundle(
    version: Option<ArcHeaderVersion>,
    fields: &OptionalArcFields,
) -> Result<ArcHeaderFieldsV1, ArcHeaderConversionError> {
    match (version, fields.into_bundle()) {
        (Some(ArcHeaderVersion::V1), Ok(Some(bundle))) => Ok(bundle),
        _ => {
            let mut missing = Vec::new();
            if version.is_none() {
                missing.push("version");
            }
            missing.extend(fields.absent_keys());
            Err(ArcHeaderConversionError(MissingArcFields::new(missing)))
        }
    }
}

/// An [`ArcHeader`] rendered for `eth_` RPC: the standard header, plus the `version` and Arc
/// commitments of a [`V1`][ArcHeader::V1] block.
///
/// The wire form is loose: `version` and the commitments are whatever the response held, which may
/// not form a valid V1. [`into_arc_header`][Self::into_arc_header] validates them. See the
/// [module documentation](self) for the JSON shape and why decode accepts any shape.
///
/// The fields are private because a caller must not pair a `hash` with commitments it does not
/// commit to. Build one with [`from_sealed_arc_header`][Self::from_sealed_arc_header] or by decoding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArcRpcHeader {
    /// The standard `eth_` header, carrying the block hash the node sealed.
    #[serde(flatten)]
    inner: StandardRpcHeader,
    /// The `version` as decoded: `Some(V1)` on a rendered V1 header, `None` on a Legacy one or when
    /// commitments arrived without a version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<ArcHeaderVersion>,
    /// The Arc commitments under the `arc` key, any subset of the six. A rendered V1 header carries
    /// all six; a Legacy one carries none.
    #[serde(default, skip_serializing_if = "OptionalArcFields::is_empty")]
    arc: OptionalArcFields,
}

impl ArcRpcHeader {
    /// Renders a sealed [`ArcHeader`], keeping its hash verbatim rather than re-deriving one.
    ///
    /// A rendered V1 header carries `version` and all six commitments, so it rebuilds through
    /// [`into_arc_header`][Self::into_arc_header] without error.
    ///
    /// `block_size` is the block's RLP byte length, reported as `size`. It is `None` for a
    /// header-only response, which omits `size`.
    pub fn from_sealed_arc_header(
        header: SealedHeader<ArcHeader>,
        block_size: Option<usize>,
    ) -> Self {
        let (header, hash) = header.split();
        let version = header.version();
        let fields = header.fields();
        // `hash` is the Arc hash, not `hash_slow()` of the standard value being sealed; for V1 they
        // differ on purpose (see module docs).
        let inner = StandardRpcHeader::from_consensus(
            Sealed::new_unchecked(header.into_inner(), hash),
            None,
            block_size.map(U256::from),
        );
        Self {
            inner,
            version,
            arc: fields.map(OptionalArcFields::from).unwrap_or_default(),
        }
    }

    /// Reconstructs the [`ArcHeader`] this response describes, or the reason it is not a valid V1.
    ///
    /// A Legacy response (no `version`, no commitments) rebuilds as
    /// [`Legacy`][ArcHeader::Legacy]. A response with Arc data rebuilds as [`V1`][ArcHeader::V1] only
    /// if `version` and all six commitments are present and agree; otherwise it returns
    /// [`ArcHeaderConversionError`], so an inconsistent response cannot become an [`ArcHeader`]. The
    /// reported [`hash`][Self::hash] is dropped: it is the sender's claim, and the caller can
    /// re-derive it.
    pub fn into_arc_header(self) -> Result<ArcHeader, ArcHeaderConversionError> {
        if self.is_legacy_shape() {
            return Ok(ArcHeader::legacy(self.inner.into_consensus()));
        }
        let Self {
            inner,
            version,
            arc,
        } = self;
        let bundle = v1_bundle(version, &arc)?;
        Ok(ArcHeader::v1(inner.into_consensus(), bundle))
    }

    /// Rebuilds the header for reth's infallible `DebugNode::rpc_to_primitive_block`, degrading an
    /// inconsistent response to [`Legacy`][ArcHeader::Legacy] and returning why.
    ///
    /// Nothing downstream compares the hash the peer served, because reth reseals the block and
    /// recomputes it, so the returned reason is the only record of why the import goes wrong. Every
    /// fallible caller uses [`into_arc_header`][Self::into_arc_header] instead.
    pub fn into_arc_header_degrading(self) -> (ArcHeader, Option<ArcHeaderConversionError>) {
        if self.is_legacy_shape() {
            return (ArcHeader::legacy(self.inner.into_consensus()), None);
        }
        let Self {
            inner,
            version,
            arc,
        } = self;
        match v1_bundle(version, &arc) {
            Ok(bundle) => (ArcHeader::v1(inner.into_consensus(), bundle), None),
            Err(reason) => (ArcHeader::legacy(inner.into_consensus()), Some(reason)),
        }
    }

    /// Neither `version` nor any Arc commitment: what a Legacy header decodes as.
    fn is_legacy_shape(&self) -> bool {
        self.version.is_none() && self.arc.is_empty()
    }

    /// The standard `eth_` header.
    pub const fn inner(&self) -> &StandardRpcHeader {
        &self.inner
    }

    /// The Arc commitments when this is a valid V1 header; `None` for a Legacy header and for any
    /// shape [`into_arc_header`][Self::into_arc_header] would reject.
    pub fn fields(&self) -> Option<ArcHeaderFieldsV1> {
        if self.is_legacy_shape() {
            return None;
        }
        v1_bundle(self.version, &self.arc).ok()
    }

    /// The `version` as decoded: `None` for a Legacy header, `Some(V1)` on a rendered V1 header.
    pub const fn version(&self) -> Option<ArcHeaderVersion> {
        self.version
    }
}

/// Read access to the standard `eth_` header.
///
/// Read the block hash through [`hash`][HeaderResponse::hash]. `hash_slow()` reaches the standard
/// header through this deref and re-derives the standard preimage, which is not a V1 block's hash.
impl Deref for ArcRpcHeader {
    type Target = StandardRpcHeader;

    fn deref(&self) -> &Self::Target {
        self.inner()
    }
}

impl HeaderResponse for ArcRpcHeader {
    fn hash(&self) -> B256 {
        self.inner().hash
    }
}

impl BlockHeader for ArcRpcHeader {
    fn parent_hash(&self) -> B256 {
        self.inner().parent_hash()
    }

    fn ommers_hash(&self) -> B256 {
        self.inner().ommers_hash()
    }

    fn beneficiary(&self) -> alloy_primitives::Address {
        self.inner().beneficiary()
    }

    fn state_root(&self) -> B256 {
        self.inner().state_root()
    }

    fn transactions_root(&self) -> B256 {
        self.inner().transactions_root()
    }

    fn receipts_root(&self) -> B256 {
        self.inner().receipts_root()
    }

    fn withdrawals_root(&self) -> Option<B256> {
        self.inner().withdrawals_root()
    }

    fn logs_bloom(&self) -> Bloom {
        self.inner().logs_bloom()
    }

    fn difficulty(&self) -> U256 {
        self.inner().difficulty()
    }

    fn number(&self) -> BlockNumber {
        self.inner().number()
    }

    fn gas_limit(&self) -> u64 {
        self.inner().gas_limit()
    }

    fn gas_used(&self) -> u64 {
        self.inner().gas_used()
    }

    fn timestamp(&self) -> u64 {
        self.inner().timestamp()
    }

    fn mix_hash(&self) -> Option<B256> {
        self.inner().mix_hash()
    }

    fn nonce(&self) -> Option<B64> {
        self.inner().nonce()
    }

    fn base_fee_per_gas(&self) -> Option<u64> {
        self.inner().base_fee_per_gas()
    }

    fn blob_gas_used(&self) -> Option<u64> {
        self.inner().blob_gas_used()
    }

    fn excess_blob_gas(&self) -> Option<u64> {
        self.inner().excess_blob_gas()
    }

    fn parent_beacon_block_root(&self) -> Option<B256> {
        self.inner().parent_beacon_block_root()
    }

    fn requests_hash(&self) -> Option<B256> {
        self.inner().requests_hash()
    }

    fn block_access_list_hash(&self) -> Option<B256> {
        self.inner().block_access_list_hash()
    }

    fn slot_number(&self) -> Option<u64> {
        self.inner().slot_number()
    }

    fn extra_data(&self) -> &Bytes {
        self.inner().extra_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloy_consensus::Header;
    use arc_shared::assertions::{assert_err, assert_none, assert_ok, assert_some};
    use rstest::rstest;
    use serde_json::{Map, Value};

    use crate::header::EncryptedApsStateRoot;
    use crate::Address;

    /// The six commitment keys, without `version`.
    const ARC_FIELD_KEYS: [&str; 6] = [
        "height",
        "forkId",
        "timestampNanos",
        "proposer",
        "encryptedApsStateRoot",
        "nextBlockValidatorSetHash",
    ];

    /// `version` present, the `arc` bundle removed.
    fn remove_arc(object: &mut Map<String, Value>) {
        object.remove("arc");
    }

    /// The `arc` bundle present, `version` removed.
    fn remove_version(object: &mut Map<String, Value>) {
        object.remove("version");
    }

    /// A partial bundle: two commitments removed from the `arc` object, `version` kept.
    fn remove_two_fields(object: &mut Map<String, Value>) {
        let arc = assert_some!(object.get_mut("arc").and_then(Value::as_object_mut));
        arc.remove("forkId");
        arc.remove("proposer");
    }

    const BLOCK_SIZE: usize = 512;

    /// The optional tail is populated so the flattened serialization exercises it.
    fn standard_header() -> Header {
        Header {
            parent_hash: B256::repeat_byte(0x01),
            state_root: B256::repeat_byte(0x03),
            number: 42,
            gas_limit: 30_000_000,
            gas_used: 15_123_456,
            timestamp: 1_700_000_000,
            base_fee_per_gas: Some(12_345),
            withdrawals_root: Some(B256::repeat_byte(0x11)),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::repeat_byte(0x22)),
            extra_data: Bytes::from_static(b"arc"),
            ..Header::default()
        }
    }

    /// Every field distinct and non-default, so a field read into the wrong slot is visible.
    fn v1_fields() -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: 42,
            fork_id: 7,
            timestamp_nanos: 1_700_000_000_123_456_789,
            proposer: Address::repeat_byte(0x44),
            encrypted_aps_state_root: EncryptedApsStateRoot::new(core::array::from_fn(|i| {
                u8::try_from(i).unwrap_or(0).wrapping_add(1)
            })),
            next_block_validator_set_hash: B256::repeat_byte(0xab),
        }
    }

    fn render(header: ArcHeader) -> ArcRpcHeader {
        let sealed = SealedHeader::new(header.clone(), header.hash_slow());
        ArcRpcHeader::from_sealed_arc_header(sealed, Some(BLOCK_SIZE))
    }

    fn legacy() -> ArcRpcHeader {
        render(ArcHeader::legacy(standard_header()))
    }

    fn v1() -> ArcRpcHeader {
        render(ArcHeader::v1(standard_header(), v1_fields()))
    }

    #[rstest]
    #[case::v1(v1())]
    #[case::legacy(legacy())]
    fn the_rendered_fields_recompute_the_rendered_hash(#[case] rendered: ArcRpcHeader) {
        let hash = rendered.hash();

        assert_eq!(assert_ok!(rendered.into_arc_header()).hash_slow(), hash);
    }

    #[test]
    fn rendering_keeps_the_hash_and_size() {
        let header = ArcHeader::v1(standard_header(), v1_fields());
        let rendered = render(header.clone());

        assert_eq!(rendered.hash(), header.hash_slow());
        assert_eq!(rendered.inner().size, Some(U256::from(BLOCK_SIZE)));
        // The V1 hash commits to the Arc fields, so it must not collide with the standard one.
        assert_ne!(rendered.hash(), standard_header().hash_slow());
    }

    /// The [`BlockHeader`] impl forwards every accessor to the inner header by hand, and reth
    /// serves them through `RpcTypes::Header`. With all fields distinct, a wrong forward (say
    /// `gas_limit` reading `gas_used`) makes that accessor disagree with the inner header.
    #[test]
    fn block_header_accessors_forward_to_the_inner_header() {
        let inner = Header {
            parent_hash: B256::repeat_byte(0x01),
            ommers_hash: B256::repeat_byte(0x02),
            beneficiary: alloy_primitives::Address::repeat_byte(0x03),
            state_root: B256::repeat_byte(0x04),
            transactions_root: B256::repeat_byte(0x05),
            receipts_root: B256::repeat_byte(0x06),
            withdrawals_root: Some(B256::repeat_byte(0x07)),
            logs_bloom: Bloom::repeat_byte(0x08),
            difficulty: U256::from(9u64),
            number: 10,
            gas_limit: 11,
            gas_used: 12,
            timestamp: 13,
            mix_hash: B256::repeat_byte(0x0e),
            nonce: B64::repeat_byte(0x0f),
            base_fee_per_gas: Some(16),
            blob_gas_used: Some(17),
            excess_blob_gas: Some(18),
            parent_beacon_block_root: Some(B256::repeat_byte(0x13)),
            requests_hash: Some(B256::repeat_byte(0x14)),
            extra_data: Bytes::from_static(&[0x15]),
            ..Header::default()
        };
        let rendered = render(ArcHeader::legacy(inner));
        let standard = rendered.inner();

        assert_eq!(rendered.parent_hash(), standard.parent_hash());
        assert_eq!(rendered.ommers_hash(), standard.ommers_hash());
        assert_eq!(rendered.beneficiary(), standard.beneficiary());
        assert_eq!(rendered.state_root(), standard.state_root());
        assert_eq!(rendered.transactions_root(), standard.transactions_root());
        assert_eq!(rendered.receipts_root(), standard.receipts_root());
        assert_eq!(rendered.withdrawals_root(), standard.withdrawals_root());
        assert_eq!(rendered.logs_bloom(), standard.logs_bloom());
        assert_eq!(rendered.difficulty(), standard.difficulty());
        assert_eq!(rendered.number(), standard.number());
        assert_eq!(rendered.gas_limit(), standard.gas_limit());
        assert_eq!(rendered.gas_used(), standard.gas_used());
        assert_eq!(rendered.timestamp(), standard.timestamp());
        assert_eq!(rendered.mix_hash(), standard.mix_hash());
        assert_eq!(rendered.nonce(), standard.nonce());
        assert_eq!(rendered.base_fee_per_gas(), standard.base_fee_per_gas());
        assert_eq!(rendered.blob_gas_used(), standard.blob_gas_used());
        assert_eq!(rendered.excess_blob_gas(), standard.excess_blob_gas());
        assert_eq!(
            rendered.parent_beacon_block_root(),
            standard.parent_beacon_block_root()
        );
        assert_eq!(rendered.requests_hash(), standard.requests_hash());
        assert_eq!(
            rendered.block_access_list_hash(),
            standard.block_access_list_hash()
        );
        assert_eq!(rendered.slot_number(), standard.slot_number());
        assert_eq!(rendered.extra_data(), standard.extra_data());
    }

    #[rstest]
    #[case::v1(v1(), Some(ArcHeaderVersion::V1))]
    #[case::legacy(legacy(), None)]
    fn rendering_carries_the_bundle_only_for_v1(
        #[case] rendered: ArcRpcHeader,
        #[case] expected_version: Option<ArcHeaderVersion>,
    ) {
        assert_eq!(rendered.version(), expected_version);
        assert_eq!(rendered.fields(), expected_version.map(|_| v1_fields()));
    }

    #[rstest]
    #[case::v1(v1())]
    #[case::legacy(legacy())]
    fn serde_round_trip(#[case] rendered: ArcRpcHeader) {
        let json = assert_ok!(serde_json::to_string(&rendered));

        assert_eq!(
            assert_ok!(serde_json::from_str::<ArcRpcHeader>(&json)),
            rendered
        );
    }

    /// The compatibility guarantee: an existing `eth_` consumer sees no new key on a Legacy
    /// block.
    #[test]
    fn legacy_json_is_byte_identical_to_the_standard_header() {
        let rendered = legacy();

        assert_eq!(
            assert_ok!(serde_json::to_string(&rendered)),
            assert_ok!(serde_json::to_string(&rendered.inner()))
        );
    }

    /// Pins the top-level `version` and `arc` keys and the six commitment names inside `arc`, which
    /// are public and permanent.
    ///
    /// Compared as sets: whether [`serde_json`] keeps insertion order or sorts depends on its
    /// `preserve_order` feature, which the workspace build turns on and a lone
    /// `cargo test -p` does not.
    #[test]
    fn v1_json_adds_exactly_the_arc_keys() {
        let v1_json = assert_ok!(serde_json::to_value(v1()));
        let v1_keys = assert_some!(v1_json.as_object());
        let legacy_json = assert_ok!(serde_json::to_value(legacy()));
        let legacy_keys = assert_some!(legacy_json.as_object());

        // V1 adds exactly two top-level keys over Legacy: `version` and `arc`.
        let mut added: Vec<&str> = v1_keys
            .keys()
            .map(String::as_str)
            .filter(|key| !legacy_keys.contains_key(*key))
            .collect();
        added.sort_unstable();
        assert_eq!(added, ["arc", "version"]);

        // The six commitment names live inside the `arc` object.
        let arc = assert_some!(v1_keys.get("arc").and_then(Value::as_object));
        let mut arc_keys: Vec<&str> = arc.keys().map(String::as_str).collect();
        arc_keys.sort_unstable();
        let mut expected_fields = ARC_FIELD_KEYS;
        expected_fields.sort_unstable();
        assert_eq!(arc_keys, expected_fields);

        // `hash` commits to the Arc fields, so the two renderings must differ there.
        for key in legacy_keys.keys().filter(|key| key.as_str() != "hash") {
            assert_eq!(v1_keys.get(key), legacy_keys.get(key), "{key} differs");
        }
    }

    /// A response carrying no Arc key must still decode.
    #[test]
    fn json_without_the_arc_keys_decodes_as_legacy() {
        let json = assert_ok!(serde_json::to_string(&legacy().inner()));

        let decoded = assert_ok!(serde_json::from_str::<ArcRpcHeader>(&json));

        assert_eq!(decoded.fields(), None);
        assert_eq!(decoded, legacy());
    }

    /// The regression this guards is a panic in reth's `rpc-ws consensus client` critical task,
    /// which decodes an `eth_` block with an `expect`. So each inconsistent shape must decode without
    /// erroring, and only then be rejected by
    /// [`into_arc_header`][ArcRpcHeader::into_arc_header] with a reason that names the disagreeing
    /// fields. It must also round-trip through `Serialize` as the same inconsistent shape.
    #[rstest]
    // A version with no commitments is missing all six.
    #[case::version_without_the_bundle(
        remove_arc,
        "missing height, forkId, timestampNanos, proposer, encryptedApsStateRoot, \
         nextBlockValidatorSetHash"
    )]
    // A full bundle with no version is missing only the version.
    #[case::bundle_without_a_version(remove_version, "missing version")]
    // A partial bundle names the commitments it dropped.
    #[case::partial_bundle(remove_two_fields, "missing forkId, proposer")]
    fn an_inconsistent_shape_decodes_without_erroring_and_into_arc_header_rejects_it(
        #[case] mutate: fn(&mut Map<String, Value>),
        #[case] expected_message: &str,
    ) {
        let mut value = assert_ok!(serde_json::to_value(v1()));
        mutate(assert_some!(value.as_object_mut()));

        // Decode must not error: erroring here is what panics reth's critical task.
        let header = assert_ok!(serde_json::from_value::<ArcRpcHeader>(value));
        assert_none!(header.fields());

        // The message names exactly the keys a valid V1 needs that this shape dropped.
        let err = assert_err!(header.clone().into_arc_header());
        assert!(
            err.to_string().contains(expected_message),
            "unexpected reason: {err}"
        );

        // Serialize round-trips the inconsistent shape rather than dropping to Legacy or panicking.
        let json = assert_ok!(serde_json::to_string(&header));
        assert_eq!(
            assert_ok!(serde_json::from_str::<ArcRpcHeader>(&json)),
            header
        );
    }

    /// The degraded header hashes to something other than the hash the response reported, so it
    /// cannot import as the block the peer served.
    #[rstest]
    #[case::version_without_the_bundle(remove_arc)]
    #[case::bundle_without_a_version(remove_version)]
    #[case::partial_bundle(remove_two_fields)]
    fn degrading_an_inconsistent_shape_returns_legacy_and_the_reason(
        #[case] mutate: fn(&mut Map<String, Value>),
    ) {
        let mut value = assert_ok!(serde_json::to_value(v1()));
        mutate(assert_some!(value.as_object_mut()));
        let header = assert_ok!(serde_json::from_value::<ArcRpcHeader>(value));
        let served_hash = header.hash();
        let expected_reason = assert_err!(header.clone().into_arc_header());

        let (degraded, reason) = header.into_arc_header_degrading();

        assert_eq!(degraded.version(), None);
        assert_ne!(degraded.hash_slow(), served_hash);
        assert_eq!(assert_some!(reason), expected_reason);
    }

    #[rstest]
    #[case::v1(v1())]
    #[case::legacy(legacy())]
    fn degrading_leaves_a_clean_variant_alone(#[case] rendered: ArcRpcHeader) {
        let expected = assert_ok!(rendered.clone().into_arc_header());

        let (header, reason) = rendered.into_arc_header_degrading();

        assert_eq!(header, expected);
        assert_none!(reason);
    }

    /// An unknown version byte is not an inconsistent shape: [`ArcHeaderVersion`] itself rejects it, so
    /// this stays a decode error rather than decoding at all.
    #[test]
    fn json_rejects_an_unknown_version() {
        let mut value = assert_ok!(serde_json::to_value(v1()));
        assert_some!(value.as_object_mut()).insert("version".into(), serde_json::json!("0x2"));

        let err = assert_err!(serde_json::from_value::<ArcRpcHeader>(value));
        assert!(
            err.to_string()
                .contains("unknown ArcHeader version byte: 2"),
            "unexpected error: {err}"
        );
    }

    /// The `eth_` block flattens the header again, so the nested flatten has to survive in
    /// place and not only on its own.
    #[rstest]
    #[case::v1(v1())]
    #[case::legacy(legacy())]
    fn serde_round_trip_inside_a_block(#[case] header: ArcRpcHeader) {
        let block = ArcRpcBlock::empty(header);

        let json = assert_ok!(serde_json::to_string(&block));

        assert_eq!(
            assert_ok!(serde_json::from_str::<ArcRpcBlock>(&json)),
            block
        );
    }
}

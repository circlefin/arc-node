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

//! [`ArcHeader`] — Arc's block header.
//!
//! [`ArcHeader`] is an enum whose variant is the single source of truth for the
//! header layout:
//!
//! - [`ArcHeader::Legacy`] - a stock Ethereum [`Header`]. Used for headers produced before Arc's
//!   versioned layout existed.
//! - [`ArcHeader::V1`] - an [`ArcHeaderV1`]: a standard Ethereum [`Header`]
//!   extended with the Arc-specific consensus commitments carried as extra
//!   header fields (height, fork id, consensus timestamp, proposer, sealed private state
//!   root, and the next-block validator set commitment).
//!
//! [`version`][ArcHeader::version] derives an [`Option<ArcHeaderVersion>`] from the
//! variant (`None` for Legacy, `Some(V1)` for V1).
//!
//! ## Hashing
//!
//! [`hash_slow`][ArcHeader::hash_slow] is `keccak256(rlp(header))`, exactly how
//! [`alloy_consensus::Header::hash_slow`] derives an Ethereum block hash.
//!
//! For [`ArcHeader::Legacy`] the RLP is the canonical Ethereum header encoding,
//! so the hash is identical to the stock header's.
//!
//! For [`ArcHeader::V1`] the RLP is a single **flat list** whose fields are laid
//! out **version-first**:
//!
//! ```text
//! rlp([ version, height, fork_id, timestamp_nanos, proposer,
//!       encrypted_aps_state_root, next_block_validator_set_hash,
//!       <standard Ethereum header fields...> ])
//! ```
//!
//! The Arc fields lead and the canonical Ethereum header fields follow as the
//! remainder. Placing [`version`][ArcHeaderVersion] first makes the header an
//! IETF-style versioned structure: a decoder reads the version before
//! interpreting anything after it, so future layouts change by adding a variant
//! and a decode arm rather than by reworking the wire format.
//!
//! The standard fields are produced by re-using alloy's own [`Header`] encoder
//! and stripping its outer list header, so that portion of the encoding cannot
//! drift from the canonical Ethereum header layout. Decoding reverses this: the
//! leading Arc fields are decoded structurally, then the remaining bytes — which
//! are exactly the standard header's field encodings — are reframed as a
//! self-contained list and decoded through [`Header::decode`].
//!
//! Front-loading the Arc fields (rather than appending them) lets variable-width
//! fields such as `fork_id` and `timestamp_nanos` decode unambiguously: the
//! standard header, whose own tail carries a variable number of optional fields,
//! is always the final run of bytes and is consumed whole.
//!
//! ## Recognizing the variant on the wire
//!
//! Both variants are bare RLP lists with no enclosing tag, so [`ArcHeader::decode`]
//! peeks the first payload byte: a V1 header leads with the [`version`][ArcHeaderVersion] integer
//! (`1`, encoded as a single byte `< 0x80`), a Legacy header with `parent_hash`, a 32-byte string
//! (prefix `0xa0`, `>= 0x80`). RLP puts those in disjoint ranges, so `first < 0x80` is an exact
//! test as long as every version stays in `1..=0x7f`: at `0` RLP emits the empty string
//! `0x80`, and above `0x7f` a two-byte `0x81 v`, both of which read as Legacy.
//! `mapped_version_bytes_round_trip_inside_the_dispatch_range` holds every discriminant
//! to that range.
//!
//! ## Storage compatibility ([`Compact`])
//!
//! [`Compact`] is the execution layer's on-disk header format, for both the MDBX
//! `Headers` table and the static-file segment. Header rows written before this
//! type existed are bare [`Header`] records, so [`ArcHeader::Legacy`] encodes as
//! **exactly those bytes, with no added tag** — stored rows decode unchanged, with
//! no migration. Versioned records are marked instead by a leading
//! `VERSIONED_COMPACT_TAG` that no bare [`Header`] record can begin with, followed by
//! the [`ArcHeaderVersion`] byte.
//!
//! The cost of an untagged legacy encoding is that a corrupt record is
//! indistinguishable from a legacy one, rather than being reported as an unknown
//! variant: it decodes as [`Legacy`][ArcHeader::Legacy], fails inside reth's decoder,
//! or — when its first byte is the sentinel but the version is unknown or the record
//! is shorter than the Arc field prefix — panics in ours, because [`Compact`] cannot
//! return an error. That is the same trade the SSZ encoding already makes for the same
//! reason — see [`ArcPayload`][crate::payload::ArcPayload].
//!
//! Those untagged guarantees cover RLP and [`Compact`] only. This type's [`Serialize`] and
//! [`Deserialize`] derives exist because reth's block-header abstraction requires
//! them, and they emit serde's external tag (`{"Legacy": …}`), so a Legacy value is
//! not interchangeable with a stock [`Header`]. Nothing may treat that shape as a
//! compatibility surface — no header goes on a wire. A payload does, so
//! [`ArcPayload`][crate::payload::ArcPayload] makes the opposite choice and serializes
//! flat.

use std::time::Duration;

use alloy_consensus::{BlockHeader, Header};
use alloy_primitives::{keccak256, BlockNumber, Bloom, Bytes, FixedBytes, Sealable, B64, U256};
use alloy_rlp::{
    length_of_length, BufMut, Decodable, Encodable, Error as RlpError, Header as RlpHeader,
};
use reth_codecs::Compact;
use reth_primitives_traits::InMemorySize;
use serde::{Deserialize, Serialize};

use crate::{Address, ForkVersion, B256};

/// Plaintext length of the private state root — a 32-byte `B256` Merkle root.
const STATE_ROOT_LEN: usize = size_of::<B256>();

/// Byte length of the AES-256-GCM authentication tag.
const AES_256_GCM_TAG_LEN: usize = 16;

/// Byte length of the AES-256-GCM nonce.
const AES_256_GCM_NONCE_LEN: usize = 12;

/// Byte length of a serialized [`ArcHeaderFieldsV1::encrypted_aps_state_root`]: the
/// AES-256-GCM ciphertext of the 32-byte state root (ciphertext length equals the
/// plaintext length) followed by the 16-byte GCM authentication tag, then the
/// 12-byte GCM nonce.
pub const ENCRYPTED_APS_STATE_ROOT_LEN: usize =
    STATE_ROOT_LEN + AES_256_GCM_TAG_LEN + AES_256_GCM_NONCE_LEN;

/// The encrypted private state root as it appears on the wire and in JSON.
///
/// A [`FixedBytes`] rather than a bare array so that JSON renders it as `0x`-prefixed hex,
/// the same as every other byte blob Arc reports.
pub type EncryptedApsStateRoot = FixedBytes<ENCRYPTED_APS_STATE_ROOT_LEN>;

/// Byte length of the fixed Arc field prefix in an [`ArcHeaderV1`]'s [`Compact`]
/// encoding: `height` (`u64`) + `fork_id` ([`ForkVersion`]) + `timestamp_nanos`
/// (`u64`) + `proposer` ([`Address`]) + `encrypted_aps_state_root` +
/// `next_block_validator_set_hash` ([`B256`]). The variable-length standard [`Header`]
/// follows this prefix.
const V1_ARC_FIELDS_COMPACT_LEN: usize = size_of::<u64>()
    + size_of::<ForkVersion>()
    + size_of::<u64>()
    + size_of::<Address>()
    + ENCRYPTED_APS_STATE_ROOT_LEN
    + size_of::<B256>();

/// Leading byte marking a versioned [`ArcHeader`] [`Compact`] record, followed by the
/// [`ArcHeaderVersion`] discriminant.
///
/// [`ArcHeader::Legacy`] records carry no prefix: they are the bare [`Header`] compact
/// encoding, byte-identical to every header row already on disk, so stored rows decode
/// with no migration. Every versioned record is `0xFF || version || fields || header`.
///
/// One sentinel with an explicit version byte, rather than a distinct sentinel per
/// layout: only the sentinel has to dodge the legacy flag byte, so a new layout costs a
/// discriminant instead of a code point, and Compact shares [`ArcHeaderVersion`] with RLP
/// rather than growing a numbering of its own. The trade is one byte per stored header.
///
/// The sentinel is unreachable for a bare [`Header`]. reth encodes one behind a
/// 4-byte `modular_bitfield` flag prefix whose first byte packs, from bit 0:
/// `withdrawals_root.is_some()` (1 bit), `difficulty_len` (6 bits) and the low bit
/// of `number_len`. `difficulty_len` is a [`U256`] byte length, so it cannot exceed
/// 32, bounding the byte to `1 | (32 << 1) | 0x80` — that is, to `0x00..=0x41` or
/// `0x80..=0xC1`. `0xFF` lies outside both ranges for every possible [`Header`],
/// not merely for Arc's, and so does everything in `0x42..=0x7F` and `0xC2..=0xFE`
/// should a second sentinel ever be wanted. Pinned by
/// `legacy_compact_first_byte_cannot_be_the_versioned_tag`.
pub(crate) const VERSIONED_COMPACT_TAG: u8 = 0xFF;

/// Width of the `0xFF || version` prefix on a versioned [`Compact`] record.
const VERSIONED_COMPACT_PREFIX_LEN: usize = 2;

/// Version of the [`ArcHeaderV1`] wire layout.
///
/// Leads the RLP header, so [`ArcHeader::decode`] reads it before interpreting
/// anything after it, and JSON and [`Compact`] carry the same byte.
///
/// Payload SSZ does not: it is framed by
/// [`ArcPayloadVersion`][crate::payload::ArcPayloadVersion], which numbers layouts in its own
/// sequence. The payload of a `V1` header leads with `0x01` too, but a Legacy payload also leads
/// with a byte (`0x00`) where a Legacy header carries none. Do not convert between the two by
/// number.
///
/// New layouts add a variant and a decode arm; `V1` is the only one defined today. The RLP
/// dispatch above claims `0` and everything over `0x7f`, leaving `1..=0x7f`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(strum_macros::VariantArray))]
pub enum ArcHeaderVersion {
    /// Version 1: the initial versioned Arc header layout.
    V1,
}

impl ArcHeaderVersion {
    /// The discriminant RLP, JSON and the byte after [`VERSIONED_COMPACT_TAG`] all write.
    ///
    /// A new variant needs a byte here and an arm in [`Self::from_byte`].
    pub(crate) const fn as_byte(self) -> u8 {
        match self {
            Self::V1 => 1,
        }
    }

    /// The version `byte` names, or `None` if no known layout claims it.
    ///
    /// `const` so callers can dispatch on it in a `const` context.
    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::V1),
            _ => None,
        }
    }
}

/// Error returned when decoding an [`ArcHeaderVersion`] from an unknown byte.
#[derive(Debug, thiserror::Error)]
#[error("unknown ArcHeader version byte: {0}")]
pub struct UnknownArcHeaderVersion(pub u8);

impl TryFrom<u8> for ArcHeaderVersion {
    type Error = UnknownArcHeaderVersion;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_byte(value).ok_or(UnknownArcHeaderVersion(value))
    }
}

impl Encodable for ArcHeaderVersion {
    fn encode(&self, out: &mut dyn BufMut) {
        self.as_byte().encode(out);
    }

    fn length(&self) -> usize {
        self.as_byte().length()
    }
}

impl Decodable for ArcHeaderVersion {
    fn decode(buf: &mut &[u8]) -> Result<Self, RlpError> {
        let byte = u8::decode(buf)?;
        Self::try_from(byte).map_err(|_| RlpError::Custom("unknown ArcHeader version"))
    }
}

// Serde: the discriminant byte, so JSON carries the same value as RLP and
// `Compact`. A derived impl would emit the variant name instead.
impl Serialize for ArcHeaderVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        alloy_serde::quantity::serialize(&self.as_byte(), serializer)
    }
}

impl<'de> Deserialize<'de> for ArcHeaderVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let byte: u8 = alloy_serde::quantity::deserialize(deserializer)?;
        Self::try_from(byte).map_err(serde::de::Error::custom)
    }
}

/// The Arc commitments carried by [`ArcHeaderV1`] and the V1
/// [`ArcPayload`][crate::payload::ArcPayload], shared so the two cannot drift apart.
/// The version is implied by the variant and lives in the enclosing container, not here.
///
/// Also the SSZ unit of the V1 payload: every field is fixed-width, so SSZ inlines the
/// bundle and the wire layout is the field order below. Frozen once V1 ships — a field
/// added here would move the RLP and SSZ layouts and the block hash under existing blocks,
/// so a new field arrives as an `ArcHeaderFieldsV2` bundle alongside `ArcHeaderV2`,
/// `ArcPayloadV2` and a new [`ArcHeaderVersion`], never as an edit to this struct. See the
/// layout table in the [payload module docs][crate::payload].
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    ssz_derive::Encode,
    ssz_derive::Decode,
)]
#[serde(rename_all = "camelCase")]
pub struct ArcHeaderFieldsV1 {
    /// Consensus-layer block height.
    ///
    /// Carried independently of the execution header's `block_number` so consensus
    /// commits its own height rather than relying on the execution number, but the
    /// two must be equal today, enforced by
    /// [`validate`][Self::validate]. They may
    /// diverge under a future ruleset (e.g. multi-proposer), which is what keeps
    /// the field separate.
    #[serde(with = "alloy_serde::quantity")]
    pub height: u64,
    /// Consensus-layer fork id active at this block's height.
    ///
    /// Must be zero, enforced by [`validate`][Self::validate]: no fork schedule assigns ids.
    #[serde(with = "alloy_serde::quantity")]
    pub fork_id: ForkVersion,
    /// Consensus-layer block timestamp, in nanoseconds since the Unix epoch. A `u64` of
    /// nanoseconds runs out in 2554.
    ///
    /// Finer-grained than the execution header's second-resolution timestamp but not
    /// independent of it: under Arc's single-timestamp model the execution timestamp is
    /// the whole-second floor of this value, enforced by
    /// [`validate`][Self::validate].
    #[serde(with = "alloy_serde::quantity")]
    pub timestamp_nanos: u64,
    /// Address of the validator that proposed this block.
    pub proposer: Address,
    /// Reserved for the encrypted private (APS) state root, sized for AES-256-GCM: 48-byte
    /// ciphertext and tag, then the 12-byte nonce. Must be zero, enforced by
    /// [`validate`][Self::validate].
    pub encrypted_aps_state_root: EncryptedApsStateRoot,
    /// Hash of the registry's active validator set read on the state after this block executes.
    /// The consensus layer loads this set for the next height (see
    /// [`ValidatorSet::hash`][crate::ValidatorSet::hash]).
    pub next_block_validator_set_hash: B256,
}

/// The six Arc commitment keys, each optional. A flattened `Option<ArcHeaderFieldsV1>` would
/// collapse a partial or malformed bundle to `None`. Separate `Option`s keep a partial bundle
/// distinguishable and still surface a malformed value as an error.
///
/// Shared by [`ArcPayload`][crate::payload::ArcPayload] and
/// [`ArcRpcHeader`][crate::rpc_header::ArcRpcHeader], which read the keys the same way but reject an
/// inconsistent shape differently. Do not fold them into one strict decoder: that reintroduces a panic on
/// the RPC path (see the [`ArcRpcHeader`][crate::rpc_header::ArcRpcHeader] module docs). `Serialize`
/// skips absent keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OptionalArcFields {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "alloy_serde::quantity::opt"
    )]
    height: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "alloy_serde::quantity::opt"
    )]
    fork_id: Option<ForkVersion>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "alloy_serde::quantity::opt"
    )]
    timestamp_nanos: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proposer: Option<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_aps_state_root: Option<EncryptedApsStateRoot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_block_validator_set_hash: Option<B256>,
}

/// The Arc keys a body left out when it carried part of the bundle. Formatted by the caller, so
/// each names its own type in the message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}", .0.join(", "))]
pub(crate) struct MissingArcFields(Vec<&'static str>);

impl MissingArcFields {
    /// Wraps a caller-built key list, for a reason that spans more than the six commitments.
    pub(crate) fn new(keys: Vec<&'static str>) -> Self {
        Self(keys)
    }
}

impl OptionalArcFields {
    /// No Arc key present. On the wire an empty bundle is indistinguishable from an absent one.
    pub(crate) fn is_empty(&self) -> bool {
        self.height.is_none()
            && self.fork_id.is_none()
            && self.timestamp_nanos.is_none()
            && self.proposer.is_none()
            && self.encrypted_aps_state_root.is_none()
            && self.next_block_validator_set_hash.is_none()
    }

    /// `None` when the body carried no Arc key. Part of a bundle is an error.
    pub(crate) fn into_bundle(self) -> Result<Option<ArcHeaderFieldsV1>, MissingArcFields> {
        match (
            self.height,
            self.fork_id,
            self.timestamp_nanos,
            self.proposer,
            self.encrypted_aps_state_root,
            self.next_block_validator_set_hash,
        ) {
            (None, None, None, None, None, None) => Ok(None),
            (
                Some(height),
                Some(fork_id),
                Some(timestamp_nanos),
                Some(proposer),
                Some(encrypted_aps_state_root),
                Some(next_block_validator_set_hash),
            ) => Ok(Some(ArcHeaderFieldsV1 {
                height,
                fork_id,
                timestamp_nanos,
                proposer,
                encrypted_aps_state_root,
                next_block_validator_set_hash,
            })),
            _ => Err(MissingArcFields(self.absent_keys())),
        }
    }

    /// The keys the body did not carry, in the bundle's field order.
    pub(crate) fn absent_keys(&self) -> Vec<&'static str> {
        [
            ("height", self.height.is_none()),
            ("forkId", self.fork_id.is_none()),
            ("timestampNanos", self.timestamp_nanos.is_none()),
            ("proposer", self.proposer.is_none()),
            (
                "encryptedApsStateRoot",
                self.encrypted_aps_state_root.is_none(),
            ),
            (
                "nextBlockValidatorSetHash",
                self.next_block_validator_set_hash.is_none(),
            ),
        ]
        .into_iter()
        .filter_map(|(key, absent)| absent.then_some(key))
        .collect()
    }
}

/// A complete bundle renders as every key present, so a rendered V1 header carries all six.
impl From<ArcHeaderFieldsV1> for OptionalArcFields {
    fn from(fields: ArcHeaderFieldsV1) -> Self {
        Self {
            height: Some(fields.height),
            fork_id: Some(fields.fork_id),
            timestamp_nanos: Some(fields.timestamp_nanos),
            proposer: Some(fields.proposer),
            encrypted_aps_state_root: Some(fields.encrypted_aps_state_root),
            next_block_validator_set_hash: Some(fields.next_block_validator_set_hash),
        }
    }
}

/// A V1 header's Arc fields break a rule [`ArcHeaderFieldsV1::validate`] enforces.
///
/// A header that breaks any of them still hashes consistently, so nothing but an explicit check
/// rejects one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArcHeaderFieldsError {
    /// The consensus height disagrees with the execution block number.
    #[error("consensus height {height} disagrees with execution block number {block_number}")]
    HeightMismatch { height: u64, block_number: u64 },
    /// The execution timestamp is not the whole-second floor of `timestamp_nanos`.
    #[error(
        "execution timestamp {execution_seconds}s disagrees with consensus timestamp \
         {timestamp_nanos}ns (expected {expected_seconds}s)"
    )]
    TimestampMismatch {
        execution_seconds: u64,
        timestamp_nanos: u64,
        expected_seconds: u64,
    },
    /// `fork_id` is not zero. No fork schedule assigns ids, so zero is the only valid value.
    #[error("fork id {0} is not zero")]
    NonZeroForkId(ForkVersion),
    /// `encrypted_aps_state_root` is not zero. Nothing produces one, so zero is the only valid
    /// value.
    #[error("encrypted APS state root is not zero")]
    NonZeroEncryptedApsStateRoot,
}

impl ArcHeaderFieldsV1 {
    /// Ties these fields to the standard execution header they sit beside, and rejects values no
    /// producer stamps:
    /// - [`height`][Self::height] equals `block_number`.
    /// - `execution_seconds` is the whole-second floor of
    ///   [`timestamp_nanos`][Self::timestamp_nanos]. Proposers must derive one timestamp from the
    ///   other rather than sample the clock twice.
    /// - [`fork_id`][Self::fork_id] and
    ///   [`encrypted_aps_state_root`][Self::encrypted_aps_state_root] are zero.
    ///
    /// Every ingress path runs this, not only `engine_newPayload`: header validation calls it
    /// through [`ArcHeaderFieldsView`], which covers pipeline sync, and
    /// [`ArcPayload::validate`][crate::payload::ArcPayload::validate] calls it for a payload.
    pub fn validate(
        &self,
        block_number: u64,
        execution_seconds: u64,
    ) -> Result<(), ArcHeaderFieldsError> {
        // TODO: consensus height and execution block number coincide today, so equality is the
        // invariant. Should they be allowed to diverge (e.g. under multi-proposer), replace this
        // with the height-to-block-number rule that supersedes it rather than dropping the check.
        if self.height != block_number {
            return Err(ArcHeaderFieldsError::HeightMismatch {
                height: self.height,
                block_number,
            });
        }

        // TODO: this only ties the two timestamps to each other. Per
        // `docs/adr/0006-proposer-timestamp-validation.md` a proposer stamps
        // `max(parent.timestamp, now())` and validators bound the result against their own clock, so
        // `timestamp_nanos` must also be at least the parent's and no more than the skew threshold
        // ahead. Both need the parent, which this function does not take.
        //
        // Floor nanos to whole seconds via std's own conversion, so there is no magic constant.
        // `Duration::from_nanos` cannot overflow for a `u64`.
        let expected_seconds = Duration::from_nanos(self.timestamp_nanos).as_secs();
        if execution_seconds != expected_seconds {
            return Err(ArcHeaderFieldsError::TimestampMismatch {
                execution_seconds,
                timestamp_nanos: self.timestamp_nanos,
                expected_seconds,
            });
        }

        // TODO: check `fork_id` against a fork schedule once one assigns ids.
        if self.fork_id != 0 {
            return Err(ArcHeaderFieldsError::NonZeroForkId(self.fork_id));
        }

        if !self.encrypted_aps_state_root.is_zero() {
            return Err(ArcHeaderFieldsError::NonZeroEncryptedApsStateRoot);
        }

        Ok(())
    }
}

/// Reads the Arc consensus fields off a header whose concrete type is not known.
///
/// Reth's `HeaderValidator<H>` is generic over `H: BlockHeader`, which cannot see an [`ArcHeader`]'s
/// variant. This gives such code the one thing it needs to apply the V1 rules.
pub trait ArcHeaderFieldsView {
    /// The Arc fields of a V1 header; `None` for any header carrying none.
    fn arc_fields(&self) -> Option<ArcHeaderFieldsV1>;
}

impl ArcHeaderFieldsView for ArcHeader {
    fn arc_fields(&self) -> Option<ArcHeaderFieldsV1> {
        self.fields()
    }
}

/// A stock Ethereum header carries no Arc fields, so the V1 rules do not apply to it.
impl ArcHeaderFieldsView for Header {
    fn arc_fields(&self) -> Option<ArcHeaderFieldsV1> {
        None
    }
}

/// The V1 Arc header: a standard Ethereum [`Header`] plus Arc commitments.
///
/// See the [module documentation](self) for the hashing and RLP layout.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArcHeaderV1 {
    /// The standard Ethereum header fields.
    ///
    /// The optional tail (`base_fee_per_gas` through `slot_number`) must stay
    /// contiguous: alloy encodes only the `Some` fields and refills the slots in
    /// order, so a gap aliases two headers onto one hash and shifts every later
    /// field on decode.
    pub inner: Header,
    /// The Arc consensus commitments.
    pub fields: ArcHeaderFieldsV1,
}

impl ArcHeaderV1 {
    /// Constructs an `ArcHeaderV1` from a standard header and the Arc fields.
    pub const fn new(inner: Header, fields: ArcHeaderFieldsV1) -> Self {
        Self { inner, fields }
    }

    /// Computes the block hash: `keccak256(rlp(header))`.
    ///
    /// Matches [`alloy_consensus::Header::hash_slow`], extended over the Arc
    /// fields via the flat RLP layout documented at the [module level](self).
    pub fn hash_slow(&self) -> B256 {
        let (encoded_standard, payload_offset) = standard_header_payload(&self.inner);
        let inner_payload = &encoded_standard[payload_offset..];
        let payload_length = rlp_len_add(self.arc_fields_rlp_length(), inner_payload.len());
        let mut out = Vec::with_capacity(rlp_len_add(
            payload_length,
            length_of_length(payload_length),
        ));
        self.encode_with_inner_payload(inner_payload, payload_length, &mut out);
        keccak256(&out)
    }

    /// Writes the flat Arc RLP layout, reusing an already-encoded standard payload.
    fn encode_with_inner_payload(
        &self,
        inner_payload: &[u8],
        payload_length: usize,
        out: &mut dyn BufMut,
    ) {
        RlpHeader {
            list: true,
            payload_length,
        }
        .encode(out);
        // Arc fields lead (version first); the standard header field encodings
        // follow as the remainder.
        ArcHeaderVersion::V1.encode(out);
        self.fields.height.encode(out);
        self.fields.fork_id.encode(out);
        self.fields.timestamp_nanos.encode(out);
        self.fields.proposer.to_alloy_address().encode(out);
        self.fields.encrypted_aps_state_root.encode(out);
        self.fields.next_block_validator_set_hash.encode(out);
        out.put_slice(inner_payload);
    }

    /// Byte length of the RLP-encoded Arc fields (the version-first prefix).
    fn arc_fields_rlp_length(&self) -> usize {
        [
            ArcHeaderVersion::V1.length(),
            self.fields.height.length(),
            self.fields.fork_id.length(),
            self.fields.timestamp_nanos.length(),
            self.fields.proposer.to_alloy_address().length(),
            self.fields.encrypted_aps_state_root.length(),
            self.fields.next_block_validator_set_hash.length(),
        ]
        .into_iter()
        .try_fold(0usize, usize::checked_add)
        .expect(RLP_LENGTH_OVERFLOW)
    }

    /// Byte length of the RLP payload (everything inside the outer list header).
    fn rlp_payload_length(&self) -> usize {
        let (encoded_standard, payload_offset) = standard_header_payload(&self.inner);
        rlp_len_add(
            self.arc_fields_rlp_length(),
            encoded_standard[payload_offset..].len(),
        )
    }
}

/// Arc's block header: either a stock Ethereum [`Header`] ([`Legacy`][Self::Legacy])
/// or an Arc-extended [`ArcHeaderV1`] ([`V1`][Self::V1]).
///
/// The variant is authoritative for the layout. See the
/// [module documentation](self) for hashing and RLP.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ArcHeader {
    /// A stock Ethereum header (pre-fork era). Encodes and hashes exactly as the
    /// wrapped [`Header`].
    Legacy(Header),
    /// A version-prefixed Arc header carrying the Arc consensus commitments.
    V1(ArcHeaderV1),
}

impl Default for ArcHeader {
    fn default() -> Self {
        Self::Legacy(Header::default())
    }
}

impl ArcHeader {
    /// Wraps a stock Ethereum [`Header`] as a [`Legacy`][Self::Legacy] header.
    pub const fn legacy(header: Header) -> Self {
        Self::Legacy(header)
    }

    /// Builds a [`V1`][Self::V1] header from a standard header and the Arc fields.
    pub const fn v1(inner: Header, fields: ArcHeaderFieldsV1) -> Self {
        Self::V1(ArcHeaderV1::new(inner, fields))
    }

    /// The wire-layout version implied by the variant: `None` for
    /// [`Legacy`][Self::Legacy], `Some(V1)` for [`V1`][Self::V1].
    pub const fn version(&self) -> Option<ArcHeaderVersion> {
        match self {
            Self::Legacy(_) => None,
            Self::V1(_) => Some(ArcHeaderVersion::V1),
        }
    }

    /// The Arc consensus fields for a [`V1`][Self::V1] header; `None` for [`Legacy`][Self::Legacy].
    pub const fn fields(&self) -> Option<ArcHeaderFieldsV1> {
        match self {
            Self::Legacy(_) => None,
            Self::V1(v) => Some(v.fields),
        }
    }

    /// Returns the [`ArcHeaderV1`] when this is a [`V1`][Self::V1] header.
    pub const fn as_v1(&self) -> Option<&ArcHeaderV1> {
        match self {
            Self::Legacy(_) => None,
            Self::V1(v) => Some(v),
        }
    }

    /// Returns the wrapped standard Ethereum [`Header`], for both variants.
    pub const fn inner(&self) -> &Header {
        match self {
            Self::Legacy(h) => h,
            Self::V1(v) => &v.inner,
        }
    }

    /// Consumes this header and returns the wrapped standard Ethereum [`Header`]. The Arc
    /// fields of a [`V1`][Self::V1] header are dropped.
    pub fn into_inner(self) -> Header {
        match self {
            Self::Legacy(h) => h,
            Self::V1(v) => v.inner,
        }
    }

    /// Mutable access to the wrapped standard Ethereum [`Header`], for both variants.
    const fn inner_mut(&mut self) -> &mut Header {
        match self {
            Self::Legacy(h) => h,
            Self::V1(v) => &mut v.inner,
        }
    }

    /// Computes the block hash: `keccak256(rlp(header))`.
    ///
    /// [`Legacy`][Self::Legacy] delegates to the stock [`Header::hash_slow`]; [`V1`][Self::V1]
    /// extends the hash over the Arc fields (see the [module docs](self)).
    pub fn hash_slow(&self) -> B256 {
        match self {
            Self::Legacy(h) => h.hash_slow(),
            Self::V1(v) => v.hash_slow(),
        }
    }
}

impl BlockHeader for ArcHeader {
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

/// Mirrors [`Header`]'s implementation
impl Sealable for ArcHeader {
    fn hash_slow(&self) -> B256 {
        ArcHeader::hash_slow(self)
    }
}

impl InMemorySize for ArcHeader {
    /// [`Header::size`]'s heuristic applied to the enum: `size_of::<Self>()` is the slot
    /// a value occupies whichever variant is live.
    fn size(&self) -> usize {
        size_of::<Self>().saturating_add(self.inner().extra_data.len())
    }
}

impl AsRef<Self> for ArcHeader {
    fn as_ref(&self) -> &Self {
        self
    }
}

// Marker impl: asserts `ArcHeader` meets every supertrait bound of the Reth
// block-header abstraction (this trait has no methods of its own). With a
// `Compact` impl in place, the blanket `FullBlockHeader` then applies, so
// `ArcHeader` can serve as `NodePrimitives::BlockHeader`.
impl reth_primitives_traits::BlockHeader for ArcHeader {}

/// Mutation reaches the standard fields only; the Arc fields of a
/// [`V1`][ArcHeader::V1] header are not settable through this trait.
///
/// `set_block_number` and `set_timestamp` therefore leave `height` and `timestamp_nanos` behind,
/// breaking the equalities [`ArcPayload::validate`][crate::payload::ArcPayload::validate] requires.
/// Reth reaches `set_timestamp` from `eth_config`.
impl reth_primitives_traits::header::HeaderMut for ArcHeader {
    fn set_parent_hash(&mut self, hash: B256) {
        self.inner_mut().parent_hash = hash;
    }

    fn set_block_number(&mut self, number: BlockNumber) {
        self.inner_mut().number = number;
    }

    fn set_timestamp(&mut self, timestamp: u64) {
        self.inner_mut().timestamp = timestamp;
    }

    fn set_state_root(&mut self, state_root: B256) {
        self.inner_mut().state_root = state_root;
    }

    fn set_difficulty(&mut self, difficulty: U256) {
        self.inner_mut().difficulty = difficulty;
    }

    fn set_mix_hash(&mut self, mix_hash: B256) {
        self.inner_mut().mix_hash = mix_hash;
    }

    fn set_extra_data(&mut self, extra_data: Bytes) {
        self.inner_mut().extra_data = extra_data;
    }

    fn set_parent_beacon_block_root(&mut self, parent_beacon_block_root: Option<B256>) {
        self.inner_mut().parent_beacon_block_root = parent_beacon_block_root;
    }
}

// Proof of the claim above, which the marker impl alone does not establish: it
// settles `BlockHeader`'s supertraits, while `FullBlockHeader` additionally requires
// `MaybeCompact` — the `Compact` impl below, under the `reth-codec` feature. Without
// this, losing that impl (or gating it out) would surface only where `ArcHeader` is
// wired as `NodePrimitives::BlockHeader`.
const _: () = {
    const fn assert_full_block_header<T: reth_primitives_traits::FullBlockHeader>() {}
    assert_full_block_header::<ArcHeader>();
};

/// Encodes a standard [`Header`], returning the buffer and the offset where its RLP
/// payload starts — callers read `&buf[offset..]` to get the field encodings without
/// the surrounding list header, rather than copying them out.
///
/// Encoding runs through alloy's own encoder, so the payload bytes are byte-identical
/// to the canonical Ethereum header layout and cannot drift from it.
fn standard_header_payload(header: &Header) -> (Vec<u8>, usize) {
    let mut encoded = Vec::with_capacity(header.length());
    header.encode(&mut encoded);
    let mut cursor = encoded.as_slice();
    // Advances the cursor past the outer list header; the payload is the remainder.
    RlpHeader::decode(&mut cursor).expect("re-decoding a freshly encoded Header cannot fail");
    let payload_offset = encoded.len().saturating_sub(cursor.len());
    (encoded, payload_offset)
}

/// Panic message for the RLP length sums below. A header whose encoding overflows
/// `usize` cannot fit in memory, so overflow is a corrupt length rather than a big
/// header — and a wrapped length would silently mis-frame the wire encoding.
const RLP_LENGTH_OVERFLOW: &str = "header RLP length overflows usize";

/// Sums two RLP byte lengths, panicking on overflow; see [`RLP_LENGTH_OVERFLOW`].
fn rlp_len_add(a: usize, b: usize) -> usize {
    a.checked_add(b).expect(RLP_LENGTH_OVERFLOW)
}

impl Encodable for ArcHeaderV1 {
    fn encode(&self, out: &mut dyn BufMut) {
        let (encoded_standard, payload_offset) = standard_header_payload(&self.inner);
        let inner_payload = &encoded_standard[payload_offset..];
        let payload_length = rlp_len_add(self.arc_fields_rlp_length(), inner_payload.len());
        self.encode_with_inner_payload(inner_payload, payload_length, out);
    }

    fn length(&self) -> usize {
        let payload_length = self.rlp_payload_length();
        rlp_len_add(payload_length, length_of_length(payload_length))
    }
}

impl Decodable for ArcHeaderV1 {
    fn decode(buf: &mut &[u8]) -> Result<Self, RlpError> {
        let rlp_header = RlpHeader::decode(buf)?;
        if !rlp_header.list {
            return Err(RlpError::UnexpectedString);
        }
        // Decode over exactly the payload so any leftover bytes are detected.
        let mut payload = &buf[..rlp_header.payload_length];

        // The version leads and selects the layout of everything after it. Field
        // initializers run top to bottom, so the order below is the wire order.
        let version = ArcHeaderVersion::decode(&mut payload)?;
        let fields = match version {
            ArcHeaderVersion::V1 => ArcHeaderFieldsV1 {
                height: u64::decode(&mut payload)?,
                fork_id: ForkVersion::decode(&mut payload)?,
                timestamp_nanos: u64::decode(&mut payload)?,
                proposer: Address::from(alloy_primitives::Address::decode(&mut payload)?),
                encrypted_aps_state_root: EncryptedApsStateRoot::decode(&mut payload)?,
                next_block_validator_set_hash: B256::decode(&mut payload)?,
            },
        };

        // The remaining payload bytes are exactly the standard header's field
        // encodings. Reframe them as a self-contained RLP list and let alloy
        // decode, so we never replicate the header field layout.
        let inner_payload = payload;
        let mut framed = Vec::with_capacity(rlp_len_add(
            inner_payload.len(),
            length_of_length(inner_payload.len()),
        ));
        RlpHeader {
            list: true,
            payload_length: inner_payload.len(),
        }
        .encode(&mut framed);
        framed.extend_from_slice(inner_payload);
        let inner = Header::decode(&mut framed.as_slice())?;

        *buf = &buf[rlp_header.payload_length..];
        Ok(Self { inner, fields })
    }
}

impl Encodable for ArcHeader {
    fn encode(&self, out: &mut dyn BufMut) {
        match self {
            Self::Legacy(h) => h.encode(out),
            Self::V1(v) => v.encode(out),
        }
    }

    fn length(&self) -> usize {
        match self {
            Self::Legacy(h) => h.length(),
            Self::V1(v) => v.length(),
        }
    }
}

impl Decodable for ArcHeader {
    fn decode(buf: &mut &[u8]) -> Result<Self, RlpError> {
        // Inspect the first payload byte without consuming `buf`: a versioned header
        // leads with the version discriminant, which stays in `1..=0x7f` so RLP emits it
        // verbatim (see the module docs); a stock header leads with `parent_hash`, a
        // 32-byte string (`>= 0x80`).
        let mut peek: &[u8] = buf;
        let rlp_header = RlpHeader::decode(&mut peek)?;
        if !rlp_header.list {
            return Err(RlpError::UnexpectedString);
        }
        let first = *peek.first().ok_or(RlpError::InputTooShort)?;
        if first < 0x80 {
            ArcHeaderV1::decode(buf).map(Self::V1)
        } else {
            Header::decode(buf).map(Self::Legacy)
        }
    }
}

/// Splits the next `N` bytes off `buf` for an [`ArcHeaderV1`] [`Compact`] field read,
/// advancing it.
///
/// Panics rather than returning an error because [`Compact`] has no error channel for the
/// caller to propagate one through. Reaching it means the record is corrupt or foreign,
/// not that a caller passed something short: this is private with a single call site,
/// [`ArcHeaderV1::from_compact`], whose input is a row that [`ArcHeaderV1::to_compact`]
/// wrote, and that always emits the full `V1_ARC_FIELDS_COMPACT_LEN`-byte prefix. Aborting
/// with the shortfall named beats decoding a header from misaligned bytes.
fn take_arc_field<const N: usize>(buf: &mut &[u8]) -> [u8; N] {
    let remaining = buf.len();
    let (field, rest) = buf.split_first_chunk::<N>().unwrap_or_else(|| {
        panic!(
            "ArcHeaderV1 compact: record ends inside the {V1_ARC_FIELDS_COMPACT_LEN}-byte Arc \
             field prefix: next field needs {N} bytes, {remaining} remain"
        )
    });
    *buf = rest;
    *field
}

/// Reads the version byte following [`VERSIONED_COMPACT_TAG`], returning it with the
/// record body.
///
/// [`Compact`] cannot report an error, so a row the sentinel claims but no version owns
/// panics rather than decoding as something else.
fn versioned_compact_version(tail: &[u8]) -> (ArcHeaderVersion, &[u8]) {
    let (&byte, body) = tail.split_first().unwrap_or_else(|| {
        panic!("ArcHeader compact: record ends after the {VERSIONED_COMPACT_TAG:#04x} sentinel")
    });
    let version = ArcHeaderVersion::from_byte(byte).unwrap_or_else(|| {
        panic!("ArcHeader compact: unknown version byte {byte} after the sentinel")
    });
    (version, body)
}

/// The standard [`Header`] must come last, and the Arc fields must be fixed-width.
///
/// reth decodes that header's trailing `extra_data: Bytes` as the *entire* remaining
/// buffer, so a field written after it would be swallowed into `extra_data`, and the
/// slice handed to it must end exactly where the header ends. Its other widths come
/// from the leading flag bitfield — including which `Option` fields are present — so
/// the record is otherwise self-delimiting.
///
/// That is also why [`Header::from_compact`]'s `len` argument is unused: nothing in the
/// decode consults it. This impl passes the remaining buffer's length, matching what
/// reth's own derive passes at the equivalent call site.
///
/// Because that read is greedy, `from_compact` always returns an empty `rest`, and this
/// impl is sound only where an `ArcHeaderV1` record ends the buffer — its
/// [`NodePrimitives::BlockHeader`][reth_primitives_traits::NodePrimitives::BlockHeader]
/// use. Embedded as a non-last field of another [`Compact`] struct, the header would
/// swallow whatever followed it. Pinned by `compact_record_must_end_the_buffer`.
impl Compact for ArcHeaderV1 {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: BufMut + AsMut<[u8]>,
    {
        // Fixed Arc prefix (const-width fields, no length tags), then the standard
        // header last per the invariant above.
        buf.put_u64(self.fields.height);
        buf.put_u32(self.fields.fork_id);
        buf.put_u64(self.fields.timestamp_nanos);
        buf.put_slice(self.fields.proposer.to_alloy_address().as_slice());
        buf.put_slice(self.fields.encrypted_aps_state_root.as_slice());
        buf.put_slice(self.fields.next_block_validator_set_hash.as_slice());
        let header_len = self.inner.to_compact(buf);
        V1_ARC_FIELDS_COMPACT_LEN.saturating_add(header_len)
    }

    // `_len`: see the impl docs — the standard header's own decode never consults it,
    // so deriving a value for it from this record's length would be dead arithmetic.
    fn from_compact(buf: &[u8], _len: usize) -> (Self, &[u8]) {
        // Each field is read by its own width, so no offset can drift when a width
        // changes; the standard header takes whatever the prefix leaves.
        let mut cursor = buf;
        let height = u64::from_be_bytes(take_arc_field(&mut cursor));
        let fork_id = u32::from_be_bytes(take_arc_field(&mut cursor));
        let timestamp_nanos = u64::from_be_bytes(take_arc_field(&mut cursor));
        let proposer = Address::from(alloy_primitives::Address::from(take_arc_field(&mut cursor)));
        let encrypted_aps_state_root = EncryptedApsStateRoot::new(take_arc_field(&mut cursor));
        let next_block_validator_set_hash = B256::from(take_arc_field(&mut cursor));
        let (inner, rest) = Header::from_compact(cursor, cursor.len());
        (
            Self {
                inner,
                fields: ArcHeaderFieldsV1 {
                    height,
                    fork_id,
                    timestamp_nanos,
                    proposer,
                    encrypted_aps_state_root,
                    next_block_validator_set_hash,
                },
            },
            rest,
        )
    }
}

impl Compact for ArcHeader {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: BufMut + AsMut<[u8]>,
    {
        match self {
            // Untagged: the bytes are exactly what a stock `Header` writes, so rows
            // already on disk stay readable. See the module docs.
            Self::Legacy(h) => h.to_compact(buf),
            Self::V1(v) => {
                buf.put_u8(VERSIONED_COMPACT_TAG);
                buf.put_u8(ArcHeaderVersion::V1.as_byte());
                VERSIONED_COMPACT_PREFIX_LEN.saturating_add(v.to_compact(buf))
            }
        }
    }

    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        // Only a versioned record announces itself; anything else is a bare `Header`,
        // including every row written before this type existed.
        match buf.split_first() {
            Some((&VERSIONED_COMPACT_TAG, tail)) => match versioned_compact_version(tail) {
                (ArcHeaderVersion::V1, body) => {
                    let (v, rest) = ArcHeaderV1::from_compact(body, body.len());
                    (Self::V1(v), rest)
                }
            },
            _ => {
                let (h, rest) = Header::from_compact(buf, len);
                (Self::Legacy(h), rest)
            }
        }
    }
}

/// The stored bytes are the [`Compact`] record, so a Legacy header occupies the same row bytes as
/// the stock [`Header`] it wraps.
impl reth_codecs::Compress for ArcHeader {
    type Compressed = Vec<u8>;

    fn compress_to_buf<B: BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
        let _ = self.to_compact(buf);
    }
}

impl reth_codecs::Decompress for ArcHeader {
    fn decompress(value: &[u8]) -> Result<Self, reth_codecs::DecompressError> {
        let (header, _) = Self::from_compact(value, value.len());
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use arc_shared::assertions::{assert_err, assert_err_matches, assert_ok, assert_some};
    use rstest::rstest;
    use strum::VariantArray as _;

    use super::*;

    fn sample_v1() -> ArcHeaderV1 {
        let inner = Header {
            number: 42,
            gas_limit: 30_000_000,
            timestamp: 1_700_000_000,
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(B256::repeat_byte(0x11)),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::repeat_byte(0x22)),
            requests_hash: Some(B256::repeat_byte(0x33)),
            ..Header::default()
        };
        ArcHeaderV1::new(
            inner,
            ArcHeaderFieldsV1 {
                height: 42,
                fork_id: 7,
                timestamp_nanos: 1_700_000_000_123_456_789,
                proposer: Address::repeat_byte(0x44),
                encrypted_aps_state_root: EncryptedApsStateRoot::new(core::array::from_fn(|i| {
                    u8::try_from(i).unwrap_or(0).wrapping_add(1)
                })),
                next_block_validator_set_hash: B256::repeat_byte(0xab),
            },
        )
    }

    /// The RLP encoding of [`sample_header`].
    fn encoded_sample_header() -> Vec<u8> {
        let mut encoded = Vec::new();
        sample_header().encode(&mut encoded);
        encoded
    }

    fn sample_header() -> ArcHeader {
        ArcHeader::V1(sample_v1())
    }

    fn sample_legacy_header() -> ArcHeader {
        ArcHeader::legacy(sample_legacy_inner())
    }

    /// A realistic stock Ethereum header, standing in for a real pre-fork
    /// fixture. Uses post-merge / Cancun-style fields so the RLP layout exercises
    /// the optional-field tail.
    fn sample_legacy_inner() -> Header {
        Header {
            parent_hash: B256::repeat_byte(0x01),
            ommers_hash: B256::repeat_byte(0x02),
            state_root: B256::repeat_byte(0x03),
            transactions_root: B256::repeat_byte(0x04),
            receipts_root: B256::repeat_byte(0x05),
            number: 21_000_000,
            gas_limit: 30_000_000,
            gas_used: 15_123_456,
            timestamp: 1_710_000_000,
            base_fee_per_gas: Some(12_345),
            withdrawals_root: Some(B256::repeat_byte(0x11)),
            blob_gas_used: Some(131_072),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::repeat_byte(0x22)),
            extra_data: Bytes::from_static(b"arc-legacy"),
            ..Header::default()
        }
    }

    /// Round-tripping also pins the variant: decoding `Legacy` bytes as `V1` (or the
    /// reverse) fails the equality, so this covers [`ArcHeader::decode`]'s first-byte
    /// dispatch.
    #[rstest]
    #[case::v1(sample_header(), Some(ArcHeaderVersion::V1))]
    #[case::legacy(sample_legacy_header(), None)]
    fn rlp_round_trip(
        #[case] header: ArcHeader,
        #[case] expected_version: Option<ArcHeaderVersion>,
    ) {
        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        assert_eq!(encoded.len(), header.length());

        let decoded = assert_ok!(ArcHeader::decode(&mut encoded.as_slice()));
        assert_eq!(header, decoded);
        assert_eq!(decoded.version(), expected_version);
    }

    /// A field renamed or retyped on [`ArcHeaderFieldsV1`] leaves [`OptionalArcFields`] reading a
    /// key the bundle no longer writes.
    #[test]
    fn optional_arc_fields_mirrors_the_bundle() {
        let fields = sample_v1().fields;
        let value = assert_ok!(serde_json::to_value(fields));

        let wire = assert_ok!(serde_json::from_value::<OptionalArcFields>(value));

        assert_eq!(assert_ok!(wire.into_bundle()), Some(fields));
    }

    /// `absent_keys` spells the six wire names by hand, so a rename on [`ArcHeaderFieldsV1`]
    /// would leave the error naming a key the caller never sent.
    #[test]
    fn absent_keys_names_every_key_the_bundle_writes() {
        let empty = assert_ok!(serde_json::from_value::<OptionalArcFields>(
            serde_json::json!({})
        ));

        let mut absent = empty.absent_keys();
        absent.sort_unstable();

        let value = assert_ok!(serde_json::to_value(sample_v1().fields));
        let written = assert_some!(value.as_object());
        let mut written: Vec<&str> = written.keys().map(String::as_str).collect();
        written.sort_unstable();

        assert_eq!(absent, written);
    }

    #[test]
    fn into_bundle_reports_the_keys_a_partial_bundle_left_out() {
        let mut value = assert_ok!(serde_json::to_value(sample_v1().fields));
        let object = assert_some!(value.as_object_mut());
        object.remove("forkId");
        object.remove("proposer");

        let wire = assert_ok!(serde_json::from_value::<OptionalArcFields>(value));

        let missing = assert_err!(wire.into_bundle());
        assert_eq!(missing.to_string(), "forkId, proposer");
    }

    /// `fields()` returns the Arc bundle for a V1 header and `None` for a Legacy header.
    #[test]
    fn fields_returns_the_bundle_only_for_v1() {
        assert_eq!(sample_header().fields(), Some(sample_v1().fields));
        assert!(sample_legacy_header().fields().is_none());
    }

    #[test]
    fn legacy_rlp_and_hash_match_stock_header() {
        // Golden property: a Legacy Arc header encodes byte-for-byte like the stock
        // Ethereum header it wraps, so it hashes identically too.
        let inner = sample_legacy_inner();
        let header = ArcHeader::legacy(inner.clone());

        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        let mut stock = Vec::new();
        inner.encode(&mut stock);
        assert_eq!(encoded, stock);

        assert_eq!(header.hash_slow(), inner.hash_slow());
        // The Sealable impl delegates to the same computation.
        assert_eq!(Sealable::hash_slow(&header), inner.hash_slow());
    }

    /// Proves the encoder and decoder agree with each other. It cannot see the
    /// encoding itself — any change to the tag scheme, field order or field widths
    /// keeps this green as long as both halves move together, which is what
    /// [`compact_encoding_is_stable`] exists to catch.
    #[rstest]
    #[case::v1(sample_header())]
    #[case::legacy(sample_legacy_header())]
    fn compact_round_trip(#[case] header: ArcHeader) {
        let mut buf = Vec::new();
        let len = header.to_compact(&mut buf);
        assert_eq!(len, buf.len());

        let (decoded, _rest) = ArcHeader::from_compact(&buf, buf.len());
        assert_eq!(header, decoded);
    }

    /// Why the standard header must come last and the record must end the buffer: reth
    /// reads its trailing `extra_data` greedily, so anything appended is swallowed into
    /// the header instead of coming back as `rest`.
    #[test]
    fn compact_record_must_end_the_buffer() {
        let header = sample_v1();
        let mut buf = Vec::new();
        header.to_compact(&mut buf);

        let (decoded, rest) = ArcHeaderV1::from_compact(&buf, buf.len());
        assert_eq!(decoded, header);
        assert!(rest.is_empty());

        buf.push(0xab);
        let (swallowed, rest) = ArcHeaderV1::from_compact(&buf, buf.len());
        assert!(rest.is_empty(), "a trailing byte is never handed back");
        assert_ne!(swallowed, header);
        assert_eq!(swallowed.inner.extra_data.last(), Some(&0xab));
    }

    #[test]
    fn bare_stock_header_compact_decodes_as_legacy() {
        let inner = sample_legacy_inner();
        // Exactly what reth wrote to the `Headers` table before `ArcHeader` existed.
        let mut stored = Vec::new();
        let len = inner.to_compact(&mut stored);

        let (decoded, rest) = ArcHeader::from_compact(&stored, len);
        assert_eq!(decoded, ArcHeader::legacy(inner));
        assert_eq!(decoded.version(), None);
        assert!(rest.is_empty());
    }

    #[test]
    #[should_panic(expected = "next field needs 8 bytes, 2 remain")]
    fn v1_compact_record_shorter_than_the_arc_prefix_panics() {
        let truncated = [
            VERSIONED_COMPACT_TAG,
            ArcHeaderVersion::V1.as_byte(),
            0x00,
            0x01,
        ];
        let _ = ArcHeader::from_compact(&truncated, truncated.len());
    }

    /// A sentinel-led record whose version no layout claims cannot decode as anything
    /// else, so it must say which byte it saw.
    #[test]
    #[should_panic(expected = "unknown version byte 2 after the sentinel")]
    fn versioned_compact_record_with_an_unknown_version_panics() {
        let unknown = [VERSIONED_COMPACT_TAG, 2];
        let _ = ArcHeader::from_compact(&unknown, unknown.len());
    }

    #[test]
    #[should_panic(expected = "record ends after the 0xff sentinel")]
    fn versioned_compact_record_ending_at_the_sentinel_panics() {
        let _ = ArcHeader::from_compact(&[VERSIONED_COMPACT_TAG], 1);
    }

    #[test]
    fn legacy_compact_is_byte_identical_to_stock_header() {
        let inner = sample_legacy_inner();

        let mut via_arc = Vec::new();
        let arc_len = ArcHeader::legacy(inner.clone()).to_compact(&mut via_arc);
        let mut via_stock = Vec::new();
        let stock_len = inner.to_compact(&mut via_stock);

        assert_eq!(via_arc, via_stock);
        assert_eq!(arc_len, stock_len);
    }

    /// A `Legacy` value still occupies the enum's V1-sized slot, so the estimate must not
    /// depend on which variant is live.
    #[test]
    fn in_memory_size_does_not_depend_on_the_variant() {
        let mut v1 = sample_v1();
        v1.inner.extra_data = Bytes::from_static(b"arc-node-extra");
        let legacy = ArcHeader::legacy(v1.inner.clone());

        assert_eq!(legacy.size(), ArcHeader::V1(v1).size());
        assert_eq!(legacy.size(), size_of::<ArcHeader>().saturating_add(14));
    }

    /// Every byte [`ArcHeaderVersion::from_byte`] claims must be the one
    /// [`ArcHeaderVersion::as_byte`] writes, and must sit in `1..=0x7f` — the range
    /// [`ArcHeader::decode`] reads as a version rather than as Legacy
    /// (`version_byte_range_matches_the_rlp_dispatch` pins why those are the bounds).
    ///
    /// Ranging the byte space cannot see a variant with no `from_byte` arm, so `VARIANTS` covers
    /// that direction, which leaves the range assertion above applying to every variant's byte.
    /// Neither direction forces a *decode* arm; that comes from `ArcHeaderV1::decode` and
    /// `ArcPayload`'s `Deserialize`, whose `match version` is exhaustive with no catch-all.
    #[test]
    fn mapped_version_bytes_round_trip_inside_the_dispatch_range() {
        for byte in u8::MIN..=u8::MAX {
            let Some(version) = ArcHeaderVersion::from_byte(byte) else {
                continue;
            };
            assert_eq!(
                version.as_byte(),
                byte,
                "{version:?} decodes from {byte:#04x} but encodes as something else"
            );
            assert!(
                matches!(byte, 1..=0x7f),
                "{version:?} claims {byte:#04x}, which ArcHeader::decode reads as Legacy"
            );
        }

        for &version in ArcHeaderVersion::VARIANTS {
            assert_eq!(
                ArcHeaderVersion::from_byte(version.as_byte()),
                Some(version),
                "from_byte does not map {version:?} back from the byte {:#04x} it writes",
                version.as_byte()
            );
        }
    }

    /// The range is pinned by the test above; this pins the [`Encodable`]
    /// impl that puts the discriminant on the wire in the first place, so a version
    /// cannot start encoding as something [`ArcHeader::decode`] reads as Legacy.
    #[rstest]
    #[case::v1(ArcHeaderVersion::V1)]
    fn every_version_rlp_encodes_below_the_legacy_threshold(#[case] version: ArcHeaderVersion) {
        let mut buf = Vec::new();
        version.encode(&mut buf);
        let first = *buf.first().expect("an RLP encoding is non-empty");

        assert_eq!(buf.len(), 1, "{version:?} does not encode to a single byte");
        assert!(
            first < 0x80,
            "{version:?} encodes to {first:#04x}, which decode reads as Legacy"
        );
    }

    /// Why the usable range is `1..=0x7f` and not `< 0x80`: at `0` RLP emits the empty
    /// string `0x80`, and above `0x7f` a two-byte `0x81 v`, so both ends land in the
    /// range [`ArcHeader::decode`] reads as Legacy. Discriminants are held to that range
    /// by `mapped_version_bytes_round_trip_inside_the_dispatch_range`; this pins the alloy
    /// encoding that makes it the right range, both bounds included.
    #[rstest]
    #[case::low_bound(1, true)]
    #[case::high_bound(0x7f, true)]
    #[case::zero(0, false)]
    #[case::just_past_high_bound(0x80, false)]
    #[case::max(0xff, false)]
    fn version_byte_range_matches_the_rlp_dispatch(
        #[case] byte: u8,
        #[case] reads_as_version: bool,
    ) {
        let mut buf = Vec::new();
        byte.encode(&mut buf);
        let first = *buf.first().expect("an RLP encoding is non-empty");

        assert_eq!(
            first < 0x80,
            reads_as_version,
            "{byte:#04x} encodes to {first:#04x}"
        );
        if reads_as_version {
            assert_eq!(buf.len(), 1, "{byte:#04x} does not encode to a single byte");
        }
    }

    /// [`VERSIONED_COMPACT_TAG`] must be unreachable as the first byte of a bare
    /// [`Header`] record, or a stored row would decode as a versioned one. Covers the extremes of the three
    /// fields feeding that byte — `withdrawals_root` presence, `difficulty_len` and
    /// `number_len` — against the bounds the constant's disjointness argument rests
    /// on. A reth change to that bitfield lands here.
    #[test]
    fn legacy_compact_first_byte_cannot_be_the_versioned_tag() {
        const LEGACY_FLAG_RANGES: fn(u8) -> bool = |b| matches!(b, 0x00..=0x41 | 0x80..=0xC1);
        assert!(
            !LEGACY_FLAG_RANGES(VERSIONED_COMPACT_TAG),
            "sentinel is inside the legacy ranges"
        );

        for difficulty in [U256::ZERO, U256::MAX] {
            for number in [0, 1, u64::MAX] {
                for withdrawals_root in [None, Some(B256::repeat_byte(0x11))] {
                    let header = Header {
                        difficulty,
                        number,
                        withdrawals_root,
                        ..sample_legacy_inner()
                    };
                    let mut buf = Vec::new();
                    header.to_compact(&mut buf);

                    let first = *buf.first().expect("a Header compact record is non-empty");
                    assert!(
                        LEGACY_FLAG_RANGES(first),
                        "flag byte {first:#04x} outside the documented ranges \
                         (difficulty {difficulty}, number {number})"
                    );
                }
            }
        }
    }

    /// Pins the [`Compact`] encoding — the execution layer's on-disk header format,
    /// for both the MDBX `Headers` table and the static-file segment.
    ///
    /// The stored bytes are a compatibility surface: a change to the variant tag,
    /// the Arc field order or any field width makes every header row already
    /// written unreadable. [`compact_round_trip`] cannot detect that, so these
    /// goldens are the only guard. A diff here means the on-disk format changed —
    /// establish that stored rows still decode before regenerating them.
    #[rstest]
    #[case::v1(sample_header(), "compact_v1_is_stable")]
    #[case::legacy(sample_legacy_header(), "compact_legacy_is_stable")]
    fn compact_encoding_is_stable(#[case] header: ArcHeader, #[case] golden: &str) {
        let mut buf = Vec::new();
        let len = header.to_compact(&mut buf);

        // Name the golden explicitly: goldie derives it from the test function
        // path, which for an rstest case is the generated per-case function.
        goldie::new!()
            .name(golden)
            .build()
            .assert_json(serde_json::json!({
                "compact": alloy_primitives::hex::encode(&buf),
                "len": len,
            }));
    }

    #[rstest]
    #[case::v1(sample_header())]
    #[case::legacy(sample_legacy_header())]
    fn serde_round_trip(#[case] header: ArcHeader) {
        let json = assert_ok!(serde_json::to_string(&header));
        let decoded: ArcHeader = assert_ok!(serde_json::from_str(&json));
        assert_eq!(header, decoded);
    }

    #[test]
    fn hash_slow_is_stable() {
        goldie::assert_json!(&serde_json::json!({
            "arc_header_rlp": alloy_primitives::hex::encode(encoded_sample_header()),
            "block_hash": format!("{}", sample_header().hash_slow()),
        }));
    }

    /// Every Arc field is committed to the hash alongside the standard header
    /// fields, so mutating any one of them re-derives a different hash.
    #[rstest]
    #[case::encrypted_aps_state_root(
        |h: &mut ArcHeaderV1| h.fields.encrypted_aps_state_root[0] ^= 0xff
    )]
    #[case::next_block_validator_set_hash(
        |h: &mut ArcHeaderV1| h.fields.next_block_validator_set_hash = B256::repeat_byte(0xcd)
    )]
    #[case::height(|h: &mut ArcHeaderV1| h.fields.height ^= 1)]
    #[case::fork_id(|h: &mut ArcHeaderV1| h.fields.fork_id ^= 1)]
    #[case::timestamp_nanos(|h: &mut ArcHeaderV1| h.fields.timestamp_nanos ^= 1)]
    #[case::proposer(|h: &mut ArcHeaderV1| h.fields.proposer = Address::repeat_byte(0x55))]
    #[case::standard_field(|h: &mut ArcHeaderV1| h.inner.number = 43)]
    fn hash_slow_changes_on_field_mutation(#[case] mutate: fn(&mut ArcHeaderV1)) {
        let mut mutated = sample_v1();
        let base = mutated.hash_slow();

        mutate(&mut mutated);
        assert_ne!(base, mutated.hash_slow());
    }

    #[test]
    fn hash_slow_differs_from_standard_header_hash() {
        // The extra Arc fields must be committed, so the V1 header hash must not
        // collide with the underlying standard Ethereum header hash.
        let header = sample_v1();
        assert_ne!(header.hash_slow(), header.inner.hash_slow());
    }

    /// A gap in the optional tail makes two distinct headers share one encoding, so
    /// they share a block hash and only one of them survives a round trip.
    #[test]
    fn omitted_tail_field_aliases_with_its_successor() {
        let mut blob_gas = sample_v1();
        // End the tail at the blob-gas pair so the gap is the last thing in it.
        blob_gas.inner.parent_beacon_block_root = None;
        blob_gas.inner.requests_hash = None;
        blob_gas.inner.blob_gas_used = Some(9);
        blob_gas.inner.excess_blob_gas = None;

        let mut excess_blob_gas = blob_gas.clone();
        excess_blob_gas.inner.blob_gas_used = None;
        excess_blob_gas.inner.excess_blob_gas = Some(9);

        assert_ne!(blob_gas, excess_blob_gas);
        assert_eq!(blob_gas.hash_slow(), excess_blob_gas.hash_slow());

        let mut encoded = Vec::new();
        excess_blob_gas.encode(&mut encoded);
        let decoded = assert_ok!(ArcHeaderV1::decode(&mut encoded.as_slice()));
        assert_eq!(decoded, blob_gas);
    }

    /// A gap earlier in the tail shifts every later field into the preceding slot, so
    /// `hash_slow` commits to a header the codec cannot reproduce.
    #[test]
    fn hole_in_optional_tail_hashes_but_does_not_decode() {
        let mut header = sample_v1();
        assert_eq!(header.inner.block_access_list_hash, None);
        header.inner.slot_number = Some(5);

        let mut encoded = Vec::new();
        header.encode(&mut encoded);

        // The 1-byte slot number lands in the 32-byte block_access_list_hash slot.
        assert_err_matches!(
            ArcHeader::decode(&mut encoded.as_slice()),
            RlpError::UnexpectedLength
        );
    }

    #[test]
    fn decode_rejects_truncated_input() {
        // Dropping the final byte shortens the standard-header remainder below the
        // outer list's declared payload length, so decoding fails.
        let encoded = encoded_sample_header();
        let truncated = &encoded[..encoded.len() - 1];
        assert_err_matches!(
            ArcHeader::decode(&mut &truncated[..]),
            RlpError::InputTooShort
        );
    }

    #[test]
    fn decode_rejects_unknown_version() {
        let mut encoded = encoded_sample_header();

        // The version is the first payload byte, right after the outer list
        // header. V1 encodes as the single byte 0x01; overwrite it with a valid
        // RLP small integer that is not a known version so the version dispatch
        // (still selected because the byte is < 0x80) rejects it.
        let mut cursor = encoded.as_slice();
        let outer = assert_ok!(RlpHeader::decode(&mut cursor));
        assert!(outer.list);
        let version_offset = encoded.len() - cursor.len();
        assert_eq!(encoded[version_offset], ArcHeaderVersion::V1.as_byte());
        encoded[version_offset] = 2;

        // Pinned to the version dispatch specifically: a structural failure after it
        // would otherwise satisfy this test for the wrong reason.
        assert_err_matches!(
            ArcHeader::decode(&mut encoded.as_slice()),
            RlpError::Custom("unknown ArcHeader version")
        );
    }
}

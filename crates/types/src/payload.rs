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

//! [`ArcPayload`] — Arc's block payload, an [`ExecutionPayloadV3`] replacement.
//!
//! Like [`ArcHeader`], `ArcPayload` is an enum with legacy compatibility:
//!
//! - [`ArcPayload::Legacy`] - a bare [`ExecutionPayloadV3`]. Its header is a stock Ethereum
//!   [`Header`] hashed by the canonical algorithm, but under Arc's
//!   beacon-root/requests conventions (see [Block hash](#block-hash)).
//! - [`ArcPayload::V1`] - an [`ExecutionPayloadV3`] wrapped with the Arc-specific consensus
//!   fields ([`ArcHeaderFieldsV1`]), mirroring how alloy's `ExecutionPayloadVX` wraps
//!   a previous `ExecutionPayload`.
//!
//! It exposes the same block-conversion surface as the alloy payload types
//! ([`from_block_unchecked`][ArcPayload::from_block_unchecked],
//! [`into_block_raw`][ArcPayload::into_block_raw],
//! [`try_into_block`][ArcPayload::try_into_block]) so it can stand in for
//! `ExecutionPayloadV3` in a full CL and EL replacement.
//!
//! ## Block hash
//!
//! The block hash is derived the way alloy derives an Ethereum block hash:
//! reconstruct the block via
//! [`ExecutionPayloadV3::into_block_raw_with_transactions_root_opt`], extend it
//! into an [`ArcHeader`] carrying any Arc fields, and take
//! [`ArcHeader::hash_slow`] (`keccak256(rlp(header))`). A Legacy payload's header
//! is a stock [`Header`] hashed by the canonical Ethereum
//! algorithm — but reconstruction populates `parent_beacon_block_root` with the
//! parent hash and `requests_hash` with [`EMPTY_REQUESTS_HASH`] on the Legacy path
//! too, so the hash equals an Ethereum block's only when that block shares those
//! conventions.
//!
//! The self-reported hash is carried inside the inner [`ExecutionPayloadV3`]
//! (`payload_inner.payload_inner.payload_inner.block_hash`) exactly as alloy
//! carries it, and is always treated as untrusted until re-derived. At an ingress
//! boundary verify it with
//! [`validate_and_verify_hash`][ArcPayload::validate_and_verify_hash].
//!
//! ## SSZ layout
//!
//! [`ArcPayload`] SSZ is always an [`ArcPayloadVersion`] byte, then the body it names: a bare
//! [`ExecutionPayloadV3`] for [`Legacy`][ArcPayload::Legacy], an [`ArcPayloadV1`] container for
//! [`V1`][ArcPayload::V1]. [`ssz::Decode`] dispatches on byte 0.
//!
//! The [`V1`][ArcPayload::V1] layout in full. Integers are little-endian, and everything ahead of
//! `payload_inner` is 137 bytes:
//!
//! | Offset | Bytes | Field |
//! |--------|-------|-------|
//! | 0 | 1 | `version` — framing, ahead of the container |
//! | 1 | 8 | `height` |
//! | 9 | 4 | `fork_id` |
//! | 13 | 8 | `timestamp_nanos` |
//! | 21 | 20 | `proposer` — raw bytes; the newtype is SSZ-transparent |
//! | 41 | 60 | `encrypted_aps_state_root` — inline `Vector[uint8, 60]`, not a `ByteList` |
//! | 101 | 32 | `next_block_validator_set_hash` |
//! | 133 | 4 | offset of `payload_inner`, always 136 |
//!
//! That last value is 136 rather than 137 because SSZ counts offsets from the start of the
//! container, which is the byte after the version.
//!
//! Offsets 1 through 132 are the [`ArcHeaderFieldsV1`] bundle, which SSZ inlines because
//! every field in it is fixed-width. Payload and header therefore commit to the same
//! fields in the same order, so neither can drift from the other.
//!
//! `payload_inner` is alloy's hand-written SSZ for [`ExecutionPayloadV3`]: one flat
//! Deneb container with a 528-byte fixed section, **not** the nested
//! `V3 { V2 { V1 } }` the Rust types imply.
//!
//! ## The bare framing
//!
//! Two stored formats carry a bare [`ExecutionPayloadV3`], with no payload version byte: V3
//! decided-payloads rows and V1 consensus-block rows. Earlier releases wrote them. Each holds
//! [`Legacy`][ArcPayload::Legacy] only, and the row's own version tag names the layout.
//!
//! They read back through `From<ExecutionPayloadV3>`, since the bare bytes are
//! [`ExecutionPayloadV3`]'s own SSZ, so existing rows need no migration. New rows always lead
//! with the payload version byte.
//!
//! Invalid-payloads rows are the exception: V1 rows nest a bare payload too, and the schema V3
//! migration rewrites them to V2 at startup.
//!
//! ## JSON representation
//!
//! The Engine API carries this type, so unlike SSZ the JSON form is self-describing and flat. A
//! [`Legacy`][ArcPayload::Legacy] payload delegates its encoding to [`ExecutionPayloadV3`], so it
//! is byte-identical to the bare object every consumer already reads. A [`V1`][ArcPayload::V1]
//! payload adds `version` and the [`ArcHeaderFieldsV1`] members as further keys of that same
//! object, byte blobs as `0x` hex and integers as hex quantities.
//!
//! `version` selects the variant on the way in: absent decodes
//! [`Legacy`][ArcPayload::Legacy], present decodes the layout it names, and either `version` or
//! the Arc fields without the other is rejected. Absence carries meaning here, which the SSZ
//! framing has no way to express.

use alloy_consensus::{Block, Header};
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
use alloy_rpc_types_engine::{
    ExecutionData, ExecutionPayload, ExecutionPayloadV1, ExecutionPayloadV3, PayloadError,
};
use reth_payload_primitives::ExecutionPayload as RethExecutionPayload;
use serde::{Deserialize, Serialize};
use ssz_derive::{Decode, Encode};

use crate::header::{
    ArcHeader, ArcHeaderFieldsError, ArcHeaderFieldsV1, ArcHeaderVersion, OptionalArcFields,
};
use crate::{Bytes, B256, U256};

pub use crate::header::{EncryptedApsStateRoot, ENCRYPTED_APS_STATE_ROOT_LEN};

/// The Arc consensus-layer block payload — an [`ExecutionPayloadV3`] replacement.
///
/// Mirrors [`ArcHeaderV1`][crate::header::ArcHeaderV1]. The block hash is derived
/// on demand from the contents (see the [module docs](self)); the self-reported
/// hash carried inside `payload_inner` is untrusted until verified with
/// [`ArcPayload::validate_and_verify_hash`].
///
/// Field order is the SSZ wire order. Reordering the fields changes every encoded byte.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub struct ArcPayloadV1 {
    /// The Arc consensus commitments — the same bundle
    /// [`ArcHeaderV1`][crate::header::ArcHeaderV1] carries, so payload and header
    /// cannot drift.
    pub fields: ArcHeaderFieldsV1,
    /// The standard execution payload.
    pub inner: ExecutionPayloadV3,
}

impl ArcPayloadV1 {
    /// Constructs an `ArcPayloadV1` from an execution payload and the Arc fields,
    /// mirroring [`ArcHeaderV1::new`][crate::header::ArcHeaderV1::new].
    pub const fn new(inner: ExecutionPayloadV3, fields: ArcHeaderFieldsV1) -> Self {
        Self { inner, fields }
    }
}

/// The Arc consensus-layer block payload — an [`ExecutionPayloadV3`] replacement.
///
/// Either a bare [`ExecutionPayloadV3`] ([`Legacy`][Self::Legacy]) or an
/// Arc-extended [`ArcPayloadV1`] ([`V1`][Self::V1]). The variant is authoritative
/// for the layout. The block hash is derived on demand from the payload contents
/// (see the [module docs](self)); the self-reported hash carried inside the inner payload
/// is always untrusted. At an ingress boundary verify it with
/// [`validate_and_verify_hash`][Self::validate_and_verify_hash].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArcPayload {
    /// A bare execution payload (pre-fork era).
    Legacy(ExecutionPayloadV3),
    /// An execution payload carrying the Arc consensus fields.
    V1(ArcPayloadV1),
}

/// Error constructing or validating an [`ArcPayload`].
#[derive(Debug, thiserror::Error)]
pub enum ArcPayloadError {
    /// The inner payload could not be reconstructed into a block.
    #[error(transparent)]
    Payload(#[from] PayloadError),
    /// The V1 Arc fields disagree with the execution header they wrap.
    #[error(transparent)]
    Fields(#[from] ArcHeaderFieldsError),
    /// The payload carries withdrawals, which Arc never applies.
    #[error("withdrawals are not supported (payload carries {0})")]
    WithdrawalsNotSupported(usize),
    /// The payload reports blob gas, and Arc does not support blob transactions.
    #[error("blob transactions are not supported (payload reports {0} blob gas used)")]
    BlobGasNotSupported(u64),
    /// The self-reported block hash does not match the hash recomputed from the
    /// payload contents.
    #[error("self-reported block hash {self_reported} is not canonical (expected {canonical})")]
    HashMismatch {
        self_reported: B256,
        canonical: B256,
    },
}

/// A Legacy-only layout received a variant it cannot record.
///
/// Such a layout carries no version byte, so a [`V1`][ArcPayload::V1] payload written to it
/// reads back as [`Legacy`][ArcPayload::Legacy].
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("cannot encode ArcPayload {header_version:?}: this layout carries Legacy payloads only")]
pub struct UnsupportedPayloadVariant {
    /// The variant the boundary refused.
    pub header_version: ArcHeaderVersion,
}

/// Which SSZ layout a byte string holds.
///
/// Arc numbers its payload layouts in their own sequence: [`Legacy`][Self::Legacy] is `0x00`,
/// [`V1`][Self::V1] is `0x01`, and each later layout takes the next byte.
///
/// This sequence is not [`ArcHeaderVersion`]'s. [`V1`][Self::V1] carries `1` in both, but a
/// Legacy payload has a version byte here where a Legacy header has no version at all. Do not
/// convert between the two by number; use [`ArcPayload::ssz_version`] and
/// [`ArcPayload::header_version`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(strum_macros::VariantArray))]
#[repr(u8)]
pub enum ArcPayloadVersion {
    /// A bare [`ExecutionPayloadV3`], as [`ArcPayload::Legacy`] encodes it.
    Legacy = 0x00,
    /// An [`ArcPayloadV1`] container.
    V1 = 0x01,
}

impl ArcPayloadVersion {
    /// The byte an encoding of this layout leads with.
    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    /// The layout `byte` names, or `None` if none claims it.
    ///
    /// A new variant needs an arm here, or it encodes a byte this rejects.
    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x00 => Some(Self::Legacy),
            0x01 => Some(Self::V1),
            _ => None,
        }
    }
}

/// Width of the [`ArcPayloadVersion`] byte every encoding leads with.
const VERSION_BYTE_LEN: usize = 1;

/// Arc's v4 `parent_beacon_block_root`: Arc has no beacon chain, so it is the parent hash.
pub const fn arc_v4_parent_beacon_block_root(parent_hash: B256) -> B256 {
    parent_hash
}

/// Arc's v4 `requests_hash`: Arc has no execution-layer requests, so the list is empty.
pub const ARC_V4_REQUESTS_HASH: B256 = EMPTY_REQUESTS_HASH;

/// Writes the Arc v4 sidecar conventions into a reconstructed standard header.
fn apply_arc_header_conventions(header: &mut Header, parent_hash: B256) {
    header.parent_beacon_block_root = Some(arc_v4_parent_beacon_block_root(parent_hash));
    header.requests_hash = Some(ARC_V4_REQUESTS_HASH);
}

/// Arc's Engine API execution-data carrier: reth's stock [`ExecutionData`] plus the optional
/// Arc consensus fields a [`V1`][ArcPayload::V1] block commits to.
///
/// The engine tree and the engine RPC server both consume `PayloadTypes::ExecutionData`, and reth's
/// stock carrier has nowhere to hold the Arc fields. Carrying them alongside lets the payload
/// validator rebuild an [`ArcHeader::V1`] header on ingress instead of stripping the block down to
/// Legacy.
///
/// The carrier is never an `engine_` JSON-RPC parameter: the Engine API sends an [`ArcPayload`]
/// plus sidecar params, which the engine RPC server assembles into this. Two reth paths serialize
/// it, so renaming a field changes both wire shapes: the `reth_newPayload` debug endpoint takes it
/// as a parameter, and `--debug.engine-api-store` writes one per stored `newPayload` message. The
/// hand-written serde keeps the wire shape `{ inner, arc_fields }` stable across the variant split.
#[derive(Clone, Debug)]
pub enum ArcExecutionData {
    /// A Legacy block, carrying no Arc fields.
    Legacy(ExecutionData),
    /// A [`V1`][ArcPayload::V1] block, carrying the Arc fields it commits to.
    V1 {
        inner: ExecutionData,
        fields: ArcHeaderFieldsV1,
    },
}

impl ArcExecutionData {
    /// Wraps a stock [`ExecutionData`] as a Legacy carrier (no Arc fields).
    pub const fn legacy(inner: ExecutionData) -> Self {
        Self::Legacy(inner)
    }

    /// Wraps a stock [`ExecutionData`] with the Arc fields of a [`V1`][ArcPayload::V1] block.
    pub const fn v1(inner: ExecutionData, fields: ArcHeaderFieldsV1) -> Self {
        Self::V1 { inner, fields }
    }

    /// Wraps a stock [`ExecutionData`] with optional Arc fields: Legacy when `None`, V1 otherwise.
    pub fn new(inner: ExecutionData, arc_fields: Option<ArcHeaderFieldsV1>) -> Self {
        match arc_fields {
            None => Self::Legacy(inner),
            Some(fields) => Self::V1 { inner, fields },
        }
    }

    /// The stock reth execution data.
    pub const fn inner(&self) -> &ExecutionData {
        match self {
            Self::Legacy(inner) | Self::V1 { inner, .. } => inner,
        }
    }

    /// The Arc consensus fields for a [`V1`][ArcPayload::V1] block; `None` for a Legacy block.
    pub const fn arc_fields(&self) -> Option<ArcHeaderFieldsV1> {
        match self {
            Self::Legacy(_) => None,
            Self::V1 { fields, .. } => Some(*fields),
        }
    }

    /// Rebuilds the [`ArcPayload`] this carrier holds, or `None` if the inner payload is not the
    /// [`ExecutionPayload::V3`] shape Arc uses.
    ///
    /// The self-reported hash rides along untrusted. Verify it with
    /// [`validate_and_verify_hash`][ArcPayload::validate_and_verify_hash].
    pub fn into_arc_payload(self) -> Option<ArcPayload> {
        let (payload, arc_fields) = match self {
            Self::Legacy(inner) => (inner.payload, None),
            Self::V1 { inner, fields } => (inner.payload, Some(fields)),
        };
        let ExecutionPayload::V3(v3) = payload else {
            return None;
        };
        Some(match arc_fields {
            None => ArcPayload::Legacy(v3),
            Some(fields) => ArcPayload::V1(ArcPayloadV1::new(v3, fields)),
        })
    }
}

/// Borrowing serialize form: the `{ inner, arc_fields }` wire shape without cloning the payload.
#[derive(Serialize)]
struct SerdeArcExecutionDataRef<'a> {
    inner: &'a ExecutionData,
    arc_fields: Option<ArcHeaderFieldsV1>,
}

/// Owning deserialize form of the `{ inner, arc_fields }` wire shape.
#[derive(Deserialize)]
struct SerdeArcExecutionData {
    inner: ExecutionData,
    arc_fields: Option<ArcHeaderFieldsV1>,
}

impl Serialize for ArcExecutionData {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SerdeArcExecutionDataRef {
            inner: self.inner(),
            arc_fields: self.arc_fields(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ArcExecutionData {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let SerdeArcExecutionData { inner, arc_fields } =
            SerdeArcExecutionData::deserialize(deserializer)?;
        Ok(Self::new(inner, arc_fields))
    }
}

/// Wraps as a Legacy carrier, so a consumer that only speaks the stock carrier reuses Arc's payload
/// validator unchanged. The flashbots block-validation RPC re-executes submitted blocks this way.
impl From<ExecutionData> for ArcExecutionData {
    fn from(inner: ExecutionData) -> Self {
        Self::legacy(inner)
    }
}

/// Delegates every method to the wrapped stock [`ExecutionData`]. `block_hash` is therefore the
/// self-reported hash, which for a V1 block is the V1 hash.
impl RethExecutionPayload for ArcExecutionData {
    fn parent_hash(&self) -> B256 {
        self.inner().parent_hash()
    }

    fn block_hash(&self) -> B256 {
        self.inner().block_hash()
    }

    fn block_number(&self) -> u64 {
        self.inner().block_number()
    }

    fn withdrawals(&self) -> Option<&Vec<alloy_eips::eip4895::Withdrawal>> {
        self.inner().withdrawals()
    }

    fn block_access_list(&self) -> Option<&Bytes> {
        self.inner().block_access_list()
    }

    fn parent_beacon_block_root(&self) -> Option<B256> {
        self.inner().parent_beacon_block_root()
    }

    fn timestamp(&self) -> u64 {
        self.inner().timestamp()
    }

    fn gas_used(&self) -> u64 {
        self.inner().gas_used()
    }

    fn gas_limit(&self) -> u64 {
        self.inner().gas_limit()
    }

    fn transaction_count(&self) -> usize {
        self.inner().transaction_count()
    }

    fn slot_number(&self) -> Option<u64> {
        self.inner().slot_number()
    }
}

impl ArcPayload {
    /// Constructs a [`V1`][Self::V1] `ArcPayload`, writing the derived canonical
    /// hash into the inner payload's `block_hash` so the result is
    /// [`is_self_consistent`][Self::is_self_consistent].
    ///
    /// Enforces [`validate`][Self::validate] before deriving the hash, so a
    /// constructed payload always satisfies Arc's payload invariants. Fails if
    /// any of those invariants is violated, or if the payload cannot be
    /// reconstructed into a block (e.g. oversized `extra_data` or an out-of-range
    /// base fee).
    #[cfg(test)]
    pub fn new(
        inner: ExecutionPayloadV3,
        fields: ArcHeaderFieldsV1,
    ) -> Result<Self, ArcPayloadError> {
        let mut payload = Self::from_parts(inner, fields);
        payload.validate()?;
        let canonical = payload.canonical_block_hash()?;
        payload.set_block_hash(canonical);
        Ok(payload)
    }

    /// Assembles a payload from its parts, without validating the payload
    /// invariants or deriving the canonical hash.
    ///
    /// [`new`][Self::new] builds on this; tests also use it directly, as the only way
    /// to build a payload that violates [`validate`][Self::validate].
    #[cfg(test)]
    pub(crate) const fn from_parts(inner: ExecutionPayloadV3, fields: ArcHeaderFieldsV1) -> Self {
        Self::V1(ArcPayloadV1::new(inner, fields))
    }

    /// Constructs a [`Legacy`][Self::Legacy] `ArcPayload`, writing the derived
    /// canonical hash into the inner payload's `block_hash`.
    ///
    /// Legacy payloads carry no Arc fields and no cross-field invariants beyond a
    /// self-consistent hash.
    ///
    /// Test-only. A production legacy payload already carries the hash its block was sealed
    /// with, so nothing in production derives one.
    #[cfg(test)]
    pub(crate) fn legacy(inner: ExecutionPayloadV3) -> Result<Self, ArcPayloadError> {
        let mut payload = Self::Legacy(inner);
        let canonical = payload.canonical_block_hash()?;
        payload.set_block_hash(canonical);
        payload.validate()?;
        Ok(payload)
    }

    /// Builds an `ArcPayload` from a block without recomputing the block hash —
    /// mirrors [`ExecutionPayloadV3::from_block_unchecked`].
    ///
    /// The variant follows the block header: a [`ArcHeader::Legacy`] header yields
    /// a [`Legacy`][Self::Legacy] payload; a [`ArcHeader::V1`] header yields a
    /// [`V1`][Self::V1] payload carrying the header's Arc fields. The self-reported
    /// hash is taken from `block_hash` verbatim; use
    /// [`validate_and_verify_hash`][Self::validate_and_verify_hash] to verify it.
    ///
    /// Only what an [`ExecutionPayloadV3`] carries survives a round trip. The rest is
    /// normalized (`base_fee_per_gas`, `blob_gas_used`, `excess_blob_gas` to `Some(0)`;
    /// `difficulty`/`nonce` to 0; `ommers_hash`, `withdrawals_root`, `requests_hash`
    /// to their empty values; `parent_beacon_block_root` to the parent hash) or
    /// dropped (body ommers, `block_access_list_hash`, `slot_number`). Those examples
    /// are not a complete list — [`is_self_consistent`][Self::is_self_consistent] is
    /// what proves a given header survived.
    pub fn from_block_unchecked<T>(block_hash: B256, block: &Block<T, ArcHeader>) -> Self
    where
        T: Encodable2718,
    {
        let payload_inner = ExecutionPayloadV3::from_block_unchecked(block_hash, block);
        match &block.header {
            ArcHeader::Legacy(_) => Self::Legacy(payload_inner),
            ArcHeader::V1(v) => Self::V1(ArcPayloadV1::new(payload_inner, v.fields)),
        }
    }

    /// The header version implied by the variant: `None` for
    /// [`Legacy`][Self::Legacy], `Some(V1)` for [`V1`][Self::V1].
    ///
    /// [`Legacy`][Self::Legacy] must stay the only `None`.
    /// [`try_as_legacy`][Self::try_as_legacy] and `TryFrom<ArcPayload>` match it away and then
    /// unwrap this, so a second `None` turns both into a panic.
    pub const fn header_version(&self) -> Option<ArcHeaderVersion> {
        match self {
            Self::Legacy(_) => None,
            Self::V1(_) => Some(ArcHeaderVersion::V1),
        }
    }

    /// The SSZ layout this payload encodes as.
    ///
    /// [`ArcPayloadVersion`] numbers layouts separately from
    /// [`header_version`][Self::header_version].
    pub const fn ssz_version(&self) -> ArcPayloadVersion {
        match self {
            Self::Legacy(_) => ArcPayloadVersion::Legacy,
            Self::V1(_) => ArcPayloadVersion::V1,
        }
    }

    /// Borrows the standard execution payload, rejecting a variant a Legacy-only boundary cannot
    /// record. `TryFrom<ArcPayload> for ExecutionPayloadV3` is the consuming form.
    pub const fn try_as_legacy(&self) -> Result<&ExecutionPayloadV3, UnsupportedPayloadVariant> {
        match self {
            Self::Legacy(p) => Ok(p),
            v => Err(UnsupportedPayloadVariant {
                header_version: v
                    .header_version()
                    .expect("Legacy is the only variant without a header version, matched above"),
            }),
        }
    }

    /// Returns the [`ArcPayloadV1`] when this is a [`V1`][Self::V1] payload.
    pub const fn as_v1(&self) -> Option<&ArcPayloadV1> {
        match self {
            Self::Legacy(_) => None,
            Self::V1(v) => Some(v),
        }
    }

    /// Returns the wrapped standard execution payload, for both variants.
    pub const fn payload_inner(&self) -> &ExecutionPayloadV3 {
        match self {
            Self::Legacy(p) => p,
            Self::V1(v) => &v.inner,
        }
    }

    /// Mutable access to the wrapped standard execution payload.
    #[cfg(test)]
    const fn payload_inner_mut(&mut self) -> &mut ExecutionPayloadV3 {
        match self {
            Self::Legacy(p) => p,
            Self::V1(v) => &mut v.inner,
        }
    }

    /// The innermost standard payload, holding the execution header fields every
    /// `ExecutionPayload` version shares. The accessors below read through it.
    const fn execution(&self) -> &ExecutionPayloadV1 {
        &self.payload_inner().payload_inner.payload_inner
    }

    #[cfg(test)]
    const fn execution_mut(&mut self) -> &mut ExecutionPayloadV1 {
        &mut self.payload_inner_mut().payload_inner.payload_inner
    }

    /// Returns the Arc-specific fields when this is a [`V1`][Self::V1] payload;
    /// [`Legacy`][Self::Legacy] payloads carry none.
    pub const fn fields(&self) -> Option<ArcHeaderFieldsV1> {
        match self {
            Self::Legacy(_) => None,
            Self::V1(v) => Some(v.fields),
        }
    }

    /// Splits into the wrapped execution payload and the Arc fields, which are `None` for a
    /// [`Legacy`][Self::Legacy] payload.
    pub fn into_parts(self) -> (ExecutionPayloadV3, Option<ArcHeaderFieldsV1>) {
        match self {
            Self::Legacy(inner) => (inner, None),
            Self::V1(v) => (v.inner, Some(v.fields)),
        }
    }

    /// Returns the self-reported block hash carried in the inner payload — untrusted.
    ///
    /// Use [`validate_and_verify_hash`][Self::validate_and_verify_hash] to verify it.
    pub const fn block_hash(&self) -> B256 {
        self.execution().block_hash
    }

    /// Sets the self-reported block hash carried in the inner payload.
    ///
    /// Test-only: the only callers are the [`new`][Self::new] and
    /// [`legacy`][Self::legacy] fixture constructors, which write back the hash they
    /// derived. A received payload's hash is verified, never overwritten — see
    /// [`validate_and_verify_hash`][Self::validate_and_verify_hash].
    #[cfg(test)]
    pub(crate) const fn set_block_hash(&mut self, block_hash: B256) {
        self.execution_mut().block_hash = block_hash;
    }

    /// Returns the parent block hash.
    pub const fn parent_hash(&self) -> B256 {
        self.execution().parent_hash
    }

    /// Returns the execution header's block number.
    pub const fn execution_block_number(&self) -> u64 {
        self.execution().block_number
    }

    /// Returns the execution header's block timestamp, in seconds.
    pub const fn execution_timestamp(&self) -> u64 {
        self.execution().timestamp
    }

    /// Returns the fee recipient the proposer nominated.
    pub const fn fee_recipient(&self) -> alloy_primitives::Address {
        self.execution().fee_recipient
    }

    /// Returns the post-execution state root.
    pub const fn state_root(&self) -> B256 {
        self.execution().state_root
    }

    /// Returns the receipts trie root.
    pub const fn receipts_root(&self) -> B256 {
        self.execution().receipts_root
    }

    /// Returns the block gas limit.
    pub const fn gas_limit(&self) -> u64 {
        self.execution().gas_limit
    }

    /// Returns the gas the block's transactions consumed.
    pub const fn gas_used(&self) -> u64 {
        self.execution().gas_used
    }

    /// Returns the base fee per gas.
    pub const fn base_fee_per_gas(&self) -> U256 {
        self.execution().base_fee_per_gas
    }

    /// Returns the header's extra data, which on Arc carries the encoded base fee.
    pub const fn extra_data(&self) -> &Bytes {
        &self.execution().extra_data
    }

    /// Returns the block's transactions, each RLP-encoded.
    pub fn transactions(&self) -> &[Bytes] {
        &self.execution().transactions
    }

    /// Validates the invariants hash consistency alone does not catch — a
    /// self-consistent payload can still violate every rule below.
    ///
    /// Every rule applies to [`V1`][Self::V1] only:
    /// - Neither withdrawals nor blob gas, neither of which Arc applies.
    /// - The Arc field rules in [`ArcHeaderFieldsV1::validate`].
    ///
    /// For the consensus layer, which decides on a payload before any block exists. The execution
    /// layer does not call this: it rejects withdrawals and blob gas in
    /// `ArcEngineValidator::convert_payload_to_block` and applies the Arc field rules in
    /// `ArcConsensus::validate_header`, the gate every ingress path shares, pipeline sync included.
    /// The Arc field rules are the same function in both places, so the two cannot drift apart.
    ///
    /// [`Legacy`][Self::Legacy] payloads are accepted unchecked. They are historical
    /// blocks, already finalized under the rules in force when they were produced,
    /// and this method also runs on replay paths that decode them — applying a rule
    /// retroactively there would reject a block the chain has long since accepted.
    /// Legacy carries no Arc fields, so the Arc field rules cannot apply anyway,
    /// and the execution layer still enforces its own rules on every layout at
    /// `engine_newPayload`.
    ///
    /// Nor does anything here decide which variant is legal at a given height.
    pub fn validate(&self) -> Result<(), ArcPayloadError> {
        // See the doc comment: nothing below may judge a historical block.
        let ArcPayload::V1(v) = self else {
            return Ok(());
        };

        // Both fields exist because Arc reuses alloy's Deneb payload wholesale, not
        // because Arc has anything to put in them: Arc has no beacon chain, so no
        // withdrawal queue (the validator set lives in the validator-manager contracts),
        // and blob transactions are rejected by the pool (`no_eip4844`) and again at
        // `newPayload`, so empty and zero are the only legal values.
        // The EL enforces that at `engine_newPayload`
        // (`ArcEngineValidator::convert_payload_to_block`), so such a payload can never
        // be applied - reject it before consensus votes on a block that cannot commit.
        let withdrawals = v.inner.payload_inner.withdrawals.len();
        if withdrawals != 0 {
            return Err(ArcPayloadError::WithdrawalsNotSupported(withdrawals));
        }
        let blob_gas_used = v.inner.blob_gas_used;
        if blob_gas_used != 0 {
            return Err(ArcPayloadError::BlobGasNotSupported(blob_gas_used));
        }

        v.fields
            .validate(self.execution_block_number(), self.execution_timestamp())?;

        Ok(())
    }

    /// Reconstructs the [`ArcHeader`] this payload commits to.
    pub fn to_arc_header(&self) -> Result<ArcHeader, PayloadError> {
        Ok(self.clone().into_block_raw()?.header)
    }

    /// Derives the canonical block hash from the payload contents.
    ///
    /// Clones the payload (transaction bytes included) to reconstruct the block;
    /// gate it behind a cheaper check on per-item paths rather than calling it for
    /// every payload.
    pub fn canonical_block_hash(&self) -> Result<B256, PayloadError> {
        Ok(self.to_arc_header()?.hash_slow())
    }

    /// Checks the self-reported hash against the canonical hash, surfacing why it
    /// failed (reconstruction error vs. mismatch).
    pub fn verify_hash(&self) -> Result<(), ArcPayloadError> {
        let canonical = self.canonical_block_hash()?;
        let self_reported = self.block_hash();
        if canonical != self_reported {
            return Err(ArcPayloadError::HashMismatch {
                self_reported,
                canonical,
            });
        }
        Ok(())
    }

    /// Returns whether the self-reported hash matches the canonical hash recomputed
    /// from the payload contents.
    ///
    /// Collapses [`verify_hash`][Self::verify_hash]'s error, so a payload that cannot
    /// be reconstructed at all is indistinguishable from a tampered one. Ingress paths
    /// want [`validate_and_verify_hash`][Self::validate_and_verify_hash], which also
    /// enforces the invariants hash consistency misses.
    pub fn is_self_consistent(&self) -> bool {
        self.verify_hash().is_ok()
    }

    /// Enforces both the payload invariants ([`validate`][Self::validate]) and
    /// the hash commitment ([`verify_hash`][Self::verify_hash]) in one call — hash
    /// consistency alone does not imply validity (e.g. a payload with disagreeing
    /// timestamps hashes consistently).
    pub fn validate_and_verify_hash(&self) -> Result<(), ArcPayloadError> {
        self.validate()?;
        self.verify_hash()
    }

    /// Converts to a block with raw [`Bytes`] transactions — mirrors
    /// [`ExecutionPayloadV3::into_block_raw`].
    pub fn into_block_raw(self) -> Result<Block<Bytes, ArcHeader>, PayloadError> {
        self.into_block_raw_with_transactions_root_opt(None)
    }

    /// As [`into_block_raw`][Self::into_block_raw] but with a pre-computed
    /// transactions root, written into the header verbatim without being checked
    /// against the body. The caller owns that correctness:
    /// [`is_self_consistent`][Self::is_self_consistent] re-derives the root from the
    /// body and never sees the supplied one.
    pub fn into_block_raw_with_transactions_root(
        self,
        transactions_root: B256,
    ) -> Result<Block<Bytes, ArcHeader>, PayloadError> {
        self.into_block_raw_with_transactions_root_opt(Some(transactions_root))
    }

    /// Converts to a block with raw [`Bytes`] transactions, optionally using the
    /// given `transactions_root`.
    ///
    /// Extends the standard header with Arc's beacon-root/requests conventions
    /// (see the [module docs](self)) and any Arc fields, producing a block whose
    /// header hashes to the Arc block hash. Legacy payloads produce a
    /// [`ArcHeader::Legacy`] header; V1 payloads produce a [`ArcHeader::V1`].
    pub fn into_block_raw_with_transactions_root_opt(
        self,
        transactions_root: Option<B256>,
    ) -> Result<Block<Bytes, ArcHeader>, PayloadError> {
        let parent_hash = self.parent_hash();
        match self {
            Self::Legacy(payload_inner) => {
                let mut base =
                    payload_inner.into_block_raw_with_transactions_root_opt(transactions_root)?;
                apply_arc_header_conventions(&mut base.header, parent_hash);
                Ok(base.map_header(ArcHeader::Legacy))
            }
            Self::V1(v) => {
                let fields = v.fields;
                let mut base = v
                    .inner
                    .into_block_raw_with_transactions_root_opt(transactions_root)?;
                apply_arc_header_conventions(&mut base.header, parent_hash);
                Ok(base.map_header(|inner| ArcHeader::v1(inner, fields)))
            }
        }
    }

    /// Converts to a block, decoding transactions with [`Decodable2718`] — mirrors
    /// [`ExecutionPayloadV3::try_into_block`].
    pub fn try_into_block<T: Decodable2718>(self) -> Result<Block<T, ArcHeader>, PayloadError> {
        self.try_into_block_with(|tx| {
            T::decode_2718_exact(tx.as_ref())
                .map_err(alloy_rlp::Error::from)
                .map_err(PayloadError::from)
        })
    }

    /// Converts to a block with a custom transaction mapper — mirrors
    /// [`ExecutionPayloadV3::try_into_block_with`].
    pub fn try_into_block_with<T, F, E>(self, f: F) -> Result<Block<T, ArcHeader>, PayloadError>
    where
        F: FnMut(Bytes) -> Result<T, E>,
        E: Into<PayloadError>,
    {
        self.into_block_raw()?
            .try_map_transactions(f)
            .map_err(Into::into)
    }
}

impl<T: Decodable2718> TryFrom<ArcPayload> for Block<T, ArcHeader> {
    type Error = PayloadError;

    fn try_from(value: ArcPayload) -> Result<Self, Self::Error> {
        value.try_into_block()
    }
}

/// A bare [`ExecutionPayloadV3`] names no layout, so it wraps as [`Legacy`][ArcPayload::Legacy].
///
/// Only for a caller whose framing is already bare (see [the module docs](self#the-bare-framing)).
/// A boundary that can receive either variant must decode an [`ArcPayload`] and read the version
/// byte.
impl From<ExecutionPayloadV3> for ArcPayload {
    fn from(inner: ExecutionPayloadV3) -> Self {
        Self::Legacy(inner)
    }
}

/// Unwraps the standard execution payload, consuming the [`ArcPayload`].
/// [`try_as_legacy`][ArcPayload::try_as_legacy] is the borrowing form.
impl TryFrom<ArcPayload> for ExecutionPayloadV3 {
    type Error = UnsupportedPayloadVariant;

    fn try_from(payload: ArcPayload) -> Result<Self, Self::Error> {
        match payload {
            ArcPayload::Legacy(inner) => Ok(inner),
            v => Err(UnsupportedPayloadVariant {
                header_version: v
                    .header_version()
                    .expect("Legacy is the only variant without a header version, matched above"),
            }),
        }
    }
}

/// Both variants are variable-length, so an `ArcPayload` slot never moves an enclosing
/// container's offsets.
///
/// The encoding leads with an [`ArcPayloadVersion`] byte, whichever variant it holds. A boundary
/// whose framing is bare converts instead (see [the module docs](self#the-bare-framing)).
impl ssz::Encode for ArcPayload {
    fn is_ssz_fixed_len() -> bool {
        false
    }

    fn ssz_append(&self, buf: &mut Vec<u8>) {
        buf.push(self.ssz_version().as_byte());

        match self {
            Self::Legacy(p) => p.ssz_append(buf),
            Self::V1(v) => v.ssz_append(buf),
        }
    }

    fn ssz_bytes_len(&self) -> usize {
        let body = match self {
            Self::Legacy(p) => p.ssz_bytes_len(),
            Self::V1(v) => v.ssz_bytes_len(),
        };

        body.saturating_add(VERSION_BYTE_LEN)
    }
}

/// Reads byte 0 as the [`ArcPayloadVersion`] and decodes the body it names.
///
/// Verifies neither the block hash nor the cross-field invariants. At an ingress boundary call
/// [`validate_and_verify_hash`][ArcPayload::validate_and_verify_hash], which enforces both.
impl ssz::Decode for ArcPayload {
    fn is_ssz_fixed_len() -> bool {
        false
    }

    fn from_ssz_bytes(bytes: &[u8]) -> Result<Self, ssz::DecodeError> {
        let (&byte, body) = bytes
            .split_first()
            .ok_or(ssz::DecodeError::InvalidByteLength {
                len: bytes.len(),
                expected: VERSION_BYTE_LEN,
            })?;

        let version = ArcPayloadVersion::from_byte(byte).ok_or_else(|| {
            ssz::DecodeError::BytesInvalid(format!("unknown ArcPayload version byte: {byte}"))
        })?;

        match version {
            ArcPayloadVersion::Legacy => ExecutionPayloadV3::from_ssz_bytes(body).map(Self::Legacy),
            ArcPayloadVersion::V1 => ArcPayloadV1::from_ssz_bytes(body).map(Self::V1),
        }
    }
}

/// Message for the JSON body naming a version but carrying no Arc field.
const MISSING_V1_FIELDS: &str =
    "a version 1 ArcPayload requires height, forkId, timestampNanos, proposer, \
     encryptedApsStateRoot and nextBlockValidatorSetHash";

/// Message for the JSON body carrying the Arc fields under no version at all.
const ARC_FIELDS_WITHOUT_VERSION: &str =
    "an ArcPayload carrying height, forkId, timestampNanos, proposer, encryptedApsStateRoot \
     and nextBlockValidatorSetHash requires a version";

/// Message for the JSON body carrying part of the Arc bundle.
const PARTIAL_ARC_FIELDS: &str =
    "an ArcPayload carrying any of height, forkId, timestampNanos, proposer, \
     encryptedApsStateRoot or nextBlockValidatorSetHash requires all six";

/// JSON decode form of an [`ArcPayload`], covering both variants in one pass.
///
/// `version` and the bundle must agree: either without the other is rejected.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SerdeArcPayload {
    version: Option<ArcHeaderVersion>,
    #[serde(flatten)]
    fields: OptionalArcFields,
    #[serde(flatten)]
    inner: ExecutionPayloadV3,
}

/// JSON encode form of a [`ArcPayload::V1`] payload, borrowing the execution payload so
/// encoding does not clone it.
///
/// The field list must stay identical to [`SerdeArcPayload`]'s, minus the optionality.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SerdeArcPayloadV1Ref<'a> {
    version: ArcHeaderVersion,
    #[serde(flatten)]
    fields: ArcHeaderFieldsV1,
    #[serde(flatten)]
    inner: &'a ExecutionPayloadV3,
}

impl<'a> From<&'a ArcPayloadV1> for SerdeArcPayloadV1Ref<'a> {
    fn from(p: &'a ArcPayloadV1) -> Self {
        Self {
            version: ArcHeaderVersion::V1,
            fields: p.fields,
            inner: &p.inner,
        }
    }
}

/// Flat, self-describing JSON — see the [module docs](self). A
/// [`Legacy`][ArcPayload::Legacy] payload delegates to the [`ExecutionPayloadV3`] it wraps.
impl Serialize for ArcPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Legacy(inner) => inner.serialize(serializer),
            Self::V1(v) => SerdeArcPayloadV1Ref::from(v).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ArcPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SerdeArcPayload::deserialize(deserializer)?;
        let fields = wire.fields.into_bundle().map_err(|missing| {
            serde::de::Error::custom(format!("{PARTIAL_ARC_FIELDS}; missing {missing}"))
        })?;
        match (wire.version, fields) {
            (None, None) => Ok(Self::Legacy(wire.inner)),
            (Some(ArcHeaderVersion::V1), Some(fields)) => {
                Ok(Self::V1(ArcPayloadV1::new(wire.inner, fields)))
            }
            (Some(ArcHeaderVersion::V1), None) => Err(serde::de::Error::custom(MISSING_V1_FIELDS)),
            (None, Some(_)) => Err(serde::de::Error::custom(ARC_FIELDS_WITHOUT_VERSION)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy_consensus::{Block as AlloyBlock, BlockBody, Header};
    use alloy_eips::eip4895::Withdrawal;
    use alloy_eips::eip7685::Requests;
    use alloy_rlp::Encodable as _;
    use alloy_rpc_types_engine::{
        CancunPayloadFields, ExecutionData, ExecutionPayload, ExecutionPayloadSidecar,
        PraguePayloadFields,
    };
    use arc_shared::assertions::{
        assert_err, assert_err_matches, assert_matches, assert_ok, assert_some,
    };
    use rstest::rstest;
    use ssz::{Decode, Encode};
    use strum::VariantArray as _;

    use super::*;
    use crate::{Address, Block, TxEnvelope};

    /// Consensus timestamp of the sentinel payloads. Every sub-second digit is
    /// distinct and nonzero, so the flooring in [`ArcPayload::validate`] is exercised
    /// and a mis-scaled conversion cannot land on the same value.
    const SENTINEL_TIMESTAMP_NANOS: u64 = 1_700_000_000_123_456_789;

    /// Byte length of everything a V1 SSZ payload holds ahead of `payload_inner`: the
    /// version byte and the container's fixed section - see the layout table in the payload
    /// module docs. `ssz::Decode::ssz_fixed_len` cannot supply this: for a container
    /// with variable-length fields it returns the 4-byte offset width instead.
    const SSZ_FIXED_LEN: usize = 137;

    /// Execution timestamp of the sentinel payloads — the whole-second floor of
    /// [`SENTINEL_TIMESTAMP_NANOS`], so [`ArcPayload::new`] accepts the pair.
    const SENTINEL_TIMESTAMP_SECONDS: u64 = 1_700_000_000;

    /// An [`ExecutionPayloadV3`] over an empty block: all-zero values throughout.
    fn empty_inner() -> ExecutionPayloadV3 {
        ExecutionPayloadV3::from_block_unchecked(B256::ZERO, &Block::default())
    }

    fn default_fields() -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: 0,
            fork_id: 0,
            timestamp_nanos: 0,
            proposer: Address::repeat_byte(0),
            encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
            next_block_validator_set_hash: B256::ZERO,
        }
    }

    fn default_payload() -> ArcPayload {
        assert_ok!(ArcPayload::new(empty_inner(), default_fields()))
    }

    fn default_legacy_payload() -> ArcPayload {
        assert_ok!(ArcPayload::legacy(empty_inner()))
    }

    /// Arc fields whose every member is distinct and nonzero, so a swapped or
    /// mis-encoded field cannot hide behind a shared value.
    fn sentinel_fields() -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: 42,
            fork_id: 5,
            timestamp_nanos: SENTINEL_TIMESTAMP_NANOS,
            proposer: Address::repeat_byte(0x3c),
            // [1, 2, .., 60]
            encrypted_aps_state_root: EncryptedApsStateRoot::new(core::array::from_fn(|i| {
                u8::try_from(i).unwrap_or(0).wrapping_add(1)
            })),
            next_block_validator_set_hash: B256::repeat_byte(0xab),
        }
    }

    /// Inner payload with nonzero `block_number`, `gas_limit`, and `timestamp`, and
    /// every variable-length region left empty.
    fn sentinel_inner() -> ExecutionPayloadV3 {
        let mut inner = empty_inner();
        let v1 = &mut inner.payload_inner.payload_inner;
        v1.block_number = 42;
        v1.gas_limit = 30_000_000;
        v1.timestamp = SENTINEL_TIMESTAMP_SECONDS;
        inner
    }

    fn sentinel_payload() -> ArcPayload {
        sealed_unvalidated(sentinel_inner(), sentinel_fields())
    }

    /// [`ArcPayload::new`] without [`validate`][ArcPayload::validate]. The sentinel fields give
    /// every Arc field a distinct non-zero value so layout tests can tell them apart, and
    /// `validate` requires `fork_id` and `encrypted_aps_state_root` to be zero.
    fn sealed_unvalidated(inner: ExecutionPayloadV3, fields: ArcHeaderFieldsV1) -> ArcPayload {
        let mut payload = ArcPayload::from_parts(inner, fields);
        let canonical = assert_ok!(payload.canonical_block_hash());
        payload.set_block_hash(canonical);
        payload
    }

    /// [`sentinel_payload`] with the variable-length regions populated: two
    /// transactions of differing length and nonzero extra_data, so the pair isolates
    /// the variable-length wire layout. Withdrawals stay empty - `validate` rejects
    /// them.
    fn variable_length_payload() -> ArcPayload {
        let mut inner = sentinel_inner();
        let v1 = &mut inner.payload_inner.payload_inner;
        v1.extra_data = Bytes::from_static(b"arc-node-extra");
        v1.transactions = vec![
            Bytes::from_static(&[0x02, 0x01, 0x02, 0x03]),
            Bytes::from_static(&[0x02, 0x0a, 0x0b, 0x0c, 0x0d]),
        ];
        sealed_unvalidated(inner, sentinel_fields())
    }

    /// An inner payload and Arc fields whose timestamps are set independently, so
    /// callers can build agreeing and disagreeing pairs alike. Everything else
    /// takes [`default_fields`]'s values.
    fn timestamped_parts(
        execution_seconds: u64,
        timestamp_nanos: u64,
    ) -> (ExecutionPayloadV3, ArcHeaderFieldsV1) {
        let mut inner = empty_inner();
        inner.payload_inner.payload_inner.timestamp = execution_seconds;
        let fields = ArcHeaderFieldsV1 {
            timestamp_nanos,
            ..default_fields()
        };
        (inner, fields)
    }

    /// An inner payload and Arc fields whose execution block number and consensus
    /// height are set independently, so callers can build agreeing and disagreeing
    /// pairs alike. Everything else takes [`default_fields`]'s values.
    fn numbered_parts(block_number: u64, height: u64) -> (ExecutionPayloadV3, ArcHeaderFieldsV1) {
        let mut inner = empty_inner();
        inner.payload_inner.payload_inner.block_number = block_number;
        let fields = ArcHeaderFieldsV1 {
            height,
            ..default_fields()
        };
        (inner, fields)
    }

    /// Default parts with `fields` swapped in, for a single Arc field the rules reject.
    fn parts_with(fields: ArcHeaderFieldsV1) -> (ExecutionPayloadV3, ArcHeaderFieldsV1) {
        (empty_inner(), fields)
    }

    /// Default parts carrying a single withdrawal — a feature Arc rejects.
    fn withdrawal_parts() -> (ExecutionPayloadV3, ArcHeaderFieldsV1) {
        let mut inner = empty_inner();
        inner.payload_inner.withdrawals = vec![Withdrawal::default()];
        (inner, default_fields())
    }

    /// Default parts reporting blob gas — a feature Arc rejects.
    fn blob_gas_parts() -> (ExecutionPayloadV3, ArcHeaderFieldsV1) {
        let mut inner = empty_inner();
        inner.blob_gas_used = 1;
        (inner, default_fields())
    }

    /// A stock [`ExecutionData`] over the sentinel V3 payload with an empty (Cancun-less) sidecar.
    fn sentinel_exec_data() -> ExecutionData {
        ExecutionData {
            payload: ExecutionPayload::V3(sentinel_inner()),
            sidecar: ExecutionPayloadSidecar::none(),
        }
    }

    #[test]
    fn arc_execution_data_legacy_rebuilds_a_legacy_payload() {
        let data = ArcExecutionData::legacy(sentinel_exec_data());

        assert!(data.arc_fields().is_none());
        assert_matches!(assert_some!(data.into_arc_payload()), ArcPayload::Legacy(_));
    }

    #[test]
    fn arc_execution_data_v1_rebuilds_a_v1_payload_with_its_fields() {
        let data = ArcExecutionData::v1(sentinel_exec_data(), sentinel_fields());

        assert_eq!(data.arc_fields(), Some(sentinel_fields()));
        let ArcPayload::V1(v1) = assert_some!(data.into_arc_payload()) else {
            panic!("a V1 carrier must rebuild a V1 payload");
        };
        assert_eq!(v1.fields, sentinel_fields());
    }

    #[test]
    fn arc_execution_data_from_stock_wraps_as_legacy() {
        let data = ArcExecutionData::from(sentinel_exec_data());

        assert!(data.arc_fields().is_none());
    }

    /// A carrier whose inner payload is not `ExecutionPayloadV3` has no `ArcPayload` to rebuild,
    /// even when Arc fields are present.
    #[test]
    fn arc_execution_data_into_arc_payload_is_none_for_a_non_v3_inner() {
        let non_v3 = ExecutionData {
            payload: ExecutionPayload::V2(empty_inner().payload_inner),
            sidecar: ExecutionPayloadSidecar::none(),
        };

        assert!(ArcExecutionData::v1(non_v3, sentinel_fields())
            .into_arc_payload()
            .is_none());
    }

    /// Reth's debug carriers consume this wire shape, so the variant split must not change it.
    #[test]
    fn arc_execution_data_serde_pins_the_inner_arc_fields_shape() {
        let legacy = ArcExecutionData::legacy(sentinel_exec_data());
        let value = assert_ok!(serde_json::to_value(&legacy));
        assert_eq!(value["arc_fields"], serde_json::Value::Null);
        assert_eq!(
            value["inner"],
            assert_ok!(serde_json::to_value(legacy.inner()))
        );
        let decoded: ArcExecutionData = assert_ok!(serde_json::from_value(value));
        assert!(decoded.arc_fields().is_none());

        let v1 = ArcExecutionData::v1(sentinel_exec_data(), sentinel_fields());
        let value = assert_ok!(serde_json::to_value(&v1));
        assert_eq!(
            value["arc_fields"],
            assert_ok!(serde_json::to_value(sentinel_fields()))
        );
        let decoded: ArcExecutionData = assert_ok!(serde_json::from_value(value));
        assert_eq!(decoded.arc_fields(), Some(sentinel_fields()));
    }

    /// Every stock `ExecutionPayload` accessor forwards to the wrapped inner data. A V1 carrier's
    /// Arc fields never leak into that stock view.
    #[test]
    fn arc_execution_data_delegates_every_stock_accessor() {
        let inner = sentinel_exec_data();
        let data = ArcExecutionData::v1(inner.clone(), sentinel_fields());

        assert_eq!(data.block_number(), 42);
        assert_eq!(data.gas_limit(), 30_000_000);
        assert_eq!(data.timestamp(), SENTINEL_TIMESTAMP_SECONDS);
        assert_eq!(data.gas_used(), 0);
        assert_eq!(data.transaction_count(), 0);
        assert_eq!(data.block_hash(), inner.block_hash());
        assert_eq!(data.parent_hash(), inner.parent_hash());
        assert_eq!(data.withdrawals(), inner.withdrawals());
        assert_eq!(
            data.parent_beacon_block_root(),
            inner.parent_beacon_block_root()
        );
        assert_eq!(data.block_access_list(), inner.block_access_list());
        assert_eq!(data.slot_number(), inner.slot_number());
    }

    /// A block carrying `header` over an empty body.
    fn empty_block(header: ArcHeader) -> AlloyBlock<TxEnvelope, ArcHeader> {
        AlloyBlock {
            header,
            body: BlockBody {
                transactions: vec![],
                ommers: vec![],
                withdrawals: None,
            },
        }
    }

    /// A V1 payload from a parts pair, for tables that mix the two variants.
    fn v1_payload(parts: (ExecutionPayloadV3, ArcHeaderFieldsV1)) -> ArcPayload {
        let (inner, fields) = parts;
        ArcPayload::from_parts(inner, fields)
    }

    /// The V1 payload behind a fixture, for tests that mutate a single Arc field.
    fn v1_mut(payload: &mut ArcPayload) -> &mut ArcPayloadV1 {
        match payload {
            ArcPayload::V1(v) => v,
            ArcPayload::Legacy(_) => panic!("fixture is a V1 payload"),
        }
    }

    /// A default payload whose inner `parent_hash` is `parent`.
    /// A parent hash with no zero bytes. The fixtures leave `parent_hash` zero, where
    /// a regression hardcoding `Some(B256::ZERO)` as the beacon root aliases the
    /// parent and passes; against this it cannot.
    const NONZERO_PARENT: B256 = B256::repeat_byte(0x4d);

    fn inner_with_parent_hash(parent: B256) -> ExecutionPayloadV3 {
        let mut inner = empty_inner();
        inner.payload_inner.payload_inner.parent_hash = parent;
        inner
    }

    fn payload_with_parent_hash(parent: B256) -> ArcPayload {
        assert_ok!(ArcPayload::new(
            inner_with_parent_hash(parent),
            default_fields()
        ))
    }

    fn legacy_payload_with_parent_hash(parent: B256) -> ArcPayload {
        assert_ok!(ArcPayload::legacy(inner_with_parent_hash(parent)))
    }

    /// The same execution payload as `payload`, re-wrapped as [`ArcPayload::Legacy`] —
    /// for cases needing two layouts over one body.
    fn legacy_of(payload: ArcPayload) -> ArcPayload {
        assert_ok!(ArcPayload::legacy(payload.payload_inner().clone()))
    }

    /// A Legacy payload with every field the two canonical-hash paths could derive
    /// differently set nonzero: parent hash, base fee, blob gas, `extra_data` and a
    /// withdrawal. `validate` exempts Legacy, so the withdrawal survives construction.
    fn populated_legacy_payload() -> ArcPayload {
        let mut inner = inner_with_parent_hash(NONZERO_PARENT);
        inner.blob_gas_used = 131_072;
        inner.excess_blob_gas = 262_144;
        inner.payload_inner.withdrawals = vec![Withdrawal {
            index: 3,
            validator_index: 7,
            address: alloy_primitives::Address::repeat_byte(0x5a),
            amount: 11,
        }];
        let v1 = &mut inner.payload_inner.payload_inner;
        v1.base_fee_per_gas = alloy_primitives::U256::from(12_345u64);
        v1.extra_data = Bytes::from_static(b"arc-node-extra");
        v1.gas_limit = 30_000_000;
        assert_ok!(ArcPayload::legacy(inner))
    }

    /// The variant and the Arc fields both follow the block's header — a `Legacy`
    /// header carries none, so `fields()` is `None`.
    #[rstest]
    #[case::v1(
        ArcHeader::v1(Header::default(), sentinel_fields()),
        Some(sentinel_fields())
    )]
    #[case::legacy(ArcHeader::legacy(Header::default()), None)]
    fn from_block_unchecked_reads_arc_fields_from_header(
        #[case] header: ArcHeader,
        #[case] expected_fields: Option<ArcHeaderFieldsV1>,
    ) {
        let payload = ArcPayload::from_block_unchecked(B256::ZERO, &empty_block(header));
        assert_eq!(payload.fields(), expected_fields);
        assert_eq!(
            payload.header_version(),
            expected_fields.map(|_| ArcHeaderVersion::V1)
        );
    }

    #[test]
    fn from_block_unchecked_round_trips_arc_convention_header() {
        // A payload built through `new` produces a header that follows Arc's
        // beacon-root/requests convention, so converting it to a block and back
        // via `from_block_unchecked` reproduces the same header hash.
        let payload = sentinel_payload();
        let original_header = assert_ok!(payload.to_arc_header());
        let block: AlloyBlock<TxEnvelope, ArcHeader> = assert_ok!(payload.try_into_block());

        let restored = ArcPayload::from_block_unchecked(original_header.hash_slow(), &block);
        assert_eq!(
            assert_ok!(restored.canonical_block_hash()),
            original_header.hash_slow()
        );
        assert!(restored.is_self_consistent());
        // The Arc fields survived the round-trip through the header.
        assert_eq!(restored.fields(), Some(sentinel_fields()));
    }

    #[test]
    fn legacy_round_trip_preserves_variant_and_hash() {
        let payload = default_legacy_payload();
        let header = assert_ok!(payload.to_arc_header());
        assert_matches!(header, ArcHeader::Legacy(_));

        // Round-tripping through a block preserves the Legacy variant and hash.
        let canonical = assert_ok!(payload.canonical_block_hash());
        let block: AlloyBlock<TxEnvelope, ArcHeader> = assert_ok!(payload.try_into_block());
        let restored = ArcPayload::from_block_unchecked(canonical, &block);
        assert_matches!(restored, ArcPayload::Legacy(_));
        assert!(restored.is_self_consistent());
    }

    #[test]
    fn legacy_conversions_unwrap_legacy_and_refuse_versioned() {
        let inner = sentinel_inner();
        let legacy = ArcPayload::from(inner.clone());
        assert_eq!(legacy, ArcPayload::Legacy(inner.clone()));

        assert_eq!(assert_ok!(legacy.try_as_legacy()), &inner);
        assert_eq!(assert_ok!(ExecutionPayloadV3::try_from(legacy)), inner);

        assert_err_matches!(
            sentinel_payload().try_as_legacy(),
            UnsupportedPayloadVariant {
                header_version: ArcHeaderVersion::V1
            }
        );
        assert_err_matches!(
            ExecutionPayloadV3::try_from(sentinel_payload()),
            UnsupportedPayloadVariant {
                header_version: ArcHeaderVersion::V1
            }
        );
    }

    /// Pins the normalization `from_block_unchecked`'s docs describe, so that list
    /// cannot drift into fiction.
    #[test]
    fn from_block_unchecked_normalizes_what_the_payload_cannot_carry() {
        let inner = Header {
            block_access_list_hash: Some(B256::repeat_byte(0x77)),
            slot_number: Some(99),
            ..Header::default()
        };
        let header = ArcHeader::v1(inner, sentinel_fields());
        let block: AlloyBlock<TxEnvelope, ArcHeader> = AlloyBlock {
            header: header.clone(),
            body: BlockBody {
                transactions: vec![],
                ommers: vec![header],
                withdrawals: None,
            },
        };

        let rebuilt =
            assert_ok!(ArcPayload::from_block_unchecked(B256::ZERO, &block).to_arc_header());
        let h = rebuilt.inner();
        assert_eq!(h.base_fee_per_gas, Some(0));
        assert_eq!(h.blob_gas_used, Some(0));
        assert_eq!(h.excess_blob_gas, Some(0));
        assert_eq!(
            h.withdrawals_root,
            Some(alloy_consensus::constants::EMPTY_ROOT_HASH)
        );
        assert_eq!(
            h.ommers_hash,
            alloy_consensus::constants::EMPTY_OMMER_ROOT_HASH
        );
        assert_eq!(h.block_access_list_hash, None);
        assert_eq!(h.slot_number, None);
    }

    #[test]
    fn into_block_raw_with_transactions_root_trusts_the_caller() {
        let payload = variable_length_payload();
        let derived = assert_ok!(payload.clone().into_block_raw())
            .header
            .inner()
            .transactions_root;
        let supplied = B256::repeat_byte(0x99);
        assert_ne!(derived, supplied);

        let block = assert_ok!(payload
            .clone()
            .into_block_raw_with_transactions_root(supplied));
        assert_eq!(block.header.inner().transactions_root, supplied);
        // The payload still verifies — the supplied root never reaches verify_hash.
        assert!(payload.is_self_consistent());
    }

    /// `apply_arc_header_conventions` is variant-agnostic, so both layouts must come
    /// back carrying both conventions — a regression applying them on the V1 arm only
    /// lands on the legacy case.
    #[rstest]
    #[case::v1(payload_with_parent_hash(NONZERO_PARENT))]
    #[case::legacy(legacy_payload_with_parent_hash(NONZERO_PARENT))]
    fn into_block_raw_pins_beacon_root_and_requests_convention(#[case] payload: ArcPayload) {
        assert_eq!(payload.parent_hash(), NONZERO_PARENT);

        let header = assert_ok!(payload.to_arc_header());
        assert_eq!(
            header.inner().parent_beacon_block_root,
            Some(NONZERO_PARENT)
        );
        assert_eq!(header.inner().requests_hash, Some(EMPTY_REQUESTS_HASH));
    }

    fn sidecar_canonical_block_hash(payload: &ExecutionPayloadV3) -> Result<B256, PayloadError> {
        let parent_hash = payload.payload_inner.payload_inner.parent_hash;
        let sidecar = ExecutionPayloadSidecar::v4(
            CancunPayloadFields::new(parent_hash, vec![]),
            PraguePayloadFields::new(Requests::default()),
        );
        let block =
            ExecutionData::new(ExecutionPayload::V3(payload.clone()), sidecar).into_block_raw()?;
        Ok(block.header.hash_slow())
    }

    #[rstest]
    #[case::empty_variable_length_regions(default_payload())]
    #[case::populated_variable_length_regions(variable_length_payload())]
    #[case::nonzero_parent_hash(payload_with_parent_hash(NONZERO_PARENT))]
    #[case::legacy(default_legacy_payload())]
    #[case::legacy_nonzero_parent_hash(legacy_payload_with_parent_hash(NONZERO_PARENT))]
    #[case::legacy_populated(populated_legacy_payload())]
    fn standard_header_agrees_with_sidecar_reconstruction(#[case] payload: ArcPayload) {
        let expected = assert_ok!(sidecar_canonical_block_hash(payload.payload_inner()));
        let header = assert_ok!(payload.to_arc_header());
        assert_eq!(header.inner().hash_slow(), expected);
    }

    #[test]
    fn a_bare_execution_payload_round_trips_through_the_legacy_conversions() {
        let inner = ExecutionPayloadV3::from_block_unchecked(B256::ZERO, &Block::default());
        let historical_bytes = inner.as_ssz_bytes();

        let payload = ArcPayload::from(assert_ok!(ExecutionPayloadV3::from_ssz_bytes(
            &historical_bytes
        )));
        assert_eq!(payload, ArcPayload::Legacy(inner));
        assert_eq!(
            assert_ok!(payload.try_as_legacy()).as_ssz_bytes(),
            historical_bytes
        );
    }

    /// A buffer-absolute offset instead of a container-relative one shows up only once the
    /// buffer is non-empty.
    #[rstest]
    #[case::v1(variable_length_payload())]
    #[case::legacy(populated_legacy_payload())]
    fn ssz_append_into_a_non_empty_buffer_matches_as_ssz_bytes(#[case] payload: ArcPayload) {
        let prefix = [0x5au8; 7];
        let mut buf = prefix.to_vec();
        payload.ssz_append(&mut buf);

        assert_eq!(&buf[..prefix.len()], &prefix);
        assert_eq!(&buf[prefix.len()..], payload.as_ssz_bytes());
        assert_eq!(payload.ssz_bytes_len(), payload.as_ssz_bytes().len());
    }

    #[rstest]
    #[case::v1(default_payload())]
    #[case::v1_populated_variable_length_regions(variable_length_payload())]
    #[case::legacy(default_legacy_payload())]
    #[case::legacy_populated(populated_legacy_payload())]
    fn serde_round_trip(#[case] payload: ArcPayload) {
        let json = assert_ok!(serde_json::to_string(&payload));
        let decoded: ArcPayload = assert_ok!(serde_json::from_str(&json));
        assert_eq!(payload, decoded);
    }

    /// The guarantee the Engine API rests on: a Legacy payload is indistinguishable on the wire
    /// from the bare [`ExecutionPayloadV3`] it wraps.
    #[rstest]
    #[case::empty_variable_length_regions(historical_inner())]
    #[case::populated_variable_length_regions(populated_historical_inner())]
    fn legacy_json_is_byte_identical_to_bare_execution_payload_v3(
        #[case] inner: ExecutionPayloadV3,
    ) {
        let historical_json = assert_ok!(serde_json::to_string(&inner));

        assert_eq!(
            assert_ok!(serde_json::to_string(&ArcPayload::Legacy(inner.clone()))),
            historical_json
        );
        // And the bytes already on the wire decode back as Legacy.
        let decoded: ArcPayload = assert_ok!(serde_json::from_str(&historical_json));
        assert_eq!(decoded, ArcPayload::Legacy(inner));
    }

    /// Every key an existing consumer reads stays where it was, at the top level.
    #[test]
    fn v1_json_is_the_legacy_object_plus_the_arc_fields() {
        let payload = sentinel_payload();
        let value = assert_ok!(serde_json::to_value(&payload));
        let object = assert_some!(value.as_object());
        let execution = assert_ok!(serde_json::to_value(payload.payload_inner()));
        let execution = assert_some!(execution.as_object());
        let arc_fields = assert_ok!(serde_json::to_value(sentinel_fields()));
        let arc_fields = assert_some!(arc_fields.as_object());

        assert_eq!(object["version"], serde_json::json!("0x1"));
        for (key, expected) in execution {
            assert_eq!(
                object.get(key),
                Some(expected),
                "execution field {key} moved"
            );
        }
        for (key, expected) in arc_fields {
            assert_eq!(object.get(key), Some(expected), "Arc field {key} moved");
        }

        // No variant tag and no nesting: the three groups above are the whole object.
        assert!(!object.contains_key("V1"));
        assert!(!object.contains_key("inner"));
        assert_eq!(object.len(), execution.len() + arc_fields.len() + 1);
    }

    /// A realistic `timestamp_nanos` runs past 2^53, where a JSON number stops surviving
    /// a parser that reads numbers as doubles.
    #[test]
    fn v1_json_renders_the_arc_integers_as_hex_quantities() {
        const { assert!(SENTINEL_TIMESTAMP_NANOS > (1 << 53)) };

        let value = assert_ok!(serde_json::to_value(sentinel_payload()));

        assert_eq!(value["version"], serde_json::json!("0x1"));
        assert_eq!(value["height"], serde_json::json!("0x2a"));
        assert_eq!(value["forkId"], serde_json::json!("0x5"));
        assert_eq!(
            value["timestampNanos"],
            serde_json::json!("0x17979cfe3d85cd15")
        );
    }

    /// Without a version the body is a bare execution payload plus six unknown keys, so a
    /// malformed one that decoded to "no Arc fields here" would take the other five with it.
    #[rstest]
    #[case::with_version(true)]
    #[case::without_version(false)]
    fn json_rejects_a_malformed_arc_field(#[case] versioned: bool) {
        let mut value = assert_ok!(serde_json::to_value(sentinel_payload()));
        let object = assert_some!(value.as_object_mut());
        if !versioned {
            object.remove("version");
        }
        object.insert("encryptedApsStateRoot".into(), serde_json::json!("0xab"));

        let err = assert_err!(serde_json::from_value::<ArcPayload>(value));
        assert!(
            err.to_string().contains("invalid string length"),
            "unexpected error: {err}"
        );
    }

    #[rstest]
    #[case::with_version(true)]
    #[case::without_version(false)]
    fn json_rejects_a_partial_arc_bundle(#[case] versioned: bool) {
        let mut value = assert_ok!(serde_json::to_value(sentinel_payload()));
        let object = assert_some!(value.as_object_mut());
        if !versioned {
            object.remove("version");
        }
        object.remove("proposer");
        object.remove("forkId");

        let err = assert_err!(serde_json::from_value::<ArcPayload>(value));
        assert!(
            err.to_string()
                .contains("requires all six; missing forkId, proposer"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn json_rejects_a_version_without_the_arc_fields() {
        let mut value = assert_ok!(serde_json::to_value(default_legacy_payload()));
        assert_some!(value.as_object_mut())
            .insert("version".into(), serde_json::json!(ArcHeaderVersion::V1));

        let err = assert_err!(serde_json::from_value::<ArcPayload>(value));
        assert!(
            err.to_string().contains("requires height"),
            "unexpected error: {err}"
        );
    }

    #[rstest]
    #[case::version_absent(None)]
    #[case::version_null(Some(serde_json::Value::Null))]
    fn json_rejects_the_arc_fields_without_a_version(#[case] version: Option<serde_json::Value>) {
        let mut value = assert_ok!(serde_json::to_value(sentinel_payload()));
        let object = assert_some!(value.as_object_mut());
        match version {
            None => object.remove("version"),
            Some(null) => object.insert("version".into(), null),
        };

        let err = assert_err!(serde_json::from_value::<ArcPayload>(value));
        assert!(
            err.to_string().contains("requires a version"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn json_rejects_an_unknown_version() {
        let mut value = assert_ok!(serde_json::to_value(sentinel_payload()));
        assert_some!(value.as_object_mut()).insert("version".into(), serde_json::json!("0x2"));

        let err = assert_err!(serde_json::from_value::<ArcPayload>(value));
        assert!(
            err.to_string()
                .contains("unknown ArcHeader version byte: 2"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn is_self_consistent_false_for_non_convention_beacon_root() {
        // A header committing to a beacon root other than the parent hash is not
        // self-consistent: canonical recomputation always re-applies Arc's
        // convention. The `assert_ne!` also fails if the convention regresses to a
        // constant beacon root, since the non-convention hash would then match
        // canonical.
        let payload = payload_with_parent_hash(B256::repeat_byte(0x4d));

        // Re-hash the same payload under a non-convention beacon root (ZERO).
        let ArcHeader::V1(mut non_convention) = assert_ok!(payload.to_arc_header()) else {
            panic!("a V1 payload reconstructs a V1 header")
        };
        non_convention.inner.parent_beacon_block_root = Some(B256::ZERO);
        let non_convention_hash = non_convention.hash_slow();
        assert_ne!(non_convention_hash, payload.block_hash());

        let mut mismatched = payload.clone();
        mismatched.set_block_hash(non_convention_hash);
        assert!(!mismatched.is_self_consistent());
    }

    #[rstest]
    #[case::height_zero(v1_payload(numbered_parts(0, 0)))]
    #[case::height_nonzero(v1_payload(numbered_parts(42, 42)))]
    #[case::timestamp_sub_second_remainder(v1_payload(timestamped_parts(
        1_700_000_000,
        1_700_000_000_999_999_999
    )))]
    // A legacy payload carries no consensus timestamp to cross-check, so an
    // execution timestamp unrelated to any Arc field validates.
    #[case::legacy_ignores_consensus_timestamp(ArcPayload::Legacy(timestamped_parts(5, 0).0))]
    fn validate_accepts(#[case] payload: ArcPayload) {
        assert_ok!(payload.validate());
    }

    /// A historical block is never re-judged: `validate` accepts a legacy payload
    /// carrying the very content it rejects under V1.
    ///
    /// These are not endorsements of the content — the execution layer still refuses
    /// both at `engine_newPayload`, for either layout. They pin that a rule added to
    /// `validate` cannot retroactively reject an already-finalized block on a replay
    /// path. The V1 counterparts are `validate_rejects`' `withdrawals` and
    /// `blob_gas` cases.
    #[rstest]
    #[case::withdrawals(withdrawal_parts())]
    #[case::blob_gas(blob_gas_parts())]
    fn validate_does_not_judge_legacy_payloads(
        #[case] parts: (ExecutionPayloadV3, ArcHeaderFieldsV1),
    ) {
        let (inner, fields) = parts;
        assert_err!(v1_payload((inner.clone(), fields)).validate());

        assert_ok!(ArcPayload::Legacy(inner).validate());
    }

    /// Block production clamps to `max(parent, now)` — in whole seconds today
    /// (`generate_payload_with_retry` over `Engine::timestamp_now`). `floor` is
    /// monotone, so a nanosecond clamp agrees with it given one clock reading, skew
    /// included.
    #[rstest]
    // (parent_nanos, now_nanos)
    #[case::now_ahead_of_parent(1_700_000_000_000_000_000, 1_700_000_005_400_000_000)]
    #[case::clock_skew_clamps_to_parent(1_700_000_009_400_000_000, 1_700_000_000_000_000_000)]
    #[case::same_second_as_parent(1_700_000_000_400_000_000, 1_700_000_000_900_000_000)]
    #[case::now_just_past_second_boundary(1_700_000_000_999_999_999, 1_700_000_001_000_000_000)]
    #[case::sub_second_skew(1_700_000_001_000_000_000, 1_700_000_000_000_000_001)]
    fn validate_accepts_clamped_proposer_timestamps(
        #[case] parent_nanos: u64,
        #[case] now_nanos: u64,
    ) {
        let timestamp_nanos = parent_nanos.max(now_nanos);
        let execution_seconds = Duration::from_nanos(parent_nanos)
            .as_secs()
            .max(Duration::from_nanos(now_nanos).as_secs());

        assert_ok!(v1_payload(timestamped_parts(execution_seconds, timestamp_nanos)).validate());
    }

    #[rstest]
    #[case::height_ahead(
        v1_payload(numbered_parts(7, 8)),
        ArcHeaderFieldsError::HeightMismatch { height: 8, block_number: 7 }.into()
    )]
    #[case::height_behind(
        v1_payload(numbered_parts(9, 8)),
        ArcHeaderFieldsError::HeightMismatch { height: 8, block_number: 9 }.into()
    )]
    #[case::timestamp(
        v1_payload(timestamped_parts(5, 1_700_000_000_000_000_000)),
        ArcHeaderFieldsError::TimestampMismatch {
            execution_seconds: 5,
            timestamp_nanos: 1_700_000_000_000_000_000,
            expected_seconds: 1_700_000_000,
        }.into()
    )]
    // Two clock reads straddling a second boundary: each correct, the pair is not.
    #[case::timestamps_sampled_across_second_boundary(
        v1_payload(timestamped_parts(1_700_000_001, 1_700_000_000_999_999_999)),
        ArcHeaderFieldsError::TimestampMismatch {
            execution_seconds: 1_700_000_001,
            timestamp_nanos: 1_700_000_000_999_999_999,
            expected_seconds: 1_700_000_000,
        }.into()
    )]
    #[case::withdrawals(
        v1_payload(withdrawal_parts()),
        ArcPayloadError::WithdrawalsNotSupported(1)
    )]
    #[case::blob_gas(v1_payload(blob_gas_parts()), ArcPayloadError::BlobGasNotSupported(1))]
    #[case::fork_id(
        v1_payload(parts_with(ArcHeaderFieldsV1 { fork_id: 1, ..default_fields() })),
        ArcHeaderFieldsError::NonZeroForkId(1).into()
    )]
    #[case::encrypted_aps_state_root(
        v1_payload(parts_with(ArcHeaderFieldsV1 {
            encrypted_aps_state_root: EncryptedApsStateRoot::with_last_byte(1),
            ..default_fields()
        })),
        ArcHeaderFieldsError::NonZeroEncryptedApsStateRoot.into()
    )]
    fn validate_rejects(#[case] payload: ArcPayload, #[case] expected: ArcPayloadError) {
        let actual = assert_err!(payload.validate());
        assert_eq!(actual.to_string(), expected.to_string());
    }

    /// `new` validates before deriving the hash, so every invariant `validate`
    /// enforces rejects construction too, with the same error.
    #[rstest]
    #[case::height(numbered_parts(7, 8))]
    #[case::timestamp(timestamped_parts(5, 1_700_000_000_000))]
    #[case::withdrawals(withdrawal_parts())]
    #[case::blob_gas(blob_gas_parts())]
    fn new_propagates_validate_error(#[case] parts: (ExecutionPayloadV3, ArcHeaderFieldsV1)) {
        let (inner, fields) = parts;
        let expected = assert_err!(ArcPayload::from_parts(inner.clone(), fields).validate());
        let actual = assert_err!(ArcPayload::new(inner, fields));
        // ArcPayloadError is not PartialEq; both sides are real errors, so comparing
        // renderings is an equality check rather than a hardcoded message.
        assert_eq!(actual.to_string(), expected.to_string());
    }

    #[test]
    fn is_self_consistent_hides_reconstruction_failure() {
        let mut inner = empty_inner();
        inner.payload_inner.payload_inner.base_fee_per_gas =
            alloy_primitives::U256::from(u64::MAX) + alloy_primitives::U256::from(1u64);
        let payload = ArcPayload::from_parts(inner, default_fields());

        assert!(!payload.is_self_consistent());
        // Only reconstruction fails; the cross-field invariants hold.
        assert_ok!(payload.validate());
        assert_err_matches!(
            payload.validate_and_verify_hash(),
            ArcPayloadError::Payload(PayloadError::BaseFee(_))
        );
    }

    #[test]
    fn is_self_consistent_does_not_imply_valid() {
        // A payload whose execution timestamp and consensus timestamp disagree
        // still hashes consistently — each is committed to the hash independently —
        // yet violates Arc's single-timestamp model. Hash consistency alone must
        // not be treated as validity.
        let (inner, fields) = timestamped_parts(5, 1_700_000_000_000);
        let mut payload = ArcPayload::from_parts(inner, fields);
        // Commit the canonical hash so the payload is genuinely self-consistent.
        let canonical = assert_ok!(payload.canonical_block_hash());
        payload.set_block_hash(canonical);

        // Hash consistency holds, but the cross-field timestamp invariant does not.
        assert!(payload.is_self_consistent());
        assert_err!(payload.validate());

        // The combined helper closes the gap: it rejects on the timestamp invariant
        // before ever comparing hashes.
        assert_err_matches!(
            payload.validate_and_verify_hash(),
            ArcPayloadError::Fields(ArcHeaderFieldsError::TimestampMismatch { .. })
        );
    }

    #[test]
    fn validate_and_verify_hash_rejects_hash_mismatch() {
        // Valid timestamps but a tampered self-reported hash: validate() passes,
        // the hash commitment fails.
        let mut payload = default_payload();
        payload.set_block_hash(B256::repeat_byte(0xab));
        assert_ok!(payload.validate());
        assert_err_matches!(
            payload.validate_and_verify_hash(),
            ArcPayloadError::HashMismatch { self_reported, canonical }
                if self_reported == B256::repeat_byte(0xab) && canonical != self_reported
        );
    }

    #[test]
    fn validate_and_verify_hash_accepts_valid_payload() {
        assert_ok!(default_payload().validate_and_verify_hash());
    }

    #[test]
    fn ssz_layout_matches_module_docs() {
        const INNER_FIXED_LEN: usize = 528;
        /// The offset counts from the container, which starts after the version byte.
        const CONTAINER_FIXED_LEN: usize = SSZ_FIXED_LEN - 1;

        let fields = sentinel_fields();
        let payload_inner_offset =
            u32::try_from(CONTAINER_FIXED_LEN).expect("the fixed section fits an SSZ offset");
        let expected: Vec<u8> = [
            &[ArcPayloadVersion::V1.as_byte()][..],
            &fields.height.to_le_bytes(),
            &fields.fork_id.to_le_bytes(),
            &fields.timestamp_nanos.to_le_bytes(),
            fields.proposer.to_alloy_address().as_slice(),
            fields.encrypted_aps_state_root.as_slice(),
            fields.next_block_validator_set_hash.as_slice(),
            &payload_inner_offset.to_le_bytes(),
        ]
        .concat();
        assert_eq!(expected.len(), SSZ_FIXED_LEN);

        // Empty extra_data, transactions and withdrawals, so nothing follows the two
        // fixed sections.
        let bytes = sentinel_payload().as_ssz_bytes();
        assert_eq!(bytes.len(), SSZ_FIXED_LEN + INNER_FIXED_LEN);
        assert_eq!(&bytes[..SSZ_FIXED_LEN], expected);
    }

    #[rstest]
    #[case::legacy(default_legacy_payload(), ArcPayloadVersion::Legacy)]
    #[case::populated_legacy(legacy_of(variable_length_payload()), ArcPayloadVersion::Legacy)]
    #[case::v1_empty_variable_length_regions(default_payload(), ArcPayloadVersion::V1)]
    #[case::v1_populated_variable_length_regions(variable_length_payload(), ArcPayloadVersion::V1)]
    fn ssz_leads_with_the_version_byte_and_round_trips(
        #[case] payload: ArcPayload,
        #[case] version: ArcPayloadVersion,
    ) {
        let bytes = payload.as_ssz_bytes();

        assert_eq!(bytes.first(), Some(&version.as_byte()));
        assert_eq!(assert_ok!(ArcPayload::from_ssz_bytes(&bytes)), payload);
    }

    #[test]
    fn from_ssz_bytes_rejects_an_unknown_version() {
        let mut bytes = default_payload().as_ssz_bytes();
        bytes[0] = 0x07;

        assert_err_matches!(
            ArcPayload::from_ssz_bytes(&bytes),
            ssz::DecodeError::BytesInvalid(msg)
                if msg.contains("unknown ArcPayload version byte: 7")
        );
    }

    /// Every byte [`ArcPayloadVersion::from_byte`] claims must be the one
    /// [`ArcPayloadVersion::as_byte`] writes. Two variants on one byte, or a version decoding
    /// from a byte it does not encode, would make one layout decode as the other.
    ///
    /// Ranging the byte space cannot see a variant with no `from_byte` arm, so `VARIANTS` covers
    /// that direction.
    #[test]
    fn mapped_version_bytes_round_trip() {
        for byte in u8::MIN..=u8::MAX {
            let Some(version) = ArcPayloadVersion::from_byte(byte) else {
                continue;
            };
            assert_eq!(
                version.as_byte(),
                byte,
                "{version:?} decodes from {byte:#04x} but encodes as something else"
            );
        }

        for &version in ArcPayloadVersion::VARIANTS {
            assert_eq!(
                ArcPayloadVersion::from_byte(version.as_byte()),
                Some(version),
                "from_byte does not map {version:?} back from the byte {:#04x} it writes",
                version.as_byte()
            );
        }
    }

    #[test]
    fn variable_length_sentinel_populates_every_permitted_region() {
        // Were a region empty, the variable-length cases would duplicate the empty ones.
        let payload = variable_length_payload();
        assert_eq!(payload.transactions().len(), 2);
        assert!(!payload.extra_data().is_empty());
    }

    #[test]
    fn canonical_block_hash_stability() {
        let p = default_payload();
        assert_eq!(
            assert_ok!(p.canonical_block_hash()),
            assert_ok!(p.canonical_block_hash())
        );
    }

    /// Every Arc field and the inner payload are committed to the block hash, so
    /// mutating any one of them re-derives a different hash — and leaves the
    /// untouched self-reported hash stale, breaking self-consistency.
    #[rstest]
    #[case::inner_payload(
        |p: &mut ArcPayloadV1| p.inner.payload_inner.payload_inner.block_number = 1
    )]
    #[case::encrypted_aps_state_root(
        |p: &mut ArcPayloadV1| p.fields.encrypted_aps_state_root[0] ^= 0xff
    )]
    #[case::next_block_validator_set_hash(
        |p: &mut ArcPayloadV1| p.fields.next_block_validator_set_hash = B256::repeat_byte(0x01)
    )]
    #[case::fork_id(|p: &mut ArcPayloadV1| p.fields.fork_id ^= 1)]
    #[case::timestamp_nanos(|p: &mut ArcPayloadV1| p.fields.timestamp_nanos ^= 1)]
    #[case::proposer(|p: &mut ArcPayloadV1| p.fields.proposer = Address::repeat_byte(0x01))]
    fn canonical_block_hash_changes_on_field_mutation(#[case] mutate: fn(&mut ArcPayloadV1)) {
        let mut payload = default_payload();
        let base = assert_ok!(payload.canonical_block_hash());

        mutate(v1_mut(&mut payload));
        assert_ne!(base, assert_ok!(payload.canonical_block_hash()));
        assert!(!payload.is_self_consistent());
    }

    #[rstest]
    #[case::v1(default_payload())]
    #[case::legacy(default_legacy_payload())]
    fn is_self_consistent_true_for_freshly_constructed_and_decoded(#[case] payload: ArcPayload) {
        assert!(payload.is_self_consistent());

        // from_ssz_bytes preserves the stored hash without recomputing, so a
        // faithfully round-tripped payload stays self-consistent.
        let decoded = assert_ok!(ArcPayload::from_ssz_bytes(&payload.as_ssz_bytes()));
        assert!(decoded.is_self_consistent());
    }

    #[test]
    fn from_ssz_bytes_rejects_truncated_input() {
        // The tail of the SSZ encoding is `payload_inner`'s variable-length data;
        // the fixed section holds the inline Arc fields plus `payload_inner`'s
        // 4-byte offset. Dropping the final byte leaves that variable region
        // shorter than its declared offset, so the container layout no longer
        // resolves and decoding fails.
        let encoded = default_payload().as_ssz_bytes();
        let truncated = &encoded[..encoded.len() - 1];
        // 528 is the fixed section of the inner `ExecutionPayloadV3`, whose first
        // variable offset now points past the shortened body.
        assert_err_matches!(
            ArcPayload::from_ssz_bytes(truncated),
            ssz::DecodeError::OffsetOutOfBounds(528)
        );
    }

    #[test]
    fn from_ssz_bytes_trailing_withdrawal_does_not_survive_validation() {
        // 44 bytes = the SSZ fixed length of one Withdrawal.
        let mut appended = default_payload().as_ssz_bytes();
        appended.extend_from_slice(&[0u8; 44]);

        let decoded = assert_ok!(ArcPayload::from_ssz_bytes(&appended));
        assert_eq!(decoded.payload_inner().payload_inner.withdrawals.len(), 1);
        assert!(!decoded.is_self_consistent());
        assert_err_matches!(
            decoded.validate_and_verify_hash(),
            ArcPayloadError::WithdrawalsNotSupported(1)
        );

        // A tail that cannot form whole withdrawals fails at decode instead.
        let mut ragged = default_payload().as_ssz_bytes();
        ragged.extend_from_slice(&[0u8; 7]);
        assert_err!(ArcPayload::from_ssz_bytes(&ragged));
    }

    /// A bare execution payload leads with `parent_hash`, whose first byte can equal a version
    /// byte. Nothing feeds bare bytes to [`ArcPayload`]. This pins that the container geometry
    /// rejects them if anything ever does.
    #[test]
    fn a_bare_body_colliding_with_a_version_byte_still_fails() {
        for &version in ArcPayloadVersion::VARIANTS {
            let inner = inner_with_parent_hash(B256::repeat_byte(version.as_byte()));
            let bytes = inner.as_ssz_bytes();
            assert_eq!(
                bytes.first(),
                Some(&version.as_byte()),
                "fixture no longer collides with the {version:?} version byte"
            );

            let expected = match version {
                // Each field moves one byte left, so an offset reads `02 00 00 10`: the tail of
                // one `528` offset and the head of the next.
                ArcPayloadVersion::Legacy => ssz::DecodeError::OffsetOutOfBounds(0x1000_0002),
                // A V1 container reads `payload_inner`'s offset from bytes inside the bare
                // `logs_bloom`, which this fixture leaves zero.
                ArcPayloadVersion::V1 => ssz::DecodeError::OffsetIntoFixedPortion(0),
            };
            assert_eq!(
                assert_err!(ArcPayload::from_ssz_bytes(&bytes)),
                expected,
                "{version:?}"
            );
        }
    }

    /// A length error, not a panic on the empty slice.
    #[test]
    fn from_ssz_bytes_rejects_empty_input() {
        assert_err_matches!(
            ArcPayload::from_ssz_bytes(&[]),
            ssz::DecodeError::InvalidByteLength {
                len: 0,
                expected: 1
            }
        );
    }

    #[test]
    fn from_ssz_bytes_does_not_verify_block_hash() {
        // A payload carrying a bogus self-reported hash must still decode: the hash
        // is untrusted and only checked via is_self_consistent().
        let mut p = default_payload();
        p.set_block_hash(B256::repeat_byte(0xab));
        let bytes = p.as_ssz_bytes();

        let decoded = assert_ok!(ArcPayload::from_ssz_bytes(&bytes));
        assert_eq!(decoded.block_hash(), B256::repeat_byte(0xab));
        assert!(!decoded.is_self_consistent());
    }

    /// Pins the block hash and wire spec for any external reimplementation.
    ///
    /// Both cases use [`sentinel_fields`] rather than all-zero inputs so the pinned
    /// bytes catch a swapped or mis-encoded field, and differ only in whether the
    /// variable-length regions are populated — so the second golden additionally
    /// covers the nonzero transactions_root/withdrawals_root derivation and the
    /// variable-length wire layout.
    ///
    /// Pins each stage so a reimplementation can diff byte-for-byte:
    /// - `arc_header_rlp`: RLP encoding of the reconstructed [`ArcHeader`].
    /// - `block_hash`: `keccak256(arc_header_rlp)`.
    /// - `encode_ssz`: the complete [`ssz::Encode::as_ssz_bytes`] wire encoding.
    ///
    /// A change to any field means the header layout or wire spec changed, so any
    /// reimplementation must be updated to match.
    #[rstest]
    #[case::empty_variable_length_regions(sentinel_payload(), "block_hash_is_stable")]
    #[case::populated_variable_length_regions(
        variable_length_payload(),
        "block_hash_is_stable_with_variable_length_data"
    )]
    fn block_hash_is_stable(#[case] payload: ArcPayload, #[case] golden: &str) {
        let arc_header = assert_ok!(payload.to_arc_header());
        let mut arc_header_rlp = Vec::new();
        arc_header.encode(&mut arc_header_rlp);

        // Name the golden explicitly: goldie derives it from the test function
        // path, which for an rstest case is the generated per-case function.
        goldie::new!()
            .name(golden)
            .build()
            .assert_json(serde_json::json!({
                "arc_header_rlp": alloy_primitives::hex::encode(&arc_header_rlp),
                "block_hash": format!("{}", arc_header.hash_slow()),
                "encode_ssz": alloy_primitives::hex::encode(payload.as_ssz_bytes()),
            }));
    }

    /// The V1 SSZ encoding of [`sentinel_payload`], as the `encode_ssz` field of the
    /// `block_hash_is_stable` golden froze it.
    ///
    /// Restated as a constant rather than read from the golden: regenerating a golden makes
    /// its test pass again, which is exactly what a wire break must not be able to do.
    const FROZEN_V1_SSZ: &str = "\
        012a000000000000000500000015cd853dfe9c97173c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c010203040506070809\
        0a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b\
        3cabababababababababababababababababababababababababababababababab8800000000000000000000000000000000\
        00000000000000000000000000000000000000000000000000000000000000000000000000000056e81f171bcc55a6ff8345\
        e692c0f86e5b48e01b996cadc001622fb5e363b42156e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e3\
        63b4210000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
        0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
        0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
        0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
        0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
        00000000000000000000000000000000000000000000000000000000000000000000000000000000002a0000000000000080\
        c3c90100000000000000000000000000f1536500000000100200000000000000000000000000000000000000000000000000\
        0000000000000000001ad39e06a570175b557df95c95210f9af96c8cdfdbbe25b1c4bf82fce55e0fbe100200001002000000\
        000000000000000000000000000000";

    #[test]
    fn decodes_a_frozen_v1_ssz_body() {
        let bytes = assert_ok!(alloy_primitives::hex::decode(FROZEN_V1_SSZ));

        let decoded = assert_ok!(ArcPayload::from_ssz_bytes(&bytes));

        assert_eq!(decoded, sentinel_payload());
        assert!(decoded.is_self_consistent());
        assert_eq!(decoded.as_ssz_bytes(), bytes);
    }

    /// A stored row as it sits on disk: a bare [`ExecutionPayloadV3`] with the fixed
    /// fields set and every variable-length region empty.
    fn historical_inner() -> ExecutionPayloadV3 {
        let mut payload = ExecutionPayloadV3::from_block_unchecked(B256::ZERO, &Block::default());
        let v1 = &mut payload.payload_inner.payload_inner;
        v1.block_number = 99;
        v1.gas_limit = 30_000_000;
        v1.gas_used = 21_000;
        v1.timestamp = 1_700_000_123;
        v1.block_hash = B256::repeat_byte(0x7c);
        payload.blob_gas_used = 131_072;
        payload.excess_blob_gas = 262_144;
        payload
    }

    /// [`historical_inner`] with transactions, `extra_data` and a withdrawal, so the
    /// golden also covers the SSZ variable-length offsets and the
    /// transactions/withdrawals root derivation on the Legacy arm.
    fn populated_historical_inner() -> ExecutionPayloadV3 {
        let mut payload = historical_inner();
        payload.payload_inner.withdrawals = vec![Withdrawal {
            index: 3,
            validator_index: 7,
            address: alloy_primitives::Address::repeat_byte(0x5a),
            amount: 11,
        }];
        let v1 = &mut payload.payload_inner.payload_inner;
        v1.extra_data = Bytes::from_static(b"arc-node-extra");
        v1.transactions = vec![
            Bytes::from_static(&[0x02, 0x01, 0x02, 0x03]),
            Bytes::from_static(&[0x02, 0x0a, 0x0b, 0x0c, 0x0d]),
        ];
        payload
    }

    /// The Legacy arm carries the back-compat guarantee, so it gets the same
    /// empty/populated golden pair as [`block_hash_is_stable`].
    #[rstest]
    #[case::empty_variable_length_regions(
        historical_inner(),
        "legacy_execution_payload_v3_ssz_is_stable"
    )]
    #[case::populated_variable_length_regions(
        populated_historical_inner(),
        "legacy_execution_payload_v3_ssz_is_stable_with_variable_length_data"
    )]
    fn legacy_execution_payload_v3_ssz_is_stable(
        #[case] payload: ExecutionPayloadV3,
        #[case] golden: &str,
    ) {
        // The bare framing: what V3 decided rows and V1 block rows carry after their row tag.
        let execution_payload_v3_ssz = payload.as_ssz_bytes();

        let decoded = ArcPayload::from(assert_ok!(ExecutionPayloadV3::from_ssz_bytes(
            &execution_payload_v3_ssz
        )));
        assert_eq!(decoded, ArcPayload::Legacy(payload.clone()));
        assert_eq!(decoded.header_version(), None);
        assert_eq!(decoded.block_hash(), B256::repeat_byte(0x7c));
        assert_eq!(
            assert_ok!(decoded.try_as_legacy()).as_ssz_bytes(),
            execution_payload_v3_ssz
        );

        // The version-first encoding: version byte, then the same body.
        let arc_payload_legacy_ssz = decoded.as_ssz_bytes();
        assert_eq!(
            arc_payload_legacy_ssz.first(),
            Some(&ArcPayloadVersion::Legacy.as_byte())
        );
        assert_eq!(&arc_payload_legacy_ssz[1..], execution_payload_v3_ssz);

        // Name the golden explicitly: goldie derives it from the test function path,
        // which for an rstest case is the generated per-case function.
        goldie::new!()
            .name(golden)
            .build()
            .assert_json(serde_json::json!({
                "execution_payload_v3_ssz": alloy_primitives::hex::encode(&execution_payload_v3_ssz),
                "arc_payload_legacy_ssz": alloy_primitives::hex::encode(&arc_payload_legacy_ssz),
                "self_reported_block_hash": format!("{}", decoded.block_hash()),
                "canonical_block_hash": format!(
                    "{}",
                    decoded.canonical_block_hash().expect("canonical hash")
                ),
            }));
    }
}

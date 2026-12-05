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

//! Arc's Engine API payload types.
//!
//! `engine_getPayload` responses carry an [`ArcPayload`], which serializes flat: a
//! [`Legacy`][ArcPayload::Legacy] payload is byte-identical to the `ExecutionPayloadV3` served
//! before this type existed, and a [`V1`][ArcPayload::V1] payload adds the Arc commitments as
//! further keys of that same object. The envelopes around it keep reth's field names and JSON
//! shape.
//!
//! V3, V4 and V5 are served for every block. V1, V2 and V6 keep reth's stock envelopes, which have
//! nowhere to carry the Arc commitments, so they serve [`Legacy`][ArcPayload::Legacy] blocks only.

use alloy_eips::eip7685::Requests;
use alloy_primitives::{Bytes, U256};
use alloy_rpc_types_engine::{
    BlobsBundleV1, BlobsBundleV2, CancunPayloadFields, ExecutionData, ExecutionPayload,
    ExecutionPayloadEnvelopeV2, ExecutionPayloadEnvelopeV6, ExecutionPayloadFieldV2,
    ExecutionPayloadSidecar, ExecutionPayloadV1, ExecutionPayloadV4, PraguePayloadFields,
};
use arc_consensus_types::payload::{ArcExecutionData, ArcPayload};
use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
use arc_primitives::{ArcBlock, ArcPrimitives};
use reth_engine_primitives::EngineTypes;
use reth_ethereum_engine_primitives::BuiltPayloadConversionError;
use reth_payload_primitives::{BuiltPayload, PayloadTypes};
use reth_primitives_traits::SealedBlock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ArcBuiltPayload {
    block: Arc<SealedBlock<ArcBlock>>,
    fees: U256,
    requests: Option<Requests>,
    block_access_list: Option<Bytes>,
}

impl ArcBuiltPayload {
    pub const fn new(
        block: Arc<SealedBlock<ArcBlock>>,
        fees: U256,
        requests: Option<Requests>,
        block_access_list: Option<Bytes>,
    ) -> Self {
        Self {
            block,
            fees,
            requests,
            block_access_list,
        }
    }

    pub fn block(&self) -> &SealedBlock<ArcBlock> {
        &self.block
    }

    pub const fn fees(&self) -> U256 {
        self.fees
    }
}

impl BuiltPayload for ArcBuiltPayload {
    type Primitives = ArcPrimitives;

    fn block(&self) -> &SealedBlock<ArcBlock> {
        self.block()
    }

    fn fees(&self) -> U256 {
        self.fees()
    }

    fn block_access_list(&self) -> Option<&Bytes> {
        self.block_access_list.as_ref()
    }

    fn requests(&self) -> Option<Requests> {
        self.requests.clone()
    }
}

/// Error converting a built payload into an `engine_getPayload` response.
#[derive(Debug, thiserror::Error)]
pub enum ArcEnvelopeError {
    /// The stock V1, V2 and V6 `executionPayload` shapes have nowhere to carry the Arc
    /// commitments.
    #[error("this engine_getPayload version cannot carry the Arc fields of a V1 block")]
    ArcFieldsNotCarried,
    #[error(transparent)]
    Conversion(#[from] BuiltPayloadConversionError),
}

/// `engine_getPayloadV3` response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcEnvelopeV3 {
    pub execution_payload: ArcPayload,
    pub block_value: U256,
    pub blobs_bundle: BlobsBundleV1,
    pub should_override_builder: bool,
}

/// `engine_getPayloadV4` response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcEnvelopeV4 {
    pub execution_payload: ArcPayload,
    pub block_value: U256,
    pub blobs_bundle: BlobsBundleV1,
    pub should_override_builder: bool,
    pub execution_requests: Requests,
}

/// `engine_getPayloadV5` response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcEnvelopeV5 {
    pub execution_payload: ArcPayload,
    pub block_value: U256,
    pub blobs_bundle: BlobsBundleV2,
    pub should_override_builder: bool,
    pub execution_requests: Requests,
}

/// The built block as a payload, with the variant read off its header.
fn arc_payload(payload: &ArcBuiltPayload) -> ArcPayload {
    let sealed = payload.block();
    ArcPayload::from_block_unchecked(sealed.hash(), &sealed.clone_block())
}

/// Errors for a [`V1`][ArcPayload::V1] block, which a stock envelope would serve without its Arc
/// fields.
fn ensure_legacy(payload: &ArcBuiltPayload) -> Result<(), ArcEnvelopeError> {
    if payload.block.header().fields().is_some() {
        return Err(ArcEnvelopeError::ArcFieldsNotCarried);
    }
    Ok(())
}

impl TryFrom<ArcBuiltPayload> for ExecutionPayloadV1 {
    type Error = ArcEnvelopeError;

    fn try_from(payload: ArcBuiltPayload) -> Result<Self, Self::Error> {
        ensure_legacy(&payload)?;
        Ok(Self::from_block_unchecked(
            payload.block.hash(),
            &Arc::unwrap_or_clone(payload.block).into_block(),
        ))
    }
}

impl TryFrom<ArcBuiltPayload> for ExecutionPayloadEnvelopeV2 {
    type Error = ArcEnvelopeError;

    fn try_from(payload: ArcBuiltPayload) -> Result<Self, Self::Error> {
        ensure_legacy(&payload)?;
        Ok(Self {
            block_value: payload.fees,
            execution_payload: ExecutionPayloadFieldV2::from_block_unchecked(
                payload.block.hash(),
                &Arc::unwrap_or_clone(payload.block).into_block(),
            ),
        })
    }
}

// Arc's engine validator rejects blob transactions, so every built payload has an empty bundle.

impl TryFrom<ArcBuiltPayload> for ArcEnvelopeV3 {
    type Error = ArcEnvelopeError;

    fn try_from(value: ArcBuiltPayload) -> Result<Self, Self::Error> {
        Ok(Self {
            execution_payload: arc_payload(&value),
            block_value: value.fees(),
            blobs_bundle: BlobsBundleV1::empty(),
            // The spec leaves the heuristic to the client and says to send false when the
            // client implements none.
            should_override_builder: false,
        })
    }
}

impl TryFrom<ArcBuiltPayload> for ArcEnvelopeV4 {
    type Error = ArcEnvelopeError;

    fn try_from(value: ArcBuiltPayload) -> Result<Self, Self::Error> {
        Ok(Self {
            execution_payload: arc_payload(&value),
            block_value: value.fees(),
            blobs_bundle: BlobsBundleV1::empty(),
            should_override_builder: false,
            execution_requests: value.requests.unwrap_or_default(),
        })
    }
}

impl TryFrom<ArcBuiltPayload> for ArcEnvelopeV5 {
    type Error = ArcEnvelopeError;

    fn try_from(value: ArcBuiltPayload) -> Result<Self, Self::Error> {
        Ok(Self {
            execution_payload: arc_payload(&value),
            block_value: value.fees(),
            blobs_bundle: BlobsBundleV2::empty(),
            should_override_builder: false,
            execution_requests: value.requests.unwrap_or_default(),
        })
    }
}

impl TryFrom<ArcBuiltPayload> for ExecutionPayloadEnvelopeV6 {
    type Error = ArcEnvelopeError;

    fn try_from(payload: ArcBuiltPayload) -> Result<Self, Self::Error> {
        ensure_legacy(&payload)?;
        let ArcBuiltPayload {
            block,
            fees,
            requests,
            block_access_list,
        } = payload;
        let block_access_list =
            block_access_list.ok_or(BuiltPayloadConversionError::MissingBlockAccessList)?;

        Ok(Self {
            execution_payload: ExecutionPayloadV4::from_block_unchecked_with_bal(
                block.hash(),
                &Arc::unwrap_or_clone(block).into_block(),
                block_access_list,
            ),
            block_value: fees,
            should_override_builder: false,
            blobs_bundle: BlobsBundleV2::empty(),
            execution_requests: requests.unwrap_or_default(),
        })
    }
}

impl From<ArcBuiltPayload> for ArcExecutionData {
    fn from(payload: ArcBuiltPayload) -> Self {
        let arc_fields = payload.block.header().fields();
        let ArcBuiltPayload {
            block,
            requests,
            block_access_list,
            ..
        } = payload;
        let block_hash = block.hash();
        let block = Arc::unwrap_or_clone(block).into_block();

        let (payload, sidecar) = ExecutionPayload::from_block_unchecked_with_extras(
            block_hash,
            &block,
            block_access_list,
        );

        let sidecar = match (requests, block.header.inner().parent_beacon_block_root) {
            (Some(requests), Some(parent_beacon_block_root)) => ExecutionPayloadSidecar::v4(
                CancunPayloadFields {
                    parent_beacon_block_root,
                    versioned_hashes: block.body.blob_versioned_hashes_iter().copied().collect(),
                },
                PraguePayloadFields::new(requests),
            ),
            _ => sidecar,
        };

        Self::new(ExecutionData::new(payload, sidecar), arc_fields)
    }
}

/// The Arc engine's payload types.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ArcEngineTypes;

impl PayloadTypes for ArcEngineTypes {
    type ExecutionData = ArcExecutionData;
    type BuiltPayload = ArcBuiltPayload;
    type PayloadAttributes = ArcPayloadAttributes;

    /// The block in the shape the engine tree ingests.
    ///
    /// Reads the Arc fields off the header before stripping it to build the stock payload, so the
    /// validator can rebuild a V1 header from them on ingress. A Legacy header carries no fields.
    fn block_to_payload(block: SealedBlock<ArcBlock>, bal: Option<Bytes>) -> ArcExecutionData {
        let hash = block.hash();
        let arc_fields = block.header().fields();

        let (payload, sidecar) = ExecutionPayload::from_block_unchecked_with_extras(
            hash,
            &block.into_block().map_header(|header| header.into_inner()),
            bal,
        );
        ArcExecutionData::new(ExecutionData { payload, sidecar }, arc_fields)
    }
}

impl EngineTypes for ArcEngineTypes {
    type ExecutionPayloadEnvelopeV1 = ExecutionPayloadV1;
    type ExecutionPayloadEnvelopeV2 = ExecutionPayloadEnvelopeV2;
    type ExecutionPayloadEnvelopeV3 = ArcEnvelopeV3;
    type ExecutionPayloadEnvelopeV4 = ArcEnvelopeV4;
    type ExecutionPayloadEnvelopeV5 = ArcEnvelopeV5;
    type ExecutionPayloadEnvelopeV6 = ExecutionPayloadEnvelopeV6;
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{BlockBody, Header};
    use alloy_primitives::B256;
    use arc_consensus_types::header::{ArcHeader, ArcHeaderFieldsV1, EncryptedApsStateRoot};
    use arc_consensus_types::Address;

    use super::*;

    fn payload(requests: Option<Requests>) -> ArcBuiltPayload {
        let block = SealedBlock::from(ArcBlock::default());
        ArcBuiltPayload::new(Arc::new(block), U256::from(42), requests, None)
    }

    fn v1_fields() -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: 7,
            fork_id: 1,
            timestamp_nanos: 0,
            proposer: Address::repeat_byte(0xaa),
            encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
            next_block_validator_set_hash: B256::ZERO,
        }
    }

    #[test]
    fn exposes_built_payload_fields() {
        let requests = Requests::new(vec![Bytes::from_static(&[1, 2])]);
        let payload = payload(Some(requests.clone()));

        assert_eq!(payload.fees(), U256::from(42));
        assert_eq!(BuiltPayload::requests(&payload), Some(requests));
        assert_eq!(payload.block().body().transactions.len(), 0);
    }

    #[test]
    fn converts_v1_and_v2_payloads() {
        let v1 = ExecutionPayloadV1::try_from(payload(None)).unwrap();
        let v2 = ExecutionPayloadEnvelopeV2::try_from(payload(None)).unwrap();

        assert_eq!(v1.block_number, 0);
        assert_eq!(v2.block_value, U256::from(42));
        assert!(matches!(
            v2.execution_payload,
            ExecutionPayloadFieldV2::V1(_)
        ));
    }

    #[test]
    fn converts_v3_with_empty_blob_bundle() {
        let envelope = ArcEnvelopeV3::try_from(payload(None)).unwrap();

        assert_eq!(envelope.block_value, U256::from(42));
        assert!(!envelope.should_override_builder);
        assert_eq!(envelope.blobs_bundle, BlobsBundleV1::empty());
        assert!(matches!(envelope.execution_payload, ArcPayload::Legacy(_)));
    }

    #[test]
    fn converts_v4_with_execution_requests() {
        let requests = Requests::new(vec![Bytes::from_static(&[2, 3])]);
        let envelope = ArcEnvelopeV4::try_from(payload(Some(requests.clone()))).unwrap();

        assert_eq!(envelope.execution_requests, requests);
        assert_eq!(envelope.blobs_bundle, BlobsBundleV1::empty());
    }

    #[test]
    fn converts_v5_with_execution_requests_and_empty_blob_bundle() {
        let requests = Requests::new(vec![Bytes::from_static(&[3, 4])]);
        let envelope = ArcEnvelopeV5::try_from(payload(Some(requests.clone()))).unwrap();

        assert_eq!(envelope.execution_requests, requests);
        assert_eq!(envelope.blobs_bundle, BlobsBundleV2::empty());
    }

    #[test]
    fn a_v1_block_converts_to_a_v1_payload() {
        let block = ArcBlock {
            header: ArcHeader::v1(Header::default(), v1_fields()),
            body: BlockBody::default(),
        };
        let payload = ArcBuiltPayload::new(
            Arc::new(SealedBlock::seal_slow(block)),
            U256::ZERO,
            None,
            None,
        );
        let envelope = ArcEnvelopeV5::try_from(payload).unwrap();

        assert!(matches!(envelope.execution_payload, ArcPayload::V1(_)));
    }

    #[test]
    fn rejects_v6_without_block_access_list() {
        let result = ExecutionPayloadEnvelopeV6::try_from(payload(None));

        assert!(matches!(
            result,
            Err(ArcEnvelopeError::Conversion(
                BuiltPayloadConversionError::MissingBlockAccessList
            ))
        ));
    }

    #[test]
    fn converts_v6_with_block_access_list() {
        let block = SealedBlock::from(ArcBlock::default());
        let block_access_list = Bytes::from_static(&[0xc0]);
        let payload = ArcBuiltPayload::new(
            Arc::new(block),
            U256::from(42),
            None,
            Some(block_access_list.clone()),
        );

        let envelope = ExecutionPayloadEnvelopeV6::try_from(payload).unwrap();

        assert_eq!(
            envelope.execution_payload.block_access_list,
            block_access_list
        );
        assert_eq!(envelope.block_value, U256::from(42));
        assert!(!envelope.should_override_builder);
        assert_eq!(envelope.blobs_bundle, BlobsBundleV2::empty());
        assert!(envelope.execution_requests.is_empty());
    }

    /// The stock V1, V2 and V6 payloads have no Arc fields, so a V1 block is refused rather than
    /// served without them.
    #[test]
    fn rejects_stock_envelopes_for_a_v1_block() {
        let block = ArcBlock {
            header: ArcHeader::v1(Header::default(), v1_fields()),
            body: BlockBody::default(),
        };
        let payload = ArcBuiltPayload::new(
            Arc::new(SealedBlock::seal_slow(block)),
            U256::ZERO,
            None,
            Some(Bytes::from_static(&[0xc0])),
        );

        assert!(matches!(
            ExecutionPayloadV1::try_from(payload.clone()),
            Err(ArcEnvelopeError::ArcFieldsNotCarried)
        ));
        assert!(matches!(
            ExecutionPayloadEnvelopeV2::try_from(payload.clone()),
            Err(ArcEnvelopeError::ArcFieldsNotCarried)
        ));
        assert!(matches!(
            ExecutionPayloadEnvelopeV6::try_from(payload),
            Err(ArcEnvelopeError::ArcFieldsNotCarried)
        ));
    }

    /// A V1 block puts its Arc fields on the carrier, and the sealed block hash threads onto the
    /// stripped stock payload. The validator rebuilds the V1 header from those on ingest.
    #[test]
    fn block_to_payload_carries_the_v1_fields() {
        let hash = B256::repeat_byte(0x7c);
        let block = ArcBlock {
            header: ArcHeader::v1(Header::default(), v1_fields()),
            body: BlockBody::default(),
        };
        let data = ArcEngineTypes::block_to_payload(SealedBlock::new_unchecked(block, hash), None);

        assert_eq!(data.arc_fields(), Some(v1_fields()));
        assert_eq!(data.inner().payload.block_hash(), hash);
    }

    #[test]
    fn execution_data_carries_requests_in_prague_sidecar() {
        let requests = Requests::new(vec![Bytes::from_static(&[1, 2])]);
        let parent_beacon_block_root = alloy_primitives::B256::with_last_byte(1);
        let block = ArcBlock {
            header: ArcHeader::legacy(Header {
                parent_beacon_block_root: Some(parent_beacon_block_root),
                ..Default::default()
            }),
            body: BlockBody::default(),
        };
        let payload = ArcBuiltPayload::new(
            Arc::new(SealedBlock::seal_slow(block)),
            U256::ZERO,
            Some(requests.clone()),
            None,
        );

        let data = ArcExecutionData::from(payload);

        assert_eq!(
            data.inner().sidecar.parent_beacon_block_root(),
            Some(parent_beacon_block_root)
        );
        assert_eq!(data.inner().sidecar.requests(), Some(&requests));
    }

    #[test]
    fn execution_data_carries_block_access_list() {
        let block_access_list = Bytes::from_static(&[0xc0]);
        let block = ArcBlock {
            header: ArcHeader::legacy(Header {
                parent_beacon_block_root: Some(alloy_primitives::B256::ZERO),
                block_access_list_hash: Some(alloy_primitives::B256::ZERO),
                ..Default::default()
            }),
            body: BlockBody::default(),
        };
        let payload = ArcBuiltPayload::new(
            Arc::new(SealedBlock::seal_slow(block)),
            U256::ZERO,
            None,
            Some(block_access_list.clone()),
        );

        assert_eq!(
            BuiltPayload::block_access_list(&payload),
            Some(&block_access_list)
        );
        let data = ArcExecutionData::from(payload);

        assert_eq!(
            data.inner().payload.block_access_list(),
            Some(&block_access_list)
        );
    }

    #[test]
    fn engine_types_convert_block_to_execution_data() {
        fn assert_engine_types<T: EngineTypes>() {}
        assert_engine_types::<ArcEngineTypes>();

        let block = SealedBlock::from(ArcBlock::default());
        let data = ArcEngineTypes::block_to_payload(block, None);

        assert!(data.inner().payload.transactions().is_empty());
    }

    #[test]
    fn block_to_payload_from_a_legacy_block_has_no_fields() {
        let hash = B256::repeat_byte(0x1e);
        let block = ArcBlock {
            header: ArcHeader::legacy(Header::default()),
            body: BlockBody::default(),
        };
        let data = ArcEngineTypes::block_to_payload(SealedBlock::new_unchecked(block, hash), None);

        assert!(data.arc_fields().is_none());
        assert_eq!(data.inner().payload.block_hash(), hash);
    }

    #[test]
    fn engine_types_satisfy_reth_bounds() {
        fn assert_engine_types<T: EngineTypes>() {}
        assert_engine_types::<ArcEngineTypes>();
    }
}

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

//! Arc validator
//! fork from <https://github.com/paradigmxyz/reth/blob/main/crates/ethereum/node/src/engine.rs>
//! - customize validate_payload_attributes_against_header to relax the timestamp constraint.

use alloy_consensus::BlockHeader;
use alloy_primitives::B256;
pub use alloy_rpc_types_engine::{
    ExecutionPayloadEnvelopeV2, ExecutionPayloadEnvelopeV3, ExecutionPayloadEnvelopeV4,
    ExecutionPayloadV1,
};
use alloy_rpc_types_engine::{ExecutionPayloadSidecar, PayloadError};
use arc_consensus_types::header::ArcHeaderVersion;
use arc_consensus_types::payload::{
    arc_v4_parent_beacon_block_root, ArcExecutionData, ARC_V4_REQUESTS_HASH,
};
use arc_execution_config::chainspec::HeaderVersionProvider;
use arc_primitives::{ArcBlock, ArcTxEnvelope};
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use reth_engine_primitives::{EngineApiValidator, PayloadValidator};
use reth_node_api::PayloadTypes;
use reth_payload_primitives::InvalidPayloadAttributesError;
use reth_payload_primitives::PayloadAttributes;
use reth_payload_primitives::{
    validate_execution_requests, validate_version_specific_fields, EngineApiMessageVersion,
    EngineObjectValidationError, NewPayloadError, PayloadOrAttributes,
};
use reth_payload_validator::{cancun, prague, shanghai};
use reth_primitives_traits::Block as BlockTr;
use reth_primitives_traits::{RecoveredBlock, SealedBlock};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ArcEngineValidator<ChainSpec = reth_chainspec::ChainSpec> {
    chain_spec: Arc<ChainSpec>,
}

impl<ChainSpec> ArcEngineValidator<ChainSpec> {
    /// Instantiates a new validator.
    pub const fn new(chain_spec: Arc<ChainSpec>) -> Self {
        Self { chain_spec }
    }

    /// Returns the chain spec used by the validator.
    #[inline]
    fn chain_spec(&self) -> &ChainSpec {
        &self.chain_spec
    }

    /// Rebuilds a carrier into the [`ArcBlock`] it commits to, sealed under the hash the payload
    /// reports.
    ///
    /// The chain spec decides the header layout to accept. A payload in any other layout is
    /// rejected: the same execution payload seals as Legacy or as V1 under two different hashes, so
    /// reading the layout from the spec rather than an argument keeps the caller from choosing which
    /// of the two hashes the chain records.
    ///
    /// Like reth's `ensure_well_formed_payload`, the self-reported hash is checked before the
    /// field-level checks, so a bad hash reports as [`PayloadError::BlockHash`] rather than as
    /// whichever field check would also have failed. Arc reconstructs the block itself rather than
    /// calling that function, because it seals a stock header and so fails its hash check on every
    /// V1 block. The hash comes from sealing rather than from a second reconstruction, so the
    /// transactions root is computed once. Arc's own sidecar-convention check runs after the hash
    /// too.
    ///
    /// Every rejection here returns a [`NewPayloadError`], which the engine tree records as
    /// `PayloadStatusEnum::Invalid` rather than surfacing as an RPC error.
    fn seal_arc_payload(
        &self,
        payload: ArcExecutionData,
    ) -> Result<SealedBlock<ArcBlock>, NewPayloadError>
    where
        ChainSpec: EthereumHardforks + HeaderVersionProvider,
    {
        // The sidecar is read again after sealing (`ensure_well_formed_fork_fields`), so clone it
        // (small) before `into_arc_payload` consumes the carrier and moves the transaction list.
        let sidecar = payload.inner().sidecar.clone();
        let arc_payload = payload
            .into_arc_payload()
            .ok_or_else(|| NewPayloadError::other(NonV3Payload))?;

        let expected = self.chain_spec().expected_header_version();
        let carried = arc_payload.header_version();
        if carried != expected {
            return Err(NewPayloadError::other(HeaderLayoutMismatch {
                expected,
                carried,
            }));
        }

        let parent_hash = arc_payload.parent_hash();
        let self_reported = arc_payload.block_hash();
        let sealed = arc_payload
            .try_into_block::<ArcTxEnvelope>()
            .map_err(NewPayloadError::from)?
            .seal_slow();
        // `PayloadError::BlockHash`, not an opaque error: reth reads this variant to answer the
        // `latestValidHash` the Engine API requires to be null when the hash check fails.
        if sealed.hash() != self_reported {
            return Err(PayloadError::BlockHash {
                execution: sealed.hash(),
                consensus: self_reported,
            }
            .into());
        }

        ensure_sidecar_matches_arc_conventions(&sidecar, parent_hash)
            .map_err(NewPayloadError::other)?;
        self.ensure_well_formed_fork_fields(&sealed, &sidecar)?;
        Ok(sealed)
    }

    /// Applies reth's Shanghai, Cancun, and Prague field rules to a rebuilt block.
    ///
    /// Reth applies these inside `ensure_well_formed_payload`, which Arc does not call (see
    /// [`seal_arc_payload`][Self::seal_arc_payload]). It also exposes them on their own, so Arc runs
    /// them against the block it sealed.
    ///
    /// Cancun's rule is the one with teeth. It cross-checks the sidecar's `versioned_hashes` against
    /// the blob versioned hashes in the body, and is the only check that sees a blob transaction
    /// carried under an empty sidecar and a zero `blob_gas_used`.
    fn ensure_well_formed_fork_fields(
        &self,
        block: &SealedBlock<ArcBlock>,
        sidecar: &ExecutionPayloadSidecar,
    ) -> Result<(), NewPayloadError>
    where
        ChainSpec: EthereumHardforks,
    {
        let timestamp = block.timestamp();
        shanghai::ensure_well_formed_fields(
            block.body(),
            self.chain_spec().is_shanghai_active_at_timestamp(timestamp),
        )?;
        cancun::ensure_well_formed_fields(
            block,
            sidecar.cancun(),
            self.chain_spec().is_cancun_active_at_timestamp(timestamp),
        )?;
        prague::ensure_well_formed_fields(
            block.body(),
            sidecar.prague(),
            self.chain_spec().is_prague_active_at_timestamp(timestamp),
        )?;
        Ok(())
    }
}

/// The header layout a rejection message names. Legacy has no [`ArcHeaderVersion`] of its own, so
/// the `Option` needs a name for the `None` case.
const fn header_layout_name(version: &Option<ArcHeaderVersion>) -> &'static str {
    match version {
        None => "Legacy",
        Some(ArcHeaderVersion::V1) => "V1",
    }
}

/// A payload whose header layout is not the one this chain stamps.
#[derive(Debug, thiserror::Error)]
#[error(
    "expected a {} payload, got {}",
    header_layout_name(.expected),
    header_layout_name(.carried)
)]
struct HeaderLayoutMismatch {
    expected: Option<ArcHeaderVersion>,
    carried: Option<ArcHeaderVersion>,
}

/// A carrier whose inner payload is not the [`ExecutionPayload::V3`] shape Arc uses.
#[derive(Debug, thiserror::Error)]
#[error("expected an ExecutionPayloadV3-shaped payload")]
struct NonV3Payload;

/// Payload content Arc rejects at ingress before reconstruction.
#[derive(Debug, thiserror::Error)]
enum UnsupportedPayloadContent {
    #[error("Blob transactions are not supported")]
    Blobs,
    #[error("Withdrawals are not supported")]
    Withdrawals,
}

#[derive(Debug, thiserror::Error)]
enum ArcSidecarError {
    #[error("a payload needs a sidecar carrying Cancun fields, which declare the beacon root")]
    BeaconRootMissing,
    #[error("parent beacon block root {actual} must be the parent hash {parent_hash}")]
    BeaconRootMismatch { actual: B256, parent_hash: B256 },
    #[error(
        "a payload needs a sidecar carrying Prague fields, which declare the empty requests hash"
    )]
    RequestsMissing,
    #[error("execution requests must be empty, but the sidecar declares requests hash {0}")]
    RequestsHashNotEmpty(B256),
}

/// Rejects a payload whose v4 sidecar disagrees with Arc's header conventions: the beacon root is
/// the parent hash and the requests list is empty.
///
/// Arc's reconstruction writes both conventions in itself (`apply_arc_header_conventions` in
/// `arc-consensus-types`), for both layouts, so neither sidecar field reaches the header. Without
/// this check a caller could send any beacon root or requests list and have it silently replaced.
///
/// This is stricter than reth, which writes the sidecar into the header it seals and so rejects a
/// divergent value on the block-hash comparison instead. Arc's consensus layer sends the parent hash
/// and an empty requests list on every `newPayload` call, so nothing it sends is affected.
fn ensure_sidecar_matches_arc_conventions(
    sidecar: &ExecutionPayloadSidecar,
    parent_hash: B256,
) -> Result<(), ArcSidecarError> {
    match sidecar.parent_beacon_block_root() {
        None => return Err(ArcSidecarError::BeaconRootMissing),
        Some(actual) if actual != arc_v4_parent_beacon_block_root(parent_hash) => {
            return Err(ArcSidecarError::BeaconRootMismatch {
                actual,
                parent_hash,
            })
        }
        Some(_) => {}
    }

    match sidecar.requests_hash() {
        None => Err(ArcSidecarError::RequestsMissing),
        Some(actual) if actual != ARC_V4_REQUESTS_HASH => {
            Err(ArcSidecarError::RequestsHashNotEmpty(actual))
        }
        Some(_) => Ok(()),
    }
}

/// Type that validates an `ExecutionPayload`.
///
/// Two carriers reach this impl: Arc's engine types pass an [`ArcExecutionData`] through unchanged,
/// and the flashbots block-validation RPC passes a stock `ExecutionData`, which wraps as Legacy.
impl<ChainSpec, Types> PayloadValidator<Types> for ArcEngineValidator<ChainSpec>
where
    ChainSpec: EthChainSpec + EthereumHardforks + HeaderVersionProvider + 'static,
    Types: PayloadTypes,
    Types::ExecutionData: Into<ArcExecutionData>,
    Types::PayloadAttributes: PayloadAttributes,
{
    type Block = ArcBlock;

    fn convert_payload_to_block(
        &self,
        payload: Types::ExecutionData,
    ) -> Result<reth_primitives_traits::SealedBlock<Self::Block>, NewPayloadError> {
        let payload: ArcExecutionData = payload.into();
        let inner = payload.inner();
        if inner
            .sidecar
            .versioned_hashes()
            .is_some_and(|v| !v.is_empty())
            || inner.payload.blob_gas_used().is_some_and(|g| g > 0)
        {
            return Err(NewPayloadError::other(UnsupportedPayloadContent::Blobs));
        }

        if inner
            .payload
            .withdrawals()
            .is_some_and(|withdrawals| !withdrawals.is_empty())
        {
            return Err(NewPayloadError::other(
                UnsupportedPayloadContent::Withdrawals,
            ));
        }

        self.seal_arc_payload(payload)
    }

    fn ensure_well_formed_payload(
        &self,
        payload: Types::ExecutionData,
    ) -> Result<RecoveredBlock<Self::Block>, NewPayloadError> {
        let sealed_block =
            <Self as PayloadValidator<Types>>::convert_payload_to_block(self, payload)?;
        sealed_block
            .try_recover()
            .map_err(|e| NewPayloadError::Other(e.into()))
    }

    fn validate_payload_attributes_against_header(
        &self,
        attr: &Types::PayloadAttributes,
        header: &<Self::Block as BlockTr>::Header,
    ) -> Result<(), InvalidPayloadAttributesError> {
        // NOTE(romac): Here we relax the check to allow the payload attributes timestamp
        //              to be greater than or equal to the header's timestamp.
        if attr.timestamp() < header.timestamp() {
            return Err(InvalidPayloadAttributesError::InvalidTimestamp);
        }
        Ok(())
    }
}

/// Type that validates the payloads processed by the engine.
impl<ChainSpec, Types> EngineApiValidator<Types> for ArcEngineValidator<ChainSpec>
where
    ChainSpec: EthChainSpec + EthereumHardforks + 'static,
    Types: PayloadTypes<ExecutionData = ArcExecutionData>,
    Types::PayloadAttributes: PayloadAttributes,
{
    fn validate_version_specific_fields(
        &self,
        version: EngineApiMessageVersion,
        payload_or_attrs: PayloadOrAttributes<'_, Types::ExecutionData, Types::PayloadAttributes>,
    ) -> Result<(), EngineObjectValidationError> {
        // `execution_requests()` is an inherent method reth defines only on the stock
        // `ExecutionData` carrier, so read the requests off the Arc carrier's inner sidecar directly.
        if let PayloadOrAttributes::ExecutionPayload(payload) = &payload_or_attrs
            && let Some(requests) = payload.inner().sidecar.requests()
        {
            validate_execution_requests(requests)?;
        }

        validate_version_specific_fields(self.chain_spec(), version, payload_or_attrs)
    }

    fn ensure_well_formed_attributes(
        &self,
        version: EngineApiMessageVersion,
        attributes: &Types::PayloadAttributes,
    ) -> Result<(), EngineObjectValidationError> {
        validate_version_specific_fields(
            self.chain_spec(),
            version,
            PayloadOrAttributes::<Types::ExecutionData, Types::PayloadAttributes>::PayloadAttributes(
                attributes,
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxEip4844;
    use alloy_eips::eip2718::Encodable2718;
    use alloy_eips::eip7685::Requests;
    use alloy_primitives::{hex, Address, Bytes, Signature, B256, U256};
    use alloy_rlp::Encodable;
    use alloy_rpc_types_engine::{
        CancunPayloadFields, ExecutionData, ExecutionPayload, ExecutionPayloadSidecar,
        ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3, PayloadError,
        PraguePayloadFields,
    };
    use arc_consensus_types::header::{
        ArcHeader, ArcHeaderFieldsV1, ArcHeaderVersion, EncryptedApsStateRoot,
    };
    use arc_consensus_types::payload::{ArcPayload, ArcPayloadV1};
    use arc_consensus_types::payload_attributes::ArcPayloadAttributes;
    use arc_execution_config::chainspec::{set_forced_header_version, ArcChainSpec, LOCAL_DEV};
    use arc_execution_payload::ArcEngineTypes;
    use bytesize::ByteSize;
    use claims::{assert_err, assert_matches, assert_ok};
    use reth_chainspec::ChainSpecBuilder;
    use reth_consensus_common::validation::MAX_RLP_BLOCK_SIZE;
    use reth_ethereum::primitives::Header;
    use reth_ethereum_engine_primitives::{EthPayloadAttributes, EthPayloadTypes};
    use reth_ethereum_primitives::TransactionSigned;
    use revm_primitives::hex::FromHex;
    use rstest::rstest;
    use ssz::Encode;

    /// Wraps stock execution data as a V1 carrier with placeholder Arc fields. The ingress
    /// well-formedness checks run before the V1 hash check, so the placeholder is never verified.
    fn wrap_v1(inner: ExecutionData) -> ArcExecutionData {
        ArcExecutionData::v1(inner, arc_fields_for(0, 0))
    }

    /// Arc fields consistent with an execution header at `block_number` and `timestamp`. Every other
    /// field is a placeholder; nothing on the ingress path reads them.
    fn arc_fields_for(block_number: u64, timestamp: u64) -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: block_number,
            fork_id: 0,
            timestamp_nanos: timestamp.saturating_mul(1_000_000_000),
            proposer: Address::ZERO.into(),
            encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
            next_block_validator_set_hash: B256::ZERO,
        }
    }

    /// Mirrors `value_sync::MAX_RESPONSE_SIZE` in `crates/malachite-app/src/hardcoded_config.rs`.
    const VALUE_SYNC_MAX_RESPONSE_SIZE: ByteSize = ByteSize::mib(16);

    fn create_validator() -> ArcEngineValidator {
        let chain_spec = Arc::new(ChainSpecBuilder::mainnet().build());
        ArcEngineValidator::new(chain_spec)
    }

    fn create_test_payload_v3(blob_gas_used: u64) -> ExecutionPayloadV3 {
        ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    base_fee_per_gas:  U256::from(7u64),
                    block_number: 0xa946u64,
                    block_hash: hex!("a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b").into(),
                    logs_bloom: hex!("00200004000000000000000080000000000200000000000000000000000000000000200000000000000000000000000000000000800000000200000000000000000000000000000000000008000000200000000000000000000001000000000000000000000000000000800000000000000000000100000000000030000000000000000040000000000000000000000000000000000800080080404000000000000008000000000008200000000000200000000000000000000000000000000000000002000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000100000000000000000000").into(),
                    extra_data: hex!("d883010d03846765746888676f312e32312e31856c696e7578").into(),
                    gas_limit: 0x1c9c380,
                    gas_used: 0x1f4a9,
                    timestamp: 0x651f35b8,
                    fee_recipient: hex!("f97e180c050e5ab072211ad2c213eb5aee4df134").into(),
                    parent_hash: hex!("a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b").into(),
                    prev_randao: hex!("a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b").into(),
                    receipts_root: hex!("a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b").into(),
                    state_root: hex!("a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b").into(),
                    transactions: vec![Bytes::from_hex("0x1234").unwrap()],
                },
                withdrawals: vec![],
            },
            blob_gas_used,
            excess_blob_gas: 0x0,
        }
    }

    fn exec_data(payload: ExecutionPayloadV3, versioned_hashes: Vec<B256>) -> ExecutionData {
        ExecutionData {
            payload: ExecutionPayload::V3(payload),
            sidecar: ExecutionPayloadSidecar::v4(
                CancunPayloadFields::new(
                    hex!("a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b").into(),
                    versioned_hashes,
                ),
                PraguePayloadFields::default(),
            ),
        }
    }

    #[test]
    fn validate_payload_attributes_against_header_valid() {
        let validator = create_validator();

        let parent_header = ArcHeader::legacy(Header {
            timestamp: 1000,
            ..Default::default()
        });

        // Equal timestamp
        let attributes_eq = EthPayloadAttributes {
            timestamp: 1000,
            prev_randao: B256::ZERO,
            suggested_fee_recipient: Address::ZERO,
            withdrawals: None,
            parent_beacon_block_root: None,
            slot_number: None,
            target_gas_limit: None,
        };

        assert!(<ArcEngineValidator<_> as PayloadValidator<ArcEngineTypes>>::validate_payload_attributes_against_header(
            &validator,
            &ArcPayloadAttributes::with_placeholder_proposer(attributes_eq),
            &parent_header,
        ).is_ok());

        // Greater timestamp
        let attributes_gt = EthPayloadAttributes {
            timestamp: 1001,
            prev_randao: B256::ZERO,
            suggested_fee_recipient: Address::ZERO,
            withdrawals: None,
            parent_beacon_block_root: None,
            slot_number: None,
            target_gas_limit: None,
        };

        assert!(<ArcEngineValidator<_> as PayloadValidator<ArcEngineTypes>>::validate_payload_attributes_against_header(
            &validator,
            &ArcPayloadAttributes::with_placeholder_proposer(attributes_gt),
            &parent_header,
        ).is_ok());
    }

    #[test]
    fn validate_payload_attributes_against_header_invalid() {
        let validator = create_validator();

        let parent_header = ArcHeader::legacy(Header {
            timestamp: 1000,
            ..Default::default()
        });

        let attributes = EthPayloadAttributes {
            timestamp: 999,
            prev_randao: B256::ZERO,
            suggested_fee_recipient: Address::ZERO,
            withdrawals: None,
            parent_beacon_block_root: None,
            slot_number: None,
            target_gas_limit: None,
        };

        assert!(matches!(<ArcEngineValidator<_> as PayloadValidator<ArcEngineTypes>>::validate_payload_attributes_against_header(
            &validator,
            &ArcPayloadAttributes::with_placeholder_proposer(attributes),
            &parent_header,
        ), Err(InvalidPayloadAttributesError::InvalidTimestamp)));
    }

    // The blob and withdrawal rejections run before the Legacy/V1 branch in
    // `convert_payload_to_block`, so both carriers must reject identically.
    #[rstest]
    #[case::v1(wrap_v1)]
    #[case::legacy(ArcExecutionData::legacy)]
    fn ensure_well_formed_payload_rejects_blob_versioned_hashes(
        #[case] wrap: fn(ExecutionData) -> ArcExecutionData,
    ) {
        let validator = create_validator();
        let new_payload = create_test_payload_v3(0);
        let versioned_hashes = vec![B256::from(hex!(
            "a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b"
        ))];

        let result =
            <ArcEngineValidator as PayloadValidator<ArcEngineTypes>>::ensure_well_formed_payload(
                &validator,
                wrap(exec_data(new_payload, versioned_hashes)),
            );

        assert_matches!(
            typed_error::<UnsupportedPayloadContent>(&assert_err!(result)),
            UnsupportedPayloadContent::Blobs
        );
    }

    #[rstest]
    #[case::v1(wrap_v1)]
    #[case::legacy(ArcExecutionData::legacy)]
    fn ensure_well_formed_payload_rejects_blob_gas_used(
        #[case] wrap: fn(ExecutionData) -> ArcExecutionData,
    ) {
        let validator = create_validator();
        let new_payload = create_test_payload_v3(10);

        let result =
            <ArcEngineValidator as PayloadValidator<ArcEngineTypes>>::ensure_well_formed_payload(
                &validator,
                wrap(exec_data(new_payload, vec![])),
            );

        assert_matches!(
            typed_error::<UnsupportedPayloadContent>(&assert_err!(result)),
            UnsupportedPayloadContent::Blobs
        );
    }

    #[rstest]
    #[case::v1(wrap_v1)]
    #[case::legacy(ArcExecutionData::legacy)]
    fn ensure_well_formed_payload_rejects_non_empty_withdrawals(
        #[case] wrap: fn(ExecutionData) -> ArcExecutionData,
    ) {
        let validator = create_validator();
        let mut new_payload = create_test_payload_v3(0);
        new_payload.payload_inner.withdrawals = vec![Default::default()];

        let result =
            <ArcEngineValidator as PayloadValidator<ArcEngineTypes>>::ensure_well_formed_payload(
                &validator,
                wrap(exec_data(new_payload, vec![])),
            );

        assert_matches!(
            typed_error::<UnsupportedPayloadContent>(&assert_err!(result)),
            UnsupportedPayloadContent::Withdrawals
        );
    }

    #[rstest]
    #[case::v1(wrap_v1)]
    #[case::legacy(ArcExecutionData::legacy)]
    fn ensure_well_formed_payload_rejects_withdrawals_payload_over_value_sync_limit(
        #[case] wrap: fn(ExecutionData) -> ArcExecutionData,
    ) {
        const TRANSACTIONS_COUNT: usize = 920_000;
        const WITHDRAWALS_COUNT: usize = 298_000;

        let validator = create_validator();
        let mut new_payload = create_test_payload_v3(0);
        // Empty transactions add SSZ offsets but consume only one encoded RLP byte each,
        // allowing both size-boundary assertions to hold.
        new_payload.payload_inner.payload_inner.transactions =
            vec![Bytes::new(); TRANSACTIONS_COUNT];
        new_payload.payload_inner.withdrawals = vec![Default::default(); WITHDRAWALS_COUNT];

        // The transaction root has a fixed RLP length, so avoid hashing the large synthetic list.
        let rlp_len = new_payload
            .clone()
            .into_block_raw_with_transactions_root(B256::ZERO)
            .unwrap()
            .length();
        let ssz_len = new_payload.ssz_bytes_len();

        assert!(rlp_len <= MAX_RLP_BLOCK_SIZE);
        assert!(ByteSize::b(ssz_len as u64) > VALUE_SYNC_MAX_RESPONSE_SIZE);

        let result =
            <ArcEngineValidator as PayloadValidator<ArcEngineTypes>>::ensure_well_formed_payload(
                &validator,
                wrap(exec_data(new_payload, vec![])),
            );

        assert_matches!(
            typed_error::<UnsupportedPayloadContent>(&assert_err!(result)),
            UnsupportedPayloadContent::Withdrawals
        );
    }

    /// The parametrized tests above cover only `ArcEngineTypes`. This is the sole guard on the stock
    /// `ExecutionData` path: the flashbots `ValidationApi` (`EthPayloadTypes`), which wraps to Legacy
    /// through `From<ExecutionData> for ArcExecutionData`.
    #[test]
    fn ensure_well_formed_payload_rejects_blobs_over_stock_execution_data() {
        let validator = create_validator();
        let versioned_hashes = vec![B256::from(hex!(
            "a5ddd3f286f429458a39cafc13ffe89295a7efa8eb363cf89a1a4887dbcf272b"
        ))];

        let result =
            <ArcEngineValidator as PayloadValidator<EthPayloadTypes>>::ensure_well_formed_payload(
                &validator,
                exec_data(create_test_payload_v3(0), versioned_hashes),
            );

        assert_matches!(
            typed_error::<UnsupportedPayloadContent>(&assert_err!(result)),
            UnsupportedPayloadContent::Blobs
        );
    }

    // --- Ingress: the rules reth applies inside `ensure_well_formed_payload` ---
    //
    // Arc reconstructs the block itself instead of calling that function, so it runs reth's field
    // rules on the block it sealed. Both layouts take the same path, so each case below runs for
    // both unless the rule it covers is V1-only.

    /// The self-reported hash rewritten to `hash`, whatever the variant.
    fn with_block_hash(mut payload: ArcPayload, hash: B256) -> ArcPayload {
        match &mut payload {
            ArcPayload::Legacy(p) => p.payload_inner.payload_inner.block_hash = hash,
            ArcPayload::V1(v) => v.inner.payload_inner.payload_inner.block_hash = hash,
        }
        payload
    }

    /// The self-reported hash rewritten to whatever this payload's own variant commits to, so a test
    /// payload reaches the rule under test instead of stopping at the hash check.
    fn with_canonical_hash(payload: ArcPayload) -> ArcPayload {
        let canonical = assert_ok!(payload.canonical_block_hash());
        with_block_hash(payload, canonical)
    }

    /// Re-splits an [`ArcPayload`] into the carrier the engine RPC server assembles for it, pairing
    /// it with `sidecar`. The inverse of `ArcExecutionData::into_arc_payload`.
    fn carrier_for(payload: ArcPayload, sidecar: ExecutionPayloadSidecar) -> ArcExecutionData {
        let arc_fields = payload.fields();
        let inner = ExecutionData {
            payload: ExecutionPayload::V3(payload.payload_inner().clone()),
            sidecar,
        };
        ArcExecutionData::new(inner, arc_fields)
    }

    /// The v4 sidecar a consensus layer sends for `payload`: no blobs, the beacon root set to the
    /// parent hash, and no execution requests.
    fn arc_sidecar(payload: &ArcPayload) -> ExecutionPayloadSidecar {
        ExecutionPayloadSidecar::v4(
            CancunPayloadFields::new(payload.parent_hash(), vec![]),
            PraguePayloadFields::default(),
        )
    }

    /// A `create_test_payload_v3` payload in `variant`'s layout, carrying `transactions` and the
    /// canonical hash for that layout.
    fn ingress_payload(variant: Option<ArcHeaderVersion>, transactions: Vec<Bytes>) -> ArcPayload {
        let mut inner = create_test_payload_v3(0);
        inner.payload_inner.payload_inner.transactions = transactions;
        let execution = &inner.payload_inner.payload_inner;
        let fields = arc_fields_for(execution.block_number, execution.timestamp);
        with_canonical_hash(match variant {
            None => ArcPayload::Legacy(inner),
            Some(ArcHeaderVersion::V1) => ArcPayload::V1(ArcPayloadV1::new(inner, fields)),
        })
    }

    /// Converts through a validator whose chain stamps `variant`, so a payload in that layout
    /// reaches the rule under test instead of stopping at the layout check.
    ///
    /// Built on `LOCAL_DEV`, where every fork is active at genesis. The stock mainnet spec
    /// `create_validator` uses is pre-Cancun at the fixture timestamp, which stops these payloads
    /// earlier still.
    fn convert(
        variant: Option<ArcHeaderVersion>,
        data: ArcExecutionData,
    ) -> Result<SealedBlock<ArcBlock>, NewPayloadError> {
        <ArcEngineValidator<ArcChainSpec> as PayloadValidator<ArcEngineTypes>>::convert_payload_to_block(
            &ArcEngineValidator::new(set_forced_header_version(&LOCAL_DEV, variant)),
            data,
        )
    }

    /// A blob transaction in consensus form (no sidecar), carrying one versioned hash.
    fn blob_tx_bytes() -> Bytes {
        let tx = TxEip4844 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 100_000,
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 1,
            to: Address::ZERO,
            value: U256::ZERO,
            access_list: Default::default(),
            blob_versioned_hashes: vec![B256::repeat_byte(0xab)],
            max_fee_per_blob_gas: 1,
            input: Bytes::new(),
        };
        let signed = TransactionSigned::new_unhashed(tx.into(), Signature::test_signature());
        signed.encoded_2718().into()
    }

    /// The gap reth's Cancun rules close: a blob transaction in the body while the header reports no
    /// blob gas and the sidecar no versioned hashes. Arc's own blob rejection reads only those two,
    /// and the transactions root commits to the transaction either way.
    #[rstest]
    #[case::v1(Some(ArcHeaderVersion::V1))]
    #[case::legacy(None)]
    fn both_ingress_paths_reject_a_blob_tx_the_sidecar_hides(
        #[case] variant: Option<ArcHeaderVersion>,
    ) {
        let payload = ingress_payload(variant, vec![blob_tx_bytes()]);
        let sidecar = arc_sidecar(&payload);

        let err = assert_err!(convert(variant, carrier_for(payload, sidecar)));
        assert!(
            matches!(
                err,
                NewPayloadError::Eth(PayloadError::InvalidVersionedHashes)
            ),
            "a blob transaction the sidecar does not declare must fail the Cancun versioned-hash \
             cross-check, got {err:?}"
        );
    }

    /// Without this the checks above could pass by rejecting every payload.
    #[rstest]
    #[case::v1(Some(ArcHeaderVersion::V1))]
    #[case::legacy(None)]
    fn a_payload_with_the_conventional_sidecar_is_accepted(
        #[case] variant: Option<ArcHeaderVersion>,
    ) {
        let payload = ingress_payload(variant, vec![]);
        let expected_hash = payload.block_hash();
        let sidecar = arc_sidecar(&payload);

        let sealed = assert_ok!(convert(variant, carrier_for(payload, sidecar)));
        assert_eq!(sealed.hash(), expected_hash);
        assert_eq!(sealed.header().version(), variant);
    }

    /// Pins the variant, not just the rejection: reth reads `PayloadError::BlockHash` to answer
    /// `latestValidHash` with null.
    #[rstest]
    #[case::v1(Some(ArcHeaderVersion::V1))]
    #[case::legacy(None)]
    fn a_payload_whose_self_reported_hash_is_not_canonical_is_rejected(
        #[case] variant: Option<ArcHeaderVersion>,
    ) {
        let payload = ingress_payload(variant, vec![]);
        let canonical = payload.block_hash();
        let sidecar = arc_sidecar(&payload);
        let bad_hash = with_block_hash(payload, B256::repeat_byte(0xAB));

        let err = assert_err!(convert(variant, carrier_for(bad_hash, sidecar)));
        assert_matches!(
            err,
            NewPayloadError::Eth(PayloadError::BlockHash { execution, consensus })
                if execution == canonical && consensus == B256::repeat_byte(0xAB)
        );
    }

    /// A payload that fails both the hash check and a sidecar convention is rejected on the hash, so
    /// `is_block_hash_mismatch()` stays true and the engine tree answers `latestValidHash` with null.
    /// A sidecar rejection here would return `Other` and answer the parent instead.
    #[rstest]
    #[case::v1(Some(ArcHeaderVersion::V1))]
    #[case::legacy(None)]
    fn a_bad_hash_is_reported_before_a_bad_sidecar(#[case] variant: Option<ArcHeaderVersion>) {
        let payload = ingress_payload(variant, vec![]);
        let canonical = payload.block_hash();
        // Beacon root is not the parent hash: an `ArcSidecarError` on its own.
        let sidecar = ExecutionPayloadSidecar::v4(
            CancunPayloadFields::new(B256::repeat_byte(0x11), vec![]),
            PraguePayloadFields::default(),
        );
        let bad_hash = with_block_hash(payload, B256::repeat_byte(0xAB));

        let err = assert_err!(convert(variant, carrier_for(bad_hash, sidecar)));
        assert_matches!(
            err,
            NewPayloadError::Eth(PayloadError::BlockHash { execution, consensus })
                if execution == canonical && consensus == B256::repeat_byte(0xAB)
        );
    }

    // --- The header layout is the chain's to decide ---
    //
    // The same execution payload seals as Legacy or as V1 under two different hashes. Without these
    // the caller picks the layout, and so picks which hash the chain records.

    #[test]
    fn a_legacy_payload_is_rejected_on_a_chain_that_stamps_v1() {
        let payload = ingress_payload(None, vec![]);
        let sidecar = arc_sidecar(&payload);

        let err = assert_err!(convert(
            Some(ArcHeaderVersion::V1),
            carrier_for(payload, sidecar)
        ));
        assert_matches!(
            typed_error::<HeaderLayoutMismatch>(&err),
            HeaderLayoutMismatch {
                expected: Some(ArcHeaderVersion::V1),
                carried: None
            }
        );
    }

    #[test]
    fn a_v1_payload_is_rejected_on_a_chain_that_stamps_legacy() {
        let payload = ingress_payload(Some(ArcHeaderVersion::V1), vec![]);
        let sidecar = arc_sidecar(&payload);

        let err = assert_err!(convert(None, carrier_for(payload, sidecar)));
        assert_matches!(
            typed_error::<HeaderLayoutMismatch>(&err),
            HeaderLayoutMismatch {
                expected: None,
                carried: Some(ArcHeaderVersion::V1)
            }
        );
    }

    /// Arc's reconstruction sets the beacon root to the parent hash for both layouts, so any other
    /// root the caller sends is silently discarded unless this rejects it.
    #[rstest]
    #[case::v1(Some(ArcHeaderVersion::V1))]
    #[case::legacy(None)]
    fn a_sidecar_beacon_root_other_than_the_parent_hash_is_rejected(
        #[case] variant: Option<ArcHeaderVersion>,
    ) {
        let payload = ingress_payload(variant, vec![]);
        let sidecar = ExecutionPayloadSidecar::v4(
            CancunPayloadFields::new(B256::repeat_byte(0x11), vec![]),
            PraguePayloadFields::default(),
        );

        let err = assert_err!(convert(variant, carrier_for(payload, sidecar)));
        assert_matches!(
            typed_error::<ArcSidecarError>(&err),
            ArcSidecarError::BeaconRootMismatch { actual, .. } if *actual == B256::repeat_byte(0x11)
        );
    }

    /// The requests half of the same convention. An Arc header always carries the empty requests
    /// hash, so a non-empty list must be rejected rather than dropped.
    #[rstest]
    #[case::v1(Some(ArcHeaderVersion::V1))]
    #[case::legacy(None)]
    fn execution_requests_that_are_not_empty_are_rejected(
        #[case] variant: Option<ArcHeaderVersion>,
    ) {
        let payload = ingress_payload(variant, vec![]);
        let sidecar = ExecutionPayloadSidecar::v4(
            CancunPayloadFields::new(payload.parent_hash(), vec![]),
            PraguePayloadFields::new(Requests::new(vec![Bytes::from_static(&[0x01, 0x02])])),
        );

        let err = assert_err!(convert(variant, carrier_for(payload, sidecar)));
        assert_matches!(
            typed_error::<ArcSidecarError>(&err),
            ArcSidecarError::RequestsHashNotEmpty(_)
        );
    }

    #[rstest]
    #[case::v1(Some(ArcHeaderVersion::V1))]
    #[case::legacy(None)]
    fn a_sidecar_below_v4_is_rejected_for_the_fields_it_lacks(
        #[case] variant: Option<ArcHeaderVersion>,
    ) {
        let payload = ingress_payload(variant, vec![]);
        let parent_hash = payload.parent_hash();

        let no_fields = assert_err!(convert(
            variant,
            carrier_for(payload.clone(), ExecutionPayloadSidecar::none())
        ));
        assert_matches!(
            typed_error::<ArcSidecarError>(&no_fields),
            ArcSidecarError::BeaconRootMissing
        );

        let cancun_only = assert_err!(convert(
            variant,
            carrier_for(
                payload,
                ExecutionPayloadSidecar::v3(CancunPayloadFields::new(parent_hash, vec![]))
            )
        ));
        assert_matches!(
            typed_error::<ArcSidecarError>(&cancun_only),
            ArcSidecarError::RequestsMissing
        );
    }

    /// A carrier whose inner payload is not `ExecutionPayloadV3` has no `ArcPayload` to rebuild. It
    /// is rejected as `Invalid` (a `NewPayloadError`) before the layout and hash checks, not as an
    /// RPC error.
    #[test]
    fn a_carrier_with_a_non_v3_inner_is_rejected() {
        let non_v3 = ExecutionData {
            payload: ExecutionPayload::V2(create_test_payload_v3(0).payload_inner),
            sidecar: ExecutionPayloadSidecar::none(),
        };

        let err = assert_err!(convert(
            Some(ArcHeaderVersion::V1),
            ArcExecutionData::v1(non_v3, arc_fields_for(0, 0))
        ));
        assert_matches!(typed_error::<NonV3Payload>(&err), NonV3Payload);
    }

    /// The typed error behind a [`NewPayloadError::Other`].
    fn typed_error<E: std::error::Error + 'static>(err: &NewPayloadError) -> &E {
        let NewPayloadError::Other(source) = err else {
            panic!("expected NewPayloadError::Other, got {err:?}");
        };
        source
            .downcast_ref::<E>()
            .unwrap_or_else(|| panic!("expected a {}, got {source:?}", std::any::type_name::<E>()))
    }
}

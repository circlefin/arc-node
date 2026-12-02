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

use alloy_primitives::{Bloom, B256};
use reth_chainspec::{EthChainSpec, EthereumHardforks, Hardforks};
use reth_consensus::{Consensus, ConsensusError, FullConsensus, HeaderValidator};
use reth_consensus_common::validation::{
    validate_against_parent_4844, validate_against_parent_hash_number,
    validate_block_pre_execution, validate_body_against_header, validate_header_base_fee,
    validate_header_gas,
};
use reth_ethereum::primitives::{NodePrimitives, RecoveredBlock, SealedHeader};
use reth_ethereum::provider::BlockExecutionResult;
use reth_primitives_traits::{Block, BlockHeader, GotExpected, SealedBlock};
use std::sync::Arc;

use arc_consensus_types::header::ArcHeaderFieldsView;
use arc_execution_config::chainspec::{BaseFeeConfigProvider, BlockGasLimitProvider};
use arc_execution_config::gas_fee::decode_base_fee_from_bytes;
use arc_primitives::{ArcBlock, ArcPrimitives};

/// Arc Network custom consensus implementation
#[derive(Debug, Clone)]
pub struct ArcConsensus<ChainSpec> {
    chain_spec: Arc<ChainSpec>,
}

impl<ChainSpec> ArcConsensus<ChainSpec> {
    pub const fn new(chain_spec: Arc<ChainSpec>) -> Self {
        Self { chain_spec }
    }
}

// Implement HeaderValidator trait
impl<ChainSpec, H> HeaderValidator<H> for ArcConsensus<ChainSpec>
where
    ChainSpec: EthChainSpec
        + EthereumHardforks
        + Hardforks
        + BlockGasLimitProvider
        + BaseFeeConfigProvider,
    H: BlockHeader + ArcHeaderFieldsView,
{
    fn validate_header(&self, header: &SealedHeader<H>) -> Result<(), ConsensusError> {
        // Perform standard header validation (gas limits, etc.)
        validate_header_gas(header.header())?;

        // NOTE(arc): The proposer clock-skew ("timestamp too far in the future")
        // check is intentionally NOT run here. It reads the local wall clock, so it
        // is non-deterministic; a hard Invalid at EL admission poisons reth's
        // invalid-headers cache and is persisted, permanently stalling a
        // clock-skewed node. The guard now runs at consensus vote time instead
        // (arc-node-consensus `received_proposal_part` and `started_round` paths),
        // where it downgrades only the prevote, never the persisted (execution-only)
        // validity — so a certificate-backed block is still adopted via sync.
        // Parent-relative timestamp monotonicity is still enforced in
        // `validate_header_against_parent`.

        // ADR-0003: Validate gas limit is within chainspec bounds.
        arc_validate_gas_limit_bounds(header.header(), &self.chain_spec)?;

        // ADR-0004: extra_data must be exactly 8 bytes.
        arc_validate_extra_data_format(header.header())?;

        // ADR-0004: base_fee_per_gas must be present (EIP-1559) and within absolute bounds.
        arc_validate_header_base_fee(header.header(), &self.chain_spec)?;

        // Reject blocks with a zero beneficiary.
        arc_validate_beneficiary_nonzero(header.header())?;

        // A V1 header's Arc fields must agree with the execution fields beside them.
        arc_validate_v1_fields(header.header())?;

        Ok(())
    }

    // Perform all standard validations
    // reference implementation: https://github.com/paradigmxyz/reth/blob/v1.9.1/crates/ethereum/consensus/src/lib.rs#L170
    fn validate_header_against_parent(
        &self,
        header: &SealedHeader<H>,
        parent: &SealedHeader<H>,
    ) -> Result<(), ConsensusError> {
        // 1. Validate hash and number consistency
        validate_against_parent_hash_number(header.header(), parent)?;

        // 2. Validate timestamp progression
        arc_validate_against_parent_timestamp(header.header(), parent.header())?;

        // 3. Validate base fee using Arc's algorithm
        arc_validate_against_parent_base_fee(header.header(), parent.header())?;

        // 4. Validate blob gas fields if applicable (EIP-4844)
        if let Some(blob_params) = self.chain_spec.blob_params_at_timestamp(header.timestamp()) {
            validate_against_parent_4844(header.header(), parent.header(), blob_params)?;
        }

        Ok(())
    }
}

/// Validates the timestamp against the parent.
///
/// NOTE(arc): Because Arc is expected to produce blocks at subsecond interval,
/// and because the resolution of the timestamp is in seconds, we must allow
/// the header's timestamp to be equal to its parent's timestamp.
#[inline]
pub fn arc_validate_against_parent_timestamp<H: BlockHeader>(
    header: &H,
    parent: &H,
) -> Result<(), ConsensusError> {
    if header.timestamp() < parent.timestamp() {
        return Err(ConsensusError::TimestampIsInPast {
            parent_timestamp: parent.timestamp(),
            timestamp: header.timestamp(),
        });
    }

    Ok(())
}

/// Validates the base fee against the parent using Arc's custom EMA calculation.
///
/// Decodes `nextBaseFee` from the parent's `extra_data` (written by the executor) and
/// requires the child's `base_fee_per_gas` to match exactly. If `extra_data` is not
/// exactly 8 bytes, the block is malformed.
///
/// Validation is always skipped when the parent is genesis (block 0).
#[inline]
pub fn arc_validate_against_parent_base_fee<H>(header: &H, parent: &H) -> Result<(), ConsensusError>
where
    H: BlockHeader,
{
    // Skip validation if parent is genesis block
    if parent.number() == 0 {
        return Ok(());
    }

    // Decode the expected base fee from parent's extra_data
    let Some(expected_base_fee) = decode_base_fee_from_bytes(parent.extra_data()) else {
        return Err(ConsensusError::msg(format!(
            "invalid parent extra_data length {}: must be 8 bytes",
            parent.extra_data().len()
        )));
    };

    // Get the actual base fee from the current header
    let actual_base_fee = header
        .base_fee_per_gas()
        .ok_or(ConsensusError::BaseFeeMissing)?;

    // Verify they match
    if expected_base_fee != actual_base_fee {
        return Err(ConsensusError::BaseFeeDiff(GotExpected {
            got: actual_base_fee,
            expected: expected_base_fee,
        }));
    }

    Ok(())
}

/// Validates that the header's `extra_data` is exactly 8 bytes
///
/// The executor always writes `nextBaseFee` as an 8-byte big-endian u64.
/// Any other length is malformed and should be rejected.
#[inline]
fn arc_validate_extra_data_format<H: BlockHeader>(header: &H) -> Result<(), ConsensusError> {
    let len = header.extra_data().len();
    if len != 8 {
        return Err(ConsensusError::msg(format!(
            "invalid extra_data length {len}: must be 8 bytes"
        )));
    }

    Ok(())
}

/// Validates the header's `base_fee_per_gas`.
///
/// Performs the standard EIP-1559 presence check (via Reth's `validate_header_base_fee`) and
/// enforces that the value lies within the chainspec's absolute bounds
/// `[absolute_min_base_fee, absolute_max_base_fee]`.
#[inline]
fn arc_validate_header_base_fee<
    H: BlockHeader,
    CS: EthChainSpec + EthereumHardforks + Hardforks + BaseFeeConfigProvider,
>(
    header: &H,
    chain_spec: &CS,
) -> Result<(), ConsensusError> {
    // Standard EIP-1559 base_fee_per_gas presence check.
    validate_header_base_fee(header, chain_spec)?;

    let base_fee = match header.base_fee_per_gas() {
        Some(fee) => fee,
        None => return Ok(()), // already caught by validate_header_base_fee above
    };

    let config = chain_spec.base_fee_config(header.number());
    let clamped = base_fee.clamp(config.absolute_min_base_fee, config.absolute_max_base_fee);
    if base_fee != clamped {
        return Err(ConsensusError::BaseFeeDiff(GotExpected {
            got: base_fee,
            expected: clamped,
        }));
    }

    Ok(())
}

/// Validates that the header's gas limit is within the chainspec bounds.
///
/// Arc validates this both statelessly here and statefully in the executor.
#[inline]
fn arc_validate_gas_limit_bounds<H: BlockHeader, CS: Hardforks + BlockGasLimitProvider>(
    header: &H,
    chain_spec: &CS,
) -> Result<(), ConsensusError> {
    let gas_limit = header.gas_limit();
    let config = chain_spec.block_gas_limit_config(header.number());

    if gas_limit < config.min() || gas_limit > config.max() {
        return Err(ConsensusError::msg(format!(
            "block gas limit {gas_limit} outside allowed bounds [{}, {}]",
            config.min(),
            config.max()
        )));
    }

    Ok(())
}

/// Rejects blocks whose beneficiary (coinbase) is the zero address.
///
/// Every block must have an explicit non-zero fee recipient set by the CL
/// via `--suggested-fee-recipient`. A zero beneficiary would burn all transaction fees
/// irrecoverably.
#[inline]
fn arc_validate_beneficiary_nonzero<H: BlockHeader>(header: &H) -> Result<(), ConsensusError> {
    if header.beneficiary().is_zero() {
        return Err(ConsensusError::msg(
            "block beneficiary must not be the zero address",
        ));
    }

    Ok(())
}

/// Applies the V1 rules from
/// [`ArcHeaderFieldsV1::validate`][arc_consensus_types::header::ArcHeaderFieldsV1::validate]:
/// the consensus height is the execution block number, the execution timestamp is the
/// whole-second floor of `timestamp_nanos`, and `fork_id` and `encrypted_aps_state_root` are
/// zero.
///
/// Here rather than only at `engine_newPayload` because header validation is the one gate every
/// ingress path shares. Pipeline sync and backfill insert downloaded blocks without ever building an
/// `ExecutionPayload`, so a peer serving a header that breaks these rules would otherwise be
/// accepted. Such a header hashes consistently, so no hash check catches it.
///
/// A no-op for Legacy headers, which carry no Arc fields.
#[inline]
fn arc_validate_v1_fields<H: BlockHeader + ArcHeaderFieldsView>(
    header: &H,
) -> Result<(), ConsensusError> {
    let Some(fields) = header.arc_fields() else {
        return Ok(());
    };

    fields
        .validate(header.number(), header.timestamp())
        .map_err(ConsensusError::other)
}

// Implement Consensus trait
impl<ChainSpec> Consensus<ArcBlock> for ArcConsensus<ChainSpec>
where
    ChainSpec: EthChainSpec
        + EthereumHardforks
        + Hardforks
        + BlockGasLimitProvider
        + BaseFeeConfigProvider,
{
    fn validate_body_against_header(
        &self,
        body: &<ArcBlock as Block>::Body,
        header: &SealedHeader<<ArcBlock as Block>::Header>,
    ) -> Result<(), ConsensusError> {
        // Perform standard body validation (transaction root, etc.)
        validate_body_against_header(body, header.header())
    }

    fn validate_block_pre_execution(
        &self,
        block: &SealedBlock<ArcBlock>,
    ) -> Result<(), ConsensusError> {
        // Use the standard pre-execution validation from reth
        validate_block_pre_execution(block, self.chain_spec.as_ref())
    }
}

impl<ChainSpec> FullConsensus<ArcPrimitives> for ArcConsensus<ChainSpec>
where
    ChainSpec: EthChainSpec
        + EthereumHardforks
        + Hardforks
        + BlockGasLimitProvider
        + BaseFeeConfigProvider,
{
    fn validate_block_post_execution(
        &self,
        block: &RecoveredBlock<<ArcPrimitives as NodePrimitives>::Block>,
        receipts: &BlockExecutionResult<<ArcPrimitives as NodePrimitives>::Receipt>,
        receipt_root_bloom: Option<(B256, Bloom)>,
        block_access_list_hash: Option<B256>,
    ) -> Result<(), ConsensusError> {
        reth_ethereum::consensus::validate_block_post_execution(
            block,
            self.chain_spec.as_ref(),
            receipts,
            receipt_root_bloom,
            block_access_list_hash,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip7685::Requests;
    use alloy_primitives::{address, Bloom, B256};
    use arc_consensus_types::header::{
        ArcHeader, ArcHeaderFieldsError, ArcHeaderFieldsV1, ArcHeaderV1, EncryptedApsStateRoot,
    };
    use arc_execution_config::chainspec::{ArcChainSpec, BlockGasLimitProvider, LOCAL_DEV};
    use arc_execution_config::gas_fee::encode_base_fee_to_bytes;
    use arc_execution_config::hardforks::ArcHardfork;
    use arc_primitives::{ArcBlock, ArcPrimitives, ArcReceipt, ArcTxEnvelope, ArcTxType};
    use reth_chainspec::{ChainSpecBuilder, ForkCondition};
    use reth_ethereum::primitives::Header;

    #[test]
    fn test_circle_consensus_creation() {
        let chain_spec = Arc::new(ArcChainSpec::new(ChainSpecBuilder::mainnet().build()));
        let _consensus = ArcConsensus::new(chain_spec);
    }

    #[test]
    fn test_consensus_validates_base_fee_with_ema() {
        let chain_spec = LOCAL_DEV.clone();
        let consensus = ArcConsensus::new(chain_spec);

        let expected_base_fee = 160_000_000_000u64;
        let parent_header = reth_ethereum::primitives::Header {
            number: 10, // Use a non-genesis block number where Zero4 is active
            timestamp: 1000,
            base_fee_per_gas: Some(150_000_000_000),
            extra_data: encode_base_fee_to_bytes(expected_base_fee),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            ..Default::default()
        };

        let sealed_parent = SealedHeader::new(parent_header.clone(), parent_header.hash_slow());

        let child_header = reth_ethereum::primitives::Header {
            number: 11,
            timestamp: 1001,
            parent_hash: sealed_parent.hash(),
            base_fee_per_gas: Some(expected_base_fee),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            ..Default::default()
        };

        let sealed_child = SealedHeader::new(child_header.clone(), child_header.hash_slow());

        let result = consensus.validate_header_against_parent(&sealed_child, &sealed_parent);

        assert!(
            result.is_ok(),
            "Should validate base fee using EMA from parent extra_data, but failed: {result:?}"
        );
    }

    #[test]
    fn test_equal_timestamp_is_valid() {
        let chain_spec = Arc::new(ArcChainSpec::new(ChainSpecBuilder::mainnet().build()));
        let consensus = ArcConsensus::new(chain_spec);

        let parent_header = reth_ethereum::primitives::Header {
            timestamp: 1000,
            number: 1,
            base_fee_per_gas: Some(0),
            extra_data: encode_base_fee_to_bytes(0),
            ..Default::default()
        };

        let sealed_parent = SealedHeader::new(parent_header.clone(), B256::ZERO);

        let mut child_header = parent_header;
        child_header.number += 1;
        child_header.parent_hash = sealed_parent.hash();
        child_header.base_fee_per_gas = Some(0);

        // Set same timestamp
        child_header.timestamp = 1000;
        let sealed_child = SealedHeader::new(child_header, B256::ZERO);

        let result = consensus.validate_header_against_parent(&sealed_child, &sealed_parent);

        assert!(
            result.is_ok(),
            "Blocks with equal timestamps should be valid, but got: {result:?}"
        );
    }

    #[test]
    fn test_past_timestamp_is_invalid() {
        let chain_spec = Arc::new(ArcChainSpec::new(ChainSpecBuilder::mainnet().build()));
        let consensus = ArcConsensus::new(chain_spec);

        let parent_header = reth_ethereum::primitives::Header {
            timestamp: 1000,
            number: 1,
            ..Default::default()
        };

        let sealed_parent = SealedHeader::new(parent_header.clone(), B256::ZERO);

        let mut child_header = parent_header;
        child_header.number += 1;
        child_header.parent_hash = sealed_parent.hash();

        // Set past timestamp
        child_header.timestamp = 999;
        let sealed_child = SealedHeader::new(child_header, B256::ZERO);

        let result = consensus.validate_header_against_parent(&sealed_child, &sealed_parent);

        assert!(matches!(
            result,
            Err(ConsensusError::TimestampIsInPast { .. })
        ));
    }

    #[test]
    fn test_arc_base_fee_validation_with_matching_fees() {
        let expected_base_fee = 160_000_000_000u64;

        let parent_header = reth_ethereum::primitives::Header {
            number: 10,
            timestamp: 1000,
            base_fee_per_gas: Some(150_000_000_000),
            extra_data: encode_base_fee_to_bytes(expected_base_fee),
            ..Default::default()
        };

        let child_header = reth_ethereum::primitives::Header {
            number: 11,
            timestamp: 1001,
            base_fee_per_gas: Some(expected_base_fee),
            ..Default::default()
        };

        let result = arc_validate_against_parent_base_fee(&child_header, &parent_header);
        assert!(
            result.is_ok(),
            "Base fee validation should succeed when fees match: {result:?}"
        );
    }

    #[test]
    fn test_arc_base_fee_validation_with_mismatched_fees() {
        let expected_base_fee = 160_000_000_000u64;

        let parent_header = reth_ethereum::primitives::Header {
            number: 10,
            timestamp: 1000,
            base_fee_per_gas: Some(150_000_000_000),
            extra_data: encode_base_fee_to_bytes(expected_base_fee),
            ..Default::default()
        };

        let child_header = reth_ethereum::primitives::Header {
            number: 11,
            timestamp: 1001,
            base_fee_per_gas: Some(170_000_000_000), // Wrong - doesn't match encoded value
            ..Default::default()
        };

        let result = arc_validate_against_parent_base_fee(&child_header, &parent_header);
        assert!(
            matches!(result, Err(ConsensusError::BaseFeeDiff(_))),
            "Base fee validation should fail when fees mismatch: {result:?}"
        );
    }

    #[test]
    fn test_arc_base_fee_validation_rejects_malformed_extra_data() {
        use alloy_primitives::Bytes;

        let parent_header = reth_ethereum::primitives::Header {
            number: 10,
            timestamp: 1000,
            base_fee_per_gas: Some(150_000_000_000),
            extra_data: Bytes::from_static(&[0xff, 0xff]), // Invalid: not 8 bytes
            ..Default::default()
        };

        let child_header = reth_ethereum::primitives::Header {
            number: 11,
            timestamp: 1001,
            base_fee_per_gas: Some(160_000_000_000),
            ..Default::default()
        };

        let result = arc_validate_against_parent_base_fee(&child_header, &parent_header);
        assert!(
            matches!(result, Err(ConsensusError::Other(_))),
            "Base fee validation should reject malformed parent extra_data: {result:?}"
        );
    }

    #[test]
    fn test_arc_base_fee_validation_missing_base_fee() {
        let parent_header = reth_ethereum::primitives::Header {
            number: 10,
            timestamp: 1000,
            base_fee_per_gas: Some(150_000_000_000),
            extra_data: encode_base_fee_to_bytes(160_000_000_000),
            ..Default::default()
        };

        let child_header = reth_ethereum::primitives::Header {
            number: 11,
            timestamp: 1001,
            base_fee_per_gas: None, // Missing base fee
            ..Default::default()
        };

        let result = arc_validate_against_parent_base_fee(&child_header, &parent_header);
        assert!(
            matches!(result, Err(ConsensusError::BaseFeeMissing)),
            "Base fee validation should fail when base_fee_per_gas is None: {result:?}"
        );
    }

    #[test]
    fn test_arc_base_fee_validation_skips_genesis_parent() {
        // Parent is genesis (block 0)
        let parent_header = reth_ethereum::primitives::Header {
            number: 0,
            timestamp: 1000,
            base_fee_per_gas: Some(1000000000),
            extra_data: Default::default(), // Genesis has no encoded base fee
            ..Default::default()
        };

        // Child is block 1
        let child_header = reth_ethereum::primitives::Header {
            number: 1,
            timestamp: 1001,
            base_fee_per_gas: Some(1000000000),
            ..Default::default()
        };

        // Should pass because parent is genesis block
        let result = arc_validate_against_parent_base_fee(&child_header, &parent_header);
        assert!(
            result.is_ok(),
            "Validation should skip when parent is genesis block: {result:?}"
        );
    }

    /// Helper to call validate_block_post_execution and satisfy type constraints.
    fn run_validate_block_post_execution(
        consensus: &ArcConsensus<arc_execution_config::chainspec::ArcChainSpec>,
        block: &reth_primitives_traits::RecoveredBlock<ArcBlock>,
        result: &BlockExecutionResult<ArcReceipt>,
    ) -> Result<(), ConsensusError> {
        use reth_consensus::FullConsensus;
        FullConsensus::<ArcPrimitives>::validate_block_post_execution(
            consensus, block, result, None, None,
        )
    }

    /// Builds a block and receipts for post-execution validation testing.
    /// Pass `None` for override values to use the computed value from receipts.
    fn build_post_execution_block(
        receipt_gas: u64,
        logs: Vec<alloy_primitives::Log>,
        override_header_gas: Option<u64>,
        override_receipts_root: Option<alloy_primitives::B256>,
        override_logs_bloom: Option<alloy_primitives::Bloom>,
    ) -> (
        reth_primitives_traits::RecoveredBlock<ArcBlock>,
        Vec<ArcReceipt>,
    ) {
        use alloy_consensus::{proofs::calculate_receipt_root, BlockBody, TxReceipt};
        use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
        use reth_primitives_traits::RecoveredBlock;

        let receipts = vec![ArcReceipt {
            tx_type: ArcTxType::Ethereum(alloy_consensus::TxType::Legacy),
            success: true,
            cumulative_gas_used: receipt_gas,
            logs,
        }];

        let receipts_with_bloom: Vec<_> = receipts.iter().map(|r| r.with_bloom_ref()).collect();
        let computed_root = calculate_receipt_root(&receipts_with_bloom);
        let computed_bloom = receipts_with_bloom
            .iter()
            .fold(Bloom::ZERO, |bloom, r| bloom | r.bloom_ref());

        let header = reth_ethereum::primitives::Header {
            number: 100,
            timestamp: 1700000000,
            gas_used: override_header_gas.unwrap_or(receipt_gas),
            receipts_root: override_receipts_root.unwrap_or(computed_root),
            logs_bloom: override_logs_bloom.unwrap_or(computed_bloom),
            requests_hash: Some(EMPTY_REQUESTS_HASH),
            ..Default::default()
        };

        let block = RecoveredBlock::new_unhashed(
            ArcBlock::new(
                ArcHeader::legacy(header),
                BlockBody::<ArcTxEnvelope, ArcHeader> {
                    transactions: vec![],
                    ommers: vec![],
                    withdrawals: None,
                },
            ),
            vec![],
        );

        (block, receipts)
    }

    #[test]
    fn test_post_execution_validation_success() {
        use alloy_primitives::{Address, Log};

        let log = Log::new_unchecked(
            Address::repeat_byte(0x42),
            vec![B256::repeat_byte(0x01)],
            alloy_primitives::Bytes::from_static(b"test data"),
        );
        let (block, receipts) = build_post_execution_block(50000, vec![log], None, None, None);
        let consensus = ArcConsensus::new(LOCAL_DEV.clone());
        let execution_result = BlockExecutionResult {
            receipts,
            requests: Requests::default(),
            gas_used: block.header().inner().gas_used,
            blob_gas_used: 0,
        };
        let result = run_validate_block_post_execution(&consensus, &block, &execution_result);
        assert!(result.is_ok(), "Expected success: {result:?}");
    }

    #[test]
    fn test_post_execution_gas_used_mismatch() {
        let actual_gas_used = 42000;
        let header_gas_used = 26000;

        let (block, receipts) =
            build_post_execution_block(actual_gas_used, vec![], Some(header_gas_used), None, None);
        let consensus = ArcConsensus::new(LOCAL_DEV.clone());
        let execution_result = BlockExecutionResult {
            receipts,
            requests: Requests::default(),
            gas_used: actual_gas_used,
            blob_gas_used: 0,
        };
        let result = run_validate_block_post_execution(&consensus, &block, &execution_result);
        assert!(
            matches!(result, Err(ConsensusError::BlockGasUsed { .. })),
            "Expected BlockGasUsed error: {result:?}"
        );
    }

    #[test]
    fn test_post_execution_receipts_root_mismatch() {
        // Override receipts root to an arbitrary value
        let (block, receipts) =
            build_post_execution_block(26000, vec![], None, Some(B256::repeat_byte(0xff)), None);
        let consensus = ArcConsensus::new(LOCAL_DEV.clone());
        let execution_result = BlockExecutionResult {
            receipts,
            requests: Requests::default(),
            gas_used: block.header().inner().gas_used,
            blob_gas_used: 0,
        };
        let result = run_validate_block_post_execution(&consensus, &block, &execution_result);
        assert!(
            matches!(result, Err(ConsensusError::BodyReceiptRootDiff(_))),
            "Expected BodyReceiptRootDiff error: {result:?}"
        );
    }

    #[test]
    fn test_post_execution_logs_bloom_mismatch() {
        // Override logs bloom to an arbitrary value
        let (block, receipts) =
            build_post_execution_block(26000, vec![], None, None, Some(Bloom::repeat_byte(0xff)));
        let consensus = ArcConsensus::new(LOCAL_DEV.clone());
        let execution_result = BlockExecutionResult {
            receipts,
            requests: Requests::default(),
            gas_used: block.header().inner().gas_used,
            blob_gas_used: 0,
        };
        let result = run_validate_block_post_execution(&consensus, &block, &execution_result);
        assert!(
            matches!(result, Err(ConsensusError::BodyBloomLogDiff(_))),
            "Expected BodyBloomLogDiff error: {result:?}"
        );
    }

    #[test]
    fn test_gas_limit_within_bounds_is_valid() {
        // LOCAL_DEV has Zero5 active at block 0
        let spec = LOCAL_DEV.clone();
        let config = spec.block_gas_limit_config(1);

        let header = Header {
            number: 1,
            gas_limit: config.default(),
            timestamp: 0,
            ..Default::default()
        };
        let result = arc_validate_gas_limit_bounds(&header, spec.as_ref());
        assert!(
            result.is_ok(),
            "Gas limit within bounds should be valid: {result:?}"
        );
    }

    #[test]
    fn test_gas_limit_below_min_is_invalid() {
        let spec = LOCAL_DEV.clone();
        let config = spec.block_gas_limit_config(1);

        let header = Header {
            number: 1,
            gas_limit: config.min() - 1,
            timestamp: 0,
            ..Default::default()
        };
        let result = arc_validate_gas_limit_bounds(&header, spec.as_ref());
        assert!(
            matches!(result, Err(ConsensusError::Other(_))),
            "Gas limit below min should be invalid: {result:?}"
        );
    }

    #[test]
    fn test_gas_limit_above_max_is_invalid() {
        let spec = LOCAL_DEV.clone();
        let config = spec.block_gas_limit_config(1);

        let header = Header {
            number: 1,
            gas_limit: config.max() + 1,
            timestamp: 0,
            ..Default::default()
        };
        let result = arc_validate_gas_limit_bounds(&header, spec.as_ref());
        assert!(
            matches!(result, Err(ConsensusError::Other(_))),
            "Gas limit above max should be invalid: {result:?}"
        );
    }

    #[test]
    fn test_arc_validate_header_base_fee() {
        // LOCAL_DEV: Zero5 active
        let spec = LOCAL_DEV.clone();
        let config = spec.base_fee_config(1);

        // Within bounds
        for fee in [
            config.absolute_min_base_fee,
            1_000_000_000u64,
            config.absolute_max_base_fee,
        ] {
            let header = Header {
                number: 1,
                base_fee_per_gas: Some(fee),
                ..Default::default()
            };
            assert!(
                arc_validate_header_base_fee(&header, spec.as_ref()).is_ok(),
                "fee={fee}"
            );
        }

        // Out of bounds
        for fee in [
            config.absolute_min_base_fee - 1,
            config.absolute_max_base_fee + 1,
        ] {
            let header = Header {
                number: 1,
                base_fee_per_gas: Some(fee),
                ..Default::default()
            };
            assert!(matches!(
                arc_validate_header_base_fee(&header, spec.as_ref()),
                Err(ConsensusError::BaseFeeDiff(_))
            ));
        }
    }

    #[test]
    fn test_arc_validate_extra_data_format() {
        use alloy_primitives::Bytes;

        let valid = Header {
            number: 1,
            extra_data: Bytes::from([0u8; 8].as_slice()),
            ..Default::default()
        };
        assert!(arc_validate_extra_data_format(&valid).is_ok());

        let too_short = Header {
            number: 1,
            extra_data: Bytes::from([0u8; 7].as_slice()),
            ..Default::default()
        };
        assert!(matches!(
            arc_validate_extra_data_format(&too_short),
            Err(ConsensusError::Other(_))
        ));

        let too_long = Header {
            number: 1,
            extra_data: Bytes::from([0u8; 9].as_slice()),
            ..Default::default()
        };
        assert!(matches!(
            arc_validate_extra_data_format(&too_long),
            Err(ConsensusError::Other(_))
        ));
    }

    #[test]
    fn test_arc_validate_extra_data_format_is_unconditional() {
        use alloy_primitives::Bytes;

        let header = Header {
            number: 99,
            extra_data: Bytes::from([0u8; 7].as_slice()),
            ..Default::default()
        };

        assert!(matches!(
            arc_validate_extra_data_format(&header),
            Err(ConsensusError::Other(_))
        ));
    }

    #[test]
    fn test_gas_limit_validation_enforced_before_zero5_activation() {
        // Even if chain metadata schedules Zero5 later, Arc mainnet starts from the Zero6 baseline.
        let mut inner = ChainSpecBuilder::mainnet().build();
        inner
            .hardforks
            .insert(ArcHardfork::Zero5, ForkCondition::Block(100));
        let spec = Arc::new(ArcChainSpec::new(inner));

        let header = Header {
            number: 99,
            gas_limit: 0,
            timestamp: 0,
            ..Default::default()
        };
        let result = arc_validate_gas_limit_bounds(&header, spec.as_ref());
        assert!(
            matches!(result, Err(ConsensusError::Other(_))),
            "gas limit 0 should be invalid regardless of Zero5 activation: {result:?}"
        );
    }

    #[test]
    fn test_beneficiary_nonzero_rejected_at_zero6() {
        use alloy_primitives::{address, Address};

        let zero_beneficiary = Header {
            number: 1,
            beneficiary: Address::ZERO,
            ..Default::default()
        };
        let result = arc_validate_beneficiary_nonzero(&zero_beneficiary);
        assert!(
            matches!(result, Err(ConsensusError::Other(_))),
            "Zero beneficiary should be rejected post-Zero6: {result:?}"
        );

        let nonzero_beneficiary = Header {
            number: 1,
            beneficiary: address!("0x65E0a200006D4FF91bD59F9694220dafc49dbBC1"),
            ..Default::default()
        };
        let result = arc_validate_beneficiary_nonzero(&nonzero_beneficiary);
        assert!(
            result.is_ok(),
            "Non-zero beneficiary should pass: {result:?}"
        );
    }

    #[test]
    fn test_beneficiary_nonzero_is_unconditional() {
        use alloy_primitives::Address;

        let header = Header {
            number: 99,
            beneficiary: Address::ZERO,
            ..Default::default()
        };
        let result = arc_validate_beneficiary_nonzero(&header);
        assert!(
            matches!(result, Err(ConsensusError::Other(_))),
            "zero beneficiary should be rejected regardless of Zero6 activation: {result:?}"
        );
    }

    // Drives the public `HeaderValidator::validate_header` path so that
    // accidentally removing the beneficiary check from `validate_header()`
    // would be caught at the trait boundary, not just at the helper.
    #[test]
    fn validate_header_rejects_zero_beneficiary() {
        use alloy_primitives::{Address, Bytes};

        let spec = LOCAL_DEV.clone();
        let gas_limit = spec.block_gas_limit_config(1).default();
        let base_fee = spec.base_fee_config(1).absolute_min_base_fee;
        let consensus = ArcConsensus::new(spec);

        let header = Header {
            number: 1,
            beneficiary: Address::ZERO,
            gas_limit,
            base_fee_per_gas: Some(base_fee),
            extra_data: Bytes::from([0u8; 8].as_slice()),
            ..Default::default()
        };
        let sealed = SealedHeader::new(header.clone(), header.hash_slow());
        let result =
            <ArcConsensus<_> as HeaderValidator<Header>>::validate_header(&consensus, &sealed);
        assert!(
            matches!(result, Err(ConsensusError::Other(_))),
            "validate_header should reject zero beneficiary: {result:?}"
        );
    }

    /// A fixed timestamp the V1 field tests compare against `timestamp_nanos`.
    const HEADER_TIMESTAMP: u64 = 1_700_000_000;
    const HEADER_NUMBER: u64 = 1;

    /// A standard header that passes every rule other than the V1 field ones.
    fn valid_standard_header() -> Header {
        let gas_limit = LOCAL_DEV.block_gas_limit_config(HEADER_NUMBER).default();
        let base_fee = LOCAL_DEV
            .base_fee_config(HEADER_NUMBER)
            .absolute_min_base_fee;

        Header {
            number: HEADER_NUMBER,
            timestamp: HEADER_TIMESTAMP,
            beneficiary: address!("0x65E0a200006D4FF91bD59F9694220dafc49dbBC1"),
            gas_limit,
            base_fee_per_gas: Some(base_fee),
            extra_data: encode_base_fee_to_bytes(base_fee),
            ..Default::default()
        }
    }

    fn arc_fields(height: u64, timestamp_nanos: u64) -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height,
            fork_id: 0,
            timestamp_nanos,
            proposer: alloy_primitives::Address::ZERO.into(),
            encrypted_aps_state_root: EncryptedApsStateRoot::ZERO,
            next_block_validator_set_hash: B256::ZERO,
        }
    }

    fn validate_arc_header(header: ArcHeader) -> Result<(), ConsensusError> {
        let consensus = ArcConsensus::new(LOCAL_DEV.clone());
        let sealed = SealedHeader::new_unhashed(header);
        <ArcConsensus<_> as HeaderValidator<ArcHeader>>::validate_header(&consensus, &sealed)
    }

    /// The typed error behind a [`ConsensusError::Other`].
    fn fields_error(result: Result<(), ConsensusError>) -> ArcHeaderFieldsError {
        let err = result.expect_err("expected the V1 field rules to reject this header");
        *err.as_other()
            .and_then(|source| source.downcast_ref::<ArcHeaderFieldsError>())
            .unwrap_or_else(|| panic!("expected an ArcHeaderFieldsError, got {err:?}"))
    }

    /// Header validation, not only `engine_newPayload`, applies the V1 field rules. Pipeline
    /// sync and backfill reach this path without ever building a payload.
    #[test]
    fn validate_header_rejects_a_v1_height_that_disagrees_with_the_block_number() {
        let header = ArcHeader::V1(ArcHeaderV1::new(
            valid_standard_header(),
            arc_fields(HEADER_NUMBER + 1, HEADER_TIMESTAMP * 1_000_000_000),
        ));

        assert_eq!(
            fields_error(validate_arc_header(header)),
            ArcHeaderFieldsError::HeightMismatch {
                height: HEADER_NUMBER + 1,
                block_number: HEADER_NUMBER,
            }
        );
    }

    #[test]
    fn validate_header_rejects_v1_nanos_that_floor_to_a_different_second() {
        let header = ArcHeader::V1(ArcHeaderV1::new(
            valid_standard_header(),
            arc_fields(HEADER_NUMBER, (HEADER_TIMESTAMP + 1) * 1_000_000_000),
        ));

        assert_eq!(
            fields_error(validate_arc_header(header)),
            ArcHeaderFieldsError::TimestampMismatch {
                execution_seconds: HEADER_TIMESTAMP,
                timestamp_nanos: (HEADER_TIMESTAMP + 1) * 1_000_000_000,
                expected_seconds: HEADER_TIMESTAMP + 1,
            }
        );
    }

    #[test]
    fn validate_header_rejects_a_non_zero_v1_fork_id() {
        let fields = ArcHeaderFieldsV1 {
            fork_id: 1,
            ..arc_fields(HEADER_NUMBER, HEADER_TIMESTAMP * 1_000_000_000)
        };
        let header = ArcHeader::V1(ArcHeaderV1::new(valid_standard_header(), fields));

        assert_eq!(
            fields_error(validate_arc_header(header)),
            ArcHeaderFieldsError::NonZeroForkId(1)
        );
    }

    #[test]
    fn validate_header_rejects_a_non_zero_v1_encrypted_aps_state_root() {
        let fields = ArcHeaderFieldsV1 {
            encrypted_aps_state_root: EncryptedApsStateRoot::with_last_byte(1),
            ..arc_fields(HEADER_NUMBER, HEADER_TIMESTAMP * 1_000_000_000)
        };
        let header = ArcHeader::V1(ArcHeaderV1::new(valid_standard_header(), fields));

        assert_eq!(
            fields_error(validate_arc_header(header)),
            ArcHeaderFieldsError::NonZeroEncryptedApsStateRoot
        );
    }

    /// The rule floors nanoseconds, so a sub-second remainder agrees with the execution timestamp.
    #[test]
    fn validate_header_accepts_a_well_formed_v1_header() {
        let header = ArcHeader::V1(ArcHeaderV1::new(
            valid_standard_header(),
            arc_fields(
                HEADER_NUMBER,
                HEADER_TIMESTAMP * 1_000_000_000 + 999_999_999,
            ),
        ));

        let result = validate_arc_header(header);
        assert!(
            result.is_ok(),
            "well-formed V1 header should pass: {result:?}"
        );
    }

    /// A Legacy header carries no Arc fields, so the V1 rules cannot reject one.
    #[test]
    fn validate_header_accepts_a_legacy_header() {
        let result = validate_arc_header(ArcHeader::Legacy(valid_standard_header()));
        assert!(result.is_ok(), "Legacy header should pass: {result:?}");
    }

    // The proposer clock-skew guard moved to the consensus layer, so EL header
    // admission must no longer reject a far-future timestamp. Parent-relative
    // monotonicity stays enforced (see `test_past_timestamp_is_invalid`).
    #[test]
    fn validate_header_accepts_far_future_timestamp() {
        use alloy_primitives::{address, Bytes};

        let spec = LOCAL_DEV.clone();
        let gas_limit = spec.block_gas_limit_config(1).default();
        let base_fee = spec.base_fee_config(1).absolute_min_base_fee;
        let consensus = ArcConsensus::new(spec);

        let header = Header {
            number: 1,
            beneficiary: address!("0x65E0a200006D4FF91bD59F9694220dafc49dbBC1"),
            gas_limit,
            base_fee_per_gas: Some(base_fee),
            extra_data: Bytes::from([0u8; 8].as_slice()),
            // Far beyond any plausible clock-skew tolerance.
            timestamp: u64::MAX,
            ..Default::default()
        };
        let sealed = SealedHeader::new(header.clone(), header.hash_slow());
        let result =
            <ArcConsensus<_> as HeaderValidator<Header>>::validate_header(&consensus, &sealed);
        assert!(
            result.is_ok(),
            "validate_header must accept a far-future timestamp now that the skew \
             guard runs at consensus vote time: {result:?}"
        );
    }
}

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

//! Rebuilding consensus payloads from `eth_getBlockByNumber` responses.

use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::rpc_header::ArcRpcHeader;
use tracing::warn;

use crate::rpc_block::RpcBlock;

/// Rebuilds the payload for a block fetched over `eth_` RPC, or `None` if the block is unusable.
///
/// The variant comes off the wire: a response carrying the Arc header fields rebuilds as
/// [`V1`][ArcPayload::V1], one carrying none rebuilds as [`Legacy`][ArcPayload::Legacy].
///
/// Two failures drop the block, each with its own message so the log names the real cause:
///
/// - An inconsistent header, whose `version` and Arc commitments disagree. The header decoded but
///   cannot become an [`ArcHeader`][arc_consensus_types::header::ArcHeader], so the block is dropped
///   before the hash check ever runs.
/// - A hash mismatch, where the reported hash does not match the contents. Such a payload passes
///   the certificate comparison in `DecidedBlock::new`, since the certificate names that same hash,
///   then fails the receiving node's canonical-hash check and faults an honest peer. Dropping it
///   here makes the serving node the one that notices.
pub fn payload_from_rpc_block(block: RpcBlock) -> Option<ArcPayload> {
    let reported_hash = block.header.hash;
    let rpc_block = block.into_consensus_block();

    let consensus_block = match rpc_block.try_map_header(ArcRpcHeader::into_arc_header) {
        Ok(consensus_block) => consensus_block,
        Err(error) => {
            warn!(
                %reported_hash,
                %error,
                "eth_ block carries an inconsistent Arc header (version and Arc fields disagree); \
                 dropping it"
            );
            return None;
        }
    };

    let payload = ArcPayload::from_block_unchecked(reported_hash, &consensus_block);
    // `verify_hash` rebuilds the trie from the body, which trusting the served root would skip.
    // The peer re-derives that binding, so checking it here catches a bad block before it ships.
    if let Err(err) = payload.verify_hash() {
        warn!(
            %reported_hash,
            %err,
            "eth_ block does not hash to the hash it reports; dropping it"
        );
        return None;
    }
    Some(payload)
}

#[cfg(any(test, feature = "mocks"))]
pub(crate) mod test_utils {
    //! `eth_` block fixtures shared with the transport tests that batch these responses.

    use super::*;

    use alloy_consensus::transaction::Recovered;
    use alloy_consensus::{
        Block as ConsensusBlock, BlockBody, Header as ConsensusHeader, Signed, TxEip1559,
        TxEnvelope,
    };
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address as AlloyAddress, Signature, TxKind, B256, U256};
    use alloy_rpc_types::{BlockTransactions, Transaction as EthRpcTransaction, TransactionInfo};
    use arc_consensus_types::header::{ArcHeader, ArcHeaderFieldsV1, EncryptedApsStateRoot};
    use arc_consensus_types::rpc_header::{ArcRpcBlock, ArcRpcHeader};
    use arc_consensus_types::Address;
    use reth_primitives_traits::SealedHeader;

    use crate::rpc_block::RpcTransaction;

    /// Arc fields with every value distinct and non-default, so a field read into the wrong
    /// slot changes the hash visibly.
    pub fn v1_fields() -> ArcHeaderFieldsV1 {
        ArcHeaderFieldsV1 {
            height: 7,
            fork_id: 3,
            timestamp_nanos: 1_700_000_000_123_456_789,
            proposer: Address::repeat_byte(0x44),
            encrypted_aps_state_root: EncryptedApsStateRoot::new(core::array::from_fn(|i| {
                u8::try_from(i).unwrap_or(0).wrapping_add(1)
            })),
            next_block_validator_set_hash: B256::repeat_byte(0xab),
        }
    }

    /// An `eth_` response that reports the hash its own contents produce, carrying the Arc
    /// fields exactly when `fields` is `Some` and the given `transactions` in the body.
    ///
    /// The transactions root is the one header field the rebuild re-derives from the body rather
    /// than copying, so a non-empty `transactions` exercises that derivation.
    pub fn self_consistent_block(
        number: u64,
        parent_hash: B256,
        timestamp: u64,
        gas_used: u64,
        fields: Option<ArcHeaderFieldsV1>,
        transactions: Vec<TxEnvelope>,
    ) -> ArcRpcBlock {
        let header = self_consistent_header(
            number,
            parent_hash,
            timestamp,
            gas_used,
            fields,
            &transactions,
        );
        let mut rpc_block = ArcRpcBlock::empty(header);
        rpc_block.transactions =
            BlockTransactions::Full(transactions.into_iter().map(rpc_transaction).collect());
        rpc_block
    }

    /// The header of a [`self_consistent_block`] whose body holds `transactions`, for a body
    /// the alloy `eth_` transaction type cannot carry.
    ///
    /// The header is derived rather than written out, because
    /// [`ArcPayload::from_block_unchecked`] normalizes fields a hand-written header would get
    /// wrong. Only hash consistency is arranged: the Arc fields are not made consistent with
    /// the standard ones the way [`ArcPayload::validate`] would require.
    pub fn self_consistent_header<T: Encodable2718 + Clone>(
        number: u64,
        parent_hash: B256,
        timestamp: u64,
        gas_used: u64,
        fields: Option<ArcHeaderFieldsV1>,
        transactions: &[T],
    ) -> ArcRpcHeader {
        let standard = ConsensusHeader {
            number,
            timestamp,
            parent_hash,
            gas_used,
            ..Default::default()
        };
        let block = ConsensusBlock::<T, ArcHeader> {
            header: match fields {
                None => ArcHeader::legacy(standard),
                Some(fields) => ArcHeader::v1(standard, fields),
            },
            body: BlockBody {
                transactions: transactions.to_vec(),
                ommers: vec![],
                withdrawals: None,
            },
        };

        let header = ArcPayload::from_block_unchecked(B256::ZERO, &block)
            .to_arc_header()
            .expect("a payload built from a block rebuilds that block's header");
        let hash = header.hash_slow();
        ArcRpcHeader::from_sealed_arc_header(SealedHeader::new(header, hash), Some(0))
    }

    /// A signed EIP-1559 transaction for a non-empty body. The signature is a fixed test value:
    /// the transactions root comes from the RLP encoding, which does not check the signature.
    pub fn sample_transaction() -> TxEnvelope {
        let tx = TxEip1559 {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21_000,
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 1,
            to: TxKind::Call(AlloyAddress::repeat_byte(0x11)),
            value: U256::from(1u64),
            ..Default::default()
        };
        TxEnvelope::from(Signed::new_unhashed(
            tx,
            Signature::new(U256::from(1u64), U256::from(1u64), false),
        ))
    }

    /// Wraps a consensus transaction the way an `eth_` response carries it.
    fn rpc_transaction(transaction: TxEnvelope) -> EthRpcTransaction {
        EthRpcTransaction::from_transaction(
            Recovered::new_unchecked(transaction, AlloyAddress::repeat_byte(0x33)),
            TransactionInfo::default(),
        )
    }

    /// The response as the transport decodes it, each transaction read as an Ethereum one.
    pub fn decoded(block: ArcRpcBlock) -> RpcBlock {
        block.map_transactions(RpcTransaction::Ethereum)
    }

    /// The same response, reporting a hash that does not match its contents.
    pub fn with_tampered_hash<T>(mut block: ArcRpcBlock<T>) -> ArcRpcBlock<T> {
        let size = block
            .header
            .size
            .and_then(|size| usize::try_from(size).ok())
            .unwrap_or_default();
        let header = block
            .header
            .into_arc_header()
            .expect("a self-consistent fixture rebuilds into an ArcHeader");
        let sealed = SealedHeader::new(header, B256::repeat_byte(0xff));
        block.header = ArcRpcHeader::from_sealed_arc_header(sealed, Some(size));
        block
    }
}

#[cfg(test)]
mod tests {
    use super::test_utils::{
        decoded, sample_transaction, self_consistent_block, v1_fields, with_tampered_hash,
    };
    use super::*;

    use alloy_primitives::B256;
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::rpc_header::ArcRpcBlock;
    use arc_shared::assertions::{assert_none, assert_ok, assert_some};
    use rstest::rstest;
    use serde_json::{Map, Value};

    fn served_block(fields: Option<ArcHeaderFieldsV1>) -> ArcRpcBlock {
        self_consistent_block(
            11,
            B256::repeat_byte(0x01),
            0x64,
            21_000,
            fields,
            vec![sample_transaction()],
        )
    }

    fn block(fields: Option<ArcHeaderFieldsV1>) -> RpcBlock {
        decoded(served_block(fields))
    }

    /// An inconsistent `eth_` response, built by decoding a V1 block whose JSON was edited so
    /// `version` and the Arc fields disagree. Such a shape cannot be constructed directly (its parts
    /// are only ever produced by `Deserialize`), and this is the shape a real upstream would serve.
    fn inconsistent_block(mutate: fn(&mut Map<String, Value>)) -> RpcBlock {
        let mut value = assert_ok!(serde_json::to_value(served_block(Some(v1_fields()))));
        mutate(assert_some!(value.as_object_mut()));
        // Decode must not error: the shape still decodes, it is rejected on conversion.
        assert_ok!(serde_json::from_value(value))
    }

    /// `version` present, the `arc` bundle removed.
    fn remove_all_arc_fields(object: &mut Map<String, Value>) {
        object.remove("arc");
    }

    /// The `arc` bundle present, `version` removed.
    fn remove_version(object: &mut Map<String, Value>) {
        object.remove("version");
    }

    /// A partial bundle: two commitments removed from the `arc` object.
    fn remove_two_arc_fields(object: &mut Map<String, Value>) {
        let arc = assert_some!(object.get_mut("arc").and_then(Value::as_object_mut));
        arc.remove("forkId");
        arc.remove("proposer");
    }

    #[rstest]
    #[case::v1(Some(v1_fields()))]
    #[case::legacy(None)]
    fn rebuilds_the_variant_the_response_carried(#[case] fields: Option<ArcHeaderFieldsV1>) {
        let block = block(fields);
        let reported_hash = block.header.hash;

        let payload = assert_some!(payload_from_rpc_block(block));

        assert_eq!(payload.fields(), fields);
        assert_eq!(payload.block_hash(), reported_hash);
        // A non-empty body means `assert_some!` above proves the rebuild re-derived the
        // transactions root: a dropped transaction would fail `verify_hash` and return `None`.
        assert_eq!(payload.transactions().len(), 1);
    }

    /// A V1 response rebuilt as Legacy would keep the V1 hash while hashing differently.
    #[test]
    fn the_two_variants_do_not_hash_alike() {
        let v1 = assert_some!(payload_from_rpc_block(block(Some(v1_fields()))));
        let legacy = assert_some!(payload_from_rpc_block(block(None)));

        assert_ne!(v1.block_hash(), legacy.block_hash());
    }

    #[rstest]
    #[case::v1(Some(v1_fields()))]
    #[case::legacy(None)]
    fn rejects_a_response_that_does_not_hash_to_its_reported_hash(
        #[case] fields: Option<ArcHeaderFieldsV1>,
    ) {
        assert_none!(payload_from_rpc_block(with_tampered_hash(block(fields))));
    }

    /// The tampered-hash case keeps its own message, distinct from the inconsistent-header one, so
    /// the log says "does not hash to its own contents" rather than "the header is inconsistent".
    ///
    /// Not an rstest: `traced_test` injects `logs_contain` into the test body, which rstest moves
    /// into an inner function out of that scope, so the cases run in one plain test instead.
    #[test]
    #[tracing_test::traced_test]
    fn a_tampered_hash_logs_the_hash_mismatch_not_the_inconsistent_message() {
        assert_none!(payload_from_rpc_block(with_tampered_hash(block(Some(
            v1_fields()
        )))));
        assert_none!(payload_from_rpc_block(with_tampered_hash(block(None))));

        assert!(logs_contain("does not hash to the hash it reports"));
        assert!(!logs_contain("version and Arc fields disagree"));
    }

    /// An inconsistent response drops before the hash check, with its own message naming the
    /// disagreeing fields rather than the hash-mismatch message. The regression this pairs with is a
    /// panic in reth's rpc-ws consensus client: the header still decodes, so `Deserialize` does
    /// not error; the drop happens here instead.
    ///
    /// Not an rstest, for the `logs_contain` scoping reason above: the three shapes run in
    /// one plain test, so the log accumulates all three field messages.
    #[test]
    #[tracing_test::traced_test]
    fn an_inconsistent_response_drops_naming_the_fields_not_a_hash_mismatch() {
        assert_none!(payload_from_rpc_block(inconsistent_block(
            remove_all_arc_fields
        )));
        assert_none!(payload_from_rpc_block(inconsistent_block(remove_version)));
        assert_none!(payload_from_rpc_block(inconsistent_block(
            remove_two_arc_fields
        )));

        assert!(logs_contain("version and Arc fields disagree"));
        // The rejection names the V1 requirement, then each shape names the fields it lacks.
        assert!(logs_contain("requires a version and all six commitments"));
        assert!(logs_contain(
            "missing height, forkId, timestampNanos, proposer, encryptedApsStateRoot, \
             nextBlockValidatorSetHash"
        ));
        assert!(logs_contain("missing version"));
        assert!(logs_contain("missing forkId, proposer"));
        // Not a hash mismatch: the inconsistent header is dropped before the hash check runs.
        assert!(!logs_contain("does not hash to the hash it reports"));
    }
}

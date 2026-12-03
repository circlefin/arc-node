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

//! The header variant a block producer stamps, end to end over `engine_getPayload` and `eth_`.
//!
//! The execution layer seals a block by hashing an `ArcHeader`. The consensus layer recomputes
//! that hash from the payload it receives, and an `eth_` client recomputes it from the response
//! it is served. Those are separate code paths, so each variant needs a test that they agree.

use alloy_network::ReceiptResponse;
use alloy_primitives::{address, Address, Bytes, B256, U256};
use alloy_rpc_types_engine::PayloadStatusEnum;
use alloy_rpc_types_eth::{BlockNumberOrTag, TransactionInput, TransactionRequest};
use alloy_sol_types::{sol, SolCall};
use arc_consensus_types::header::{ArcHeader, ArcHeaderVersion};
use arc_consensus_types::payload::ArcPayload;
use arc_consensus_types::rpc_header::{ArcRpcBlock, ArcRpcHeader};
use arc_consensus_types::validator_registry::{
    abi_decode_validator_set, getActiveValidatorSetCall, VALIDATOR_REGISTRY_ADDRESS,
};
use arc_evm_node::rpc_types::ArcRpcTransaction;
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use arc_primitives::ArcTxEnvelope;
use arc_shared::assertions::{assert_ok, assert_some};
use eyre::Result;
use rstest::rstest;

use super::helpers::payload::{build_arc_payload, mutate_arc_v1_fields};
use super::helpers::utils::send_and_mine;

/// PermissionedValidatorManager proxy (`0x3600…0003`), owner of the ValidatorRegistry at genesis.
/// On-chain validator governance goes through it, not the registry proxy directly.
const PERMISSIONED_VALIDATOR_MANAGER_ADDRESS: Address =
    address!("0x3600000000000000000000000000000000000003");

/// Localdev wallet index of the PVM owner (`admin`), which can configure controllers.
const WALLET_PVM_OWNER_INDEX: usize = 8;

sol! {
    /// The two PermissionedValidatorManager entry points the set-change test drives.
    interface IPermissionedValidatorManager {
        function configureController(address controller, uint256 registrationId, uint64 votingPowerLimit) external;
        function updateValidatorVotingPower(uint64 newVotingPower) external;
    }
}

/// The keys a V1 response adds at the top level of the `eth_` block object.
const ARC_TOP_LEVEL_KEYS: [&str; 2] = ["version", "arc"];

/// The six commitment keys nested under `arc` on a V1 response.
const ARC_FIELD_KEYS: [&str; 6] = [
    "height",
    "forkId",
    "timestampNanos",
    "proposer",
    "encryptedApsStateRoot",
    "nextBlockValidatorSetHash",
];

/// Produces one block and puts it on the canonical chain, returning its number.
async fn produce_and_adopt(node: &mut ArcTestNode) -> Result<u64> {
    let payload = build_arc_payload(node).await?;
    let number = payload.execution_block_number();

    assert_eq!(
        node.new_payload_arc(&payload).await?,
        PayloadStatusEnum::Valid
    );
    node.adopt(payload.block_hash()).await?;
    node.assert_balance_changes(payload.block_hash()).await?;

    Ok(number)
}

/// Every network stamps Legacy, so this is the hash agreement production depends on.
#[tokio::test]
async fn legacy_payload_hash_agrees_with_the_sealed_header() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node = ArcTestNode::start(ArcSetup::new()).await?;

    let payload = build_arc_payload(&node).await?;

    assert_eq!(payload.header_version(), None);
    assert_ok!(payload.validate_and_verify_hash());
    Ok(())
}

/// The V1 gate: under the force-V1 chainspec the hash the consensus layer recomputes from the
/// payload is the hash the execution layer sealed the versioned header with.
#[tokio::test]
async fn forced_v1_payload_hash_agrees_with_the_sealed_header() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let payload = build_arc_payload(&node).await?;

    assert_eq!(payload.header_version(), Some(ArcHeaderVersion::V1));
    // `block_hash` is what the execution layer sealed; `canonical_block_hash` is what the
    // consensus layer derives from the payload contents.
    assert_eq!(
        assert_ok!(payload.canonical_block_hash()),
        payload.block_hash()
    );
    assert_ok!(payload.validate_and_verify_hash());
    Ok(())
}

#[tokio::test]
async fn forced_v1_payload_is_accepted_and_the_canonical_header_is_v1() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let payload = build_arc_payload(&node).await?;
    assert_eq!(payload.header_version(), Some(ArcHeaderVersion::V1));
    let block_hash = payload.block_hash();
    let block_number = payload.execution_block_number();

    let status = node.new_payload_arc(&payload).await?;
    assert_eq!(status, PayloadStatusEnum::Valid);

    node.adopt(block_hash).await?;
    let sealed = node.sealed_header(block_number)?;
    assert_eq!(sealed.header().version(), Some(ArcHeaderVersion::V1));
    assert_eq!(sealed.hash(), block_hash);
    Ok(())
}

/// Rebuilds from the response's own parts rather than through
/// [`ArcRpcHeader::into_arc_header`], so this checks the rendering and not the type's own round
/// trip.
#[tokio::test]
async fn eth_renders_a_v1_block_a_client_can_verify() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;
    let number = produce_and_adopt(&mut node).await?;

    let served = node.get_block(BlockNumberOrTag::Number(number)).await?;
    let fields = assert_some!(served.header.fields(), "a V1 block renders its Arc fields");

    let rebuilt = ArcHeader::v1(served.header.inner().inner.clone(), fields);
    assert_eq!(rebuilt.hash_slow(), served.header.hash);

    // The typed decode could hide a key the response omitted, so check the raw JSON too:
    // `version` at the top level, the six commitments nested under `arc`.
    let json = node
        .get_block_json(BlockNumberOrTag::Number(number))
        .await?;
    assert!(
        json.get("version").is_some(),
        "V1 response omits version: {json}"
    );
    let arc = assert_some!(
        json.get("arc").and_then(|value| value.as_object()),
        "V1 response omits arc: {json}"
    );
    for key in ARC_FIELD_KEYS {
        assert!(arc.get(key).is_some(), "V1 arc omits {key}: {json}");
    }
    Ok(())
}

/// `RpcTypes::Header` also drives `eth_getHeaderByNumber`, a live surface the block tests do not
/// reach. Guards it against a later change to the converter's header type.
#[tokio::test]
async fn eth_get_header_by_number_renders_a_v1_header() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;
    let number = produce_and_adopt(&mut node).await?;

    let header = assert_ok!(
        node.raw_rpc_request("eth_getHeaderByNumber", &format!("[\"0x{number:x}\"]"))
            .await?
    );
    assert!(
        header.get("version").is_some(),
        "V1 header omits version: {header}"
    );
    let arc = assert_some!(
        header.get("arc").and_then(|value| value.as_object()),
        "V1 header omits arc: {header}"
    );
    for key in ARC_FIELD_KEYS {
        assert!(arc.get(key).is_some(), "V1 arc omits {key}: {header}");
    }
    Ok(())
}

/// The compatibility guarantee: no existing `eth_` consumer sees a new key on a Legacy block.
/// Asserted on the served JSON, because a typed decode tolerates keys it is not looking for.
#[tokio::test]
async fn eth_adds_no_arc_keys_to_a_legacy_block() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let number = produce_and_adopt(&mut node).await?;

    for block in [
        BlockNumberOrTag::Number(0),
        BlockNumberOrTag::Number(number),
    ] {
        let json = node.get_block_json(block).await?;
        for key in ARC_TOP_LEVEL_KEYS {
            assert!(json.get(key).is_none(), "{block:?} carries {key}: {json}");
        }
    }
    Ok(())
}

/// A block a node serves rebuilds into a payload that hashes to the hash it reports. Runs on
/// genesis, the lowest height sync asks for and one no producer built, and on a produced block
/// carrying a transaction.
///
/// Both layouts: the `payload_from_rpc_block` unit tests build their V1 fixture with the same
/// normalization the rebuild applies, so only a real node's blocks catch the two disagreeing.
#[rstest]
#[case::v1(Some(ArcHeaderVersion::V1))]
#[case::legacy(None)]
#[tokio::test]
async fn blocks_a_node_serves_rebuild_into_a_payload_that_verifies(
    #[case] version: Option<ArcHeaderVersion>,
) -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new().with_forced_header_version(version)).await?;

    // Send a transaction so the produced block has a non-empty body. The transactions root is
    // the one header field the rebuild re-derives from the body, so an empty block never
    // exercises it.
    let signer = node.wallet_signer(0)?;
    node.send_tx(
        signer.clone(),
        TransactionRequest {
            from: Some(signer.address()),
            to: Some(TxKind::Call(Address::repeat_byte(0xbe))),
            value: Some(U256::from(1u64)),
            ..Default::default()
        },
    )
    .await?;

    let number = produce_and_adopt(&mut node).await?;

    let mut saw_transactions = false;
    for height in [0, number] {
        let served = node
            .get_block_with_transactions(BlockNumberOrTag::Number(height))
            .await?;
        let reported_hash = served.header.hash;
        saw_transactions |= !served.transactions.is_empty();
        // Genesis predates the Arc fields, so it is Legacy whatever the chain stamps.
        let expected_version = if height == 0 { None } else { version };
        assert_eq!(
            served.header.version(),
            expected_version,
            "block {height} renders the wrong header layout"
        );
        let block = rebuild(served);

        assert_ok!(
            ArcPayload::from_block_unchecked(reported_hash, &block).verify_hash(),
            "block {height} does not hash to the hash it reports"
        );
    }
    assert!(
        saw_transactions,
        "the produced block should carry the transaction that was sent"
    );
    Ok(())
}

/// Mirrors `arc_eth_engine::payload_from_rpc_block`.
fn rebuild(
    block: ArcRpcBlock<ArcRpcTransaction>,
) -> alloy_consensus::Block<ArcTxEnvelope, ArcHeader> {
    block
        .into_consensus_block()
        .convert_transactions()
        .try_map_header(ArcRpcHeader::into_arc_header)
        .expect("a node-served header is always consistent")
}

/// The V1 `next_block_validator_set_hash` the producer stamps must equal the hash the consensus
/// layer recomputes from `getActiveValidatorSet` at the same height. This runs both: the producer
/// stamps over post-execution state, and the test re-derives via `eth_call` on the adopted block.
#[tokio::test]
async fn v1_next_block_validator_set_hash_matches_an_eth_call_recompute() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let payload = build_arc_payload(&node).await?;
    assert_eq!(payload.header_version(), Some(ArcHeaderVersion::V1));
    let fields = assert_some!(payload.fields(), "a V1 payload carries Arc fields");
    let stamped = fields.next_block_validator_set_hash;
    let block_hash = payload.block_hash();

    // Make the block canonical so the `eth_call` below reads its post-execution state.
    assert_eq!(
        node.new_payload_arc(&payload).await?,
        PayloadStatusEnum::Valid
    );
    node.adopt(block_hash).await?;

    // The same view call the consensus layer runs, decoded and hashed with the shared decoder.
    let recomputed = active_validator_set_hash(&node).await?;

    assert_eq!(
        stamped, recomputed,
        "the stamped hash must equal the eth_call recompute of the active set",
    );
    Ok(())
}

/// The hash of the registry's active validator set, read with the same view call and shared decoder
/// the consensus layer uses, over the node's latest post-execution state.
async fn active_validator_set_hash(node: &ArcTestNode) -> Result<B256> {
    let returned = node
        .call(TransactionRequest {
            to: Some(TxKind::Call(VALIDATOR_REGISTRY_ADDRESS)),
            input: TransactionInput::new(getActiveValidatorSetCall {}.abi_encode().into()),
            ..Default::default()
        })
        .await?;
    Ok(abi_decode_validator_set(&returned)
        .expect("registry returns a decodable active set")
        .set
        .hash())
}

/// A block that changes the active validator set stamps the new set's hash, and re-executing it
/// recomputes the same hash and accepts it. Guards against a regression where the build or validate
/// side reads parent state instead of the block's own post-execution state.
#[tokio::test]
async fn v1_block_that_changes_the_validator_set_stamps_the_new_set() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let parent_hash = active_validator_set_hash(&node).await?;

    // Map wallet 0 as a controller of registration id 1 (a genesis validator). This only records the
    // controller, so the active set is unchanged: this is not the checked mutation.
    let owner = node.wallet_signer(WALLET_PVM_OWNER_INDEX)?;
    let controller = node.wallet_signer(0)?;
    let configure = IPermissionedValidatorManager::configureControllerCall {
        controller: controller.address(),
        registrationId: U256::from(1u64),
        votingPowerLimit: 1_000_000,
    }
    .abi_encode();
    let receipt = send_and_mine(
        &mut node,
        owner.clone(),
        TransactionRequest {
            from: Some(owner.address()),
            to: Some(TxKind::Call(PERMISSIONED_VALIDATOR_MANAGER_ADDRESS)),
            input: TransactionInput::new(Bytes::from(configure)),
            gas: Some(500_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status(), "configureController must succeed");
    assert_eq!(
        active_validator_set_hash(&node).await?,
        parent_hash,
        "configuring a controller must not change the active set",
    );

    // The checked block: the controller sets a new voting power on its validator, changing the set.
    let update = IPermissionedValidatorManager::updateValidatorVotingPowerCall {
        newVotingPower: 777,
    }
    .abi_encode();
    let receipt = send_and_mine(
        &mut node,
        controller.clone(),
        TransactionRequest {
            from: Some(controller.address()),
            to: Some(TxKind::Call(PERMISSIONED_VALIDATOR_MANAGER_ADDRESS)),
            input: TransactionInput::new(Bytes::from(update)),
            gas: Some(500_000),
            ..Default::default()
        },
    )
    .await?;
    assert!(receipt.status(), "updateValidatorVotingPower must succeed");
    let number = receipt
        .block_number
        .expect("a mined receipt carries its block number");

    // `send_and_mine` validated this block through `engine_newPayload` (the executor recompute on
    // post-execution state), so a disagreeing stamp would have failed the mine.
    let mutated_hash = active_validator_set_hash(&node).await?;
    assert_ne!(
        mutated_hash, parent_hash,
        "changing a validator's voting power must change the active-set hash",
    );
    let sealed = node.sealed_header(number)?;
    let fields = assert_some!(sealed.header().fields(), "the mutating block is V1");
    assert_eq!(
        fields.next_block_validator_set_hash, mutated_hash,
        "the header must stamp the block's own post-execution set, not the parent's",
    );
    Ok(())
}

/// A V1 payload whose `next_block_validator_set_hash` disagrees with the set on post-execution
/// state is Invalid at `engine_newPayload`. `mutate_arc_v1_fields` reseals the block hash, so the
/// payload clears the hash check and reaches the post-execution validator-set hash rule.
#[tokio::test]
async fn v1_block_with_a_tampered_next_block_validator_set_hash_is_invalid() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let mut payload = build_arc_payload(&node).await?;
    assert_eq!(payload.header_version(), Some(ArcHeaderVersion::V1));

    // A value the registry state cannot yield. The genuine hash is a keccak commitment, so a
    // fixed byte pattern will not collide with it.
    let tampered = B256::repeat_byte(0xab);
    mutate_arc_v1_fields(&mut payload, |fields| {
        fields.next_block_validator_set_hash = tampered;
    })?;

    let status = node.new_payload_arc(&payload).await?;
    let PayloadStatusEnum::Invalid { validation_error } = &status else {
        panic!("expected Invalid for a tampered next-block validator set hash, got {status:?}");
    };
    // Pins the validator-set-hash rule specifically: a bad block hash would report as a `BlockHash`
    // mismatch, so this also confirms the reseal cleared the hash check.
    assert!(
        validation_error.contains("next-block validator set hash mismatch"),
        "expected the validator-set-hash rule to reject it, got: {validation_error}"
    );
    Ok(())
}

/// Guards the `engine_newPayload` boundary for the V1 cross-field rule. `arc_validate_v1_fields`
/// runs in `ArcConsensus::validate_header`, which the engine tree calls on every payload, but its
/// unit tests do not exercise that wiring. A V1 payload whose Arc height contradicts the execution
/// block number must be Invalid at ingress.
#[tokio::test]
async fn v1_payload_with_a_height_disagreeing_with_the_block_number_is_invalid() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node =
        ArcTestNode::start(ArcSetup::new().with_forced_header_version(Some(ArcHeaderVersion::V1)))
            .await?;

    let mut payload = build_arc_payload(&node).await?;
    assert_eq!(payload.header_version(), Some(ArcHeaderVersion::V1));

    mutate_arc_v1_fields(&mut payload, |fields| fields.height += 1)?;

    let status = node.new_payload_arc(&payload).await?;
    let PayloadStatusEnum::Invalid { validation_error } = &status else {
        panic!(
            "expected Invalid for a V1 height that disagrees with the block number, got {status:?}"
        );
    };
    // Pins the height rule specifically: a bad hash would report as a `BlockHash` mismatch instead,
    // so this also confirms the re-derived hash cleared the hash check.
    assert!(
        validation_error.contains("disagrees with execution block number"),
        "expected the V1 height cross-field rule to reject it, got: {validation_error}"
    );
    Ok(())
}

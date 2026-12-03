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

use eyre::{eyre, Context};
use tracing::{error, info};

use malachitebft_app_channel::app::streaming::StreamId;
use malachitebft_app_channel::app::types::core::Round;
use malachitebft_app_channel::{Channels, NetworkMsg};

use arc_consensus_types::signing::SigningProvider;
use arc_consensus_types::{ArcContext, BlockHash, Height, ValueId};
use arc_signer::ArcSigningProvider;

use crate::block::ConsensusBlock;
use crate::proposal_parts::{prepare_stream, stream_proposal, PublishProposalPart};
use crate::state::State;
use crate::store::repositories::UndecidedBlocksRepository;

/// Handles the `RestreamProposal` message from the consensus engine.
///
/// Looks up the block and stream id on the event loop, then publishes
/// parts in the background so restream I/O cannot stall later `AppMsg`s.
///
/// The block is looked up by height and block hash (ignoring round), so it will be found
/// regardless of which round it was originally stored under. The stored block is not modified:
/// its round is left as when the block was first stored, and its `valid_round` is always nil.
///
/// A missing block or a failed store read is returned. Either one stops the consensus loop.
/// Consensus asks for a restream only after this node has stored the value, so a miss means
/// the undecided table no longer holds it. A read error is the same failure `get_value`
/// returns from this table.
///
/// ## Errors
/// - No block is stored for the height and value id.
/// - The undecided-block store read fails.
/// - The node was asked to restream and has no signing key.
pub async fn handle(
    state: &mut State,
    channels: &mut Channels<ArcContext>,
    height: Height,
    round: Round,
    valid_round: Round,
    value_id: ValueId,
) -> eyre::Result<()> {
    let block = block_ready_to_restream(
        get_block_to_restream(state.store(), height, value_id.block_hash()).await,
        height,
        round,
        valid_round,
    )?;

    let stream_id = state.next_stream_id(block.height, block.round);
    // Only the proposer restreams its own locked block, so it has a signer.
    let signing_provider = state
        .signing_provider()
        .ok_or_else(|| eyre!("asked to restream a proposal, but this node has no signing key"))?;

    spawn_restream(
        channels.network.clone(),
        stream_id,
        signing_provider.clone(),
        block,
    );
    Ok(())
}

/// The stored block, or why the lookup cannot serve the restream.
///
/// A miss and a store read error are both returned. The request names a value
/// this node already stored, and `get_value` treats a read of the same table as fatal.
fn block_ready_to_restream(
    lookup: eyre::Result<Option<ConsensusBlock>>,
    height: Height,
    round: Round,
    valid_round: Round,
) -> eyre::Result<ConsensusBlock> {
    match lookup {
        Ok(Some(block)) => Ok(block),
        Ok(None) => {
            error!(%height, %round, %valid_round, "No block found to restream");
            Err(eyre!(
                "No block found to restream (height={height}, round={round}, valid_round={valid_round})"
            ))
        }
        Err(error) => {
            error!(
                %height, %round, %valid_round,
                "Failed to fetch block for restreaming: {error:#}"
            );
            Err(error).wrap_err_with(|| {
                format!(
                    "Failed to fetch block for restreaming (height={height}, round={round}, valid_round={valid_round})"
                )
            })
        }
    }
}

/// Publish restream parts off the consensus event loop.
///
/// Prepare/publish failures are logged, not returned: a lost restream is
/// recoverable on a later `RestreamProposal` or round change, and a dead
/// network actor surfaces on other sends. Joining the task would stall
/// `go()` again — the stall this path exists to avoid.
fn spawn_restream(
    network: tokio::sync::mpsc::Sender<NetworkMsg<ArcContext>>,
    stream_id: StreamId,
    signing_provider: ArcSigningProvider,
    block: ConsensusBlock,
) {
    tokio::spawn(async move {
        let (height, round) = (block.height, block.round);
        if let Err(e) = restream_proposal(network, stream_id, &signing_provider, &block).await {
            error!(%height, %round, "Failed to restream proposal: {e:#}");
        }
    });
}

pub async fn restream_proposal(
    publish: impl PublishProposalPart,
    stream_id: StreamId,
    signing_provider: &impl SigningProvider<ArcContext>,
    block: &ConsensusBlock,
) -> eyre::Result<()> {
    let (height, round) = (block.height, block.round);

    if block.signature.is_none() {
        // Synced values can be stored without a signature. Refusing to
        // restream them is correct; aborting the consensus task is not.
        error!(
            %height, %round,
            "Refusing to restream block without a signature: \
             restreaming must reuse the block's original signature, never produce a new one"
        );
        return Ok(());
    }

    info!(
        %height, %round,
        "Restreaming proposal, block size: {:?}, payload size: {:?}",
        block.size_bytes(), block.payload_size()
    );

    let prepared = prepare_stream(stream_id, signing_provider, block)
        .await
        .wrap_err_with(|| {
            format!(
                "Failed to prepare proposal parts for restreaming (height={height}, round={round})"
            )
        })?;

    // The guard above returns early without a signature, so nothing is re-signed here
    // and the signer is never asked.
    let (stream_messages, _signature) =
        prepared.expect("a restreamed block carries its signature, so parts are never re-signed");

    stream_proposal(publish, height, round, stream_messages)
        .await
        .wrap_err_with(|| {
            format!("Failed to restream proposal (height={height}, round={round})")
        })?;

    Ok(())
}

async fn get_block_to_restream(
    undecided_blocks: impl UndecidedBlocksRepository,
    height: Height,
    block_hash: BlockHash,
) -> eyre::Result<Option<ConsensusBlock>> {
    undecided_blocks
        .get_by_hash(height, block_hash)
        .await
        .wrap_err_with(|| {
            format!(
                "Failed to fetch block for restreaming \
                 (height={height}, block_hash={block_hash})"
            )
        })
}

#[cfg(test)]
mod tests {
    use crate::proposal_parts::{
        make_proposal_parts, resolve_expected_proposer, validate_proposal_parts,
        MockPublishProposalPart,
    };
    use crate::store::repositories::mocks::MockUndecidedBlocksRepository;
    use arc_consensus_types::payload::ArcPayload;

    use super::*;

    use alloy_rpc_types_engine::ExecutionPayloadV3;
    use arbitrary::Arbitrary;
    use arc_consensus_types::proposer::{ProposerSelector, RoundRobin};
    use arc_consensus_types::{Address, BlockHash, Height, ProposalParts, Validator, ValidatorSet};
    use arc_signer::local::{LocalSigningProvider, PrivateKey};
    use bytes::Bytes;
    use malachitebft_app_channel::app::types::core::Round;
    use malachitebft_core_types::Validity;
    use mockall::predicate::eq;

    fn create_dummy_block(height: Height, round: Round, valid_round: Round) -> ConsensusBlock {
        let mut u = arbitrary::Unstructured::new(&[0u8; 1024]);

        ConsensusBlock {
            height,
            round,
            valid_round,
            proposer: Address::arbitrary(&mut u).unwrap(),
            validity: Validity::Valid,
            execution_payload: ArcPayload::Legacy(ExecutionPayloadV3::arbitrary(&mut u).unwrap()),
            signature: None,
        }
    }

    fn make_validator_set(n: usize) -> (Vec<PrivateKey>, ValidatorSet) {
        let mut rng = rand::thread_rng();
        let keys: Vec<PrivateKey> = (0..n).map(|_| PrivateKey::generate(&mut rng)).collect();
        let validators: Vec<Validator> = keys
            .iter()
            .map(|k| Validator::new(k.public_key(), 1))
            .collect();
        (keys, ValidatorSet::new(validators))
    }

    #[tokio::test]
    async fn get_block_found() {
        let mut mock_repo = MockUndecidedBlocksRepository::new();

        let height = Height::new(10);
        let block_hash = BlockHash::default();

        let original_block = create_dummy_block(height, Round::new(0), Round::Nil);
        let from_repo = original_block.clone();

        mock_repo
            .expect_get_by_hash()
            .with(eq(height), eq(block_hash))
            .times(1)
            .returning(move |_, _| Ok(Some(from_repo.clone())));

        let result = get_block_to_restream(&mock_repo, height, block_hash)
            .await
            .unwrap()
            .expect("block should be found");
        assert_eq!(result, original_block);
    }

    #[tokio::test]
    async fn get_block_not_found() {
        let mut mock_repo = MockUndecidedBlocksRepository::new();

        let height = Height::new(10);
        let block_hash = BlockHash::default();

        mock_repo
            .expect_get_by_hash()
            .with(eq(height), eq(block_hash))
            .times(1)
            .returning(|_, _| Ok(None));

        let result = get_block_to_restream(&mock_repo, height, block_hash).await;

        assert!(result.unwrap().is_none());
    }

    #[test]
    fn found_block_is_ready_to_restream() {
        let block = create_dummy_block(Height::new(10), Round::new(2), Round::Nil);
        let ready = block_ready_to_restream(
            Ok(Some(block.clone())),
            Height::new(10),
            Round::new(1),
            Round::Nil,
        )
        .expect("a stored block is ready to restream");
        assert_eq!(ready, block);
    }

    #[test]
    fn missing_block_is_an_error() {
        let error = block_ready_to_restream(Ok(None), Height::new(10), Round::new(1), Round::Nil)
            .expect_err("a missing block must stop the restream");
        assert!(
            error.to_string().contains("No block found to restream"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn store_read_error_is_returned() {
        let error = block_ready_to_restream(
            Err(eyre!("DB connection failed")),
            Height::new(10),
            Round::new(1),
            Round::Nil,
        )
        .expect_err("a store read error must stop the restream");
        let message = format!("{error:#}");
        assert!(
            message.contains("DB connection failed"),
            "store error must be preserved, got: {message}"
        );
        assert!(
            message.contains("Failed to fetch block for restreaming"),
            "store error must name the restream lookup, got: {message}"
        );
    }

    #[tokio::test]
    async fn get_block_repo_error_propagation() {
        let mut mock_repo = MockUndecidedBlocksRepository::new();
        let height = Height::new(10);

        mock_repo
            .expect_get_by_hash()
            .returning(|_, _| Err(std::io::Error::other("DB connection failed")));

        let result = get_block_to_restream(&mock_repo, height, BlockHash::default()).await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Failed to fetch block"));
    }

    #[tokio::test]
    async fn restream_proposal_happy_path() {
        let mut rng = rand::thread_rng();

        let mut mock = MockPublishProposalPart::new();
        let stream_id = StreamId::new(Bytes::from_static(&[42; 20]));
        let signing_provider = LocalSigningProvider::new(PrivateKey::generate(&mut rng));
        let mut block = create_dummy_block(Height::new(10), Round::new(2), Round::Nil);

        let (_, signature) = make_proposal_parts(&signing_provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        block.signature = Some(signature);

        mock.expect_publish_proposal_part().returning(|_| Ok(()));

        let result = restream_proposal(mock, stream_id, &signing_provider, &block).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn restream_proposal_without_signature_skips_without_failing() {
        let mut rng = rand::thread_rng();

        let mock = MockPublishProposalPart::new();
        let stream_id = StreamId::new(Bytes::from_static(&[42; 20]));
        let signing_provider = LocalSigningProvider::new(PrivateKey::generate(&mut rng));
        let block = create_dummy_block(Height::new(10), Round::new(2), Round::Nil);
        assert!(
            block.signature.is_none(),
            "block must start without a signature"
        );

        let result = restream_proposal(mock, stream_id, &signing_provider, &block).await;

        assert!(
            result.is_ok(),
            "unsigned restream must not abort consensus, got: {result:?}"
        );
    }

    /// Retrieve a stored block via `get_block_to_restream` and verify that proposal
    /// parts regenerated from it validate against the cached signature — i.e., the
    /// read path preserves the block's original signing inputs end-to-end.
    #[tokio::test]
    async fn get_block_to_restream_make_proposal_parts_and_verify() {
        use arbitrary::Unstructured;

        let mut u = Unstructured::new(&[0u8; 512]);
        let payload = ArcPayload::Legacy(ExecutionPayloadV3::arbitrary(&mut u).unwrap());

        let selector = RoundRobin;
        let (keys, validator_set) = make_validator_set(3);
        let height = Height::new(7);
        let round = Round::new(0);

        let round0_proposer = selector.select_proposer(&validator_set, height, round);
        let signing_key = keys
            .iter()
            .find(|k| Address::from_public_key(&k.public_key()) == round0_proposer.address)
            .unwrap();
        let provider = LocalSigningProvider::new(signing_key.clone());

        let mut block = ConsensusBlock {
            height,
            round,
            valid_round: Round::Nil,
            proposer: round0_proposer.address,
            validity: Validity::Valid,
            execution_payload: payload,
            signature: None,
        };

        let (raw_first, first_sig) = make_proposal_parts(&provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        let first_parts = ProposalParts::new(raw_first).unwrap();
        let expected_first = resolve_expected_proposer(&selector, &validator_set, &first_parts);
        assert!(validate_proposal_parts(&first_parts, expected_first));

        block.signature = Some(first_sig);
        let block_hash = block.self_reported_block_hash();
        let stored_block = block.clone();

        let mut mock_repo = MockUndecidedBlocksRepository::new();
        mock_repo
            .expect_get_by_hash()
            .with(eq(height), eq(block_hash))
            .times(1)
            .returning(move |_, _| Ok(Some(stored_block.clone())));

        let block_to_restream = get_block_to_restream(&mock_repo, height, block_hash)
            .await
            .unwrap()
            .expect("get_block_to_restream should return the block");

        assert_eq!(block_to_restream.signature, Some(first_sig));

        let (raw_restream, _) = make_proposal_parts(&provider, &block_to_restream)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        let restream_parts = ProposalParts::new(raw_restream).unwrap();

        let expected_restream =
            resolve_expected_proposer(&selector, &validator_set, &restream_parts);
        assert!(
            validate_proposal_parts(&restream_parts, expected_restream),
            "restreamed proposal parts should verify"
        );
    }

    #[tokio::test]
    async fn spawn_restream_returns_without_waiting_for_the_network() {
        use std::time::Duration;
        use tokio::sync::mpsc;

        let mut rng = rand::thread_rng();
        let signing_provider =
            ArcSigningProvider::Local(LocalSigningProvider::new(PrivateKey::generate(&mut rng)));
        let mut block = create_dummy_block(Height::new(10), Round::new(2), Round::Nil);
        let (_, signature) = make_proposal_parts(&signing_provider, &block)
            .await
            .unwrap()
            .expect("the test signer does not refuse");
        block.signature = Some(signature);

        // Capacity 1: the first part fills the buffer, later sends wait on `rx`.
        let (tx, mut rx) = mpsc::channel(1);
        spawn_restream(
            tx,
            StreamId::new(Bytes::from_static(&[42; 20])),
            signing_provider,
            block,
        );

        let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect(
                "spawned restream should publish; an awaited restream would deadlock on capacity 1",
            )
            .expect("channel open");
        assert!(matches!(first, NetworkMsg::PublishProposalPart(_)));
    }
}

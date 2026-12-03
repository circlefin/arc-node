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

use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use alloy_rpc_types_eth::BlockNumberOrTag;
use arc_eth_engine::engine::{Engine, EthereumAPI};
use bytesize::ByteSize;
use eyre::eyre;
use ssz::Encode;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

use malachitebft_app_channel::app::types::codec::HasEncodedLen;
use malachitebft_app_channel::app::types::sync::RawDecidedValue;
use malachitebft_app_channel::Reply;
use malachitebft_core_types::utils::height::{DisplayRange, HeightRangeExt};
use malachitebft_core_types::{ExtendedCommitCertificate, Height as _, VoteExtensions};

use arc_consensus_types::codec::proto::ProtobufCodec;
use arc_consensus_types::sync::{Response, ValueResponse};
use arc_consensus_types::{ArcContext, Height};

use crate::block::DecidedBlock;
use crate::handlers::history_window::read_history_window;

use crate::state::State;
use crate::store::repositories::{CertificatesRepository, DecidedBlocksRepository};

/// Log a store-read failure, reply with an empty batch, and return `Ok` so the
/// consensus loop stays up.
fn reply_store_read_failure(
    reply: Reply<Vec<RawDecidedValue<ArcContext>>>,
    error: impl std::fmt::Display,
) -> eyre::Result<()> {
    error!("GetDecidedValues: Failed to read history window from the store: {error}");
    let _ = reply.send(Vec::new());
    Ok(())
}

pub async fn handle(
    state: &mut State,
    engine: &Engine,
    range: RangeInclusive<Height>,
    reply: Reply<Vec<RawDecidedValue<ArcContext>>>,
) -> Result<(), eyre::Error> {
    let config = state.config().value_sync;

    if !config.enabled {
        warn!("GetDecidedValues: Sync is disabled in the configuration");
        let _ = reply.send(Vec::new());
        return Ok(());
    }

    let (latest_height, earliest_height) = match read_history_window(state.store()).await {
        Ok(window) => window,
        Err(e) => return reply_store_read_failure(reply, e),
    };

    // The same floor that `GetHistoryMinHeight` advertises, so this node only serves the
    // range it claims to have. Certificates below it may still be stored but are not
    // contiguous with the tip.

    let Some(available_range) = available_range(earliest_height, latest_height) else {
        warn!(
            %earliest_height,
            %latest_height,
            "GetDecidedValues: No contiguous history available yet",
        );
        let _ = reply.send(Vec::new());
        return Ok(());
    };

    let store = state.store().clone();
    let metrics = state.metrics().clone();
    let engine = engine.clone();
    let slots = state.sync_read_slots().clone();

    // Read in a separate task so that the main application loop does not wait for the store or the EL.
    tokio::spawn(async move {
        let read = async {
            let _guard = metrics.start_msg_process_timer("GetDecidedValues");
            get_decided_values(
                range,
                available_range,
                config.batch_size,
                config.max_response_size,
                &store,
                &store,
                engine.eth.as_ref(),
            )
            .await
        };

        serve_decided_values(reply, slots, config.request_timeout, read).await;
    });

    Ok(())
}

/// Wait for a read slot, run `read`, and send the result on `reply`.
///
/// Value sync closes `reply` when it stops waiting for the answer. The read then stops,
/// while it waits for a slot or while it runs, and frees its slot. A read that runs longer
/// than `deadline` also stops and frees its slot, and the reply is dropped.
async fn serve_decided_values<F>(
    mut reply: Reply<Vec<RawDecidedValue<ArcContext>>>,
    slots: Arc<Semaphore>,
    deadline: Duration,
    read: F,
) where
    F: Future<Output = eyre::Result<Vec<RawDecidedValue<ArcContext>>>>,
{
    let _permit = tokio::select! {
        biased;
        () = reply.closed() => {
            debug!("GetDecidedValues: Peer stopped waiting before a read slot was free");
            return;
        }
        permit = slots.acquire_owned() => permit.expect("sync read semaphore is never closed"),
    };

    let result = tokio::select! {
        biased;
        () = reply.closed() => {
            debug!("GetDecidedValues: Peer stopped waiting, stopping the read");
            return;
        }
        result = tokio::time::timeout(deadline, read) => match result {
            Ok(result) => result,
            Err(_) => Err(eyre!("read did not finish within {deadline:?}")),
        },
    };

    match sync_reply_values(result) {
        Some(values) => {
            if reply.send(values).is_err() {
                debug!("GetDecidedValues: Peer stopped waiting before the reply was sent");
            }
        }
        // On a failed read, drop the reply. Value sync then sends the peer an empty response,
        // and the peer counts this request as a failure and asks another peer at once.
        None => drop(reply),
    }
}

/// Values to send a syncing peer, or `None` to drop the reply.
///
/// Value sync answers a dropped reply with an empty response, the same as an empty batch.
/// The peer counts either one as a failed request and asks another peer at once.
fn sync_reply_values<T, E: std::fmt::Debug>(result: Result<Vec<T>, E>) -> Option<Vec<T>> {
    match result {
        Ok(values) => Some(values),
        Err(e) => {
            error!("🔴 GetDecidedValues: Error while getting decided values: {e:?}");
            None
        }
    }
}

async fn get_decided_values(
    requested_range: RangeInclusive<Height>,
    available_range: RangeInclusive<Height>,
    batch_size: usize,
    max_response_size: ByteSize,
    decided_blocks: impl DecidedBlocksRepository,
    certificates: impl CertificatesRepository,
    ethereum_api: impl EthereumAPI,
) -> Result<Vec<RawDecidedValue<ArcContext>>, eyre::Error> {
    let earliest_height = *available_range.start();
    let latest_height = *available_range.end();

    let Some(range) =
        get_clamped_request_range(requested_range, earliest_height, latest_height, batch_size)
    else {
        return Ok(Vec::new()); // Warn logged inside get_clamped_request_range
    };

    let heights = range.clone().iter_heights().collect::<Vec<_>>();
    let decided_blocks =
        get_decided_blocks(&heights, decided_blocks, certificates, ethereum_api).await?;

    let mut values = Vec::with_capacity(range.len());
    let mut total_bytes = ByteSize::b(0);

    for (height, decided_block) in heights.into_iter().zip(decided_blocks) {
        let Some(decided_block) = decided_block else {
            continue;
        };

        let (raw_value, raw_bytes_len) = match get_raw_decided_value(decided_block, height) {
            Ok(result) => result,
            Err(e) => {
                warn!(%height, "Failed to get decided value at height: {e:#}");
                continue;
            }
        };

        // NOTE: This size estimate slightly over-approximates the true wire size.
        // These estimates assume each value is sent in its own SyncResponse message,
        // whereas in practice all values are batched into a single message.
        //
        // For 10 SyncedValues each with 10 signatures, batching all values into
        // one SyncResponse (~10X + 9,990 bytes) is about 90 bytes smaller than sending
        // 10 separate SyncResponses (~10X + 10,080 bytes). In other words, splitting
        // adds ~9 bytes of framing overhead per message (<1% overhead for typical payloads).
        //
        // This over-approximation is acceptable for our purpose of ensuring we are not going
        // over the max response size limit.
        //
        // Moreover, Malachite will perform a very similar over-approximation when checking
        // the response to GetDecidedValues, so this keeps our behavior consistent.
        #[allow(clippy::arithmetic_side_effects)]
        // Equivalent to `total_bytes + raw_bytes_len > max_response_size`,
        // but rearranged so the subtraction cannot overflow (raw_bytes_len <= max_response_size
        // is checked first, and max_response_size.0 - raw_bytes_len.0 is then non-negative).
        if raw_bytes_len > max_response_size
            || total_bytes.as_u64() > max_response_size.as_u64() - raw_bytes_len.as_u64()
        {
            warn!(
                %height, %max_response_size, %raw_bytes_len,
                "GetDecidedValues: Reached max total bytes limit for response, stopping here",
            );

            break;
        }

        #[allow(clippy::arithmetic_side_effects)] // Guarded by the comparison above
        {
            total_bytes += raw_bytes_len;
        }

        values.push(raw_value);
    }

    info!(
        values = %values.len(),
        %total_bytes,
        %max_response_size,
        "GetDecidedValues: Returning decided values"
    );

    Ok(values)
}

async fn get_decided_blocks(
    heights: &[Height],
    decided_blocks: impl DecidedBlocksRepository,
    certificates: impl CertificatesRepository,
    ethereum_api: impl EthereumAPI,
) -> eyre::Result<Vec<Option<DecidedBlock>>> {
    let mut blocks = Vec::with_capacity(heights.len());
    let mut missing = Vec::new();

    for &height in heights {
        let block = match decided_blocks.get(height).await {
            Ok(block) => block,
            Err(e) => {
                warn!(
                    %height,
                    error = %e,
                    "Failed to fetch decided block from CL store, falling back to EL"
                );
                None
            }
        };

        if block.is_none() {
            missing.push((blocks.len(), height));
        }

        blocks.push(block);
    }

    if missing.is_empty() {
        return Ok(blocks);
    }

    let block_numbers = missing
        .iter()
        .map(|(_, height)| BlockNumberOrTag::Number(height.as_u64()))
        .collect::<Vec<_>>();
    let execution_payloads = ethereum_api.get_execution_payloads(&block_numbers).await?;

    for ((index, height), execution_payload) in missing.into_iter().zip(execution_payloads) {
        let Some(execution_payload) = execution_payload else {
            debug!(%height, "No execution payload found at this height from EL, skipping");
            continue;
        };

        let certificate = match certificates.get(height).await {
            Ok(Some(stored)) => stored.certificate,
            Ok(None) => {
                warn!(%height, "No certificate found at height, skipping");
                continue;
            }
            Err(e) => {
                warn!(%height, "Failed to fetch certificate at height: {e}");
                continue;
            }
        };

        // The EL and the store can disagree here; skip the height.
        let decided_block = match DecidedBlock::new(execution_payload, certificate) {
            Ok(decided_block) => decided_block,
            Err(e) => {
                warn!(%height, "EL and CL disagree at height, skipping: {e}");
                continue;
            }
        };

        blocks[index] = Some(decided_block);
    }

    Ok(blocks)
}

fn get_raw_decided_value(
    decided_block: DecidedBlock,
    height: Height,
) -> eyre::Result<(RawDecidedValue<ArcContext>, ByteSize)> {
    let certificate = ExtendedCommitCertificate::from_commit_certificate_and_extensions(
        decided_block.certificate,
        VoteExtensions::default(),
    );

    let raw_value = RawDecidedValue {
        certificate,
        // TODO(PayloadHardfork): Switch on a runtime-activated hardfork flag.
        #[cfg(not(feature = "payload-v1"))]
        value_bytes: decided_block
            .execution_payload
            .try_as_legacy()?
            .as_ssz_bytes()
            .into(),
        #[cfg(feature = "payload-v1")]
        value_bytes: decided_block.execution_payload.as_ssz_bytes().into(),
    };

    let response = Response::ValueResponse(ValueResponse::new(height, vec![raw_value.clone()]));

    let Ok(raw_bytes_len) = ProtobufCodec.encoded_len(&response) else {
        return Err(eyre!(
            "Failed to determine encoded length of value at height {height}"
        ));
    };

    // encoded_len returns usize; on 64-bit targets this fits in u64
    #[allow(clippy::cast_possible_truncation)]
    Ok((raw_value, ByteSize::b(raw_bytes_len as u64)))
}

/// The contiguous certificate history this node can serve, or `None` when the floor sits
/// above the tip — pipeline sync raises it there until the first new height is decided.
fn available_range(
    earliest_height: Height,
    latest_height: Height,
) -> Option<RangeInclusive<Height>> {
    (earliest_height <= latest_height).then_some(earliest_height..=latest_height)
}

fn get_clamped_request_range(
    range: RangeInclusive<Height>,
    earliest_height: Height,
    latest_height: Height,
    batch_size: usize,
) -> Option<RangeInclusive<Height>> {
    assert!(
        earliest_height <= latest_height,
        "Earliest height must always be less than or equal to latest height"
    );
    let mut start = *range.start();
    let mut end = *range.end();

    if end < start {
        warn!(requested_start = %start, requested_end = %end, "GetDecidedValues: Invalid inverted request range");
        return None;
    }

    if end < earliest_height || start > latest_height {
        warn!(
            requested_start = %start,
            requested_end = %end,
            %earliest_height,
            %latest_height,
            "GetDecidedValues: Requested range lies wholly outside available bounds",
        );
        return None;
    }

    if start < earliest_height {
        warn!(
            %earliest_height,
            requested_start = %start,
            "GetDecidedValues: Requested start is before earliest height; clamping",
        );
        start = earliest_height;
    }
    if end > latest_height {
        warn!(
            %latest_height,
            requested_end = %end,
            "GetDecidedValues: Requested end is beyond latest height; clamping",
        );
        end = latest_height;
    }

    debug_assert!(start <= end, "Post-clamp range must satisfy start <= end");

    if batch_size == 0 {
        warn!(
            requested = %DisplayRange(&(start..=end)),
            "GetDecidedValues: Batch size is zero; returning None",
        );
        return None;
    }

    // start <= end guaranteed by clamp logic above; +1 cannot overflow after clamping
    // to real block heights, but we handle it gracefully regardless.
    #[allow(clippy::arithmetic_side_effects)]
    let Some(requested_count) = (end.as_u64() - start.as_u64()).checked_add(1) else {
        warn!("GetDecidedValues: height range count overflow");
        return None;
    };
    // batch_size > 0 checked above; fits in u64 on 64-bit targets
    #[allow(clippy::cast_possible_truncation)]
    if requested_count > batch_size as u64 {
        end = start.increment_by(batch_size.saturating_sub(1) as u64);
        warn!(
            requested = %requested_count,
            max = %batch_size,
            clamped = %DisplayRange(&(start..=end)),
            "GetDecidedValues: Clamping request range to max batch size",
        );
    }

    Some(start..=end)
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address as AlloyAddress, Bloom, Bytes as AlloyBytes, U256};
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    #[cfg(feature = "payload-v1")]
    use arbitrary::{Arbitrary, Unstructured};
    #[cfg(feature = "payload-v1")]
    use arc_consensus_types::header::ArcHeaderFieldsV1;
    use arc_consensus_types::payload::ArcPayload;
    #[cfg(feature = "payload-v1")]
    use arc_consensus_types::payload::{
        ArcPayloadV1, ArcPayloadVersion, EncryptedApsStateRoot, ENCRYPTED_APS_STATE_ROOT_LEN,
    };
    #[cfg(feature = "payload-v1")]
    use arc_consensus_types::Address;
    use arc_consensus_types::{
        BlockHash, CommitCertificate, CommitCertificateType, Round, StoredCommitCertificate,
        ValueId, B256,
    };
    use arc_eth_engine::mocks::MockEthereumAPI;
    use arc_shared::assertions::assert_ok;
    #[cfg(feature = "payload-v1")]
    use ssz::Decode as _;

    use crate::store::repositories::mocks::{
        MockCertificatesRepository, MockDecidedBlocksRepository,
    };

    use super::*;

    #[tokio::test]
    async fn reply_store_read_failure_sends_empty_batch_and_returns_ok() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        reply_store_read_failure(tx, "max_height: disk I/O failed")
            .expect("store read failure must not fail the handler");
        let values = rx.await.expect("reply");
        assert!(values.is_empty());
    }

    #[tokio::test]
    async fn reply_store_read_failure_returns_ok_when_reply_is_dropped() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        reply_store_read_failure(tx, "history_min_height: disk I/O failed")
            .expect("dropped reply is not a handler error");
    }

    const DEADLINE: Duration = Duration::from_secs(10);

    #[tokio::test(start_paused = true)]
    async fn serve_decided_values_limits_concurrent_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        const LIMIT: usize = 2;
        const REQUESTS: usize = 5;

        let slots = Arc::new(Semaphore::new(LIMIT));
        let running = Arc::new(AtomicUsize::new(0));
        let max_running = Arc::new(AtomicUsize::new(0));

        let mut replies = Vec::new();
        for _ in 0..REQUESTS {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let running = running.clone();
            let max_running = max_running.clone();
            let read = async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                max_running.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(Vec::new())
            };
            tokio::spawn(serve_decided_values(tx, slots.clone(), DEADLINE, read));
            replies.push(rx);
        }

        for rx in replies {
            assert!(rx.await.expect("every read answers").is_empty());
        }
        assert_eq!(max_running.load(Ordering::SeqCst), LIMIT);
        assert_eq!(slots.available_permits(), LIMIT);
    }

    #[tokio::test]
    async fn serve_decided_values_stops_read_when_reply_closes() {
        let slots = Arc::new(Semaphore::new(1));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();

        let read = async move {
            let _ = started_tx.send(());
            std::future::pending::<eyre::Result<Vec<RawDecidedValue<ArcContext>>>>().await
        };
        let task = tokio::spawn(serve_decided_values(tx, slots.clone(), DEADLINE, read));

        started_rx.await.expect("read started");
        assert_eq!(slots.available_permits(), 0);

        drop(rx);
        task.await.expect("serve task stops without panicking");
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn serve_decided_values_skips_read_when_reply_closes_while_waiting_for_slot() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let slots = Arc::new(Semaphore::new(1));
        let held = slots.clone().acquire_owned().await.expect("free slot");

        let (tx, rx) = tokio::sync::oneshot::channel();
        let read_ran = Arc::new(AtomicBool::new(false));
        let read = {
            let read_ran = read_ran.clone();
            async move {
                read_ran.store(true, Ordering::SeqCst);
                Ok(Vec::new())
            }
        };
        let task = tokio::spawn(serve_decided_values(tx, slots.clone(), DEADLINE, read));

        drop(rx);
        task.await.expect("serve task stops without panicking");
        assert!(!read_ran.load(Ordering::SeqCst));

        drop(held);
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn serve_decided_values_stops_read_and_frees_slot_after_deadline() {
        let slots = Arc::new(Semaphore::new(1));
        let (tx, rx) = tokio::sync::oneshot::channel();

        let read = std::future::pending::<eyre::Result<Vec<RawDecidedValue<ArcContext>>>>();
        serve_decided_values(tx, slots.clone(), DEADLINE, read).await;

        assert!(
            rx.await.is_err(),
            "a read past its deadline must not answer"
        );
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn serve_decided_values_drops_reply_when_read_fails() {
        let slots = Arc::new(Semaphore::new(1));
        let (tx, rx) = tokio::sync::oneshot::channel();

        serve_decided_values(tx, slots.clone(), DEADLINE, async {
            Err(eyre!("EL unavailable"))
        })
        .await;

        assert!(rx.await.is_err(), "a failed read must not answer");
        assert_eq!(slots.available_permits(), 1);
    }

    // Helper to easily create ranges
    fn h(start: u64, end: u64) -> RangeInclusive<Height> {
        Height::new(start)..=Height::new(end)
    }

    fn test_payload(height: u64) -> ArcPayload {
        ArcPayload::Legacy(ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: ExecutionPayloadV1 {
                    parent_hash: height
                        .checked_sub(1)
                        .map_or(B256::ZERO, |parent| B256::repeat_byte(parent as u8)),
                    fee_recipient: AlloyAddress::ZERO,
                    state_root: B256::ZERO,
                    receipts_root: B256::ZERO,
                    logs_bloom: Bloom::default(),
                    prev_randao: B256::ZERO,
                    block_number: height,
                    gas_limit: 30_000_000,
                    gas_used: 0,
                    timestamp: height,
                    extra_data: AlloyBytes::default(),
                    base_fee_per_gas: U256::from(1u64),
                    block_hash: B256::repeat_byte(height as u8),
                    transactions: vec![],
                },
                withdrawals: vec![],
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        })
    }

    fn test_certificate(height: u64) -> CommitCertificate<ArcContext> {
        CommitCertificate::new(
            Height::new(height),
            Round::new(0),
            ValueId::new(BlockHash::repeat_byte(height as u8)),
            vec![],
        )
    }

    fn test_stored_certificate(height: u64) -> StoredCommitCertificate {
        StoredCommitCertificate {
            certificate: test_certificate(height),
            certificate_type: CommitCertificateType::Minimal,
            proposer: None,
        }
    }

    fn test_decided_block(height: u64) -> DecidedBlock {
        assert_ok!(DecidedBlock::new(
            test_payload(height),
            test_certificate(height)
        ))
    }

    fn value_heights(values: &[RawDecidedValue<ArcContext>]) -> Vec<u64> {
        values
            .iter()
            .map(|value| value.certificate.height.as_u64())
            .collect()
    }

    #[tokio::test]
    async fn full_cache_hits_do_not_query_the_execution_layer() {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_get()
            .times(3)
            .returning(|height| Ok(Some(test_decided_block(height.as_u64()))));

        let mut certificates = MockCertificatesRepository::new();
        certificates.expect_get().times(0);

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api.expect_get_execution_payloads().times(0);

        let values = get_decided_values(
            h(10, 12),
            h(10, 12),
            3,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap();

        assert_eq!(value_heights(&values), vec![10, 11, 12]);
    }

    #[tokio::test]
    async fn full_cache_misses_use_one_execution_layer_batch() {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_get().times(3).returning(|_| Ok(None));

        let mut certificates = MockCertificatesRepository::new();
        certificates
            .expect_get()
            .times(3)
            .returning(|height| Ok(Some(test_stored_certificate(height.as_u64()))));

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .times(1)
            .return_once(|block_numbers| {
                assert_eq!(
                    block_numbers,
                    [
                        BlockNumberOrTag::Number(10),
                        BlockNumberOrTag::Number(11),
                        BlockNumberOrTag::Number(12),
                    ]
                );
                Ok(vec![
                    Some(test_payload(10)),
                    Some(test_payload(11)),
                    Some(test_payload(12)),
                ])
            });

        let values = get_decided_values(
            h(10, 12),
            h(10, 12),
            3,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap();

        assert_eq!(value_heights(&values), vec![10, 11, 12]);
    }

    #[tokio::test]
    async fn mixed_cache_results_preserve_height_order() {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_get()
            .times(3)
            .returning(|height| match height.as_u64() {
                10 | 12 => Ok(Some(test_decided_block(height.as_u64()))),
                11 => Ok(None),
                _ => unreachable!(),
            });

        let mut certificates = MockCertificatesRepository::new();
        certificates.expect_get().times(1).return_once(|height| {
            assert_eq!(height, Height::new(11));
            Ok(Some(test_stored_certificate(11)))
        });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .times(1)
            .return_once(|block_numbers| {
                assert_eq!(block_numbers, [BlockNumberOrTag::Number(11)]);
                Ok(vec![Some(test_payload(11))])
            });

        let values = get_decided_values(
            h(10, 12),
            h(10, 12),
            3,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap();

        assert_eq!(value_heights(&values), vec![10, 11, 12]);
    }

    #[tokio::test]
    async fn unavailable_fallback_payloads_are_skipped() {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_get().times(3).returning(|_| Ok(None));

        let mut certificates = MockCertificatesRepository::new();
        certificates
            .expect_get()
            .times(2)
            .returning(|height| Ok(Some(test_stored_certificate(height.as_u64()))));

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .times(1)
            .return_once(|_| Ok(vec![Some(test_payload(10)), None, Some(test_payload(12))]));

        let values = get_decided_values(
            h(10, 12),
            h(10, 12),
            3,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap();

        assert_eq!(value_heights(&values), vec![10, 12]);
    }

    /// The available range is computed before the read starts. A prune during the read removes
    /// certificates that the read still needs. The read skips those heights and does not fail.
    ///
    /// Value sync forwards only the values that follow on from the requested start height, with
    /// no gap. If the prune removed the start height, the peer receives an empty response. If it
    /// left a gap after the start height, the peer receives the values before the gap. In both
    /// cases, the peer asks again for the remaining heights.
    #[tokio::test]
    async fn heights_pruned_during_read_are_skipped() {
        let pruned = Height::new(11);

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_get().times(5).returning(|_| Ok(None));

        let mut certificates = MockCertificatesRepository::new();
        certificates.expect_get().times(5).returning(move |height| {
            Ok((height > pruned).then(|| test_stored_certificate(height.as_u64())))
        });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .times(1)
            .return_once(|_| Ok((10..=14).map(|height| Some(test_payload(height))).collect()));

        let values = get_decided_values(
            h(10, 14),
            h(10, 14),
            5,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .expect("pruned heights do not fail the read");

        assert_eq!(value_heights(&values), vec![12, 13, 14]);
    }

    #[tokio::test]
    async fn execution_layer_batch_errors_are_returned() {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_get().return_once(|_| Ok(None));

        let mut certificates = MockCertificatesRepository::new();
        certificates.expect_get().times(0);

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .return_once(|_| Err(eyre!("fallback failed")));

        let error = get_decided_values(
            h(10, 10),
            h(10, 10),
            1,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("fallback failed"));
    }

    #[tokio::test]
    async fn cache_errors_fall_back_without_dropping_other_values() {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_get()
            .times(3)
            .returning(|height| match height.as_u64() {
                10 | 12 => Ok(Some(test_decided_block(height.as_u64()))),
                11 => Err(std::io::Error::other("cache read failed")),
                _ => unreachable!(),
            });

        let mut certificates = MockCertificatesRepository::new();
        certificates.expect_get().times(1).return_once(|height| {
            assert_eq!(height, Height::new(11));
            Ok(Some(test_stored_certificate(11)))
        });

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .times(1)
            .return_once(|block_numbers| {
                assert_eq!(block_numbers, [BlockNumberOrTag::Number(11)]);
                Ok(vec![Some(test_payload(11))])
            });

        let values = get_decided_values(
            h(10, 12),
            h(10, 12),
            3,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap();

        assert_eq!(value_heights(&values), vec![10, 11, 12]);
    }

    #[tokio::test]
    async fn response_limit_applies_across_cached_and_fallback_values() {
        let (_, first_value_size) =
            get_raw_decided_value(test_decided_block(10), Height::new(10)).unwrap();

        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks
            .expect_get()
            .times(2)
            .returning(|height| match height.as_u64() {
                10 => Ok(Some(test_decided_block(10))),
                11 => Ok(None),
                _ => unreachable!(),
            });

        let mut certificates = MockCertificatesRepository::new();
        certificates
            .expect_get()
            .return_once(|_| Ok(Some(test_stored_certificate(11))));

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .return_once(|_| Ok(vec![Some(test_payload(11))]));

        let values = get_decided_values(
            h(10, 11),
            h(10, 11),
            2,
            first_value_size,
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap();

        assert_eq!(value_heights(&values), vec![10]);
    }

    #[test]
    fn sync_reply_values_sends_successful_batches_including_empty() {
        assert_eq!(
            sync_reply_values(Ok::<_, &str>(vec![1, 2])),
            Some(vec![1, 2])
        );
        assert_eq!(sync_reply_values(Ok::<Vec<u8>, &str>(vec![])), Some(vec![]));
    }

    #[test]
    fn sync_reply_values_drops_failed_fetches() {
        assert_eq!(sync_reply_values(Err::<Vec<u8>, _>("el unavailable")), None);
    }

    #[tokio::test]
    async fn fallback_payloads_that_disagree_with_the_certificate_are_skipped() {
        let mut decided_blocks = MockDecidedBlocksRepository::new();
        decided_blocks.expect_get().times(3).returning(|_| Ok(None));

        let mut certificates = MockCertificatesRepository::new();
        certificates
            .expect_get()
            .times(3)
            .returning(|height| Ok(Some(test_stored_certificate(height.as_u64()))));

        let mut ethereum_api = MockEthereumAPI::new();
        ethereum_api
            .expect_get_execution_payloads()
            .times(1)
            .return_once(|_| {
                // The EL reports height 12's payload where the CL certificate expects height 11.
                Ok(vec![
                    Some(test_payload(10)),
                    Some(test_payload(12)),
                    Some(test_payload(12)),
                ])
            });

        let values = get_decided_values(
            h(10, 12),
            h(10, 12),
            3,
            ByteSize::mib(16),
            decided_blocks,
            certificates,
            ethereum_api,
        )
        .await
        .unwrap();

        assert_eq!(value_heights(&values), vec![10, 12]);
    }

    /// A V1 decided payload at `height`, keeping whatever self-reported hash the arbitrary
    /// decode produced.
    #[cfg(feature = "payload-v1")]
    fn v1_payload_at(height: Height) -> ArcPayload {
        let mut u = Unstructured::new(&[0xab; 1024]);
        let mut inner = ExecutionPayloadV3::arbitrary(&mut u).unwrap();
        inner.payload_inner.payload_inner.block_number = height.as_u64();
        ArcPayload::V1(ArcPayloadV1::new(
            inner,
            ArcHeaderFieldsV1 {
                height: height.as_u64(),
                fork_id: 5,
                timestamp_nanos: 1_700_000_123_000_000_000,
                proposer: Address::new([0x3c; 20]),
                encrypted_aps_state_root: EncryptedApsStateRoot::new(
                    [0x2b; ENCRYPTED_APS_STATE_ROOT_LEN],
                ),
                next_block_validator_set_hash: B256::repeat_byte(0x99),
            },
        ))
    }

    /// The consensus DB stores either variant, so this handler must serve a V1 height rather than
    /// error on it.
    #[cfg(feature = "payload-v1")]
    #[test]
    fn get_raw_decided_value_serves_a_v1_payload_version_first() {
        let height = Height::new(7);
        let payload = v1_payload_at(height);
        let block_hash = payload.block_hash();

        let certificate =
            CommitCertificate::new(height, Round::new(0), ValueId::new(block_hash), vec![]);
        let decided_block = assert_ok!(DecidedBlock::new(payload.clone(), certificate));

        let (raw_value, _len) = assert_ok!(get_raw_decided_value(decided_block, height));

        assert_eq!(
            raw_value.value_bytes.first(),
            Some(&ArcPayloadVersion::V1.as_byte())
        );
        assert_eq!(
            assert_ok!(ArcPayload::from_ssz_bytes(&raw_value.value_bytes)),
            payload
        );
    }

    #[test]
    fn test_available_range_spans_floor_to_tip() {
        assert_eq!(
            available_range(Height::new(50), Height::new(100)),
            Some(h(50, 100))
        );
        assert_eq!(
            available_range(Height::new(100), Height::new(100)),
            Some(h(100, 100))
        );
    }

    #[test]
    fn test_available_range_is_none_when_floor_exceeds_tip() {
        assert_eq!(available_range(Height::new(101), Height::new(5)), None);
    }

    #[test]
    fn test_returns_range_unchanged_when_within_limits() {
        let range = h(10, 14);
        let batch_size = 10;
        let earliest = Height::new(5);
        let latest = Height::new(20);

        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, range);
    }

    #[test]
    fn test_clamps_when_range_exceeds_batch_size() {
        let range = h(10, 25); // 16 items total
        let batch_size = 10;
        let earliest = Height::new(5);
        let latest = Height::new(50);

        let result = get_clamped_request_range(range, earliest, latest, batch_size).unwrap();
        let expected = h(10, 19); // 10 total values: 10..=19

        assert_eq!(result, expected);
    }

    #[test]
    fn test_clamps_when_end_exceeds_latest_height() {
        let range = h(10, 25);
        let batch_size = 20;
        let earliest = Height::new(5);
        let latest = Height::new(15);

        let result = get_clamped_request_range(range, earliest, latest, batch_size).unwrap();
        let expected = h(10, 15);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_clamps_for_both_batch_and_latest_height() {
        let range = h(10, 50);
        let batch_size = 10;
        let earliest = Height::new(5);
        let latest = Height::new(15);

        let result = get_clamped_request_range(range, earliest, latest, batch_size).unwrap();
        // First clamp: 10..=19 (batch)
        // Then clamp again: 10..=15 (latest)
        let expected = h(10, 15);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_handles_range_equal_to_latest_height() {
        let range = h(10, 20);
        let batch_size = 15;
        let earliest = Height::new(5);
        let latest = Height::new(20);

        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, range);
    }

    #[test]
    fn test_handles_singleton_range() {
        // When start == end, still valid range
        let range = h(5, 5);
        let batch_size = 10;
        let earliest = Height::new(1);
        let latest = Height::new(100);

        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, range);
    }

    #[test]
    fn test_handles_zero_batch_size_is_none() {
        let range = h(10, 20);
        let batch_size = 0;
        let earliest = Height::new(5);
        let latest = Height::new(50);

        let res = get_clamped_request_range(range, earliest, latest, batch_size);
        assert!(res.is_none());
    }

    #[test]
    fn test_clamps_request_range_within_bounds() {
        let range = h(1, 10);
        let earliest = Height::new(1);
        let latest = Height::new(20);
        let batch_size = 100;
        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, range);
    }

    #[test]
    fn test_clamp_request_range_end_beyond_tip() {
        let range = h(5, 15);
        let earliest = Height::new(1);
        let latest = Height::new(10);
        let batch_size = 100;
        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, h(5, 10));
    }

    #[test]
    fn test_clamp_request_range_start_and_end_at_tip() {
        let range = h(10, 10);
        let earliest = Height::new(1);
        let latest = Height::new(10);
        let batch_size = 100;
        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, range);
    }

    #[test]
    fn test_clamp_request_range_start_above_tip() {
        let range = h(15, 20);
        let earliest = Height::new(1);
        let latest = Height::new(10);
        let batch_size = 10;
        let res = get_clamped_request_range(range.clone(), earliest, latest, batch_size);
        assert!(res.is_none());
    }

    #[test]
    fn test_inverted_above_bounds_is_none() {
        let range = h(20, 10);
        let earliest = Height::new(3);
        let latest = Height::new(8);
        let batch_size = 20;
        let res = get_clamped_request_range(range, earliest, latest, batch_size);
        assert!(res.is_none());
    }

    #[test]
    fn test_inverted_below_bounds_is_none() {
        let range = h(20, 19);
        let earliest = Height::new(40);
        let latest = Height::new(80);
        let batch_size = 10;
        let res = get_clamped_request_range(range, earliest, latest, batch_size);
        assert!(res.is_none());
    }

    #[test]
    fn test_inverted_within_bounds_is_none() {
        let range = h(20, 19);
        let earliest = Height::new(5);
        let latest = Height::new(50);
        let batch_size = 10;
        let res = get_clamped_request_range(range, earliest, latest, batch_size);
        assert!(res.is_none());
    }

    #[test]
    fn test_entirely_below_bounds_is_none() {
        let range = h(1, 2);
        let earliest = Height::new(5);
        let latest = Height::new(50);
        let batch_size = 10;
        let res = get_clamped_request_range(range, earliest, latest, batch_size);
        assert!(res.is_none());
    }

    #[test]
    fn test_entirely_above_bounds_is_none() {
        let range = h(60, 65);
        let earliest = Height::new(5);
        let latest = Height::new(50);
        let batch_size = 10;
        let res = get_clamped_request_range(range, earliest, latest, batch_size);
        assert!(res.is_none());
    }

    #[test]
    fn test_batch_cap_near_latest() {
        let range = h(95, 120);
        let earliest = Height::new(50);
        let latest = Height::new(100);
        let batch_size = 10;
        let result = get_clamped_request_range(range, earliest, latest, batch_size).unwrap();
        assert_eq!(result, h(95, 100));
    }

    #[test]
    fn test_bounds_first_then_batch() {
        let range = h(1, 100);
        let earliest = Height::new(20);
        let latest = Height::new(200);
        let batch_size = 5;
        let result = get_clamped_request_range(range, earliest, latest, batch_size).unwrap();
        assert_eq!(result, h(20, 24));
    }

    #[test]
    fn test_exact_batch_size_no_change() {
        let range = h(10, 19);
        let earliest = Height::new(1);
        let latest = Height::new(100);
        let batch_size = 10;
        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, range);
    }

    #[test]
    fn test_exact_limits() {
        let range = h(20, 29);
        let earliest = Height::new(20);
        let latest = Height::new(29);
        let batch_size = 10;
        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, range);
    }

    #[test]
    fn test_off_by_1() {
        let range = h(19, 29);
        let earliest = Height::new(20);
        let latest = Height::new(28);
        let batch_size = 8;
        let result =
            get_clamped_request_range(range.clone(), earliest, latest, batch_size).unwrap();
        assert_eq!(result, h(20, 27));
    }
}

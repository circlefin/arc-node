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

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashSet};
use std::mem::size_of;
use std::time::{Duration, Instant};

use bytes::Bytes;
use schnellru::{ByLength, LruMap};
use tracing::{debug, warn};

use arc_consensus_types::{Height, ProposalPart, ProposalParts, ProposalPartsError, Round};
use malachitebft_app_channel::app::streaming::{Sequence, StreamId, StreamMessage};
use malachitebft_app_channel::app::types::PeerId;
use malachitebft_core_types::Height as _;

/// Maximum number of messages allowed per stream
///
/// Maximum block size
/// = MAX_MESSAGES_PER_STREAM * CHUNK_SIZE
/// = 128 * 128 KiB = 16 MiB
const MAX_MESSAGES_PER_STREAM: usize = 128;

/// Maximum number of concurrent streams allowed per peer.
///
/// A proposer needs ~2 streams per round (one for the proposal, one potential
/// retry). A value of 4 gives headroom for a couple of in-flight rounds while
/// keeping the per-peer memory footprint bounded:
///
/// = MAX_STREAMS_PER_PEER * MAX_MESSAGES_PER_STREAM * CHUNK_SIZE
/// = 4 * 128 * 128 KiB = 64 MiB
const MAX_STREAMS_PER_PEER: usize = 4;

/// Size of chunks in which proposal data is split for streaming
pub(crate) const CHUNK_SIZE: usize = 128 * 1024;

/// Maximum age for a stream before it's evicted
const MAX_STREAM_AGE: Duration = Duration::from_secs(60);

/// Maximum number of closed stream keys tracked in the LRU cache.
///
/// A key is closed either because its stream was evicted (stale height,
/// oversized chunk, message-limit breach, age/global eviction) or because it
/// completed and the assembled proposal reached a terminal disposition (stored,
/// ignored as past-height, or rejected). Closed keys are dropped at the front
/// of [`PartStreamsMap::insert`] so resurfaced duplicates cannot reopen a slot.
///
/// At sub-second finality this bound covers a wide recent window; anything
/// resurfacing older than that is almost certainly from a past height and is
/// caught by the staleness check (if it carries an `Init`) or the age timer.
const MAX_CLOSED_STREAMS: usize = 10_000;

/// Stream IDs are exactly 16 bytes: u64 height + u32 round + u32 nonce.
pub(crate) const STREAM_ID_LEN: usize = size_of::<u64>() + size_of::<u32>() + size_of::<u32>();

/// Compute the global stream cap for a given validator set size.
///
/// Sized as `MAX_STREAMS_PER_PEER * num_validators` so every validator can fill
/// its per-peer quota without triggering global eviction. Floored at
/// [`MAX_STREAMS_PER_PEER`] so the cap is non-zero before the validator set is
/// configured at startup (when `num_validators` is still 0).
fn max_total_streams(num_validators: usize) -> usize {
    MAX_STREAMS_PER_PEER
        .saturating_mul(num_validators)
        .max(MAX_STREAMS_PER_PEER)
}

/// Returns `true` when `sequence` is a valid Fin sequence, i.e. it can be
/// safely cast to `usize` and `sequence + 1 <= MAX_MESSAGES_PER_STREAM`.
fn is_valid_fin_sequence(sequence: Sequence) -> bool {
    usize::try_from(sequence).is_ok_and(|s| s < MAX_MESSAGES_PER_STREAM)
}

/// Outcome of [`PartStreamsMap::insert`].
#[derive(Debug)]
pub enum InsertResult {
    /// The stream is complete; contains the assembled proposal parts.
    Complete(ProposalParts),
    /// The message was accepted (or silently dropped) but the stream is not yet complete.
    Pending,
    /// The message is outside the pending-proposal window and was dropped.
    ///
    /// That is a height below the current one, or above [`max_future_height`].
    /// Distinct from [`Pending`](InsertResult::Pending) so callers treat it as
    /// benign gossip rather than an in-progress stream, and never as peer
    /// misbehaviour. Parts above the window are also counted as
    /// [`StreamLimitReason::BeyondWindow`]. The key is left open.
    Stale,
    /// The message was rejected due to peer misbehaviour.
    Invalid(InsertError),
}

/// Why a proposal-part stream hit a limit.
///
/// [`StreamLimitReason::BeyondWindow`] counts parts. The other reasons count
/// evicted streams.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum StreamLimitReason {
    /// Oldest stream of a delivering peer evicted to admit a new one.
    PerPeerEvict,
    /// Oldest stream of the busiest peer evicted for the global cap.
    GlobalEvict,
    /// Stream removed for exceeding [`MAX_STREAM_AGE`].
    AgeEvict,
    /// Part dropped because its stream's height was above the pending window.
    BeyondWindow,
}

impl StreamLimitReason {
    pub const ALL: [Self; 4] = [
        Self::PerPeerEvict,
        Self::GlobalEvict,
        Self::AgeEvict,
        Self::BeyondWindow,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerPeerEvict => "per_peer_evict",
            Self::GlobalEvict => "global_evict",
            Self::AgeEvict => "age_evict",
            Self::BeyondWindow => "beyond_window",
        }
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|reason| *reason == self)
            .expect("every stream limit reason is listed in ALL")
    }
}

/// Counts of stream-limit events since the last [`PartStreamsMap::take_events`].
///
/// Kept outside Prometheus so [`PartStreamsMap`] stays free of metric types;
/// the receive handler drains these into labelled counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamLimitEvents {
    counts: [u64; 4],
}

impl StreamLimitEvents {
    fn bump(&mut self, reason: StreamLimitReason) {
        let slot = &mut self.counts[reason.index()];
        *slot = slot.saturating_add(1);
    }

    /// Count recorded for `reason` since the last drain.
    pub fn count(self, reason: StreamLimitReason) -> u64 {
        self.counts[reason.index()]
    }
}

/// Highest height still inside the pending-proposal window.
///
/// `max_pending_proposals` is at least 1. The window is
/// `current_height` through `current_height + max_pending_proposals - 1`.
pub(crate) fn max_future_height(current_height: Height, max_pending_proposals: usize) -> Height {
    let ahead = max_pending_proposals
        .checked_sub(1)
        .expect("max_pending_proposals must be greater than 0");
    let ahead = u64::try_from(ahead).expect("max_pending_proposals fits in u64");
    current_height.increment_by(ahead)
}

/// Reason a stream message was rejected by [`PartStreamsMap::insert`].
#[derive(Debug)]
pub enum InsertError {
    /// The stream_id is not exactly [`STREAM_ID_LEN`] bytes.
    InvalidStreamIdLength { actual: usize, expected: usize },
    /// The stream's height disagrees with the proposal Init payload height.
    StreamIdHeightMismatch {
        stream_height: Height,
        init_height: Height,
    },
    /// A completed stream failed final assembly into [`ProposalParts`].
    AssemblyFailed(ProposalPartsError),
}

impl std::fmt::Display for InsertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InsertError::InvalidStreamIdLength { actual, expected } => {
                write!(
                    f,
                    "invalid stream_id length: {actual} bytes (expected {expected})"
                )
            }
            InsertError::StreamIdHeightMismatch {
                stream_height,
                init_height,
            } => {
                write!(
                    f,
                    "stream's height {stream_height} does not match Init height {init_height}"
                )
            }
            InsertError::AssemblyFailed(err) => {
                write!(f, "failed to assemble proposal parts: {err}")
            }
        }
    }
}

/// Build a new stream ID for the given height, round, and nonce.
pub(crate) fn new_stream_id(height: Height, round: Round, nonce: u32) -> StreamId {
    let mut bytes = [0u8; STREAM_ID_LEN];
    bytes[..8].copy_from_slice(&height.as_u64().to_be_bytes());
    bytes[8..12].copy_from_slice(
        &round
            .as_u32()
            .expect("expected non-Nil round")
            .to_be_bytes(),
    );
    bytes[12..16].copy_from_slice(&nonce.to_be_bytes());
    StreamId::new(Bytes::copy_from_slice(&bytes))
}

/// Extension trait for reading the structured fields encoded in a proposal-part
/// [`StreamId`] by [`new_stream_id`].
trait StreamIdExt {
    /// The height encoded in the leading 8 bytes, or `None` if the id is shorter.
    fn height(&self) -> Option<Height>;
}

impl StreamIdExt for StreamId {
    fn height(&self) -> Option<Height> {
        let bytes = self.to_bytes();
        let raw: [u8; size_of::<u64>()] = bytes.get(..size_of::<u64>())?.try_into().ok()?;
        Some(Height::new(u64::from_be_bytes(raw)))
    }
}

struct MinSeq<T>(StreamMessage<T>);

impl<T> PartialEq for MinSeq<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.sequence == other.0.sequence
    }
}

impl<T> Eq for MinSeq<T> {}

impl<T> Ord for MinSeq<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.sequence.cmp(&self.0.sequence)
    }
}

impl<T> PartialOrd for MinSeq<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct MinHeap<T>(BinaryHeap<MinSeq<T>>);

impl<T> Default for MinHeap<T> {
    fn default() -> Self {
        Self(BinaryHeap::new())
    }
}

impl<T> MinHeap<T> {
    fn push(&mut self, msg: StreamMessage<T>) {
        self.0.push(MinSeq(msg));
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn drain(&mut self) -> Vec<T> {
        let mut vec = Vec::with_capacity(self.0.len());
        while let Some(MinSeq(msg)) = self.0.pop() {
            if let Some(data) = msg.content.into_data() {
                vec.push(data);
            }
        }
        vec
    }
}

struct StreamState {
    /// Delivering peer charged for this stream's resource usage.
    charged_to: PeerId,
    buffer: MinHeap<ProposalPart>,
    seen_sequences: HashSet<Sequence>,
    expected_messages: usize,
    message_count: usize,
    height: Option<Height>,
    fin_received: bool,
    is_complete: bool,
    created_at: Instant,
}

enum StreamInsertResult {
    Duplicate,
    Incomplete(Option<Height>),
    ExceededMaxMessages,
    InvalidFinSequence(u64),
    ExceededMaxChunkSize(usize),
    Complete(Vec<ProposalPart>),
}

impl StreamState {
    fn new(charged_to: PeerId) -> Self {
        Self {
            charged_to,
            buffer: MinHeap::default(),
            seen_sequences: HashSet::default(),
            expected_messages: 0,
            message_count: 0,
            height: None,
            fin_received: false,
            is_complete: false,
            created_at: Instant::now(),
        }
    }

    fn insert(&mut self, msg: StreamMessage<ProposalPart>) -> StreamInsertResult {
        // Reject oversized Data chunks before recording the sequence as seen
        if let Some(ProposalPart::Data(data)) = msg.content.as_data() {
            if data.bytes.len() > CHUNK_SIZE {
                return StreamInsertResult::ExceededMaxChunkSize(data.bytes.len());
            }
        }

        if msg.is_fin() && !is_valid_fin_sequence(msg.sequence) {
            return StreamInsertResult::InvalidFinSequence(msg.sequence);
        }

        if !self.seen_sequences.insert(msg.sequence) {
            // We have already seen a message with this sequence number, ignore it.
            return StreamInsertResult::Duplicate;
        }

        // Check if we've exceeded the maximum number of messages per stream
        if self.message_count >= MAX_MESSAGES_PER_STREAM {
            return StreamInsertResult::ExceededMaxMessages;
        }

        // Increment message count
        // Bounded by MAX_MESSAGES_PER_STREAM check above
        #[allow(clippy::arithmetic_side_effects)]
        {
            self.message_count += 1;
        }

        // This is the `Init` message.
        if let Some(init) = msg.content.as_data().and_then(|part| part.as_init()) {
            self.height = Some(init.height);
        }

        // This is the `Fin` message.
        if msg.is_fin() {
            self.fin_received = true;

            // If we have received the fin message, we can determine when we will be done.
            // We are done if we have already received all messages from 0 to fin.sequence,
            // included. That is to say, if we have received `fin.sequence + 1` messages.
            // `is_valid_fin_sequence` rejected sequences >= MAX_MESSAGES_PER_STREAM,
            // so the cast and +1 cannot truncate or overflow.
            #[allow(clippy::cast_possible_truncation, clippy::arithmetic_side_effects)]
            {
                self.expected_messages = msg.sequence as usize + 1;
            }
        }

        // Add the message to the buffer.
        self.buffer.push(msg);

        // Check if we are done, ie. we have received Init, Fin, and all messages in between.
        self.is_complete = self.height.is_some()
            && self.fin_received
            && self.buffer.len() == self.expected_messages;

        // Otherwise, abort early.
        if !self.is_complete {
            return StreamInsertResult::Incomplete(self.height);
        }

        // We are complete, drain the buffer and assemble the proposal parts.
        let parts = self.buffer.drain();

        // NOTE: The order of the parts is guaranteed by the MinHeap
        StreamInsertResult::Complete(parts)
    }
}

/// Map to track active proposal part streams from authenticated publishers.
///
/// Enforces the following limits:
/// - [`MAX_STREAMS_PER_PEER`] streams charged to each delivering peer
/// - [`MAX_MESSAGES_PER_STREAM`] messages per stream
/// - [`CHUNK_SIZE`] per data chunk
/// - `max_total_streams` total concurrent streams (= `MAX_STREAMS_PER_PEER * num_validators`)
/// - Stream_id heights in `[current_height, max_future_height(current_height, max_pending_proposals)]`
/// - Evict streams older than [`MAX_STREAM_AGE`]
/// - Immediately evict streams that exceed message or size limits
/// - Immediately evict streams from previous heights
/// - Drop messages for closed keys (evicted streams, or completed streams whose
///   proposal reached a terminal disposition) so duplicates cannot reopen a slot
///
/// Worst-case memory at full saturation:
/// = max_total_streams * MAX_MESSAGES_PER_STREAM * CHUNK_SIZE
/// = (MAX_STREAMS_PER_PEER * num_validators) * 128 * 128 KiB
/// = 64 MiB * num_validators
pub struct PartStreamsMap {
    current_height: Height,
    /// Pending-proposal cap. Streams are admitted through
    /// [`max_future_height`]`(current_height, max_pending_proposals)`.
    max_pending_proposals: usize,
    /// `MAX_STREAMS_PER_PEER * num_validators`, floored at
    /// [`MAX_STREAMS_PER_PEER`] during the pre-validator-set startup window.
    max_total_streams: usize,
    /// Active streams keyed by the authenticated publisher and stream ID.
    streams: BTreeMap<(PeerId, StreamId), StreamState>,
    /// Keys that are terminal — evicted streams, or completed streams whose
    /// proposal was stored, ignored, or rejected. Bounded by
    /// [`MAX_CLOSED_STREAMS`]; the oldest entry is dropped when full.
    closed_keys: LruMap<(PeerId, StreamId), ()>,
    last_eviction: Instant,
    events: StreamLimitEvents,
}

impl PartStreamsMap {
    /// Create a new empty PartStreamsMap.
    ///
    /// `num_validators` sets the global stream cap to
    /// `MAX_STREAMS_PER_PEER * num_validators`.
    ///
    /// `max_pending_proposals` is the pending-proposal cap (at least 1).
    /// Streams are admitted through [`max_future_height`].
    pub fn new(
        current_height: Height,
        num_validators: usize,
        max_pending_proposals: usize,
    ) -> Self {
        Self {
            streams: BTreeMap::new(),
            last_eviction: Instant::now(),
            // MAX_CLOSED_STREAMS (10_000) fits in u32
            #[allow(clippy::cast_possible_truncation)]
            closed_keys: LruMap::new(ByLength::new(MAX_CLOSED_STREAMS as u32)),
            current_height,
            max_pending_proposals,
            max_total_streams: max_total_streams(num_validators),
            events: StreamLimitEvents::default(),
        }
    }

    /// Highest stream's height still inside the pending-proposal window.
    fn max_allowed_height(&self) -> Height {
        max_future_height(self.current_height, self.max_pending_proposals)
    }

    /// Drain stream-limit event counts since the previous drain.
    pub fn take_events(&mut self) -> StreamLimitEvents {
        std::mem::take(&mut self.events)
    }

    /// Update the current height, purging tracked streams below it so they stop
    /// consuming per-peer budget before the age sweep would reach them.
    /// Height comes from the stream_id (see [`new_stream_id`]); lone non-Init
    /// streams carry no payload height. Purged streams are not added to
    /// `closed_keys`: the up-front height check in [`insert`](Self::insert) is
    /// idempotent and prevents re-creation. Heights above the pending window
    /// are refused in `insert` and never occupy a slot.
    pub fn set_current_height(&mut self, height: Height) {
        self.current_height = height;
        self.remove_stale_streams();
    }

    /// Remove streams whose height is below the current height.
    fn remove_stale_streams(&mut self) {
        let min_height = self.current_height;
        self.streams
            .retain(|(_, stream_id), _| stream_id.height().is_some_and(|h| h >= min_height));
    }

    /// Update the global stream cap after a validator set change.
    ///
    /// If the new cap is below the current stream count, evict from the busiest
    /// peer until the invariant `streams.len() <= max_total_streams` holds
    /// again.
    pub fn set_num_validators(&mut self, num_validators: usize) {
        self.max_total_streams = max_total_streams(num_validators);
        while self.streams.len() > self.max_total_streams {
            self.evict_oldest_stream();
        }
    }

    /// Insert a new proposal part message into the map.
    ///
    /// ## Parameters
    /// - `from`: The peer that delivered the message, used for resource accounting
    /// - `published_by`: The authenticated publisher, used to group relayed parts
    /// - `msg`: The stream message containing the proposal part
    ///
    /// ## Returns
    /// - [`InsertResult::Complete`] if the stream is complete after insertion
    /// - [`InsertResult::Pending`] if the message was accepted but the stream is not
    ///   yet complete, or was silently rejected (duplicate, closed key)
    /// - [`InsertResult::Stale`] if the stream's height is outside the
    ///   pending-proposal window
    /// - [`InsertResult::Invalid`] if the message was rejected due to misbehaviour
    pub fn insert(
        &mut self,
        from: PeerId,
        published_by: Option<PeerId>,
        msg: StreamMessage<ProposalPart>,
    ) -> InsertResult {
        let publisher = published_by.unwrap_or(from);
        let stream_id = msg.stream_id.clone();
        let key = (publisher, stream_id.clone());
        let actual = stream_id.to_bytes().len();
        if actual != STREAM_ID_LEN {
            self.streams.remove(&key);
            return InsertResult::Invalid(InsertError::InvalidStreamIdLength {
                actual,
                expected: STREAM_ID_LEN,
            });
        }

        // Reject parts for already-decided heights up front, before any per-peer
        // accounting. The stream_id encodes the height (see `new_stream_id`), so
        // this catches stale parts re-circulating on the network even when only
        // non-Init parts arrive — those never carry the height in their payload,
        // so without this they would linger and consume the proposer's per-peer
        // stream budget until the age sweep.
        let Some(stream_height) = stream_id.height() else {
            self.streams.remove(&key);
            return InsertResult::Invalid(InsertError::InvalidStreamIdLength {
                actual,
                expected: STREAM_ID_LEN,
            });
        };

        if stream_height < self.current_height {
            debug!(
                %from,
                %publisher,
                %stream_id,
                %stream_height,
                current_height = %self.current_height,
                "Dropping stale proposal-part stream"
            );

            // A stream created while it was still current can become stale
            // as the node advances; drop any tracked entry now so it stops
            // consuming the peer's budget instead of lingering until the age
            // sweep. The height check above is idempotent and prevents
            // re-creation, so there is no need to mark it in `evicted`.
            self.streams.remove(&key);

            return InsertResult::Stale;
        }

        let max_allowed = self.max_allowed_height();
        if stream_height > max_allowed {
            debug!(
                %from,
                %publisher,
                %stream_id,
                %stream_height,
                current_height = %self.current_height,
                %max_allowed,
                "Dropping proposal-part stream above pending-proposal window"
            );

            // Do not store this part. Do not close the stream.
            // A later copy can still assemble when the window includes this height.
            self.events.bump(StreamLimitReason::BeyondWindow);
            return InsertResult::Stale;
        }

        // First, evict any streams that have exceeded MAX_STREAM_AGE
        self.evict_old_streams();

        if self.closed_keys.peek(&key).is_some() {
            return InsertResult::Pending;
        }

        // Check if this is a new stream
        let is_new_stream = !self.streams.contains_key(&key);

        // If the peer is at its cap, close its oldest stream after this part is kept.
        // The close applies on every relay. A later part of that stream cannot open the slot again.
        // Global-cap victim is chosen before the insert so the stream just admitted is
        // not counted (and cannot win a busiest-peer tie against itself).
        let (preempt, global_victim) = if is_new_stream {
            let (stream_count, oldest) = self.peer_stream_count_and_oldest(from);
            let preempt = if stream_count >= MAX_STREAMS_PER_PEER {
                Some(oldest.expect("peer at the stream cap has an oldest stream"))
            } else {
                None
            };
            let global_victim = if self.streams.len() >= self.max_total_streams {
                self.global_cap_victim()
            } else {
                None
            };
            (preempt, global_victim)
        } else {
            (None, None)
        };

        let state = self
            .streams
            .entry(key.clone())
            .or_insert_with(|| StreamState::new(from));

        // Insert the message into the stream state.
        let result = state.insert(msg);

        let parts = match result {
            StreamInsertResult::Duplicate => {
                self.apply_deferred_evictions(from, &key, preempt, global_victim);
                return InsertResult::Pending;
            }

            StreamInsertResult::Incomplete(None) => {
                self.apply_deferred_evictions(from, &key, preempt, global_victim);
                return InsertResult::Pending;
            }

            StreamInsertResult::Incomplete(Some(init_height)) => {
                if init_height != stream_height {
                    self.evict(&key);
                    return InsertResult::Invalid(InsertError::StreamIdHeightMismatch {
                        stream_height,
                        init_height,
                    });
                }
                self.apply_deferred_evictions(from, &key, preempt, global_victim);
                return InsertResult::Pending;
            }

            StreamInsertResult::ExceededMaxMessages => {
                warn!(
                    %from,
                    %publisher,
                    %stream_id,
                    message_count = state.message_count,
                    max = MAX_MESSAGES_PER_STREAM,
                    "Stream exceeded maximum message count, message rejected"
                );

                self.evict(&key);
                return InsertResult::Pending;
            }

            StreamInsertResult::InvalidFinSequence(sequence) => {
                warn!(
                    %from,
                    %publisher,
                    %stream_id,
                    sequence,
                    max = MAX_MESSAGES_PER_STREAM,
                    "Fin sequence out of range, evicting stream"
                );

                self.evict(&key);
                return InsertResult::Pending;
            }

            StreamInsertResult::ExceededMaxChunkSize(actual) => {
                warn!(
                    %from,
                    %publisher,
                    %stream_id,
                    actual,
                    max = CHUNK_SIZE,
                    "Stream sent oversized data chunk, evicting"
                );

                self.evict(&key);
                return InsertResult::Pending;
            }

            StreamInsertResult::Complete(parts) => {
                self.streams.remove(&key);
                parts
            }
        };

        // `StreamState` guarantees that an `Init` and a stream-end `Fin` are
        // observed before the stream is marked complete, but it deduplicates
        // only by message `sequence` — not by part *type*. A misbehaving peer
        // can send multiple `ProposalPart::Init` (or `ProposalPart::Fin`)
        // envelopes at distinct sequence numbers, complete the stream, and
        // reach this branch with `ProposalPartsError::DuplicatePart(..)`.
        // Surface the failure as `Invalid` so the caller can act on the
        // misbehaviour rather than silently dropping the stream.
        match ProposalParts::new(parts) {
            Ok(proposal_parts) => {
                let init_height = proposal_parts.height();
                if init_height != stream_height {
                    self.evict(&key);
                    return InsertResult::Invalid(InsertError::StreamIdHeightMismatch {
                        stream_height,
                        init_height,
                    });
                }
                InsertResult::Complete(proposal_parts)
            }
            Err(e) => InsertResult::Invalid(InsertError::AssemblyFailed(e)),
        }
    }

    /// Evict a stream from the map and record its key as closed.
    /// The closed-keys LRU map is bounded by [`MAX_CLOSED_STREAMS`]; the oldest
    /// entry is automatically dropped when capacity is exceeded.
    fn evict(&mut self, key: &(PeerId, StreamId)) {
        self.streams.remove(key);
        self.closed_keys.insert((key.0, key.1.clone()), ());
    }

    /// Record a key as closed after its stream completed and the assembled
    /// proposal reached a terminal disposition (stored, ignored as past-height,
    /// or rejected).
    ///
    /// Subsequent messages for this key — including resurfaced duplicates of the
    /// already-completed stream — are dropped at the front of [`Self::insert`]
    /// instead of reopening a slot. Callers must NOT close a key whose proposal
    /// was only transiently declined (too far in the future, or the pending
    /// table was full), because a later copy could still become storable.
    ///
    /// Shares the bounded [`MAX_CLOSED_STREAMS`] LRU with evicted streams.
    pub fn mark_closed(&mut self, publisher: PeerId, stream_id: StreamId) {
        self.closed_keys.insert((publisher, stream_id), ());
    }

    /// Test-only: whether a key has been recorded as closed (evicted or
    /// terminally completed). Lets sibling-module tests observe `mark_closed`.
    #[cfg(test)]
    pub(crate) fn is_closed(&self, publisher: PeerId, stream_id: &StreamId) -> bool {
        self.closed_keys
            .peek(&(publisher, stream_id.clone()))
            .is_some()
    }

    /// Test-only: number of active streams. Lets sibling-module tests observe
    /// that beyond-window parts never open a slot.
    #[cfg(test)]
    pub(crate) fn active_stream_count(&self) -> usize {
        self.streams.len()
    }

    /// Evict streams that have exceeded MAX_STREAM_AGE
    fn evict_old_streams(&mut self) {
        let now = Instant::now();

        // Only perform eviction check periodically,
        // to avoid excessive overhead on every insert.
        if now.duration_since(self.last_eviction) < MAX_STREAM_AGE {
            return;
        }

        // Update last eviction time
        self.last_eviction = now;

        // Identify streams to evict, ie. those older than MAX_STREAM_AGE
        let keys_to_remove: Vec<_> = self
            .streams
            .iter()
            .filter(|(_, state)| now.duration_since(state.created_at) > MAX_STREAM_AGE)
            .map(|(key, _)| key.clone())
            .collect();

        // Evict the identified streams
        for key @ (publisher, stream_id) in &keys_to_remove {
            warn!(%publisher, %stream_id, "Evicting stream due to age timeout");
            self.events.bump(StreamLimitReason::AgeEvict);
            self.evict(key);
        }
    }

    /// Key of the oldest stream on the peer with the most active streams.
    ///
    /// Targets the busiest peer so no single peer can push others out via the
    /// global cap. Callers that admit a new stream must invoke this before the
    /// insert so the new stream is not counted.
    fn global_cap_victim(&self) -> Option<(PeerId, StreamId)> {
        let charged_to = self.busiest_peer()?;
        self.oldest_stream_of(charged_to)
    }

    /// Evict `key` for a global-cap breach and record the metric.
    fn evict_for_global_cap(&mut self, key: &(PeerId, StreamId)) {
        let Some(state) = self.streams.get(key) else {
            return;
        };
        let charged_to = state.charged_to;
        let (publisher, stream_id) = key;
        warn!(%charged_to, %publisher, %stream_id, "Evicting oldest stream from peer with most streams");
        self.events.bump(StreamLimitReason::GlobalEvict);
        self.evict(key);
    }

    /// Evict the oldest stream from the peer with the most active streams.
    ///
    /// Targets the busiest peer so no single peer can push others out via the
    /// global cap.
    fn evict_oldest_stream(&mut self) {
        let Some(key) = self.global_cap_victim() else {
            return;
        };
        self.evict_for_global_cap(&key);
    }

    /// Return the peer with the most active streams, if any.
    ///
    /// Uses a [`BTreeMap`] so ties are broken deterministically by [`PeerId`]
    /// ordering rather than by hash-map iteration order.
    fn busiest_peer(&self) -> Option<PeerId> {
        let mut counts: BTreeMap<PeerId, usize> = BTreeMap::new();
        for state in self.streams.values() {
            #[allow(clippy::arithmetic_side_effects)]
            {
                *counts.entry(state.charged_to).or_default() += 1;
            }
        }
        counts
            .into_iter()
            .max_by_key(|&(_, c)| c)
            .map(|(pid, _)| pid)
    }

    /// Count active streams for a given peer. Test-only: production insert uses
    /// [`Self::peer_stream_count_and_oldest`].
    #[cfg(test)]
    fn peer_streams_count(&self, peer_id: PeerId) -> usize {
        self.peer_stream_count_and_oldest(peer_id).0
    }

    /// Count a peer's streams and return the key of the oldest one.
    fn peer_stream_count_and_oldest(&self, peer_id: PeerId) -> (usize, Option<(PeerId, StreamId)>) {
        let mut count = 0usize;
        let mut oldest: Option<(&(PeerId, StreamId), Instant)> = None;
        for (key, state) in &self.streams {
            if state.charged_to != peer_id {
                continue;
            }
            count = count.saturating_add(1);
            match oldest {
                Some((_, created_at)) if state.created_at >= created_at => {}
                _ => oldest = Some((key, state.created_at)),
            }
        }
        (count, oldest.map(|(key, _)| key.clone()))
    }

    fn apply_deferred_evictions(
        &mut self,
        from: PeerId,
        new_key: &(PeerId, StreamId),
        victim: Option<(PeerId, StreamId)>,
        global_victim: Option<(PeerId, StreamId)>,
    ) {
        if !self.streams.contains_key(new_key) {
            return;
        }
        // Check if the peer is at its cap and evict the oldest stream if so.
        if let Some(victim) = victim {
            let (stream_count, _) = self.peer_stream_count_and_oldest(from);
            if stream_count > MAX_STREAMS_PER_PEER {
                warn!(
                    %from,
                    %stream_count,
                    max = MAX_STREAMS_PER_PEER,
                    evicted_publisher = %victim.0,
                    evicted_stream_id = %victim.1,
                    "Peer at concurrent stream cap, evicting oldest stream to admit new one"
                );
                self.events.bump(StreamLimitReason::PerPeerEvict);
                self.evict(&victim);
            }
        }
        // Evict the pre-selected global victim only when the new stream was
        // retained and the map is still over cap (a per-peer eviction may
        // already have restored the invariant).
        if let Some(ref key) = global_victim {
            if self.streams.contains_key(new_key)
                && self.streams.contains_key(key)
                && self.streams.len() > self.max_total_streams
            {
                self.evict_for_global_cap(key);
            }
        }
    }

    /// Return the key of the oldest stream belonging to `peer_id`, if any.
    fn oldest_stream_of(&self, peer_id: PeerId) -> Option<(PeerId, StreamId)> {
        self.peer_stream_count_and_oldest(peer_id).1
    }
}

#[cfg(test)]
mod tests {
    use arc_consensus_types::codec::{network::NetCodec, Codec};
    use arc_consensus_types::signing::Signature;
    use arc_consensus_types::{Address, Height, ProposalData, ProposalFin, ProposalInit, Round};
    use malachitebft_app_channel::app::streaming::StreamContent;
    use proptest::prelude::*;

    use super::*;
    use crate::hardcoded_config::consensus::p2p::PROPOSAL_PARTS_MAX_SIZE;

    /// Default validator count for tests. Large enough that the global cap
    /// (`MAX_STREAMS_PER_PEER * NUM_VALIDATORS`) does not interfere with
    /// per-peer or per-stream limit tests.
    const NUM_VALIDATORS: usize = 100;

    /// Height encoded into helper-built stream IDs. Matches the `current_height`
    /// the helper-based tests construct their maps with, so those streams are
    /// not dropped as stale by the height check in `PartStreamsMap::insert`.
    const HELPER_STREAM_HEIGHT: u64 = 1;

    impl PartStreamsMap {
        /// Test-only wrapper that panics on [`InsertResult::Invalid`].
        /// Returns `Some(parts)` on [`InsertResult::Complete`], `None` on [`InsertResult::Pending`].
        fn must_insert(
            &mut self,
            peer_id: PeerId,
            msg: StreamMessage<ProposalPart>,
        ) -> Option<ProposalParts> {
            match self.insert(peer_id, None, msg) {
                InsertResult::Complete(parts) => Some(parts),
                InsertResult::Pending | InsertResult::Stale => None,
                InsertResult::Invalid(e) => panic!("unexpected InsertError: {e}"),
            }
        }

        /// Test-only wrapper for a message relayed by a peer other than its publisher.
        fn must_insert_relayed(
            &mut self,
            from: PeerId,
            publisher: PeerId,
            msg: StreamMessage<ProposalPart>,
        ) -> Option<ProposalParts> {
            match self.insert(from, Some(publisher), msg) {
                InsertResult::Complete(parts) => Some(parts),
                InsertResult::Pending | InsertResult::Stale => None,
                InsertResult::Invalid(e) => panic!("unexpected InsertError: {e}"),
            }
        }
    }

    // Helper functions to easily create test messages
    fn make_message(
        stream_id: &StreamId,
        sequence: Sequence,
        part: ProposalPart,
    ) -> StreamMessage<ProposalPart> {
        StreamMessage {
            stream_id: stream_id.clone(),
            sequence,
            content: StreamContent::Data(part),
        }
    }

    fn make_fin_message(stream_id: &StreamId, sequence: Sequence) -> StreamMessage<ProposalPart> {
        StreamMessage {
            stream_id: stream_id.clone(),
            sequence,
            content: StreamContent::Fin,
        }
    }

    fn make_init_part() -> ProposalPart {
        make_init_part_at(Height::new(1))
    }

    fn make_init_part_at(height: Height) -> ProposalPart {
        ProposalPart::Init(ProposalInit {
            height,
            round: Round::new(0),
            pol_round: Round::Nil,
            proposer: Address::new([0xa; 20]),
        })
    }

    fn make_data_part(data: u8) -> ProposalPart {
        ProposalPart::Data(ProposalData {
            bytes: vec![data].into(),
        })
    }

    fn make_data_part_with_size(len: usize) -> ProposalPart {
        ProposalPart::Data(ProposalData {
            bytes: vec![0xAB; len].into(),
        })
    }

    fn make_stream_id(id: u8) -> StreamId {
        let mut bytes = vec![0u8; STREAM_ID_LEN];
        bytes[..8].copy_from_slice(&HELPER_STREAM_HEIGHT.to_be_bytes());
        bytes[STREAM_ID_LEN - 1] = id;
        StreamId::new(bytes.into())
    }

    fn make_stream_id_u16(id: u16) -> StreamId {
        let mut bytes = vec![0u8; STREAM_ID_LEN];
        bytes[..8].copy_from_slice(&HELPER_STREAM_HEIGHT.to_be_bytes());
        bytes[STREAM_ID_LEN - 2..].copy_from_slice(&id.to_be_bytes());
        StreamId::new(bytes.into())
    }

    fn make_fin_part() -> ProposalPart {
        ProposalPart::Fin(ProposalFin {
            signature: Signature::test(),
        })
    }

    /// Sequences 1..=3 of a proposal, all delivered by `relay`.
    fn finish_relayed(
        map: &mut PartStreamsMap,
        relay: PeerId,
        publisher: PeerId,
        stream_id: &StreamId,
    ) -> Option<ProposalParts> {
        assert!(map
            .must_insert_relayed(
                relay,
                publisher,
                make_message(stream_id, 1, make_data_part(1)),
            )
            .is_none());
        assert!(map
            .must_insert_relayed(
                relay,
                publisher,
                make_message(stream_id, 2, make_fin_part()),
            )
            .is_none());
        map.must_insert_relayed(relay, publisher, make_fin_message(stream_id, 3))
    }

    /// Init through `first_relay`, the rest through `rest_relay`.
    fn assemble_via_two_relays(
        map: &mut PartStreamsMap,
        first_relay: PeerId,
        rest_relay: PeerId,
        publisher: PeerId,
        stream_id: &StreamId,
        init: ProposalPart,
    ) -> Option<ProposalParts> {
        assert!(map
            .must_insert_relayed(first_relay, publisher, make_message(stream_id, 0, init),)
            .is_none());
        finish_relayed(map, rest_relay, publisher, stream_id)
    }

    // --- Unit Tests ---

    #[test]
    fn test_insert_single_message_stream_not_complete() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
        let msg = make_message(&stream_1, 0, make_init_part());

        let result = map.must_insert(peer_1, msg);

        assert!(
            result.is_none(),
            "Stream should not be complete after one message"
        );
        assert_eq!(map.streams.len(), 1, "Map should contain one active stream");
    }

    #[test]
    fn test_max_chunk_encoding_fits_proposal_parts_topic_limit() {
        let stream = make_stream_id(101);
        let message = make_message(&stream, 0, make_data_part_with_size(CHUNK_SIZE));
        let encoded = NetCodec.encode(&message).expect("message should encode");
        let encoded_len = u64::try_from(encoded.len()).expect("encoded length should fit in u64");

        assert!(
            encoded_len <= PROPOSAL_PARTS_MAX_SIZE.as_u64(),
            "encoded proposal part is {encoded_len} bytes, above the {}-byte topic limit",
            PROPOSAL_PARTS_MAX_SIZE.as_u64(),
        );
    }

    #[test]
    fn test_insert_in_order_completes_and_removes_stream() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
        let init_msg = make_message(&stream_1, 0, make_init_part());
        let data_msg = make_message(&stream_1, 1, make_data_part(42));
        let data_fin_msg = make_message(&stream_1, 2, make_fin_part());
        let fin_msg = make_fin_message(&stream_1, 3);

        // Insert Init and Data parts
        assert!(map.must_insert(peer_1, init_msg).is_none());
        assert_eq!(map.streams.len(), 1);
        assert!(map.must_insert(peer_1, data_msg).is_none());
        assert_eq!(map.streams.len(), 1);
        assert!(map.must_insert(peer_1, data_fin_msg).is_none());
        assert_eq!(map.streams.len(), 1);

        // Insert final part
        let result = map.must_insert(peer_1, fin_msg);

        assert!(
            result.is_some(),
            "Stream should be complete and return ProposalParts"
        );
        assert!(
            map.streams.is_empty(),
            "Map should be empty after stream is complete"
        );
    }

    #[test]
    fn test_relayed_parts_from_one_publisher_complete_one_stream() {
        let publisher = PeerId::random();
        let relays = [PeerId::random(), PeerId::random(), PeerId::random()];
        let stream = make_stream_id(101);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        assert!(map
            .must_insert_relayed(
                relays[0],
                publisher,
                make_message(&stream, 0, make_init_part()),
            )
            .is_none());
        assert!(map
            .must_insert_relayed(
                relays[1],
                publisher,
                make_message(&stream, 1, make_fin_part()),
            )
            .is_none());
        assert!(map
            .must_insert_relayed(relays[2], publisher, make_fin_message(&stream, 2))
            .is_some());
        assert!(map.streams.is_empty());
    }

    #[test]
    fn test_same_stream_id_from_different_publishers_stays_separate() {
        let relay = PeerId::random();
        let publisher_1 = PeerId::random();
        let publisher_2 = PeerId::random();
        let stream = make_stream_id(101);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        assert!(map
            .must_insert_relayed(
                relay,
                publisher_1,
                make_message(&stream, 0, make_init_part()),
            )
            .is_none());
        assert!(map
            .must_insert_relayed(
                relay,
                publisher_2,
                make_message(&stream, 0, make_init_part()),
            )
            .is_none());

        assert_eq!(map.streams.len(), 2);
        assert!(map.streams.contains_key(&(publisher_1, stream.clone())));
        assert!(map.streams.contains_key(&(publisher_2, stream)));
    }

    #[test]
    fn test_relayed_streams_are_limited_by_delivering_peer() {
        let relay = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        let mut publishers = Vec::new();
        let mut stream_ids = Vec::new();
        for i in 0..MAX_STREAMS_PER_PEER {
            let publisher = PeerId::random();
            let stream = make_stream_id(i as u8);
            assert!(map
                .must_insert_relayed(relay, publisher, make_message(&stream, 0, make_init_part()),)
                .is_none());
            publishers.push(publisher);
            stream_ids.push(stream);
        }
        assert_eq!(map.peer_streams_count(relay), MAX_STREAMS_PER_PEER);

        let new_publisher = PeerId::random();
        let new_stream = make_stream_id(255);
        assert!(map
            .must_insert_relayed(
                relay,
                new_publisher,
                make_message(&new_stream, 0, make_init_part()),
            )
            .is_none());
        assert_eq!(map.streams.len(), MAX_STREAMS_PER_PEER);
        assert_eq!(map.peer_streams_count(relay), MAX_STREAMS_PER_PEER);
        assert!(
            !map.streams
                .contains_key(&(publishers[0], stream_ids[0].clone())),
            "oldest stream charged to the relay should be evicted"
        );
        assert!(map.streams.contains_key(&(new_publisher, new_stream)));
        assert_eq!(map.take_events().count(StreamLimitReason::PerPeerEvict), 1);
    }

    /// Far-future incomplete streams must not fill a relay's budget: an honest
    /// current-height proposal whose first part arrives through that relay still
    /// completes when the rest arrive through another.
    #[test]
    fn test_far_future_junk_does_not_block_honest_relayed_proposal() {
        let relay_a = PeerId::random();
        let relay_b = PeerId::random();
        let junk_publisher = PeerId::random();
        let honest_publisher = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        for nonce in 0..MAX_STREAMS_PER_PEER as u32 {
            let junk_id = new_stream_id(Height::new(1_000_000), Round::new(0), nonce);
            assert!(
                matches!(
                    map.insert(
                        relay_a,
                        Some(junk_publisher),
                        make_message(&junk_id, 1, make_data_part(nonce as u8)),
                    ),
                    InsertResult::Stale
                ),
                "far-future stream must be rejected before taking a slot"
            );
        }
        assert_eq!(map.peer_streams_count(relay_a), 0);
        assert_eq!(
            map.take_events().count(StreamLimitReason::BeyondWindow),
            MAX_STREAMS_PER_PEER as u64
        );

        let honest = new_stream_id(Height::new(1), Round::new(0), 0);
        assert!(
            assemble_via_two_relays(
                &mut map,
                relay_a,
                relay_b,
                honest_publisher,
                &honest,
                make_init_part(),
            )
            .is_some(),
            "honest proposal must assemble after far-future junk was refused"
        );
        assert!(map.streams.is_empty());
    }

    /// Current-height junk that fills a relay is displaced when an honest stream
    /// arrives through the same relay: the oldest junk is evicted and the honest
    /// stream still completes via a second relay for its later parts.
    #[test]
    fn test_per_peer_cap_evicts_oldest_so_honest_stream_assembles() {
        let relay_a = PeerId::random();
        let relay_b = PeerId::random();
        let honest_publisher = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        for i in 0..MAX_STREAMS_PER_PEER {
            assert!(map
                .must_insert_relayed(
                    relay_a,
                    PeerId::random(),
                    make_message(&make_stream_id(i as u8), 0, make_init_part()),
                )
                .is_none());
        }
        assert_eq!(map.peer_streams_count(relay_a), MAX_STREAMS_PER_PEER);

        let honest = make_stream_id(200);
        assert!(map
            .must_insert_relayed(
                relay_a,
                honest_publisher,
                make_message(&honest, 0, make_init_part()),
            )
            .is_none());
        assert_eq!(map.peer_streams_count(relay_a), MAX_STREAMS_PER_PEER);
        assert_eq!(map.take_events().count(StreamLimitReason::PerPeerEvict), 1);

        assert!(
            finish_relayed(&mut map, relay_b, honest_publisher, &honest).is_some(),
            "honest stream must complete after displacing oldest junk on relay_a"
        );
    }

    /// Preempting a stream at the per-peer cap closes its publisher key, so
    /// later parts through any relay cannot reopen the slot.
    #[test]
    fn test_per_peer_preemption_closes_publisher_key_on_every_relay() {
        let relay_a = PeerId::random();
        let relay_b = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        let mut open = Vec::new();
        for i in 0..MAX_STREAMS_PER_PEER {
            let publisher = PeerId::random();
            let stream = make_stream_id(i as u8);
            assert!(map
                .must_insert_relayed(
                    relay_a,
                    publisher,
                    make_message(&stream, 0, make_init_part()),
                )
                .is_none());
            open.push((publisher, stream));
        }

        let admitted_publisher = PeerId::random();
        let admitted = make_stream_id(255);
        assert!(map
            .must_insert_relayed(
                relay_a,
                admitted_publisher,
                make_message(&admitted, 0, make_init_part()),
            )
            .is_none());

        let displaced = open
            .iter()
            .find(|(publisher, stream)| map.is_closed(*publisher, stream))
            .expect("preemption closes the oldest publisher key");
        assert_eq!(
            open.iter()
                .filter(|(publisher, stream)| map.is_closed(*publisher, stream))
                .count(),
            1
        );

        let (displaced_publisher, displaced_stream) = displaced.clone();
        assert!(
            finish_relayed(&mut map, relay_b, displaced_publisher, &displaced_stream).is_none(),
            "a second relay cannot resume a preempted stream"
        );
        assert!(!map
            .streams
            .contains_key(&(displaced_publisher, displaced_stream)));
        assert_eq!(map.peer_streams_count(relay_a), MAX_STREAMS_PER_PEER);
        assert!(map.streams.contains_key(&(admitted_publisher, admitted)));
    }

    /// A first part that is not kept must not close another stream. The peer is
    /// already at the cap with streams that have no Init, so a retained part
    /// would preempt one of them.
    #[test]
    fn test_rejected_first_part_does_not_preempt_oldest_stream() {
        let bad_parts: Vec<fn(&StreamId) -> StreamMessage<ProposalPart>> = vec![
            |stream| {
                let mut init = make_init_part();
                if let ProposalPart::Init(ref mut header) = init {
                    header.height = Height::new(3);
                }
                make_message(stream, 0, init)
            },
            |stream| make_fin_message(stream, MAX_MESSAGES_PER_STREAM as u64),
            |stream| make_message(stream, 0, make_data_part_with_size(CHUNK_SIZE + 1)),
        ];

        for make_bad in bad_parts {
            let peer = PeerId::random();
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
            let mut ids = Vec::new();
            for i in 0..MAX_STREAMS_PER_PEER {
                let stream = make_stream_id(i as u8);
                assert!(map
                    .must_insert(peer, make_message(&stream, 0, make_init_part()))
                    .is_none());
                ids.push(stream);
            }
            let oldest = ids[0].clone();
            let oldest_key = (peer, oldest.clone());
            map.streams.get_mut(&oldest_key).unwrap().created_at =
                Instant::now() - Duration::from_secs(30);

            let bad_id = make_stream_id(255);
            let result = map.insert(peer, None, make_bad(&bad_id));
            assert!(
                matches!(result, InsertResult::Pending | InsertResult::Invalid(_)),
                "a rejected first part is not a completed stream"
            );
            assert!(
                map.streams.contains_key(&oldest_key),
                "a rejected first part must leave the oldest stream in place"
            );
            assert!(
                !map.is_closed(peer, &oldest),
                "a rejected first part must not close the oldest publisher key"
            );
            assert!(!map.streams.contains_key(&(peer, bad_id)));
            assert_eq!(map.peer_streams_count(peer), MAX_STREAMS_PER_PEER);
            assert_eq!(map.take_events().count(StreamLimitReason::PerPeerEvict), 0);
        }
    }

    /// Current-height Data-only junk that fills a relay is displaced when an
    /// honest stream arrives through the same relay: the oldest junk is closed
    /// and the honest stream still completes via a second relay.
    #[test]
    fn test_per_peer_cap_evicts_data_only_junk_so_honest_stream_assembles() {
        let relay_a = PeerId::random();
        let relay_b = PeerId::random();
        let honest_publisher = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        for i in 0..MAX_STREAMS_PER_PEER {
            assert!(map
                .must_insert_relayed(
                    relay_a,
                    PeerId::random(),
                    make_message(&make_stream_id(i as u8), 1, make_data_part(i as u8)),
                )
                .is_none());
        }
        assert_eq!(map.peer_streams_count(relay_a), MAX_STREAMS_PER_PEER);

        let honest = make_stream_id(200);
        assert!(
            assemble_via_two_relays(
                &mut map,
                relay_a,
                relay_b,
                honest_publisher,
                &honest,
                make_init_part(),
            )
            .is_some(),
            "honest proposal must assemble after displacing Data-only junk on relay_a"
        );
        assert_eq!(map.peer_streams_count(relay_a), MAX_STREAMS_PER_PEER - 1);
        assert_eq!(map.take_events().count(StreamLimitReason::PerPeerEvict), 1);
    }

    /// The pending window is inclusive at `max_future_height` and refuses the
    /// next height without opening a slot.
    #[test]
    fn test_pending_window_admits_max_future_height_and_refuses_the_next() {
        let current = Height::new(1);
        let max_pending = 4usize;
        assert_eq!(max_future_height(current, max_pending), Height::new(4));

        let relay = PeerId::random();
        let publisher = PeerId::random();
        let mut map = PartStreamsMap::new(current, NUM_VALIDATORS, max_pending);
        let at_edge = new_stream_id(Height::new(4), Round::new(0), 0);
        assert!(matches!(
            map.insert(
                relay,
                Some(publisher),
                make_message(&at_edge, 0, make_init_part_at(Height::new(4))),
            ),
            InsertResult::Pending
        ));
        assert_eq!(map.active_stream_count(), 1);
        assert!(map.streams.contains_key(&(publisher, at_edge)));

        let past_publisher = PeerId::random();
        let past = new_stream_id(Height::new(5), Round::new(0), 1);
        assert!(matches!(
            map.insert(
                relay,
                Some(past_publisher),
                make_message(&past, 1, make_data_part(1)),
            ),
            InsertResult::Stale
        ));
        assert_eq!(map.active_stream_count(), 1);
        assert!(!map.is_closed(past_publisher, &past));
        assert_eq!(map.take_events().count(StreamLimitReason::BeyondWindow), 1);
    }

    /// Incomplete streams at the old height are purged on height advance, so a
    /// relay's budget is free for a new honest stream. Far-future parts never
    /// enter (covered by `test_far_future_junk_does_not_block_honest_relayed_proposal`).
    #[test]
    fn test_height_advance_purges_old_streams_and_frees_relay() {
        let relay_a = PeerId::random();
        let relay_b = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        for nonce in 0..MAX_STREAMS_PER_PEER as u32 {
            let id = new_stream_id(Height::new(1), Round::new(0), nonce);
            assert!(map
                .must_insert_relayed(
                    relay_a,
                    PeerId::random(),
                    make_message(&id, 1, make_data_part(nonce as u8)),
                )
                .is_none());
        }
        assert_eq!(map.peer_streams_count(relay_a), MAX_STREAMS_PER_PEER);

        for h in 2..=5u64 {
            map.set_current_height(Height::new(h));
            assert_eq!(
                map.peer_streams_count(relay_a),
                0,
                "streams below the new height must be purged"
            );

            let honest_publisher = PeerId::random();
            let honest = new_stream_id(Height::new(h), Round::new(0), 0);
            assert!(
                assemble_via_two_relays(
                    &mut map,
                    relay_a,
                    relay_b,
                    honest_publisher,
                    &honest,
                    make_init_part_at(Height::new(h)),
                )
                .is_some(),
                "honest stream at height {h} must assemble after purge"
            );
        }
    }

    /// A stream_id inside the pending window is admitted, and advancing height
    /// does not purge it while it remains covered. Once current passes it, it
    /// is removed.
    #[test]
    fn test_in_window_future_stream_survives_height_advance_while_covered() {
        let relay = PeerId::random();
        let publisher = PeerId::random();
        // max_pending_proposals = 4 → at height 1, heights 1..=4 are allowed.
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 4);
        let stream = new_stream_id(Height::new(4), Round::new(0), 0);

        assert!(map
            .must_insert_relayed(
                relay,
                publisher,
                make_message(&stream, 0, make_init_part_at(Height::new(4))),
            )
            .is_none());
        assert_eq!(map.streams.len(), 1);

        map.set_current_height(Height::new(2));
        assert_eq!(
            map.streams.len(),
            1,
            "height 4 is still inside window [2, 5]"
        );

        map.set_current_height(Height::new(4));
        assert_eq!(map.streams.len(), 1, "height 4 is still the current height");

        map.set_current_height(Height::new(5));
        assert_eq!(
            map.streams.len(),
            0,
            "height 4 falls below current and is purged"
        );
    }

    #[test]
    fn test_insert_out_of_order_completes_and_removes_stream() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);

        let init_msg = make_message(&stream_1, 0, make_init_part());
        let data_msg = make_message(&stream_1, 1, make_data_part(42));
        let data_fin_msg = make_message(&stream_1, 2, make_fin_part());
        let fin_msg = make_fin_message(&stream_1, 3);

        let parts = [
            init_msg.clone(),
            data_msg.clone(),
            data_fin_msg.clone(),
            fin_msg.clone(),
        ];

        use itertools::Itertools;

        // Test all permutations of message order
        for perm in parts.iter().permutations(parts.len()) {
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Insert all but the last message
            for msg in &perm[..3] {
                assert!(map.must_insert(peer_1, (*msg).clone()).is_none());
                assert_eq!(map.streams.len(), 1);
            }

            // Insert the last message, which should complete the stream
            let result = map.must_insert(peer_1, perm[3].clone());

            assert!(
                result.is_some(),
                "Stream should be complete and return ProposalParts"
            );
            assert!(
                map.streams.is_empty(),
                "Map should be empty after stream is complete"
            );
        }
    }

    #[test]
    fn test_insert_returns_invalid_with_duplicate_init() {
        let peer = PeerId::random();
        let stream = make_stream_id(101);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // First Init
        assert!(map
            .must_insert(peer, make_message(&stream, 0, make_init_part()))
            .is_none());

        // Second Init
        assert!(map
            .must_insert(peer, make_message(&stream, 1, make_init_part()))
            .is_none());

        // Complete the stream
        let result = map.insert(peer, None, make_fin_message(&stream, 2));

        // Insert fails with DuplicatePart("Init")
        assert!(matches!(
            result,
            InsertResult::Invalid(InsertError::AssemblyFailed(
                ProposalPartsError::DuplicatePart("Init")
            ))
        ));
        assert!(
            map.streams.is_empty(),
            "completed stream must be removed even when assembly fails"
        );
    }

    #[test]
    fn test_insert_returns_invalid_with_duplicate_fin() {
        let peer = PeerId::random();
        let stream = make_stream_id(101);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Init
        assert!(map
            .must_insert(peer, make_message(&stream, 0, make_init_part()))
            .is_none());

        // First Fin
        assert!(map
            .must_insert(peer, make_message(&stream, 1, make_fin_part()))
            .is_none());

        // Second Fin
        assert!(map
            .must_insert(peer, make_message(&stream, 2, make_fin_part()))
            .is_none());

        // Complete the stream
        let result = map.insert(peer, None, make_fin_message(&stream, 3));

        // Insert fails with DuplicatePart("Fin")
        assert!(matches!(
            result,
            InsertResult::Invalid(InsertError::AssemblyFailed(
                ProposalPartsError::DuplicatePart("Fin")
            ))
        ));
        assert!(
            map.streams.is_empty(),
            "completed stream must be removed even when assembly fails"
        );
    }

    #[test]
    fn test_insert_duplicate_sequence_is_ignored() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
        let init_msg = make_message(&stream_1, 0, make_init_part());
        let data_msg = make_message(&stream_1, 1, make_data_part(42));
        let data_msg_duplicate = make_message(&stream_1, 1, make_data_part(99)); // Same seq
        let data_fin_msg = make_message(&stream_1, 2, make_fin_part());
        let fin_msg = make_fin_message(&stream_1, 3);

        map.must_insert(peer_1, init_msg);
        map.must_insert(peer_1, data_msg);
        map.must_insert(peer_1, data_fin_msg);

        // Insert duplicate message
        let result_duplicate = map.must_insert(peer_1, data_msg_duplicate);
        assert!(
            result_duplicate.is_none(),
            "Duplicate message should be ignored and return None"
        );

        // The stream state should not be corrupted and should complete normally
        let result_final = map.must_insert(peer_1, fin_msg);
        assert!(
            result_final.is_some(),
            "Stream should complete successfully after ignoring a duplicate"
        );
        assert!(map.streams.is_empty(), "Completed stream should be removed");
    }

    #[test]
    fn test_stream_with_missing_part_is_not_completed() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
        let init_msg = make_message(&stream_1, 0, make_init_part());
        // Sequence 1 is missing
        let fin_msg = make_message(&stream_1, 2, make_fin_part());

        map.must_insert(peer_1, init_msg);
        let result = map.must_insert(peer_1, fin_msg);

        assert!(
            result.is_none(),
            "Stream should not complete if a part is missing"
        );
        assert_eq!(
            map.streams.len(),
            1,
            "Incomplete stream should remain in the map"
        );
    }

    #[test]
    fn test_multiple_interleaved_streams() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);
        let stream_2 = make_stream_id(202);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Messages for two different streams
        let s1_init = make_message(&stream_1, 0, make_init_part());
        let s1_data_fin = make_message(&stream_1, 1, make_fin_part());
        let s1_fin = make_fin_message(&stream_1, 2);
        let s2_init = make_message(&stream_2, 0, make_init_part());
        let s2_data = make_message(&stream_2, 1, make_data_part(10));
        let s2_data_fin = make_message(&stream_2, 2, make_fin_part());
        let s2_fin = make_fin_message(&stream_2, 3);

        // Interleave inserts
        map.must_insert(peer_1, s1_init);
        assert_eq!(map.streams.len(), 1);
        map.must_insert(peer_1, s2_init);
        assert_eq!(
            map.streams.len(),
            2,
            "Map should track two separate streams"
        );

        map.must_insert(peer_1, s1_data_fin);
        assert_eq!(map.streams.len(), 2);
        map.must_insert(peer_1, s2_data_fin);
        assert_eq!(map.streams.len(), 2);

        // Complete stream 1
        let s1_result = map.must_insert(peer_1, s1_fin);
        assert!(s1_result.is_some(), "Stream 1 should complete");
        assert_eq!(
            map.streams.len(),
            1,
            "Map should have one stream left after S1 completes"
        );

        // Continue and complete stream 2
        map.must_insert(peer_1, s2_data);
        let s2_result = map.must_insert(peer_1, s2_fin);
        assert!(s2_result.is_some(), "Stream 2 should complete");
        assert!(
            map.streams.is_empty(),
            "Map should be empty after all streams are complete"
        );
    }

    #[test]
    fn test_per_peer_stream_limit() {
        let peer_1 = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        for i in 0..MAX_STREAMS_PER_PEER {
            let stream = make_stream_id(i as u8);
            let msg = make_message(&stream, 0, make_init_part());
            assert!(
                map.must_insert(peer_1, msg).is_none(),
                "Should accept stream {i}"
            );
        }

        assert_eq!(
            map.streams.len(),
            MAX_STREAMS_PER_PEER,
            "Should have exactly MAX_STREAMS_PER_PEER streams"
        );

        // One more stream: the oldest is evicted so the new one is admitted.
        let overflow_stream = make_stream_id(255);
        let overflow_msg = make_message(&overflow_stream, 0, make_init_part());
        assert!(
            map.must_insert(peer_1, overflow_msg).is_none(),
            "Should admit new stream by evicting the oldest"
        );
        assert_eq!(
            map.streams.len(),
            MAX_STREAMS_PER_PEER,
            "Stream count stays at the per-peer cap after eviction"
        );
        assert!(
            !map.streams.contains_key(&(peer_1, make_stream_id(0))),
            "Oldest stream should have been evicted"
        );
        assert!(map.streams.contains_key(&(peer_1, overflow_stream.clone())));
        assert_eq!(map.take_events().count(StreamLimitReason::PerPeerEvict), 1);

        // Complete one remaining stream to free up a slot.
        let stream_1 = make_stream_id(1);
        let fin_msg = make_message(&stream_1, 1, make_fin_part());
        map.must_insert(peer_1, fin_msg);
        let fin = make_fin_message(&stream_1, 2);
        map.must_insert(peer_1, fin);

        assert_eq!(
            map.streams.len(),
            MAX_STREAMS_PER_PEER - 1,
            "Should have one less stream after completion"
        );

        // Now we should be able to add a new stream without another eviction.
        let new_stream = make_stream_id(100);
        let new_msg = make_message(&new_stream, 0, make_init_part());
        assert!(
            map.must_insert(peer_1, new_msg).is_none(),
            "Should accept new stream after one completes"
        );
        assert_eq!(map.streams.len(), MAX_STREAMS_PER_PEER);
        assert_eq!(map.take_events().count(StreamLimitReason::PerPeerEvict), 0);
    }

    #[test]
    fn test_per_stream_message_limit() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Send Init
        let init_msg = make_message(&stream_1, 0, make_init_part());
        assert!(map.must_insert(peer_1, init_msg).is_none());

        // Send MAX_MESSAGES_PER_STREAM - 1 data messages (accounting for init already sent)
        for i in 1..MAX_MESSAGES_PER_STREAM {
            let msg = make_message(&stream_1, i as u64, make_data_part(i as u8));
            let result = map.must_insert(peer_1, msg);
            assert!(
                result.is_none(),
                "Should accept message {i} of {MAX_MESSAGES_PER_STREAM}"
            );
        }

        assert_eq!(map.streams.len(), 1, "Stream should still be active");

        // Try to send one more message - should be rejected
        let overflow_msg = make_message(
            &stream_1,
            MAX_MESSAGES_PER_STREAM as u64,
            make_data_part(MAX_MESSAGES_PER_STREAM as u8),
        );
        let result = map.must_insert(peer_1, overflow_msg);

        assert!(
            result.is_none(),
            "Should reject message exceeding per-stream limit"
        );

        assert_eq!(map.streams.len(), 0, "Stream has been evicted");
    }

    #[test]
    fn test_fin_sequence_max_allowed_completes() {
        let peer = PeerId::random();
        let stream = make_stream_id(101);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        assert!(map
            .must_insert(peer, make_message(&stream, 0, make_init_part()))
            .is_none());

        for i in 1..(MAX_MESSAGES_PER_STREAM - 2) {
            assert!(map
                .must_insert(
                    peer,
                    make_message(&stream, i as u64, make_data_part(i as u8))
                )
                .is_none());
        }

        let proposal_fin_sequence = (MAX_MESSAGES_PER_STREAM - 2) as u64;
        assert!(map
            .must_insert(
                peer,
                make_message(&stream, proposal_fin_sequence, make_fin_part()),
            )
            .is_none());

        let stream_fin_sequence = (MAX_MESSAGES_PER_STREAM - 1) as u64;
        let result = map.must_insert(peer, make_fin_message(&stream, stream_fin_sequence));

        assert!(
            result.is_some(),
            "Fin at the maximum allowed sequence should complete"
        );
        assert!(map.streams.is_empty(), "Completed stream should be removed");
    }

    #[test]
    fn test_fin_sequence_at_max_messages_per_stream_evicts() {
        let peer = PeerId::random();
        let stream = make_stream_id(101);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        assert!(map
            .must_insert(peer, make_message(&stream, 0, make_init_part()))
            .is_none());

        let result = map.must_insert(
            peer,
            make_fin_message(&stream, MAX_MESSAGES_PER_STREAM as u64),
        );

        assert!(result.is_none(), "Out-of-range Fin should be pending");
        assert!(
            map.streams.is_empty(),
            "Stream should be evicted after out-of-range Fin"
        );
        assert!(
            map.closed_keys.peek(&(peer, stream)).is_some(),
            "Stream should be marked as evicted"
        );
    }

    #[test]
    fn test_fin_sequence_u64_max_evicts_without_panicking() {
        let peer = PeerId::random();
        let stream = make_stream_id(101);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        assert!(map
            .must_insert(peer, make_message(&stream, 0, make_init_part()))
            .is_none());

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.insert(peer, None, make_fin_message(&stream, u64::MAX))
        }));

        let result = result.expect("Out-of-range Fin should not panic");
        assert!(
            matches!(result, InsertResult::Pending),
            "Out-of-range Fin should be rejected as pending"
        );
        assert!(
            map.streams.is_empty(),
            "Stream should be evicted after out-of-range Fin"
        );
        assert!(
            map.closed_keys.peek(&(peer, stream)).is_some(),
            "Stream should be marked as evicted"
        );
    }

    #[test]
    fn test_per_peer_limit_independent_across_peers() {
        let peer_1 = PeerId::random();
        let peer_2 = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Peer 1 creates MAX_STREAMS_PER_PEER streams
        for i in 0..MAX_STREAMS_PER_PEER {
            let stream = make_stream_id(i as u8);
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(peer_1, msg);
        }

        // Peer 2 should also be able to create MAX_STREAMS_PER_PEER streams
        for i in 0..MAX_STREAMS_PER_PEER {
            let stream = make_stream_id(i as u8);
            let msg = make_message(&stream, 0, make_init_part());
            let result = map.must_insert(peer_2, msg);
            assert!(
                result.is_none(),
                "Peer 2 should be able to create stream {i}"
            );
        }

        if MAX_STREAMS_PER_PEER * 2 <= max_total_streams(NUM_VALIDATORS) {
            // Both peers should have their streams accepted
            assert_eq!(
                map.streams.len(),
                MAX_STREAMS_PER_PEER * 2,
                "Should have streams from both peers"
            );
        } else {
            // Total streams limit should have been enforced
            assert_eq!(
                map.streams.len(),
                max_total_streams(NUM_VALIDATORS),
                "Should have total streams limited to max_total_streams(NUM_VALIDATORS)"
            );
        }

        // Both peers should now be at their limit
        let overflow_stream = make_stream_id(255);
        let overflow_msg_p1 = make_message(&overflow_stream, 0, make_init_part());
        assert!(
            map.must_insert(peer_1, overflow_msg_p1).is_none(),
            "Peer 1 should be rejected"
        );

        let overflow_msg_p2 = make_message(&overflow_stream, 0, make_init_part());
        assert!(
            map.must_insert(peer_2, overflow_msg_p2).is_none(),
            "Peer 2 should be rejected"
        );
    }

    #[test]
    fn test_stream_age_eviction() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);
        let stream_2 = make_stream_id(102);
        let stream_3 = make_stream_id(103);

        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Create first stream
        let msg1 = make_message(&stream_1, 0, make_init_part());
        map.must_insert(peer_1, msg1);
        assert_eq!(map.streams.len(), 1);

        // Manually set the created_at time to be older than MAX_STREAM_AGE
        if let Some(state) = map.streams.get_mut(&(peer_1, stream_1.clone())) {
            state.created_at = Instant::now() - MAX_STREAM_AGE - Duration::from_secs(1);
        }

        // Create a second stream (this will not trigger eviction of the old one yet)
        let msg2 = make_message(&stream_2, 0, make_init_part());
        map.must_insert(peer_1, msg2);

        // The old stream should not have been evicted
        assert!(
            map.streams.contains_key(&(peer_1, stream_1.clone())),
            "Old stream should not have been evicted yet"
        );
        assert!(
            map.streams.contains_key(&(peer_1, stream_2.clone())),
            "New stream should be present"
        );

        // Set last_eviction far enough in the past to force eviction check
        map.last_eviction = Instant::now() - MAX_STREAM_AGE - Duration::from_secs(1);

        // Create a third stream to trigger eviction of the old one
        let msg3 = make_message(&stream_3, 0, make_init_part());
        map.must_insert(peer_1, msg3);

        // The old stream should have been evicted
        assert!(
            !map.streams.contains_key(&(peer_1, stream_1)),
            "Old stream should have been evicted"
        );
        assert!(
            map.streams.contains_key(&(peer_1, stream_2)),
            "Second stream should be present"
        );
        assert!(
            map.streams.contains_key(&(peer_1, stream_3)),
            "New stream should be present"
        );
    }

    #[test]
    fn test_total_streams_limit_eviction() {
        // Use a small validator count so we can fill the global cap easily.
        let num_validators = 4;
        let cap = max_total_streams(num_validators);
        let mut map = PartStreamsMap::new(Height::new(1), num_validators, 1);

        // One peer opens 2 streams (more than any other peer).
        let busy_peer = PeerId::random();
        for i in 0..2u8 {
            let stream = make_stream_id(i);
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(busy_peer, msg);
        }

        // Make its first stream the oldest.
        let oldest_stream = make_stream_id(0);
        let oldest_key = (busy_peer, oldest_stream.clone());
        map.streams.get_mut(&oldest_key).unwrap().created_at =
            Instant::now() - Duration::from_secs(100);

        // Fill the remaining capacity with 1-stream peers.
        #[allow(clippy::arithmetic_side_effects)]
        for _ in 0..cap - 2 {
            let peer = PeerId::random();
            let stream = make_stream_id(0);
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(peer, msg);
        }
        assert_eq!(map.streams.len(), cap);

        // One more stream from a new peer triggers eviction.
        let new_peer = PeerId::random();
        let new_stream = make_stream_id(0);
        let new_msg = make_message(&new_stream, 0, make_init_part());
        map.must_insert(new_peer, new_msg);

        // Cap preserved: evicted one, added one.
        assert_eq!(map.streams.len(), cap);

        // The busiest peer's oldest stream should have been evicted.
        assert!(
            !map.streams.contains_key(&oldest_key),
            "Oldest stream from the busiest peer should have been evicted"
        );

        // The new stream should be present.
        assert!(
            map.streams.contains_key(&(new_peer, new_stream)),
            "New stream should be present"
        );
    }

    /// Global-cap eviction must pick its victim before the new stream is
    /// counted. When every occupant has one stream and the highest-`PeerId`
    /// relay brings the only new stream, a post-insert count would tie at one
    /// and `max_by_key` would close the stream just admitted.
    #[test]
    fn test_global_cap_does_not_evict_stream_just_admitted() {
        let num_validators = 1;
        let cap = max_total_streams(num_validators);
        assert_eq!(cap, MAX_STREAMS_PER_PEER);

        let mut peers: Vec<PeerId> = (0..=cap).map(|_| PeerId::random()).collect();
        peers.sort();
        let relay = peers[cap];
        let publisher = peers[0];
        let expected_victim_peer = peers[cap - 1];

        let mut map = PartStreamsMap::new(Height::new(1), num_validators, 1);
        let mut prior_keys = Vec::with_capacity(cap);
        for (i, &peer) in peers[..cap].iter().enumerate() {
            let stream = make_stream_id(i as u8);
            map.must_insert(peer, make_message(&stream, 0, make_init_part()));
            prior_keys.push((peer, stream));
        }
        assert_eq!(map.streams.len(), cap);

        let new_stream = make_stream_id(255);
        let new_key = (publisher, new_stream.clone());
        map.must_insert_relayed(
            relay,
            publisher,
            make_message(&new_stream, 0, make_init_part()),
        );

        assert_eq!(map.streams.len(), cap);
        assert!(
            map.streams.contains_key(&new_key),
            "stream just admitted must remain after global-cap eviction"
        );
        assert!(
            !map.is_closed(publisher, &new_stream),
            "stream just admitted must not be closed"
        );

        let expected_victim = prior_keys
            .iter()
            .find(|(peer, _)| *peer == expected_victim_peer)
            .expect("cap fill includes the pre-insert tie-winner peer");
        assert!(
            !map.streams.contains_key(expected_victim),
            "pre-insert busiest-peer tie-winner's stream must be evicted"
        );
        assert!(map.is_closed(expected_victim.0, &expected_victim.1));

        let events = map.take_events();
        assert_eq!(events.count(StreamLimitReason::GlobalEvict), 1);
        assert_eq!(events.count(StreamLimitReason::PerPeerEvict), 0);
    }

    #[test]
    fn test_eviction_targets_busiest_peer_not_globally_oldest() {
        // 3 validators, cap = 3 * 4 = 12 streams.
        let num_validators = 3;
        let cap = max_total_streams(num_validators);
        let mut map = PartStreamsMap::new(Height::new(1), num_validators, 1);

        // Peer A opens 1 stream and we make it the globally oldest.
        let peer_a = PeerId::random();
        let stream_a = make_stream_id(0);
        let msg = make_message(&stream_a, 0, make_init_part());
        map.must_insert(peer_a, msg);
        map.streams
            .get_mut(&(peer_a, stream_a.clone()))
            .unwrap()
            .created_at = Instant::now() - Duration::from_secs(200);

        // Peer B opens 4 streams — the per-peer maximum.
        let peer_b = PeerId::random();
        for i in 0..MAX_STREAMS_PER_PEER as u8 {
            let stream = make_stream_id(i);
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(peer_b, msg);
        }

        // Make peer B's first stream older than all of its other streams
        // but still newer than peer A's stream.
        let peer_b_oldest = make_stream_id(0);
        map.streams
            .get_mut(&(peer_b, peer_b_oldest.clone()))
            .unwrap()
            .created_at = Instant::now() - Duration::from_secs(100);

        // Fill the rest of the cap with single-stream peers.
        #[allow(clippy::arithmetic_side_effects)]
        let remaining = cap - 1 - MAX_STREAMS_PER_PEER;
        for i in 0..remaining {
            let peer = PeerId::random();
            let stream = make_stream_id(i as u8);
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(peer, msg);
        }
        assert_eq!(map.streams.len(), cap);

        // Trigger eviction by inserting one more stream.
        let new_peer = PeerId::random();
        let new_stream = make_stream_id(0);
        map.must_insert(new_peer, make_message(&new_stream, 0, make_init_part()));

        assert_eq!(map.streams.len(), cap);

        // Peer A's stream is the globally oldest, but peer B is the busiest.
        // The eviction policy targets peer B's oldest stream, not peer A's.
        assert!(
            map.streams.contains_key(&(peer_a, stream_a)),
            "Peer A's stream should be preserved despite being the globally oldest"
        );
        assert!(
            !map.streams.contains_key(&(peer_b, peer_b_oldest)),
            "Peer B's oldest stream should have been evicted (busiest peer)"
        );
    }

    #[test]
    fn test_zero_validators_uses_per_peer_floor() {
        // With zero validators the cap must floor at MAX_STREAMS_PER_PEER so the
        // map is usable during the pre-validator-set startup window.
        let map = PartStreamsMap::new(Height::new(1), 0, 1);
        assert_eq!(map.max_total_streams, MAX_STREAMS_PER_PEER);
        assert_eq!(max_total_streams(0), MAX_STREAMS_PER_PEER);
    }

    #[test]
    fn test_set_num_validators_grows_cap() {
        let mut map = PartStreamsMap::new(Height::new(1), 0, 1);
        assert_eq!(map.max_total_streams, MAX_STREAMS_PER_PEER);

        map.set_num_validators(25);
        assert_eq!(map.max_total_streams, MAX_STREAMS_PER_PEER * 25);
    }

    #[test]
    fn test_set_num_validators_shrinks_cap_and_trims_over_cap_streams() {
        // Start with a generous cap and populate it with streams from many peers.
        let num_validators = 10;
        let cap = max_total_streams(num_validators);
        let mut map = PartStreamsMap::new(Height::new(1), num_validators, 1);

        for i in 0..cap {
            let peer = PeerId::random();
            let stream = make_stream_id_u16(i as u16);
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(peer, msg);
        }
        assert_eq!(map.streams.len(), cap);

        // Shrinking the validator set reduces the cap; existing streams above
        // the new cap must be trimmed in place.
        let new_num_validators = 3;
        let new_cap = max_total_streams(new_num_validators);
        map.set_num_validators(new_num_validators);

        assert_eq!(map.max_total_streams, new_cap);
        assert_eq!(
            map.streams.len(),
            new_cap,
            "streams.len() must be clamped to the new cap after shrinkage"
        );
    }

    #[test]
    fn test_busiest_peer_tie_breaking_is_deterministic() {
        // Two peers with equal stream counts. The BTreeMap-based implementation
        // must pick the larger PeerId (max_by_key returns the last tied element
        // in sorted order) regardless of insertion order.
        let peer_a = PeerId::random();
        let peer_b = PeerId::random();
        let expected = peer_a.max(peer_b);

        for insertion_order in [[peer_a, peer_b], [peer_b, peer_a]] {
            let mut map = PartStreamsMap::new(Height::new(1), 10, 1);
            for peer in insertion_order {
                for i in 0..2u8 {
                    let stream = make_stream_id(i);
                    map.must_insert(peer, make_message(&stream, 0, make_init_part()));
                }
            }
            assert_eq!(
                map.busiest_peer(),
                Some(expected),
                "busiest_peer must return the larger PeerId when counts tie"
            );
        }
    }

    #[test]
    fn test_completed_streams_dont_count_toward_limits() {
        let peer_1 = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Create and complete MAX_STREAMS_PER_PEER streams
        for i in 0..MAX_STREAMS_PER_PEER {
            let stream = make_stream_id(i as u8);

            // Send complete stream
            let init = make_message(&stream, 0, make_init_part());
            let fin_part = make_message(&stream, 1, make_fin_part());
            let fin = make_fin_message(&stream, 2);

            map.must_insert(peer_1, init);
            map.must_insert(peer_1, fin_part);
            map.must_insert(peer_1, fin);
        }

        // All streams should be completed and removed
        assert_eq!(
            map.streams.len(),
            0,
            "All completed streams should be removed"
        );

        // Should be able to create MAX_STREAMS_PER_PEER new streams
        for i in 0..MAX_STREAMS_PER_PEER {
            let stream = make_stream_id((i + 100) as u8);
            let msg = make_message(&stream, 0, make_init_part());
            assert!(
                map.must_insert(peer_1, msg).is_none(),
                "Should accept new stream {i} after previous ones completed"
            );
        }

        assert_eq!(
            map.streams.len(),
            MAX_STREAMS_PER_PEER,
            "Should have MAX_STREAMS_PER_PEER new streams"
        );
    }

    #[test]
    fn test_evict_old_streams_removes_all_expired() {
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
        let peer = PeerId::random();

        // Create 3 streams, 2 old and 1 new
        for i in 0..3 {
            let stream = make_stream_id(i);
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(peer, msg);
        }

        // Age first two streams
        for i in 0..2 {
            let stream = make_stream_id(i);
            if let Some(state) = map.streams.get_mut(&(peer, stream)) {
                state.created_at = Instant::now() - MAX_STREAM_AGE - Duration::from_secs(1);
            }
        }

        // No eviction yet because `last_eviction` is recent
        map.last_eviction = Instant::now();

        let stream_2 = make_stream_id(2);
        let msg = make_message(&stream_2, 1, make_data_part(1));
        map.must_insert(peer, msg);

        // Should still have all 3 streams
        assert_eq!(map.streams.len(), 3);

        // Now trigger eviction by setting `last_eviction` far in the past
        map.last_eviction = Instant::now() - MAX_STREAM_AGE - Duration::from_secs(1);

        // Trigger eviction by inserting new message into remaining stream
        let msg = make_message(&stream_2, 1, make_data_part(2));
        map.must_insert(peer, msg);

        // Should only have 1 stream left
        assert_eq!(map.streams.len(), 1);
        assert!(map.streams.contains_key(&(peer, stream_2)));
    }

    #[test]
    fn test_message_limit_independent_across_streams() {
        let peer = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Fill first stream to capacity
        let stream_1 = make_stream_id(1);
        for i in 0..MAX_MESSAGES_PER_STREAM {
            let msg = make_message(&stream_1, i as u64, make_data_part(i as u8));
            map.must_insert(peer, msg);
        }

        // Second stream should still accept messages
        let stream_2 = make_stream_id(2);
        let msg = make_message(&stream_2, 0, make_init_part());
        assert!(
            map.must_insert(peer, msg).is_none(),
            "Second stream should accept messages despite first being at limit"
        );
    }

    #[test]
    fn test_evicted_stream_rejects_new_messages() {
        let peer_1 = PeerId::random();
        let stream_1 = make_stream_id(101);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Send Init
        let init_msg = make_message(&stream_1, 0, make_init_part());
        map.must_insert(peer_1, init_msg);

        // Exceed message limit to trigger eviction
        for i in 1..=MAX_MESSAGES_PER_STREAM {
            let msg = make_message(&stream_1, i as u64, make_data_part(i as u8));
            map.must_insert(peer_1, msg);
        }

        // Verify stream was evicted
        assert_eq!(map.streams.len(), 0, "Stream should be evicted");

        // Try to send another message to the same stream
        let new_msg = make_message(
            &stream_1,
            (MAX_MESSAGES_PER_STREAM + 1) as u64,
            make_data_part(99),
        );
        let result = map.must_insert(peer_1, new_msg);

        assert!(
            result.is_none(),
            "Message to evicted stream should be rejected"
        );
        assert_eq!(
            map.streams.len(),
            0,
            "No new stream should be created for evicted stream"
        );
    }

    #[test]
    fn test_stream_id_init_height_mismatch_rejected() {
        let peer_1 = PeerId::random();
        let stream_1 = new_stream_id(Height::new(5), Round::new(0), 101);
        let mut map = PartStreamsMap::new(Height::new(5), NUM_VALIDATORS, 1);

        // Send Init message whose payload height disagrees with stream_id.
        let mut init_part = make_init_part();
        if let ProposalPart::Init(ref mut init) = init_part {
            init.height = Height::new(3);
        }
        let init_msg = make_message(&stream_1, 0, init_part);
        let result = map.insert(peer_1, None, init_msg);

        assert!(matches!(
            result,
            InsertResult::Invalid(InsertError::StreamIdHeightMismatch {
                stream_height,
                init_height,
            }) if stream_height == Height::new(5) && init_height == Height::new(3)
        ));
        assert_eq!(map.streams.len(), 0, "Mismatched stream should be evicted");
        assert!(
            map.closed_keys.peek(&(peer_1, stream_1)).is_some(),
            "Mismatched stream should be marked as evicted"
        );
    }

    #[test]
    fn test_stale_lone_data_parts_do_not_starve_current_proposal() {
        // Regression guard: stale lone non-Init parts (e.g. old proposal parts
        // re-circulating on gossipsub) must not consume a peer's per-peer stream
        // budget, so a proposer's current-height proposal is always admitted.
        // `insert` rejects parts whose stream_id-encoded height is below
        // `current_height` up front, before they can occupy a slot.
        let peer = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(100), NUM_VALIDATORS, 1);

        // Each stale stream carries only a lone data part (no Init at sequence 0);
        // the stream_id still encodes the old height, so it must be rejected.
        for nonce in 0..MAX_STREAMS_PER_PEER as u32 {
            let stream_id = new_stream_id(Height::new(90 + nonce as u64), Round::new(0), nonce);
            let data_msg = make_message(&stream_id, 1, make_data_part(nonce as u8));
            assert!(matches!(
                map.insert(peer, None, data_msg),
                InsertResult::Stale
            ));
        }

        assert_eq!(
            map.streams.len(),
            0,
            "Stale lone-data streams must be rejected up front, not lingering"
        );
        assert_eq!(map.peer_streams_count(peer), 0);

        // The legitimate current-height proposal (carrying a real Init) must be
        // admitted because no stale stream is occupying the per-peer budget.
        let mut init_part = make_init_part();
        if let ProposalPart::Init(ref mut init) = init_part {
            init.height = Height::new(100);
        }
        let current_id =
            new_stream_id(Height::new(100), Round::new(0), MAX_STREAMS_PER_PEER as u32);
        let init_msg = make_message(&current_id, 0, init_part);

        assert!(
            map.must_insert(peer, init_msg).is_none(),
            "Current proposal Init is incomplete on its own"
        );
        assert_eq!(
            map.streams.len(),
            1,
            "Current-height Init stream must be admitted"
        );
        assert_eq!(map.peer_streams_count(peer), 1);
    }

    #[test]
    fn test_height_advance_purges_tracked_stale_streams() {
        // A stream created while its height was current becomes stale once the
        // node advances. Such streams must be purged on the height advance so
        // they stop consuming the proposer's per-peer budget, instead of
        // lingering (and potentially starving the current proposal) until the
        // age sweep.
        let peer = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(10), NUM_VALIDATORS, 1);

        // Fill the peer's budget with incomplete lone-data streams at the
        // current height — each lingers because it carries no Init yet.
        for nonce in 0..MAX_STREAMS_PER_PEER as u32 {
            let stream_id = new_stream_id(Height::new(10), Round::new(0), nonce);
            let data = make_message(&stream_id, 1, make_data_part(nonce as u8));
            assert!(map.must_insert(peer, data).is_none());
        }
        assert_eq!(map.peer_streams_count(peer), MAX_STREAMS_PER_PEER);

        // Advancing past those heights must purge them.
        map.set_current_height(Height::new(11));
        assert_eq!(
            map.streams.len(),
            0,
            "stale tracked streams must be purged on height advance"
        );

        // The peer's current-height proposal is now admitted.
        let mut init_part = make_init_part();
        if let ProposalPart::Init(ref mut init) = init_part {
            init.height = Height::new(11);
        }
        let current = new_stream_id(Height::new(11), Round::new(0), 0);
        let init_msg = make_message(&current, 0, init_part);
        assert!(map.must_insert(peer, init_msg).is_none());
        assert_eq!(
            map.streams.len(),
            1,
            "current-height proposal must be admitted"
        );
        assert_eq!(map.peer_streams_count(peer), 1);
    }

    #[test]
    fn test_complete_on_stream_id_init_height_mismatch_returns_invalid() {
        // A stream can complete on the Init insert if Init arrives last. Even
        // then, a stream_id/Init height disagreement is peer misbehaviour.
        let peer = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(10), NUM_VALIDATORS, 1);
        let stream = new_stream_id(Height::new(10), Round::new(0), 0);

        // Fin parts arrive first; height stays unknown so the stream is kept.
        assert!(matches!(
            map.insert(peer, None, make_message(&stream, 1, make_fin_part())),
            InsertResult::Pending
        ));
        assert!(matches!(
            map.insert(peer, None, make_fin_message(&stream, 2)),
            InsertResult::Pending
        ));

        // Init arrives last with a mismatched payload height, completing the stream.
        let mut init_part = make_init_part();
        if let ProposalPart::Init(ref mut init) = init_part {
            init.height = Height::new(3);
        }
        let result = map.insert(peer, None, make_message(&stream, 0, init_part));
        assert!(matches!(
            result,
            InsertResult::Invalid(InsertError::StreamIdHeightMismatch {
                stream_height,
                init_height,
            }) if stream_height == Height::new(10) && init_height == Height::new(3)
        ));
        assert_eq!(map.streams.len(), 0, "completed stream must be removed");
        assert!(
            map.closed_keys.peek(&(peer, stream)).is_some(),
            "Mismatched stream should be marked as evicted"
        );
    }

    #[test]
    fn test_evicted_set_retained_across_eviction_cycles() {
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
        let peer = PeerId::random();

        // Create and evict a stream by exceeding message limit
        let stream = make_stream_id(1);
        for i in 0..=MAX_MESSAGES_PER_STREAM {
            let msg = make_message(&stream, i as u64, make_data_part(i as u8));
            map.must_insert(peer, msg);
        }

        assert!(
            !map.closed_keys.is_empty(),
            "Evicted set should contain entries"
        );

        // Simulate time passing beyond MAX_STREAM_AGE and trigger eviction cycle
        map.last_eviction = Instant::now() - MAX_STREAM_AGE - Duration::from_secs(1);
        map.evict_old_streams();

        // Evicted entries should be retained — the LRU is self-bounding
        assert!(
            !map.closed_keys.is_empty(),
            "Evicted set should be retained across eviction cycles"
        );
    }

    #[test]
    fn test_oversized_chunk_rejected() {
        let peer = PeerId::random();
        let stream = make_stream_id(1);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        let init_msg = make_message(&stream, 0, make_init_part());
        map.insert(peer, None, init_msg);

        // Send a data chunk exceeding CHUNK_SIZE
        let oversized = make_data_part_with_size(CHUNK_SIZE + 1);
        let msg = make_message(&stream, 1, oversized);
        let result = map.insert(peer, None, msg);

        assert!(
            matches!(result, InsertResult::Pending),
            "Oversized chunk should be rejected"
        );
        assert!(
            map.streams.is_empty(),
            "Stream should be evicted after oversized chunk"
        );
        assert!(
            map.closed_keys.peek(&(peer, stream)).is_some(),
            "Stream should be marked as evicted"
        );
    }

    #[test]
    fn test_normal_chunk_accepted() {
        let peer = PeerId::random();
        let stream = make_stream_id(1);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        let init_msg = make_message(&stream, 0, make_init_part());
        map.insert(peer, None, init_msg);

        // CHUNK_SIZE - 1 should be accepted
        let under_limit = make_data_part_with_size(CHUNK_SIZE - 1);
        let msg = make_message(&stream, 1, under_limit);
        map.insert(peer, None, msg);
        assert_eq!(map.streams.len(), 1, "Under-limit chunk should be accepted");

        // Data chunk exactly at CHUNK_SIZE should be accepted
        let at_limit = make_data_part_with_size(CHUNK_SIZE);
        let msg = make_message(&stream, 2, at_limit);
        let result = map.insert(peer, None, msg);

        assert!(
            matches!(result, InsertResult::Pending),
            "Stream should not be complete yet"
        );
        assert_eq!(map.streams.len(), 1, "Stream should still be active");
    }

    #[test]
    fn test_non_data_parts_not_subject_to_size_check() {
        let peer = PeerId::random();
        let stream = make_stream_id(1);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Init and Fin are not Data variants, so they bypass the byte limit
        let init_msg = make_message(&stream, 0, make_init_part());
        map.insert(peer, None, init_msg);
        assert_eq!(map.streams.len(), 1, "Init should be accepted");

        let fin_part_msg = make_message(&stream, 1, make_fin_part());
        map.insert(peer, None, fin_part_msg);
        assert_eq!(map.streams.len(), 1, "Fin part should be accepted");

        let fin_msg = make_fin_message(&stream, 2);
        let result = map.insert(peer, None, fin_msg);

        assert!(
            matches!(result, InsertResult::Complete(_)),
            "Stream should complete — Init/Fin are not subject to chunk size limit"
        );
    }

    #[test]
    fn test_invalid_stream_id_length_rejected() {
        let peer = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        // Too short
        let short = StreamId::new(vec![0x01; 8].into());
        let msg = make_message(&short, 0, make_init_part());
        assert!(matches!(
            map.insert(peer, None, msg),
            InsertResult::Invalid(InsertError::InvalidStreamIdLength {
                actual: 8,
                expected: 16
            })
        ));
        assert!(map.streams.is_empty(), "short stream_id should be rejected");

        // Too long
        let long = StreamId::new(vec![0x01; 1024].into());
        let msg = make_message(&long, 0, make_init_part());
        assert!(matches!(
            map.insert(peer, None, msg),
            InsertResult::Invalid(InsertError::InvalidStreamIdLength {
                actual: 1024,
                expected: 16
            })
        ));
        assert!(map.streams.is_empty(), "long stream_id should be rejected");

        // Empty
        let empty = StreamId::new(vec![].into());
        let msg = make_message(&empty, 0, make_init_part());
        assert!(matches!(
            map.insert(peer, None, msg),
            InsertResult::Invalid(InsertError::InvalidStreamIdLength {
                actual: 0,
                expected: 16
            })
        ));
        assert!(map.streams.is_empty(), "empty stream_id should be rejected");

        // Exactly 16 bytes — accepted
        let valid = new_stream_id(Height::new(1), Round::new(0), 0x01);
        let msg = make_message(&valid, 0, make_init_part());
        assert!(map.must_insert(peer, msg).is_none()); // not complete, but accepted
        assert_eq!(map.streams.len(), 1, "valid stream_id should be accepted");
    }

    #[test]
    fn test_evicted_set_capped() {
        let peer = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(100), NUM_VALIDATORS, 1);

        // Send many Init messages whose payload height disagrees with the
        // current-height stream ID. Each mismatch is rejected, evicted, and
        // recorded in the evicted set.
        let count = MAX_CLOSED_STREAMS + 500;
        for i in 0..count {
            let mut init = make_init_part();
            if let ProposalPart::Init(ref mut part) = init {
                part.height = Height::new(1);
            }

            let stream = new_stream_id(Height::new(100), Round::new(0), i as u32);
            let msg = make_message(&stream, 0, init);
            assert!(matches!(
                map.insert(peer, None, msg),
                InsertResult::Invalid(InsertError::StreamIdHeightMismatch { .. })
            ));

            assert!(
                map.closed_keys.len() <= MAX_CLOSED_STREAMS,
                "Evicted set should never exceed MAX_CLOSED_STREAMS, got {}",
                map.closed_keys.len()
            );
        }

        // After the loop, evicted should have been cleared at least once
        assert!(
            map.closed_keys.len() <= MAX_CLOSED_STREAMS,
            "Evicted set should be bounded, got {}",
            map.closed_keys.len()
        );

        // Map should still function correctly after clearing.
        // Use a new peer and a current-height stream so it isn't stale-evicted.
        let peer2 = PeerId::random();
        let stream = new_stream_id(Height::new(100), Round::new(0), 0xFF);
        let mut init_part = make_init_part();
        if let ProposalPart::Init(ref mut part) = init_part {
            part.height = Height::new(100);
        }
        let init = make_message(&stream, 0, init_part);
        let data = make_message(&stream, 1, make_fin_part());
        let fin = make_fin_message(&stream, 2);

        assert!(map.must_insert(peer2, init).is_none());
        assert!(map.must_insert(peer2, data).is_none());
        assert!(
            map.must_insert(peer2, fin).is_some(),
            "Map should still complete streams after evicted set clearing"
        );
    }

    #[test]
    fn test_global_eviction_spares_low_volume_peer_when_others_saturate_cap() {
        // Small validator set so the global cap is easy to saturate and we
        // can exercise the global-eviction path.
        let num_validators = 3;
        let cap = max_total_streams(num_validators);
        let saturating_peers_num = 2;
        let mut map = PartStreamsMap::new(Height::new(1), num_validators, 1);
        let mut stream_id: u16 = 0;

        // Low-volume peer starts a single stream.
        let low_volume_peer = PeerId::random();
        let low_volume_stream = make_stream_id_u16(stream_id);
        let msg_init = make_message(&low_volume_stream, 0, make_init_part());
        let msg_part = make_message(&low_volume_stream, 1, make_data_part(0x42));
        stream_id += 1;
        assert!(
            map.must_insert(low_volume_peer, msg_init).is_none(),
            "Init message on the low-volume stream should be accepted"
        );

        // Make it the globally oldest stream so a naive FIFO policy would
        // target it first.
        let low_volume_key = (low_volume_peer, low_volume_stream.clone());
        map.streams.get_mut(&low_volume_key).unwrap().created_at =
            Instant::now() - Duration::from_secs(100);

        // Saturating peers each try to open MAX_STREAMS_PER_PEER + 5 streams;
        // the per-peer limit caps each at MAX_STREAMS_PER_PEER.
        let mut saturating_peers = Vec::with_capacity(saturating_peers_num);
        for _ in 0..saturating_peers_num {
            let peer_id = PeerId::random();
            saturating_peers.push(peer_id);
            #[allow(clippy::arithmetic_side_effects)]
            for _ in 0..MAX_STREAMS_PER_PEER + 5 {
                let stream = make_stream_id_u16(stream_id);
                stream_id += 1;
                let msg = make_message(&stream, 0, make_init_part());
                map.must_insert(peer_id, msg);
            }

            assert_eq!(map.peer_streams_count(peer_id), MAX_STREAMS_PER_PEER);
        }

        // Fill the remaining capacity with 1-stream peers so the pool is at
        // the global cap and the next insert triggers global eviction.
        #[allow(clippy::arithmetic_side_effects)]
        let filler_needed = cap - map.streams.len();
        for _ in 0..filler_needed {
            let filler_peer = PeerId::random();
            let stream = make_stream_id_u16(stream_id);
            stream_id += 1;
            let msg = make_message(&stream, 0, make_init_part());
            map.must_insert(filler_peer, msg);
        }
        assert_eq!(map.streams.len(), cap, "Pool should be at the global cap");

        // A new peer's stream now triggers global eviction. The busiest-peer
        // policy must evict from a saturating peer, never the single-stream
        // low-volume peer (even though it owns the globally oldest stream).
        let new_peer = PeerId::random();
        let new_stream = make_stream_id_u16(stream_id);
        map.must_insert(new_peer, make_message(&new_stream, 0, make_init_part()));

        assert_eq!(map.streams.len(), cap, "Pool should still be at the cap");
        assert!(
            map.streams.contains_key(&low_volume_key),
            "The low-volume stream should be preserved despite being the globally oldest"
        );
        for peer_id in &saturating_peers {
            assert!(
                map.peer_streams_count(*peer_id) <= MAX_STREAMS_PER_PEER,
                "Saturating peers should remain bounded by MAX_STREAMS_PER_PEER"
            );
        }

        // Follow-up messages on the low-volume stream should still be accepted.
        assert!(
            map.must_insert(low_volume_peer, msg_part).is_none(),
            "Follow up message on the low-volume stream should be accepted"
        );
    }

    #[test]
    fn test_resurfaced_part_reopens_completed_stream_without_mark_closed() {
        // Documents the gap that `mark_closed` closes: after a stream completes
        // and is removed, a resurfaced non-`Init` straggler creates a fresh
        // `height = None` stream that escapes the staleness check and lingers,
        // holding a slot until the age timer reaps it.
        let peer = PeerId::random();
        let stream = make_stream_id(1);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        map.must_insert(peer, make_message(&stream, 0, make_init_part()));
        map.must_insert(peer, make_message(&stream, 1, make_fin_part()));
        assert!(map
            .must_insert(peer, make_fin_message(&stream, 2))
            .is_some());
        assert_eq!(map.streams.len(), 0, "completed stream is removed");

        // A resurfaced straggler (the original fin part) carries no height.
        let resurfaced = make_message(&stream, 1, make_fin_part());
        assert!(map.must_insert(peer, resurfaced).is_none());
        assert_eq!(
            map.streams.len(),
            1,
            "without mark_closed, a resurfaced straggler reopens a lingering stream"
        );
    }

    #[test]
    fn test_mark_closed_drops_resurfaced_part() {
        // With the completed key marked closed, the same resurfaced straggler is
        // dropped at the front of `insert` and never reopens a slot.
        let peer = PeerId::random();
        let stream = make_stream_id(1);
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        map.must_insert(peer, make_message(&stream, 0, make_init_part()));
        map.must_insert(peer, make_message(&stream, 1, make_fin_part()));
        assert!(map
            .must_insert(peer, make_fin_message(&stream, 2))
            .is_some());
        assert_eq!(map.streams.len(), 0, "completed stream is removed");

        map.mark_closed(peer, stream.clone());

        let resurfaced = make_message(&stream, 1, make_fin_part());
        assert!(map.must_insert(peer, resurfaced).is_none());
        assert_eq!(
            map.streams.len(),
            0,
            "a closed key must not reopen a stream"
        );
        assert!(
            map.closed_keys.peek(&(peer, stream)).is_some(),
            "key should be recorded as closed"
        );
    }

    #[test]
    fn test_mark_closed_does_not_count_toward_per_peer_limit() {
        // Closed keys live in the LRU, not in `streams`, so they never consume a
        // per-peer slot.
        let peer = PeerId::random();
        let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

        for i in 0..MAX_STREAMS_PER_PEER as u8 {
            map.mark_closed(peer, make_stream_id(i));
        }
        assert_eq!(map.peer_streams_count(peer), 0);

        // A brand-new stream is still accepted despite the closed keys.
        let fresh = make_stream_id(200);
        assert!(map
            .must_insert(peer, make_message(&fresh, 0, make_init_part()))
            .is_none());
        assert_eq!(map.streams.len(), 1);
    }

    // --- Property-Based Tests ---

    proptest! {
        #[test]
        fn prop_per_peer_stream_limit_never_exceeded(
            stream_attempts in prop::collection::vec(any::<u8>(), 1..50)
        ) {
            let peer = PeerId::random();
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Try to create streams using different IDs
            for stream_id_byte in stream_attempts {
                let stream = make_stream_id(stream_id_byte);
                let msg = make_message(&stream, 0, make_init_part());
                map.must_insert(peer, msg);

                // Count how many streams this peer has
                let peer_stream_count = map.peer_streams_count(peer);

                // Should never exceed the limit
                prop_assert!(
                    peer_stream_count <= MAX_STREAMS_PER_PEER,
                    "Peer stream count {} exceeded limit {}",
                    peer_stream_count,
                    MAX_STREAMS_PER_PEER
                );
            }
        }

        #[test]
        fn prop_per_stream_message_limit_never_exceeded(
            message_count in 1..500usize
        ) {
            let peer = PeerId::random();
            let stream = make_stream_id(1);
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Try to send many messages to the same stream
            for i in 0..message_count {
                let msg = make_message(&stream, i as u64, make_data_part((i % 256) as u8));
                map.must_insert(peer, msg);

                // Check the stream state if it still exists
                if let Some(state) = map.streams.get(&(peer, stream.clone())) {
                    prop_assert!(
                        state.message_count <= MAX_MESSAGES_PER_STREAM,
                        "Stream message count {} exceeded limit {}",
                        state.message_count,
                        MAX_MESSAGES_PER_STREAM
                    );
                }
            }
        }

        #[test]
        fn prop_total_streams_limit_never_exceeded(
            peer_count in 1..50usize,
            streams_per_peer in 1..=MAX_STREAMS_PER_PEER
        ) {
            // Use a small validator count so that `peer_count * streams_per_peer`
            // can exceed the global cap and actually exercise global eviction.
            let num_validators = 10;
            let cap = max_total_streams(num_validators);
            let mut map = PartStreamsMap::new(Height::new(1), num_validators, 1);
            let mut peers = Vec::new();

            // Generate unique peers
            for _ in 0..peer_count {
                peers.push(PeerId::random());
            }

            // Try to create multiple streams for each peer
            for peer in &peers {
                for stream_idx in 0..streams_per_peer {
                    let stream = make_stream_id_u16(stream_idx as u16);
                    let msg = make_message(&stream, 0, make_init_part());
                    map.must_insert(*peer, msg);

                    // Total streams should never exceed the limit
                    prop_assert!(
                        map.streams.len() <= cap,
                        "Total stream count {} exceeded limit {}",
                        map.streams.len(),
                        cap
                    );
                }
            }
        }

        #[test]
        fn prop_stream_age_eviction_works(
            stream_count in 1..=MAX_STREAMS_PER_PEER
        ) {
            let peer = PeerId::random();
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Create streams
            for i in 0..stream_count {
                let stream = make_stream_id(i as u8);
                let msg = make_message(&stream, 0, make_init_part());
                map.must_insert(peer, msg);
            }

            let initial_count = map.streams.len();

            // Age all streams beyond MAX_STREAM_AGE
            for state in map.streams.values_mut() {
                state.created_at = Instant::now() - MAX_STREAM_AGE - Duration::from_secs(1);
            }

            // Set last eviction time far in the past to force eviction on next insert
            map.last_eviction = Instant::now() - MAX_STREAM_AGE - Duration::from_secs(1);

            // Trigger eviction by inserting a new stream
            let new_stream = make_stream_id(255);
            let msg = make_message(&new_stream, 0, make_init_part());
            map.must_insert(peer, msg);

            // All old streams should be evicted, only the new one should remain
            prop_assert!(
                map.streams.len() <= 1,
                "Expected at most 1 stream after aging {}, but found {}",
                initial_count,
                map.streams.len()
            );
        }

        #[test]
        fn prop_completed_streams_are_removed(
            completion_count in 1..20usize
        ) {
            let peer = PeerId::random();
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Complete multiple streams
            for i in 0..completion_count {
                let stream = make_stream_id(i as u8);

                // Send complete stream: init, data, fin_part, fin
                let init = make_message(&stream, 0, make_init_part());
                let data = make_message(&stream, 1, make_data_part(42));
                let fin_part = make_message(&stream, 2, make_fin_part());
                let fin = make_fin_message(&stream, 3);

                map.must_insert(peer, init);
                map.must_insert(peer, data);
                map.must_insert(peer, fin_part);
                map.must_insert(peer, fin);
            }

            // All completed streams should be removed
            prop_assert_eq!(
                map.streams.len(),
                0,
                "Expected all completed streams to be removed, but {} remain",
                map.streams.len()
            );
        }

        #[test]
        fn prop_limits_independent_across_peers(
            peer_count in 2..10usize
        ) {
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
            let mut peers = Vec::new();

            // Generate unique peers
            for _ in 0..peer_count {
                peers.push(PeerId::random());
            }

            // Each peer creates streams up to their limit
            for peer in &peers {
                for i in 0..MAX_STREAMS_PER_PEER {
                    let stream = make_stream_id(i as u8);
                    let msg = make_message(&stream, 0, make_init_part());
                    map.must_insert(*peer, msg);
                }
            }

            // Verify each peer's stream count independently
            for peer in &peers {
                let stream_count = map.peer_streams_count(*peer);

                prop_assert!(
                    stream_count <= MAX_STREAMS_PER_PEER,
                    "Peer stream count {} exceeded limit {} for peer {:?}",
                    stream_count,
                    MAX_STREAMS_PER_PEER,
                    peer
                );
            }

            // Also verify total doesn't exceed global limit
            prop_assert!(
                map.streams.len() <= max_total_streams(NUM_VALIDATORS),
                "Total stream count {} exceeded limit {}",
                map.streams.len(),
                max_total_streams(NUM_VALIDATORS)
            );
        }

        #[test]
        fn prop_incomplete_streams_remain_buffered(
            message_count in 1..10usize
        ) {
            let peer = PeerId::random();
            let stream = make_stream_id(1);
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Send incomplete stream (no Fin message)
            for i in 0..message_count {
                let msg = make_message(&stream, i as u64, make_data_part(i as u8));
                let result = map.must_insert(peer, msg);

                // Should never complete without Fin
                prop_assert!(
                    result.is_none(),
                    "Stream should not complete without Fin message"
                );
            }

            // Stream should still be in the map
            prop_assert!(
                map.streams.contains_key(&(peer, stream)),
                "Incomplete stream should remain buffered"
            );
        }

        #[test]
        fn prop_out_of_order_messages_complete_correctly(
            // Generate a shuffled sequence of indices
            seed in any::<u64>()
        ) {
            use rand::{SeedableRng, seq::SliceRandom};
            use rand::rngs::StdRng;

            let peer = PeerId::random();
            let stream = make_stream_id(1);
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Create messages in order
            let init = make_message(&stream, 0, make_init_part());
            let data = make_message(&stream, 1, make_data_part(42));
            let fin_part = make_message(&stream, 2, make_fin_part());
            let fin = make_fin_message(&stream, 3);

            let mut messages = [init, data, fin_part, fin];

            // Shuffle messages
            let mut rng = StdRng::seed_from_u64(seed);
            messages.shuffle(&mut rng);

            // Insert all but the last message
            for msg in &messages[..3] {
                let result = map.must_insert(peer, msg.clone());
                prop_assert!(
                    result.is_none(),
                    "Stream should not complete until all messages received"
                );
            }

            // Insert the last message, should complete
            let result = map.must_insert(peer, messages[3].clone());
            prop_assert!(
                result.is_some(),
                "Stream should complete when all messages received, regardless of order"
            );

            // Stream should be removed after completion
            prop_assert!(
                !map.streams.contains_key(&(peer, stream)),
                "Completed stream should be removed from map"
            );
        }

        #[test]
        fn prop_duplicate_sequences_ignored(
            message_count in 1..20usize,
            duplicate_indices in prop::collection::vec(0..20usize, 1..10)
        ) {
            let peer = PeerId::random();
            let stream = make_stream_id(1);
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Send initial messages
            for i in 0..message_count {
                let msg = make_message(&stream, i as u64, make_data_part(i as u8));
                map.must_insert(peer, msg);
            }

            let state_before = map.streams.get(&(peer, stream.clone()))
                .map(|s| s.message_count);

            // Send duplicate messages
            for &idx in &duplicate_indices {
                if idx < message_count {
                    let duplicate = make_message(&stream, idx as u64, make_data_part(99));
                    map.must_insert(peer, duplicate);
                }
            }

            // Message count should not increase from duplicates
            if let Some(state) = map.streams.get(&(peer, stream)) {
                prop_assert_eq!(
                    state.message_count,
                    state_before.unwrap_or(0),
                    "Duplicate messages should not increase message count"
                );
            }
        }

        #[test]
        fn prop_missing_parts_prevent_completion(
            total_parts in 5..15usize, // Need at least 5 parts: init, data1, data2, fin_part, fin
        ) {
            let peer = PeerId::random();
            let stream = make_stream_id(1);
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Choose a missing index in the middle of data parts (not init, not fin_part, not fin)
            // For total_parts=5: seq 0=init, 1=data, 2=data, 3=fin_part, 4=fin
            // We can skip seq 1 or 2
            let missing_index = 1 + (total_parts % 2); // Will be 1 or 2

            // Send init
            map.must_insert(peer, make_message(&stream, 0, make_init_part()));

            // Send data parts, skipping the missing one
            // Data parts go from seq 1 to seq (total_parts - 3)
            for i in 1..total_parts - 2 {
                if i != missing_index {
                    let msg = make_message(&stream, i as u64, make_data_part(i as u8));
                    map.must_insert(peer, msg);
                }
            }

            // Send fin_part and fin
            let fin_part = make_message(&stream, (total_parts - 2) as u64, make_fin_part());
            let fin = make_fin_message(&stream, (total_parts - 1) as u64);

            map.must_insert(peer, fin_part);
            let result = map.must_insert(peer, fin);

            // Should not complete with missing part
            prop_assert!(
                result.is_none(),
                "Stream should not complete with missing part at index {}",
                missing_index
            );

            // Stream should remain in map
            prop_assert!(
                map.streams.contains_key(&(peer, stream)),
                "Incomplete stream should remain in map"
            );
        }

        #[test]
        fn prop_multiple_interleaved_streams_independent(
            stream_count in 2..=MAX_STREAMS_PER_PEER,
            messages_per_stream in 2..10usize,
            seed in any::<u64>()
        ) {
            use rand::{SeedableRng, seq::SliceRandom};
            use rand::rngs::StdRng;

            let peer = PeerId::random();
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);
            let mut rng = StdRng::seed_from_u64(seed);

            // Create all messages for all streams
            let mut all_messages = Vec::new();

            for stream_idx in 0..stream_count {
                let stream = make_stream_id(stream_idx as u8);

                // Init
                all_messages.push((stream_idx, make_message(&stream, 0, make_init_part())));

                // Data parts
                for msg_idx in 1..messages_per_stream {
                    all_messages.push((
                        stream_idx,
                        make_message(&stream, msg_idx as u64, make_data_part(msg_idx as u8))
                    ));
                }

                // Fin part
                all_messages.push((
                    stream_idx,
                    make_message(&stream, messages_per_stream as u64, make_fin_part())
                ));

                // Fin
                all_messages.push((
                    stream_idx,
                    make_fin_message(&stream, (messages_per_stream + 1) as u64)
                ));
            }

            // Shuffle to interleave messages from different streams
            all_messages.shuffle(&mut rng);

            let mut completed = vec![false; stream_count];

            // Insert all messages
            for (stream_idx, msg) in all_messages {
                let result = map.must_insert(peer, msg);

                // Mark stream as completed if it returns a result
                if result.is_some() {
                    completed[stream_idx] = true;
                }
            }

            // All streams should have completed
            prop_assert!(
                completed.iter().all(|&c| c),
                "All streams should complete independently: {:?}",
                completed
            );

            // Map should be empty after all streams complete
            prop_assert_eq!(
                map.streams.len(),
                0,
                "Map should be empty after all streams complete"
            );
        }

        #[test]
        fn prop_stream_completion_requires_init_and_fin(
            has_init in any::<bool>(),
            has_fin in any::<bool>(),
            data_count in 1..10usize
        ) {
            let peer = PeerId::random();
            let stream = make_stream_id(1);
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            let mut seq = 0u64;

            // Conditionally send init
            if has_init {
                map.must_insert(peer, make_message(&stream, seq, make_init_part()));
                seq += 1;
            }

            // Send data parts
            for i in 0..data_count {
                map.must_insert(peer, make_message(&stream, seq, make_data_part(i as u8)));
                seq += 1;
            }

            // Conditionally send fin_part and fin
            let result = if has_fin {
                map.must_insert(peer, make_message(&stream, seq, make_fin_part()));
                seq += 1;
                map.must_insert(peer, make_fin_message(&stream, seq))
            } else {
                None
            };

            // Should only complete if both init and fin are present
            if has_init && has_fin {
                prop_assert!(
                    result.is_some(),
                    "Stream with init and fin should complete"
                );
            } else {
                prop_assert!(
                    result.is_none(),
                    "Stream without init={} or fin={} should not complete",
                    has_init,
                    has_fin
                );
            }
        }

        #[test]
        fn prop_message_limit_independent_across_streams(
            stream1_message_count in 1..MAX_MESSAGES_PER_STREAM,
            stream2_message_count in 1..(MAX_MESSAGES_PER_STREAM / 2),
        ) {
            let peer = PeerId::random();
            let mut map = PartStreamsMap::new(Height::new(1), NUM_VALIDATORS, 1);

            // Fill first stream up to its message count
            let stream_1 = make_stream_id(1);
            for i in 0..stream1_message_count {
                let msg = make_message(&stream_1, i as u64, make_data_part(i as u8));
                map.must_insert(peer, msg);
            }

            // Verify first stream exists and has the expected message count
            let stream1_state = map.streams.get(&(peer, stream_1.clone()));
            prop_assert!(
                stream1_state.is_some(),
                "Stream 1 should exist after inserting messages"
            );
            prop_assert_eq!(
                stream1_state.unwrap().message_count,
                stream1_message_count,
                "Stream 1 should have expected message count"
            );

            // Second stream should still accept messages independently
            let stream_2 = make_stream_id(2);
            for i in 0..stream2_message_count {
                let msg = make_message(&stream_2, i as u64, make_data_part(i as u8));
                let result = map.must_insert(peer, msg);

                prop_assert!(
                    result.is_none(),
                    "Stream 2 message {} should be accepted despite stream 1 having {} messages",
                    i,
                    stream1_message_count
                );
            }

            // Verify second stream exists and has its own independent message count
            let stream2_state = map.streams.get(&(peer, stream_2));
            prop_assert!(
                stream2_state.is_some(),
                "Stream 2 should exist after inserting messages"
            );
            prop_assert_eq!(
                stream2_state.unwrap().message_count,
                stream2_message_count,
                "Stream 2 should have expected message count independent of stream 1"
            );

            // Verify first stream's message count hasn't changed
            let stream1_state_after = map.streams.get(&(peer, stream_1));
            prop_assert_eq!(
                stream1_state_after.unwrap().message_count,
                stream1_message_count,
                "Stream 1 message count should remain unchanged after stream 2 operations"
            );
        }
    }
}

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

use std::time::Duration;

use arc_consensus_types::BlockTimestamp;

use crate::schedule::BlockSchedule;

/// Represents the synchronization state of the node with the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum SyncState {
    /// The node is still catching up with the network and has not yet reached the latest blocks.
    CatchingUp,
    /// The node is in sync with the network and has reached the latest blocks.
    InSync,
}

impl SyncState {
    /// Returns `true` if the node fell behind, ie. transitioned from `InSync` to `CatchingUp`.
    pub fn fell_behind(previous: SyncState, current: SyncState) -> bool {
        previous == SyncState::InSync && current == SyncState::CatchingUp
    }
}

/// Represents the synchronization state of the node with the network.
///
/// Ages the latest block from its scheduled slot when a [`BlockSchedule`] is present, otherwise
/// from the header second. If the age is at or above the catch-up threshold, the node is
/// catching up.
pub fn sync_state(
    latest_block_timestamp: BlockTimestamp,
    latest_block_number: u64,
    schedule: Option<BlockSchedule>,
    catch_up_threshold: Duration,
) -> SyncState {
    if is_catching_up(
        latest_block_timestamp,
        latest_block_number,
        schedule,
        catch_up_threshold,
    ) {
        SyncState::CatchingUp
    } else {
        SyncState::InSync
    }
}

/// Check if we are still catching up with the network by comparing the age of the latest block
/// with the catch-up threshold.
fn is_catching_up(
    latest_block_timestamp: BlockTimestamp,
    latest_block_number: u64,
    schedule: Option<BlockSchedule>,
    catch_up_threshold: Duration,
) -> bool {
    // Time elapsed since the latest block was due (slot) or since its header second.
    let due = match schedule {
        Some(schedule) => Duration::from_millis(
            schedule.instant_millis(latest_block_timestamp, latest_block_number),
        ),
        None => Duration::from_secs(latest_block_timestamp),
    };
    let elapsed = timestamp_now().saturating_sub(due);

    let is_catching_up = elapsed >= catch_up_threshold;

    tracing::debug!(
        ?elapsed,
        is_catching_up,
        "Checking if node is catching up with the network"
    );

    is_catching_up
}

/// Returns the duration since the unix epoch.
fn timestamp_now() -> Duration {
    #[cfg(test)]
    if let Some(now) = NOW_OVERRIDE.with(|cell| cell.get()) {
        return now;
    }

    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Clock is before UNIX epoch!")
}

#[cfg(test)]
thread_local! {
    static NOW_OVERRIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// Pins [`timestamp_now`] on this thread until dropped.
#[cfg(test)]
#[must_use]
pub struct TimestampNowGuard {
    previous: Option<Duration>,
}

#[cfg(test)]
impl TimestampNowGuard {
    pub fn set(now: Duration) -> Self {
        let previous = NOW_OVERRIDE.with(|cell| cell.replace(Some(now)));
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for TimestampNowGuard {
    fn drop(&mut self) {
        NOW_OVERRIDE.with(|cell| cell.set(self.previous));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK_TS: u64 = 1_000;
    const THRESHOLD: Duration = Duration::from_millis(1_500);

    fn schedule_500ms() -> BlockSchedule {
        BlockSchedule::new(Duration::from_millis(500)).expect("500 ms is a valid schedule")
    }

    #[test]
    fn odd_height_at_header_threshold_is_in_sync_with_schedule() {
        // Height 1 is due at T + 500 ms. At T + 1.5 s the age from the slot is 1.0 s.
        let _clock = TimestampNowGuard::set(Duration::from_secs(BLOCK_TS) + THRESHOLD);
        assert_eq!(
            sync_state(BLOCK_TS, 1, Some(schedule_500ms()), THRESHOLD),
            SyncState::InSync
        );
    }

    #[test]
    fn odd_height_past_slot_threshold_is_catching_up() {
        // At T + 2.0 s the age from the slot is 1.5 s.
        let _clock = TimestampNowGuard::set(Duration::from_secs(BLOCK_TS) + Duration::from_secs(2));
        assert_eq!(
            sync_state(BLOCK_TS, 1, Some(schedule_500ms()), THRESHOLD),
            SyncState::CatchingUp
        );
    }

    #[test]
    fn even_height_at_header_threshold_is_catching_up_with_schedule() {
        // Height 2 is due at T + 0 ms. At T + 1.5 s the age from the slot is 1.5 s.
        let _clock = TimestampNowGuard::set(Duration::from_secs(BLOCK_TS) + THRESHOLD);
        assert_eq!(
            sync_state(BLOCK_TS, 2, Some(schedule_500ms()), THRESHOLD),
            SyncState::CatchingUp
        );
    }

    #[test]
    fn no_schedule_ages_from_the_header_second() {
        let _clock = TimestampNowGuard::set(Duration::from_secs(BLOCK_TS) + THRESHOLD);
        assert_eq!(
            sync_state(BLOCK_TS, 1, None, THRESHOLD),
            SyncState::CatchingUp
        );
    }
}

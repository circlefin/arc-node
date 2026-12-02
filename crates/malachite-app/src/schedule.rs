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

//! The block-time schedule: when each block is due, and what should be its timestamp.
//!
//! Arc produces blocks faster than once a second, but block timestamps have second granularity.
//! To use it as a shared-time reference, the sub-second part of a block timestamp is computed as:
//! `(height * target) % 1000`, which every node can compute independently.
//!
//! A proposer derives the timestamp for a block primarily from the parent's block timestamp. The
//! local clock is consulted only to detect that the parent is ahead of it, or that the schedule is
//! far enough behind to abandon — the hold and re-anchor cases below. Build and vote latency
//! therefore never enter the timestamp, and a node that entered the height late does not stamp
//! late. Proposing and pacing then read the same instant out of the same block, which is what lets
//! a node that has fallen behind catch up.
//!
//! The offset is keyed on the target, so a change to the target block time moves every height
//! within its second. The target is read from on-chain config each height, so it can change from
//! one height to the next; every node applies the change at the same height, so there is no
//! divergence — just a one-height lattice break as the first height under the new period rebuilds
//! the parent's slot and may hold or re-anchor once before the schedule re-converges.

use std::time::Duration;

/// Milliseconds in a second — the unit the header can express.
const MILLIS_PER_SECOND: u64 = 1_000;

/// The most a single paced hold may be shortened, as a percentage of the target interval, to
/// absorb a schedule correction. The minimum hold is therefore the target interval multiplied by
/// `(100 - MAX_HEIGHT_CORRECTION_PERCENTAGE) / 100`, and a correction drains over about
/// `100 / MAX_HEIGHT_CORRECTION_PERCENTAGE` heights instead of collapsing into one near-zero hold
/// when a hold streak releases.
const MAX_HEIGHT_CORRECTION_PERCENTAGE: u64 = 10;

/// How [`BlockSchedule::next_timestamp`] produced a header, surfaced so the proposer can log
/// each outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StampOutcome {
    /// The timestamp advances one target duration off the parent timestamp: common path.
    Normal,
    /// The parent's timestamp is re-used, since it is ahead of the local clock.
    Hold,
    /// The block's own slot is more than one target duration past due: re-anchor to the local clock.
    Reanchor,
}

/// A target block time, and the schedule it induces.
///
/// Constructing one is the only way to obtain the invariant that `target_millis` is nonzero,
/// which is what makes the arithmetic below total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockSchedule {
    target_millis: u64,
}

impl BlockSchedule {
    /// The schedule for `target`, or `None` for a sub-millisecond target (including zero), which
    /// has no schedule, so stamping and pacing fall back to their unscheduled behaviour. Whether
    /// there is a target at all is the caller's decision (block-time control can be off); this
    /// only turns a present target into its schedule.
    ///
    /// Any target of a millisecond or more has a schedule. One that divides a second returns to a
    /// whole second every `1000 / target` blocks; 300 ms takes ten blocks and three seconds.
    /// Either way the cycle depends only on the height.
    pub fn new(target: Duration) -> Option<Self> {
        let target_millis = u64::try_from(target.as_millis()).ok()?;

        (target_millis != 0).then_some(Self { target_millis })
    }

    /// The target interval in milliseconds.
    pub fn target_millis(self) -> u64 {
        self.target_millis
    }

    /// Where `height` sits inside its second, in milliseconds: `(height * target) % 1000`.
    ///
    /// The height is reduced first, so the product stays small for any configured target;
    /// `saturating_mul` caps a larger one rather than wrapping. Dropping whole thousands of
    /// heights drops whole seconds, which the remainder discards anyway.
    #[allow(clippy::arithmetic_side_effects)] // `MILLIS_PER_SECOND` is a nonzero constant.
    fn offset_millis(self, height: u64) -> u64 {
        (height % MILLIS_PER_SECOND).saturating_mul(self.target_millis) % MILLIS_PER_SECOND
    }

    /// The instant `height` is due, in milliseconds since the epoch, rebuilt from the second
    /// its header carries and its offset inside that second.
    ///
    /// Using the raw second instead would put every height at the start of its second, which
    /// biases the anchor into the past and pins the correction to one side.
    pub fn instant_millis(self, timestamp: u64, height: u64) -> u64 {
        timestamp
            .saturating_mul(MILLIS_PER_SECOND)
            .saturating_add(self.offset_millis(height))
    }

    /// The header timestamp for the block after `parent_height`, derived from the parent
    /// rather than from the proposer's clock.
    ///
    /// The schedule advances one target per block, so the header repeats the parent's second
    /// and steps on the block that starts a new one. Two cases still need the clock, and both
    /// act on the reconstructed instant:
    ///
    /// - Parent ahead of us: some proposer's clock ran fast. Hold the second until the clock
    ///   catches up, rather than extending the schedule from a bad value and keeping the
    ///   offset for good.
    /// - More than an interval past due: the chain stalled rather than ran late, so re-anchor
    ///   on the clock. Otherwise the timestamps stay an arithmetic sequence and the chain runs
    ///   zero-length heights to catch up with them. Re-anchoring rounds to a whole second, so
    ///   it can land half a second off.
    ///
    /// For the default timeouts a height that takes more than one round takes the second
    /// case: a propose timeout is longer than two intervals. At the parameter bounds it may
    /// not, and the height keeps its parent-derived stamp and re-anchors a round or two later.
    ///
    /// Returns the header timestamp together with which clamp produced it, so the proposer
    /// can log each outcome.
    pub fn next_timestamp(
        self,
        parent_timestamp: u64,
        parent_height: u64,
        now_millis: u64,
    ) -> (u64, StampOutcome) {
        let height = parent_height.saturating_add(1);
        let parent_millis = self.instant_millis(parent_timestamp, parent_height);

        if parent_millis > now_millis {
            return (parent_timestamp, StampOutcome::Hold);
        }

        let scheduled_millis = parent_millis.saturating_add(self.target_millis);
        if now_millis > scheduled_millis.saturating_add(self.target_millis) {
            // Only reached well past the parent's slot, so the rounded second is already at or
            // after the parent's — the stamp stays non-decreasing without a floor.
            return (self.reanchor(now_millis, height), StampOutcome::Reanchor);
        }

        // The child sits one interval past the parent, so the header advances by whatever
        // that crosses: nothing on most blocks, a second on the block that starts one.
        let timestamp = parent_timestamp.saturating_add(
            self.offset_millis(parent_height)
                .saturating_add(self.target_millis)
                .saturating_div(MILLIS_PER_SECOND),
        );
        (timestamp, StampOutcome::Normal)
    }

    /// The second that puts `height` as close to `now_millis` as its schedule allows.
    ///
    /// Only the second is ours to choose: `height` sits at `offset_millis(height)` inside it
    /// whatever we write, so the reachable instants are a grid one second apart, shifted by that
    /// offset. Picking the nearest one means solving `second * 1000 + offset ≈ now` for the
    /// second, which is why the offset comes off first — [`Self::instant_millis`] adds it back.
    /// Rounding rather than flooring keeps the residual centred, so the result lands within half
    /// a second of the clock for any target.
    fn reanchor(self, now_millis: u64, height: u64) -> u64 {
        now_millis
            .saturating_sub(self.offset_millis(height))
            .saturating_add(MILLIS_PER_SECOND / 2)
            .saturating_div(MILLIS_PER_SECOND)
    }

    /// How long to hold the next height open, so that it decides on schedule rather than one
    /// build-and-vote after this node happened to get here.
    ///
    /// The block just decided was stamped for the instant it was due, and the block after it
    /// is due two intervals later: one to reach this decision, one to reach the next. Every
    /// validator computes that from the same block, so a node that arrived late waits less
    /// and rejoins instead of carrying its lag forward.
    ///
    /// The bounds are deliberately not symmetric. One interval at the top, because a due instant
    /// in our future means either that a proposer stamped early or that our own clock is slow, and
    /// waiting it out in full would let either one slow the whole chain down. At the bottom a floor
    /// of `MAX_HEIGHT_CORRECTION_PERCENTAGE` below the target rather than zero: a node past its due
    /// instant still rejoins, but by shortening each height at most that much, so a correction
    /// drains over about `100 / MAX_HEIGHT_CORRECTION_PERCENTAGE` heights instead of one abrupt
    /// short height. The paced hold therefore stays within `[floor, target]`; the shared anchor is
    /// still what lets a late node rejoin, and the floor only paces how fast it does so.
    ///
    /// The margin to the re-anchor clamp is `2*target − e`, where `e` is a height's start minus
    /// its parent's slot. Malachite paces `target_time` as a minimum height duration from the
    /// height start (see `ConsensusParams::target_block_time`), so the clock read lands at the
    /// height start. Every `e` in `[0, target]` is a fixed point of the pacing recurrence, and
    /// one over-long height snaps `e` to `target` and holds it there — so the steady-state
    /// margin is one interval, not two, once the chain has taken a single overrun.
    ///
    /// A long hold streak (a parent stamped well ahead of the clock) pins the header second across
    /// many heights, so the decided block's `instant_millis` stops tracking elapsed time and those
    /// heights cycle within one second. Pacing stays at `target` throughout, and when the clock
    /// catches up and the hold releases, the leftover offset is drained by the floor over the next
    /// several heights rather than in one near-zero height — the schedule re-converges without an
    /// abrupt short block.
    pub fn finalization_period(
        self,
        decided_timestamp: u64,
        decided_height: u64,
        now_millis: u64,
    ) -> Duration {
        let decided_millis = self.instant_millis(decided_timestamp, decided_height);
        let due_millis = decided_millis.saturating_add(self.target_millis.saturating_mul(2));
        let floor_millis = self
            .target_millis
            .saturating_mul(100u64.saturating_sub(MAX_HEIGHT_CORRECTION_PERCENTAGE))
            .saturating_div(100);

        Duration::from_millis(
            due_millis
                .saturating_sub(now_millis)
                .min(self.target_millis)
                .max(floor_millis),
        )
    }
}

/// The next header timestamp (with the clamp that produced it), for a schedule that may not
/// exist.
///
/// Without a schedule there is nothing to keep; this is the plain non-decreasing
/// `max(parent, now)`.
pub fn next_timestamp(
    schedule: Option<BlockSchedule>,
    parent_timestamp: u64,
    parent_height: u64,
    now_millis: u64,
) -> (u64, StampOutcome) {
    let Some(schedule) = schedule else {
        let now = now_millis.saturating_div(MILLIS_PER_SECOND);

        // A parent ahead of our clock, with no schedule, is skew rather than a schedule hold.
        if parent_timestamp > now {
            return (parent_timestamp, StampOutcome::Hold);
        }

        // The hold above already returned when the parent was ahead, so the clock is at or past it.
        return (now, StampOutcome::Normal);
    };

    schedule.next_timestamp(parent_timestamp, parent_height, now_millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const TARGET: Duration = Duration::from_millis(500);
    const TARGET_MS: u64 = 500;
    const SECOND: u64 = 1_700_000_005;
    /// The shortest a paced height can run: the target less the max per-height correction.
    const FLOOR_MS: u64 = TARGET_MS * (100 - MAX_HEIGHT_CORRECTION_PERCENTAGE) / 100;

    fn schedule() -> BlockSchedule {
        BlockSchedule::new(TARGET).expect("500 ms divides a second")
    }

    /// The instant every height of a 500 ms chain is due, given a genesis second — the
    /// schedule the stamps are supposed to reproduce.
    fn due(height: u64) -> u64 {
        SECOND * 1_000 + height * TARGET_MS
    }

    /// The header a block at `height` carries on a chain whose height 0 is stamped
    /// `SECOND`: two heights to a second, so the second advances every other block.
    fn stamp(height: u64) -> u64 {
        SECOND + height / 2
    }

    /// Stamp `count` blocks from height 1, with the clock `latency` past each due instant.
    fn run(count: u64, latency: u64) -> Vec<u64> {
        let mut stamps = vec![SECOND];
        for height in 1..=count {
            let parent = stamps[usize::try_from(height - 1).expect("test heights are small")];
            stamps.push(
                schedule()
                    .next_timestamp(parent, height - 1, due(height) + latency)
                    .0,
            );
        }
        stamps
    }

    /// Stamp `count` blocks at `target_millis` from a height 0 stamped `SECOND`, with the
    /// clock exactly on schedule, and check that every header reconstructs to its own slot.
    fn schedule_is_exact_at(target_millis: u64, count: u64) {
        let schedule = BlockSchedule::new(Duration::from_millis(target_millis))
            .expect("a nonzero target always has a schedule");
        let due = |height: u64| SECOND * MILLIS_PER_SECOND + height * target_millis;

        let mut stamp = SECOND;
        for height in 1..=count {
            stamp = schedule.next_timestamp(stamp, height - 1, due(height)).0;

            assert_eq!(
                schedule.instant_millis(stamp, height),
                due(height),
                "at {target_millis} ms, height {height} is off its slot"
            );
        }
    }

    #[test]
    fn a_height_sits_one_target_further_into_its_second_than_the_last() {
        assert_eq!(schedule().offset_millis(10), 0);
        assert_eq!(schedule().offset_millis(11), TARGET_MS);
    }

    #[test]
    fn a_sub_millisecond_target_has_no_schedule() {
        assert_eq!(BlockSchedule::new(Duration::ZERO), None);
        // A nonzero target below the millisecond the header can express also has no schedule.
        assert_eq!(BlockSchedule::new(Duration::from_micros(500)), None);
    }

    #[test]
    fn a_target_that_does_not_divide_a_second_still_reproduces_its_schedule() {
        // 300 ms takes ten blocks and three seconds to return to a whole second, and the
        // header steps unevenly in between. Both are legal `n_ms` values, and restricting
        // the schedule to divisors of a second would silently switch it off for them.
        schedule_is_exact_at(300, 30);
        schedule_is_exact_at(700, 30);
    }

    #[test]
    fn the_schedule_holds_across_the_range_of_targets_consensus_allows() {
        // The target is bounded at one second, so these are the edges: one block a second,
        // and far faster than anything configured.
        schedule_is_exact_at(1_000, 10);
        schedule_is_exact_at(100, 30);
        schedule_is_exact_at(1, 10);
    }

    #[test]
    fn the_header_advances_a_second_every_other_block() {
        // The header cannot carry a half-second, so it repeats and then steps.
        assert_eq!(
            run(6, 0),
            vec![
                SECOND,
                SECOND,
                SECOND + 1,
                SECOND + 1,
                SECOND + 2,
                SECOND + 2,
                SECOND + 3
            ]
        );
    }

    #[test]
    fn the_reconstructed_schedule_is_exact() {
        // Timestamp plus height recovers the sub-second the header dropped, so the schedule
        // is exact even though what is written down is not.
        for (height, stamp) in run(20, 0).iter().enumerate() {
            let height = u64::try_from(height).expect("test heights are small");
            assert_eq!(
                schedule().instant_millis(*stamp, height),
                due(height),
                "height {height} is off its slot"
            );
        }
    }

    #[test]
    fn build_latency_does_not_accumulate() {
        // The stamp comes off the parent, not the clock, so a proposer that takes 80 ms to
        // build does not push the schedule out by 80 ms once per block.
        let stamps = run(40, 80);

        assert_eq!(schedule().instant_millis(stamps[40], 40), due(40));
    }

    #[test]
    fn every_node_derives_the_same_stamp_whenever_it_gets_there() {
        // A node a good part of an interval late must not stamp late, or its lag becomes
        // the schedule. Only the re-anchor clamp may disagree, and it is shut here.
        let on_time = schedule().next_timestamp(stamp(10), 10, due(11)).0;
        let late = schedule().next_timestamp(stamp(10), 10, due(11) + 400).0;

        assert_eq!(on_time, late);
    }

    #[test]
    fn a_parent_stamped_ahead_of_us_stops_the_schedule_rather_than_extending_it() {
        // Holding keeps a fast proposer's error from becoming permanent. The instant cannot
        // stand quite still, since the offset is pinned to the height, so it alternates
        // within one interval instead: a pause on average.
        let now = SECOND * 1_000;
        let ahead = SECOND + 2; // parent two seconds into our future

        let held = schedule().next_timestamp(ahead, 10, now).0;
        let held_again = schedule().next_timestamp(held, 11, now).0;

        assert_eq!(
            held, ahead,
            "the second must not advance while we are ahead"
        );
        assert_eq!(held_again, ahead);
        assert_eq!(
            schedule().instant_millis(held_again, 12),
            schedule().instant_millis(ahead, 10),
            "two heights of holding return to the same instant"
        );
    }

    #[test]
    fn a_stall_re_anchors_instead_of_leaving_the_chain_chasing_a_dead_schedule() {
        let now = due(10) + 30_000;

        let re_anchored = schedule().next_timestamp(stamp(10), 10, now).0;

        // Back on the clock, up to the half-second the header cannot express.
        let error = schedule().instant_millis(re_anchored, 11).abs_diff(now);
        assert!(error <= 500, "re-anchored {error} ms off the clock");
    }

    #[test]
    fn the_re_anchor_only_fires_once_the_chain_is_stalled_rather_than_merely_late() {
        let parent_millis = schedule().instant_millis(SECOND, 10);

        // A height that overruns right up to the threshold (exactly 2*target past the parent
        // slot) is still on schedule; the boundary is `>`, not `>=`.
        let late = schedule()
            .next_timestamp(SECOND, 10, parent_millis + 2 * TARGET_MS)
            .0;
        assert_eq!(
            schedule().instant_millis(late, 11),
            parent_millis + TARGET_MS
        );

        // One more millisecond and the schedule is written off: the height lands near the
        // clock instead of one interval past its parent.
        let now = parent_millis + 2 * TARGET_MS + 1;
        let stalled = schedule().next_timestamp(SECOND, 10, now).0;
        assert!(schedule().instant_millis(stalled, 11).abs_diff(now) <= 500);
    }

    #[test]
    fn the_header_never_goes_backwards_even_when_the_clock_says_it_should() {
        // A clock far behind the parent holds rather than stamps backwards, which the
        // execution layer would reject.
        assert_eq!(schedule().next_timestamp(SECOND, 10, 1_000).0, SECOND);
    }

    #[test]
    fn without_a_schedule_it_degrades_to_the_plain_non_decreasing_stamp() {
        assert_eq!(
            next_timestamp(None, SECOND, 10, (SECOND + 7) * 1_000).0,
            SECOND + 7
        );
        assert_eq!(next_timestamp(None, SECOND, 10, 1_000).0, SECOND);
    }

    #[test]
    fn a_height_that_decided_on_schedule_holds_the_next_one_for_a_full_interval() {
        // Height 10 decided at the instant height 11 was due, so height 11 is due one
        // interval after that.
        let period = schedule().finalization_period(stamp(10), 10, due(11));

        assert_eq!(period, Duration::from_millis(TARGET_MS));
    }

    #[test]
    fn an_odd_height_sits_half_an_interval_into_the_second_it_shares() {
        // Heights 10 and 11 carry the same header, and only the reconstructed instant tells
        // them apart. Anchoring on the raw second would place height 11 half an interval
        // early and take that much off every wait: the truncation bias.
        assert_eq!(stamp(11), stamp(10));
        assert_eq!(
            schedule().instant_millis(stamp(11), 11),
            stamp(11) * 1_000 + TARGET_MS
        );

        let period = schedule().finalization_period(stamp(11), 11, due(12));

        assert_eq!(period, Duration::from_millis(TARGET_MS));
    }

    #[test]
    fn a_height_that_decided_late_is_shortened_toward_the_schedule_but_not_below_the_floor() {
        // 120 ms late would cost 120 ms of the wait, but the floor caps a single height's
        // correction, so the height only shortens to the floor and the rest drains later.
        let period = schedule().finalization_period(stamp(10), 10, due(11) + 120);

        assert_eq!(period, Duration::from_millis(FLOOR_MS));
    }

    #[test]
    fn a_height_more_than_an_interval_late_is_shortened_only_to_the_floor() {
        // Far past due, the height still holds for the floor rather than running back to back,
        // so the correction drains gradually instead of collapsing into one near-zero height.
        let period = schedule().finalization_period(stamp(10), 10, due(11) + 900);

        assert_eq!(period, Duration::from_millis(FLOOR_MS));
    }

    #[test]
    fn no_height_is_ever_paced_shorter_than_the_floor() {
        // However large the correction, the floor keeps a single height from collapsing into a
        // near-zero block; the excess drains over the following heights.
        for extra in [0, 120, 400, 900, 5_000, 60_000] {
            let period = schedule().finalization_period(stamp(10), 10, due(11) + extra);
            assert!(
                period >= Duration::from_millis(FLOOR_MS),
                "extra {extra} ms: paced {period:?}, below floor {FLOOR_MS} ms"
            );
        }
    }

    #[test]
    fn a_block_stamped_in_the_future_cannot_slow_the_chain_below_target() {
        // A proposer 10 s fast puts the due instant far ahead. Waiting it out would park
        // every validator for 10 s; the cap holds the chain at target instead.
        let period = schedule().finalization_period(stamp(10) + 10, 10, due(11));

        assert_eq!(period, Duration::from_millis(TARGET_MS));
    }

    #[test]
    fn the_paced_schedule_is_a_fixed_point_and_never_re_anchors() {
        // The closed loop the tests above skip: feed pacing's output back into the stamp's
        // clock across many heights. `target_time` holds finalization until the height has
        // been open one interval measured from its start, so the proposer's clock read lands
        // at the height start, not one interval later. With build latency under target, every
        // height is paced to exactly target, the schedule stays exact, and re-anchor never fires.
        for latency_ms in [20u64, 80, 200] {
            let mut ts = SECOND; // block 0 header, on the lattice
            let mut start = due(0); // height 1 starts where block 0 was due

            for height in 1..=50u64 {
                let parent_height = height - 1;
                let parent_slot = schedule().instant_millis(ts, parent_height);

                // Re-anchor fires iff now > parent_slot + 2*target; assert it cannot.
                assert!(
                    start <= parent_slot + 2 * TARGET_MS,
                    "L={latency_ms}: height {height} would re-anchor: {start} > {parent_slot} + 2*target"
                );

                // Stamp and pace both read the clock at the height start.
                let (next_ts, outcome) = schedule().next_timestamp(ts, parent_height, start);
                assert_eq!(
                    outcome,
                    StampOutcome::Normal,
                    "L={latency_ms}: height {height} left the normal path"
                );

                let pause = u64::try_from(
                    schedule()
                        .finalization_period(ts, parent_height, start)
                        .as_millis(),
                )
                .expect("pause fits in u64");

                // The header still reconstructs to this height's exact slot — no drift.
                assert_eq!(
                    schedule().instant_millis(next_ts, height),
                    due(height),
                    "L={latency_ms}: height {height} left the schedule"
                );

                ts = next_ts;
                start += latency_ms.max(pause); // min-duration: max(latency, pause) from the start
            }
        }
    }

    #[test]
    fn one_over_long_height_does_not_re_anchor_and_the_offset_stops_growing() {
        // A single height overruns. Min-duration keeps the interval at target, so the offset
        // (a height's start minus its parent's slot) settles at exactly one interval instead
        // of ratcheting toward the re-anchor threshold, and the clamp never fires — the
        // shrunken-margin case the flat run never reaches.
        const OVERRUN_MS: u64 = 1_250; // a height that ran about 2.5 intervals
        const PERTURB_AT: u64 = 10;

        let mut ts = SECOND;
        let mut start = due(0);
        let mut offsets = Vec::new();

        for height in 1..=40u64 {
            let parent_height = height - 1;
            let parent_slot = schedule().instant_millis(ts, parent_height);

            let (next_ts, outcome) = schedule().next_timestamp(ts, parent_height, start);
            if height > PERTURB_AT {
                assert_eq!(outcome, StampOutcome::Normal, "height {height} re-anchored");
                offsets.push(start - parent_slot);
            }

            let pause = u64::try_from(
                schedule()
                    .finalization_period(ts, parent_height, start)
                    .as_millis(),
            )
            .expect("pause fits in u64");

            ts = next_ts;
            start += if height == PERTURB_AT {
                OVERRUN_MS
            } else {
                pause.max(20)
            };
        }

        // The offset settled at exactly one interval and stopped growing: this is the halved
        // steady-state margin, not the `e = 0` start the flat run stays at.
        let settled = *offsets.last().expect("heights after the perturbation");
        assert_eq!(
            settled, TARGET_MS,
            "post-overrun offset should settle at exactly one interval"
        );
        assert!(
            offsets.iter().rev().take(5).all(|&o| o == settled),
            "offset is still moving: {offsets:?}"
        );
    }

    #[test]
    fn a_parent_exactly_at_our_clock_takes_the_normal_path_not_hold() {
        // The hold clamp is strict (`parent_millis > now`), so equality is the normal path.
        let parent_millis = schedule().instant_millis(stamp(10), 10);
        let (_, outcome) = schedule().next_timestamp(stamp(10), 10, parent_millis);

        assert_eq!(outcome, StampOutcome::Normal);
    }

    #[test]
    fn a_parent_ahead_of_our_clock_reports_hold() {
        let now = SECOND * 1_000;
        let ahead = SECOND + 2; // parent two seconds into our future
        let (ts, outcome) = schedule().next_timestamp(ahead, 10, now);

        assert_eq!(outcome, StampOutcome::Hold);
        assert_eq!(ts, ahead);
    }

    #[test]
    fn a_stall_reports_reanchor() {
        let now = due(10) + 30_000;
        let (_, outcome) = schedule().next_timestamp(stamp(10), 10, now);

        assert_eq!(outcome, StampOutcome::Reanchor);
    }

    proptest! {
        /// Every schedule operation is saturating, so no input — including `u64::MAX` — panics.
        #[test]
        fn schedule_operations_never_panic(
            timestamp in any::<u64>(),
            height in any::<u64>(),
            now in any::<u64>(),
            target_ms in 1u64..=u64::MAX,
        ) {
            let schedule = BlockSchedule::new(Duration::from_millis(target_ms))
                .expect("a nonzero target always has a schedule");

            let _ = schedule.instant_millis(timestamp, height);
            let _ = schedule.next_timestamp(timestamp, height, now);
            let _ = schedule.finalization_period(timestamp, height, now);
        }

        /// The stamp never decreases below the parent: Hold returns it, Normal adds to it, and a
        /// re-anchor is only reached past the parent slot, so it rounds to at or after that second.
        #[test]
        fn the_header_never_decreases_below_the_parent(
            timestamp in any::<u64>(),
            height in any::<u64>(),
            now in any::<u64>(),
            target_ms in 1u64..=u64::MAX,
        ) {
            let schedule = BlockSchedule::new(Duration::from_millis(target_ms))
                .expect("a nonzero target always has a schedule");

            let (next_ts, _) = schedule.next_timestamp(timestamp, height, now);
            prop_assert!(
                next_ts >= timestamp,
                "stamp {next_ts} decreased below parent {timestamp}",
            );
        }
    }
}

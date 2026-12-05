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

//! Exponential backoff applied between failed telemetry sends.
//!
//! Thin adapter over [`backon::ExponentialBuilder`]: rebuild on success instead
//! of mutating an accumulated delay. Jitter avoids synchronized retry waves
//! across validators (ADR-0008).

use std::time::Duration;

use backon::{BackoffBuilder, ConstantBuilder, ExponentialBackoff, ExponentialBuilder};

/// Doubling backoff with jitter, clamped at `max`, reset on success.
#[derive(Debug)]
pub(crate) struct Backoff {
    builder: ExponentialBuilder,
    current: ExponentialBackoff,
    min: Duration,
    max: Duration,
    /// Last delay returned by [`Self::next_delay`], if any.
    last: Option<Duration>,
}

impl Backoff {
    pub(crate) fn new(initial: Duration, max: Duration) -> Self {
        let max = max.max(initial);
        let builder = ExponentialBuilder::new()
            .with_min_delay(initial)
            .with_max_delay(max)
            .with_factor(2.0)
            .with_jitter()
            .without_max_times();
        Self {
            builder,
            current: builder.build(),
            min: initial,
            max,
            last: None,
        }
    }

    /// Configured maximum delay (used for terminal 4xx back-off).
    pub(crate) fn max_delay(&self) -> Duration {
        self.max
    }

    /// The delay to wait before the next attempt, doubling on each call.
    pub(crate) fn next_delay(&mut self) -> Duration {
        // `without_max_times`: the iterator never ends from attempt count alone.
        let next = self
            .current
            .next()
            .expect("exponential backoff without_max_times yields forever");
        self.last = Some(next);
        next
    }

    /// Use an explicit delay (for example clamped `Retry-After`).
    ///
    /// Takes the max of the requested delay and the next exponential step so a
    /// sustained `Retry-After: 0` (or any value below `min`) cannot pin retries
    /// at `min` forever, then clamps to `max`.
    pub(crate) fn delay_for(&mut self, delay: Duration) -> Duration {
        // Floor at `min`, escalate with the exponential schedule, cap at `max`.
        let delay = delay.max(self.min).max(self.next_delay()).min(self.max);
        self.last = Some(delay);
        delay
    }

    /// One sample of `max` with the same jitter band as backon's `with_jitter`
    /// (ADR-0008): add uniform jitter in `[0, max)` → delay in `[max, 2*max)`.
    ///
    /// Used for ValSet / ingest-rejection pauses so correlated 403s do not
    /// re-POST on a shared unjittered boundary. Does **not** write [`Self::current`]
    /// — the pause delay is returned straight to the run loop; recording it
    /// would make the first unrelated failure after a pause read ~`backoff_max`
    /// via `current()` instead of falling back to `db_poll_interval`.
    ///
    /// Each call gets a fresh jitter seed: rebuilding `ConstantBuilder` without
    /// one reuses a constant sample in this environment, which would synchronize
    /// pause ticks instead of spreading them.
    pub(crate) fn jittered_max_delay(&self) -> Duration {
        ConstantBuilder::new()
            .with_delay(self.max)
            .with_jitter()
            .with_jitter_seed(rand::random())
            .with_max_times(1)
            .build()
            .next()
            .expect("ConstantBuilder with_max_times(1) yields once")
    }

    /// Forget the accumulated delay, so the next failure starts over at `initial`.
    pub(crate) fn reset(&mut self) {
        self.current = self.builder.build();
        self.last = None;
    }

    /// The delay the last [`Self::next_delay`] / [`Self::delay_for`] returned.
    pub(crate) fn current(&self) -> Option<Duration> {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn delay_grows_across_failures() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
        let first = backoff.next_delay();
        let second = backoff.next_delay();
        let third = backoff.next_delay();
        assert!(first >= Duration::from_secs(1) && first < Duration::from_secs(2));
        assert!(second >= Duration::from_secs(2) && second < Duration::from_secs(4));
        assert!(third >= Duration::from_secs(4) && third < Duration::from_secs(8));
    }

    #[test]
    fn delay_is_clamped_at_max() {
        let mut backoff = Backoff::new(Duration::from_secs(10), Duration::from_secs(25));
        for _ in 0..8 {
            // Base is clamped at max; jitter may nearly double it.
            assert!(backoff.next_delay() < Duration::from_secs(50));
        }
    }

    #[test]
    fn reset_returns_to_the_initial_range() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
        backoff.next_delay();
        backoff.next_delay();
        backoff.reset();
        assert_eq!(backoff.current(), None);
        let first = backoff.next_delay();
        assert!(first >= Duration::from_secs(1));
        assert!(first < Duration::from_secs(2));
    }

    #[test]
    fn delay_for_clamps_to_max() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
        assert_eq!(
            backoff.delay_for(Duration::from_secs(120)),
            Duration::from_secs(30)
        );
        assert_eq!(backoff.current(), Some(Duration::from_secs(30)));
    }

    #[test]
    fn delay_for_clamps_zero_to_min() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
        let first = backoff.delay_for(Duration::ZERO);
        assert!(
            first >= Duration::from_secs(1),
            "Retry-After: 0 must not create a zero-length sleep, got {first:?}"
        );
        assert!(first < Duration::from_secs(2));
    }

    #[test]
    fn delay_for_zero_escalates_across_calls() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
        let first = backoff.delay_for(Duration::ZERO);
        let second = backoff.delay_for(Duration::ZERO);
        let third = backoff.delay_for(Duration::ZERO);
        assert!(first >= Duration::from_secs(1) && first < Duration::from_secs(2));
        assert!(second >= Duration::from_secs(2) && second < Duration::from_secs(4));
        assert!(third >= Duration::from_secs(4) && third < Duration::from_secs(8));
    }

    #[test]
    fn max_below_initial_is_clamped() {
        let mut backoff = Backoff::new(Duration::from_secs(30), Duration::from_secs(5));
        assert_eq!(backoff.max_delay(), Duration::from_secs(30));
        let d = backoff.next_delay();
        assert!(d >= Duration::from_secs(30));
    }

    #[test]
    fn jittered_max_delay_stays_in_backon_jitter_range() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
        backoff.reset();
        let mut seen = HashSet::new();
        for _ in 0..32 {
            let d = backoff.jittered_max_delay();
            assert!(
                d >= Duration::from_secs(60) && d < Duration::from_secs(120),
                "jittered max must stay in [max, 2*max), got {d:?}"
            );
            assert_eq!(
                backoff.current(),
                None,
                "pause jitter must not populate current() for the next Failed tick"
            );
            seen.insert(d);
        }
        assert!(
            seen.len() > 1,
            "jittered max must not be a constant; got {seen:?}"
        );
    }
}

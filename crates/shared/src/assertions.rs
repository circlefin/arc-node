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

//! Shared test assertion macros.
//!
//! Gated behind the `test-utils` feature so `claims` never reaches a production build. Consumers
//! enable it under `[dev-dependencies]`:
//!
//! ```toml
//! [dev-dependencies]
//! arc-shared = { workspace = true, features = ["test-utils"] }
//! ```
//!
//! The module glob-re-exports [`claims`]' assertion macros and the local macros resolve to
//! `$crate::assertions::…`, so a consumer only needs `arc-shared` — no separate `claims`
//! dev-dependency. Everything shares one prefix: `assertions::assert_ok`, `assertions::assert_err`,
//! and `assertions::assert_err_matches` all read the same. Named for the behavior (assertions), not
//! the backing crate, so a dependency swap leaves the module name honest and never surfaces
//! `claims` in a call site — the same reasoning that keeps [`crate::ensure`] out of an `error.rs`
//! catch-all.

// Glob-re-exported so every claims assertion (`assert_ok`, `assert_err`, `assert_some`, …) is
// reachable as `arc_shared::assertions::<name>` without the backing crate's name in the path, and
// so the `#[macro_export]` macros below can reference `$crate::assertions::…`.
pub use claims::*;

// Re-exported into this module so `assert_err_matches!` shares the `assertions::` prefix with the
// claims macros above (`#[macro_export]` otherwise anchors it only at the crate root).
pub use crate::assert_err_matches;

/// Asserts that `$result` is `Err(_)` and that the contained error matches `$pattern`.
///
/// Collapses the `assert_matches!(assert_err!(expr), pattern)` pair into a single call. It unwraps
/// the `Err` via [`claims::assert_err`] (panicking on `Ok`) and matches the error via
/// [`claims::assert_matches`]. Prefer it over spelling out both macros; see AGENTS.md.
///
/// ```ignore
/// use arc_shared::assertions::assert_err_matches;
///
/// assert_err_matches!(parse(&endpoint), EndpointAddrParseError::InvalidTcpAuthority(_));
/// assert_err_matches!(
///     BftThreshold::new(5, 3),
///     DealerError::ThresholdBelowBftMinimum { min } if min == 4,
///     "threshold must be at least the BFT minimum",
/// );
/// ```
#[macro_export]
macro_rules! assert_err_matches {
    ($result:expr, $pattern:pat $(if $guard:expr)? $(,)?) => {
        $crate::assertions::assert_matches!(
            $crate::assertions::assert_err!($result),
            $pattern $(if $guard)?
        )
    };
    ($result:expr, $pattern:pat $(if $guard:expr)?, $($arg:tt)+) => {
        $crate::assertions::assert_matches!(
            $crate::assertions::assert_err!($result),
            $pattern $(if $guard)?,
            $($arg)+
        )
    };
}

#[cfg(test)]
mod tests {
    #[derive(Debug, PartialEq, Eq)]
    enum Rejected {
        Empty,
        TooLarge(u32),
    }

    fn checked(value: u32) -> Result<u32, Rejected> {
        match value {
            0 => Err(Rejected::Empty),
            v if v > 100 => Err(Rejected::TooLarge(v)),
            v => Ok(v),
        }
    }

    #[test]
    fn matches_error_variant() {
        assert_err_matches!(checked(0), Rejected::Empty);
    }

    #[test]
    fn matches_error_variant_with_guard() {
        assert_err_matches!(checked(200), Rejected::TooLarge(bound) if bound == 200);
    }

    #[test]
    #[should_panic(expected = "expected Err(_), got Ok")]
    fn panics_when_result_is_ok() {
        assert_err_matches!(checked(7), Rejected::Empty);
    }

    #[test]
    #[should_panic(expected = "does not match the given pattern")]
    fn panics_when_error_variant_differs() {
        assert_err_matches!(checked(0), Rejected::TooLarge(_));
    }

    #[test]
    fn matches_error_variant_with_custom_message() {
        assert_err_matches!(checked(0), Rejected::Empty, "expected Empty for zero input");
    }

    #[test]
    fn matches_error_variant_with_guard_and_custom_message() {
        assert_err_matches!(
            checked(200),
            Rejected::TooLarge(bound) if bound == 200,
            "expected TooLarge(200), got {:?}",
            checked(200)
        );
    }

    #[test]
    #[should_panic(expected = "custom failure context")]
    fn panics_with_custom_message_when_variant_differs() {
        assert_err_matches!(checked(0), Rejected::TooLarge(_), "custom failure context");
    }

    // Mirrors a downstream call site: `crate::assertions::…` here resolves the same way
    // `arc_shared::assertions::…` does in a consumer. Proves every assertion shares one prefix.
    #[test]
    fn all_assertions_share_the_assertions_prefix() {
        crate::assertions::assert_ok!(checked(7));
        crate::assertions::assert_err!(checked(0));
        crate::assertions::assert_err_matches!(checked(0), Rejected::Empty);
    }
}

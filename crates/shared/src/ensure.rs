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

//! Shared control-flow macros.
//!
//! Lives in the shared utility crate so both EL and CL components can collapse
//! `if !cond { return Err(err); }` precondition guards into single lines. A syntactic
//! guard has no domain identity, so hoisting it here couples nothing the architecture
//! keeps free to diverge — it's a plain utility, like `chain_ids` or `metrics`.

/// Returns `Err($err)` from the enclosing function unless `$cond` holds.
///
/// `$err` is returned as-is — no `Into` or `anyhow`-style type erasure — so it must match
/// the function's error type and callers keep their `thiserror` variants matchable.
///
/// ```ignore
/// use arc_shared::ensure;
///
/// ensure!(threshold != 0, Error::ZeroSecretSharingThreshold);
/// ```
#[macro_export]
macro_rules! ensure {
    ($cond:expr, $err:expr $(,)?) => {
        if !$cond {
            return Err($err);
        }
    };
}

#[cfg(test)]
mod tests {
    #[derive(Debug, PartialEq, Eq)]
    struct Rejected(u32);

    fn checked(value: u32) -> Result<u32, Rejected> {
        ensure!(value != 0, Rejected(value));
        Ok(value)
    }

    #[test]
    fn returns_err_when_condition_is_false() {
        assert_eq!(checked(0), Err(Rejected(0)));
    }

    #[test]
    fn falls_through_when_condition_is_true() {
        assert_eq!(checked(7), Ok(7));
    }
}

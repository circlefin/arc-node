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

use std::future::Future;
use std::time::Duration;

use eyre::eyre;

// A backoff policy that never retries, used as the default.
#[derive(Clone, Default)]
pub struct NoRetry;

impl Iterator for NoRetry {
    type Item = Duration;

    fn next(&mut self) -> Option<Self::Item> {
        // Never yields a duration, so the operation is attempted only once.
        None
    }
}

/// Bound `fut` (typically a retrying IPC call) to `budget`.
///
/// IPC per-attempt timeouts do not cover backoff or later attempts, so a
/// hung EL can otherwise occupy consensus for ~`max_times * attempt_timeout`.
/// `newPayload` and `forkchoiceUpdated` wrap the retry sequence with this
/// so the caller's timeout applies to the complete operation.
pub(crate) async fn timeout_operation<T>(
    budget: Duration,
    method: &str,
    fut: impl Future<Output = eyre::Result<T>>,
) -> eyre::Result<T> {
    tokio::time::timeout(budget, fut)
        .await
        .map_err(|_| eyre!("IPC request {method} timed out after {budget:?}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use backon::Retryable;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::Instant;

    #[tokio::test]
    async fn test_no_retry() {
        let attempts = AtomicUsize::new(0);
        let operation = || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>("operation failed")
        };

        let result = operation
            .retry(NoRetry)
            .notify(|e, dur| {
                panic!(
                    "This should not be printed, as NoRetry does not retry. Error: {e}, Duration: {dur:?}",
                );
            })
            .await;

        assert!(result.is_err());

        // Ensure the operation was attempted only once.
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn timeout_operation_cancels_before_slow_future_completes() {
        let start = Instant::now();
        let result = timeout_operation(Duration::from_millis(50), "engine_newPayloadV4", async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok::<_, eyre::Report>(())
        })
        .await;

        let err = result.expect_err("slow future must not outlive the budget");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("engine_newPayloadV4"),
            "error should name the method: {msg}"
        );
        assert!(
            msg.contains("timed out"),
            "error should mention timeout: {msg}"
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "operation budget must bind the complete future, not wait for it"
        );
    }

    #[tokio::test]
    async fn timeout_operation_returns_success_within_budget() {
        let result = timeout_operation(
            Duration::from_secs(1),
            "engine_forkchoiceUpdatedV3",
            async { Ok::<_, eyre::Report>(7_u32) },
        )
        .await;
        assert_eq!(result.expect("future finished inside the budget"), 7);
    }

    #[tokio::test]
    async fn timeout_operation_propagates_inner_error() {
        let result = timeout_operation(Duration::from_secs(1), "engine_newPayloadV4", async {
            Err::<(), _>(eyre!("el unavailable"))
        })
        .await;
        let msg = format!("{:#}", result.expect_err("inner error must surface"));
        assert!(msg.contains("el unavailable"), "{msg}");
    }
}

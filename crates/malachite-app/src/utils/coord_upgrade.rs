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

use std::time::Duration;

#[cfg(test)]
use std::future::Future;

use arc_consensus_types::Height;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::store::Store;

const SLEEP_BEFORE_HALT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
#[error("Halt and wait for external termination signal: {reason}")]
pub struct HaltAndWait {
    pub reason: String,
}

impl HaltAndWait {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

/// Halt before starting a height at or above the configured halt height.
///
/// Heights above the cutoff are included so a node that resumes with the cutoff
/// already behind it still stops.
pub async fn check_halt_height(
    store: &Store,
    next_height: Height,
    halt_height: Option<Height>,
) -> eyre::Result<()> {
    let Some(height) = halt_cutoff(next_height, halt_height) else {
        return Ok(());
    };

    warn!(
        %next_height,
        halt_height = %height,
        "Next height is at or above the configured halt height"
    );

    // Create a savepoint in the database to ensure that
    // no repair of the database is needed on restart.
    store.savepoint();

    info!("Sleeping {SLEEP_BEFORE_HALT:?} before halting...");
    sleep(SLEEP_BEFORE_HALT).await;

    Err(HaltAndWait::new(format!(
        "reached configured halt height {height}; unset ARC_HALT_AT_BLOCK_HEIGHT to resume"
    ))
    .into())
}

fn halt_cutoff(next_height: Height, halt_height: Option<Height>) -> Option<Height> {
    halt_height.filter(|halt| next_height >= *halt)
}

/// Drives `check` past the pre-halt sleep and returns the error.
///
/// The caller runs under `tokio::test(start_paused = true)`.
#[cfg(test)]
pub(crate) async fn await_halt<T>(check: impl Future<Output = eyre::Result<T>>) -> eyre::Report {
    tokio::pin!(check);
    tokio::select! {
        biased;
        _ = &mut check => panic!("halt returned before the pre-halt delay"),
        _ = tokio::task::yield_now() => {}
    }
    tokio::time::advance(SLEEP_BEFORE_HALT).await;
    match check.await {
        Err(error) => error,
        Ok(_) => panic!("a height at or above the cutoff must halt"),
    }
}

#[cfg(test)]
mod tests {
    use bytesize::ByteSize;
    use tempfile::tempdir;

    use arc_consensus_db::{DbMetrics, DbUpgrade};

    use super::*;

    async fn test_store() -> (Store, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let store = Store::open(
            dir.path().join("db"),
            DbMetrics::default(),
            DbUpgrade::Skip,
            ByteSize::mib(64),
        )
        .await
        .unwrap();
        (store, dir)
    }

    #[test]
    fn halt_covers_the_cutoff_and_every_height_above_it() {
        let halt = Some(Height::new(10));
        assert_eq!(halt_cutoff(Height::new(9), halt), None);
        assert_eq!(halt_cutoff(Height::new(10), halt), halt);
        assert_eq!(halt_cutoff(Height::new(11), halt), halt);
        assert_eq!(halt_cutoff(Height::new(11), None), None);
    }

    #[tokio::test]
    async fn check_halt_height_continues_below_the_cutoff() {
        let (store, _dir) = test_store().await;
        check_halt_height(&store, Height::new(9), Some(Height::new(10)))
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn check_halt_height_waits_then_returns_halt_and_wait() {
        let (store, _dir) = test_store().await;
        let error = await_halt(check_halt_height(
            &store,
            Height::new(10),
            Some(Height::new(10)),
        ))
        .await;
        let halt = error
            .downcast_ref::<HaltAndWait>()
            .expect("halt is HaltAndWait");
        assert!(
            halt.reason.contains("unset ARC_HALT_AT_BLOCK_HEIGHT"),
            "{}",
            halt.reason
        );
    }
}

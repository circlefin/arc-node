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

//! Prometheus metrics for blocklist rejections at mempool validation.
//!
//! The blocklisted address is not a label (avoids cardinality); it can be found in logs.

/// Counter of transactions rejected because a transaction address is blocklisted.
pub const BLOCKLIST_REJECTION: &str = "arc_tx_blocklist_rejection_total";

/// Records a blocklist rejection to Prometheus.
pub fn record_blocklist_rejection() {
    metrics::counter!(BLOCKLIST_REJECTION).increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    #[test]
    fn record_blocklist_rejection_increments_counter() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, record_blocklist_rejection);

        let snapshot = snapshotter.snapshot().into_vec();
        let (key, _, _, value) = snapshot.first().expect("counter recorded");
        assert_eq!(key.key().name(), BLOCKLIST_REJECTION);
        assert_eq!(value, &DebugValue::Counter(1));
    }
}

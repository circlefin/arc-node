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

//! Withdrawals payload validation e2e tests.
//!
//! Verifies that the Engine API rejects a block proposed by a bad validator
//! with a non-empty withdrawals list, since Arc never applies withdrawals to balances.

use alloy_rpc_types_engine::PayloadStatusEnum;
use arc_consensus_types::header::ArcHeaderVersion;
use arc_execution_e2e::{ArcSetup, ArcTestNode};
use eyre::Result;
use rstest::rstest;

use super::helpers::payload::{build_arc_payload, mutate_arc_payload};

/// A payload with a non-empty withdrawals list is rejected as INVALID via `engine_newPayload`.
#[rstest]
#[case::v1(Some(ArcHeaderVersion::V1))]
#[case::legacy(None)]
#[tokio::test]
async fn test_payload_with_withdrawals_rejected(
    #[case] version: Option<ArcHeaderVersion>,
) -> Result<()> {
    reth_tracing::init_test_tracing();

    let node = ArcTestNode::start(ArcSetup::new().with_forced_header_version(version)).await?;

    let mut payload = build_arc_payload(&node).await?;

    mutate_arc_payload(&mut payload, |inner| {
        inner.payload_inner.withdrawals = vec![Default::default()];
    })?;

    let status = node.new_payload_arc(&payload).await?;

    match status {
        PayloadStatusEnum::Invalid { validation_error } => {
            assert_eq!(validation_error, "Withdrawals are not supported");
        }
        other => panic!("Expected INVALID status for withdrawals payload, got {other:?}"),
    }

    Ok(())
}

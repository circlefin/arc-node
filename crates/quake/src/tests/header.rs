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

//! Pins the block header layout a node serves over `eth_`.

use alloy_primitives::B256;
use arc_consensus_types::rpc_header::ArcRpcBlock;
use color_eyre::eyre::{ensure, eyre, Result, WrapErr};
use serde_json::{json, Value};
use tracing::debug;

use super::{
    in_parallel, quake_test, CheckResult, RpcClientFactory, TestOutcome, TestParams, TestResult,
};
use crate::testnet::Testnet;

/// The six V1 commitments a served block nests under `arc`.
const ARC_FIELD_KEYS: [&str; 6] = [
    "height",
    "forkId",
    "timestampNanos",
    "proposer",
    "encryptedApsStateRoot",
    "nextBlockValidatorSetHash",
];

/// Checks a served block is a V1 Arc block whose reported hash a client recomputes, returning that
/// hash. A regression to Legacy drops `version` and `arc`, so the version check fails first and
/// names the missing key.
fn verify_v1_block(block: &Value) -> Result<B256> {
    let version = block
        .get("version")
        .ok_or_else(|| eyre!("block omits the top-level `version` key: {block}"))?;
    ensure!(
        version.as_str() == Some("0x1"),
        "block `version` is {version}, expected \"0x1\": {block}"
    );

    let arc = block
        .get("arc")
        .and_then(Value::as_object)
        .ok_or_else(|| eyre!("block omits the `arc` commitments object: {block}"))?;
    for key in ARC_FIELD_KEYS {
        ensure!(arc.contains_key(key), "block `arc` omits `{key}`: {block}");
    }

    let rpc_block: ArcRpcBlock = serde_json::from_value(block.clone())
        .wrap_err_with(|| format!("block does not decode as an Arc RPC block: {block}"))?;
    let served_hash = rpc_block.header.hash;
    let recomputed = rpc_block
        .header
        .into_arc_header()
        .wrap_err_with(|| format!("served header is not a consistent V1: {block}"))?
        .hash_slow();
    ensure!(
        served_hash == recomputed,
        "served hash {served_hash} does not match the hash recomputed from the header parts \
         ({recomputed}): {block}"
    );

    Ok(served_hash)
}

#[quake_test(
    group = "header",
    name = "latest_block_is_v1_and_the_served_hash_recomputes"
)]
fn latest_block_is_v1_and_the_served_hash_recomputes<'a>(
    testnet: &'a Testnet,
    factory: &'a RpcClientFactory,
    _params: &'a TestParams,
) -> TestResult<'a> {
    Box::pin(async move {
        debug!("Checking the latest block header layout on every node...");

        let node_urls = testnet.nodes_metadata.all_execution_urls();
        let results = in_parallel(&node_urls, factory, |client| async move {
            let block: Value = client
                .rpc_request("eth_getBlockByNumber", json!(["latest", false]), 0)
                .await
                .wrap_err("eth_getBlockByNumber(latest) failed")?;
            verify_v1_block(&block)
        })
        .await;

        let mut outcome = TestOutcome::new();
        for (name, url, result) in results {
            match result {
                Ok(hash) => outcome.add_check(CheckResult::success(
                    name,
                    format!("{url} served a V1 latest block, hash {hash} recomputes"),
                )),
                Err(e) => outcome.add_check(CheckResult::failure(name, format!("{url} - {e:#}"))),
            }
        }

        outcome
            .auto_summary(
                "Every node serves a V1 latest block whose hash recomputes",
                "{} node(s) served a non-V1 or unverifiable latest block",
            )
            .into_result()
    })
}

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

//! Genesis resolution for a node whose execution layer has expired genesis.

use std::sync::Arc;

use arc_execution_config::chainspec::{bundled_chainspec_for_chain_id, ArcChainSpec};
use eyre::{bail, eyre, Context};
use reth_chainspec::EthChainSpec;
use tracing::warn;

use crate::engine::EthereumAPI;
use crate::errors::EngineApiRpcError;
use crate::json_structures::ExecutionBlock;

/// Marks a failure to rebuild genesis locally, so callers can tell it apart from
/// an EL that is merely unreachable. The configured file or the chain ID is wrong,
/// and no number of retries will change that.
#[derive(Debug, thiserror::Error)]
#[error("genesis could not be recovered without the execution layer")]
pub struct GenesisRecoveryFailed;

/// Whether local genesis recovery failed, i.e. retrying is pointless and the node
/// needs a configuration change.
pub fn is_recovery_failure(err: &eyre::Report) -> bool {
    err.chain().any(|cause| cause.is::<GenesisRecoveryFailed>())
}

/// Read the genesis block, tolerating an execution layer that has pruned it.
///
/// Once genesis falls below the EL's static-file floor, `eth_getBlockByNumber(0)`
/// answers with the pruned-history error instead of a block, which would otherwise
/// stop the node from starting.
///
/// Genesis is static, so recover it locally instead of depending on history the EL
/// is entitled to discard. `genesis_file` is the same JSON the EL was started with
/// and is authoritative when present; without it only a named network can be
/// resolved, from its bundled chainspec. This mirrors the pair
/// [`set_osaka_from_genesis_file`](crate::engine::Engine::set_osaka_from_genesis_file)
/// and [`set_osaka_from_chain_id`](crate::engine::Engine::set_osaka_from_chain_id).
pub async fn resolve_genesis_block(
    eth: &dyn EthereumAPI,
    chain_id: u64,
    genesis_file: Option<&str>,
) -> eyre::Result<ExecutionBlock> {
    match eth.get_genesis_block().await {
        Ok(block) => Ok(block),
        Err(err) if EngineApiRpcError::report_is_pruned_history(&err) => {
            // Both causes are flattened into context strings because eyre cannot
            // hold a `Report` as the source of another.
            genesis_without_el(chain_id, genesis_file).map_err(|recovery_err| {
                eyre::Report::new(GenesisRecoveryFailed)
                    .wrap_err(format!("{recovery_err:#}"))
                    .wrap_err(format!("execution layer refused genesis: {err:#}"))
            })
        }
        Err(err) => Err(err),
    }
}

fn genesis_without_el(chain_id: u64, genesis_file: Option<&str>) -> eyre::Result<ExecutionBlock> {
    let (spec, source) = match genesis_file {
        Some(path) => (chainspec_from_genesis_file(path)?, path),
        None => (
            bundled_chainspec_for_chain_id(chain_id).ok_or_else(|| {
                eyre!(
                    "chain ID {chain_id} has no bundled chainspec and no genesis file was \
                     configured, so genesis cannot be recovered without the execution layer"
                )
            })?,
            "bundled chainspec",
        ),
    };

    // A genesis file for the wrong network parses fine and yields a plausible
    // hash. Consensus derives its network ID from that hash, so accepting one
    // would leave the node unable to peer, with nothing in the log to say why.
    if spec.chain_id() != chain_id {
        bail!(
            "genesis from {source} is for chain ID {}, but the execution layer reports {chain_id}",
            spec.chain_id()
        );
    }

    let header = spec.genesis_header().inner();
    let block = ExecutionBlock {
        block_hash: spec.genesis_hash(),
        block_number: header.number,
        parent_hash: header.parent_hash,
        timestamp: header.timestamp,
    };

    warn!(
        chain_id,
        source,
        genesis_hash = %block.block_hash,
        "Execution layer has expired genesis; recovered it locally"
    );
    Ok(block)
}

/// Build the chainspec the EL was started with from its genesis JSON.
///
/// Shared with [`Engine::set_osaka_from_genesis_file`](crate::engine::Engine::set_osaka_from_genesis_file)
/// so the recovered genesis hash and the Osaka activation decision are derived
/// from the same file the same way.
pub(crate) fn chainspec_from_genesis_file(path: &str) -> eyre::Result<Arc<ArcChainSpec>> {
    let raw = std::fs::read_to_string(path)
        .wrap_err_with(|| format!("Failed to read genesis file: {path}"))?;
    let genesis: alloy_genesis::Genesis = serde_json::from_str(&raw)
        .wrap_err_with(|| format!("Failed to parse genesis file: {path}"))?;
    Ok(Arc::new(ArcChainSpec::from(genesis)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mocks::MockEthereumAPI;
    use alloy_primitives::B256;
    use arc_shared::chain_ids::{LOCALDEV_CHAIN_ID, TESTNET_CHAIN_ID};
    use eyre::Report;

    /// Genesis hash of the bundled testnet chainspec. Pinned so a change to the
    /// bundled genesis cannot silently change the network ID consensus derives.
    const TESTNET_GENESIS_HASH: &str =
        "0xe20e653af4441e8c6088e172b129d56420139824400477287b46e7101ae2bb1f";

    fn pruned_history_error() -> Report {
        Report::new(EngineApiRpcError::new(
            4444,
            "pruned history unavailable",
            None,
        ))
        .wrap_err("EthereumIPC get_genesis_block call failed")
    }

    /// An EL that has expired genesis, and never anything else.
    fn pruned_el() -> MockEthereumAPI {
        let mut eth = MockEthereumAPI::new();
        eth.expect_get_genesis_block()
            .returning(|| Err(pruned_history_error()));
        eth
    }

    /// Timestamp written into test genesis files. Carried into the resolved block,
    /// so it identifies the file as the source.
    const FILE_GENESIS_TIMESTAMP: u64 = 0x2a;

    /// Writes a genesis file with a chain ID and a timestamp. Every other field
    /// defaults, which is enough to produce a hash and to exercise the chain-ID
    /// check.
    fn genesis_file(chain_id: u64) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            serde_json::json!({
                "config": { "chainId": chain_id },
                "timestamp": format!("0x{FILE_GENESIS_TIMESTAMP:x}"),
            })
            .to_string(),
        )
        .unwrap();
        file
    }

    #[tokio::test]
    async fn a_healthy_el_answers_for_itself() {
        let mut eth = MockEthereumAPI::new();
        eth.expect_get_genesis_block().returning(|| {
            Ok(ExecutionBlock {
                block_hash: B256::repeat_byte(0xaa),
                block_number: 0,
                parent_hash: B256::ZERO,
                timestamp: 1,
            })
        });

        let block = resolve_genesis_block(&eth, TESTNET_CHAIN_ID, None)
            .await
            .unwrap();

        assert_eq!(block.block_hash, B256::repeat_byte(0xaa));
    }

    #[tokio::test]
    async fn a_named_network_falls_back_to_its_bundled_chainspec() {
        let block = resolve_genesis_block(&pruned_el(), TESTNET_CHAIN_ID, None)
            .await
            .unwrap();

        assert_eq!(block.block_number, 0);
        assert_eq!(block.block_hash.to_string(), TESTNET_GENESIS_HASH);
    }

    /// The bundled localdev chainspec is a build-time artefact that rarely matches
    /// a generated chain, so the configured file has to win.
    #[tokio::test]
    async fn a_configured_genesis_file_wins_over_the_bundled_chainspec() {
        let file = genesis_file(LOCALDEV_CHAIN_ID);
        let path = file.path().to_str().unwrap();

        let block = resolve_genesis_block(&pruned_el(), LOCALDEV_CHAIN_ID, Some(path))
            .await
            .unwrap();

        assert_eq!(block.block_number, 0);
        // Only the file carries this timestamp, so the block came from its contents
        // rather than from the chainspec compiled in for the same chain ID.
        assert_eq!(block.timestamp, FILE_GENESIS_TIMESTAMP);
        // The hash has to follow the file too: it is the field consensus derives the
        // network ID from, so taking it from the bundled spec would defeat the point.
        let bundled = bundled_chainspec_for_chain_id(LOCALDEV_CHAIN_ID).unwrap();
        assert_ne!(block.block_hash, bundled.genesis_hash());
    }

    /// Recovering the wrong genesis is worse than not starting: the node would come
    /// up with a network ID no peer shares.
    #[tokio::test]
    async fn a_genesis_file_for_another_chain_is_refused() {
        let file = genesis_file(LOCALDEV_CHAIN_ID);

        let err = resolve_genesis_block(
            &pruned_el(),
            TESTNET_CHAIN_ID,
            Some(file.path().to_str().unwrap()),
        )
        .await
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("but the execution layer reports"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn an_unknown_chain_cannot_be_recovered() {
        let err = resolve_genesis_block(&pruned_el(), 999_999, None)
            .await
            .unwrap_err();

        assert!(
            format!("{err:#}").contains("no bundled chainspec"),
            "{err:?}"
        );
    }

    /// The fallback exists for one error code. Anything else is a live EL failing,
    /// and hiding it behind a local genesis would mask a real fault.
    #[tokio::test]
    async fn other_rpc_errors_are_not_recovered() {
        let mut eth = MockEthereumAPI::new();
        eth.expect_get_genesis_block().returning(|| {
            Err(Report::new(EngineApiRpcError::new(
                -32603,
                "Internal error",
                None,
            )))
        });

        let err = resolve_genesis_block(&eth, TESTNET_CHAIN_ID, None)
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("Internal error"), "{err:?}");
    }

    /// A null genesis (the EL returns no block rather than a JSON-RPC error) must
    /// not be mistaken for pruned history and must not take the chainspec path.
    #[tokio::test]
    async fn a_missing_genesis_block_is_not_recovered() {
        let mut eth = MockEthereumAPI::new();
        eth.expect_get_genesis_block()
            .returning(|| Err(eyre::eyre!("Genesis block not found")));

        let err = resolve_genesis_block(&eth, TESTNET_CHAIN_ID, None)
            .await
            .unwrap_err();

        assert!(
            format!("{err:#}").contains("Genesis block not found"),
            "{err:?}"
        );
        assert!(!is_recovery_failure(&err), "{err:?}");
    }

    /// The original RPC failure has to survive into the message, otherwise a failed
    /// recovery reads as a plain config error with no sign the EL pruned anything.
    #[tokio::test]
    async fn a_failed_recovery_still_reports_why_it_ran() {
        let err = resolve_genesis_block(&pruned_el(), 999_999, None)
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("4444"), "{err:?}");
    }
}

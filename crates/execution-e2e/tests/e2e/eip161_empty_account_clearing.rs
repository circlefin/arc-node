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

//! EIP-161 empty-account clearing guards: an empty account must never survive in
//! the trie, whether it is touched empty within one transaction or drained to
//! empty across blocks.

use alloy_network::ReceiptResponse;
use alloy_primitives::{address, keccak256, Address, Bytes, B256, U256};
use alloy_rpc_types_eth::{TransactionInput, TransactionRequest};
use alloy_signer::Signer;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{sol, SolCall, SolStruct};
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use arc_precompiles::helpers::NATIVE_FIAT_TOKEN_ADDRESS;
use eyre::{Result, WrapErr};
use reth_db_api::{tables, transaction::DbTx};
use reth_node_metrics::recorder::install_prometheus_recorder;
use reth_provider::{AccountReader, BlockNumReader, DatabaseProviderFactory, StateProviderFactory};
use std::time::Duration;

/// Fresh address with no genesis allocation. A zero-value call touches it but
/// leaves it empty (nonce 0, balance 0, no code).
const FRESH_EOA: Address = address!("0x00000000000000000000000000000000e1610000");

/// Where the drained balance is sent; a live non-empty account used as the
/// positive control that the trie read returns present accounts.
const DRAIN_DESTINATION: Address = address!("0x00000000000000000000000000000000f00ded01");

sol! {
    function DOMAIN_SEPARATOR() external view returns (bytes32);

    struct TransferWithAuthorization {
        address from;
        address to;
        uint256 value;
        uint256 validAfter;
        uint256 validBefore;
        bytes32 nonce;
    }

    function transferWithAuthorization(
        address from,
        address to,
        uint256 value,
        uint256 validAfter,
        uint256 validBefore,
        bytes32 nonce,
        bytes signature
    ) external;
}

/// Builds an EIP-3009 authorization that drains `value` from `signer` without
/// incrementing the signer's account nonce.
pub(crate) async fn signed_drain_calldata(
    node: &ArcTestNode,
    signer: &PrivateKeySigner,
    to: Address,
    value: U256,
) -> Result<Bytes> {
    let ret = node
        .call(TransactionRequest {
            to: Some(TxKind::Call(NATIVE_FIAT_TOKEN_ADDRESS)),
            input: TransactionInput::new(Bytes::from(DOMAIN_SEPARATORCall {}.abi_encode())),
            ..Default::default()
        })
        .await?;
    let domain_separator = DOMAIN_SEPARATORCall::abi_decode_returns(&ret)?;

    let auth = TransferWithAuthorization {
        from: signer.address(),
        to,
        value,
        validAfter: U256::ZERO,
        validBefore: U256::MAX,
        nonce: B256::repeat_byte(0x11),
    };
    let digest = keccak256(
        [
            [0x19u8, 0x01u8].as_slice(),
            domain_separator.as_slice(),
            auth.eip712_hash_struct().as_slice(),
        ]
        .concat(),
    );
    let sig = signer.sign_hash(&digest).await?;

    Ok(Bytes::from(
        transferWithAuthorizationCall {
            from: auth.from,
            to: auth.to,
            value: auth.value,
            validAfter: auth.validAfter,
            validBefore: auth.validBefore,
            nonce: auth.nonce,
            signature: Bytes::copy_from_slice(&sig.as_bytes()),
        }
        .abi_encode(),
    ))
}

/// A zero-value transaction to a fresh EOA touches the recipient but leaves it
/// empty. The touched empty account is cleared, never persisted as an empty trie
/// entry — the behavior is spec-fixed (Spurious Dragon), identical before and
/// after the reth 2.2 upgrade.
///
/// Trie membership is the only RPC/state-observable that reflects clearing:
/// `balance`/`nonce`/`code` all read zero whether the account was cleared or
/// persisted empty, so the assertion checks `basic_account` directly.
#[tokio::test]
async fn zero_value_call_to_fresh_eoa_clears_empty_account() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let tx_hash = node
        .send_tx(
            signer.clone(),
            TransactionRequest {
                from: Some(signer.address()),
                to: Some(TxKind::Call(FRESH_EOA)),
                value: Some(U256::ZERO),
                ..Default::default()
            },
        )
        .await?;
    node.produce_block().await?;
    let receipt = node.get_receipt(tx_hash).await?;
    assert!(receipt.status());

    let state = node.node.inner.provider().latest()?;
    let account = state.basic_account(&FRESH_EOA)?;
    assert!(account.is_none());
    Ok(())
}

/// Funds a fresh account, then drains it in a later block through a relayed
/// EIP-3009 authorization. Because the account never sends a transaction, it
/// ends with zero nonce, balance, and code and must be removed under EIP-161.
async fn run_drain_scenario(setup: ArcSetup) -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(setup).await?;
    let funder = node.wallet_signer(0)?;
    let recipient = PrivateKeySigner::random();
    let recipient_address = recipient.address();
    let drain_value = U256::from(1_000_000u64);
    let fund_native = U256::from(1_000_000_000_000_000_000u64);

    let fund_tx = node
        .send_tx(
            funder.clone(),
            TransactionRequest {
                from: Some(funder.address()),
                to: Some(TxKind::Call(recipient_address)),
                value: Some(fund_native),
                ..Default::default()
            },
        )
        .await?;
    node.produce_block().await?;
    assert!(node.get_receipt(fund_tx).await?.status());
    assert_eq!(node.balance(recipient_address, None).await?, fund_native);

    let drain_calldata =
        signed_drain_calldata(&node, &recipient, DRAIN_DESTINATION, drain_value).await?;
    let drain_tx = node
        .send_tx(
            funder.clone(),
            TransactionRequest {
                from: Some(funder.address()),
                to: Some(TxKind::Call(NATIVE_FIAT_TOKEN_ADDRESS)),
                input: TransactionInput::new(drain_calldata),
                gas: Some(500_000),
                ..Default::default()
            },
        )
        .await?;
    node.produce_block().await?;
    let drain_receipt = node.get_receipt(drain_tx).await?;
    assert!(drain_receipt.status(), "drain reverted");
    let drain_block = drain_receipt
        .block_number
        .ok_or_else(|| eyre::eyre!("drain receipt is missing its block number"))?;
    assert_eq!(node.balance(recipient_address, None).await?, U256::ZERO);
    assert_eq!(node.nonce(recipient_address, None).await?, 0);

    // Wait until the drain block is persisted, then read HashedAccounts directly so the check
    // cannot be masked by normalized in-memory state.
    let provider = node.node.inner.provider();
    let mut persisted_blocks = provider
        .canonical_in_memory_state()
        .subscribe_persisted_block();
    tokio::time::timeout(
        Duration::from_secs(10),
        persisted_blocks.wait_for(|block| block.is_some_and(|block| block.number >= drain_block)),
    )
    .await
    .wrap_err_with(|| format!("timed out waiting for drain block {drain_block} to persist"))??;
    let database = provider.database_provider_ro()?;
    assert!(
        database.last_block_number()? >= drain_block,
        "drain block {drain_block} was not persisted"
    );
    let tx = database.tx_ref();

    assert!(
        tx.get::<tables::HashedAccounts>(keccak256(recipient_address))?
            .is_none(),
        "drained account retained in HashedAccounts"
    );
    assert!(
        tx.get::<tables::HashedAccounts>(keccak256(DRAIN_DESTINATION))?
            .is_some(),
        "drain destination missing from HashedAccounts — database read did not reflect persisted state"
    );

    Ok(())
}

/// Reads `arc_payload_state_root_source_total{source}` from the node's process-wide
/// Prometheus recorder; relies on nextest running each test in its own process.
fn state_root_source_count(source: &str) -> u64 {
    let series = format!("arc_payload_state_root_source_total{{source=\"{source}\"}}");
    install_prometheus_recorder()
        .handle()
        .render()
        .lines()
        .find_map(|line| {
            let (name, value) = line.rsplit_once(' ')?;
            name.ends_with(&series).then(|| value.parse().ok())?
        })
        .unwrap_or(0)
}

#[tokio::test]
async fn drained_empty_account_is_not_retained_in_hashed_accounts_parallel() -> Result<()> {
    run_drain_scenario(
        ArcSetup::new()
            .with_persistence_threshold(0)
            .with_memory_block_buffer_target(0),
    )
    .await?;

    assert!(
        state_root_source_count("sync") > 0,
        "builder without a shared trie must seal with the sync state root"
    );
    Ok(())
}

#[tokio::test]
async fn drained_empty_account_is_not_retained_in_hashed_accounts_sequential() -> Result<()> {
    run_drain_scenario(
        ArcSetup::new()
            .with_parallel_state_root(false)
            .with_persistence_threshold(0)
            .with_memory_block_buffer_target(0),
    )
    .await
}

/// The builder seals with the shared sparse trie's root and `newPayload` re-executes,
/// so the drain block is accepted only if both roots clear the drained account.
#[tokio::test]
async fn drained_empty_account_is_not_retained_in_hashed_accounts_shared_sparse_trie() -> Result<()>
{
    run_drain_scenario(
        ArcSetup::new()
            .with_share_sparse_trie(true)
            .with_persistence_threshold(0)
            .with_memory_block_buffer_target(0),
    )
    .await?;

    assert!(
        state_root_source_count("sparse_trie") > 0,
        "builder never sealed with the shared sparse trie's root"
    );
    assert_eq!(
        state_root_source_count("sync"),
        0,
        "builder fell back to the sync state root"
    );
    Ok(())
}

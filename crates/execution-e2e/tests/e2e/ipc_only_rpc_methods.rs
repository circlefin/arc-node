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

//! Launched-node coverage for debug methods Arc keeps off public transports.
//!
//! The node serves HTTP with every namespace enabled, so a method-not-found here
//! comes from Arc's removal, not from the `debug` namespace being off. Unit tests
//! check removal against Arc's own list; this checks that list against the names
//! reth registers.

use alloy_primitives::{address, Address, U256};
use alloy_rpc_types_eth::TransactionRequest;
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use eyre::Result;
use jsonrpsee::core::ClientError;
use jsonrpsee::types::ErrorCode;

/// Recipient with zero balance in genesis.
const RECIPIENT: Address = address!("0x000000000000000000000000000000000000bEEF");

#[tokio::test]
async fn ipc_only_debug_methods_absent_on_http() -> Result<()> {
    reth_tracing::init_test_tracing();
    let node = ArcTestNode::start(ArcSetup::new()).await?;

    let control = node
        .raw_rpc_request("debug_getRawHeader", r#"["latest"]"#)
        .await?;
    assert!(
        control.is_ok(),
        "debug namespace must be served on HTTP, got {control:?}"
    );

    for (method, params) in [
        ("debug_clearTxpool", "[]"),
        ("debug_subscribe", r#"["traceChain","0x0","0x1"]"#),
        ("debug_unsubscribe", r#"["0x1"]"#),
    ] {
        let response = node.raw_rpc_request(method, params).await?;
        let Err(ClientError::Call(err)) = response else {
            panic!("{method} must be rejected on HTTP, got {response:?}");
        };
        assert_eq!(
            err.code(),
            ErrorCode::MethodNotFound.code(),
            "{method}: {err:?}"
        );
    }

    Ok(())
}

/// `debug` stays public, so its access-list lookup must not answer for the
/// pool-derived pending block, whether or not pending transactions are exposed.
#[tokio::test]
async fn raw_block_access_list_rejects_pending_block() -> Result<()> {
    reth_tracing::init_test_tracing();

    for (label, setup) in [
        ("filter on", ArcSetup::new()),
        ("filter off", ArcSetup::new().with_expose_pending_txs()),
    ] {
        let node = ArcTestNode::start(setup).await?;
        let signer = node.wallet_signer(0)?;
        let sender = signer.address();
        node.send_tx(
            signer,
            TransactionRequest {
                from: Some(sender),
                to: Some(TxKind::Call(RECIPIENT)),
                value: Some(U256::from(1u64)),
                ..Default::default()
            },
        )
        .await?;

        let response = node
            .raw_rpc_request("debug_getRawBlockAccessList", r#"["pending"]"#)
            .await?;
        let Err(ClientError::Call(err)) = response else {
            panic!("{label}: pending must return no access list, got {response:?}");
        };
        assert_eq!(err.message(), "block not found: pending", "{label}");
    }

    Ok(())
}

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

//! System transaction boundary validation tests.

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, TxKind, U256};
use alloy_rpc_types_engine::PayloadStatusEnum;
use alloy_rpc_types_eth::BlockNumberOrTag;
use arc_execution_e2e::{ArcSetup, ArcTestNode};
use arc_execution_txpool::{ArcPooledTransaction, ArcTransactionValidatorError};
use arc_primitives::{ArcTxEnvelope, SYSTEM_ADDRESS};
use eyre::Result;
use reth_primitives_traits::Recovered;
use reth_transaction_pool::{
    error::{InvalidPoolTransactionError, PoolErrorKind},
    TransactionOrigin, TransactionPool,
};

use super::helpers::payload::mutate_payload;

fn system_tx(nonce: u64) -> ArcTxEnvelope {
    ArcTxEnvelope::new_system_tx(1337, nonce, TxKind::Call(Address::ZERO), Default::default())
}

#[tokio::test]
async fn test_system_tx_is_rejected_from_pool() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node = ArcTestNode::start(ArcSetup::new()).await?;
    let nonce = node.nonce(SYSTEM_ADDRESS, None).await?;
    let transaction = system_tx(nonce);
    let encoded_length = transaction.encode_2718_len();
    let transaction = ArcPooledTransaction::new(
        Recovered::new_unchecked(transaction, SYSTEM_ADDRESS),
        encoded_length,
    );

    let error = node
        .node
        .inner
        .pool
        .add_transaction(TransactionOrigin::External, transaction)
        .await;
    let error = error.expect_err("system transaction should be rejected from the pool");
    let PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Other(error)) = &error.kind
    else {
        return Err(eyre::eyre!(
            "unexpected transaction pool rejection: {error:?}"
        ));
    };
    assert!(matches!(
        error
            .as_any()
            .downcast_ref::<ArcTransactionValidatorError>(),
        Some(ArcTransactionValidatorError::SystemTransactionError)
    ));

    Ok(())
}

#[tokio::test]
async fn test_system_tx_payload_is_rejected() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node = ArcTestNode::start(ArcSetup::new()).await?;
    let parent = node.get_block(BlockNumberOrTag::Latest).await?;
    let nonce = node.nonce(SYSTEM_ADDRESS, None).await?;

    let mut payload = node.build_payload().await?;
    assert!(payload.payload.as_v1().base_fee_per_gas > U256::ZERO);

    let transaction = system_tx(nonce);
    mutate_payload(&mut payload, |payload| {
        payload.as_v1_mut().transactions = vec![transaction.encoded_2718().into()];
    })?;

    let status = node.new_payload(payload).await?;
    assert!(
        matches!(
            &status,
            PayloadStatusEnum::Invalid { validation_error }
                if validation_error.contains("system transactions are not supported")
        ),
        "expected system transaction payload to be INVALID, got {status:?}"
    );

    let latest = node.get_block(BlockNumberOrTag::Latest).await?;
    assert_eq!(latest.header.hash, parent.header.hash);
    assert_eq!(node.nonce(SYSTEM_ADDRESS, None).await?, nonce);

    Ok(())
}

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

//! E2E regression: a constructor that runs SELFDESTRUCT with live code after it must halt at
//! SELFDESTRUCT.
//!
//! Under revm 40 the interpreter loop stops only when an instruction returns
//! `Err(InstructionResult)`; returning `Ok(())` after `halt()` lets the loop keep executing the
//! bytecode that follows SELFDESTRUCT. Terminal SELFDESTRUCT (the existing
//! `selfdestruct_beneficiary` initcode) hides this because the op is last. A constructor with
//! trailing init code exposes it: the RPC path surfaced an "internal eth error" from
//! `eth_estimateGas`/`eth_call`, and block execution ran corrupted create-frame state.

use alloy_network::ReceiptResponse;
use alloy_primitives::{Bytes, U256};
use alloy_rpc_types_eth::{BlockId, BlockNumberOrTag, TransactionInput, TransactionRequest};
use arc_execution_e2e::{ArcSetup, ArcTestNode, TxKind};
use eyre::Result;

/// Initcode with LIVE code after SELFDESTRUCT:
/// `PUSH1 0x00; SELFDESTRUCT; PUSH1 0x01; PUSH1 0x00; RETURN`.
/// A correct SELFDESTRUCT halts the create frame before the trailing RETURN, so the account is
/// created-and-destroyed with no runtime code. If the loop fails to stop, the RETURN runs (or the
/// frame errors), diverging from correct behavior.
const SELFDESTRUCT_THEN_RETURN: [u8; 8] = [0x60, 0x00, 0xff, 0x60, 0x01, 0x60, 0x00, 0xf3];

#[tokio::test]
async fn test_constructor_selfdestruct_with_trailing_code_halts() -> Result<()> {
    reth_tracing::init_test_tracing();

    let mut node = ArcTestNode::start(ArcSetup::new()).await?;
    let signer = node.wallet_signer(0)?;
    let deployer = signer.address();
    let nonce = node
        .nonce(deployer, Some(BlockId::Number(BlockNumberOrTag::Pending)))
        .await?;
    let created = deployer.create(nonce);

    let create_request = TransactionRequest {
        from: Some(deployer),
        to: Some(TxKind::Create),
        value: Some(U256::ZERO),
        nonce: Some(nonce),
        gas: Some(200_000),
        input: TransactionInput::new(Bytes::from(SELFDESTRUCT_THEN_RETURN.to_vec())),
        ..Default::default()
    };

    // eth_estimateGas is the exact RPC that returned "internal eth error" before the fix; it must
    // now succeed with a finite estimate.
    let estimated = node.estimate_gas(create_request.clone()).await?;
    assert!(
        estimated > U256::ZERO,
        "estimateGas should return a finite estimate, got {estimated}"
    );

    // Execute for real: the deploy must succeed and the frame must halt at SELFDESTRUCT.
    let tx = node.send_tx(signer, create_request).await?;
    node.produce_block().await?;

    let receipt = node.get_receipt(tx).await?;
    assert!(
        receipt.status(),
        "constructor-selfdestruct deploy should succeed"
    );

    // The trailing RETURN must never run, so the self-destructed account has no code.
    let code = node
        .get_code(created, Some(BlockId::Number(BlockNumberOrTag::Latest)))
        .await?;
    assert!(
        code.is_empty(),
        "SELFDESTRUCT must halt before the trailing RETURN; deployed code was {code}"
    );

    Ok(())
}

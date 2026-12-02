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

//! Shared pieces of the `CallFrom` (`Multicall3From` / `Memo`) e2e tests.

use alloy_primitives::{address, Address, Bytes};
use alloy_rpc_types_eth::{TransactionInput, TransactionReceipt, TransactionRequest};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{sol, SolCall};
use arc_evm_node::rpc_types::ArcRpcReceipt;
use arc_execution_config::call_from::MULTICALL3_FROM_ADDRESS;
use arc_execution_e2e::{ArcTestNode, TxKind};
use eyre::Result;

use super::utils::send_and_mine;

sol! {
    interface IMulticall3From {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }

        struct Result {
            bool success;
            bytes returnData;
        }

        function aggregate3(Call3[] calldata calls) external returns (Result[] memory returnData);
    }

    interface IMemo {
        function memo(address target, bytes calldata data, bytes32 memoId, bytes calldata memoData)
            external;
    }

    interface ICallFrom {
        function callFrom(address sender, address target, bytes calldata data)
            external
            returns (bool success, bytes memory returnData);
    }
}

/// Recipient of the value a `CallFrom` child sends.
pub const RECIPIENT: Address = address!("0x00000000000000000000000000000000c0ffee01");

/// 0.01 USDC in native 18-decimal units.
pub const AMOUNT: u64 = 10_000_000_000_000_000;

/// An `aggregate3` entry for `target` that tolerates its failure, so the batch succeeds either way.
pub fn allow_failure(target: Address, call_data: Bytes) -> IMulticall3From::Call3 {
    IMulticall3From::Call3 {
        target,
        allowFailure: true,
        callData: call_data,
    }
}

/// Sends an `aggregate3` batch to `Multicall3From` with `gas`, mines it, and returns the receipt.
pub async fn mine_aggregate3(
    node: &mut ArcTestNode,
    signer: PrivateKeySigner,
    calls: Vec<IMulticall3From::Call3>,
    gas: u64,
) -> Result<TransactionReceipt<ArcRpcReceipt>> {
    let sender = signer.address();
    let calldata = IMulticall3From::aggregate3Call { calls }.abi_encode();
    send_and_mine(
        node,
        signer,
        TransactionRequest {
            from: Some(sender),
            to: Some(TxKind::Call(MULTICALL3_FROM_ADDRESS)),
            gas: Some(gas),
            input: TransactionInput::new(calldata.into()),
            ..Default::default()
        },
    )
    .await
}

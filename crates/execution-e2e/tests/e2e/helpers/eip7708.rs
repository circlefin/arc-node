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

//! Shared EIP-7708 test constants and helpers.
//!
//! The constants and the Transfer log decoding live in [`arc_execution_e2e::eip7708`], which the
//! per-block balance check also uses; this module re-exports them for the tests.

use alloy_primitives::{Address, U256};
use alloy_rpc_types_eth::TransactionReceipt;
use alloy_rpc_types_trace::geth::GethDebugTracingOptions;
use arc_evm_node::rpc_types::ArcRpcReceipt;

pub use arc_execution_e2e::eip7708::{TransferEntry, SYSTEM_ADDRESS, TRANSFER_EVENT_SIGNATURE};
pub use arc_precompiles::NATIVE_COIN_AUTHORITY_ADDRESS;

/// `callTracer` options with logs, over the whole call tree.
pub fn call_tracer_options() -> GethDebugTracingOptions {
    arc_execution_e2e::eip7708::call_tracer_options(true)
}

/// Asserts `receipt` carries an EIP-7708 Transfer log at `index` from `from` to `to` for `value`.
pub fn assert_transfer_log(
    receipt: &TransactionReceipt<ArcRpcReceipt>,
    index: usize,
    from: Address,
    to: Address,
    value: U256,
) {
    let log = &receipt.logs()[index];
    assert_eq!(log.address(), SYSTEM_ADDRESS);
    let topics = log.topics();
    assert_eq!(topics.len(), 3);
    assert_eq!(topics[0], TRANSFER_EVENT_SIGNATURE);
    assert_eq!(topics[1], from.into_word());
    assert_eq!(topics[2], to.into_word());
    assert_eq!(
        log.data().data.as_ref(),
        value.to_be_bytes::<32>().as_slice()
    );
}

/// The EIP-7708 Transfer logs a receipt carries, as `(from, to, value)`, in log order.
pub fn receipt_transfer_logs(receipt: &TransactionReceipt<ArcRpcReceipt>) -> Vec<TransferEntry> {
    arc_execution_e2e::eip7708::receipt_transfers(receipt)
        .expect("receipt EIP-7708 Transfer logs are well formed")
}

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

//! EIP-7708 Transfer logs: the constants that identify them and their decoding from receipts
//! and `callTracer` output.

use alloy_primitives::{address, Address, B256, U256};
use alloy_rpc_types_eth::TransactionReceipt;
use alloy_rpc_types_trace::geth::{
    CallFrame, GethDebugBuiltInTracerType, GethDebugTracerConfig, GethDebugTracerType,
    GethDebugTracingOptions,
};
use alloy_sol_types::{sol, SolEvent};
use arc_evm_node::rpc_types::ArcRpcReceipt;
use eyre::Result;

sol! {
    event Transfer(address indexed from, address indexed to, uint256 value);
}

/// Signature of the ERC-20 `Transfer` event, which EIP-7708 Transfer logs reuse.
pub const TRANSFER_EVENT_SIGNATURE: B256 = Transfer::SIGNATURE_HASH;

/// Emitter of EIP-7708 Transfer logs.
pub const SYSTEM_ADDRESS: Address = address!("0xfffffffffffffffffffffffffffffffffffffffe");

/// One EIP-7708 native transfer, as `(from, to, value)`.
pub type TransferEntry = (Address, Address, U256);

/// `callTracer` options covering the whole call tree, with or without logs.
pub fn call_tracer_options(with_log: bool) -> GethDebugTracingOptions {
    GethDebugTracingOptions {
        tracer: Some(GethDebugTracerType::BuiltInTracer(
            GethDebugBuiltInTracerType::CallTracer,
        )),
        tracer_config: GethDebugTracerConfig(
            serde_json::json!({ "withLog": with_log, "onlyTopCall": false }),
        ),
        ..Default::default()
    }
}

/// Decodes an EIP-7708 Transfer log.
///
/// Returns `None` for any other log (another emitter or another event), and an error for a log
/// from `SYSTEM_ADDRESS` with the Transfer signature that does not have three topics and a
/// 32-byte value.
pub fn decode_transfer(
    address: Address,
    topics: &[B256],
    data: &[u8],
) -> Result<Option<TransferEntry>> {
    if address != SYSTEM_ADDRESS || topics.first() != Some(&TRANSFER_EVENT_SIGNATURE) {
        return Ok(None);
    }
    eyre::ensure!(
        topics.len() == 3,
        "EIP-7708 Transfer log must have 3 topics, got {}",
        topics.len()
    );
    eyre::ensure!(
        data.len() == 32,
        "EIP-7708 Transfer log data must be 32 bytes, got {}",
        data.len()
    );
    Ok(Some((
        Address::from_word(topics[1]),
        Address::from_word(topics[2]),
        U256::from_be_slice(data),
    )))
}

/// The EIP-7708 Transfer logs in `receipt`, in log order.
pub fn receipt_transfers(
    receipt: &TransactionReceipt<ArcRpcReceipt>,
) -> Result<Vec<TransferEntry>> {
    let mut transfers = Vec::new();
    for log in receipt.logs() {
        if let Some(transfer) = decode_transfer(log.address(), log.topics(), &log.data().data)? {
            transfers.push(transfer);
        }
    }
    Ok(transfers)
}

/// The EIP-7708 Transfer logs a `callTracer` trace (with logs) reports, from every frame in the
/// call tree.
///
/// A correct trace keeps no logs on a frame that was rolled back, including the root frame of a
/// reverted transaction (revm-inspectors #571). Taking every frame's logs means a log the trace
/// kept after a rollback is reported here, where the receipt has dropped it.
pub fn trace_logged_transfers(root: &CallFrame) -> Result<Vec<TransferEntry>> {
    let mut transfers = Vec::new();
    for frame in root.iter() {
        for log in &frame.logs {
            let (Some(address), Some(topics)) = (log.address, log.topics.as_deref()) else {
                continue;
            };
            let data = log.data.as_ref().map_or(&[][..], |data| data.as_ref());
            if let Some(transfer) = decode_transfer(address, topics, data)? {
                transfers.push(transfer);
            }
        }
    }
    Ok(transfers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Bytes;
    use alloy_rpc_types_trace::geth::CallLogFrame;

    const A: Address = address!("0x00000000000000000000000000000000c0ffee01");
    const B: Address = address!("0x00000000000000000000000000000000c0ffee02");

    fn transfer_log(from: Address, to: Address, value: u64) -> CallLogFrame {
        CallLogFrame {
            address: Some(SYSTEM_ADDRESS),
            topics: Some(vec![
                TRANSFER_EVENT_SIGNATURE,
                from.into_word(),
                to.into_word(),
            ]),
            data: Some(Bytes::from(U256::from(value).to_be_bytes::<32>().to_vec())),
            ..Default::default()
        }
    }

    fn frame(error: Option<&str>, logs: Vec<CallLogFrame>, calls: Vec<CallFrame>) -> CallFrame {
        CallFrame {
            error: error.map(str::to_string),
            logs,
            calls,
            ..Default::default()
        }
    }

    #[test]
    fn decode_ignores_other_logs() {
        let data = U256::from(5).to_be_bytes::<32>();
        let topics = [TRANSFER_EVENT_SIGNATURE, A.into_word(), B.into_word()];
        assert_eq!(decode_transfer(A, &topics, &data).unwrap(), None);
        assert_eq!(
            decode_transfer(SYSTEM_ADDRESS, &[B256::ZERO], &data).unwrap(),
            None
        );
        assert_eq!(
            decode_transfer(SYSTEM_ADDRESS, &topics, &data).unwrap(),
            Some((A, B, U256::from(5)))
        );
    }

    #[test]
    fn decode_rejects_malformed_transfer_logs() {
        let data = U256::from(5).to_be_bytes::<32>();
        assert!(decode_transfer(SYSTEM_ADDRESS, &[TRANSFER_EVENT_SIGNATURE], &data).is_err());
        let topics = [TRANSFER_EVENT_SIGNATURE, A.into_word(), B.into_word()];
        assert!(decode_transfer(SYSTEM_ADDRESS, &topics, &data[..31]).is_err());
    }

    /// Every frame's logs are reported, at any depth and on failed frames too. A log the trace
    /// kept on a rolled-back frame, including the root of a reverted transaction, therefore
    /// disagrees with the receipt, which dropped it.
    #[test]
    fn trace_logged_transfers_reports_every_frame() {
        let root = frame(
            Some("execution reverted"),
            vec![transfer_log(A, B, 1)],
            vec![
                frame(None, vec![transfer_log(B, A, 2)], vec![]),
                frame(
                    Some("execution reverted"),
                    vec![],
                    vec![frame(None, vec![transfer_log(A, B, 3)], vec![])],
                ),
            ],
        );
        let mut found = trace_logged_transfers(&root).unwrap();
        found.sort_unstable();
        assert_eq!(
            found,
            vec![
                (A, B, U256::from(1)),
                (A, B, U256::from(3)),
                (B, A, U256::from(2)),
            ]
        );
    }
}

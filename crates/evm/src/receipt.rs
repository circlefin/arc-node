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

use alloy_evm::{
    eth::receipt_builder::{ReceiptBuilder, ReceiptBuilderCtx},
    Evm,
};
use arc_primitives::{ArcReceipt, ArcTxEnvelope, ArcTxType};

#[derive(Debug, Clone, Copy, Default)]
pub struct ArcReceiptBuilder;

impl ReceiptBuilder for ArcReceiptBuilder {
    type Transaction = ArcTxEnvelope;
    type Receipt = ArcReceipt;

    fn build_receipt<E: Evm>(&self, ctx: ReceiptBuilderCtx<'_, ArcTxType, E>) -> Self::Receipt {
        let ReceiptBuilderCtx {
            tx_type,
            result,
            cumulative_gas_used,
            ..
        } = ctx;
        ArcReceipt {
            tx_type,
            success: result.is_success(),
            cumulative_gas_used,
            logs: result.into_logs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxType;
    use alloy_evm::{EvmEnv, EvmFactory};
    use alloy_primitives::{Address, Bytes, Log, B256};
    use arc_execution_config::chainspec::LOCAL_DEV;
    use revm::{
        context::result::{ExecutionResult, Output, ResultGas, SuccessReason},
        database::InMemoryDB,
    };

    #[test]
    fn builds_successful_receipt_with_logs() {
        let evm = crate::evm::ArcEvmFactory::new(LOCAL_DEV.clone())
            .create_evm(InMemoryDB::default(), EvmEnv::default());
        let state = Default::default();
        let log = Log::new_unchecked(
            Address::repeat_byte(0x11),
            vec![B256::repeat_byte(0x22)],
            Bytes::from_static(&[1, 2, 3]),
        );

        let receipt = ArcReceiptBuilder.build_receipt(ReceiptBuilderCtx {
            tx_type: ArcTxType::Ethereum(TxType::Eip1559),
            evm: &evm,
            result: ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas: ResultGas::default(),
                logs: vec![log.clone()],
                output: Output::Call(Bytes::new()),
            },
            state: &state,
            cumulative_gas_used: 42_000,
        });

        assert_eq!(receipt.tx_type, ArcTxType::Ethereum(TxType::Eip1559));
        assert!(receipt.success);
        assert_eq!(receipt.cumulative_gas_used, 42_000);
        assert_eq!(receipt.logs, vec![log]);
    }

    #[test]
    fn builds_failed_receipt_for_revert() {
        let evm = crate::evm::ArcEvmFactory::new(LOCAL_DEV.clone())
            .create_evm(InMemoryDB::default(), EvmEnv::default());
        let state = Default::default();

        let receipt = ArcReceiptBuilder.build_receipt(ReceiptBuilderCtx {
            tx_type: ArcTxType::Ethereum(TxType::Legacy),
            evm: &evm,
            result: ExecutionResult::Revert {
                gas: ResultGas::default(),
                logs: Vec::new(),
                output: Bytes::new(),
            },
            state: &state,
            cumulative_gas_used: 21_000,
        });

        assert_eq!(receipt.tx_type, ArcTxType::Ethereum(TxType::Legacy));
        assert!(!receipt.success);
        assert_eq!(receipt.cumulative_gas_used, 21_000);
        assert!(receipt.logs.is_empty());
    }

    #[test]
    fn builds_system_receipt_with_system_transaction_type() {
        let evm = crate::evm::ArcEvmFactory::new(LOCAL_DEV.clone())
            .create_evm(InMemoryDB::default(), EvmEnv::default());
        let state = Default::default();

        let receipt = ArcReceiptBuilder.build_receipt(ReceiptBuilderCtx {
            tx_type: ArcTxType::System,
            evm: &evm,
            result: ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas: ResultGas::default(),
                logs: Vec::new(),
                output: Output::Call(Bytes::new()),
            },
            state: &state,
            cumulative_gas_used: 50_000,
        });

        assert_eq!(receipt.tx_type, ArcTxType::System);
        assert_eq!(alloy_eips::Typed2718::ty(&receipt), 0x77);
    }
}

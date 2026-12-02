// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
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

use alloy_primitives::Address;
use reth_transaction_pool::error::PoolTransactionError;
use std::any::Any;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ArcTransactionValidatorError {
    #[error("Blocked address")]
    BlocklistedError,
    #[error("Transaction in invalid tx list")]
    InvalidTxError,
    #[error("System transactions cannot be submitted to the txpool")]
    SystemTransactionError,
    #[error("Address {0} is denylisted")]
    DenylistedAddressError(Address),
    #[error("Too many EIP-7702 authorizations: {count}, limit {limit}")]
    TooManyAuthorizations { count: usize, limit: usize },
}

impl PoolTransactionError for ArcTransactionValidatorError {
    fn is_bad_transaction(&self) -> bool {
        match self {
            // Blocklist state can change after the sender admitted the tx
            Self::BlocklistedError => false,
            // Node-local quarantine — never gossiped, so peers can't know it
            Self::InvalidTxError => false,
            Self::SystemTransactionError => true,
            // Node-local policy — peers can't know our denylist config
            Self::DenylistedAddressError(_) => false,
            // Tunable Arc-side constant, not a cross-client protocol invariant
            Self::TooManyAuthorizations { .. } => false,
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::TxHash;
    use reth_transaction_pool::error::{InvalidPoolTransactionError, PoolError, PoolErrorKind};

    #[test]
    fn invalid_tx_variant_is_not_bad_transaction() {
        let err = ArcTransactionValidatorError::InvalidTxError;
        assert!(
            !err.is_bad_transaction(),
            "InvalidTxError must not be classified as bad transaction — the invalid-tx list is node-local"
        );
    }

    #[test]
    fn blocklisted_variant_is_not_bad_transaction() {
        let err = ArcTransactionValidatorError::BlocklistedError;
        assert!(
            !err.is_bad_transaction(),
            "BlocklistedError must not be classified as bad transaction — blocklist state can change after admission"
        );
    }

    /// Reth's network layer penalizes the delivering peer based on `PoolError::is_bad_transaction`.
    #[test]
    fn pool_error_penalizes_only_system_transactions() {
        let cases = [
            (ArcTransactionValidatorError::BlocklistedError, false),
            (ArcTransactionValidatorError::InvalidTxError, false),
            (ArcTransactionValidatorError::SystemTransactionError, true),
            (
                ArcTransactionValidatorError::DenylistedAddressError(Address::ZERO),
                false,
            ),
            (
                ArcTransactionValidatorError::TooManyAuthorizations {
                    count: 200,
                    limit: 100,
                },
                false,
            ),
        ];
        for (err, expected) in cases {
            let label = err.to_string();
            let pool_err = PoolError::new(
                TxHash::ZERO,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(err)),
            );
            assert_eq!(pool_err.is_bad_transaction(), expected, "{label}");
        }
    }

    #[test]
    fn system_transaction_variant_is_bad_transaction() {
        let err = ArcTransactionValidatorError::SystemTransactionError;
        assert!(
            err.is_bad_transaction(),
            "SystemTransactionError must be classified as bad transaction"
        );
        assert_eq!(
            err.to_string(),
            "System transactions cannot be submitted to the txpool"
        );
    }

    #[test]
    fn denylisted_address_variant_is_not_bad_transaction() {
        let err = ArcTransactionValidatorError::DenylistedAddressError(Address::ZERO);
        assert!(
            !err.is_bad_transaction(),
            "DenylistedAddressError must not be classified as bad transaction"
        );
    }

    #[test]
    fn too_many_authorizations_variant_is_not_bad_transaction() {
        let err = ArcTransactionValidatorError::TooManyAuthorizations {
            count: 200,
            limit: 100,
        };
        assert!(
            !err.is_bad_transaction(),
            "TooManyAuthorizations must not be classified as bad transaction — the limit is a tunable Arc constant, not a cross-client protocol invariant"
        );
    }
}

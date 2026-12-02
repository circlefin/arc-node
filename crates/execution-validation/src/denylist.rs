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

//! Addresses denylist checker: answers "is this address denylisted?" by reading the Denylist
//! contract storage. Call from both mempool and execution/Revm.
//! Uses ERC-7201 storage layout matching the Denylist contract. Provider/SLOAD
//! errors are propagated; callers may treat `Err` as fail-open (do not block) if desired.
//!
//! Config lives in [`arc_execution_config::addresses_denylist`]; this module only implements the check.

use alloy_primitives::{Address, B256};
use arc_execution_config::addresses_denylist::{
    compute_denylist_storage_slot, AddressesDenylistConfig,
};
use reth_storage_api::errors::provider::ProviderError;
use reth_storage_api::StateProvider;
use tracing::trace;

/// Error types for denylist storage lookups
#[derive(Debug, thiserror::Error)]
pub enum DenylistError {
    #[error("Storage read failed: {0}")]
    StorageReadFailed(#[from] ProviderError),
}

/// Abstraction for reading a single storage slot. Implemented for [`StateProvider`].
#[cfg_attr(test, mockall::automock)]
pub trait DenylistStorageReader {
    /// Read storage at (address, slot). Returns Ok(Some(value)) if non-empty, Ok(None) if empty,
    /// Err on provider/account failure.
    fn read_storage(
        &self,
        address: Address,
        slot: alloy_primitives::StorageKey,
    ) -> Result<Option<B256>, DenylistError>;

    /// Returns whether contract code is deployed at `address`.
    ///
    /// `Ok(true)` when non-empty bytecode is present, `Ok(false)` when the account has no code
    /// (missing account or empty-code hash), `Err` on provider failure.
    fn is_deployed_at(&self, address: Address) -> Result<bool, DenylistError>;
}

impl<T: StateProvider + ?Sized> DenylistStorageReader for T {
    fn read_storage(
        &self,
        address: Address,
        slot: alloy_primitives::StorageKey,
    ) -> Result<Option<B256>, DenylistError> {
        self.storage(address, slot)
            .map(|opt| opt.map(|v| B256::from(v.to_be_bytes::<32>())))
            .map_err(DenylistError::StorageReadFailed)
    }

    fn is_deployed_at(&self, address: Address) -> Result<bool, DenylistError> {
        Ok(self
            .account_code(&address)
            .map_err(DenylistError::StorageReadFailed)?
            .is_some())
    }
}

/// Returns whether `address` is denylisted at the given state.
///
/// Call from mempool validation with a state provider for the relevant block.
///
/// - Returns `Ok(false)` if `address` is in `addresses_exclusions`.
/// - Otherwise performs one SLOAD at `(contract_address, slot)` and returns
///   `Ok(true)` iff the value is non-zero (denylisted).
/// - On provider/SLOAD error returns `Err(DenylistError)`; callers may treat as fail-open (do not block).
#[inline]
#[must_use = "ignoring denylist check result could allow denylisted addresses to transact"]
pub fn is_denylisted<P: DenylistStorageReader + ?Sized>(
    provider: &P,
    config: &AddressesDenylistConfig,
    address: Address,
) -> Result<bool, DenylistError> {
    if config.is_address_excluded(&address) {
        trace!(%address, "address is explicitly excluded from denylist");
        return Ok(false);
    }

    let storage_key = alloy_primitives::StorageKey::from(compute_denylist_storage_slot(
        address,
        config.storage_slot(),
    ));
    let value = provider.read_storage(config.contract_address(), storage_key)?;

    // Non-zero means denylisted (bool true in Solidity).
    // None (uninitialized storage) equals zero (not denylisted per Solidity semantics).
    Ok(!value.unwrap_or_default().is_zero())
}

/// Outcome of the startup denylist availability probe.
///
/// The denylist is always enabled; this reports whether the configured contract is actually
/// reachable, not whether the feature is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenylistAvailability {
    /// Contract code is present at the configured address and its storage is readable.
    Available,
    /// No contract code is deployed at the configured denylist address.
    ContractMissing,
    /// The denylist contract could not be read — the account lookup or the storage read
    /// against a valid state view returned a provider error.
    StorageUnreadable,
}

impl DenylistAvailability {
    /// True only when the denylist contract is present and readable.
    #[inline]
    #[must_use]
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    /// Short `ok`/`failed` summary for the startup diagnostic log.
    #[inline]
    #[must_use]
    pub fn diagnosis(&self) -> &'static str {
        if self.is_available() {
            "ok"
        } else {
            "failed"
        }
    }

    /// Human-readable reason, suitable for a warning or fail-fast message.
    #[inline]
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Available => "contract present and storage readable",
            Self::ContractMissing => "no contract code at the configured denylist address",
            Self::StorageUnreadable => "denylist contract could not be read",
        }
    }
}

/// Outcome of [`probe_denylist_availability`]: the availability verdict plus the underlying
/// provider error when a read failed, so callers can surface *why* it failed, not only that it did.
#[derive(Debug)]
pub struct DenylistProbe {
    /// Verdict driving the diagnosis and the strict-mode decision.
    pub availability: DenylistAvailability,
    /// The provider error when a read failed; `None` for available or contract-missing.
    pub error: Option<DenylistError>,
}

/// Probes whether the configured denylist contract is reachable at the given state.
///
/// Checks that contract code is deployed at the configured address and that a storage read at the
/// base slot succeeds. A missing contract or a failed read both yield a non-`Available` verdict;
/// the value the slot holds is irrelevant (an empty denylist is a normal state). On a read failure
/// the provider error is returned alongside the verdict for diagnostics.
#[must_use]
pub fn probe_denylist_availability<P: DenylistStorageReader + ?Sized>(
    provider: &P,
    config: &AddressesDenylistConfig,
) -> DenylistProbe {
    match provider.is_deployed_at(config.contract_address()) {
        Ok(true) => {}
        Ok(false) => {
            return DenylistProbe {
                availability: DenylistAvailability::ContractMissing,
                error: None,
            }
        }
        Err(e) => {
            return DenylistProbe {
                availability: DenylistAvailability::StorageUnreadable,
                error: Some(e),
            }
        }
    }

    match provider.read_storage(config.contract_address(), config.storage_slot()) {
        Ok(_) => DenylistProbe {
            availability: DenylistAvailability::Available,
            error: None,
        },
        Err(e) => DenylistProbe {
            availability: DenylistAvailability::StorageUnreadable,
            error: Some(e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_execution_config::addresses_denylist::DEFAULT_DENYLIST_ERC7201_BASE_SLOT;

    fn denylisted_slot_value() -> B256 {
        let mut one = [0u8; 32];
        one[31] = 1;
        B256::new(one)
    }

    #[test]
    fn is_denylisted_returns_false_when_address_excluded() {
        let addr = Address::from([1u8; 20]);
        let config = AddressesDenylistConfig::new(
            Address::from([0x36u8; 20]),
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            vec![addr],
        );
        let mock = MockDenylistStorageReader::new();
        assert!(!is_denylisted(&mock, &config, addr).unwrap());
    }

    #[test]
    fn is_denylisted_returns_true_when_storage_non_zero() {
        let addr = Address::from([1u8; 20]);
        let contract = Address::from([0x36u8; 20]);
        let config =
            AddressesDenylistConfig::new(contract, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, Vec::new());
        let mut mock = MockDenylistStorageReader::new();
        mock.expect_read_storage()
            .returning(|_addr, _slot| Ok(Some(denylisted_slot_value())));
        assert!(is_denylisted(&mock, &config, addr).unwrap());
    }

    #[test]
    fn is_denylisted_returns_false_when_storage_zero() {
        let addr = Address::from([1u8; 20]);
        let contract = Address::from([0x36u8; 20]);
        let config =
            AddressesDenylistConfig::new(contract, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, Vec::new());
        let mut mock = MockDenylistStorageReader::new();
        mock.expect_read_storage()
            .returning(|_addr, _slot| Ok(None));
        assert!(!is_denylisted(&mock, &config, addr).unwrap());
    }

    #[test]
    fn is_denylisted_returns_err_on_provider_error() {
        let config = AddressesDenylistConfig::new(
            Address::from([0x36u8; 20]),
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        );
        let mut mock = MockDenylistStorageReader::new();
        mock.expect_read_storage().returning(|_addr, _slot| {
            Err(DenylistError::StorageReadFailed(
                reth_storage_api::errors::provider::ProviderError::BlockHashNotFound(B256::ZERO),
            ))
        });
        let res = is_denylisted(&mock, &config, Address::from([1u8; 20]));
        assert!(res.is_err(), "provider error must be propagated");
    }

    fn probe_config() -> AddressesDenylistConfig {
        AddressesDenylistConfig::new(
            Address::from([0x36u8; 20]),
            DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
            Vec::new(),
        )
    }

    fn provider_error() -> DenylistError {
        DenylistError::StorageReadFailed(
            reth_storage_api::errors::provider::ProviderError::UnsupportedProvider,
        )
    }

    #[test]
    fn probe_reports_available_when_code_present_and_storage_readable() {
        let mut mock = MockDenylistStorageReader::new();
        mock.expect_is_deployed_at().returning(|_addr| Ok(true));
        mock.expect_read_storage()
            .returning(|_addr, _slot| Ok(None));
        let probe = probe_denylist_availability(&mock, &probe_config());
        assert_eq!(probe.availability, DenylistAvailability::Available);
        assert!(probe.availability.is_available());
        assert_eq!(probe.availability.diagnosis(), "ok");
        assert!(probe.error.is_none());
    }

    #[test]
    fn probe_reports_contract_missing_when_no_code() {
        let mut mock = MockDenylistStorageReader::new();
        mock.expect_is_deployed_at().returning(|_addr| Ok(false));
        let probe = probe_denylist_availability(&mock, &probe_config());
        assert_eq!(probe.availability, DenylistAvailability::ContractMissing);
        assert!(!probe.availability.is_available());
        assert_eq!(probe.availability.diagnosis(), "failed");
        assert!(probe.error.is_none());
    }

    #[test]
    fn probe_reports_unreadable_when_code_check_errors() {
        let mut mock = MockDenylistStorageReader::new();
        mock.expect_is_deployed_at()
            .returning(|_addr| Err(provider_error()));
        let probe = probe_denylist_availability(&mock, &probe_config());
        assert_eq!(probe.availability, DenylistAvailability::StorageUnreadable);
        assert_eq!(probe.availability.diagnosis(), "failed");
        assert_eq!(
            probe.availability.reason(),
            "denylist contract could not be read"
        );
        assert!(probe.error.is_some());
    }

    #[test]
    fn probe_reports_unreadable_when_storage_read_errors() {
        let mut mock = MockDenylistStorageReader::new();
        mock.expect_is_deployed_at().returning(|_addr| Ok(true));
        mock.expect_read_storage()
            .returning(|_addr, _slot| Err(provider_error()));
        let probe = probe_denylist_availability(&mock, &probe_config());
        assert_eq!(probe.availability, DenylistAvailability::StorageUnreadable);
        assert!(probe.error.is_some());
    }
}

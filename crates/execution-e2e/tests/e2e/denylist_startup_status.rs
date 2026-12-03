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

//! E2E tests for the startup denylist availability probe.
//!
//! Exercises `probe_denylist_availability` against a real node's state:
//! - the deployed localdev Denylist contract probes as `Available` (`ok`)
//! - an address with no deployed contract probes as `ContractMissing` (`failed`)
//!
//! The strict-mode fail-fast decision and the storage-unreadable path are covered by unit tests
//! (`enforce_denylist_strict` and the probe's mock-based tests); the storage-unreadable path is
//! not reproducible against a healthy provider.

use alloy_primitives::{address, Address};
use arc_execution_config::addresses_denylist::{
    AddressesDenylistConfig, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, DENYLIST_ADDRESS_LOCALDEV,
};
use arc_execution_e2e::{ArcSetup, ArcTestNode};
use arc_execution_validation::{probe_denylist_availability, DenylistAvailability};
use eyre::Result;
use reth_provider::StateProviderFactory;

/// The configured, deployed localdev Denylist contract probes as available.
#[tokio::test]
async fn probe_reports_available_for_deployed_localdev_denylist() -> Result<()> {
    reth_tracing::init_test_tracing();

    let node = ArcTestNode::start(ArcSetup::new()).await?;
    let state = node.node.inner.provider().latest()?;

    let config = AddressesDenylistConfig::new(
        DENYLIST_ADDRESS_LOCALDEV,
        DEFAULT_DENYLIST_ERC7201_BASE_SLOT,
        Vec::new(),
    );
    let probe = probe_denylist_availability(state.as_ref(), &config);

    assert_eq!(probe.availability, DenylistAvailability::Available);
    assert!(probe.availability.is_available());
    assert_eq!(probe.availability.diagnosis(), "ok");
    assert_eq!(
        probe.availability.reason(),
        "contract present and storage readable"
    );
    assert!(probe.error.is_none());
    Ok(())
}

/// A configured denylist address with no deployed contract probes as contract-missing.
#[tokio::test]
async fn probe_reports_contract_missing_for_undeployed_address() -> Result<()> {
    reth_tracing::init_test_tracing();

    // No contract is deployed at this address in the localdev genesis.
    const UNDEPLOYED: Address = address!("0x00000000000000000000000000000000dead0001");

    let node = ArcTestNode::start(ArcSetup::new()).await?;
    let state = node.node.inner.provider().latest()?;

    let config =
        AddressesDenylistConfig::new(UNDEPLOYED, DEFAULT_DENYLIST_ERC7201_BASE_SLOT, Vec::new());
    let probe = probe_denylist_availability(state.as_ref(), &config);

    assert_eq!(probe.availability, DenylistAvailability::ContractMissing);
    assert!(!probe.availability.is_available());
    assert_eq!(probe.availability.diagnosis(), "failed");
    assert_eq!(
        probe.availability.reason(),
        "no contract code at the configured denylist address"
    );
    assert!(probe.error.is_none());
    Ok(())
}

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

//! [`ArcPayloadAttributes`]: the second `engine_forkchoiceUpdatedV3` parameter's build attributes.

use alloy_eips::eip4895::Withdrawal;
use alloy_rpc_types_engine::{PayloadAttributes, PayloadId};
use reth_payload_primitives::PayloadAttributes as RethPayloadAttributes;
use serde::{Deserialize, Serialize};

use crate::{Address, B256};

/// The carrier for the [`ArcHeader::V1`] inputs the consensus layer owns.
///
/// The stock alloy [`PayloadAttributes`] flattened, plus the Arc build inputs the execution layer
/// cannot derive. Adding a field here is one line here, plus one stamping arm in the payload
/// builder (`crates/execution-payload`), plus filling it in the consensus layer's `generate_block`.
///
/// [`ArcHeader::V1`]: crate::header::ArcHeader::V1
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcPayloadAttributes {
    #[serde(flatten)]
    inner: PayloadAttributes,
    proposer: Address,
}

impl ArcPayloadAttributes {
    /// Pairs stock attributes with the Arc build inputs the consensus layer owns.
    pub fn new(inner: PayloadAttributes, proposer: Address) -> Self {
        Self { inner, proposer }
    }

    /// Stock attributes with the zero-address proposer, for contexts that have no consensus layer
    /// to name one: dev-mode mining, benchmarks, and tests. Real proposal paths must use [`new`]
    /// with the round proposer, since a zero proposer would otherwise enter a V1 block hash.
    ///
    /// [`new`]: Self::new
    pub fn with_placeholder_proposer(inner: PayloadAttributes) -> Self {
        Self::new(inner, Address::ZERO)
    }

    /// The consensus proposer's address. The payload builder stamps it into the V1 header's
    /// `proposer`; the execution layer sees only the fee recipient and cannot derive it.
    pub fn proposer(&self) -> Address {
        self.proposer
    }

    /// The stock alloy attributes, the single read path for the flattened fields (`timestamp`,
    /// `prev_randao`, `suggested_fee_recipient`, `withdrawals`, `parent_beacon_block_root`). The
    /// [`RethPayloadAttributes`] impl below exists only for reth's generic payload machinery.
    pub fn inner(&self) -> &PayloadAttributes {
        &self.inner
    }
}

/// Delegates to the stock attributes: the Arc fields drive header stamping, not the build job's
/// identity or version validation.
impl RethPayloadAttributes for ArcPayloadAttributes {
    /// Hashes only the stock attributes, so two attribute sets with equal stock fields and
    /// different proposers share one id. Safe today because each execution layer serves exactly one
    /// consensus layer, which always sends its own address as the proposer. Fold `proposer` into
    /// the id if that ever stops holding.
    fn payload_id(&self, parent_hash: &B256) -> PayloadId {
        self.inner.payload_id(parent_hash)
    }

    fn timestamp(&self) -> u64 {
        self.inner.timestamp()
    }

    fn withdrawals(&self) -> Option<&Vec<Withdrawal>> {
        self.inner.withdrawals()
    }

    fn parent_beacon_block_root(&self) -> Option<B256> {
        self.inner.parent_beacon_block_root()
    }

    fn slot_number(&self) -> Option<u64> {
        self.inner.slot_number()
    }
}

#[cfg(test)]
mod tests {
    use arc_shared::assertions::{assert_err, assert_ok, assert_some};

    use super::*;

    fn stock_attributes() -> PayloadAttributes {
        PayloadAttributes {
            timestamp: 99,
            prev_randao: B256::repeat_byte(0x11),
            suggested_fee_recipient: alloy_primitives::Address::repeat_byte(0x22),
            withdrawals: Some(vec![]),
            parent_beacon_block_root: Some(B256::repeat_byte(0x33)),
            slot_number: None,
            target_gas_limit: None,
        }
    }

    fn sample_proposer() -> Address {
        Address::repeat_byte(0x44)
    }

    #[test]
    fn body_carrying_the_proposer_round_trips() {
        let arc = ArcPayloadAttributes::new(stock_attributes(), sample_proposer());

        let json = assert_ok!(serde_json::to_string(&arc));
        let decoded: ArcPayloadAttributes = assert_ok!(serde_json::from_str(&json));
        assert_eq!(decoded, arc);
    }

    /// The proposer is required: a body that omits it fails to decode.
    #[test]
    fn body_without_the_proposer_fails_to_decode() {
        let json = assert_ok!(serde_json::to_string(&stock_attributes()));
        assert_err!(serde_json::from_str::<ArcPayloadAttributes>(&json));
    }

    /// The proposer takes the camelCase key the rest of the Arc wire uses for it.
    #[test]
    fn the_proposer_uses_the_arc_camel_case_key() {
        let arc = ArcPayloadAttributes::new(stock_attributes(), sample_proposer());

        let value: serde_json::Value = assert_ok!(serde_json::to_value(&arc));
        assert_some!(value.get("proposer"));
    }
}

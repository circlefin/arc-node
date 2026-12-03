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

use std::fmt;
use std::ops::RangeInclusive;

use arc_consensus_types::payload::ArcPayload;
use arc_signer::PublicKey;

pub struct Pretty<'a, T>(pub &'a T);

impl fmt::Display for Pretty<'_, PublicKey> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", hex::encode(self.0.as_bytes()))
    }
}

pub struct PrettyPayload<'a>(pub &'a ArcPayload);

impl fmt::Debug for PrettyPayload<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let payload = self.0;
        f.debug_struct("ArcPayload")
            .field("header_version", &payload.header_version())
            .field("block_number", &payload.execution_block_number())
            .field("block_hash", &payload.block_hash())
            .field("parent_hash", &payload.parent_hash())
            .field("timestamp", &payload.execution_timestamp())
            .field("transactions_len", &payload.transactions().len())
            .field("state_root", &payload.state_root())
            .field("fee_recipient", &payload.fee_recipient())
            .field("receipts_root", &payload.receipts_root())
            .field("gas_limit", &payload.gas_limit())
            .field("gas_used", &payload.gas_used())
            .field("base_fee_per_gas", &payload.base_fee_per_gas())
            .field("extra_data", &payload.extra_data())
            .finish()
    }
}

impl<T> fmt::Display for Pretty<'_, RangeInclusive<T>>
where
    T: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..={}", self.0.start(), self.0.end())
    }
}

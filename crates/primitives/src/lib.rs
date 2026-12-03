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

//! Arc node primitives.

mod node;
mod transaction;

pub use arc_consensus_types::{SystemTx, SYSTEM_TX_TYPE};
pub use node::{ArcBlock, ArcBlockBody, ArcPrimitives, ArcReceipt};
pub use transaction::{ArcTxEnvelope, ArcTxType, SYSTEM_ADDRESS, SYSTEM_TX_GAS_LIMIT};

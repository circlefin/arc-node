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

//! Handling of the `ConsensusReady` message from the consensus engine.
//!
//! Split across three submodules:
//! - [`handler`] — the message entry point and orchestration ([`begin`] /
//!   [`finalize_startup`]).
//! - [`handshake`] — startup EL↔CL reconciliation (handshake + block replay).
//! - [`pipeline_sync`] — the optional pre-consensus EL pipeline-sync fast
//!   catch-up path.

mod handler;
mod handshake;
mod pipeline_sync;

#[cfg(test)]
mod test_fixtures;

pub(crate) use handler::{
    await_startup, begin, finalize_startup, startup_abandoned, startup_task_died,
    PendingConsensusReady,
};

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

//! Shared library between EL and CL components of Arc.

// Compiled for arc-shared's own tests (`test`) and for consumers that opt into the `test-utils`
// feature; kept out of production builds so test helpers, and `claims` with them, never ship.
#[cfg(any(test, feature = "test-utils"))]
pub mod alloc_counter;
#[cfg(any(test, feature = "test-utils"))]
pub mod assertions;
pub mod chain_ids;
pub mod consensus_key;
pub mod ensure;
pub mod metrics;
pub mod precompile;

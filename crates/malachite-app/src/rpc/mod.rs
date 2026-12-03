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

//! RPC server for the consensus layer
//!
//! Provides a REST API with header-based versioning using custom Accept headers.

mod handlers;
mod middleware;
#[macro_use]
pub(crate) mod types;
mod routes;
mod version;

pub use routes::build_router;
pub use routes::serve;
pub(crate) use routes::serve_with_metrics;

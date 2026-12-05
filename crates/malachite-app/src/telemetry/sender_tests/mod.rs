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

//! TelemetrySender delivery-loop tests, split by concern.

// Re-export sender items so concern modules can `use super::*`.
pub(crate) use super::*;

mod api_records;
mod backoff;
mod delivery;
mod http;
mod lifecycle;
mod oversize;
mod pause;
mod prune;
mod support;

pub(crate) use support::*;

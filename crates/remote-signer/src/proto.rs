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

//! Generated wire types for the external signing service.
//!
//! Kept below the transport and mapping layers so neither has to reach back into
//! the other: `metadata` maps onto these, and `client` speaks them.
//!
//! The generated server halves exist only for `tests/version_dispatch.rs`, which
//! stands both services up in-process. This crate serves neither.

pub mod v1 {
    tonic::include_proto!("arc.signer.v1");
}

/// Watermarked signing service (ADR-0007). Selected by
/// [`crate::SignerProtocolVersion::V2`].
pub mod v2 {
    tonic::include_proto!("arc.signer.v2");
}

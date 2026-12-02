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

//! Errors the execution layer returned instead of a result, for any of the
//! `engine_` and `eth_` methods Arc calls.
//!
//! Each client turns the JSON-RPC error it receives into one of these, so the
//! rest of the node can act on what went wrong, no matter which client
//! reported it: rebuild a payload reth has forgotten, recover genesis the
//! execution layer has pruned, or treat a block as invalid.

use std::fmt;

use eyre::Report;
use jsonrpsee_types::error::{ErrorObject, INTERNAL_ERROR_CODE};
use thiserror::Error;

/// Error codes taken from reth's code.
/// See https://github.com/paradigmxyz/reth/blob/7345e1e5b5b88e53c4b3f3152078653507d0d26f/crates/rpc/rpc-engine-api/src/error.rs
///
/// Code used by reth for EngineApiError::UnknownPayload.
const UNKNOWN_PAYLOAD_CODE: i32 = -38001;

/// Code used by reth for EngineApiError::UnsupportedFork.
const UNSUPPORTED_FORK_CODE: i32 = -38005;

/// Code reth's `eth_` namespace returns for a block below the prune horizon
/// (`EthApiError::PrunedHistoryUnavailable`). EIP-4444 defines no error code; the
/// number is named after it by convention.
const PRUNED_HISTORY_CODE: i32 = 4444;

/// A JSON-RPC error returned by any execution-layer method Arc calls.
/// Mirrors the structure of the error that reth returns.
#[derive(Debug, Clone, Error)]
pub struct EngineApiRpcError {
    code: i32,
    message: String,
    // jsonrpsee exposes the JSON-RPC `data` value as raw JSON text.
    data: Option<String>,
}

impl EngineApiRpcError {
    /// Creates a new `EngineApiRpcError`.
    pub fn new(code: i32, message: &str, data: Option<&str>) -> Self {
        Self {
            code,
            message: message.into(),
            data: data.map(|d| d.into()),
        }
    }

    /// Classifies the error into a specific kind.
    pub fn kind(&self) -> EngineRpcErrorKind {
        match self.code {
            INTERNAL_ERROR_CODE => EngineRpcErrorKind::Internal,
            UNKNOWN_PAYLOAD_CODE => EngineRpcErrorKind::UnknownPayload,
            UNSUPPORTED_FORK_CODE => EngineRpcErrorKind::UnsupportedFork,
            PRUNED_HISTORY_CODE => EngineRpcErrorKind::PrunedHistory,
            _ => EngineRpcErrorKind::Other,
        }
    }

    /// Checks if the error is of kind `UnknownPayload`.
    pub fn is_unknown_payload(&self) -> bool {
        self.kind() == EngineRpcErrorKind::UnknownPayload
    }

    /// Checks if the error is of kind `UnsupportedFork`.
    pub fn is_unsupported_fork(&self) -> bool {
        self.kind() == EngineRpcErrorKind::UnsupportedFork
    }

    /// True when the EL refused the request because the block is below its
    /// prune horizon.
    pub fn is_pruned_history(&self) -> bool {
        self.kind() == EngineRpcErrorKind::PrunedHistory
    }

    /// Walk an `eyre` chain for a pruned-history RPC error.
    pub fn report_is_pruned_history(err: &Report) -> bool {
        Self::try_from(err).is_ok_and(|e| e.is_pruned_history())
    }

    /// True when the execution layer hit an internal error.
    pub fn is_internal_error(&self) -> bool {
        self.kind() == EngineRpcErrorKind::Internal
    }
}

impl fmt::Display for EngineApiRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.data {
            Some(data) => write!(f, "Code {}: {}: {}", self.code, self.message, data),
            None => write!(f, "Code {}: {}", self.code, self.message),
        }
    }
}

/// Converts a jsonrpsee error object into this crate's error type.
impl From<ErrorObject<'_>> for EngineApiRpcError {
    fn from(err: ErrorObject<'_>) -> Self {
        Self {
            code: err.code(),
            message: err.message().to_owned(),
            data: err.data().map(|d| d.get().to_owned()),
        }
    }
}

/// Converts an `eyre::Report` into an `EngineApiRpcError` if possible.
impl TryFrom<&Report> for EngineApiRpcError {
    type Error = String;
    fn try_from(err: &Report) -> Result<Self, Self::Error> {
        for cause in err.chain() {
            if let Some(engine_api_error) = cause.downcast_ref::<Self>() {
                return Ok(engine_api_error.clone());
            }
        }
        Err("error object isn't of type EngineApiRpcError".to_string())
    }
}

/// Converts an `eyre::Report` into an `EngineApiRpcError` if possible.
impl TryFrom<Report> for EngineApiRpcError {
    type Error = String;
    fn try_from(err: Report) -> Result<Self, Self::Error> {
        EngineApiRpcError::try_from(&err)
    }
}

/// The error codes Arc matches on. Everything else is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineRpcErrorKind {
    /// The engine could not process the request and returned no payload verdict.
    Internal,
    /// reth thinks that the payload does not exist or is not available locally.
    UnknownPayload,
    /// reth does not support the requested Engine API version for the current fork.
    UnsupportedFork,
    /// The requested block is below the node's prune horizon.
    PrunedHistory,
    /// Any JSON-RPC error we are not interested in.
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;
    use eyre::{eyre, Report};

    #[test]
    fn display_includes_data() {
        let err = EngineApiRpcError::new(42, "some error", Some("root cause"));
        assert_eq!(err.to_string(), "Code 42: some error: root cause");
    }

    #[test]
    fn display_omits_data() {
        let err = EngineApiRpcError::new(42, "some error", None);
        assert_eq!(err.to_string(), "Code 42: some error");
    }

    #[test]
    fn unknown_payload_error() {
        let unknown = EngineApiRpcError::new(UNKNOWN_PAYLOAD_CODE, "Unknown payload", None);
        assert_eq!(unknown.kind(), EngineRpcErrorKind::UnknownPayload);
        assert!(unknown.is_unknown_payload());
    }

    #[test]
    fn internal_error() {
        let internal = EngineApiRpcError::new(-32603, "Internal error", None);
        assert_eq!(internal.kind(), EngineRpcErrorKind::Internal);
        assert!(internal.is_internal_error());
    }

    #[test]
    fn pruned_history_error() {
        let pruned =
            EngineApiRpcError::new(PRUNED_HISTORY_CODE, "pruned history unavailable", None);
        assert!(pruned.is_pruned_history());
        let wrapped = Report::new(pruned.clone()).wrap_err("JSON-RPC request failed");
        assert!(EngineApiRpcError::report_is_pruned_history(&wrapped));
        assert!(!EngineApiRpcError::new(-32603, "Internal error", None).is_pruned_history());
    }

    #[test]
    fn try_from_report_ok() {
        let original = EngineApiRpcError::new(42, "some error", Some("root cause"));
        let report = Report::new(original.clone());

        let extracted = EngineApiRpcError::try_from(&report).expect("should be EngineApiRpcError");
        assert_eq!(extracted.to_string(), original.to_string());
    }

    #[test]
    fn try_from_report_err() {
        let report = eyre!("some other error");
        assert!(EngineApiRpcError::try_from(&report).is_err());
    }

    #[test]
    fn from_error_object() {
        use jsonrpsee_types::error::ErrorObjectOwned;

        let owned = ErrorObjectOwned::owned(42, "some error", Some("root cause"));
        let err = EngineApiRpcError::from(owned);

        assert_eq!(err.to_string(), "Code 42: some error: \"root cause\"");
        assert_eq!(err.kind(), EngineRpcErrorKind::Other);
    }

    #[test]
    fn from_internal_error_object() {
        use jsonrpsee_types::error::ErrorObjectOwned;

        let owned = ErrorObjectOwned::owned(-32603, "Internal error", Some("engine unavailable"));
        let err = EngineApiRpcError::from(owned);

        assert_eq!(err.kind(), EngineRpcErrorKind::Internal);
        assert!(err.is_internal_error());
    }
}

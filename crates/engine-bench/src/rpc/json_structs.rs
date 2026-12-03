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

use arc_eth_engine::errors::EngineApiRpcError;
use serde::{Deserialize, Serialize};

/// JSON request body for RPC calls.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonRequestBody<'a> {
    pub jsonrpc: &'a str,
    pub method: &'a str,
    pub params: serde_json::Value,
    pub id: serde_json::Value,
}

/// JSON error object as it appears on the wire.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonError {
    pub code: i32,
    pub message: String,
    pub data: Option<serde_json::Value>,
}

impl JsonError {
    /// Map a wire error onto the shared Engine API error type, so callers can
    /// classify it the same way regardless of transport.
    pub fn into_engine_error(self) -> EngineApiRpcError {
        EngineApiRpcError::new(
            self.code,
            &self.message,
            self.data.map(|d| d.to_string()).as_deref(),
        )
    }
}

/// JSON response.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonResponseBody {
    pub jsonrpc: String,
    #[serde(default)]
    pub error: Option<JsonError>,
    #[serde(default)]
    pub result: serde_json::Value,
    pub id: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn into_engine_error_stringifies_data() {
        let err = JsonError {
            code: 42,
            message: "some error".to_string(),
            data: Some(json!("root cause")),
        };

        assert_eq!(
            err.into_engine_error().to_string(),
            "Code 42: some error: \"root cause\""
        );
    }

    #[test]
    fn into_engine_error_without_data() {
        let err = JsonError {
            code: -38001,
            message: "Unknown payload".to_string(),
            data: None,
        };

        let engine_error = err.into_engine_error();
        assert_eq!(engine_error.to_string(), "Code -38001: Unknown payload");
        assert!(
            engine_error.is_unknown_payload(),
            "code -38001 must classify as UnknownPayload"
        );
    }
}

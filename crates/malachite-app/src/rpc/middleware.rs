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

//! Middleware for API version extraction and negotiation

use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tracing::debug;

use super::version::ApiVersion;

/// Axum middleware that extracts the API version from the Accept header
/// and stores it in the request extensions.
///
/// A missing or empty Accept header, exact `application/json`, or exact `*/*`
/// selects the default API version (V1). A supported vendor media type selects
/// its version.
///
/// Any other textual Accept value returns a 406 Not Acceptable response.
pub async fn extract_version(mut req: Request, next: Next) -> Response {
    // Extract Accept header
    let accept_header = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|h| match h.to_str() {
            Ok(s) => Some(s),
            Err(err) => {
                debug!(?err, "Accept header is not a valid string");
                None
            }
        })
        .unwrap_or("");

    // Parse version from header
    match ApiVersion::from_accept_header(accept_header) {
        Some(version) => {
            debug!(?version, accept_header, "API version extracted");

            // Store version in request extensions
            req.extensions_mut().insert(version);

            // Continue to handler
            let mut response = next.run(req).await;

            // Add Content-Type header to response
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                version
                    .media_type()
                    .parse()
                    .expect("valid content-type header"), // okay since we know it's valid (see ApiVersion::media_type())
            );

            // The body depends on Accept, so a cache keyed on URL alone could serve
            // one version's payload to a client that asked for the other.
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Accept"));

            response
        }
        None => {
            // Unsupported version
            debug!(
                accept_header,
                "Unsupported API version requested, returning 406"
            );

            let supported = ApiVersion::supported()
                .map(|v| v.to_string())
                .collect::<Vec<_>>();

            let media_types = ApiVersion::supported()
                .map(|v| v.media_type())
                .collect::<Vec<_>>()
                .join(", ");

            let body = json!({
                "error": "Unsupported API version",
                "supported_versions": supported,
                "message": format!(
                    "The requested API version is not supported. Supported Accept values: {media_types}."
                )
            });

            let mut response = (StatusCode::NOT_ACCEPTABLE, axum::Json(body)).into_response();

            // The rejection is also Accept-dependent, so it must not be cached as
            // the answer for every client of this URL.
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Accept"));

            response
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Note: Integration tests for version negotiation are in the parent module's tests
    // These unit tests verify the middleware logic in isolation

    #[test]
    fn test_version_parsing() {
        assert_eq!(
            ApiVersion::from_accept_header("application/vnd.arc.v1+json"),
            Some(ApiVersion::V1)
        );
        assert_eq!(
            ApiVersion::from_accept_header("application/json"),
            Some(ApiVersion::V1)
        );
        assert_eq!(ApiVersion::from_accept_header(""), Some(ApiVersion::V1));
        assert_eq!(
            ApiVersion::from_accept_header("application/vnd.arc.v99+json"),
            None
        );
    }

    /// Builds a minimal router with only the `extract_version` middleware
    /// attached, and returns the response status for a given `Accept` header
    /// value. Isolated from the rest of the app's routes/state so these tests
    /// exercise exactly the middleware's negotiation behavior end to end,
    /// the same way a real request would reach it.
    async fn status_for_accept(accept: &str) -> StatusCode {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt;

        let app = Router::new()
            .route("/test", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn(extract_version));

        let req = Request::builder()
            .uri("/test")
            .header(header::ACCEPT, accept)
            .body(Body::empty())
            .unwrap();

        app.oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn test_accept_header_with_parameters() {
        assert_eq!(
            status_for_accept("application/vnd.arc.v1+json; q=0.9").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn test_accept_header_with_multiple_ranges() {
        assert_eq!(
            status_for_accept("text/html, application/vnd.arc.v1+json").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn test_accept_header_zero_quality_supported_version_is_not_acceptable() {
        assert_eq!(
            status_for_accept("application/vnd.arc.v1+json; q=0").await,
            StatusCode::NOT_ACCEPTABLE
        );
    }

    #[tokio::test]
    async fn test_accept_header_only_unsupported_versions_is_not_acceptable() {
        assert_eq!(
            status_for_accept("application/vnd.arc.v2+json, application/vnd.arc.v99+json").await,
            StatusCode::NOT_ACCEPTABLE
        );
    }
}

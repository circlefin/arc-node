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

//! Hard byte caps for HTTP response bodies.

use bytes::Bytes;
use futures::{Stream, StreamExt};

/// Read a response body with a hard byte cap. Returns `Ok(None)` when the body
/// exceeds `max_bytes` (by `Content-Length` or by streaming past the cap).
pub(crate) async fn read_body_limited(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Option<Bytes>, reqwest::Error> {
    if response
        .content_length()
        .is_some_and(|n| n > max_bytes as u64)
    {
        return Ok(None);
    }

    accumulate_capped(response.bytes_stream(), max_bytes).await
}

/// Accumulate stream chunks until EOF or until adding the next chunk would
/// exceed `max_bytes` (`>` — exactly `max_bytes` is accepted).
pub(crate) async fn accumulate_capped<S, B, E>(
    mut stream: S,
    max_bytes: usize,
) -> Result<Option<Bytes>, E>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let chunk = chunk.as_ref();
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Ok(None);
        }
        buf.extend_from_slice(chunk);
    }
    Ok(Some(Bytes::from(buf)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn read_body_limited_accepts_bodies_under_the_cap() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let response = reqwest::get(server.uri()).await.expect("GET");
        let body = read_body_limited(response, 16)
            .await
            .expect("read")
            .expect("under cap");
        assert_eq!(body.as_ref(), b"ok");
    }

    #[tokio::test]
    async fn read_body_limited_rejects_content_length_over_the_cap() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-length", "100")
                    .set_body_bytes(vec![0u8; 100]),
            )
            .mount(&server)
            .await;

        let response = reqwest::get(server.uri()).await.expect("GET");
        let body = read_body_limited(response, 16).await.expect("read");
        assert!(body.is_none(), "Content-Length over the cap must reject");
    }

    #[tokio::test]
    async fn accumulate_capped_accepts_exact_cap_and_rejects_over() {
        let uneven = futures::stream::iter([
            Ok::<_, std::convert::Infallible>(Bytes::from_static(b"abc")),
            Ok(Bytes::from_static(b"def")),
            Ok(Bytes::from_static(b"gh")),
        ]);
        let body = accumulate_capped(uneven, 8)
            .await
            .expect("infallible")
            .expect("uneven chunks summing to the cap are accepted");
        assert_eq!(body.as_ref(), b"abcdefgh");

        let over = futures::stream::iter([
            Ok::<_, std::convert::Infallible>(Bytes::from_static(b"01234567")),
            Ok(Bytes::from_static(b"abcdefgh")),
            Ok(Bytes::from_static(b"x")),
        ]);
        let body = accumulate_capped(over, 16).await.expect("infallible");
        assert!(
            body.is_none(),
            "one byte past the cap must reject (strict >, not >=)"
        );
    }
}

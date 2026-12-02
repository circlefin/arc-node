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

use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use url::Url;

/// Max concurrent metrics fetches to avoid saturating SSM tunnels on large
/// remote testnets (80+ nodes × ~170 KB each through a single SSH session).
const MAX_CONCURRENT_FETCHES: usize = 10;

/// GET every URL in parallel and return `(node_name, body)` pairs, with an empty
/// body for a node that fails to respond or responds with a non-success status.
///
/// Concurrency is capped at [`MAX_CONCURRENT_FETCHES`] to avoid overwhelming
/// narrow transports like SSM tunnels.
pub async fn fetch_all_text(urls: &[(String, Url)]) -> Vec<(String, String)> {
    let mut sorted_urls: Vec<_> = urls.to_vec();
    sorted_urls.sort_by(|(a, _), (b, _)| a.cmp(b));

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_default();

    let futures: Vec<_> = sorted_urls
        .iter()
        .map(|(name, url)| {
            let client = client.clone();
            let name = name.clone();
            let url = url.clone();
            async move {
                let body = match client.get(url.as_str()).send().await {
                    Ok(resp) if resp.status().is_success() => resp.text().await.unwrap_or_default(),
                    Ok(_) | Err(_) => String::new(),
                };
                (name, body)
            }
        })
        .collect();

    stream::iter(futures)
        .buffer_unordered(MAX_CONCURRENT_FETCHES)
        .collect()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serves a single HTTP response on a loopback port and returns its URL.
    async fn serve_once(status_line: &'static str, body: &'static str) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await.unwrap();
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        Url::parse(&format!("http://{addr}/metrics")).unwrap()
    }

    #[tokio::test]
    async fn non_success_status_returns_empty_body() {
        let ok = serve_once("200 OK", "arc_metric 1\n").await;
        let bad_gateway = serve_once("502 Bad Gateway", "<html>502 Bad Gateway</html>").await;

        let results = fetch_all_text(&[("v1".into(), ok), ("v2".into(), bad_gateway)]).await;
        let body = |name: &str| {
            results
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, b)| b.clone())
                .unwrap()
        };

        assert_eq!(body("v1"), "arc_metric 1\n");
        assert_eq!(body("v2"), "");
    }
}

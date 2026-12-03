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

//! HTTP connection layer for the consensus-layer servers.
//!
//! Bounds the resources a connection consumes before it produces a request:
//! the socket and task are capped by [`MAX_CONNECTIONS`], and the header block
//! must arrive within [`HEADER_READ_TIMEOUT`], which also bounds the idle gap
//! between keep-alive requests. Router middleware operates on parsed requests
//! and cannot see either. Once a connection reaches [`MAX_CONNECTION_AGE`], its
//! next response carries `Connection: close`, and it is dropped if still open
//! [`MAX_CONNECTION_AGE_GRACE`] later, so a client that stops reading cannot
//! hold its slot. The number of connections held is reported through a
//! caller-provided gauge.

use std::io;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use hyper::header::{HeaderValue, CONNECTION};
use hyper::server::conn::http1;
use hyper::service::{service_fn, Service};
use hyper::Response;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use malachitebft_app::metrics::prometheus::metrics::gauge::Gauge;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{debug, error};

/// Time a connection has to deliver a complete header block. Hyper arms it both
/// on a new connection and on the idle gap before the next keep-alive request,
/// so it doubles as the idle timeout; clients reconnect transparently.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Number of simultaneously accepted TCP connections.
pub const MAX_CONNECTIONS: usize = 256;

/// Age after which a connection's next response carries `Connection: close`.
pub const MAX_CONNECTION_AGE: Duration = Duration::from_secs(30);

/// Time a connection past [`MAX_CONNECTION_AGE`] has to close before it is
/// dropped. Longer than the REST API's request timeout, so a request accepted
/// just before the age still completes.
pub const MAX_CONNECTION_AGE_GRACE: Duration = Duration::from_secs(15);

/// Delay before retrying an accept that failed for a listener-level reason.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Serve `router` on `listener` until the enclosing task is dropped, counting
/// the accepted connections currently held in `open_connections`.
pub async fn serve(listener: TcpListener, router: Router, open_connections: Gauge) {
    serve_with_limits(
        listener,
        router,
        HEADER_READ_TIMEOUT,
        MAX_CONNECTIONS,
        MAX_CONNECTION_AGE,
        MAX_CONNECTION_AGE_GRACE,
        open_connections,
    )
    .await
}

async fn serve_with_limits(
    listener: TcpListener,
    router: Router,
    header_read_timeout: Duration,
    max_connections: usize,
    max_connection_age: Duration,
    max_connection_age_grace: Duration,
    open_connections: Gauge,
) {
    let permits = Arc::new(Semaphore::new(max_connections));

    // Owning the connection tasks means aborting this task also aborts them,
    // releasing their sockets.
    let mut connections: JoinSet<()> = JoinSet::new();

    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(header_read_timeout);

    loop {
        while connections.try_join_next().is_some() {}

        if permits.available_permits() == 0 {
            debug!(max_connections, "connection limit reached, awaiting a slot");
        }

        // Taken before accepting and held for the connection's lifetime, so the
        // sockets we own never exceed the budget.
        let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
            return;
        };

        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                if !is_connection_error(&e) {
                    error!("accept error: {e}");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
                continue;
            }
        };

        let slot = Slot::new(permit, open_connections.clone());
        let expired = Arc::new(AtomicBool::new(false));
        let service = {
            let router = TowerToHyperService::new(router.clone());
            let expired = Arc::clone(&expired);
            service_fn(move |request| {
                let response = router.call(request);
                let expired = Arc::clone(&expired);
                async move {
                    response.await.map(|mut response| {
                        close_if_expired(&mut response, &expired);
                        response
                    })
                }
            })
        };
        let connection = builder.serve_connection(TokioIo::new(stream), service);

        connections.spawn(async move {
            let _slot = slot;
            drive_connection(
                connection,
                &expired,
                max_connection_age,
                max_connection_age_grace,
            )
            .await;
        });
    }
}

/// Drives `connection` until it ends. At `max_age` it is marked `expired`, and
/// it is dropped if still open `grace` later.
async fn drive_connection(
    connection: impl Future<Output = hyper::Result<()>>,
    expired: &AtomicBool,
    max_age: Duration,
    grace: Duration,
) {
    let mut connection = pin!(connection);

    let result = match timeout(max_age, connection.as_mut()).await {
        Ok(result) => result,
        Err(_) => {
            expired.store(true, Ordering::Relaxed);
            match timeout(grace, connection).await {
                Ok(result) => result,
                Err(_) => {
                    debug!("connection dropped after its max-age grace");
                    return;
                }
            }
        }
    };

    if let Err(e) = result {
        debug!("connection closed: {e}");
    }
}

/// Makes `response` the last on its connection once the connection has expired.
fn close_if_expired<B>(response: &mut Response<B>, expired: &AtomicBool) {
    if expired.load(Ordering::Relaxed) {
        response
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
}

/// An accepted connection's share of the budget, counted as open until dropped.
struct Slot {
    _permit: OwnedSemaphorePermit,
    open_connections: Gauge,
}

impl Slot {
    fn new(permit: OwnedSemaphorePermit, open_connections: Gauge) -> Self {
        open_connections.inc();
        Self {
            _permit: permit,
            open_connections,
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.open_connections.dec();
    }
}

/// Whether the error belongs to the peer's connection rather than the listener.
fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use axum::routing::get;
    use std::net::SocketAddr;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;

    use super::*;

    const TEST_HEADER_READ_TIMEOUT: Duration = Duration::from_millis(300);

    /// Far beyond `TEST_PATIENCE`, so a connection can only end within the
    /// patience by some other means than its header deadline.
    const TEST_UNREACHED_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(60);

    /// Generous relative to `TEST_HEADER_READ_TIMEOUT` so the assertions test
    /// the server's behaviour rather than the scheduler's punctuality.
    const TEST_PATIENCE: Duration = Duration::from_secs(5);

    /// Far beyond `TEST_PATIENCE`, so tests not about connection age never
    /// reach it.
    const TEST_UNREACHED_CONNECTION_AGE: Duration = Duration::from_secs(60);

    const TEST_CONNECTION_AGE: Duration = Duration::from_millis(300);
    const TEST_CONNECTION_AGE_GRACE: Duration = Duration::from_millis(300);

    /// Well past `TEST_CONNECTION_AGE`, so the connection has provably reached
    /// its age.
    const TEST_PAST_CONNECTION_AGE: Duration = Duration::from_secs(1);

    /// Larger than the loopback socket buffers on both ends, so writing it to a
    /// client that never reads stalls.
    const LARGE_BODY_LEN: usize = 64 * 1024 * 1024;

    fn test_router() -> Router {
        Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/large", get(|| async { vec![0u8; LARGE_BODY_LEN] }))
    }

    async fn start(max_connections: usize) -> (SocketAddr, JoinHandle<()>) {
        start_with_limits(max_connections, TEST_HEADER_READ_TIMEOUT, Gauge::default()).await
    }

    async fn start_with_limits(
        max_connections: usize,
        header_read_timeout: Duration,
        open_connections: Gauge,
    ) -> (SocketAddr, JoinHandle<()>) {
        spawn_server(
            test_router(),
            max_connections,
            header_read_timeout,
            TEST_UNREACHED_CONNECTION_AGE,
            TEST_UNREACHED_CONNECTION_AGE,
            open_connections,
        )
        .await
    }

    async fn spawn_server(
        router: Router,
        max_connections: usize,
        header_read_timeout: Duration,
        max_connection_age: Duration,
        max_connection_age_grace: Duration,
        open_connections: Gauge,
    ) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local address");
        let handle = tokio::spawn(serve_with_limits(
            listener,
            router,
            header_read_timeout,
            max_connections,
            max_connection_age,
            max_connection_age_grace,
            open_connections,
        ));
        (addr, handle)
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        timeout(TEST_PATIENCE, async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("condition met within patience");
    }

    /// Sends a header block that is never terminated, so the connection stays
    /// mid-header until the server acts on it.
    async fn connect_without_finishing_headers(addr: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .expect("write partial headers");
        stream
    }

    /// Completes one request/response exchange and leaves the connection idle,
    /// so the server is provably holding a live connection task for it.
    async fn complete_keep_alive_exchange(stream: &mut TcpStream) {
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");

        // Read exactly the response, so the socket stays open afterwards.
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\nok") {
            let mut byte = [0u8; 1];
            let read = stream.read(&mut byte).await.expect("read response");
            assert_eq!(read, 1, "connection closed mid-response");
            response.extend_from_slice(&byte);
        }
    }

    /// Reads until EOF, so a returned `Ok` means the server closed the socket.
    async fn read_to_close(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        Ok(buf)
    }

    fn announces_close(response: &str) -> bool {
        response
            .to_ascii_lowercase()
            .contains("\r\nconnection: close\r\n")
    }

    async fn get_root(addr: SocketAddr) -> io::Result<Vec<u8>> {
        let mut stream = TcpStream::connect(addr).await?;
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        read_to_close(&mut stream).await
    }

    #[test]
    fn peer_errors_are_told_apart_from_listener_errors() {
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
        ] {
            assert!(
                is_connection_error(&io::Error::from(kind)),
                "{kind:?} belongs to the peer's connection"
            );
        }

        // The listener itself is out of descriptors: retrying immediately would
        // spin.
        assert!(!is_connection_error(&io::Error::from(
            io::ErrorKind::OutOfMemory
        )));
        assert!(!is_connection_error(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[tokio::test]
    async fn request_is_served() {
        let (addr, _handle) = start(MAX_CONNECTIONS).await;

        let response = timeout(TEST_PATIENCE, get_root(addr))
            .await
            .expect("response within patience")
            .expect("read response");

        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response}"
        );
        assert!(response.ends_with("ok"), "unexpected response: {response}");
    }

    #[tokio::test]
    async fn connection_stuck_mid_header_is_closed() {
        let (addr, _handle) = start(MAX_CONNECTIONS).await;
        let mut stream = connect_without_finishing_headers(addr).await;

        let body = timeout(TEST_PATIENCE, read_to_close(&mut stream))
            .await
            .expect("server closes the connection")
            .expect("read until close");

        assert!(
            body.is_empty(),
            "unexpected response: {}",
            String::from_utf8_lossy(&body)
        );
    }

    #[tokio::test]
    async fn connection_beyond_the_limit_waits_for_a_free_slot() {
        let (addr, _handle) = start(1).await;

        // Taken before the slot is occupied, so the elapsed time cannot
        // undercount the wait.
        let started = Instant::now();

        // Occupies the single slot, and will free it once the header deadline
        // expires.
        let mut slot_holder = connect_without_finishing_headers(addr).await;

        let response = timeout(TEST_PATIENCE, get_root(addr))
            .await
            .expect("second connection served once the slot frees")
            .expect("read response");
        let waited = started.elapsed();

        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200 OK"),
            "second connection was not served"
        );
        assert!(
            waited >= TEST_HEADER_READ_TIMEOUT,
            "the single slot was not exclusive: second connection served after {waited:?}, \
             before the first one's header deadline"
        );

        // The slot was freed by closing that connection, not by exceeding the cap.
        assert!(
            read_to_close(&mut slot_holder).await.is_ok(),
            "the connection holding the slot should have been closed"
        );
    }

    #[tokio::test]
    async fn slots_are_reclaimed_when_peers_disconnect() {
        // Each peer leaves without sending anything, and the header deadline is
        // out of reach, so the single slot can only come back from the
        // connection ending.
        let (addr, _handle) =
            start_with_limits(1, TEST_UNREACHED_HEADER_READ_TIMEOUT, Gauge::default()).await;

        for _ in 0..5 {
            drop(TcpStream::connect(addr).await.expect("connect"));
        }

        let response = timeout(TEST_PATIENCE, get_root(addr))
            .await
            .expect("slot reclaimed from the departed peers")
            .expect("read response");

        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200 OK"),
            "request was not served"
        );
    }

    #[tokio::test]
    async fn open_connections_counts_the_connections_held() {
        let open_connections = Gauge::default();
        let (addr, _handle) = start_with_limits(
            MAX_CONNECTIONS,
            TEST_UNREACHED_HEADER_READ_TIMEOUT,
            open_connections.clone(),
        )
        .await;

        let mut first = TcpStream::connect(addr).await.expect("connect");
        complete_keep_alive_exchange(&mut first).await;
        let mut second = TcpStream::connect(addr).await.expect("connect");
        complete_keep_alive_exchange(&mut second).await;
        assert_eq!(open_connections.get(), 2);

        drop(first);
        wait_until(|| open_connections.get() == 1).await;

        drop(second);
        wait_until(|| open_connections.get() == 0).await;
    }

    #[tokio::test]
    async fn served_connections_end_when_the_server_task_is_aborted() {
        // The deadline for the next request on an idle keep-alive connection is
        // out of reach, so only the aborted server task can end it.
        let open_connections = Gauge::default();
        let (addr, handle) = start_with_limits(
            MAX_CONNECTIONS,
            TEST_UNREACHED_HEADER_READ_TIMEOUT,
            open_connections.clone(),
        )
        .await;

        let mut stream = TcpStream::connect(addr).await.expect("connect");
        complete_keep_alive_exchange(&mut stream).await;

        handle.abort();

        // A reset is as good as a clean close here: either way the server no
        // longer holds the socket.
        let body = timeout(TEST_PATIENCE, read_to_close(&mut stream))
            .await
            .expect("connection ends with the server task")
            .unwrap_or_default();
        assert!(
            body.is_empty(),
            "aborted connection should not have responded: {}",
            String::from_utf8_lossy(&body)
        );
        wait_until(|| open_connections.get() == 0).await;
    }

    #[tokio::test]
    async fn connection_that_stops_reading_is_dropped_after_its_grace() {
        let open_connections = Gauge::default();
        let (addr, _handle) = spawn_server(
            test_router(),
            1,
            TEST_UNREACHED_HEADER_READ_TIMEOUT,
            TEST_CONNECTION_AGE,
            TEST_CONNECTION_AGE_GRACE,
            open_connections.clone(),
        )
        .await;

        // Taken before the slot is occupied, so the elapsed time cannot
        // undercount the wait.
        let started = Instant::now();

        // Holds the single slot with a response it never reads.
        let mut stalled = TcpStream::connect(addr).await.expect("connect");
        stalled
            .write_all(b"GET /large HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");

        let response = timeout(TEST_PATIENCE, get_root(addr))
            .await
            .expect("slot released once the stalled response outlived its grace")
            .expect("read response");
        let waited = started.elapsed();

        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200 OK"),
            "second connection was not served"
        );
        assert!(
            waited >= TEST_CONNECTION_AGE + TEST_CONNECTION_AGE_GRACE,
            "slot released before the grace elapsed: second connection served after {waited:?}"
        );

        // The stalled client still holds its socket open, so only the server
        // dropping it can bring the count back down.
        wait_until(|| open_connections.get() == 0).await;
        drop(stalled);
    }

    #[tokio::test]
    async fn response_in_flight_at_the_age_limit_is_completed() {
        let handler_started = Arc::new(Notify::new());
        let release_response = Arc::new(Notify::new());
        let router = Router::new().route(
            "/held",
            get({
                let handler_started = Arc::clone(&handler_started);
                let release_response = Arc::clone(&release_response);
                move || {
                    let handler_started = Arc::clone(&handler_started);
                    let release_response = Arc::clone(&release_response);
                    async move {
                        handler_started.notify_one();
                        release_response.notified().await;
                        "held"
                    }
                }
            }),
        );
        let (addr, _handle) = spawn_server(
            router,
            MAX_CONNECTIONS,
            TEST_UNREACHED_HEADER_READ_TIMEOUT,
            TEST_CONNECTION_AGE,
            TEST_UNREACHED_CONNECTION_AGE,
            Gauge::default(),
        )
        .await;

        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(b"GET /held HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");
        timeout(TEST_PATIENCE, handler_started.notified())
            .await
            .expect("request reached the handler");

        tokio::time::sleep(TEST_PAST_CONNECTION_AGE).await;
        release_response.notify_one();

        // The response completes, then the connection closes instead of
        // waiting for another request.
        let response = timeout(TEST_PATIENCE, read_to_close(&mut stream))
            .await
            .expect("connection closes after the response")
            .expect("read until close");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response}"
        );
        assert!(
            announces_close(&response),
            "unexpected response: {response}"
        );
        assert!(
            response.ends_with("held"),
            "unexpected response: {response}"
        );
    }

    #[tokio::test]
    async fn idle_connection_past_its_age_serves_one_last_request() {
        let (addr, _handle) = spawn_server(
            test_router(),
            MAX_CONNECTIONS,
            TEST_UNREACHED_HEADER_READ_TIMEOUT,
            TEST_CONNECTION_AGE,
            TEST_UNREACHED_CONNECTION_AGE,
            Gauge::default(),
        )
        .await;

        let mut stream = TcpStream::connect(addr).await.expect("connect");
        complete_keep_alive_exchange(&mut stream).await;
        tokio::time::sleep(TEST_PAST_CONNECTION_AGE).await;

        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write request");
        let response = timeout(TEST_PATIENCE, read_to_close(&mut stream))
            .await
            .expect("connection closes after the response")
            .expect("read until close");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response}"
        );
        assert!(
            announces_close(&response),
            "unexpected response: {response}"
        );
        assert!(response.ends_with("ok"), "unexpected response: {response}");
    }
}

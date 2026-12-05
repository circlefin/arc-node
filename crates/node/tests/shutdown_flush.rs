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

//! Shutdown persistence of the `arc-node-execution` binary.
//!
//! Each test runs the node in `--dev` mode with a persistence threshold far above the number of
//! blocks produced, so every block past genesis lives only in memory until shutdown.
//!
//! What this shows:
//! - SIGTERM persists every in-memory block before the process exits, and the process exits 0.
//! - The runner's shutdown budget holds the process open: a zero budget cuts the flush off and
//!   fails the SIGTERM test.
//! - Not the budget's size: the flush of a few empty blocks takes well under reth's 5s default.

#![cfg(unix)]
#![allow(clippy::arithmetic_side_effects)]

use serde_json::Value;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BLOCKS_BEFORE_SHUTDOWN: u64 = 20;
const FIRST_IN_MEMORY_BLOCK: u64 = 1;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const EXIT_TIMEOUT: Duration = Duration::from_secs(60);
const RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// A running node; killed on drop so a failed assertion does not leak the process.
struct Node {
    child: Child,
    /// Holds the IPC socket; one per process, so a restart never meets a stale socket.
    ipc_dir: TempDir,
}

impl Node {
    fn ipc_path(&self) -> PathBuf {
        self.ipc_dir.path().join("reth.ipc")
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts the node on `datadir`; it mines every `block_time`, or only on new transactions if `None`.
///
/// Every listener binds port 0 and RPC goes over IPC, so concurrent tests cannot collide.
fn spawn_node(datadir: &Path, block_time: Option<&str>) -> Node {
    // Under /tmp: a Unix socket path must fit `sun_path` (104 bytes on macOS); `$TMPDIR` may not.
    let ipc_dir = tempfile::tempdir_in("/tmp").expect("create IPC dir");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc-node-execution"));
    cmd.arg("node")
        .arg("--chain=arc-localdev")
        .arg(format!("--datadir={}", datadir.display()))
        .arg("--dev")
        .arg("--disable-discovery")
        .arg("--port=0")
        .arg("--authrpc.port=0")
        .arg("--http.port=0")
        .arg(format!(
            "--ipcpath={}",
            ipc_dir.path().join("reth.ipc").display()
        ))
        .arg("--engine.persistence-threshold=1000")
        .arg("--engine.persistence-backpressure-threshold=2000");
    if let Some(block_time) = block_time {
        cmd.arg(format!("--dev.block-time={block_time}"));
    }
    let child = cmd.spawn().expect("spawn arc-node-execution");
    Node { child, ipc_dir }
}

/// Sends a JSON-RPC request over IPC; `None` while the server is not answering.
fn rpc(node: &Node, method: &str, params: &str) -> Option<Value> {
    let mut stream = UnixStream::connect(node.ipc_path()).ok()?;
    stream.set_read_timeout(Some(RPC_TIMEOUT)).ok()?;
    write!(
        stream,
        r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{params}}}"#
    )
    .ok()?;
    let response = serde_json::Deserializer::from_reader(stream)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    response.get("result").cloned()
}

/// Returns the node's head height; `None` while RPC is down.
fn block_number(node: &Node) -> Option<u64> {
    let hex = rpc(node, "eth_blockNumber", "[]")?;
    u64::from_str_radix(hex.as_str()?.trim_start_matches("0x"), 16).ok()
}

/// Returns the hash of block `number`; `None` if the node does not have it.
fn block_hash(node: &Node, number: u64) -> Option<String> {
    let block = rpc(
        node,
        "eth_getBlockByNumber",
        &format!(r#"["0x{number:x}",false]"#),
    )?;
    Some(block.get("hash")?.as_str()?.to_owned())
}

/// Hashes of the first in-memory block and of `head`.
fn tracked_hashes(node: &Node, head: u64) -> [Option<String>; 2] {
    [
        block_hash(node, FIRST_IN_MEMORY_BLOCK),
        block_hash(node, head),
    ]
}

/// Polls until the node's head reaches `height`; panics if the node exits or the deadline passes.
fn wait_for_height(node: &mut Node, height: u64) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Some(status) = node.child.try_wait().expect("poll node") {
            panic!("node exited before reaching height {height}: {status}");
        }
        match block_number(node) {
            Some(head) if head >= height => return,
            _ if Instant::now() > deadline => panic!("node did not reach height {height}"),
            _ => sleep(Duration::from_millis(100)),
        }
    }
}

/// Sends `signal` to the node and waits for the process to exit.
fn signal_and_wait(node: &mut Node, signal: &str) -> ExitStatus {
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(node.child.id().to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} failed");
    let deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        if let Some(status) = node.child.try_wait().expect("poll node exit") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "node did not exit after {signal}"
        );
        sleep(Duration::from_millis(100));
    }
}

/// What the node served before the stop and what it had on disk after restart.
struct Outcome {
    head: u64,
    status: ExitStatus,
    before: [Option<String>; 2],
    after: [Option<String>; 2],
}

/// Produces blocks, stops the node with `signal`, and restarts it on the same datadir.
fn run_and_restart(signal: &str) -> Outcome {
    let datadir = tempfile::tempdir().expect("create datadir");

    let mut node = spawn_node(datadir.path(), Some("100ms"));
    wait_for_height(&mut node, BLOCKS_BEFORE_SHUTDOWN);
    let head = block_number(&node).expect("head before stop");
    let before = tracked_hashes(&node, head);
    assert!(
        before.iter().all(Option::is_some),
        "node did not serve blocks {FIRST_IN_MEMORY_BLOCK} and {head} before stop"
    );
    let status = signal_and_wait(&mut node, signal);
    drop(node);

    let mut restarted = spawn_node(datadir.path(), None);
    wait_for_height(&mut restarted, 0);
    let after = tracked_hashes(&restarted, head);
    Outcome {
        head,
        status,
        before,
        after,
    }
}

#[test]
fn sigterm_persists_in_memory_blocks() {
    let Outcome {
        head,
        status,
        before,
        after,
    } = run_and_restart("TERM");

    assert!(
        status.success(),
        "node exited uncleanly after SIGTERM: {status}"
    );
    assert_eq!(
        after, before,
        "blocks {FIRST_IN_MEMORY_BLOCK} and {head} were not on disk after SIGTERM"
    );
}

/// Control: without a graceful shutdown the in-memory blocks are lost, which shows the setup
/// above keeps blocks in memory rather than persisting them as they are produced.
#[test]
fn sigkill_loses_in_memory_blocks() {
    let Outcome { head, after, .. } = run_and_restart("KILL");

    assert_eq!(
        after,
        [None, None],
        "blocks {FIRST_IN_MEMORY_BLOCK} and {head} survived SIGKILL; they were not in memory only"
    );
}

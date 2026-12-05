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
// WITHOUT WARRANTIES OR ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Backend for `quake info mempool [SUBCOMMAND]` — the live pending/queued
//! dashboard ([`InfoMempoolSubcommand::Watch`]) and the one-shot `txpool_*` /
//! `eth_getTransactionCount` JSON-RPC helpers.
//!
//! # Typical workflow: investigating stuck transactions
//!
//! Use this when a load run finishes but pending/queued counts aren't draining,
//! or when a known sender's txs aren't landing. The subcommands form a funnel
//! from "is anything stuck?" down to "exactly which sender on which node, and
//! is it propagation or true loss?".
//!
//! 1. **See the pool drain in real time** — `quake info mempool` (no
//!    subcommand, runs [`InfoMempoolSubcommand::Watch`]). Pending counts in
//!    blue, queued in red, one column per node. Stop here if everything
//!    drains; otherwise note which nodes stay non-zero.
//! 2. **List the stuck nodes** — `quake info mempool non-empty`. Same data
//!    as a single `Watch` tick but printed once, sorted by `pending+queued`
//!    desc, and with errored nodes called out separately. Useful to compress a
//!    50-node manifest down to "these 3 still have queued txs".
//! 3. **Find which senders are stuck on each node** — `quake info mempool gaps
//!    [<NODE>]`. For every sender with txs in the `queued` bucket, fetches
//!    `eth_getTransactionCount(latest)` in parallel and prints
//!    `gap = first_queued − chain_nonce` (how many earlier-nonce txs the
//!    sender is waiting on). Sort by queued count desc; the top row is usually
//!    the culprit.
//! 4. **Trace one sender across all nodes** — `quake info mempool trace -a
//!    <ADDR>`. One row per node with `chain_nonce`, `pending_nonce`, pool
//!    bucket counts, and `gap`. Disambiguates the two failure modes:
//!    - Some nodes show high `chain_nonce`, others show low → **propagation /
//!      sync lag**: the missing nonces landed elsewhere but never reached the
//!      stuck node.
//!    - Every node shows the same `chain_nonce` and the same `gap` → the
//!      missing-nonce txs **truly never landed** anywhere.
//!
//! Supporting helpers: `nonce -a <ADDR>` for a quick `latest`/`pending` peek
//! without fetching the whole pool; `content` and `inspect` for raw
//! `txpool_*` JSON dumps when the typed views above don't surface the cause.

use alloy_primitives::Address;
use clap::Subcommand;
use color_eyre::eyre::Result;
use reqwest::Url;
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

use crate::info::{blue, red};
use crate::node::NodeName;
use crate::rpc::{self, RpcClient};
use crate::util;

/// Subcommands for `quake info mempool`.
///
/// With no subcommand, the parent command runs the live polling dashboard
/// (equivalent to [`InfoMempoolSubcommand::Watch`] on all nodes). The other
/// variants are one-shot JSON-RPC helpers that mirror the usual
/// `txpool_*` / `eth_getTransactionCount` curl recipes.
#[derive(Debug, Subcommand, PartialEq)]
pub(crate) enum InfoMempoolSubcommand {
    /// Continuously print pending/queued counts per node (same as `quake info mempool`
    /// with no subcommand, but lets you filter nodes/groups).
    Watch {
        /// Node name(s) and/or group(s) to query, e.g. `ALL_NODES` or `ALL_VALIDATORS`
        /// (same resolution as `quake load` / `quake spam` targets). All nodes if omitted.
        nodes: Vec<String>,
    },
    /// Pending and queued counts (`txpool_status`)
    Status {
        /// Node name(s) and/or group(s) (all nodes if omitted; same as `quake load` targets)
        nodes: Vec<String>,
    },
    /// Full pool JSON (`txpool_content`; response can be large)
    Content {
        /// Node name(s) and/or group(s) (all nodes if omitted)
        nodes: Vec<String>,
    },
    /// Human-readable pool summary if enabled on the node (`txpool_inspect`)
    Inspect {
        /// Node name(s) and/or group(s) (all nodes if omitted)
        nodes: Vec<String>,
    },
    /// `eth_getTransactionCount` for `latest` and `pending`.
    ///
    /// `pending > latest` means this sender has contiguous txs in the pending
    /// bucket. Queued or gapped txs do not raise the pending nonce; use `gaps`
    /// or `trace` for that diagnosis.
    ///
    /// The address is a named flag (not positional) so that running
    /// `quake info mempool nonce <NODE>` can't silently misinterpret the node
    /// name as an address; the chosen flag is `-a`/`--address`.
    #[command(verbatim_doc_comment)]
    Nonce {
        /// Account address (0x-prefixed 20-byte hex, e.g. 0xAbc123…)
        #[clap(short = 'a', long = "address", value_name = "ADDRESS")]
        address: Address,
        /// Node name(s) and/or group(s) (all nodes if omitted; same as `quake load` targets)
        nodes: Vec<String>,
    },
    /// List nodes whose mempool is non-empty (`pending + queued > 0`) across the
    /// given targets. Useful to quickly spot which nodes still hold txs after a
    /// load run (runs `txpool_status` in parallel).
    #[clap(alias = "busy")]
    NonEmpty {
        /// Node name(s) and/or group(s) (all nodes if omitted; same as `quake load` targets)
        nodes: Vec<String>,
    },
    /// Show nonce-gap analysis for every sender with **queued** txs on each node.
    ///
    /// For each node: fetch `txpool_inspect`, enumerate senders in the `queued`
    /// bucket, then fetch `eth_getTransactionCount(sender, "latest")` in parallel
    /// and compute `gap = first_queued_nonce − chain_nonce` (i.e. how many
    /// earlier-nonce txs are missing before the stuck ones can pack).
    #[command(verbatim_doc_comment, alias = "queued-senders")]
    Gaps {
        /// Node name(s) and/or group(s) (all nodes if omitted; same as `quake load` targets)
        nodes: Vec<String>,
        /// Show at most this many senders per node (sorted by queued-tx count, descending)
        #[clap(long, default_value_t = 20)]
        top: usize,
    },
    /// Cross-node view for a single sender: one row per node with chain/pending
    /// nonce and how many of this sender's txs sit in each pool bucket.
    ///
    /// Use this to follow up on a `gaps` finding: if node A shows `chain=13` and
    /// `gap=20` for sender X but node B shows `chain=33` for the same sender,
    /// then nonces 13..32 were mined everywhere except A (propagation / sync
    /// lag). If every node shows the same `chain` and `gap`, the txs truly
    /// never landed.
    #[command(verbatim_doc_comment, alias = "sender")]
    Trace {
        /// Account address (0x-prefixed 20-byte hex)
        #[clap(short = 'a', long = "address", value_name = "ADDRESS")]
        address: Address,
        /// Node name(s) and/or group(s) (all nodes if omitted; same as `quake load` targets)
        nodes: Vec<String>,
        /// Show every node, including ones with no pool presence that agree with the
        /// majority `chain`/`pending` nonce. By default those rows are collapsed
        /// into a single summary line.
        #[clap(long)]
        all: bool,
    },
}

impl Default for InfoMempoolSubcommand {
    /// `quake info mempool` with no subcommand → live dashboard on all nodes.
    fn default() -> Self {
        Self::Watch { nodes: Vec::new() }
    }
}

impl InfoMempoolSubcommand {
    /// The `nodes` selector slice for this variant. Every variant carries one
    /// (same `quake load`-style resolution); centralizing the match here keeps
    /// the dispatcher in `Testnet` from having to know the enum shape.
    pub(crate) fn nodes_filter(&self) -> &[String] {
        match self {
            Self::Watch { nodes }
            | Self::Status { nodes }
            | Self::Content { nodes }
            | Self::Inspect { nodes }
            | Self::NonEmpty { nodes } => nodes,
            Self::Nonce { nodes, .. } | Self::Gaps { nodes, .. } | Self::Trace { nodes, .. } => {
                nodes
            }
        }
    }
}

/// `txpool_content` / `txpool_inspect` can return large JSON; use a generous HTTP timeout.
const TXPOOL_HEAVY_TIMEOUT: Duration = Duration::from_secs(120);
const TXPOOL_LIGHT_TIMEOUT: Duration = Duration::from_secs(15);

/// Width of the `p,q` cell (`{:>5},{:>5}`) for one mempool column.
const MEMPOOL_PQ_INNER_WIDTH: usize = 11;

/// Render an address as `0x` + lowercase hex (AGENTS.md rendering convention).
fn format_address(address: Address) -> String {
    format!("{address:#x}")
}

/// Run an [`InfoMempoolSubcommand`] against the given execution HTTP RPC endpoints.
///
/// `el_urls` must already be filtered to the nodes the user selected (see
/// `Testnet::execution_urls_for_node_selectors`). For
/// [`InfoMempoolSubcommand::Watch`], the embedded `nodes` selector is only used
/// to decide whether to render the table title with or without the per-node
/// filter list.
pub(crate) async fn run(
    el_urls: &[(NodeName, Url)],
    command: &InfoMempoolSubcommand,
) -> Result<()> {
    match command {
        InfoMempoolSubcommand::Watch { nodes } => {
            print_watch_title(el_urls, nodes);
            loop_print_mempool(el_urls).await?;
        }
        InfoMempoolSubcommand::Status { .. } => print_status(el_urls).await?,
        InfoMempoolSubcommand::Content { .. } => print_content(el_urls).await?,
        InfoMempoolSubcommand::Inspect { .. } => print_inspect(el_urls).await?,
        InfoMempoolSubcommand::Nonce { address, .. } => print_nonce(el_urls, *address).await?,
        InfoMempoolSubcommand::NonEmpty { .. } => {
            print_non_empty(el_urls).await;
        }
        InfoMempoolSubcommand::Gaps { top, .. } => {
            print_queued_gaps_all(el_urls, *top).await;
        }
        InfoMempoolSubcommand::Trace { address, all, .. } => {
            print_sender_trace(el_urls, *address, *all).await;
        }
    }
    Ok(())
}

/// Header line for the live `quake info mempool [watch]` dashboard. The title
/// lists the resolved node names only when the user passed an explicit filter,
/// matching the previous behavior where an empty selector implied "all nodes"
/// and rendered without a parenthesized list.
fn print_watch_title(el_urls: &[(NodeName, Url)], filter: &[String]) {
    if filter.is_empty() {
        println!("* Mempool status -- number of pending and queued transactions");
    } else {
        let names = el_urls
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        println!("* Mempool status -- number of pending and queued transactions ({names})");
    }
}

/// Live pending/queued dashboard: print one column per node, then loop forever
/// printing a row per second from `txpool_status`. Pending counts are rendered
/// blue, queued counts red, errors as `-1,-1` in default color.
async fn loop_print_mempool(el_urls: &[(NodeName, Url)]) -> Result<()> {
    let col_w = el_urls
        .iter()
        .map(|(n, _)| n.chars().count())
        .max()
        .unwrap_or(0)
        .max(MEMPOOL_PQ_INNER_WIDTH);

    for (name, _) in el_urls.iter() {
        print!("{name:>col_w$} | ");
    }
    println!();

    // Second header row: which number is pending vs queued (txpool_status).
    let sub = if col_w >= 15 {
        "pending,queued"
    } else {
        "pnd,que"
    };
    // Same right edge as the name line and the `n,n` data block (all right-aligned in col_w).
    for _ in 0..el_urls.len() {
        print!("{sub:>col_w$} | ");
    }
    println!();

    loop {
        for (_, mempool_result) in rpc::fetch_mempool_status(el_urls).await {
            let pad = col_w.saturating_sub(MEMPOOL_PQ_INNER_WIDTH);
            print!("{:pad$}", "", pad = pad);
            if mempool_result.0 <= 0 {
                print!("{:>5}", mempool_result.0);
            } else {
                print!("{}", blue(&mempool_result.0.to_string(), 5));
            }
            print!(",");
            if mempool_result.1 <= 0 {
                print!("{:>5}", mempool_result.1);
            } else {
                print!("{}", red(&mempool_result.1.to_string(), 5));
            }
            print!(" | ");
        }
        println!();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// One-shot `txpool_status` dump per node.
async fn print_status(el_urls: &[(NodeName, Url)]) -> Result<()> {
    for (name, url) in el_urls {
        let client = RpcClient::new(url.clone(), TXPOOL_LIGHT_TIMEOUT);
        let status = client.get_txpool_status().await?;
        println!("=== {name} (txpool_status) ===");
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "pending": status.pending,
                "queued": status.queued,
            }))?
        );
        println!();
    }
    Ok(())
}

/// One-shot `txpool_content` JSON dump per node.
async fn print_content(el_urls: &[(NodeName, Url)]) -> Result<()> {
    for (name, url) in el_urls {
        let client = RpcClient::new(url.clone(), TXPOOL_HEAVY_TIMEOUT);
        let v = client.get_txpool_content().await?;
        println!("=== {name} (txpool_content) ===");
        println!("{}", serde_json::to_string_pretty(&v)?);
        println!();
    }
    Ok(())
}

/// One-shot `txpool_inspect` JSON dump per node.
async fn print_inspect(el_urls: &[(NodeName, Url)]) -> Result<()> {
    for (name, url) in el_urls {
        let client = RpcClient::new(url.clone(), TXPOOL_HEAVY_TIMEOUT);
        let v = client.get_txpool_inspect().await?;
        println!("=== {name} (txpool_inspect) ===");
        println!("{}", serde_json::to_string_pretty(&v)?);
        println!();
    }
    Ok(())
}

/// One-shot `eth_getTransactionCount` for `latest` and `pending` per node.
async fn print_nonce(el_urls: &[(NodeName, Url)], address: Address) -> Result<()> {
    let address_str = format_address(address);
    for (name, url) in el_urls {
        let client = RpcClient::new(url.clone(), TXPOOL_LIGHT_TIMEOUT);
        let latest = client
            .get_transaction_count_at(&address_str, "latest")
            .await?;
        let pending = client
            .get_transaction_count_at(&address_str, "pending")
            .await?;
        println!("=== {name} (eth_getTransactionCount) ===");
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "address": address_str,
                "latest": latest,
                "pending": pending,
                "note": "pending > latest means contiguous pending-pool txs; queued/gapped txs do not raise the pending nonce. Use `gaps` / `trace` for queued-gap diagnosis.",
            }))?
        );
        println!();
    }
    Ok(())
}

/// Query `txpool_status` on every URL in parallel and print only the nodes whose
/// pool is non-empty (`pending + queued > 0`). Also reports nodes whose status
/// could not be fetched (printed as `ERR`).
async fn print_non_empty(el_urls: &[(NodeName, Url)]) {
    let statuses = rpc::fetch_mempool_status(el_urls).await;
    let col_w = statuses
        .iter()
        .map(|(n, _)| n.len())
        .max()
        .unwrap_or(8)
        .max(8);

    let mut non_empty: Vec<(&NodeName, i64, i64)> = Vec::new();
    let mut errored: Vec<&NodeName> = Vec::new();
    for (name, (pending, queued)) in &statuses {
        if *pending < 0 || *queued < 0 {
            errored.push(name);
        } else if *pending > 0 || *queued > 0 {
            non_empty.push((name, *pending, *queued));
        }
    }

    if non_empty.is_empty() {
        println!(
            "All {} node(s) have empty mempools.",
            statuses.len() - errored.len()
        );
    } else {
        non_empty.sort_by(|a, b| (b.1 + b.2).cmp(&(a.1 + a.2)).then(a.0.cmp(b.0)));
        for (name, pending, queued) in &non_empty {
            println!("{name:col_w$}  pending={pending:<6} queued={queued}");
        }
        println!(
            "\n{}/{} node(s) have non-empty mempools.",
            non_empty.len(),
            statuses.len() - errored.len()
        );
    }

    if !errored.is_empty() {
        println!(
            "\nFailed to fetch txpool_status from {} node(s):",
            errored.len()
        );
        for name in &errored {
            println!("  {name}");
        }
    }
}

/// Per-sender view of the `queued` bucket on a single node.
#[derive(Debug, PartialEq, Eq)]
struct QueuedSender {
    address: Address,
    first_queued_nonce: u64,
    last_queued_nonce: u64,
    queued_count: usize,
}

/// Fetch `txpool_inspect` from every node in parallel, then (per node, sequentially)
/// compute and print the queued-gap table. Per-node errors are surfaced inline as
/// `=== <name> — ERROR: … ===` so that a single unreachable node can't hide the
/// rest of the results (the common case when SSM tunnels are flaky).
async fn print_queued_gaps_all(el_urls: &[(NodeName, Url)], top: usize) {
    let inspects: Vec<(NodeName, Url, Result<serde_json::Value>)> =
        util::in_parallel_tuples(el_urls, |name, url| async move {
            let client = RpcClient::new(url.clone(), TXPOOL_HEAVY_TIMEOUT);
            let res = client.get_txpool_inspect().await;
            (name, url, res)
        })
        .await;

    for (name, url, res) in inspects {
        match res {
            Err(e) => {
                println!("=== {name} — ERROR fetching txpool_inspect: {e:#} ===\n");
            }
            Ok(inspect) => {
                if let Err(e) = print_queued_gaps(&name, &url, &inspect, top).await {
                    println!("=== {name} — ERROR: {e:#} ===\n");
                }
            }
        }
    }
}

/// Compute and print the queued-gap table for a single node given an already-fetched
/// `txpool_inspect` response. `eth_getTransactionCount("latest")` is called in
/// parallel for every sender with queued txs.
async fn print_queued_gaps(
    node: &NodeName,
    url: &Url,
    inspect: &serde_json::Value,
    top: usize,
) -> Result<()> {
    let senders = parse_queued_senders(inspect);

    if senders.is_empty() {
        println!("=== {node} — no queued txs ===");
        println!();
        return Ok(());
    }

    let total_queued: usize = senders.iter().map(|s| s.queued_count).sum();
    println!(
        "=== {node} — {} queued tx(s) across {} sender(s) ===",
        total_queued,
        senders.len()
    );

    // Fetch `latest` chain nonce for every sender in parallel (one RpcClient per
    // request; mirrors the pattern in `rpc::fetch_mempool_status`).
    let url_owned = url.clone();
    let pairs: Vec<(Address, Url)> = senders
        .iter()
        .map(|s| (s.address, url_owned.clone()))
        .collect();
    let nonces: Vec<(Address, Result<u64>)> =
        util::in_parallel_tuples(&pairs, |addr, url| async move {
            let client = RpcClient::new(url, TXPOOL_LIGHT_TIMEOUT);
            let res = client
                .get_transaction_count_at(&format_address(addr), "latest")
                .await;
            (addr, res)
        })
        .await;

    #[derive(Clone)]
    struct Row {
        sender: Address,
        chain_nonce: Option<u64>,
        first: u64,
        last: u64,
        count: usize,
    }
    let chain_nonces: std::collections::HashMap<Address, Result<u64>> =
        nonces.into_iter().collect();
    let mut rows: Vec<Row> = senders
        .iter()
        .map(|s| Row {
            sender: s.address,
            chain_nonce: chain_nonces
                .get(&s.address)
                .and_then(|r| r.as_ref().ok().copied()),
            first: s.first_queued_nonce,
            last: s.last_queued_nonce,
            count: s.queued_count,
        })
        .collect();

    rows.sort_by(|a, b| {
        let gap_a = a.chain_nonce.map(|n| a.first.saturating_sub(n));
        let gap_b = b.chain_nonce.map(|n| b.first.saturating_sub(n));
        b.count.cmp(&a.count).then(gap_b.cmp(&gap_a))
    });

    println!(
        "{:<44}  {:>11}  {:>12}  {:>12}  {:>5}  {:>6}",
        "sender", "chain_nonce", "first_queued", "last_queued", "gap", "queued"
    );
    for row in rows.iter().take(top) {
        let chain = row
            .chain_nonce
            .map(|n| n.to_string())
            .unwrap_or_else(|| "ERR".to_string());
        let gap = row
            .chain_nonce
            .map(|n| row.first.saturating_sub(n).to_string())
            .unwrap_or_else(|| "?".to_string());
        println!(
            "{:<44}  {:>11}  {:>12}  {:>12}  {:>5}  {:>6}",
            format_address(row.sender),
            chain,
            row.first,
            row.last,
            gap,
            row.count
        );
    }
    if rows.len() > top {
        println!(
            "… {} more sender(s) not shown (use --top to increase)",
            rows.len() - top
        );
    }
    println!();
    Ok(())
}

/// Parse the `queued` map of a `txpool_inspect` response into per-sender summaries.
///
/// Geth-compatible shape:
/// ```json
/// { "queued": { "0xSender": { "42": "0xTo: … wei + …", "43": "…" } } }
/// ```
/// Inner keys are decimal nonce strings; malformed entries are skipped.
fn parse_queued_senders(inspect: &serde_json::Value) -> Vec<QueuedSender> {
    let Some(queued) = inspect.get("queued").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(queued.len());
    for (sender_str, per_nonce) in queued {
        let Ok(address) = Address::from_str(sender_str) else {
            continue;
        };
        let Some(map) = per_nonce.as_object() else {
            continue;
        };
        let nonces: Vec<u64> = map.keys().filter_map(|k| k.parse::<u64>().ok()).collect();
        if nonces.is_empty() {
            continue;
        }
        out.push(QueuedSender {
            address,
            first_queued_nonce: *nonces.iter().min().unwrap(),
            last_queued_nonce: *nonces.iter().max().unwrap(),
            queued_count: nonces.len(),
        });
    }
    out
}

/// Extract `(count, min_nonce, max_nonce)` for `address` from one bucket
/// (`"pending"` or `"queued"`) of a `txpool_inspect` response. Returns
/// `(0, None, None)` if the bucket or sender is missing.
///
/// Address comparison is done on the parsed `Address` (not the raw string), so
/// Geth's checksummed / mixed-case keys don't cause false negatives.
fn extract_sender_bucket(
    inspect: &serde_json::Value,
    bucket: &str,
    address: Address,
) -> (usize, Option<u64>, Option<u64>) {
    let Some(map) = inspect.get(bucket).and_then(|v| v.as_object()) else {
        return (0, None, None);
    };
    for (key, per_nonce) in map {
        let Ok(key_addr) = Address::from_str(key) else {
            continue;
        };
        if key_addr != address {
            continue;
        }
        let Some(inner) = per_nonce.as_object() else {
            return (0, None, None);
        };
        let nonces: Vec<u64> = inner.keys().filter_map(|k| k.parse::<u64>().ok()).collect();
        if nonces.is_empty() {
            return (0, None, None);
        }
        return (
            nonces.len(),
            Some(*nonces.iter().min().unwrap()),
            Some(*nonces.iter().max().unwrap()),
        );
    }
    (0, None, None)
}

/// One node's view of a single sender, used to build the `trace` table.
struct SenderTraceRow {
    node: NodeName,
    chain: Option<u64>,
    pending: Option<u64>,
    pool_pending: usize,
    pool_queued: usize,
    first_queued: Option<u64>,
    last_queued: Option<u64>,
    inspect_err: Option<String>,
}

/// Cross-node trace for a single sender: for each target node, fetch
/// `eth_getTransactionCount(addr, {latest,pending})` and the sender's entry in
/// both `txpool_inspect` buckets, then print a one-row-per-node table.
///
/// All per-node work runs in parallel; errors are surfaced per cell rather than
/// aborting the whole run. When `show_all` is `false` (default), nodes with no
/// pool presence that agree with the majority `chain`/`pending` nonces are
/// collapsed into a summary line to cut noise on large manifests.
async fn print_sender_trace(el_urls: &[(NodeName, Url)], address: Address, show_all: bool) {
    let rows: Vec<SenderTraceRow> =
        util::in_parallel_tuples(el_urls, move |name, url| async move {
            let addr_str = format_address(address);
            let light = RpcClient::new(url.clone(), TXPOOL_LIGHT_TIMEOUT);
            let heavy = RpcClient::new(url.clone(), TXPOOL_HEAVY_TIMEOUT);
            let chain = light
                .get_transaction_count_at(&addr_str, "latest")
                .await
                .ok();
            let pending = light
                .get_transaction_count_at(&addr_str, "pending")
                .await
                .ok();
            match heavy.get_txpool_inspect().await {
                Err(e) => SenderTraceRow {
                    node: name,
                    chain,
                    pending,
                    pool_pending: 0,
                    pool_queued: 0,
                    first_queued: None,
                    last_queued: None,
                    inspect_err: Some(format!("{e:#}")),
                },
                Ok(inspect) => {
                    let (pp, _, _) = extract_sender_bucket(&inspect, "pending", address);
                    let (pq, qmin, qmax) = extract_sender_bucket(&inspect, "queued", address);
                    SenderTraceRow {
                        node: name,
                        chain,
                        pending,
                        pool_pending: pp,
                        pool_queued: pq,
                        first_queued: qmin,
                        last_queued: qmax,
                        inspect_err: None,
                    }
                }
            }
        })
        .await;

    // Pick the majority `chain` / `pending` values across successfully-queried
    // rows so that noise filtering only suppresses "agrees with the pack" rows.
    let majority_chain = mode(rows.iter().filter_map(|r| r.chain));
    let majority_pending = mode(rows.iter().filter_map(|r| r.pending));

    // Visibility rules:
    // - `--all` forces every row.
    // - Pool presence (`pool_pending > 0` or `pool_queued > 0`) always wins.
    // - Nonces disagreeing with the majority always win (sync/propagation signal).
    // - `inspect_err` alone is NOT enough to keep a row visible: external RPC
    //   providers (Blockdaemon, dRPC, QuickNode, …) return -32601 on
    //   `txpool_inspect` because they don't expose the admin namespace. Those
    //   rows carry no actionable pool info, so collapse them when `chain` /
    //   `pending` agree with the pack. They're reported as a count in the
    //   hidden-summary line.
    let (visible, hidden): (Vec<&SenderTraceRow>, Vec<&SenderTraceRow>) =
        rows.iter().partition(|r| {
            show_all
                || r.pool_pending > 0
                || r.pool_queued > 0
                || r.chain != majority_chain
                || r.pending != majority_pending
        });

    let col_w = visible
        .iter()
        .map(|r| r.node.len())
        .max()
        .unwrap_or(12)
        .max(12);

    println!(
        "=== sender {} across {} node(s) ===",
        format_address(address),
        rows.len()
    );
    println!(
        "  chain_nonce   = eth_getTransactionCount(addr, \"latest\")   — mined nonce as this node sees it"
    );
    println!(
        "  pending_nonce = eth_getTransactionCount(addr, \"pending\")  — chain_nonce + this sender's contiguous pending-pool txs"
    );
    println!(
        "  pool_pending / pool_queued = count of this sender's txs in the matching `txpool_inspect` bucket"
    );
    println!("  first_queued / last_queued = min / max queued nonce on this node (— if none)");
    println!(
        "  gap           = first_queued − chain_nonce     (— if no queued txs;  ? if `txpool_inspect` is unsupported)"
    );
    println!();
    println!(
        "{:<col_w$}  {:>11}  {:>13}  {:>12}  {:>11}  {:>12}  {:>11}  {:>5}",
        "node",
        "chain_nonce",
        "pending_nonce",
        "pool_pending",
        "pool_queued",
        "first_queued",
        "last_queued",
        "gap"
    );
    for r in &visible {
        let chain = r
            .chain
            .map(|n| n.to_string())
            .unwrap_or_else(|| "ERR".into());
        let pending = r
            .pending
            .map(|n| n.to_string())
            .unwrap_or_else(|| "ERR".into());
        // When `txpool_inspect` failed (typically "-32601 Method not found" from
        // external providers), the queued bucket is genuinely unknown — render
        // `?` for those columns. `pool_pending`, however, is exactly
        // `pending_nonce − chain_nonce` for any Geth-compatible pool (the
        // pending bucket for a sender is by definition a contiguous run from
        // `chain_nonce`), so we still report it precisely when both RPC nonces
        // are available.
        let (pool_pending_s, pool_queued_s, first_s, last_s, gap_s) = if r.inspect_err.is_some() {
            let pp = match (r.chain, r.pending) {
                (Some(c), Some(p)) => p.saturating_sub(c).to_string(),
                _ => "?".into(),
            };
            (pp, "?".into(), "?".into(), "?".into(), "?".into())
        } else {
            let gap = match (r.first_queued, r.chain) {
                (Some(f), Some(c)) => f.saturating_sub(c).to_string(),
                _ => "—".into(),
            };
            (
                r.pool_pending.to_string(),
                r.pool_queued.to_string(),
                r.first_queued
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into()),
                r.last_queued
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into()),
                gap,
            )
        };
        println!(
            "{:<col_w$}  {:>11}  {:>13}  {:>12}  {:>11}  {:>12}  {:>11}  {:>5}",
            r.node.as_str(),
            chain,
            pending,
            pool_pending_s,
            pool_queued_s,
            first_s,
            last_s,
            gap_s
        );
    }

    if !hidden.is_empty() {
        let empty = hidden.iter().filter(|r| r.inspect_err.is_none()).count();
        let no_support = hidden.len() - empty;
        let mut parts = Vec::new();
        if empty > 0 {
            parts.push(format!("{empty} with empty pool"));
        }
        if no_support > 0 {
            parts.push(format!("{no_support} without txpool_inspect"));
        }
        let chain_s = majority_chain
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into());
        let pending_s = majority_pending
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into());
        println!(
            "… hid {} node(s) ({}) at chain_nonce={}, pending_nonce={}; pass --all to show",
            hidden.len(),
            parts.join(", "),
            chain_s,
            pending_s
        );
    }

    // Per-node error tail is noisy when external RPCs lack `txpool_inspect` and
    // adds nothing actionable. Only print it under `--all`, where the caller is
    // explicitly asking for the full picture.
    if show_all {
        for r in &rows {
            if let Some(e) = &r.inspect_err {
                println!("  ! {node}: txpool_inspect: {e}", node = r.node);
            }
        }
    }
    println!();
}

/// Most-frequent value in an iterator; ties broken by first-seen ordering.
fn mode<T: Eq + std::hash::Hash + Copy>(items: impl Iterator<Item = T>) -> Option<T> {
    let mut counts: HashMap<T, usize> = HashMap::new();
    let mut first_seen: HashMap<T, usize> = HashMap::new();
    for (i, x) in items.enumerate() {
        *counts.entry(x).or_insert(0) += 1;
        first_seen.entry(x).or_insert(i);
    }
    counts
        .into_iter()
        .max_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| first_seen[&b.0].cmp(&first_seen[&a.0]))
        })
        .map(|(t, _)| t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn addr(s: &str) -> Address {
        Address::from_str(s).expect("valid test address")
    }

    #[test]
    fn format_address_is_lowercase_hex() {
        let mixed = addr("0x5cC808D8Ae48E2da52Bcde251A9a4A7Ffb1BA010");
        assert_eq!(
            format_address(mixed),
            "0x5cc808d8ae48e2da52bcde251a9a4a7ffb1ba010"
        );
    }

    #[test]
    fn parse_queued_senders_empty_when_queued_missing_or_not_an_object() {
        assert!(parse_queued_senders(&json!({})).is_empty());
        assert!(parse_queued_senders(&json!({ "queued": [] })).is_empty());
    }

    #[test]
    fn parse_queued_senders_skips_malformed_and_empty_entries() {
        let inspect = json!({
            "queued": {
                "not-an-address": { "1": "x" },
                "0x5cC808D8Ae48E2da52Bcde251A9a4A7Ffb1BA010": {
                    "1230": "a",
                    "not-a-nonce": "b",
                    "1273": "c",
                    "1235": "d"
                },
                "0x0000000000000000000000000000000000000001": {},
                "0x0000000000000000000000000000000000000002": "not-an-object"
            }
        });
        let senders = parse_queued_senders(&inspect);
        assert_eq!(
            senders,
            vec![QueuedSender {
                address: addr("0x5cc808d8ae48e2da52bcde251a9a4a7ffb1ba010"),
                first_queued_nonce: 1230,
                last_queued_nonce: 1273,
                queued_count: 3,
            }]
        );
    }

    #[test]
    fn extract_sender_bucket_matches_mixed_case_keys() {
        let inspect = json!({
            "pending": {
                "0x5cC808D8Ae48E2da52Bcde251A9a4A7Ffb1BA010": {
                    "1227": "pending-tx"
                }
            },
            "queued": {
                "0x5cc808d8ae48e2da52bcde251a9a4a7ffb1ba010": {
                    "1230": "a",
                    "1231": "b"
                }
            }
        });
        let mixed = addr("0x5CC808D8AE48E2DA52BCDE251A9A4A7FFB1BA010");
        assert_eq!(
            extract_sender_bucket(&inspect, "pending", mixed),
            (1, Some(1227), Some(1227))
        );
        assert_eq!(
            extract_sender_bucket(&inspect, "queued", mixed),
            (2, Some(1230), Some(1231))
        );
        assert_eq!(
            extract_sender_bucket(
                &inspect,
                "queued",
                addr("0x0000000000000000000000000000000000000001")
            ),
            (0, None, None)
        );
        assert_eq!(
            extract_sender_bucket(&inspect, "missing", mixed),
            (0, None, None)
        );
    }

    #[test]
    fn extract_sender_bucket_empty_or_malformed_inner_is_zero() {
        let inspect = json!({
            "queued": {
                "0x5cc808d8ae48e2da52bcde251a9a4a7ffb1ba010": {},
                "0x0000000000000000000000000000000000000001": "not-an-object",
                "0x0000000000000000000000000000000000000002": { "not-a-nonce": "x" }
            }
        });
        let sender = addr("0x5cc808d8ae48e2da52bcde251a9a4a7ffb1ba010");
        assert_eq!(
            extract_sender_bucket(&inspect, "queued", sender),
            (0, None, None)
        );
        assert_eq!(
            extract_sender_bucket(
                &inspect,
                "queued",
                addr("0x0000000000000000000000000000000000000001")
            ),
            (0, None, None)
        );
        assert_eq!(
            extract_sender_bucket(
                &inspect,
                "queued",
                addr("0x0000000000000000000000000000000000000002")
            ),
            (0, None, None)
        );
    }

    #[test]
    fn mode_empty_is_none() {
        assert_eq!(mode(std::iter::empty::<u64>()), None);
    }

    #[test]
    fn mode_majority_wins() {
        assert_eq!(mode([1_u64, 2, 2, 3].into_iter()), Some(2));
    }

    #[test]
    fn mode_ties_break_by_first_seen() {
        assert_eq!(mode([1_u64, 2, 2, 1].into_iter()), Some(1));
        assert_eq!(mode([2_u64, 1, 1, 2].into_iter()), Some(2));
    }
}

# arc-node-execution

This is a [Reth][reth]-based execution layer (EL) implementation customized for the Arc Network.

It serves as the execution client that processes transactions, executes smart contracts, and maintains the blockchain state. Communication with the consensus layer (CL) is handled via the [Engine API][engine-api].

## Table of Contents

- [Usage](#usage)
  - [a) Full Node](#a-full-node)
  - [b) Unsafe RPC Node](#b-unsafe-rpc-node)
  - [c) RPC Node (with consensus verification)](#c-rpc-node-with-consensus-verification)
  - [CLI Flags](#cli-flags)
  - [Custom flags](#custom-flags)
  - [Init](#init)
  - [Database Commands](#database-commands)
- [Invalid Transaction List](#invalid-transaction-list)
- [Pending Txs Filter](#pending-txs-filter)
- [Architecture](#architecture)
- [Metrics](#metrics)
- [Development](#development)
  - [Running Without Consensus (Mock Mode)](#running-without-consensus-mock-mode)
- [Further Reading](#further-reading)

## Usage

### a) Full Node

**Minimal example**:

```bash
arc-node-execution node \
  --chain=assets/localdev/genesis.json \
  --http --http.port=8545 \
  --ipcpath=/tmp/reth.ipc \
  --auth-ipc --auth-ipc.path=/tmp/auth.ipc \
  --full
```

The consensus layer reaches the execution layer over these two sockets:
`--ipcpath` serves the standard Ethereum JSON-RPC API, `--auth-ipc.path` the
authenticated Engine API.

**Full example with detailed configuration**:

```bash
arc-node-execution node \
  --chain=assets/localdev/genesis.json \
  --datadir=/var/lib/arc-execution \
  --http --http.addr=0.0.0.0 --http.port=8545 \
  --http.api=eth,net,web3,txpool,trace,debug \
  --http.corsdomain="*" \
  --ws --ws.addr=0.0.0.0 --ws.port=8546 \
  --ipcpath=/tmp/reth.ipc \
  --auth-ipc --auth-ipc.path=/tmp/auth.ipc \
  --metrics=0.0.0.0:9001 \
  --enable-arc-rpc \
  --full
```

### b) Unsafe RPC Node

Use RPC nodes to interact with the Arc network via API. While they don't participate in consensus, they stay fully synced with the latest state.

In this mode, consensus data is not verified. It is essential to only follow and synchronize with a trusted node.

```bash
# Download a minimal snapshot to speed up sync
arc-snapshots download --chain arc-testnet

arc-node-execution node \
  --chain arc-testnet \
  --unsafe-follow \
  --http --http.port=8545 \
  --http.api eth,net,web3,txpool,trace \
  --minimal
```

> **Note:** When running a node in RPC mode (as shown above), you do **not** need to run or download the consensus binary. The execution node will follow the network without participating in consensus.

### c) RPC Node (with consensus verification)

For an RPC node with full consensus verification, run both the execution and consensus
layers together. The `--follow` and `--follow.endpoint` flags are configured on
`arc-node-consensus`, not this binary. See the [Consensus Layer README](../malachite-app/README.md)
for details on setting up a verified full node.

---

#### CLI Flags

Run `arc-node-execution node --help` for this binary's flags and Arc defaults. Arc changes some of the upstream defaults listed in the [Reth CLI reference](https://reth.rs/cli/reth/node/).

```bash
arc-node-execution node --help
```

Two inherited Reth flags control the size of `eth_getLogs` queries:

- `--rpc.max-blocks-per-filter <N>` limits the block range scanned by one filter (default: `100000`).
- `--rpc.max-logs-per-response <N>` limits the number of logs returned by one response (default: `20000`).

These limits apply to a node's own RPC server. The Arc public mainnet RPC currently
rejects `eth_getLogs` ranges above 10,000 blocks with JSON-RPC error `-32600`
(`Query exceeds max block range of 10000`), so applications using the public
gateway should paginate below that limit even though self-hosted nodes default
to 100,000 blocks. Other gateways or reverse proxies may enforce different
stricter limits independently.

#### Custom flags

In addition to standard Reth flags, `arc-node-execution` provides the following custom flags:

| Flag | Default | Environment Variable | Description |
|------|---------|---------------------|-------------|
| `--enable-arc-rpc` | `false` | - | Enable custom ARC RPC namespace (certificates, etc.) |
| `--arc-rpc-upstream-url <URL>` | `http://127.0.0.1:31000` | `ARC_RPC_UPSTREAM_URL` | Base URL of the `arc-node-consensus` REST API that ARC RPC forwards certificate requests to. Only read if `--enable-arc-rpc` is set |
| `--unsafe-follow [URL]` | - | `ARC_UNSAFE_FOLLOW_URL` | Run an RPC node without consensus verification. Auto-configuration without a URL works only on Arc Testnet and localdev. Other supported chains require an explicit URL (e.g., `ws://trusted-node:8546`) |
| `--invalid-tx-list-enable[=<bool>]` | `true` | - | Enable the invalid transaction list feature. Opt out with `--invalid-tx-list-enable=false`. |
| `--invalid-tx-list-cap <CAPACITY>` | `100000` | - | Maximum capacity of the invalid tx list LRU cache. Only read if `--invalid-tx-list-enable` is `true`. |
| `--arc.rpc.max-batch-entries <N>` | `100` | - | Maximum number of entries permitted in a JSON-RPC batch request. Oversized batches are rejected with JSON-RPC error `-32600` before any per-entry handler runs. Must be `>= 1`. |
| `--arc.rpc.max-call-many-calls <N>` | `10` | - | Maximum number of `eth_callMany` calls permitted in one JSON-RPC request. The budget covers every bundle and, in a JSON-RPC batch, every entry, so batching cannot multiply it. Every `eth_callMany` costs at least one, because it opens a database read transaction even when it executes nothing, so at the default a single batch admits at most 10 `eth_callMany` entries. A request above the budget is rejected with JSON-RPC error `-32602` before any call executes; a batch is rejected as a whole, so the verdict does not depend on entry order. Must be `>= 1`. |
| `--arc.rpc.max-call-many-state-overrides <N>` | `100` | - | Maximum number of accounts a single `eth_callMany` request may override. Unlike the call budget this applies to each `eth_callMany` separately, not to a batch total. Applying an override reads each account from state, adding the same cold reads that make the calls expensive on an archive node. Requests above it are rejected with JSON-RPC error `-32602` before any call executes. Must be `>= 1`. |
| `--arc.rpc.max-trace-bytes <BYTES>` | `67108864` (64 MiB) | - | Maximum calldata bytes an RPC tracer may record while tracing one transaction. Tracers copy the calldata of every call a transaction makes, including internal calls, so this bounds their memory per transaction. Applies to every RPC that executes with an inspector (`debug_trace*`, `trace_*`, `ots_*`, `eth_createAccessList`). A transaction past the limit fails with `trace byte limit of <BYTES> exceeded` instead of returning a partial trace. Block execution is unaffected. Must be `>= 1`. |
| `--arc.builder.deadline <MS>` | Reth `builder.deadline` | `ARC_BUILDER_DEADLINE_MS` | Maximum transaction-selection duration in milliseconds. Overrides the equivalent Reth builder setting. |
| `--arc.builder.wait-for-payload <BOOL>` | `true` | `ARC_BUILDER_WAIT_FOR_PAYLOAD` | Wait for in-flight payload building when `engine_getPayload` arrives early instead of racing an empty block. |
| `--full` | - | - | Full-node pruning preset. Fully prunes sender recovery; keeps the last 237,600 blocks for all other segments. Also sets `--prune.block-interval=128`. Mutually exclusive with `--minimal`. |
| `--minimal` | - | - | Minimal-storage pruning preset. Fully prunes sender recovery; keeps transaction lookup for 64 blocks, receipts for 64 blocks, and account/storage history and block bodies for 10,064 blocks. Also sets `--prune.block-interval=128`. Mutually exclusive with `--full`. |
| `--arc.expose-pending-txs` | `false` | - | Expose pending-tx RPCs. By default pending-tx subscriptions, filters, pending-block queries, and pool-only `eth_getTransactionBySenderAndNonce` results are hidden — set this on trusted / internal nodes where exposing pending state is intentional. |
| `--public-api` | `false` | - | Convenience flag for externally-exposed RPC nodes. Forces pending-tx hiding and warns if `--http.api` / `--ws.api` expose namespaces outside `{eth, net, web3, rpc}`. Conflicts with `--arc.expose-pending-txs`. |
| `--arc.rpc.allow-unprotected-txs` | `false` | - | Accept pre-EIP-155 transactions through raw transaction submission RPC methods. |
| `--arc.tx.relays <URLS>` | - | `ARC_TX_RELAYS` | Ordered comma-separated relay URLs for transaction failover. Conflicts with `--rpc.forwarder`. |
| `--arc.tx.relays.timeout <DURATION>` | `10s` | `ARC_TX_RELAYS_TIMEOUT` | Timeout for each transaction relay attempt. Accepts a duration or a number of seconds. |
| `--consensus-ipcpath <PATH>` | - | - | IPC path of a second RPC server reserved for `arc-node-consensus`. It runs its own `eth` API instance, with its own blocking-IO permits and state cache sized by `--rpc.max-blocking-io-requests` and `--rpc-cache.*`, and serves only `eth_chainId`, `eth_getBlockByNumber`, and `eth_call`. Point the consensus `--eth-socket` at this path. Must differ from `--ipcpath` and `--auth-ipc.path`. When unset, consensus uses `--ipcpath`. |
| `--txpool.rebroadcast-interval <SECONDS>` | `60` | - | Interval in seconds between transaction rebroadcast attempts. Set to `0` to disable. |
| `--pprof.addr <ADDR>` | `0.0.0.0:6061` | - | Address for the pprof HTTP server. |
| `--pprof.heap-prof` | `false` | - | Enable heap profiling when the binary is built with the `pprof` feature. |

See [Transaction Forwarding](../../docs/tx-forwarding.md) for relay ordering, timeout, and failure behavior.

**Examples:**

Enable ARC RPC namespace:

```bash
arc-node-execution node \
  --enable-arc-rpc \
  --arc-rpc-upstream-url http://localhost:31000 \
  --chain genesis.json
```

Override the invalid transaction list capacity (the feature is enabled by default):

```bash
arc-node-execution node \
  --invalid-tx-list-cap 50000 \
  --chain genesis.json
```

Disable the invalid transaction list:

```bash
arc-node-execution node \
  --invalid-tx-list-enable=false \
  --chain genesis.json
```

Tighten the JSON-RPC batch entry cap:

```bash
arc-node-execution node \
  --arc.rpc.max-batch-entries 25 \
  --chain genesis.json
```

Tighten the `eth_callMany` call cap:

```bash
arc-node-execution node \
  --arc.rpc.max-call-many-calls 5 \
  --chain genesis.json
```

Reth runs the calls of one `eth_callMany` request sequentially, in a single blocking task that holds one database read transaction and one blocking-IO permit. That permit is the same permit `eth_call` takes, and one permit covers every call in the request. This cap governs how long one request can hold the permit and the read transaction; raising it lengthens that window, so raise it only on a node serving trusted tooling.

The cap bounds the number of calls per request, not the cost of each one and not how
many requests arrive at once.
A caller sending many small `eth_callMany` requests runs at most
`--rpc.max-blocking-io-requests` of them at once (default 64), because each request holds one blocking-IO permit.
Further requests wait for a permit.
This call cap does not limit that concurrency.
`--rpc.gascap` bounds the gas of each call, including a call that omits `gas`: a
non-zero `gasPrice` can lower that call's gas to what its balance pays for, but
neither a balance override nor `blockOverride.gasLimit` raises it above the cap.
Use `reth_arc_rpc_call_many_rejected_total`, labelled by reason, to tune either limit.

### Init

Initialize the database from a genesis file:

```bash
arc-node-execution init --chain=assets/localdev/genesis.json
```

This creates the genesis block and initializes the state database.

### Database Commands

The `db` command provides database maintenance and debugging utilities.

For available database operations, run:
```bash
arc-node-execution db --help
```

## Invalid Transaction List

The node includes an in-memory invalid transaction list (LRU) used to proactively reject known-bad transaction hashes and to add all currently pending transactions to the list in the event the payload builder panics. Enabled by default; opt out with `--invalid-tx-list-enable=false`.

**Configuration:**

Use the `--invalid-tx-list-enable` and `--invalid-tx-list-cap` flags (see Custom flags section above).

**Behavior when enabled (default):**
- On payload builder panic, all pending transactions are added to the invalid tx list and removed from the mempool — resubmit them after investigating the panic
- O(1) hash membership check during transaction validation
- Metrics exposed: `reth_arc_invalid_tx_list_size`, `reth_arc_invalid_tx_list_hits_total`, `reth_arc_invalid_tx_list_inserts_total`, `reth_arc_invalid_tx_list_batch_inserts_total`

**Behavior when disabled (`--invalid-tx-list-enable=false`):**
- No invalid tx list is created
- No metrics are exposed
- No hash quarantine: transactions are not rejected by hash during validation
- On payload builder panic (or an unprocessable transaction), the pending/offending transactions are still removed from the mempool — only the hash quarantine and metrics are skipped

**Example:**
```bash
arc-node-execution node \
  --chain genesis.json \
  --invalid-tx-list-cap 10000
```

**Operational Notes:**
- Setting `--invalid-tx-list-cap 0` keeps the invalid tx list logically enabled (metrics + panic handling) but stores no hashes

## Pending Txs Filter

By default, the node hides pending-tx RPCs. Pass `--arc.expose-pending-txs`
to disable the filter on trusted / internal nodes. External / public-facing
nodes should instead use `--public-api`, which also narrows the advised
RPC surface.

**When the filter is enabled (default, or enforced by `--public-api`):**

| Method or call | Behavior |
|----------------|----------|
| `eth_subscribe("newPendingTransactions")` | Error -32001 |
| `eth_newPendingTransactionFilter` | Error -32001 |
| `eth_pendingTransactions` | Error -32001 |
| `eth_getBlockByNumber("pending")` | Returns `null` (success) |
| `eth_getBlockReceipts`, `eth_getBlockAccessList`, `eth_getBlockAccessListRaw`, `eth_getBlockTransactionCountByNumber`, `eth_getTransactionByBlockNumberAndIndex`, `eth_getRawTransactionByBlockNumberAndIndex`, `eth_getUncleCountByBlockNumber`, `eth_getUncleByBlockNumberAndIndex`, `eth_getBlockAccessListByBlockNumber`, `eth_getHeaderByNumber` with the `pending` block tag | Returns `null` (success). For `eth_getBlockReceipts`, `eth_getBlockAccessList`, and `eth_getBlockAccessListRaw`, this also applies to `{"blockNumber":"pending"}`. |
| `eth_getTransactionBySenderAndNonce` | Mined txs returned; pool-only answers return `null` (success) |

**When the filter is disabled (`--arc.expose-pending-txs`):**

These methods bypass the middleware. Pending-block queries additionally depend on `--rpc.pending-block` (Arc default: `none`); to actually receive pending-block data, set `--rpc.pending-block=full` alongside `--arc.expose-pending-txs`.

## Architecture

The execution layer is built on top of [Reth][reth], extending it with Arc-specific functionality:

- **Custom Precompiles** - Native implementations for Arc-specific operations (native coin control,
  post-quantum signatures, system accounting).
- **Custom EVM Configuration** - Specialized gas calculations and execution logic
- **Transaction Pool Enhancements** - Custom validation
- **Block Executor** - Optimized block execution with Arc-specific features

For architectural details, see the [Architecture Guide](../../docs/ARCHITECTURE.md).

## Metrics

The execution layer exposes Prometheus metrics on the configured metrics endpoint (e.g., `http://localhost:9001/metrics`).

Key metric prefixes:
- `reth_*` - Metrics emitted by this Reth-based execution binary
- `reth_arc_*` - Arc-specific execution metrics

Arc-specific execution metrics:

| Metric | Type | Description |
|--------|------|-------------|
| `reth_arc_node_version_info` | Gauge | Node version information, labeled by `version` and `git_commit`. |
| `reth_arc_payload_stage_duration_seconds` | Summary | Payload build stage duration, labeled by `stage`. |
| `reth_arc_payload_total_duration_seconds` | Summary | Total payload build duration. |
| `reth_arc_payload_build_outcome_total` | Counter | Payload build outcome count, labeled by `outcome` (`better`, `aborted`, `cancelled`, `failed`). |
| `reth_arc_payload_state_root_source_total` | Counter | Payload state root source count, labeled by `source` (`sparse_trie`, `sync`). |
| `reth_arc_rpc_call_many_rejected_total` | Counter | Requests rejected by the `eth_callMany` guard, labeled by `reason` (`call_count`, `state_overrides`, `unreadable_params`). |
| `reth_arc_tx_blocklist_rejection_total` | Counter | Transactions rejected during mempool validation because a transaction address is blocklisted. |
| `reth_arc_tx_denylist_rejection_total` | Counter | Transactions rejected during mempool validation because a transaction address is denylisted. |
| `reth_arc_tx_relay_failovers_total` | Counter | Upstream attempts that fail and trigger failover, including the last upstream in a pass. |
| `reth_arc_tx_relay_exhausted_total` | Counter | Full relay passes in which no upstream answered. |
| `reth_arc_invalid_tx_list_size` | Gauge | Current number of transaction hashes in the invalid transaction list. |
| `reth_arc_invalid_tx_list_hits_total` | Counter | Transactions rejected because their hash is in the invalid transaction list. |
| `reth_arc_invalid_tx_list_inserts_total` | Counter | Transaction hashes inserted into the invalid transaction list. |
| `reth_arc_invalid_tx_list_batch_inserts_total` | Counter | Batch insert operations into the invalid transaction list. |

## Development

### Running Without Consensus (Mock Mode)

For execution-layer-only development and testing:

```bash
./scripts/localdev.mjs start
```

This runs the execution layer with a mock consensus layer for rapid iteration.

## Further Reading

- [Main README](../../README.md) - Getting started and development workflow
- [Architecture Guide](../../docs/ARCHITECTURE.md) - System design and component interactions
- [Consensus Layer README](../malachite-app/README.md) - Consensus layer documentation
- [Reth Book][reth-book] - Upstream Reth documentation

[reth]: https://github.com/paradigmxyz/reth
[reth-book]: https://paradigmxyz.github.io/reth/
[engine-api]: https://github.com/ethereum/execution-apis/blob/main/src/engine/README.md

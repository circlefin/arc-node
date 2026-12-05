# arc-node-consensus

This is a [Malachite][malachite] application that uses a channels-based API, developed for the Arc network.

It serves as a shim layer (proxy) between the execution client (EL), such as [reth][reth], and the consensus client (CL), Malachite. Communication with the EL is handled via the [Engine API][engine-api].

## Table of Contents

- [Usage](#usage)
  - [Init](#init)
  - [Start](#start)
    - [Validator](#a-validator)
    - [Full node](#b-full-node)
    - [Follow mode (RPC sync)](#c-follow-mode-rpc-sync)
  - [Execution layer connection](#execution-layer-connection)
  - [Optional Flags](#optional-flags)
  - [Remote Signing](#remote-signing)
  - [Download](#download)
  - [Key](#key)
  - [DB](#db)
    - [Migrate (Upgrade)](#migrate-upgrade)
    - [Compact](#compact)
- [Environment Variables](#environment-variables)
- [REST API](#rest-api)
  - [API Versioning](#api-versioning)
  - [Available Endpoints](#available-endpoints)
  - [Example API Usage](#example-api-usage)
  - [Height Ranges](#height-ranges)
  - [Response Compression](#response-compression)
  - [Deprecation Policy](#deprecation-policy)
- [Server Limits](#server-limits)
- [Metrics](#metrics)

## Usage

### Init

```bash
arc-node-consensus init --home=~/.arc/consensus
```

Generates the private validator key file in `~/.arc/consensus/config/priv_validator_key.json`.

Use `--overwrite` to regenerate the key if it already exists:

```bash
arc-node-consensus init --home=~/.arc/consensus --overwrite
```

> The private validator key file contains the private key for the libp2p network identity.
>
> Moreover, when `--signing.remote` is disabled, this private key is also used for signing consensus messages and therefore constitutes the consensus identity from which the validator's address is derived.

### Start

#### a) Validator

A validator is a node that participates in consensus, proposes and votes on blocks, and is responsible for finalizing the blockchain.


**Minimal example**:

```bash
arc-node-consensus start \
   --home=~/.arc/consensus \
   --moniker=validator-1 \
   --validator \
   --suggested-fee-recipient=0xYourAddressHere \
   --eth-socket=/tmp/reth.ipc \
   --execution-socket=/tmp/auth.ipc \
   --minimal
```

**Full example**:

```bash
arc-node-consensus start \
   --home=~/.arc/consensus \
   --moniker=validator-1 \
   --validator \
   --suggested-fee-recipient=0xYourAddressHere \
   --p2p.addr=/ip4/172.19.0.5/tcp/27000 \
   --p2p.persistent-peers=/ip4/172.19.0.6/tcp/27000/p2p/12D3KooW...,/ip4/172.19.0.7/tcp/27000/p2p/12D3KooW... \
   --metrics=172.19.0.5:29000 \
   --rpc.addr=127.0.0.1:31000 \
   --eth-socket=/tmp/reth.ipc \
   --execution-socket=/tmp/auth.ipc \
   --minimal
```

#### b) Full node

A full node participates in block and transaction propagation, verifies consensus rules, but does **not** propose or vote on blocks. It keeps up with consensus and validates all blocks/txs, ensuring a full copy of network state, but doesn't require a validator private key.

```bash
arc-node-consensus start \
   --home=~/.arc/consensus \
   --moniker=full-1 \
   --eth-socket=/tmp/reth.ipc \
   --execution-socket=/tmp/auth.ipc \
   --full
```

To run as a sync-only node that does not subscribe to consensus gossip topics, pass `--no-consensus`.

#### c) Follow mode (RPC sync)

Follow mode syncs blocks from trusted RPC endpoints instead of participating in P2P consensus. The node fetches blocks via HTTP, verifies commit certificates, and applies them locally. This is useful for read-only nodes that sync from validators without joining the P2P network.

Follow mode implies `--no-consensus` automatically.

```bash
arc-node-consensus start \
   --home=~/.arc/consensus \
   --moniker=follower-1 \
   --eth-socket=/tmp/reth.ipc \
   --execution-socket=/tmp/auth.ipc \
   --follow \
   --follow.endpoint http://validator1:8545 \
   --follow.endpoint http://validator2:8545 \
   --full
```

Multiple `--follow.endpoint` flags can be provided for redundancy. The endpoint format supports an optional WebSocket override for streaming:

```
http://validator1:8545,ws=8546
https://example.com,wss=ws.example.com:1212
```

See [Running an Arc Node: Sync tuning](../../docs/running-an-arc-node.md#sync-tuning) for endpoint selection and sync tuning.

#### Execution layer connection

- `--eth-socket <PATH>` - Use the execution layer's `--ipcpath`. If you set `--consensus-ipcpath` on the execution layer, use that path for dedicated consensus request slots.
- `--execution-socket <PATH>` - Use the execution layer's `--auth-ipc.path` and enable `--auth-ipc` on the execution layer. Pass both socket flags together. The consensus layer connects to the execution layer only over IPC, with no HTTP or JWT option.

#### Optional Flags

- `--moniker` - Human-readable name for this node (if not provided, a random moniker like "brave-validator-742" will be generated)
- `--p2p.addr` - P2P listen multiaddr (default: `/ip4/0.0.0.0/tcp/27000`). Example: `/ip4/172.19.0.5/tcp/27000` or `/ip4/127.0.0.1/udp/27000/quic-v1`

- `--p2p.persistent-peers` - Comma-separated list of persistent peer multiaddrs. Each address must include the peer ID, for example `/ip4/172.19.0.6/tcp/27000/p2p/12D3KooW...`. The node does not start if an address has no `/p2p/<peer_id>`.
- `--p2p.persistent-peers-only` - Only allow connections to/from persistent peers (default: false). Useful for sentry node setups where a validator should only communicate with known trusted peers.
- `--validator` - Run as a validator: load the consensus signing key, sign the validator proof, and advertise a validator identity. Without this flag the node runs as a full node (no signing, ephemeral consensus key). Mutually exclusive with `--no-consensus` and `--follow`. Requires `--suggested-fee-recipient`.
- `--no-consensus` - Run as a sync-only node that does not subscribe to consensus gossip topics. Mutually exclusive with `--validator`.
- `--discovery` - Enable peer discovery (default: false)
- `--discovery.num-outbound-peers` - Number of outbound peers (default: 20)
- `--discovery.num-inbound-peers` - Number of inbound peers (default: 20)
- `--value-sync` - Enable value sync (default: true)
- `--metrics` - Enable metrics and set listen address (e.g., "0.0.0.0:29000")
- `--telemetry` - Opt in to call-home telemetry. It is off by default and only takes effect on a node started with `--validator`. See the [telemetry README](src/telemetry/README.md) for what it sends and the tuning flags.
- `--rpc.addr` - Enable RPC and set listen address (e.g., "127.0.0.1:31000")
- `--rpc.admin` - Enable the admin RPC routes (state-mutating persistent-peer add/remove). Disabled by default. These routes have no authentication, so they stay unreachable unless explicitly enabled, and **should only be exposed on an internal, trusted interface**.
- `--full` - Arc full-node pruning preset; sets `--prune.certificates.distance 237600`; mutually exclusive with `--minimal` and the individual `--prune.certificates.*` flags
- `--minimal` - Arc minimal-storage pruning preset; sets `--prune.certificates.distance 237600`; mutually exclusive with `--full` and the individual `--prune.certificates.*` flags
- `--prune.certificates.distance` - Keep certificates from (current height - N) through the current height, inclusive (N + 1 heights when the chain is long enough; default: 0, disabled/archive node); mutually exclusive with `--prune.certificates.before` and `--full/--minimal` presets
- `--prune.certificates.before` - Prune all certificates below this height once the node's committed height passes it (default: 0, disabled). A value above the current height prunes nothing yet. Mutually exclusive with `--prune.certificates.distance` and `--full/--minimal` presets
- `--log-level` - Log level: "trace", "debug", "info", "warn", "error" (default: "info")
- `--log-format` - Log format: "plaintext" or "json" (default: "plaintext")
- `--pprof.addr` - Profiling server bind address (default: "0.0.0.0:6060")
- `--suggested-fee-recipient <ADDRESS>` - 20-byte address to receive tips and rewards. Required when `--validator` is set.
- `--follow` - Enable RPC sync mode. The node fetches blocks from trusted RPC endpoints instead of participating in consensus. Without `--follow.endpoint`, the node uses a built-in endpoint on Arc Testnet and localdev. Other chains, including Arc Mainnet, require `--follow.endpoint`.
- `--follow.endpoint <ENDPOINT>` - RPC endpoint to fetch blocks from in sync mode. Can be repeated. Format: `http://host:port[,ws=port]` (requires `--follow`)
- `--runtime.flavor` - Tokio runtime flavor: "single-threaded" or "multi-threaded" (default: "multi-threaded")
- `--runtime.worker-threads <COUNT>` - Number of worker threads for the multi-threaded runtime (default: number of CPU cores; ignored with single-threaded)
- `--private-key <PATH>` - Path to private validator key file. Used for P2P identity and (when not using `--signing.remote`) consensus signing. Default: `{home}/config/priv_validator_key.json`
- `--db.skip-upgrade` - Don't convert existing database records to a newer format on startup. The database version is still checked, so a database written by a newer version is still refused, and the node may still update the version number, after which older versions refuse the database
- `--signing.remote` - Use remote signing with specified endpoint URL (if not provided, uses local signing). Requires `--validator`.
- `--signing.expected-public-key <PUBLIC_KEY>` - Optional expected 32-byte Ed25519 public key for the remote signer. When set, the node does not start consensus if the signer returns a different identity; the process stays alive until SIGTERM (requires `--signing.remote`).
- `--signing.tls-cert-path` - Path to TLS certificate file for remote signing; auto-enables TLS (requires `--signing.remote`)
- `--signing.allow-insecure-http` - Allow plaintext HTTP to a non-loopback remote signer. Use it only on a private, trusted network (requires `--signing.remote`)
- `--signing.protocol-version <VERSION>` - Which `arc.signer` service version to sign against: `v1` or `v2`. `v2` opts into equivocation watermarking and requires a signer that serves `arc.signer.v2`; the node refuses to validate if it does not (requires `--signing.remote`; default: `v1`)
- `--signing.replica-name <NAME>` - Stable name that identifies this node to a v2 signer:
  1 to 255 printable ASCII characters, no spaces (required with `--signing.protocol-version=v2`)

#### Remote Signing

For validator nodes that use a remote signing service instead of local private keys:

```bash
arc-node-consensus start \
   --home=~/.arc/consensus \
   --moniker=validator-1 \
   --validator \
   --suggested-fee-recipient=0xYourAddressHere \
   --eth-socket=/tmp/reth.ipc \
   --execution-socket=/tmp/auth.ipc \
   --minimal \
   --signing.remote=https://validator-signer-proxy:10340 \
   --signing.expected-public-key=0xYourReviewedRemoteSignerPublicKey \
   --signing.tls-cert-path=/path/to/ca_cert.pem
```

Plaintext HTTP is accepted for `localhost` and loopback IP addresses. Other
endpoints must use TLS, unless you also pass `--signing.allow-insecure-http`.
With this flag, signing traffic is not encrypted, and the node logs a warning
at startup. Use the flag only when the network path to the signer is private
and trusted.

The node always rejects an unspecified address (`0.0.0.0`, or `[::]` for IPv6)
as the signer endpoint, also with `--signing.allow-insecure-http`. Use the
address of the signer, for example `127.0.0.1`.

Set `--signing.expected-public-key` to the public key of the validator. The node does this check
one time, at startup. It gets the public key that the signer reports and compares it with the flag
value. If the two keys are different, the node does not start consensus. The process stays alive, so
a supervisor does not restart it. The node does not compare the signatures that the signer returns
with this key. Without the flag, the node uses the public key that the signer reports.

When `--signing.tls-cert-path` is set, an `http://` `--signing.remote` URL is
upgraded to `https://` before the node dials. tonic chooses TLS from the scheme,
so the written URL would otherwise stay on plaintext even though the CA loaded.

The signer service version defaults to `v1`. Add `--signing.protocol-version=v2` to opt into
equivocation watermarking; this requires a signer that serves `arc.signer.v2`, and the
node refuses to validate against one that does not.

Under `v2`, also set `--signing.replica-name`.
The signer records the name as the owner of each watermark and refuses a request
from a different name at a height that name already signed.
Give each node that signs for a validator its own distinct name
and, importantly, keep it across restarts.

Note: a single remote signing attempt times out after 2 seconds, which fits inside the 3-second
propose timeout. A hung or partitioned signer therefore makes the proposer abstain and rotate to
the next round instead of stalling consensus.

### Download

Download a consensus layer snapshot and extract it into the home directory.

The snapshot archive uses bare paths — files are extracted directly into `--home` without any prefix stripping. For example, a `store.db` entry in the archive lands at `~/.arc/consensus/store.db`.

```bash
arc-node-consensus download \
  --home=~/.arc/consensus \
  --url <cl-snapshot-url>
```

If `--url` is omitted, the newest storage v2 entry that carries both layers is
selected for `--chain`, regardless of retention. The consensus archive from
that entry is fetched without falling back to the v1 listing.

```bash
# Testnet latest snapshot
arc-node-consensus download \
  --home=~/.arc/consensus \
  --chain arc-testnet
```

With `--force`, the command restores the snapshot even if one is already in place. It downloads and checks the archive first, then resets `--home` and extracts the new `store.db`. The reset deletes `store.db`, the snapshot marker, and everything under `config/` and `wal/` except `config/priv_validator_key.json` and `wal/consensus.wal`; other files in the home are left alone. A key passed to `arc-node-consensus start --private-key` and stored under `config/` is deleted, so back it up first. See [restore behavior](../snapshots/README.md#restore-behavior) for the full rules.

> For a node restore, use the `arc-snapshots` tool. Its minimal and full
> profiles restore execution only; archive restores the storage v2 execution
> manifest and consensus archive from one listing entry. See
> [`crates/snapshots/README.md`](../snapshots/README.md).
>
> A consensus snapshot is optional for a pruning node started with `--full`,
> `--minimal`, or `--prune.certificates.*`. An execution-only restore leaves no
> `store.db`; the CL boots with an empty store, adopts the execution tip, and
> resumes consensus from there. An archive node still requires the consensus
> snapshot.

### Key

Display the public key and address derived from the private validator key:

```bash
arc-node-consensus key --home=~/.arc/consensus
```

Optionally pass a key file path directly:

```bash
arc-node-consensus key /path/to/priv_validator_key.json
```

### DB

The `db` command provides database maintenance operations for the consensus layer database.

#### Migrate (Upgrade)

Migrate the database schema to the latest version (also available as `db upgrade`). This is useful when upgrading to a new version of the software that includes database schema changes.

Normally, database migrations are applied automatically each time the node starts. Running this command manually is only necessary if the automatic migration fails during startup.

```bash
arc-node-consensus db migrate --home=~/.arc/consensus
```

Use `--dry-run` to check what migrations would be applied without executing them:

```bash
arc-node-consensus db migrate --home=~/.arc/consensus --dry-run
```

#### Compact

Compact the database to reclaim disk space. This operation rewrites the database file to remove fragmentation and reclaim space from deleted records.

**Important:** The node must be stopped before running the compact command.

```bash
arc-node-consensus db compact --home=~/.arc/consensus
```

## Environment Variables

The following environment variables can be used to modify behavior:

- `ARC_HALT_AT_BLOCK_HEIGHT` - If set to a non-zero value, the node will not start or keep running at any height greater than or equal to this value, including after a restart. Clear or raise it to resume. Used for automated testing.
- `ARC_SYNC_CATCH_UP_THRESHOLD` (default `2s`) - The node reports catching up in `/ready` and `/status` once the last decided block reaches this age.
- `ARC_SYNC_BATCH_SIZE` (default `5`) - Heights requested per sync request. Lower it to shrink the per-request response; raising it is not unilateral, since a server answers a request longer than its own batch size with an empty response. See [Sync tuning](../../docs/running-an-arc-node.md#sync-tuning).
- `ARC_SYNC_REQUEST_TIMEOUT` (default `10s`) - How long the node waits for a sync request before abandoning it and re-requesting the range. Raise it further when requests still miss the deadline over a very high-latency link.
- `ARC_SYNC_PARALLEL_REQUESTS` (default `5`) - Sync requests in flight at once. Together with the batch size this bounds how many heights the node is fetching at any moment.
- `ARC_SYNC_MAX_CONCURRENT_INBOUND_REQUESTS` (default `4`) - Sync requests from peers that the node serves at once. The node also reads decided values for at most this many requests at the same time.
- `ARC_SYNC_MAX_PENDING_INBOUND_REQUESTS` (default `128`) - Sync requests from peers that wait for a free slot. The node answers requests beyond this limit with an empty response. `0` disables the queue.
- `ARC_SYNC_INBOUND_RATE_LIMIT_WINDOW` (default `10s`) - Window over which the node counts sync requests from each peer.
- `ARC_SYNC_MAX_INBOUND_REQUESTS_PER_WINDOW` (default `1000`) - Sync requests the node accepts from one peer in each window. The node answers further requests with an empty response.
- `ARC_REMOTE_SIGNING_TIMEOUT` (default `2s`) - Timeout for one remote signing request.

## REST API

The consensus layer exposes a REST API for monitoring and querying consensus state when `--rpc.addr` is set (e.g., `--rpc.addr=127.0.0.1:31000`).

The machine-readable [OpenAPI 3.1 description](src/rpc/openapi/openapi.json) documents every route, request, and response.

To render it as browsable HTML, use Node.js (`npx`) to run this command from the repository root, then open `/tmp/arc-cl-api.html` in a browser:

```bash
npx @redocly/cli build-docs crates/malachite-app/src/rpc/openapi/openapi.json -o /tmp/arc-cl-api.html
```

The read-only endpoints below are always available when the RPC server is enabled. The state-mutating admin routes (`POST`/`DELETE /persistent-peers`) are gated behind `--rpc.admin` and disabled by default: they are not served and not listed in the API index unless that flag is set. They have no authentication, so **only enable them on an internal, trusted interface**.

### API Versioning

The REST API uses **header-based versioning** with custom Accept headers:

```bash
Accept: application/vnd.arc.v{N}+json
```

**Default Version:** `v1`

The server supports v1 and v2. v2 changes only `GET /misbehavior-evidence`; see the [misbehavior evidence documentation](../../docs/misbehavior-evidence.md).

#### Making Versioned Requests

**Explicit Version (Recommended):**
```bash
curl -H "Accept: application/vnd.arc.v1+json" http://localhost:31000/status
```

**Backwards Compatible (defaults to v1):**
```bash
curl http://localhost:31000/status
# or
curl -H "Accept: application/json" http://localhost:31000/status
```

**Unsupported Version:**
```bash
curl -H "Accept: application/vnd.arc.v99+json" http://localhost:31000/status
# Returns: 406 Not Acceptable with error details
```

#### Response Headers

After successful version negotiation, responses include a `Content-Type` header indicating the API version used and `Vary: Accept`:

```
Content-Type: application/vnd.arc.v1+json
```

A `406 Not Acceptable` response instead uses `Content-Type: application/json` and includes `Vary: Accept`. A `408 Request Timeout` response has an empty body and no `Content-Type` header.

#### Version Negotiation Rules

1. **Explicit versioned Accept header** → Uses that version if supported, otherwise returns `406 Not Acceptable`
2. **Exact `Accept: application/json` or `Accept: */*`** → Defaults to v1
3. **Missing or empty Accept header** → Defaults to v1
4. **Any other textual Accept value** → Returns `406 Not Acceptable`

#### Available Endpoints

All endpoints support versioning:

- `GET /` - API documentation and versioning info
- `GET /status` - Application status
- `GET /health` - Health check (200 when the consensus event loop is progressing, 503 when it is wedged, 500 when the node has halted)
- `GET /ready` - Readiness probe (200 in sync, 503 catching up, 500 when the node has halted). If block decisions stall, a running node reports catching up once the last decided block's age reaches `ARC_SYNC_CATCH_UP_THRESHOLD`.
- `GET /version` - Version information (git, cargo)
- `GET /consensus-state` - Current consensus state
- `GET /network-state` - Network peer information
- `GET /commit?height=N[&count=C]` - Commit certificate(s) for a height or range
- `GET /misbehavior-evidence?height=N[&count=C]` - Misbehavior evidence for a height or range
- `GET /proposal-monitor?height=N[&count=C]` - Round-0 proposal monitoring data for a height or range
- `GET /invalid-payloads?height=N[&count=C]` - Invalid payloads for a height or range

A node halts, and both probes return 500, after a consensus safety failure or when the execution layer rejects a block that consensus has decided.

The four observability endpoints (`/commit`, `/misbehavior-evidence`,
`/proposal-monitor`, `/invalid-payloads`) accept an optional `count` for range
queries, all answering with the same page object, bounded by the same response
size — see [Height Ranges](#height-ranges).

#### Example API Usage

**Get Status:**
```bash
curl -H "Accept: application/vnd.arc.v1+json" http://localhost:31000/status | jq
```

**Get Commit Certificate:**
```bash
curl -H "Accept: application/vnd.arc.v1+json" \
  "http://localhost:31000/commit?height=100" | jq
```

**Get Health:**
```bash
curl http://localhost:31000/health
```

**Get API Documentation:**
```bash
curl http://localhost:31000/
```

### Height Ranges

The four observability endpoints — `/commit`, `/misbehavior-evidence`,
`/proposal-monitor`, and `/invalid-payloads` — accept an optional `count` query
parameter to fetch a contiguous forward range of heights in one request:

- `count` is the total number of heights **including** `height`. It defaults to
  `1`. `count=1` (or omitting `count`) is identical to the single-height
  behavior and returns a single JSON object.
- `count > 1` returns a page object, identical in shape on all four endpoints,
  covering heights `height, height+1, …, height+count-1`. An explicit `height`
  is required; `count > 1` without `height` is a `400 Bad Request`.
- `count` is capped at **10000**. Requests above the cap are rejected with a
  `400 Bad Request` (see below). The limit is fixed, not configurable. It
  bounds the work a range costs rather than its size: a height with no record
  costs a lookup without spending any of the response budget below, so on the
  sparse tables `count` is what decides how much a request scans.

```json
{
  "items": [ { "height": 100, ... }, { "height": 101, ... } ],
  "next": { "height": 102 }
}
```

- `items` — the per-height objects that endpoint returns for a single height, in
  ascending height order.
- `next` — the first height the page did not cover. **Absent once the range is
  exhausted**; its presence is the only signal that more data exists. Pass it
  back as `height` to continue, with `count` covering the heights still wanted.

#### Response Size

`count` alone does not bound a response: a commit certificate carries one
signature per validator, misbehavior evidence carries one entry per
equivocation, and an invalid-payload record carries a full execution payload.
So every range is also bounded by size, on all four endpoints alike.

A page stops before the row that would take it past **4 MiB**, measured on the
stored rows before they are decoded, and reports that height as `next`. The
limit is fixed, not configurable.

A page always carries **at least one height**. A single row larger than the
whole budget is therefore still served — alone, in a page that exceeds the
limit — so iterating on `next` always advances and always terminates.

The budget counts stored bytes, not the JSON that comes back; base64 signatures
and hex addresses make the serialized response larger.

```bash
# A single height:
curl "http://localhost:31000/commit?height=100" | jq

# 50 contiguous heights (100..=149) under items:
curl "http://localhost:31000/commit?height=100&count=50" | jq
```

#### Range Errors

When a range cannot be fully served, the endpoint returns a structured body
identifying the failing heights, uniform across all four endpoints.
The HTTP status depends on `reason`, as listed in the table below.
For example, a request that exceeds the current head returns `503 Service Unavailable`
with:

```json
{
  "error": "partial range unavailable",
  "requested": { "from": 100, "to": 149 },
  "failed_heights": [147, 148, 149],
  "reason": "above_current_head"
}
```

- `requested` — the inclusive `from..=to` range that was asked for.
- `failed_heights` — the exact heights that could not be served, so a client
  can retry only those. Omitted when empty.
- `reason` — one of the values in the table below.

| `reason` | Status | Meaning |
|----------|--------|---------|
| `above_current_head` | `503 Service Unavailable` | The height is past the latest decided height. Retry later. |
| `pruned` | `400 Bad Request` | The height is below the earliest record still stored. |
| `below_history_floor` | `400 Bad Request` | The height is below the floor this node serves. The record can still be on disk. See [History Floor](#history-floor). |
| `not_recorded` | `400 Bad Request` | Within range but never recorded (proposal monitor only). A permanent gap, not retryable. |
| `internal` | `500 Internal Server Error` | A record is missing or could not be decoded. |
| `over_limit` | `400 Bad Request` | `count` exceeds the 10000 cap. `failed_heights` is omitted because the range is never evaluated; `requested` still carries the bounds. |

Plain argument errors (`count=0`, `count > 1` without `height`, or a range that
overflows `u64`) return a simpler `400 Bad Request` of the form `{"error": "..."}`.

When the store holds no decided heights yet (an empty table — e.g. a freshly
started node), a range request returns `404 Not Found` with a per-endpoint body
(e.g., `{"error": "Certificate not found"}` on `/commit`, and the analogous message on
the other three) rather than the structured range error above.

A page that stops early hides failures beyond where it stopped, because those
heights are never reached. Asking for `100..=1099` when the head is at 150
returns `above_current_head` if the page spans the whole range, but a `200` with
`next` set if the budget stopped it at, say, 140. Continuing from `next` then
surfaces the error. So a successful page does not mean the rest of the
requested range is available.

#### History Floor

A node serves a contiguous range of heights. The bottom of that range is the
history floor, and it is not always the earliest record on disk. A node that
caught up through the execution layer skips a range of heights, and it never
fills them in. The records below the skipped range stay on disk, but the node no
longer serves them, because they are not contiguous with the tip.

`GET /status` reports both bounds: `db_earliest_height` is the earliest record
stored, and `history_min_height` is the floor served.

Two reasons describe heights under the floor. `pruned` means the record is gone.
`below_history_floor` means the node does not serve the height, whether or not
the record is still on disk. Neither is retryable against this node — no later
request returns those heights. Ask a node with a lower `history_min_height`
instead.

A single-height request for a height below the floor returns `404 Not Found`, on
all four observability endpoints. This holds even when the record is on disk, so
both forms of each endpoint answer alike.

A mixed-class range still reports a single `reason`: the class of the lowest
height that failed. `failed_heights` lists every height that could not be
served, including later heights that failed for a different class.

#### Invalid Payloads

An invalid-payload record carries a full execution payload, so
`/invalid-payloads` is the endpoint most likely to page. Walking the cursor:

```bash
curl "http://localhost:31000/invalid-payloads?height=100&count=50" | jq
# next: { "height": 118 } — resume there for the heights still wanted
curl "http://localhost:31000/invalid-payloads?height=118&count=32" | jq
```

A height retains at most **64** invalid-payload records; beyond that further
records at that height are dropped and the earliest are kept. That is a count
cap, not a byte cap, so one height can still exceed the page budget and come
back on its own.

### Response Compression

Responses are compressed when the client opts in via the standard
`Accept-Encoding` header; the server negotiates a codec the client offered and
sets `Content-Encoding` accordingly. The server supports `gzip`, `zstd`, `br`
(brotli), and `deflate`. Clients that send no `Accept-Encoding` receive
uncompressed responses unchanged.

```bash
# curl negotiates and transparently decompresses with --compressed:
curl --compressed "http://localhost:31000/commit?height=100&count=1000" | jq
```

Very small responses (under ~32 bytes, e.g. `/health`) are sent uncompressed
regardless.

### Deprecation Policy

When breaking changes are introduced:

1. A new API version (e.g., v2) will be released
2. The previous version (v1) will remain available with a deprecation notice
3. After a deprecation period, the old version may be removed in a major release
4. Clients will be notified via response headers and documentation

## Server Limits

Both HTTP servers — the REST API (`--rpc.addr`) and the metrics endpoint (`--metrics`) — bound the resources a client can hold.

Per connection, on both servers:

| Limit | Value | Behavior when exceeded |
|-------|-------|------------------------|
| Simultaneously accepted connections | 256 | Further connections stay in the TCP backlog until a slot frees |
| Header read timeout | 5s | The connection is closed |
| Connection lifetime | 30s, plus 15s to close | The next response carries `Connection: close`; a connection still open after the extra 15s is dropped |

The header read timeout also covers the idle gap between requests on a keep-alive connection, so a pooled connection left idle for longer than 5s is closed by the server; clients reconnect on their next request.

The `arc_malachite_app_http_open_connections` gauge reports the connections each server holds; a server whose series sits at the connection limit is saturated.

Per request, on the REST API only:

| Limit | Value | Behavior when exceeded |
|-------|-------|------------------------|
| Request body size | 2 KiB | `413 Payload Too Large` |
| Request processing time | 10s | `408 Request Timeout` |
| Concurrent requests | 100 | Further requests wait rather than being rejected |

These limits are compile-time constants and cannot be tuned at runtime.

## Metrics

See [METRICS.md](./METRICS.md).

The metrics endpoint is subject to the per-connection limits described in [Server Limits](#server-limits).

[malachite]: https://github.com/circlefin/malachite/
[reth]: https://reth.rs/
[engine-api]: https://github.com/ethereum/execution-apis/blob/main/src/engine/README.md

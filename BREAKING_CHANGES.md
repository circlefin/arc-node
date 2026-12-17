# Breaking Changes

Records breaking changes between tagged public releases of [`arc-node`](https://github.com/circlefin/arc-node).

Each bullet is prefixed with a flag identifying the kind of breaking change:

- `[CLI]` -- CLI flag added, renamed, removed, or made required.
- `[Config]` -- default value, environment variable, or manifest field change.
- `[Format]` -- log, metric label, or serialized output format change that breaks parsers.

Entries are split by audience. A change appears under `### For Validators` when validator-mode operation must change; otherwise it appears under `### For Node Operators`. A change requiring both audiences to act appears in both sections (rare).

Compare and release-notes links resolve once the corresponding tag is published at [`circlefin/arc-node`](https://github.com/circlefin/arc-node).

## [Unreleased]

## [v0.9.0]

**Changes:** [v0.8.4...v0.9.0](https://github.com/circlefin/arc-node/compare/v0.8.4...v0.9.0) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.9.0)

*Note: Upgrade to v0.9.0 before the activation time listed below; otherwise, your node will stop following the chain.*

### Hardfork activation

Zero9
| Network | Activation |
| --- | --- |
| Testnet | `1796655600` (2026-12-07 15:00:00 UTC) |
| Mainnet | `1797346800` (2026-12-15 15:00:00 UTC) |

Both layers change their on-disk data on first start, with no resync. The execution layer adds the `BlockAccessLists` and `BlockAccessListBlockNumbers` column families to its RocksDB database, and the consensus database migrates to schema version 3. After that, v0.8.x cannot open either: its execution layer refuses a database with column families it does not know, and its consensus layer refuses schema version 3. If rolling back to v0.8.x is desired, make a local backup of the data prior to the v0.9.0 upgrade, or restore from a v0.8.x snapshot. The data includes the node's private keys, so store the backup as securely as the keys themselves. Upgrade both binaries of a node together: a v0.9.0 execution layer cannot build blocks for a v0.8.x consensus layer.

### For Node Operators

- **[CLI] `arc-node-consensus` connects to the execution layer over IPC only.**
  - Removed: `--eth-rpc-endpoint`, `--execution-endpoint`, `--execution-ws-endpoint`, and `--execution-jwt`. A node started with any of them fails to parse its command line. v0.8.x already printed a deprecation warning for these flags.
  - Pass `--eth-socket <PATH>` and `--execution-socket <PATH>` together; one without the other is rejected. With neither, the node fails at startup with no engine configuration.
  - On `arc-node-execution`, enable IPC with `--ipcpath <PATH>`, `--auth-ipc`, and `--auth-ipc.path <PATH>`, and point `--eth-socket` and `--execution-socket` at those paths. Both processes must share a filesystem. Start the execution layer first, because the consensus layer connects at startup.
  - The published execution image no longer sets `--authrpc.port=8551` or exposes port `8551`.
  - Operators already on IPC are unaffected.
- **[CLI] `arc-node-consensus` removed its persistence backpressure flags.**
  - `--execution-persistence-backpressure` and `--execution-persistence-backpressure-threshold` no longer exist, and a node started with either fails to parse its command line. Remove both.
  - The consensus layer no longer throttles replay or value sync itself. The execution layer throttles Engine API calls once its gap of unwritten blocks reaches `--engine.persistence-backpressure-threshold`, which the `node` subcommand now defaults to `16`.
- **[CLI] `arc-node-consensus` requires a PeerId on every `--p2p.persistent-peers` entry.**
  - Old: `/ip4/172.19.0.21/tcp/27000` was accepted. New: each entry must end with `/p2p/<peer_id>`, for example `/ip4/172.19.0.21/tcp/27000/p2p/12D3KooW...`. A peer-only entry `/p2p/<peer_id>` is still valid.
  - The node does not start with an entry that lacks a PeerId, or with two entries that share a transport address but name different PeerIds.
  - With `--rpc.admin`, `POST /persistent-peers` returns `400` for an address without a PeerId and `409` for an address another persistent peer already uses with a different PeerId.
  - v0.8.x accepts the new form, so you can add PeerIds before upgrading. Operators whose entries already carry a PeerId, or who set no persistent peers, are unaffected.
- **[CLI] `arc-snapshots download` restores only the execution layer for the minimal and full profiles, `--consensus-url` was removed, and `--execution-url` was renamed `--snapshot-url`.**
  - `--el-profile minimal` and `--el-profile full` restore the execution layer only and never download consensus data. `--el-profile archive` restores both layers. The default stays `minimal`.
  - A pruning consensus node started with `--full`, `--minimal`, or a `--prune.certificates.*` flag starts from an empty consensus store and adopts the execution tip. An archive node without a certificate pruning flag still needs both layers, so use `--el-profile archive`.
  - `--consensus-url` was removed, and `--chain` is now always required.
  - `--execution-url` is now `--snapshot-url`, and the old name is not accepted. `--snapshot-url` takes either a snapshot manifest link, whose path ends in `/manifest.json`, or a snapshot server link such as `https://snapshots.arc.network/api`, which restores that server's newest snapshot. A link to any other file, including a `.tar.lz4` execution archive, is rejected when the command line is parsed. For an archive restore, a manifest link must have the form `<server>/download/.../manifest.json`, so the tool can find the matching consensus snapshot in that server's list.
  - If execution data must be restored while the consensus home holds `store.db`, the command stops before changing either layer and asks for `--force`.
  - `--force`, in both `arc-snapshots download` and `arc-node-consensus download`, now also resets the consensus home: it deletes `store.db`, the snapshot marker, the staging directory, and everything under `config/` and `wal/` except `config/priv_validator_key.json` and `wal/consensus.wal`. A custom `--private-key` stored under `config/` is deleted, so back it up first.
- **[Config] `arc-node-execution` no longer keeps pending transactions across a restart.**
  - The `node` subcommand now sets `--txpool.disable-transactions-backup`, so the transaction pool does not write pending transactions to disk on shutdown or reload them on start, and `--txpool.transactions-backup` has no effect.
  - Clients that submitted transactions to a node that restarts must resubmit any that were still pending.
- **[Config] `arc-node-execution --minimal` keeps 10,064 blocks of block bodies instead of 237,600.**
  - Old: `--minimal` kept `237600` blocks of bodies. New: `10064`, the same distance as account and storage history. Other `--minimal` segments and the `--full` preset are unchanged.
  - A minimal node restored from a snapshot never held more than 10,064 blocks of bodies and loses nothing. A minimal node that synced past that distance itself prunes the older bodies on its next start.
  - To keep longer body history, pass `--prune.bodies.distance <BLOCKS>` or use `--full`.
- **[Config] `arc-node-execution` runs at most 64 blocking RPC requests at once.**
  - `--rpc.max-blocking-io-requests`: from `256` to `64`. It limits concurrent `eth_call`, `eth_callMany`, `eth_simulateV1`, and `eth_getLogs` range scans.
  - Requests above the limit wait for a slot; none are rejected.
  - Nodes that serve heavy trusted `eth_call` or `eth_getLogs` traffic can raise it, keeping it below `--rpc.max-connections`. Operators who set the flag are unaffected.
- **[Config] `arc-node-execution` inherits reth 2.8.1 RPC defaults.**
  - `--gpo.ignoreprice`: from `0` to `2` wei. Gas price suggestions ignore transactions that tip less than 2 wei.
  - `--ws.origins` is now checked against the WebSocket `Origin` header. With an explicit origin list, an upgrade from an unlisted origin is refused. Unset, `*`, and clients that send no `Origin` header are unaffected.
  - JavaScript tracers time out after 5 seconds unless the request sets a timeout.
  - `--engine.legacy-state-root` has no effect. Use `--engine.state-root-fallback` to force synchronous state-root computation.
- **[Config] Both binaries exit with code `0` after a SIGTERM shutdown.**
  - Old: both exited with `143`. New: `0` after a completed shutdown.
  - `arc-node-execution` allows up to 20 seconds to write in-memory blocks to disk, plus up to 5 seconds of runtime teardown. Set the container stop grace period, such as Docker `stop_grace_period` or Kubernetes `terminationGracePeriodSeconds`, to at least 25 seconds. A second SIGTERM no longer forces an immediate exit; send SIGKILL instead.
  - `arc-node-consensus` lets the consensus message in flight finish and completes its teardown before it exits. A second SIGTERM still forces an exit with `143`.
  - Supervisors that treat `143` as the normal stop code must also accept `0`.
- **[Config] `arc-node-consensus` value-sync defaults changed.**
  - `ARC_SYNC_MAX_CONCURRENT_INBOUND_REQUESTS`: from `1` to `4` sync requests served at once. The node also runs at most this many block reads for peers at a time, so it uses more CPU and memory when many peers sync from it.
  - `ARC_SYNC_CATCH_UP_THRESHOLD`: from `1.5s` to `2s`. `/ready` and `/status` treat the node as caught up while its last decided block is at most this old.
  - Operators who set these variables are unaffected.
- **[Config] The Docker Compose file requires `ARC_NETWORK`.**
  - Old: `deployments/docker-compose.yml` ran a testnet node. New: it reads the network, `mainnet` or `testnet`, from `ARC_NETWORK`, and builds `--chain` and the RPC endpoints from it. Compose refuses to load the file until `ARC_NETWORK` is set.
  - Testnet operators, including operators using an unmodified compose file from an earlier release: `export ARC_NETWORK=testnet` before running `docker compose` with the new file.
  - Existing binary launch configurations are unaffected. The binary commands in `docs/running-an-arc-node.md` now also read the network from `ARC_NETWORK`, set in `~/.arc_env`.
- **[Format] `arc-node-consensus` height-range queries return `503` for heights above the current head.**
  - Applies to `/commit`, `/misbehavior-evidence`, `/proposal-monitor`, and `/invalid-payloads`.
  - Old: every range failure returned `400`. New: `above_current_head` returns `503` and `internal` returns `500`. `pruned`, `not_recorded`, and `over_limit` stay `400`.
  - The JSON body and `reason` field are unchanged. Clients that continue from `next` past the head, or that match on `400` to detect `above_current_head`, must also accept `503`.
- **[Format] `arc_malachite_app_height_restart_count` was replaced by the gauge `arc_malachite_app_finalization_rejected`.**
  - Old: a counter of height restarts. `arc-node-consensus` re-ran a decided height when making its block canonical failed.
  - New: a gauge that reads `1` once the execution layer rejects an already-decided block, and stays set for the life of the process. The node then stays up without progressing until SIGTERM, and `/health` fails. A restart replays the block and halts again, so this state needs operator recovery.
  - An execution layer that is behind or unreachable still makes the node exit, and a restart repairs it.
  - Dashboards and alerts on the removed counter go no-data. Alert on the gauge value, not on a rate.
- **[Format] Some consensus and execution log messages changed.**
  - `arc-node-consensus`, for a block that breaks a binding rule:
    - `Payload block number or parent hash does not match this height` is now `Payload failed a binding rule`.
    - `Undecided block is not bound to its place in the chain; keeping it invalid` is now `Undecided block breaks a binding rule; keeping it invalid`.
    - `Chain anomaly: previously built block is not bound to its place in the chain; halting` is now `Chain anomaly: previously built block breaks a binding rule; halting`, and the halt reason changes the same way.
    - `Engine returned a payload built on another block` is now `Engine returned a payload that breaks a binding rule`.
    - The `reason` field is unchanged.
  - `arc-node-execution`: `transaction rejected due to denylisted address` is now `transaction not selected due to denylisted address`. The level, fields, and `reth_arc_tx_denylist_rejection_total` are unchanged.
  - Update log alerts and filters that match the old text.
- **[Format] `eth_simulateV1` returns a reverted call's revert data in `error.data`, not `returnData`.**
  - Old: a reverted call returned its revert data in `returnData`, and its `error` object had no `data` field.
  - New: `returnData` is `0x` and `error.data` holds the revert data. A revert without data returns `error.data: "0x"`. `error.code` (`3`) and `error.message` are unchanged.
  - Clients that decode a revert reason or custom error from `returnData` must read `error.data` instead. Client libraries that build errors from these fields can report a different error type or message for the same revert.
  - The change comes with the reth 2.8.1 upgrade.
- **[Format] `eth_simulateV1` returns empty filler blocks when a block number skips ahead.**
  - Old: a block whose `blockOverrides.number` skipped ahead of the previous block was returned on its own.
  - New: the response includes an empty block for each skipped number. A request for one block at parent `+ k` returns `k` blocks, with the requested block last.
  - Filler blocks count toward `--rpc.max-simulate-blocks` (default `256`). A request whose highest block number is more than that many blocks above its parent now fails with `-38026` `too many blocks`. Old: only the requested blocks counted.
  - Clients that read the response by position, such as the first block, must match blocks by `number` instead.

### For Validators

- **[CLI] `arc-node-consensus` rejects an insecure `--signing.remote` endpoint.**
  - Old: any `http://` endpoint was accepted. New: plaintext `http://` is accepted only to `localhost` or a loopback IP. Otherwise use TLS with `--signing.tls-cert-path`, or set the new `--signing.allow-insecure-http` when the network path to the signer is private and trusted.
  - `http://0.0.0.0:...` and `http://[::]:...` are rejected even with `--signing.allow-insecure-http`. Use the signer's address, for example `127.0.0.1`.
  - Validators with local signing, TLS, or a loopback endpoint are unaffected.
  - v0.8.x does not accept `--signing.allow-insecure-http`; remove it before rolling back.
- **[Config] `arc-node-consensus` remote signing requests time out after 2 seconds.**
  - `ARC_REMOTE_SIGNING_TIMEOUT`: from `30s` to `2s`. It bounds one signing call to the remote signer.
  - Only validators using `--signing.remote` are affected. Validators that set `ARC_REMOTE_SIGNING_TIMEOUT` keep their value.
  - A validator that cannot sign its proposal now skips that proposer turn instead of shutting down.
  - A transient signer error at startup now makes the process exit non-zero instead of waiting, so run the node under a supervisor with a restart policy. A permanent error still logs `Manual intervention required` and waits for SIGTERM.
  - The new `arc_remote_signer_signer_healthy` gauge reports whether the last signer request succeeded. Alert when it stays at `0`.

## [v0.8.4]

**Changes:** [v0.8.3...v0.8.4](https://github.com/circlefin/arc-node/compare/v0.8.3...v0.8.4) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.4)

No breaking changes in this release.

## [v0.8.3]

**Changes:** [v0.8.2...v0.8.3](https://github.com/circlefin/arc-node/compare/v0.8.2...v0.8.3) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.3)

No breaking changes in this release.

## [v0.8.2]

**Changes:** [v0.8.1...v0.8.2](https://github.com/circlefin/arc-node/compare/v0.8.1...v0.8.2) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.2)

This release has no hardfork activation and no database migration, and v0.8.2 nodes run alongside v0.8.0 and v0.8.1 nodes on the same network. Node operators can upgrade the binary on their own schedule.

### For Node Operators

- **[Format] `arc-node-consensus` height-range RPC responses are now a paged object instead of a JSON array.**
  - Applies to `/commit`, `/misbehavior-evidence`, `/proposal-monitor`, and `/invalid-payloads` when `count` is greater than `1`. Single-height requests (`count` omitted or `1`) still return the per-height object unchanged.
  - Old: `[ { "height": 100, ... }, { "height": 101, ... } ]`. New: `{ "items": [ { "height": 100, ... }, { "height": 101, ... } ], "next": { "height": 102 } }`.
  - A page can cover fewer than `count` heights. It stops before the first height whose stored records would push the page past a 4 MiB budget (a single height larger than the budget is still returned on its own), and `next` holds the first height it did not cover. `next` is absent once the requested range is exhausted.
  - To read a whole range, repeat the request with `height` set to `next.height` and `count` covering the heights still wanted, until `next` is absent.
  - A range that extends past the latest decided height can now return `200` with `next` set, when the budget stops the page before the head. Continuing from `next` returns the `400` `above_current_head` error.
  - The `count` cap rises from `1000` to `10000`. Requests above the cap still return `400` with reason `over_limit`.
  - The response shape does not depend on the API version negotiated through the `Accept` header, so no media type returns the previous array. Clients that parse range responses as an array must read `items` and follow `next`.
  - A client that also queries nodes on an earlier release can branch on the response type: an array is the previous form, an object with `items` is the new one. Keep `count` at `1000` or below for those nodes, since they reject larger values with `over_limit`.
- **[CLI] `arc-node-execution` limits `eth_callMany` work per JSON-RPC request.**
  - `--arc.rpc.max-call-many-calls` (default `10`) caps the calls in one JSON-RPC request. The budget covers every bundle and, in a batch, every entry, so batching cannot multiply it. Each `eth_callMany` costs at least one call even when it runs nothing, so at the default one batch holds at most 10 `eth_callMany` entries.
  - `--arc.rpc.max-call-many-state-overrides` (default `100`) caps the accounts a single `eth_callMany` may override. It applies to each `eth_callMany` on its own, not to a batch total.
  - A request above either limit is rejected with JSON-RPC error `-32602` before any call runs. A batch is rejected as a whole.
  - Clients that send larger requests must split them, or the operator must raise the limits. Both values must be `>= 1`.
- **[CLI] `arc-node-execution` limits the calldata an RPC tracer records per transaction.**
  - `--arc.rpc.max-trace-bytes` (default `67108864`, 64 MiB) bounds the calldata a tracer copies while tracing one transaction, including the calldata of internal calls.
  - It applies to every RPC that runs with an inspector: `debug_trace*`, `trace_*`, `ots_*`, and `eth_createAccessList`.
  - A transaction past the limit fails with `trace byte limit of <BYTES> exceeded` instead of returning a partial trace. Block execution is unaffected.
  - Operators who serve heavy tracing workloads can raise the limit. The value must be `>= 1`.
- **[Config] `arc-node-execution` aborts database read transactions after 60 seconds.**
  - The `node` subcommand now defaults `--db.read-transaction-timeout` to `60` seconds. The previous default was reth's `300`.
  - A read transaction held longer is aborted, and the request that opened it fails. This is usually a slow `eth_call`, `eth_getLogs`, or trace over old state.
  - Archive or tracing nodes that need longer reads can set the flag explicitly. `0` removes the limit and is not recommended on public endpoints. Operators who already set the flag are unaffected.
- **[Config] `arc-node-consensus` value-sync defaults changed.**
  - `ARC_SYNC_BATCH_SIZE`: from `10` to `5` heights per request.
  - `ARC_SYNC_REQUEST_TIMEOUT`: from `1s` to `10s`.
  - `ARC_SYNC_MAX_RESPONSE_SIZE`: from `10 MiB` to `16 MiB`. The same limit now also bounds P2P RPC transport messages.
  - Operators who set these variables explicitly are unaffected.
  - Nodes on earlier releases keep syncing from v0.8.2 nodes. A request for more heights than the serving node's batch size is shortened to that size, not refused.
- **[Config] `arc-node-consensus` limits inbound sync requests from peers.**
  - `ARC_SYNC_INBOUND_RATE_LIMIT_WINDOW` (default `10s`): the window over which the node counts sync requests from each peer.
  - `ARC_SYNC_MAX_INBOUND_REQUESTS_PER_WINDOW` (default `1000`): sync requests the node accepts from one peer in each window.
  - `ARC_SYNC_MAX_CONCURRENT_INBOUND_REQUESTS` (default `1`): sync requests the node serves at once.
  - `ARC_SYNC_MAX_PENDING_INBOUND_REQUESTS` (default `128`): sync requests that wait for a free slot. `0` disables the queue.
  - The node answers requests over the per-peer rate, or beyond the pending queue, with an empty response. No action is needed to keep the defaults.
- **[Config] `ARC_CONSENSUS_WAL_REPLAY_DELAY` was removed.**
  - `arc-node-consensus` no longer reads this variable, and the setting no longer exists. A value that is still set is ignored.
  - Remove it from the consensus environment.

## [v0.8.1]

**Changes:** [v0.8.0...v0.8.1](https://github.com/circlefin/arc-node/compare/v0.8.0...v0.8.1) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.1)

No breaking changes in this release.

## [v0.8.0]

**Changes:** [v0.7.3...v0.8.0](https://github.com/circlefin/arc-node/compare/v0.7.3...v0.8.0) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.0)

### For Node Operators

- **[Format] JSON-RPC error text on insufficient-balance `eth_call` / `eth_estimateGas` changed with the reth 2.2 / revm 38 upgrade.**
  - Value exceeds balance: the surfaced text depends on the request shape. Requests that omit gas-price/fee fields reflect revm 38's `OutOfFunds` variant (`EVM error: OutOfFunds`); requests that set `gasPrice` or `maxFeePerGas` still fail the pre-execution balance check with the previous `insufficient funds for gas * price + value: have <have> want <want>` text. Client libraries such as ethers and viem populate fee fields automatically, so tooling must keep matching both strings.
  - Calls whose sender balance cannot cover gas (contract or precompile targets): the surfaced error shifted from `Missing or invalid parameters` to `gas required exceeds allowance (<limit>)`. Because reth 2.2 runs these RPC paths with `disable_fee_charge`, the basic-transfer shortcut bypasses the caller gas-allowance cap entirely: a plain EOA-to-EOA transfer whose balance covers `value` now estimates successfully regardless of gas affordability.
  - `gas required exceeds allowance (<limit>)` is the same string emitted when a request is clamped by `--rpc.gascap`; only `<limit>` distinguishes the sender's balance-derived allowance from the configured cap.
  - Neither string is a stable API contract, but tooling that matches JSON-RPC error text on these paths must update its patterns. No consensus-affecting behavior changed; only the RPC error surface.
- **[CLI] `arc-node-consensus` admin RPC routes are disabled by default.**
  - The unauthenticated `POST` and `DELETE /persistent-peers` routes are no longer mounted unless `--rpc.admin` is provided.
  - Read-only RPC routes are unaffected.
  - Operators using persistent-peer mutation routes must add `--rpc.admin` and restrict the RPC listener to a trusted interface.
- **[Config] Explicit invalid CL environment values now fail startup.**
  - Unset or empty `ARC_*` configuration variables continue to use their defaults.
  - Malformed values, and zero values for resource sizes, counts, timeouts, or thresholds that must be positive, now abort startup instead of silently falling back.
  - Correct or remove invalid environment values before upgrading.
- **[CLI] `arc-node-execution` denylist configuration flags were removed and denylist checks are mandatory.**
  - Remove `--arc.denylist.enabled`, `--arc.denylist.address`, and `--arc.denylist.storage-slot`. `--arc.denylist.addresses-exclusions` remains available.
- **[CLI] `arc-snapshots download` no longer defaults `--chain` to testnet and adds an execution manifest profile.**
  - Add `--chain <CHAIN>` for automatic URL resolution. For a manifest URL, also add `--el-profile <minimal|full|archive>`.
- **[Config] Execution-layer pruning presets now inject a 128-block pruning interval.**
  - `node --full` and `node --minimal` previously injected `5000`. Set `--prune.block-interval=5000` explicitly to retain that schedule.

## [v0.7.3]

**Changes:** [v0.7.2...v0.7.3](https://github.com/circlefin/arc-node/compare/v0.7.2...v0.7.3) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.3)

No breaking changes in this release.

## [v0.7.2]

**Changes:** [v0.7.1...v0.7.2](https://github.com/circlefin/arc-node/compare/v0.7.1...v0.7.2) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.2)

*Note: testnet node operators must use v0.7.2 before timestamp `1781791200` (2026-06-18 14:00:00 UTC), when Zero7 activates on testnet. Earlier versions are not supported.*

### For Node Operators

- **[Config] `arc-node-execution`: JSON-RPC gas cap default lowered.**
  - Old (`v0.7.1`): `--rpc.gascap` default `50000000` (Reth stock default).
  - New (`v0.7.2`): `--rpc.gascap` default `30000000`.
  - `eth_call` and `eth_estimateGas` requests that need more than 30M gas now fail with a gas-cap error. Pass `--rpc.gascap 50000000` (or higher) to restore the previous budget. Operators who never set the flag and do not rely on calls above 30M gas are unaffected.

- **[CLI] `arc-node-execution`: replay-unprotected (pre-EIP-155) transactions are rejected over JSON-RPC by default.**
  - Old (`v0.7.1`): pre-EIP-155 (replay-unprotected) transactions were accepted over JSON-RPC.
  - New (`v0.7.2`): they are rejected by default with "only replay-protected (EIP-155) transactions allowed over RPC".
  - Adds `--arc.rpc.allow-unprotected-txs` (default `false`); set it to accept legacy unprotected transactions over RPC.

- **[Config] `arc-node-execution`: JSON-RPC batch requests are capped.**
  - Old (`v0.7.1`): no limit on the number of entries in a JSON-RPC batch request.
  - New (`v0.7.2`): `--arc.rpc.max-batch-entries` defaults to `100`; oversized batches are rejected with JSON-RPC error `-32600` before any per-entry handler runs. A value of `0` is rejected so the cap cannot be silently disabled.
  - Operators whose tooling submits larger batches must raise `--arc.rpc.max-batch-entries <COUNT>`.

- **[Config] `arc-node-execution`: the invalid-transaction list is enabled by default.**
  - Old (`v0.7.1`): `--invalid-tx-list-enable` default `false`.
  - New (`v0.7.2`): default `true`. On a payload-builder panic, all pending transactions are added to the list and removed from the mempool; resubmit them after investigating the panic.
  - Opt out with `--invalid-tx-list-enable=false`.

## [v0.7.1]

**Changes:** [v0.7.0...v0.7.1](https://github.com/circlefin/arc-node/compare/v0.7.0...v0.7.1) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.1)

*Note: testnet node operators must use v0.7.1 before timestamp `1779894517` (2026-05-27 15:08:37 UTC), when Zero5/Zero6 activate on testnet. Earlier versions are not supported.*

### For Node Operators

- **[Config] `arc-node-execution`: EL RPC connection defaults tightened.**
  - `--rpc.max-connections` default: `500` -> `250`.
  - `--rpc.max-subscriptions-per-connection` default: `1024` -> `32`.
  - Both flags remain accepted on `arc-node-execution`; operators that need the previous behavior must pass them explicitly. The new defaults bound a WebSocket subscription fan-out memory pressure path; real-world clients typically multiplex around five subscriptions per socket and are unaffected.

## [v0.7.0]

**Changes:** [v0.6.0...v0.7.0](https://github.com/circlefin/arc-node/compare/v0.6.0...v0.7.0) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.0)

*Note: mainnet node operators must use v0.7.0. Earlier versions are not supported.*

### For Node Operators

- **[CLI] `arc-node-execution`: pending-tx flag rename and default flip.**
  - Old (`v0.6.0`): `--arc.hide-pending-txs` (opt-in to hide, default exposed).
  - New (`v0.7.0`): `--arc.expose-pending-txs` (opt-in to expose, default hidden).
  - Adds `--public-api`, a convenience flag for externally-exposed nodes that forces hiding and warns if `--http.api` / `--ws.api` expose namespaces outside `{eth, net, web3, rpc}`.
  - Nodes that relied on the default exposure must now pass `--arc.expose-pending-txs` or adopt the new secure-by-default behavior.

- **[Config] `arc-node-consensus`: `--execution-persistence-backpressure-threshold=0` is rejected at startup.**
  - Old (`v0.6.0`): `0` was accepted and caused indefinite stalling.
  - New (`v0.7.0`): the value must be `> 0`; the CL refuses to start otherwise.
  - Backpressure trigger semantics also changed: the gap now triggers when it *reaches* the threshold (previously *exceeds*).
  - The default (`16`) is unchanged. Only operators who set this flag explicitly to `0` (now rejected) or who monitor the exact threshold value need to act.

- **[Config] CL default `--log-level` changed from `debug` to `info`.**
  Not a config syntax change, but a behavior change that affects log volume and content. Pass `--log-level debug` explicitly if your tooling depends on debug-level output.

- **[Format] libp2p protocol identifiers on mainnet are Arc-branded.**
  - The CL on mainnet (chain id `5042`) advertises Arc-branded libp2p protocol IDs from v0.7.0. A pre-v0.7.0 CL **cannot** peer with a v0.7.0 CL on mainnet.
  - Operators must upgrade all mainnet nodes before or simultaneously with the v0.7.0 rollout; staged rollouts that leave a subset of nodes on `v0.6.x` will fragment the mainnet mesh.
  - Testnet (`5042002`) protocol IDs are unchanged in this release.

- **[Format] Address and public-key rendering uniformly switched to `0x`-prefixed lowercase hex.**
  - Logs, metrics, and JSON-RPC responses now use a single canonical format (signatures continue to use Base64). EIP-55 checksums are not used; Prometheus labels are case-sensitive.
  - Log parsers, alerting rules, and dashboards built against the previous mixed formats (EIP-55 checksummed, non-prefixed hex, etc.) must be updated.

### For Validators

- **[CLI] `arc-node-consensus`: `--validator` is required for block signing and voting.**
  - The CL now runs as a non-voting full node unless `--validator` is explicitly set.
  - The flag did not exist in `v0.6.0`. Validator operators upgrading from `v0.6.0` must add `--validator` to their startup command or they will stop participating in consensus.

- **[CLI] `arc-node-consensus`: `--suggested-fee-recipient` is required when `--validator` is set.**
  - Enforced at startup. Omitting the recipient with `--validator` set causes the binary to refuse to start.
  - **Important**: this address is where block rewards (tx fees, in USDC) collect after successful proposals are made.
  - Example:

    ```
    arc-node-consensus start \
      --validator \
      --suggested-fee-recipient 0xYOUR_ADDRESS \
      ...
    ```

## [v0.6.0]

Baseline -- initial public open-source release. Treat the [`v0.6.0`](https://github.com/circlefin/arc-node/releases/tag/v0.6.0) tag as the reference point for subsequent breaking-change notes. No breaking-change entries are recorded for this release.

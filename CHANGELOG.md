# Changelog

All notable changes to arc-node are documented in this file.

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

- **[CLI] `arc-node-consensus` connects to the execution layer over IPC only.** `--eth-rpc-endpoint`, `--execution-endpoint`, `--execution-ws-endpoint`, and `--execution-jwt` were removed. Pass `--eth-socket` and `--execution-socket` together. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[CLI] `arc-node-consensus` removed its persistence backpressure flags.** `--execution-persistence-backpressure` and `--execution-persistence-backpressure-threshold` no longer exist; `arc-node-execution` applies the backpressure itself. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[CLI] `arc-node-consensus` requires a PeerId on every `--p2p.persistent-peers` entry.** Each address must end with `/p2p/<peer_id>`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[CLI] `arc-snapshots download` restores only the execution layer for the minimal and full profiles, and `--consensus-url` was removed.** `--chain` is always required, `.tar.lz4` execution archives are no longer accepted, and `--force` also resets the consensus home. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] `arc-node-execution` no longer keeps pending transactions across a restart.** The `node` subcommand now sets `--txpool.disable-transactions-backup`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] `arc-node-execution --minimal` keeps 10,064 blocks of block bodies instead of 237,600.** This matches what a minimal snapshot restore downloads. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] `arc-node-execution` runs at most 64 blocking RPC requests at once.** `--rpc.max-blocking-io-requests` now defaults to `64` instead of `256`; further requests wait for a slot. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] `arc-node-execution` inherits reth 2.8.1 RPC defaults.** `--gpo.ignoreprice` defaults to `2` wei, `--ws.origins` is enforced on WebSocket upgrades, JavaScript tracers time out after 5 seconds, and `--engine.legacy-state-root` has no effect. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] Both binaries exit with code `0` after a SIGTERM shutdown.** `arc-node-execution` allows up to 20 seconds to write in-memory blocks to disk on SIGTERM, so allow at least 25 seconds before SIGKILL. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] `arc-node-consensus` value-sync defaults changed.** `ARC_SYNC_MAX_CONCURRENT_INBOUND_REQUESTS` rises from `1` to `4`, and `ARC_SYNC_CATCH_UP_THRESHOLD` rises from `1.5s` to `2s`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] The Docker Compose file requires `ARC_NETWORK`.** Set it to `mainnet` or `testnet`; Compose refuses to load the file until it is set. The file previously ran testnet. The node guide's binary commands use the same variable, set in `~/.arc_env`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Format] `arc-node-consensus` height-range queries return `503` for heights above the current head.** An `above_current_head` failure returns `503` and an `internal` failure returns `500`, so clients can retry them; other failures stay `400`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Format] `arc_malachite_app_height_restart_count` was replaced by the gauge `arc_malachite_app_finalization_rejected`.** `arc-node-consensus` no longer re-runs a height it already decided; when the execution layer rejects a decided block, the gauge reads `1` and the node stays halted until SIGTERM. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Format] Some consensus and execution log messages changed.** Messages for a block that breaks a binding rule, and the execution-layer warning for a denylisted address, have new text. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Format] `eth_simulateV1` returns a reverted call's revert data in `error.data`, not `returnData`.** `returnData` is now `0x` for a reverted call, and a revert without data returns `error.data: "0x"`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Format] `eth_simulateV1` returns empty filler blocks when a block number skips ahead.** A request for one block at parent `+ k` returns `k` blocks, and the fillers count toward `--rpc.max-simulate-blocks`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[CLI] `arc-node-execution` can serve the consensus layer on its own IPC socket.** The new optional `--consensus-ipcpath <PATH>` starts a second IPC server that serves only `eth_chainId`, `eth_getBlockByNumber`, and `eth_call` from its own request slots and state cache, so public RPC load cannot starve consensus calls. Point `arc-node-consensus --eth-socket` at it. The path must differ from `--ipcpath` and `--auth-ipc.path`. Unset by default; no action is needed.
- **[CLI] `arc-node-execution` logs the denylist status at startup and adds `--arc.denylist.strict`.** The node logs `Arc denylist status` at `info`, and warns with `Arc denylist is not available` when the denylist contract is not deployed or its storage cannot be read. With `--arc.denylist.strict` (default `false`), an unavailable denylist stops startup instead. An empty denylist never blocks startup.
- **[API] `arc-node-consensus` `/ready` reports a stalled node as catching up.** `/ready` and `/status` now derive `sync_state` from the age of the last decided block on every request, so a node that stops deciding blocks reports `CatchingUp` and `/ready` returns `503` once the catch-up threshold passes, instead of keeping `200`.
- **[API] `arc-node-consensus` `/misbehavior-evidence` serves a verifiable v2 format.** Request it with `Accept: application/vnd.arc.v2+json` to receive each signed message with its sign bytes, signature, and signer public key, so the evidence can be checked without trusting the serving node. v1 remains the default and is unchanged. Content-negotiated responses now include `Vary: Accept`.
- **[API] `arc-node-execution` serves new reth RPC methods with Arc restrictions.** `eth_getMultiProof`, `debug_clearTxpool`, and `debug_subscribe` are served over IPC only. `eth_pendingTransactions` returns error `-32001` unless `--arc.expose-pending-txs` is set.

### For Validators

- **[CLI] `arc-node-consensus` rejects an insecure `--signing.remote` endpoint.** Plaintext HTTP is accepted only to `localhost` or a loopback IP unless the new `--signing.allow-insecure-http` is set, and an unspecified address such as `http://0.0.0.0:10340` is always rejected. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[Config] `arc-node-consensus` remote signing requests time out after 2 seconds.** The `ARC_REMOTE_SIGNING_TIMEOUT` default drops from `30s` to `2s`, and a signer that is unreachable at startup makes the node exit non-zero. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v090) for migration details.
- **[CLI] `arc-node-consensus` can pin the remote signer's public key.** The new optional `--signing.expected-public-key <PUBLIC_KEY>` (32-byte hex, requires `--signing.remote`) is checked at startup against the key the signer reports. On a mismatch the node does not start consensus and stays up until SIGTERM. Update it when you rotate the signer key, and remove it before rolling back to v0.8.x, which does not accept it.
- **[CLI] `arc-node-consensus` can sign through the `arc.signer.v2` remote signer protocol.** `--signing.protocol-version` (default `v1`, requires `--signing.remote`) selects the protocol. `v2` sends the kind, height, and round with every signing request so the signer can refuse conflicting messages, requires a signer that serves `arc.signer.v2`, and requires `--signing.replica-name`, a stable name unique to each node that shares the signer (1 to 255 printable ASCII characters, no spaces). Validators that keep the default are unaffected.
- **[CLI] `arc-node-consensus` adds opt-in call-home telemetry for validators.** `--telemetry` (default off) makes a node started with `--validator` sign consensus diagnostic bundles with its consensus key and send them to the built-in mainnet or testnet ingest endpoint, or to `--telemetry.endpoint`. Delivery runs in the background and never blocks consensus. Tuning flags: `--telemetry.db-poll-interval-ms` (default `5000` milliseconds), `--telemetry.api-poll-interval-ms` (default `10000` milliseconds, `0` disables API snapshots), `--telemetry.max-heights-per-bundle` (default `64`), `--telemetry.max-bundle-bytes` (default `1048576`), `--telemetry.request-timeout-ms` (default `10000` milliseconds), `--telemetry.backoff-initial-ms` (default `1000` milliseconds), and `--telemetry.backoff-max-ms` (default `300000` milliseconds). Non-validator nodes ignore the flag.

### Features

- [CL] Pace block production on a schedule anchored to the parent block's timestamp, so build and vote latency no longer accumulate into longer block times and a lagging node realigns with the schedule
- [CL] Abstain from the round instead of stopping or restarting the node when the remote signer refuses or fails to sign, and count signer failures in `malachitebft_core_consensus_signing_errors_total`
- [CL] Start a pruning consensus node (`--full`, `--minimal`, or a `--prune.certificates.*` flag) from an empty consensus store by adopting the execution-layer tip, so pruning nodes restore from execution-only snapshots
- [CL] Recover the genesis block from the genesis file or the bundled chainspec when the execution layer no longer serves block 0, so a pruned node still starts
- [CL] Serve peers' value-sync reads concurrently, bounded by `ARC_SYNC_MAX_CONCURRENT_INBOUND_REQUESTS`, stop a read once the requester gives up, and answer history-height queries without blocking consensus
- [CL] Skip Engine API validation and storage of proposed values that consensus would not keep, and count them in `arc_malachite_app_value_admission_refused_count`
- [CL] Add the `arc_malachite_app_proposed_timestamp_skew_seconds` histogram, labeled by proposer, which records how many seconds a received proposal's timestamp runs ahead of local time
- [EL] Upgrade to reth 2.8.1, built from `circlefin/arc-reth` v2.8.1-arc.1. `eth_call`, `trace_call`, and `debug_traceCall` stay within `--rpc.gascap` when a request omits `gas`, prestate traces omit accounts that were empty before the transaction, `--cpu-cores` limits the cores the runtime uses, and the transaction pool takes its block gas limit from the tip header
- [EL] Implement and schedule the Zero9 hardfork: an Ed25519 signature verification precompile at `0x1800000000000000000000000000000000000006` (`IEd25519.verifyEd25519`), a PQ precompile length check that reverts a wrong `vk` or `sig` length for 200 gas before the base gas, and rejection of a value-bearing contract-creation transaction whose deploy address is blocklisted
- [arcup] Add `arcup doctor`, a read-only diagnostic that checks a local validator's execution and consensus APIs and reports `HEALTHY`, `DEGRADED`, `UNHEALTHY`, or `UNKNOWN`
- [EL] Accept a snapshot server link in `arc-snapshots download --snapshot-url` (renamed from `--execution-url`), such as `https://snapshots.arc.network/api`, and restore that server's newest snapshot. An archive restore from a manifest link now finds its consensus snapshot on the server that hosts the manifest, so archives can be restored from servers other than `snapshots.arc.network`

### Fixes

- [CL] Cap the consensus RPC and metrics HTTP servers at 256 open connections, close a connection whose request headers do not arrive within 5 seconds or that is older than 30 seconds, and report open connections in `arc_malachite_app_http_open_connections`
- [CL] Bound follow-mode responses from upstream nodes: reject a certificate body over 16 MiB, a block batch over 160 MiB, or a commit certificate with more than 1,000 signatures instead of buffering it
- [CL] Reject a follow-mode block whose commit certificate names a different block hash
- [CL] Reject a block received through value sync whose hash differs from the commit certificate before validating or storing it, and request the height from another peer
- [CL] Reject consensus liveness and sync messages at the first certificate signature or synced value past the 1,000 limit, before decoding the rest of the message
- [CL] Lower the GossipSub frame size limit from 4 MiB to 256 KiB, so a peer cannot make the node buffer and decode oversized frames
- [CL] Admit a new proposal stream from a relay peer at its four-stream limit by closing that peer's oldest stream, and refuse streams for heights above the pending-proposal window
- [CL] Load proposal parts stored for a future height or round one at a time, so peak memory at round start no longer grows with what peers sent
- [CL] Log at most 16 bytes of a received proposal stream id
- [CL] Keep consensus running when it asks to restream a block received through sync, which carries no proposer signature; the node logs and skips the restream
- [CL] Publish restreamed proposal parts in the background, so slow gossip does not delay other consensus messages
- [CL] Stay halted until SIGTERM instead of exiting when the consensus engine stops on a safety failure, so a restart policy no longer restarts the node; `/health` and `/ready` return `500` and the `node_safety_failure` metric stays set
- [CL] Refuse to start consensus when the execution layer's tip at the consensus height is not the decided block, and name both hashes in the error
- [CL] Bound retried `engine_newPayload` and `engine_forkchoiceUpdated` calls by the caller's timeout, so a hung execution client cannot hold consensus for about 50 seconds
- [CL] Retry transient `eth_getBlockByNumber` failures to the execution layer, including the first tip lookup at startup
- [CL] Open the consensus database only after the execution layer is reachable, so a startup that fails to reach it no longer forces a full database repair on the next start
- [CL] Treat an empty consensus database file left by an interrupted first start as a new database, instead of failing every restart on a migration error
- [CL] Make consensus database schema migration resumable after an interruption, without re-migrating records
- [CL] Report a stored certificate that fails to decode as a database error instead of treating its height as missing
- [CL] Make `arc-node-consensus db rollback` delete every consensus row above the target height, resumably and in bounded batches, and count `--num-heights` from the highest stored row
- [CL] Prune nothing under `--prune.certificates.before` until the node's committed height passes it, so a value above the current height no longer deletes the node's own certificates
- [CL] Connect to an `http://` remote signer endpoint over TLS when `--signing.tls-cert-path` is set, instead of using plaintext
- [CL] Bound the on-chain consensus timeout cap to 5 to 120 seconds, and reset an out-of-range value to the 60-second default as the other consensus timeouts already do
- [CL] Export the consensus timeout cap as the `timeout_max` series of `arc_malachite_app_consensus_params`
- [CL] Count a validator address that appears twice in the validator set once, keeping the entry with the higher voting power
- [CL] Add 5 to 120 second buckets to the `arc_malachite_app_block_time`, `arc_malachite_app_block_build_time`, and `arc_malachite_app_block_finalize_time` histograms, so percentiles stay accurate when blocks take longer than 2 seconds
- [EL] Keep the newest 5 blocks in memory before writing them to disk, so `eth_call` and `eth_estimateGas` at `latest` no longer fail intermittently with `block not found`. The `node` subcommand now defaults `--engine.persistence-threshold` to `5` and `--engine.num-state-masking-blocks` to `0`; a hard crash can leave up to 5 more blocks unwritten, which the consensus layer replays on restart
- [EL] Stop lowering a peer's reputation when it relays a transaction rejected for the blocklist or the local invalid-transaction list, and count blocklist rejections in `reth_arc_tx_blocklist_rejection_total`
- [EL] Validate every transaction in a batch submitted to the transaction pool against the same chain state
- [EL] Rotate pending-transaction rebroadcast through the whole pool, so rounds no longer resend only the first 4,096 pending transactions
- [EL] Close idle transaction relay connections after 30 seconds, so a relayed `eth_sendRawTransaction` no longer fails on a connection the upstream already closed
- [EL] Apply the pending-block RPC filter to `eth_getUncleByBlockNumberAndIndex` and the block access list methods
- [EL] Omit logs from `callTracer` output when a transaction's top-level call reverts, so traced logs match the receipt
- [EL] Ignore the `traceTransfers` flag in `eth_simulateV1`, so native transfers appear once, as the EIP-7708 `Transfer` log, and failed transfers leave no log
- [EL] Apply Arc's block-timestamp rule in RPC simulation: `eth_simulateV1` accepts a block timestamp equal to its parent's and steps omitted timestamps by 1 second, and `eth_call`, `eth_estimateGas`, and `eth_createAccessList` against `pending` run at the latest block's timestamp
- [EL] Load the KZG trusted setup at startup, so the first point-evaluation precompile call after a restart does not pay the setup cost inside block building or validation
- [EL] Apply the `--full` and `--minimal` pruning block-interval default and the default data directory when global flags precede the subcommand
- [EL] Stage the consensus archive of an archive snapshot restore inside the consensus data directory, so `arc-snapshots download --el-profile archive` works when the execution and consensus directories are separate volumes, and name the failing path in restore errors

### Docs

Full documentation tree at this release: [`arc-node` v0.9.0 docs](https://github.com/circlefin/arc-node/tree/v0.9.0/docs). New or updated topics in this release:

- Document upgrade and rollback: back up execution and consensus data before the first v0.9.0 start, because v0.8.x cannot open data that v0.9.0 has run on
- Document the v2 misbehavior-evidence format and how to verify an equivocation from the response alone
- Add an architecture decision record on stable block times
- Add an architecture decision record and an operator guide for opt-in validator call-home telemetry
- Correct the `--prune.certificates.distance` help: the node keeps N + 1 heights, from the current height minus N through the current height

## [v0.8.4]

**Changes:** [v0.8.3...v0.8.4](https://github.com/circlefin/arc-node/compare/v0.8.3...v0.8.4) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.4)

This release has no hardfork activation and no database migration. Because it corrects state-root computation, operators should upgrade promptly rather than running mixed versions for an extended period.

### Fixes

- [EL] Fix incremental state-root computation omitting a newly inserted hashed entry located before a deeper stored trie branch. The execution layer now builds on `circlefin/arc-reth` v2.2.0-arc.1, which is reth v2.2.0 plus the upstream trie seek-boundary fix ([paradigmxyz/reth PR 28264](https://github.com/paradigmxyz/reth/pull/28264))

## [v0.8.3]

**Changes:** [v0.8.2...v0.8.3](https://github.com/circlefin/arc-node/compare/v0.8.2...v0.8.3) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.3)

This release has no hardfork activation and no database migration, and v0.8.3 nodes run alongside v0.8.0, v0.8.1, and v0.8.2 nodes on the same network. Node operators can upgrade the binary on their own schedule.

### Fixes

- [Shared] Remediate cargo audit advisories via dependency bumps, including rustls-webpki, webpki-roots, and zstd

## [v0.8.2]

**Changes:** [v0.8.1...v0.8.2](https://github.com/circlefin/arc-node/compare/v0.8.1...v0.8.2) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.2)

This release has no hardfork activation and no database migration, and v0.8.2 nodes run alongside v0.8.0 and v0.8.1 nodes on the same network. Node operators can upgrade the binary on their own schedule.

### For Node Operators

- **[Format] `arc-node-consensus` height-range RPC responses are now a paged object instead of a JSON array.** `/commit`, `/misbehavior-evidence`, `/proposal-monitor`, and `/invalid-payloads` with `count` greater than `1` return `{ "items": [...], "next": { "height": N } }`; a page stops early once its stored records reach a 4 MiB budget, and `next` gives the height to continue from. The `count` cap rises from `1000` to `10000`. Single-height responses are unchanged. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v082) for migration details.
- **[CLI] `arc-node-execution` limits `eth_callMany` work per JSON-RPC request.** The new `--arc.rpc.max-call-many-calls` (default `10`) caps the calls across every `eth_callMany` in one request or batch, and `--arc.rpc.max-call-many-state-overrides` (default `100`) caps the accounts a single `eth_callMany` may override. Requests above either limit are rejected with JSON-RPC error `-32602` before any call runs. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v082) for migration details.
- **[CLI] `arc-node-execution` limits the calldata an RPC tracer records per transaction.** The new `--arc.rpc.max-trace-bytes` (default `67108864`, 64 MiB) applies to `debug_trace*`, `trace_*`, `ots_*`, and `eth_createAccessList`. A transaction past the limit fails with `trace byte limit of <BYTES> exceeded` instead of returning a partial trace. Block execution is unaffected. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v082) for migration details.
- **[Config] `arc-node-execution` aborts database read transactions after 60 seconds.** The `node` subcommand now defaults `--db.read-transaction-timeout` to `60` seconds instead of reth's `300`, and the request that held the transaction fails. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v082) for migration details.
- **[Config] `arc-node-consensus` value-sync defaults changed.** `ARC_SYNC_BATCH_SIZE` drops from `10` to `5`, `ARC_SYNC_REQUEST_TIMEOUT` rises from `1s` to `10s`, and `ARC_SYNC_MAX_RESPONSE_SIZE` rises from `10 MiB` to `16 MiB`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v082) for migration details.
- **[Config] `arc-node-consensus` limits inbound sync requests from peers.** Four new environment variables set the limits: `ARC_SYNC_INBOUND_RATE_LIMIT_WINDOW` (default `10s`), `ARC_SYNC_MAX_INBOUND_REQUESTS_PER_WINDOW` (default `1000`), `ARC_SYNC_MAX_CONCURRENT_INBOUND_REQUESTS` (default `1`), and `ARC_SYNC_MAX_PENDING_INBOUND_REQUESTS` (default `128`). See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v082) for migration details.
- **[Config] `ARC_CONSENSUS_WAL_REPLAY_DELAY` was removed.** `arc-node-consensus` no longer reads it, so a value that is still set is ignored. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v082) for migration details.
- **[CLI] `arc-node-consensus` follow mode reconnects a silent `newHeads` subscription.** The new `--follow.stale-timeout` (default `30s`, only with `--follow`) sets how long the node waits for a block header on an endpoint's subscription before it treats the subscription as stale, reconnects, and increments `arc_rpc_sync_ws_stale_total`. No action is needed.
- **[API] `arc-node-consensus` `/health` returns `503` when the consensus event loop stalls.** After startup completes, `/health` returns `503` with `{"status": "event_loop_stalled"}` when the event loop has not progressed for more than 60 seconds, and `200` with `{"status": "ok"}` otherwise. Startup work, including replay and checkpoint sync, still reports `200`. A liveness probe on `/health` now restarts a stalled node.
- **[API] `arc-node-execution` rejects simulation requests that ask for more gas than `--rpc.gascap`.** `eth_call`, `eth_callMany`, `trace_call`, `debug_traceCall`, and `debug_traceCallMany` return JSON-RPC error `-32602` before any call runs when a block override sets `gasLimit` above `--rpc.gascap` (default `30000000`), and `eth_createAccessList` does the same when the request's `gas` exceeds it. Requests at or below the cap are unaffected. Rejections are counted in `arc_rpc_gas_cap_rejected_total`.

### Features

- [CL] Cancel the matching in-flight RPC fetch in follow mode when consensus cancels or times out a sync request, so the node does not send a late sync response
- [CL] Serve value-sync blocks from the consensus store, and query the execution layer only for heights outside the retained window
- [CL] Keep a block's stored validity verdict when re-validation fails transiently, store a repair from `Invalid` to `Valid`, and halt when a block stored as `Valid` is later reported `Invalid`

### Fixes

- [CL] Tighten an existing validator key file to `0600` permissions before writing the private key into it, for example on `init --overwrite`
- [CL] Bound the invalid-payload records stored for each height
- [CL] Apply the non-canonical block-hash check to proposals assembled from proposal parts that arrived before their round started, and drop the parts it rejects
- [CL] Select the `Valid` block for a decided height when an `Invalid` copy of the same block is stored at a lower round
- [CL] List every unavailable height in range-query `Unavailable` responses; `reason` stays the class of the lowest failed height
- [CL] Treat the unsigned proof-of-lock round in proposal streams as nil, so a relaying peer cannot change it
- [CL] Stop storing invalid-payload records for blocks received through sync, which carry no proposer signature
- [CL] Drop the reply when the execution layer cannot return decided blocks for a sync request, so the requesting peer retries another node instead of receiving an empty result
- [CL] Keep consensus running when a sync request hits a consensus-database read error; the node logs the error and replies with an empty result
- [CL] Refuse to start a validator whose `--suggested-fee-recipient` is on the native-coin blocklist, and skip the proposer turn instead of crashing when the fee recipient becomes blocklisted while the node runs
- [CL] Answer `/health` and `/ready` without waiting for in-flight range queries
- [CL] Record request time for every consensus RPC endpoint, and label range queries rejected because the request queue is full
- [CL] Add a random salt to each proposal-part stream message, so its gossip message ID cannot be predicted from the block contents
- [CL] Let a node that receives a decided block through sync decide the height when it already stored the same block at another round
- [CL] Exclude the test-only fault-injection engine and its `--byzantine` flag from release builds of `arc-node-consensus`
- [EL] Apply the pre-EIP-155 replay-protection check to raw-transaction submissions that carry extra positional parameters
- [EL] Respect the transaction pool's propagation setting when rebroadcasting pending transactions
- [EL] Fail startup when the `arc` RPC namespace is enabled but cannot be built, instead of starting without `arc_getVersion` and `arc_getCertificate`
- [EL] Return mined transactions from `eth_getTransactionBySenderAndNonce` again; pending transactions stay hidden unless `--arc.expose-pending-txs` is set
- [EL] Fail over to the next transaction relay on upstream HTTP `401`, `403`, `404`, `405`, `407`, and `408` responses, in addition to `429` and `5xx`
- [EL] Treat database errors while reading ProtocolConfig fee parameters as internal errors, so a valid header is not marked invalid
- [EL] Fail block assembly when reading the gas values for the header `extra_data` hits a storage error
- [EL] Refuse a consensus snapshot archive unless it holds exactly one regular `store.db`, so a restore cannot overwrite the validator key or the WAL
- [EL] Verify PQ signatures directly from the call input without copying it
- [EL] Count the full CallFrom call argument against the RPC trace byte limit
- [EL] Report the final result of a CallFrom subcall to tracers, so `callTracer` and `trace_*` no longer show a rolled-back subcall as successful
- [Shared] Update libp2p-gossipsub to 0.49.5, which bounds the topics a peer can register through GRAFT messages
- [Shared] Remediate cargo audit advisories via dependency bumps, including rustls and quinn-proto

### Docs

Full documentation tree at this release: [`arc-node` v0.8.2 docs](https://github.com/circlefin/arc-node/tree/v0.8.2/docs). New or updated topics in this release:

- Document follow-mode sync tuning: `ARC_SYNC_BATCH_SIZE`, `ARC_SYNC_REQUEST_TIMEOUT`, multiple `--follow.endpoint` values, and the `newHeads` stale timeout
- Correct the documented return value of the EVM self-destruct account check

## [v0.8.1]

**Changes:** [v0.8.0...v0.8.1](https://github.com/circlefin/arc-node/compare/v0.8.0...v0.8.1) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.1)

### Fixes

- [EL] Charge the PQ signature-verification precompile's base gas and message gas before it copies its input, so a call without enough gas runs out of gas before the input is copied. Gas used, results, and the inputs that fail are unchanged, so no hardfork is needed

## [v0.8.0]

**Changes:** [v0.7.3...v0.8.0](https://github.com/circlefin/arc-node/compare/v0.7.3...v0.8.0) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.8.0)

*Note: testnet node operators must use a version supporting Zero8 before timestamp `1788447600` (2026-09-03 15:00:00 UTC), when Zero8 activates on testnet. Earlier versions are not supported.*

*Note: mainnet node operators must use a version supporting Zero7/Zero8 before timestamp `1789052400` (2026-09-10 15:00:00 UTC), when Zero7/Zero8 activate on mainnet. Earlier versions are not supported.*

### For Node Operators

- **[Format] JSON-RPC error text for insufficient-balance `eth_call` and `eth_estimateGas` calls changed with the reth 2.2 / revm 38 upgrade.** Requests without gas-price/fee fields now surface revm 38's `OutOfFunds` text, while requests that set `gasPrice` or `maxFeePerGas` retain the previous `insufficient funds for gas * price + value` text; calls whose sender balance cannot cover gas surface `gas required exceeds allowance (<limit>)` (previously `Missing or invalid parameters`), the same string emitted when a request is clamped by `--rpc.gascap`. Tooling that matches on these strings must match both balance texts and disambiguate the allowance message by its numeric bound. No consensus-affecting behavior changed; only the RPC error surface. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v080) for migration details.
- **[CLI] `arc-node-consensus` admin RPC routes are disabled by default.** The new `--rpc.admin` flag enables the unauthenticated `POST` and `DELETE /persistent-peers` routes; read-only RPC routes remain available without it. Enable admin routes only on a trusted interface. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v080) for migration details.
- **[Config] Explicit invalid CL environment values now fail startup.** Eleven value-sync, consensus-queue, discovery, and remote-signing tunables can now be overridden through `ARC_*` environment variables. Unset or empty variables retain their defaults; malformed values and zero values for settings that must be positive abort startup. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v080) for migration details.
- **[CLI] Arc denylist checks are mandatory and their contract configuration is chain-derived.** Remove `--arc.denylist.enabled`, `--arc.denylist.address`, and `--arc.denylist.storage-slot`; `--arc.denylist.addresses-exclusions` remains available. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v080) for migration details.
- **[CLI] `arc-snapshots download` no longer defaults `--chain` to testnet and requires `--el-profile` for execution manifest restores.** Supply the chain for automatic URL resolution and supply both options for a manifest URL. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v080) for migration details.
- **[Config] Execution-layer pruning presets now inject `--prune.block-interval=128` instead of `5000`.** This applies to the `node` subcommand when `--full` or `--minimal` is used without an explicit interval. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v080) for migration details.

### Features

- [EL] Upgrade to reth 2.2.0 and revm 38; brings EVM improvements and reth Storage V2 support. Nodes running existing V1 data may optionally migrate in place with `arc-node-execution db migrate-v2` (offline, one-way); the v0.8.0 binary runs V1 data without migration
- [EL] Add ordered transaction relay failover for follow nodes through `--arc.tx.relays` and `--arc.tx.relays.timeout`
- [EL] Add reth V2 modular execution snapshot restores with explicit minimal, full, and archive profiles
- [CL] Add `arc-node-consensus db migrate` command (alias: `upgrade`) to upgrade the consensus database schema to the latest version; migrations run automatically at node startup, so the manual command is a recovery tool for failed auto-migrations. Pass `--dry-run` to preview changes without committing
- [CL] Add forward height-range queries to the `/commit`, `/misbehavior-evidence`, `/proposal-monitor`, and `/invalid-payloads` endpoints, with negotiated response compression
- [CL] Add gzip compression negotiation to the CL `/metrics` endpoint
- [CL] Deprecate the RPC/HTTP transport between CL and EL in favor of IPC; RPC configurations now emit a startup warning ahead of removal in v0.9.0
- [CL] Close completed proposal-part stream keys so resurfaced duplicate parts cannot consume streaming capacity
- [CL] Add `arc_malachite_app_transient_validation_errors_count` metrics for transient proposal-validation failures
- [CL] Record proposal-monitor latency and outcome data when proposal parts arrive before round 0 starts

### Fixes

- [CL] Exit with non-zero status when the EL IPC connection closes unexpectedly, enabling container orchestrators to restart the node automatically
- [CL] Generate a fresh JWT token per Engine API request to prevent token staleness during long-running consensus operations
- [CL] Reject proposal stream messages carrying an invalid Fin sequence number
- [CL] Retry EL chain-identity resolution for up to 30 seconds during startup, then exit non-zero for orchestrator restart instead of hanging indefinitely
- [CL] Refuse to restream blocks without their original proposal signature
- [CL] Reject payloads with non-canonical block hashes before storing them as undecided blocks
- [CL] Let a proposer decline the round when `getPayload` exceeds the proposal deadline instead of crashing the consensus application
- [CL] Fail fast when multiple locally built blocks exist for the same height and round
- [CL] Bound CL RPC request bodies, execution time, and concurrency to prevent slow requests from exhausting node resources
- [CL] Treat invalid-payload forensic persistence failures as diagnostic errors instead of aborting consensus-critical processing
- [CL] Stop the Malachite Node actor before application teardown during SIGTERM shutdown to avoid spurious consensus errors
- [CL] Bind each execution payload to its consensus height and the block finalized at the previous height
- [CL] Key pending proposal parts by proposer, proof-of-lock round, and signature so distinct proposal streams cannot alias in storage
- [CL] Select the expected proposer from the proposal parts' round when validating streamed proposals
- [CL] Treat `engine_newPayload` internal JSON-RPC errors as no-verdict outcomes instead of permanently recording a payload as invalid
- [EL] Gate corrected EIP-161 deletion of synthetic empty accounts behind Zero8, preserving historical pre-Zero8 state roots
- [EL] Reject Engine API payloads containing withdrawals because Arc does not support withdrawals
- [EL] Evict permanently un-includable transactions from the transaction pool after payload construction rejects them
- [EL] Preserve transaction-warm status when evaluating `SELFDESTRUCT` targets
- [EL] Validate transaction size before recovering EIP-7702 authorities for denylist checks
- [EL] Keep the sparse-trie state hook active through post-block writes so committed state roots include those writes
- [EL] Reject a block beneficiary that was self-destructed during the same block
- [EL] Apply pending-transaction subscription filtering when `eth_subscribe` uses object-form parameters
- [EL] Classify beneficiary blocklist read failures as internal execution errors instead of deterministic transaction failures
- [Shared] Update h2 to reject unbounded empty DATA-frame streams and remove the related denial-of-service vulnerability
- [Shared] Update ruint to correct overflow flags and shift-amount handling used by EVM big-integer operations

## [v0.7.3]

**Changes:** [v0.7.2...v0.7.3](https://github.com/circlefin/arc-node/compare/v0.7.2...v0.7.3) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.3)

### Features

- [CL] Add consensus and RPC Prometheus metrics on the `/metrics` endpoint: `arc_malachite_app_consensus_round_missed` (counter, labeled by the missed round's proposer), `arc_malachite_app_rpc_request_time`, and app-request channel queue-time, process-time, and full-channel-rejection metrics
- [CL] Process application and RPC requests concurrently with consensus messages so slow database-backed reads do not delay consensus progress
- [EL] Add the Zero8 hardfork (dormant). Once active on a chain, a rejected delegatecall into a stateful Arc precompile is charged the uniform 200-gas early-revert penalty, matching the penalty already applied to other precompile authorization and validation reverts. Zero8 is not scheduled on any public chain
- [EL] `arc_getCertificate` now accepts a hex-encoded quantity string (e.g. `"0x7"`) for the block-height parameter in addition to a plain decimal number, aligning with the EVM hex-quantity convention used by `eth_getBlockByNumber`

### Fixes

- [CL] Avoid querying the EL for a validator set when a stored certificate already includes proposer metadata
- [EL] Complete the pending-block RPC filter so permissionless callers can no longer read the proposed pre-finalization block through case-variant `pending` tags, previously-uncovered block-content methods, or object-style block parameters
- [Shared] Remediate cargo audit advisories via dependency bumps

### Docs

Full documentation tree at this release: [`arc-node` v0.7.3 docs](https://github.com/circlefin/arc-node/tree/v0.7.3/docs). New or updated topics in this release:

- Revise the base-fee validation ADR to match the implemented code: rename `elasticity_multiplier` to `inverse_elasticity_multiplier`, drop the unimplemented proportional check, and clarify the `k_rate` description

## [v0.7.2]

**Changes:** [v0.7.1...v0.7.2](https://github.com/circlefin/arc-node/compare/v0.7.1...v0.7.2) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.2)

*Note: testnet node operators must use v0.7.2 before timestamp `1781791200` (2026-06-18 14:00:00 UTC), when Zero7 activates on testnet. Earlier versions are not supported.*

### For Node Operators

- **[Config] EL JSON-RPC gas cap default lowered to 30M.** `--rpc.gascap` now defaults to `30000000` (previously `50000000`). `eth_call` and `eth_estimateGas` requests that need more than 30M gas now fail unless the cap is raised. Operators who never set `--rpc.gascap` and do not rely on calls above 30M gas are unaffected; pass `--rpc.gascap <N>` to restore a larger budget. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v072) for migration details.
- **[CLI] Replay-unprotected (pre-EIP-155) transactions are rejected over JSON-RPC by default.** The new `--arc.rpc.allow-unprotected-txs` flag defaults to `false`; raw transaction submission returns "only replay-protected (EIP-155) transactions allowed over RPC", matching Geth. Operators that must accept legacy unprotected transactions over RPC pass `--arc.rpc.allow-unprotected-txs`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v072) for migration details.
- **[Config] JSON-RPC batch requests are capped at 100 entries by default.** The new `--arc.rpc.max-batch-entries` flag defaults to `100`; batches with more entries are rejected with JSON-RPC error `-32600` before any per-entry handler runs, and `0` is rejected so the cap cannot be silently disabled. Operators whose tooling sends larger batches raise `--arc.rpc.max-batch-entries <COUNT>`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v072) for migration details.
- **[Config] The invalid-transaction list is enabled by default.** `--invalid-tx-list-enable` now defaults to `true` (previously `false`). On a payload-builder panic, all pending transactions are added to the list and removed from the mempool; resubmit them after investigating. Opt out with `--invalid-tx-list-enable=false`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v072) for migration details.

### Fixes

- [CL] Stop stale proposal streams from blocking live proposals
- [EL] Preserve cold account state when evaluating the SELFDESTRUCT beneficiary check
- [EL] Charge gas before performing storage I/O in precompile helpers
- [EL] Fail closed in the SELFDESTRUCT handler when a blocklist read fails

### Docs

Full documentation tree at this release: [`arc-node` v0.7.2 docs](https://github.com/circlefin/arc-node/tree/v0.7.2/docs). New or updated topics in this release:

- Add an RPC provider node section to the public node-operation guide

## [v0.7.1]

**Changes:** [v0.7.0...v0.7.1](https://github.com/circlefin/arc-node/compare/v0.7.0...v0.7.1) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.1)

*Note: testnet node operators must use v0.7.1 before timestamp `1779894517` (2026-05-27 15:08:37 UTC), when Zero5/Zero6 activate on testnet. Earlier versions are not supported.*

### For Node Operators

- **[Config] EL RPC connection defaults tightened.** `--rpc.max-connections` default lowered from `500` to `250`; `--rpc.max-subscriptions-per-connection` default lowered from `1024` to `32`. Operators running tooling that opens many concurrent WebSocket connections, or that subscribes more than 32 times on a single connection, must raise these explicitly on the `arc-node-execution` command line. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v071) for migration details.

### Features

- [Shared] Enable global keccak cache and asm-backed keccak
- [Spammer] Expose per-run telemetry from the spammer

### Fixes

- [EL] Avoid double-hashing initCode on CREATE2 with non-zero value
- [EL] Activate testnet Zero5/Zero6 by timestamp instead of block height to preserve fork-id compatibility across mixed-version peers

## [v0.7.0]

**Changes:** [v0.6.0...v0.7.0](https://github.com/circlefin/arc-node/compare/v0.6.0...v0.7.0) -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.7.0)

### For Node Operators

*Note: mainnet node operators must use v0.7.0. Earlier versions are not supported.*

- **[Config] Pending transactions are hidden from RPC by default.** Renamed `--arc.hide-pending-txs` (opt-in to hide) to `--arc.expose-pending-txs` (opt-in to expose) and flipped the default. Added `--public-api`, a convenience flag for externally-exposed nodes that forces hiding and warns if `--http.api` / `--ws.api` expose namespaces outside `{eth, net, web3, rpc}`.
- **[Config] CL default log level changed from `debug` to `info`.** Pass `--log-level debug` explicitly if your monitoring depends on debug-level output.
- **[Config] `--follow` no longer requires `--follow.endpoint` for standard chains.** The CL resolves a default RPC endpoint from the chain id at startup; run `arc-node-consensus start --help` for the per-chain defaults. Explicit `--follow.endpoint` still takes precedence.
- **[CLI] New `--txpool.rebroadcast-interval` flag (EL).** Periodic re-announcement of pending transactions to peers (default `60` seconds, `0` to disable). Recovers from missed gossip announcements.
- **[CLI] New `--pprof.heap-prof` flag (EL and CL).** Enables jemalloc heap profiling on demand when built with `--features pprof`. Heap profiling is now inactive by default.
- **[Config] `--execution-persistence-backpressure-threshold` must be greater than zero** and triggers when the gap *reaches* the threshold (previously *exceeds*). Default is `16` and is unchanged; operators who never set this flag explicitly are unaffected. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v070) for migration details.
- **[API] New `/ready` readiness probe** and `sync_state` field on the CL `/status` endpoint.
- **[CLI] New `arc-node-consensus db rollback` command** (alias: `unwind`) for operator-driven rollback. Dry-run by default; pass `--execute` to commit. `--num-heights` and `--to-height` are mutually exclusive.
- **[Config] Arc mainnet is a named chainspec** (`--chain arc-mainnet`, chain id `5042`).

### For Validators

- **[CLI] `--validator` flag is required** for a CL to participate in block signing and voting. Without it, the node runs as a non-voting full node. This flag did not exist in `v0.6.0`. See [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v070).
- **[CLI] `--suggested-fee-recipient` is required when `--validator` is set.** It is required that this address be set / non-zero.

  ```
  arc-node-consensus start \
    --validator \
    --suggested-fee-recipient 0xYOUR_ADDRESS \
    ...
  ```

- **[Format] Equivocation evidence log levels raised**: persistence failures promoted from `warn` to `error`, successful persistence from `info` to `warn`. Both include validator addresses for forensics.
- **[API] Validator public key exposed in the CL `/status` endpoint.**
- **[Format] Address and public-key rendering uniformly switched to `0x`-prefixed lowercase hex.** Logs, metrics, and JSON-RPC responses use this single canonical format (signatures continue to use Base64). Tooling that parsed EIP-55 checksummed addresses or non-prefixed hex must be updated.

### Features

- [CL] Add `--validator` configuration flag
- [CL] Require `--suggested-fee-recipient` when `--validator` is set
- [CL] Resolve default follow endpoint from chain id
- [CL] Add `/ready` readiness probe and `sync_state` to `/status`
- [CL] Add `db rollback` command (alias: `unwind`) for operator-driven rollback
- [CL] Raise equivocation evidence log levels
- [CL] Add versioned wire encoding for consensus network messages
- [CL] Harden validator-set decoding against malformed public keys
- [CL] Count and log invalid payloads across all storage paths
- [CL] Model consensus fork history; narrow `ForkCondition` to height-only
- [CL] Use Arc-branded libp2p protocol names on mainnet; see [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v070) for cross-version peering implications
- [CL] Detect EL crashes over IPC and log a diagnostic instead of silently stalling
- [EL] Implement **Zero7** hardfork: `CallFrom` subcall precompile, `Multicall3From`, `Memo`
- [EL] Apply EIP-2929 warm/cold pricing to precompile account loads; see [BREAKING_CHANGES.md](./BREAKING_CHANGES.md#v070) for the gas-estimation impact
- [EL] Add periodic transaction rebroadcast to recover from missed gossip
- [EL] Unconditionally use validator-provided beneficiary addresses
- [EL] Apply `0xef` non-deployable prefix (EIP-3541) to Arc precompile addresses in genesis, preventing EOAs or contracts from being deployed at those addresses
- [EL] EEST fixture runner for EVM spec test validation
- [EL] Register `arc-mainnet` as a named chainspec (Zero3-Zero6 active at block `0`)
- [EL] Finalize mainnet genesis with USDC admin roles, denylist, prefunded ops wallet
- [Shared] Add `--pprof.heap-prof` flag for on-demand heap profiling
- [Shared] Uniformize address and key rendering to `0x`-prefixed lowercase hex
- [Contracts] ProtocolConfig upgrade scripts; remove `rewardBeneficiary` field (proposer-provided fee recipient is authoritative)
- [Contracts] Deploy denylist contract on testnet (mainnet ships it pre-deployed in genesis)
- [Quake] Testnet orchestrator improvements: web topology viewer, node-group support in `load` / `spam`, mesh/health/performance/sanity test runner with report generation, manifest fields for EL/CL CPU and memory limits and `block_gas_limit`
- [Bench] `arc-engine-bench` with IPC and RPC engine transports
- [Bench] Nightly engine bench workflow
- [Spammer] Cache gas estimates for ERC-20 and Guzzler transactions
- [Spammer] Reuse with parallel nonce resync and reduced request timeout
- [Spammer] Improved send-stall visibility

### Fixes

- [CL] Prevent stream eviction by colluding validators
- [CL] Propagate `pol_round` as `valid_round` in assembled blocks
- [CL] On restream, look up block by hash and preserve `round` / `valid_round`
- [CL] Fetch validator set at `certificate_height - 1` in `get_certificate_info`
- [CL] Align `RemoteSigningProvider` Ed25519 verification with Malachite
- [CL] Bound repeated proto fields to prevent unbounded allocation
- [CL] Use checked arithmetic in `total_voting_power()`
- [CL] Account for EL earliest block in `GetHistoryMinHeight`
- [CL] Skip persistence wait during sync when block is already present or height decided
- [CL] Acknowledge `AppMsg::Decided` so sync advertises a new tip
- [CL] Mark undecided block `Invalid` on engine validation errors; persist verdict
- [CL] Surface duplicate Init/Fin proposal parts as `InsertResult::Invalid`
- [CL] Improve EL/CL height-mismatch error with actionable guidance
- [CL] Update backpressure semantics
- [EL] Suppress pool-based pending-tx leaks in RPC middleware
- [EL] Charge EIP-2929 cold account access cost in `CallFrom` subcalls
- [EL] Blocklist SLOADs are unmetered on native value transfers
- [EL] Consume all gas for subcall in static context
- [EL] Charge gas for subcall completion phase
- [EL] Strictly decode ABI parameters in precompiles
- [EL] Implement EIP-2200 sentry for `SSTORE`
- [EL] Apply new-account surcharge via precompiles
- [EL] Extend early-revert penalty to auth reverts in Zero6
- [EL] Drop redundant `SLOAD` charge in `storeGasValuesCall` under Zero6
- [EL] Align `totalSupply` input validation with other precompiles
- [EL] Revert child state when subcall precompile rejects
- [EL] Resolve EIP-7702 delegation when loading subcall target bytecode
- [EL] Check EIP-7702 authorization-list authorities against the denylist
- [EL] `DenylistedAddressError` should not penalize peers
- [EL] Include base fee in payload builder fee totals
- [EL] Use checked arithmetic for cumulative gas accounting in payload builder
- [EL] Panic on missing subcall continuation instead of reverting
- [Shared] Remediate cargo audit advisories
- [Contracts] Capture `Multicall3From` precompile reverts instead of propagating
- [Quake] Validate manifest flags against consensus binary CLI struct; decouple monitoring lifecycle from `clean` and `restart`
- [Spammer] Lift gas-fee caps above testnet base-fee ceiling
- [Spammer] Fix raw tx encoding, TCP backpressure drain, zero-latency warning

### Docs

Full documentation tree at this release: [`arc-node` v0.7.0 docs](https://github.com/circlefin/arc-node/tree/v0.7.0/docs). New or updated topics in this release:

- Add Docker instructions for running an Arc node
- Add single-host monitoring guide for Arc EL + CL

## [v0.6.0]

**Released:** 2026-04-08 -- [release notes](https://github.com/circlefin/arc-node/releases/tag/v0.6.0)

Initial public open-source release of `arc-node`. Baseline for subsequent changelog entries.

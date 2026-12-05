# ADR-0008: Arc Node Telemetry ("Call Home")

| Field         | Value                 |
|---------------|-----------------------|
| Status        | Proposed              |
| Author(s)     | @sergio-mena @melekes |
| Created       | 2026-07-13            |
| Updated       | 2026-08-10            |
| Supersedes    | -                     |
| Superseded by | -                     |

## Context

Circle needs real-time visibility into the health and consensus behavior of
validator nodes it does **not** operate (external partner validators), to feed
internal dashboards and alerting.

Today, Circle's own sentries already observe *consensus-level* data **about**
every validator — including external ones — via the CL RPC endpoints
(`/commit`, `/proposal-monitor`, `/misbehavior-evidence`, `/invalid-payloads`),
because those sentries see and process every validator's messages. What Circle
**cannot** see is data that is only visible *locally on the partner's node*:
for example the node's own software version, its local peer/connectivity view,
and its own view of consensus state and performance.

Additionally, collecting the same data from Circle-operated nodes via direct
RPC will not scale as the network grows. We need to move from pull to push.

Key constraints:

- **No inbound access to partner infra.** Partner nodes are not reachable from
  Circle, and we want to avoid depending on partners exposing RPC endpoints and
  allowlisting Circle.
- **Opt-in, low-friction.** Partners are trusted-but-external. Participation
  must be voluntary. Low-friction means no extra binary/agent or heavy
  operational setup — not minimal data. Call-home is a rich ops disclosure to
  Circle (topology, metrics, ingress source IP, and invalid-payload tx bytes).
  Partner-facing disclosure of that surface is required before enablement.
- **No or minimal consensus impact.** Off the critical path and best-effort:
  drop the bundle on signer timeout; on non-200 follow the status-specific
  Retry and back-off rules (not a uniform "retry next tick"); a telemetry
  failure must be invisible to the node.
- **Attributable / anti-spoofing.** A bundle attributed to validator *X* must
  have originated from *X* (the signature must not be forgeable, or replayable
  from other protocols that share the same key).
- **No keys / no PII.** No private keys and no Personally Identifiable
  Information beyond what ops telemetry necessarily carries. Classify topology
  (`network-state` / config peers), full `/metrics` bodies, ingress source IP,
  and `invalid-payloads` transaction/withdrawal bytes — which carry sender and
  recipient addresses, calldata, and (USDC being native gas) transfer amounts —
  as operational-sensitive data disclosed to Circle on opt-in (see Payload
  format). The ingest data-handling requirements below (retention window,
  least-privilege access, encryption at rest, deletion/export handling) apply
  to the `invalid-payloads` payload bytes as well as to source IP.
- **Partner geo/compliance attestation (ingest).** Ingress may capture source
  IP for sanctioned-region screening. Ingest MUST define retention window,
  least-privilege access — compliance/screening only for source IP;
  incident-response and engineering roles only for `invalid-payloads` bytes
  (not general telemetry readers) — encryption-at-rest expectation, and
  deletion/export handling.
- **Additive / backward-compatible.** Arc is already live; telemetry must ship
  as an opt-in addition, not a breaking change.

This ADR covers the mechanism by which partner (and Circle) validators
voluntarily **push** their node-local telemetry to a Circle-operated telemetry
ingest service — internally referred to as "call home."

## Outcomes / Adoption

V1 partner-visibility succeeds only if external validators enable telemetry.
Define and track:

- Target coverage: TBD (e.g. share of external voting power with telemetry
  enabled); review date: TBD; owner: Circle partner ops.
- Circle enablement actions (docs, partner ops ask, recommended config).
- Operational metric already sketched in Sender observability: telemetry absent
  *and* absent from consensus → node likely down; telemetry absent with
  consensus activity → telemetry disabled or sender issue.

**Opt-in assumption.** V1 assumes partners will enable after disclosure of the
data surface. Falsifiers: partner refusal or policy block after reviewing
topology/metrics/IP/invalid-payload disclosure.

## Decision

Add an **opt-in, in-process telemetry sender** to the consensus binary
(`arc-node-consensus`, crate `malachite-app`) that batches node-local and
consensus performance-related data and pushes it, **signed with the validator's
consensus key**, to a **Circle-operated ingest service (one per network)**. The
ingest service authorizes the sender against the **current** ValSet, verifies
the signature with that same ValSet public key, and durably stores the bundle
before acknowledging it. Downstream systems (time-series store, dashboards,
alerting) consume what ingest persists.

### Architecture

```
  partner / Circle validator node
  ┌───────────────────────────────────────────────────────────┐
  │                                                           │
  │              arc-node-execution (EL)                      │
  │                (read-only, unchanged)                     │
  │                                                           │
  ├─────────────────────── engine-api/IPC ────────────────────┤
  │                                                           │
  │         arc-node-consensus (malachite-app + malachite)    │
  │              + telemetry_sender  [NEW]                    │
  │   hash → sign → envelope → zstd → POST                    │
  └──────────────────────────────┬────────────────────────────┘
                                 │ HTTPS · TLS 1.3
                                 │ zstd(JSON envelope) · signed
                                 ▼   (internet = untrusted hop)
      ┌─────────────────────────────────────────────────────┐
      │  Arc ingest service  [NEW, one per network]         │
      │  current-ValSet auth+verify · persist-then-200      │
      └─────────────────────────────────────────────────────┘
```

> **Scope of this ADR.** This ADR specifies the validator-node
> `telemetry_sender`. The Circle-operated ingest service is described only as
> far as the node depends on it — its internal design and operation are out of
> scope. Ingest-side MUSTs here are node-facing contract requirements; full
> ingest data-handling policy and operations are documented separately.

### Components

| Component | Location | Description |
|-----------|----------|-------------|
| `telemetry_sender` | in-process in `arc-node-consensus` (`malachite-app`) | Best-effort sender; ships node telemetry to the ingest service. |
| Ingest service | Circle-operated, one per network | Authorizes `consensus_address` against the **current** ValSet, verifies the bundle signature with that ValSet public key, decompresses and validates, and durably stores the bundle before returning `200` (persist-then-200). |

### Data collected (V1: CL + process metrics + config)

Two shapes, distinguished by retention semantics:

| Shape | Semantics | Sources | Cadence | Main consumer |
|-------|-----------|---------|---------|---------------|
| **Type-1 — record** | append-only, idempotent on `(validator address, height, category)` | thinned `/commit` (see Payload format), `/invalid-payloads`, `/misbehavior-evidence`, `/proposal-monitor` | per-block / on-occurrence (DB poll, default 5 s) | Circle dashboards and alerting (today via CL RPC from Circle nodes) |
| **Type-2 — snapshot** | upsert on `(validator address, height, category)` | `/consensus-state`; `/network-state` and `/status` **without** duplicated `validator_set`; loopback `/metrics` scrape; config snapshot (once per process start) | shared API poll (default 10 s; config: once per process start) | Arc engineering — troubleshooting; Circle ops dashboards |

Additional fields:

- **Node software version** — one of the original reasons for call-home: a
  node's own running version is not otherwise visible to Circle. Carried in the
  `config` snapshot (see Payload format and the normative `canonical_bundle`
  example).
- **Source IP** — captured at ingress from the TCP connection and stored in the
  ingest envelope (not in the signed record payload), so Circle can run
  compliance checks (for example, sanctioned-region screening).

No private keys. Topology (`network-state` / config peers), full `/metrics`
bodies, ingress source IP, and `invalid-payloads` transaction/withdrawal
contents are operational-sensitive data disclosed to Circle on opt-in.

### Acquisition mechanism

The `telemetry_sender` is **pull-then-push with a persistent cursor**, not a
consensus-event subscriber. On a configurable interval it gathers both data
shapes and pushes them in one signed bundle:

- **Type-1** is read from the node's local `consensus-db`, where it is already
  persisted and height-keyed (`CERTIFICATES_TABLE`,
  `PROPOSAL_MONITOR_DATA_TABLE`, `MISBEHAVIOR_EVIDENCE_TABLE`,
  `INVALID_PAYLOADS_TABLE`). The sender reads all heights after its cursor,
  batches them, and includes them in the bundle. This re-exports the same
  logical data the observability RPCs serve, with deliberate thinning for
  `commit` (signature thinning only); see Payload format.
- **Type-2** is not persisted per height. On the API poll tick the sender
  captures live snapshots from the same in-process sources as the local RPCs
  (`dump_state` / status requests) behind `/consensus-state`,
  `/network-state`, and `/status`, plus a loopback scrape of local `/metrics`,
  with short timeouts. On timeout, channel-full, or busy: omit that category
  for the tick (warn + metric), do not block the tick. Prefer omit-on-busy over
  waiting on the consensus request channel. Loopback metrics scrape: if metrics
  server disabled or scrape fails, omit `metrics` only. Each Type-2 category is
  best-effort; Type-2 failures MUST NOT hold the Type-1 cursor — still POST
  remaining Type-1 (and any successful Type-2). The Type-2 snapshot categories
  (`consensus-state`, `network-state`, `status`, `metrics`) share one
  configurable `api_poll_interval` (default 10 s; `0` disables them). The
  config snapshot is emitted once per process start (retried until ingest
  accepts a bundle that carried it) and again only if the process restarts.

**Cursor and delivery semantics.**
The cursor tracks Type-1 delivery only: it is the last height for which ingest
has acknowledged Type-1 records. The sender advances the cursor only after the
ingest service returns `200 OK`, which the service sends only once the entire
bundle is durably stored (all-or-nothing ACK for that POST). That yields
at-least-once delivery for Type-1, so ingest must handle idempotency and
deduplication (including the rare case where a validator loses its cursor).

Storage keys:

- **Type-1** — keyed by `(validator address, height, category)`. `height` is the
  block height each record pertains to. Append-only and idempotent: re-sending a
  height's records (for example after a cursor loss) is a no-op per record
  stream (category).
- **Type-2** — keyed by `(validator address, height, category)`. `height` is
  the node's consensus height when the snapshot was taken. One API poll tick
  captures several categories at that same height; the `category` component of
  the key keeps them from overwriting each other. Upsert keeps the most recent
  snapshot for a given `(address, height, category)` — for example when the
  chain halts or the node restarts and two ticks stamp the same height for the
  same category. Type-2 rides in the same signed envelope as Type-1: on a
  failed POST the sealed body is retained and re-POSTed (see Retry and
  back-off), so Type-2 is not recaptured until that envelope is accepted or
  discarded. After a long outage the Type-2 snapshots in a sealed body reflect
  the node's state at sign time, not delivery time; downstream consumers MUST
  order by record `height`, not arrival time (see Consequences → Negative).

During an ingest outage the Type-1 cursor does not advance and the sender
resumes from there. Telemetry is non-critical: it tolerates temporary downtime
and must not block consensus (see Cursor write contention and Signer contention
below).

**Cursor storage.**
The cursor lives in a dedicated redb table in `consensus-db` (not `_metadata`,
which is owned by schema migration). A dedicated table keeps the enable/disable
lifecycle independent of migrations. The table is created on open alongside
existing tables — no schema-version bump — so enabling telemetry on an existing
DB is a clean open.

**Cursor write contention.**
redb allows concurrent readers alongside a writer (MVCC), so Type-1 read-only
transactions do not block the consensus writer or other readers. What *does*
serialize with the per-block consensus write is another write transaction —
including the telemetry cursor update. Protect consensus writers: keep the cursor persist as
a tiny one-key write, and use `Durability::None` (or equivalent) for that write
so it does not pay a blocking `fsync` — consensus paths keep
`Durability::Immediate`. The cursor write may still wait for the write lock; it
must not hold the lock long enough to delay consensus. redb has no
try-abort-if-busy `begin_write`, so do not design around skip-on-contention
unless profiling later requires it.

A non-durable cursor commit is made durable by the next durable commit — in
practice the per-block consensus write — so cursor persistence is parasitic on
consensus progress: on an idle or halted chain the cursor can stay non-durable
indefinitely, and an unclean shutdown rolls it back to the value at the last
durable commit. Restart then resends those Type-1 heights, which is exactly the
at-least-once contract above; ingest's `(validator address, height, category)`
idempotency absorbs it. This is a deliberate trade: no `fsync` on the telemetry
path, paid for with occasional duplicate delivery.

The cursor is store-backed only: each tick re-reads it from `consensus-db`. After
ingest returns `200`, the sender persists the new cursor; if that write fails,
the next tick still sees the old value and may resend the same Type-1 heights
(at-least-once; ingest must dedupe). There is no separate in-memory cursor that
advances ahead of the store. A telemetry failure or delayed cursor persist must
remain invisible to node operation.

**Enablement and cursor lifecycle.**
On first enable, the sender initializes its cursor to the node's current height
— no historical backfill. On disable, the cursor is discarded; a later
re-enable starts fresh from the then-current height. The disabled window is not
backfilled, which is consistent with opt-in, best-effort telemetry (and older
records may have been pruned anyway). Call-home cannot reconstruct pre-enable
or disabled-window incidents; operators must rely on sentry-observed consensus
data for those windows. This is intentional for opt-in best-effort telemetry.

**Why pull-then-push, not event subscription.**
Type-1 data is already in `consensus-db`, so a cursor read is naturally
batched, restart-safe, and mostly off the consensus message path: short
read-only transactions; redb's MVCC lets readers run alongside the single
writer (see Cursor write contention). Resource contention should still be
measured under load.

Subscribing to the internal consensus event stream (`AppMsg`) would lower
latency but couple the sender into the critical path for no real benefit at
telemetry cadence.

**Pruning vs. cursor.**
Diagnostic tables share a retention window
(`ProdPruningService::prune_historical_certs`; pruning off by default). If the
cursor lags past the retain height (for example after a long ingest outage),
rows can be pruned before they ship. We reject both gating pruning on the
cursor (a stuck sender would grow the DB unbounded) and requiring retention to
exceed max lag (operational burden for an opt-in feature). Instead, if the
cursor is below the earliest retained height, the sender warns, increments a
gap metric, and advances to the earliest available height — gaps are visible; a
lagging sender cannot wedge the node.

### Authentication and integrity — consensus key

The trust anchor is the on-chain validator set (ValSet); no separate PKI
(Public Key Infrastructure) is introduced.

Each telemetry bundle is signed with the validator's **consensus key**. The
bundle carries the validator's consensus address and an **anchor height** — the
node's current consensus height at sign time. Type-1 records in the same bundle
may cover a contiguous height range at or below the anchor.

Ingest uses the **current** ValSet for both authorization and signature
verification — there is no separate lookup at the anchor height. **Current**
means the validator set at chain head. Because both sides resolve it from the
same on-chain source, an identical block yields an identical set; the residual
divergence is *timing*, not data — the sender's node and ingest's EL RPC node
observe head at different moments, so a newly added or key-rotated validator can
be accepted locally and rejected by ingest until ingest's view catches up. That
window is bounded by the pause-and-re-check loop below, not by this section.

Both the telemetry sender and the ingest service obtain that set from the same
on-chain source: the EL **`ValidatorRegistry`** predeploy at the fixed address
`0x3600000000000000000000000000000000000002` (identical on every Arc network —
see `scripts/genesis/addresses.ts` and `crates/eth-engine/src/constants.rs`),
via `getActiveValidatorSet()`. The CL reads it with an `eth_call` (not the
Engine API) through `EthereumAPI::get_signing_validator_set(consensus_height)`,
which pins the call to block `consensus_height - 1` — the set active at height
H is the one committed after executing H-1. Ingest reads the same contract and
function over EL RPC. There is therefore no independent ingest-side validator
list: given the same block, both sides decode the same membership and public
keys.

1. **Authorize:** `consensus_address` MUST be in the **current** ValSet. Ingest
   rejects bundles from addresses not in that set. An exited validator — or a
   key recovered from a decommissioned node — must not be able to mint fresh
   bundles.
2. **Verify** Ed25519 against that same current-ValSet public key for
   `consensus_address` (integrity of the sealed octets — not a second membership
   check).

V1 has no historical backfill of senders: a node that enables telemetry starts
from its then-current height; it does not ship a backlog of pre-enable heights.
Only current ValSet members can produce an accepted bundle — trust comes from
consensus identity, with no API keys or certificates to manage. Ingest does
**not** need historical ValSets for telemetry auth.

- Bundle includes signed `signed_at_unix` (Unix seconds at sign time). In V1
  this field is **informational only**: ingest MUST NOT reject or otherwise
  gate acceptance on its value.
- After a successful sign, the sender retains the sealed wire body and
  **re-POSTs the same octets** on retriable failures
  (429 / 408 / 5xx / transport) — it does **not** call `sign_bytes` again for
  that bundle. `signed_at_unix` and the anchor height are fixed for the
  lifetime of the sealed body.
- Ingest MUST reject (terminal) bundles whose `consensus_address` is not in the
  **current** ValSet.
- When the sender observes that its `consensus_address` is no longer in the
  current validator set: **pause** and re-check membership on a slow interval.
  **Resume** when the validator set again includes `consensus_address` — return
  to normal ticks on the next slow-interval check; no process restart required.
  Do **not** permanently self-disable — once the address is out of the current
  set, ingest will reject every POST, so there is no authorized backlog left to
  drain. Pause is in-process sender state; `telemetry.enabled` remains the
  operator toggle (restart-required) for deliberate enable/disable.

No Malachite trait change is required for V1: the engine never produces or
verifies application data, so an `app_data` purpose on Malachite's `Signer` /
`Verifier` would have had no consumer there.

**Why a domain tag (anti-spoofing).**
The same consensus key also signs votes, proposals, and proposal-part hashes.
Without a domain tag, a signature over a bare digest could be replayed as a
consensus message (or the reverse). Prefixing the digest with
`arc/telemetry/v1\0` binds the signature to telemetry so it cannot verify under
another protocol that shares the key.

Note: votes and proposals today have **no** domain tag — they rely on distinct
protobuf encodings alone. A collision/replay against those encodings is
extremely unlikely, but it is a pre-existing gap (not introduced by this ADR).
Adding domains to votes/proposals is desirable and tracked separately; out of
scope here.

**Signing procedure.**
The signed preimage is:

```
arc/telemetry/v1\0 || sha256(canonical_bundle)   # 17 + 32 = 49 bytes
```

The trailing NUL stops a future tag such as `arc/telemetry/v10` from
prefix-matching `v1`.

`canonical_bundle` is the compact JSON bytes of the logical unsigned bundle as
serialized by the sender (in Rust: `serde_json::to_vec`). Those exact octets are
what the node hashes, signs, and ships. Ingest does not re-serialize for
verification, so key order is not a cross-language contract.

**Wire format.**
The HTTPS request body is a single zstd-compressed JSON **envelope**:

```json
{ "bundle": "<base64>", "signature": "<base64>" }
```

- `bundle` is standard Base64 of `canonical_bundle` (opaque sealed octets — not
  nested JSON on the wire).
- `signature` is standard Base64 of the Ed25519 signature over the 49-byte
  preimage above.
- Inside `canonical_bundle`, Type-1 (and any Type-2) payloads are carried as a
  JSON array of per-height records so one POST can cover a height range.
  Ingress verifies the envelope, then explodes the batch into one stored record
  per `(height, category)` so downstream processing is uniform for single
  records and ranges.

Normative V1 JSON example for the logical unsigned bundle
(`canonical_bundle` before Base64 / envelope wrapping):

```json
{
  "consensus_address": "<hex>",
  "chain_id": 5042,
  "height": 123456,
  "schema_version": 1,
  "signed_at_unix": 1710000000,
  "records": [
    { "category": "commit", "height": 123450, "payload": { } },
    { "category": "consensus-state", "height": 123456, "payload": { } },
    { "category": "config", "height": 123456, "payload": { "node_software_version": "0.6.0" } }
  ]
}
```

V1 has no `node_id` field; ingest partitions/dedups on `consensus_address`.
`signed_at_unix` is present and signed with the bundle but is informational
only in V1 (see Authentication and integrity).

Ingest therefore does **not** re-canonicalize for verification:

1. Decompress and parse the outer envelope.
2. Base64-decode `bundle` and `signature`.
3. Resolve `consensus_address` in the **current** ValSet (terminal if absent).
4. Verify Ed25519 over `arc/telemetry/v1\0 || sha256(decoded_bundle_bytes)`
   against that current-ValSet public key.
5. Only on success, JSON-decode the verified bytes into the logical bundle.
6. Further checks (reject before persist):
   - **Do not** reject on `signed_at_unix` in V1 (informational only).
   - **Require** `bundle.height >= max(records[].height)` for every record
     (Type-1 and Type-2). The anchor is the upper bound on claimed heights
     (not a ValSet lookup key).
   - **Advise** (optional harden later): for `category == "commit"`, record
     heights form a contiguous `[min..=max]` with no holes. Do **not** require
     gaplessness across the whole `records` array — optional Type-1 categories
     are sparse, Type-2 snapshots sit at the anchor while Type-1 may cover a
     lower window, and snapshot-/config-only bundles have no Type-1 range.
     Cross-bundle gaps (for example after pruning jumps) are expected.

Signature check is over the sealed octets the sender produced; JSON parsing and
height checks are after auth+verify. No Rust ↔ Go digest recomputation
contract is required.

The signed bundle always includes `consensus_address`, `chain_id`, `height`, and
`schema_version`, which bind a signature to one validator and one chain.
`signed_at_unix` is signed but informational in V1 and does not bound freshness
— see Consequences → Negative and Alternatives Considered.

**Separation from other `sign_bytes` callers.**

- The domain-prefixed preimage is not a consensus vote / proposal / proof
  preimage → a telemetry signature cannot verify as consensus, and vice versa.
- It is also not a bare 32-byte Keccak256 proposal-part hash (the telemetry
  preimage is 49 bytes and starts with the telemetry tag).
- A different domain prefix would be used by any future Arc app that shares the
  consensus key.

**Signer contention vs. the consensus critical path.**
Telemetry reuses the same `SigningProvider` / remote-signer path as votes and
proposals, so a naive `sign_bytes` *could* contend for the signer and delay
voting — even when the sender runs on its own task, because the shared backend
(local key or remote signer / HSM) is the bottleneck, not the tokio task.

To keep telemetry off the consensus critical path:

1. **Tick interval and bundle size.** Choose `db_poll_interval` carefully
   (default ~5 s) so telemetry signs as rarely as practical while still keeping
   each compressed bundle at a reasonable size. Fewer ticks → fewer
   `sign_bytes` calls; larger batches → bigger POSTs. The default balances
   signer load against payload size and ingest lag.
2. **Telemetry-specific signing policy.** Telemetry signing uses a short timeout
   (tens to hundreds of milliseconds) and **zero retries**. It must not share
   the remote signer's production retry loop or its long default timeout, which
   exist to protect consensus liveness, not best-effort telemetry. Keep each
   sign short/fast; do not invent host-side abort of in-enclave crypto.
   Because the host cannot abort in-flight enclave crypto, the client deadline
   bounds how long *telemetry* waits, not how long consensus may wait behind
   it. The residual delay for consensus is at most one in-flight telemetry sign
   of a single fixed-size preimage, bounded by how long the signing backend
   takes to complete that one operation — not by the telemetry client deadline,
   which the host cannot use to free the backend. That backend sign is
   typically low single-digit ms, well inside configured consensus step timeouts
   such as `timeout_propose`, but the bound is a measured property of the signer
   rather than a client-side setting. Instrument signer queue wait and sign
   latency, labelled by caller, so this is measured rather than assumed.
3. **Optional dedicated remote-signer client.** Where useful, telemetry may use
   a separate gRPC channel to the remote signer with concurrency capped at one
   and an aggressive deadline, so telemetry RPCs cannot queue behind or starve
   consensus RPCs on a shared client. This is optional for V1 if (1)–(2) are in
   place; revisit if measured signer latency shows residual interference.

An in-process “skip if consensus is already signing” gate is **not** a V1
requirement: it does not address the contention that matters (telemetry holding
the signer when consensus is about to sign). Revisit only if a flamegraph shows
signer contention in practice.

Under signer load or timeout the sender drops the bundle (best-effort) rather
than blocking a vote or proposal.

#### V2 (future)

To let non-validating nodes (sentries, full nodes) send telemetry, a validator
**delegates** signing authority to a node key. Two mechanisms are on the table;
we do not need to choose now:

- **Off-chain delegation.** The validator generates a signature that certifies a
  delegate public key with a one-off `arc` CLI; the delegation is provisioned to
  the non-validating node, which signs its bundles with the delegate key. The
  ingest service verifies that the delegation chains back to a ValSet member.
- **On-chain delegation.** The delegation is recorded on-chain, so the ingest
  service resolves it from chain state the same way it resolves the ValSet — no
  separate distribution of delegation artifacts. Operationally simpler at the
  ingest endpoint.

**Bundle identity fields.**
V1 signed identity fields are `consensus_address` and `chain_id` (no
`node_id`). `consensus_address` is the ValSet auth anchor and the ingest
partition/dedup key; `chain_id` is the EVM / Arc chain id (e.g. mainnet
`5042` — which network the bundle claims). Source IP is added at ingress on
the unsigned wire envelope, not in the signed identity fields. `node_id` is
introduced in a schema-version bump for V2-delegation when the delegate key
diverges from `consensus_address`. Including `consensus_network_id` (to
differentiate forks that may share a `chain_id`) is deferred to V2.

### Ingest topology

**One ingest endpoint per network** (mainnet / testnet / devnet). Networks are
isolated: load or incidents on one network cannot affect telemetry collection on
another. A node therefore targets the endpoint of the network it runs on, and
the added operational multiplicity is accepted.

**Abuse protection.**
**Current** ValSet membership is the primary gate: only addresses in the live
set can produce bundles ingest will accept, and that set size is bounded. The
same current-ValSet entry supplies the public key for signature verification —
there is no historical-ValSet path that would widen the eligible sender
population. Per-validator throughput is
predictable: ≤4 Type-1 records per height (one per category —
`commit`, `proposal-monitor`, `misbehavior-evidence`, `invalid-payloads`; each
source table holds at most one row per height), plus a small constant number of
Type-2 snapshots per API poll (`consensus-state`, `network-state`, `status`,
`metrics`; `config` once per process start and again only after a restart).
Ingress enforces a per-`consensus_address` rate limit (exact threshold TBD; on
the order of 200 records/s — well above any legitimate burst, catches a runaway
sender without affecting normal operation).
V2-delegation non-validator nodes will require tighter per-key quotas since
the key set is no longer bounded by ValSet size.

**Sender observability.**
The sender emits no in-band signal when telemetry is disabled or the node goes
down — it simply stops sending. Circle correlates telemetry absence with sentry
data, which independently observes every validator's consensus participation
(votes, proposals). Circle-side monitoring alerts on the combination: telemetry
absent *and* absent from consensus → node likely down; telemetry absent with
consensus activity visible → telemetry disabled or sender issue.

### Transport and encoding

HTTPS over TLS 1.3 (the internet is treated as an untrusted hop). Pure push
model: the node periodically sends; it never receives commands back other than
HTTP status codes. Best-effort with drop-under-pressure; never blocks consensus
progress.

**Endpoint.**
One ingest hostname per network, e.g. `{mainnet,testnet,devnet}.telemetry.arc.io`
(see Ingest topology). There is **no** shared default hostname that could send
to the wrong network: when telemetry is disabled, the endpoint is unset; when
enabled, the node selects the URL for its network (built-in map and/or
`telemetry.endpoint` override for staging / private nets).

**Wrong-network detection.**
The signed bundle already includes `chain_id`. Ingest for a given deployment
must reject bundles whose `chain_id` does not match that deployment, returning a
clear client error so a misconfigured node fails fast rather than looking like a
signature or ValSet problem. Consensus keys must not be shared across networks
in general; ValSet key disjointness is a backstop, not the primary check for a
wrong-endpoint misconfiguration.

**Flush cadence.**
Two configurable intervals: `db_poll_interval` (default ~5 s) for Type-1 DB
reads, and `api_poll_interval` (default ~10 s) for the shared Type-2 API
snapshot set. Each DB tick may POST one signed envelope that also carries any
due Type-2 records (and a pending config snapshot).

**Retry and back-off.**
The Type-1 cursor advances only on `200`. After sign + compress succeeds, the
sender keeps the sealed wire body and repeats that POST on retriable failures
(no second `sign_bytes` for the same bundle). On other statuses:

- **429:** honor `Retry-After` when present (clamped to a sane maximum so a
  misconfigured header cannot silence a node indefinitely); otherwise
  exponential back-off with jitter. Re-POST the same sealed body.
- **5xx / transport errors / 408:** exponential back-off with jitter. Re-POST
  the same sealed body. Proxies and load balancers commonly emit `408` when a
  body upload stalls; treat it as retriable transport, not a terminal client
  error.
- **Other 4xx (excluding `429` and `408` — 400, 401, 403, 413, wrong-`chain_id`,
  not in current ValSet, verify miss):** terminal — the bundle can never be
  accepted. Discard the sealed body. Do not rebuild + re-sign the same content
  in a tight back-off loop: log at `warn`/`error`, increment a failure metric,
  and back off to the maximum interval so a misconfigured node stops consuming
  `sign_bytes` on the shared signer. A not-in-current-ValSet rejection MUST
  trigger the pause-and-re-check path (see Authentication and integrity).
  Oversized bodies are
  mitigated by the sender's own caps: `telemetry.max_bundle_bytes`
  (compressed-body cap, whose default MUST sit below ingest's documented body
  limit) and `max_heights_per_bundle` (default 64, which splits large backlogs
  across ticks). If a bundle still exceeds `max_bundle_bytes` at
  `max_heights_per_bundle = 1`, the sender MUST drop the offending record(s)
  for that height — Type-1, or an oversized Type-2 `metrics` body — logging at
  `warn` and incrementing a metric. Dropping a Type-2 category never holds the
  tick or the other categories (see Acquisition mechanism). If any Type-1
  record for the height survives, rebuild and POST the remainder; on `200` the
  cursor advances past that height — the `200` attests that ingest durably
  stored what was sent, not that it received every record the height
  originally held. If no Type-1 record survives for a height that was due this
  tick, that height is permanently undeliverable (the next tick re-reads the
  same oversize record), so the sender MUST log at `warn`, increment the gap
  metric, and advance the cursor past that height without a `200` — the same
  escape used when the cursor
  falls below the earliest retained height (see Pruning vs. cursor). Skipped
  heights are lost for telemetry (best-effort); an undeliverable height MUST
  NOT wedge Type-1. Because `413` is terminal and the cursor otherwise
  advances only on `200`, a `max_bundle_bytes` at or above
  ingest's limit wedges Type-1 until an operator intervenes; the escape is a
  `telemetry.enabled` disable/re-enable cycle, which discards the cursor and
  resumes from the then-current height (see Enablement and cursor lifecycle),
  losing the backlog. Automatic `413` recovery is out of scope for V1.

Jitter avoids synchronized retry waves when many validators share an ingest
outage and the server does not send distinct per-validator `Retry-After`
values. Type-1 survives restarts in `consensus-db`. A sealed in-flight body
does not survive process restart — after restart the sender builds and signs
a new envelope (Type-2 included) on the next tick.

**Crate dependencies.**
The sender needs HTTPS and zstd. Enable `rustls` on `malachite-app`'s existing
`reqwest` dependency (already done in `eth-engine`, `engine-bench`, and
`snapshots` — no new third-party crate, only this binary). Promote `zstd` from
a `malachite-app` dev-dependency to a workspace + production dependency.

### Schema versioning

Each message carries a simple **monotonic integer** schema version (1, 2, 3, …)
for forward extensibility.

### Payload format

V1 reuses CL RPC JSON shapes where they already answer ops questions, with
deliberate thinnings and a small set of additive snapshots.

#### Type-1 records

| Category | Source schema | Notes |
|----------|---------------|-------|
| `commit` | `/commit` RPC response, **thinned** | See Commit thinning below |
| `proposal-monitor` | `/proposal-monitor` RPC response | Unchanged |
| `misbehavior-evidence` | `/misbehavior-evidence` RPC response | Unchanged |
| `invalid-payloads` | `/invalid-payloads` RPC response (full embedded payload) | Includes `transactions` and `withdrawals` — see below |

**Commit thinning — omit per-vote signatures.**
The `/commit` RPC carries a full `signatures[]` of `{address, signature}`
(Ed25519 blobs). Telemetry does **not** ship those signature bytes. Call-home
trust is the **bundle** signature against the ValSet; ingest does not
re-verify historical commit certificates vote-by-vote for ops dashboards.
Shipping N×~64 B of crypto per height does not scale.

**`invalid-payloads` — keep transactions and withdrawals.**
The RPC type embeds `payload: Option<ExecutionPayloadV3>`, including full
`transactions` and `withdrawals`. Telemetry **ships them**: an invalid payload
is a proposed execution payload the proposer already gossiped to peers, and the
bytes are needed to debug why the engine rejected it. This is an explicit
ops-sensitive disclosure (partner enablement must cover it). Omitting them was
considered and rejected — see Alternatives Considered.

#### Type-2 snapshots (additive)

| Category | Source | Cadence | Purpose |
|----------|--------|---------|---------|
| `consensus-state` | `/consensus-state` RPC | `api_poll_interval` (default 10 s) | Live vote keeper, round/step; **sole Type-2 carrier of `validator_set`** |
| `network-state` | `/network-state` RPC, `validator_set` stripped | same | Peers, scores, topics, topology (incl. live listen addr / peer multiaddrs) |
| `status` | `/status` RPC, `validator_set` stripped | same | Sync health for *this* node: `sync_state`, height, db earliest/latest window, pending proposal parts, undecided blocks; includes the node's public key |
| `metrics` | Loopback scrape of local `/metrics` | same | Process-local Prometheus text Circle cannot see from sentries alone |
| `config` | Runtime config snapshot | once per process start (again only after restart) | Configuration compliance; includes node software version |

**Validator set once.**
`consensus-state`, `/network-state`, and `/status` each carry a
`validator_set` in the RPC responses. Shipping it three times per Type-2 tick
would dominate payload size on large sets. Telemetry keeps `validator_set`
only on `consensus-state` and strips it from `network-state` and `status`
before encoding.

**`metrics` — full loopback scrape.**
V1 scrapes the node's local Prometheus exposition over loopback
(`http://127.0.0.1:{metrics_port}/metrics`) and ships the text body as a JSON
record `{"body": "<scrape text>"}`. The scrape stays on-host even when the
metrics server binds `0.0.0.0`. Treat enabling telemetry like exposing
`/metrics` to the configured ingest endpoint. A curated digest remains a later
size optimization if payload growth becomes a problem.

**`config` snapshot fields (V1).**
Moniker, pruning config, signing mode (`"local"` / `"remote"` only — never
remote-signer endpoints or TLS paths), full consensus config (including P2P
`listen_addr` and `persistent_peers` as configured), execution, value-sync,
and runtime. The telemetry ingest URL and secrets stay out. Live P2P
connectivity continues to appear separately in `network-state`.

This remains mostly a source-swap (RPC / local metrics → sender push), not a
new schema family. Protobuf may come later for efficiency.

**Consumer ordering.** Ingest and downstream dashboards MUST index and display
telemetry by `(consensus_address, height, category)`, not by arrival time. Type-2
upserts at a given height; a bundle delivered late (for example after a long
outage) carries snapshots from sign time, not delivery time.

### Scope (V1 / MVP)

- **Validators only** — both external partners and Circle-operated.
  Non-validating nodes are deferred to **V2-delegation**.
- **CL-primary.** V1 ships from `arc-node-consensus`. `arc-node-execution` is
  unchanged for MVP. EL Prometheus (state-root timing, EL JSON-RPC load, etc.)
  is **V2-EL-scrape / opt-in**: needed for partner/external execution-layer
  incidents, but it is a separate process, a different scrape surface, and a
  larger privacy/ops concern. Do not block V1 on an EL bridge; if pursued, it
  needs its own signing/auth story (`arc-node-execution` has no consensus key)
  and may warrant an ADR addendum.
- **CL RPC-derived data + loopback CL `/metrics` scrape + status + config.**
  The CL metrics scrape closes Circle ops gaps that Type-1 records alone cannot
  (build/finalize/engine/RPC/signer latency, sync fell-behind, and the rest of
  the process registry). EL scrapes remain **V2-EL-scrape / opt-in**.
- **Off by default.** Enabled by `telemetry.enabled = true` in
  `malachite-app` config (restart required). No hardfork needed — telemetry is
  purely outbound, adds no consensus-state or block-validity logic, and is
  fully reversible.

## Consequences

### Positive

- **No new PKI.** Reuses the on-chain ValSet as the trust anchor — no CA, no
  cert lifecycle, no Circle-managed per-partner secrets or revocation state.
- **Designed for no consensus impact.** Best-effort, opt-in, and reversible;
  signing is infrequent and short-timeout (residual delay: at most one
  in-flight telemetry sign of a fixed-size preimage ahead of a vote/proposal,
  bounded by how long the signing backend takes to complete that one operation —
  measured and instrumented by caller — not by the telemetry client deadline),
  retriable POST failures re-use the sealed body without another `sign_bytes`,
  and cursor DB writes stay tiny/fast (`Durability::None`) so telemetry must
  not affect liveness or safety when implemented as specified.
- **No extra software for partners.** Built into the CL they already run — a
  config flag, not a new agent/binary.
- **Fills the visibility gap.** Captures node-local data (version, local
  peer/consensus view, sync status, process metrics, configured P2P topology)
  Circle cannot obtain from its own sentries.
- **Bounded payload growth where it matters.** Commit rows omit per-vote
  signature blobs; the validator set is shipped once per Type-2 tick (on
  `consensus-state` only). Metrics ship a full loopback scrape for operational
  fidelity; curation remains available later if size becomes an issue.
  `invalid-payloads` keep full `transactions` / `withdrawals` for debugging
  (ops-sensitive; see Alternatives).
- **Network isolation.** Per-network ingest endpoints prevent cross-network
  interference.

### Negative

- **No freshness or replay bound in V1.** `signed_at_unix` is signed but not
  enforced, and V1 does not enforce a maximum anchor age, so ingest accepts a
  captured bundle indefinitely and accepts arbitrarily stale anchors from a live
  validator. Acceptable for V1 because Type-1 keys are append-only and
  idempotent on `(address, height, category)` — a replay is a no-op on its
  historical key. Type-2 keys upsert on the same tuple, so a replay could
  overwrite a newer snapshot at that height with older content; the practical
  effect is small (the bytes were published by that validator at that height).
  Residual costs are ingest write volume and arrival-ordered consumers. Opt-in
  best-effort telemetry accepts this trade (see Alternatives Considered).
- **Stale Type-2 after outage.** A sealed body repeated across a long ingest
  outage carries Type-2 snapshots from sign time, not delivery time. With no
  freshness bound, that window is unbounded; consumers must order by record
  `height` (see Cursor and delivery semantics).
- **Arc-owned domain-tagged preimage.** The telemetry domain tag lives in Arc,
  not Malachite (the engine never consumes app data). Arc must keep the preimage
  layout correct so signatures cannot be spoofed across protocols.
- **New production dependencies for an off-by-default feature.** The sender
  pulls a TLS stack (`rustls`) and a compression library (`zstd`) into the
  consensus binary; both are linked whether or not telemetry is enabled.
- **Validators-only in V1.** Sentries/full nodes need the V2-delegation
  mechanism.
- **Best-effort gaps.** Drop-under-pressure means telemetry may have temporary
  holes (acceptable for observability).
- **Ops-sensitive invalid-payload bytes.** Shipping full `transactions` /
  `withdrawals` on `invalid-payloads` aids debugging but enlarges the partner
  disclosure surface and can produce oversized Type-1 records (V1 treats `413`
  as terminal).
- **New Circle-run infra.** An ingest service must be built and operated, per
  network.
- **Current ValSet access.** Ingest must know the **current** ValSet to
  authorize senders and verify signatures — no historical ValSet lookup for
  telemetry.

### Neutral

- **Push-only.** Circle pulling on-demand is considered unfeasible; acceptable
  for periodic telemetry.
- Schema evolves via the integer version field.

## Alternatives Considered

1. **Query proxy (pull).** A Circle-operated reverse proxy that reaches into
   partner RPC endpoints (partners allowlist Circle NAT IPs).
   *Rejected:* requires partners to expose RPC and maintain allowlists, requires
   partners setting up ad-hoc HTTPS certificates, and scales operationally worse
   than push.
2. **Standalone partner agent (sidecar).** A separate binary that partners
   install to poll their node and phone home.
   *Rejected:* adds a binary partners must install, operate, and upgrade —
   friction we want to avoid.
3. **Mutual (two-way) TLS.**
   *Rejected:* heavy operational burden for partners (CA, certificate issuance,
   rotation, expiry).
4. **Per-partner API key (SaaS-style).**
   *Rejected:* Circle-managed secret distribution and revocation state, plus
   extra admin/config/storage burden; the consensus key already exists and is
   the natural, self-authenticating identity.
5. **JWT-style signed authorization string** carrying `(partner-id, incarnation)`,
   signed by a Circle-managed key, with `incarnation` enabling revocation at
   ingest.
   *Rejected* in favor of consensus-key signing — no separate Circle-managed
   signing key or revocation state needed; the chain's ValSet is the source of
   truth.
6. **p2p node-version gossip.** Peers exchange node versions over libp2p; Circle
   reads them transitively.
   *Rejected:* over-engineered for the version-reporting use case relative to
   including the version in the telemetry bundle.
7. **Rely solely on Circle sentries' existing view.**
   *Insufficient:* sentries see consensus data *about* validators but never
   node-local data (version, local peer view) — the exact gap this feature
   closes.
8. **Separate redb (or other store) for telemetry / dual-write of Type-1.**
   *Rejected for V1:* Type-1 is already in `consensus-db`. A second store would
   mean a dual-write on the consensus path (worse than shared-DB reads) or a
   post-hoc copy that still races with pruning. Prefer short read-only
   transactions on a timer; if measured contention is material, revisit with
   profiling — do not pre-emptively add a second durable store.
9. **[RFC 8785](https://www.rfc-editor.org/rfc/rfc8785) JSON Canonicalization
   Scheme (JCS) for wire and/or digest.**
   *Rejected for V1:* unnecessary once the sealed octets travel on the wire
   (ingest hashes the decoded `bundle` field as-is). Adopting JCS would add a
   dependency in the consensus binary (for example `serde_json_canonicalizer`)
   and JCS number rules that coerce values through IEEE doubles, with no
   verification benefit over house-canonical sender bytes.
10. **Nested JSON bundle on the wire; ingest re-canonicalizes before verify.**
    *Rejected:* forces a Rust ↔ Go digest recomputation contract (key order,
    whitespace, number encoding). Shipping Base64 of the exact signed octets
    lets ingest verify first and parse JSON only after auth.
11. **Non-JSON digest encoding (protobuf / CBOR) with JSON only as transport.**
    *Deferred:* stronger for hashing, but adds a second schema for V1 when CL
    RPC JSON shapes are already the payload source.
12. **Ship full `/commit` signature blobs in telemetry.**
    *Rejected for ops telemetry:* the bundle is already signed with the
    consensus key; ingest does not need per-vote Ed25519 bytes to build
    participation dashboards. Full sigs dominate payload size as N grows.
13. **Ship only a curated CL Prometheus digest (no full scrape).**
    *Rejected for V1:* selecting and reducing series adds sender complexity and
    can omit the exact series needed during an incident. V1 scrapes loopback
    `/metrics` and wraps the text as `{"body": "..."}`. Operators should treat
    that as exposing `/metrics` to ingest. EL scrapes remain **V2-EL-scrape /
    opt-in**; a curated CL digest remains a later size optimization.
14. **Duplicate `validator_set` on every Type-2 snapshot.**
    *Rejected:* `/consensus-state`, `/network-state`, and `/status` each carry
    the set in RPC form. Telemetry keeps it only on `consensus-state`.
15. **Omit P2P `listen_addr` / `persistent_peers` from the config snapshot.**
    *Rejected:* ops needs configured topology for compliance and incident
    response; live connectivity already appears in `network-state`. Secrets
    (remote-signer endpoints/TLS, telemetry ingest URL) stay omitted.
16. **Omit Type-1 `commit` rows once metrics and `/status` are shipped.**
    *Rejected:* metrics and status are aggregates / live snapshots; they cannot
    reconstruct per-height proposer history, missed-signature matrices, or
    consecutive miss streaks. Thinned commits remain the durable participation
    timeline. Commits are also the dense height signal used to acknowledge
    Type-1 cursor advancement.
17. **OTLP push / Prometheus remote_write for Type-2/metrics.**
    *Rejected for V1:* would still need ValSet-authenticated attribution and a
    custom trust story for partner validators; embedding CL RPC JSON + a
    loopback `/metrics` scrape in one signed zstd envelope keeps a single
    auth/path for Type-1 and Type-2. Revisit if a metrics-only partner surface
    is needed later.
18. **Omit `transactions` / `withdrawals` from Type-1 `invalid-payloads`.**
    *Rejected:* stripping them would shrink disclosure and payload size, but an
    invalid payload is already a proposed execution payload gossiped to peers,
    and the bytes are needed to debug engine rejections. V1 ships the full
    embedded payload; partner disclosure must cover it. Size blow-ups are
    mitigated by bundle size caps; further recovery is out of scope for V1.
19. **Enforce `signed_at_unix` skew window and maximum anchor age at ingest.**
    *Deferred to V2:* would reject sealed bodies held across long outages and
    cap stale anchors from live validators. Type-1 keys are append-only and
    idempotent — replays are no-ops on historical keys. Type-2 keys upsert, so
    a replay could replace a newer snapshot with older content at the same
    height; the practical effect is small. Residual risk is ingest write
    volume and arrival-ordered consumers. The field is retained signed so a
    later schema version can enforce a window without a format change (see
    Deferred / Open Questions).

## Deferred / Open Questions

- **Enforcing `signed_at_unix` (replay window) and a maximum anchor age** —
  *deferred to V2.*

  V1 signs `signed_at_unix` but does not gate on it, and does not enforce a
  maximum anchor age, so there is no staleness bound. The field is retained
  signed so a later schema version can enforce a skew window without a format
  change; the sender-side interaction (a sealed body repeated across a long
  outage ages toward that window) is what makes V1 enforcement premature.

- **Automatic oversize / 413 recovery** — *deferred to V2.*

  V1 documents sender-side omit-and-POST and the manual disable/re-enable
  escape for a misconfigured `max_bundle_bytes`. Automatic recovery ladders are
  out of scope (see Retry and back-off).

- **V1 builds the full surface before validating opt-in**

  Cursor durability, pruning gaps, full metrics scrape, and dense Type-1 all
  ship in code before proving partners enable call-home or that ingest value
  exceeds sentry-only ops. The engineering bet remains open until adoption
  metrics land (see Outcomes / Adoption).

- **Shared remote-signer path breaks the short-timeout promise**

  Optional dedicated remote-signer client for V1 leaves telemetry on the shared
  provider's long timeout/retry loop; a host-side wait does not free the
  backend, so vote/proposal signing can still be delayed.

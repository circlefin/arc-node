# ADR-0007: Stable Block Times

| Field         | Value          |
|---------------|----------------|
| Status        | Draft          |
| Author(s)     | @cason         |
| Created       | 2026-08-05     |
| Updated       | 2026-09-07     |
| Supersedes    | -              |
| Superseded by | -              |

## Context

Arc is configured to produce blocks with a target block duration `T = 500ms`.
As a result, in the common case, i.e., in the absence of faults or asynchrony,
Arc is expected to produce two blocks per second, on average.
We refer to as **stable block times** the mechanism adopted to produce blocks
at a consistent rate, with a configured interval `T`.

The stable block times mechanism was introduced for the sake of debugging, as
it slows down the network and gave it a predictable pace.
For almost a year of operation, the [designed mechanism](#current-design)
worked well, and it has become part of the expected behavior: Arc produces one
block every `500ms`, on average.

More recently, node operators have reported some
[undesired behavior](#mainnet-evidence) that was linked to the
stable block times mechanism.
In short, while nodes start consensus heights at the configured rate,
they are getting desynchronized from each other in a systematic way.
In particular, a few validators — which we call _laggards_ — are affected by
this effect, with two main consequences.
First, they often do not vote to finalize blocks.
Second, when one of them becomes the proposer, other validators report longer
delays for receiving the proposed blocks.

Given that the designed stable block times mechanism is not working well, this ADR
should lead to two design decisions:

1. Is implementing a more robust stable block times mechanism for Arc `mainnet`
   worth the effort?
2. What algorithm should be adopted in order to implement stable block times
   without producing _laggards_?

### Outline

The remainder of this ADR is organized as follows:

- [**Current Design**](#current-design): the stable block times mechanism
  currently implemented in Arc, and its issues.
- [**Why Stable Block Times**](#why-stable-block-times):
  addresses design question (1).
- [**Design Approaches**](#design-approaches): addresses design question (2).
- [**Decision**](#decision) and [**Consequences**](#consequences): 
  outcome once a choice is made, pros and cons of the choice.
- [**Detailed Solution**](#detailed-solution): specification of the chosen
  approach for stable block times.
- [**Alternatives Considered**](#alternatives-considered): concrete solutions
  evaluated for each design strategy.
- [**A.1**](#a1-the-case-for-stable-block-times): Appendix, extended
  cost-benefit analysis.
- [**A.2**](#a2-how-other-chains-approach-this): Appendix, how other chains
  handle block timing.
- [**A.3**](#a3-directions-not-yet-explored): Appendix, directions not
  developed into concrete alternatives.

## Current Design

With the stable block times mechanism, each node independently enforces a
minimum duration `T` for each height.
Some core definitions:

- `s(h)`: wall-clock time at which a node starts height `h`.
- `d(h)`: wall-clock time at which a node decides height `h`.

The logic defines when height `h+1` should start:

1. `d(h) - s(h) < T`: the node **sleeps** until `s(h) + T`, so that
   `s(h+1) = s(h) + T`;
2. `d(h) - s(h) >= T`: the node **starts** the next height
   **immediately**, leading to `s(h+1) ≈ d(h) >= s(h) + T`.

In other words, `T` is a **minimum** height duration.
Heights longer than `T` are unaffected and do not affect subsequent heights.

### Exceptions

The sleep determined by the stable block times mechanism, case (1) above, is
skipped in three cases:

| Exception | Trigger | Behaviour |
|-----------|---------|-----------|
| **Catching up** | Wall-clock time minus the timestamp of the latest finalized block reaches the configured catch-up threshold (default `2s`) | Sleep skipped by Arc node: `target_time = None` passed to Malachite, meaning no sleep after decision |
| **Sync-decided height** | Height decided via the sync protocol rather than via consensus | Sleep skipped by Malachite: no sleep after decision, regardless of the configured `target_time` |
| **Restarted height** | Height restarted after a failure | Sleep skipped by Arc node: `target_time = None` passed to Malachite, meaning no sleep after decision |


### Limitations

The stable block times logic is independently executed by all nodes on
their own unsynchronized clocks.
It controls the *duration* of each height but not *when* heights start,
so height-start times `s(h)` inevitably drift apart across nodes —
producing _laggards_.

**Drift**.
Any initial offset between two nodes is permanent: the mechanism carries
`s(h)` forward into `s(h+1)` with no corrective force to bring them back into
phase alignment.
Moreover, small per-height jitter — variable sleep duration or finalization
delays — accumulates directly into `s(h+1) = s(h) + T` with no correction.

**Quorum effect**.
Because consensus requires a super-majority of `2/3+` of nodes to agree, a
_laggard_ majority cannot exist: if more than `f` nodes were substantially
desynchronized, consensus would stall.
Thus, as soon as too many nodes drift apart, the consensus logic itself acts as
a corrective force: faster nodes must wait for slower ones before they can
decide.
This bound does not protect the minority of `f` nodes below the decision
threshold: their participation is not required for progress, so they can fall
behind without blocking consensus.
This minority is precisely what forms the _laggards_ — nodes that
are systematically late to each height and left without any corrective force.

**Long heights**.
Paradoxically, the corrective force on phase drift comes precisely from
the heights where the stable block times mechanism is not active.
When `d(h) - s(h) >= T`, case (2) applies and nodes start the
next height right after deciding: `s(h+1) ≈ d(h)`.
Since consensus requires the participation of a `2/3+` quorum of
nodes, no node can decide height `h` significantly earlier than
the others.
Thus the phase drift after the decision is lower than the phase drift at the
start of that height — at least for the deciding quorum of nodes.

### Mainnet Evidence

Over August 1–8, 2026, mainnet monitoring data showed one validator
exhibiting clear laggard behavior across two metrics:

- **Block Participation**: the validator appeared in only `7.83%–10.87%`
  of extended commit certificates, versus at least `92%` for all other validators.
  While this metric is a proxy to the actual validator participation via voting,
  the observed difference indicates some anomaly.
- **Proposal Delay**: when that validator was the round-0 proposer, peers
  recorded a median `proposal_receive_time − s(h)` of `386ms–396ms`,
  almost `300ms` higher than the `106ms` peak seen for any other proposer.
  While not enough to trigger the `timeoutPropose(0)`, configured to `3s`,
  the remaining block time for execution is dropped to around `100ms`, which
  may not be enough for large blocks.

Both conditions persisted for eight days without correction, consistent
with an initial drift becoming permanent under low load and fast consensus
— exactly the failure mode predicted by the quorum effect, described in
[Limitations](#limitations).


## Why Stable Block Times

A summary of the arguments for and against maintaining a stable block times
mechanism in Arc.
A detailed discussion is in [A.1](#a1-the-case-for-stable-block-times).

### Positive

- Improve operational predictability, confirmation expectations, and
  block-number-based heuristics.
- Make block production easier to debug and observe (though pacing can
  also mask degradation signals).
- Reduce empty blocks and improve transaction batching at low load.
- Provide a clear governance knob for the latency/efficiency trade-off.

### Negative

- The current sleep-based design is a poor fit for BFT: it creates
  drift, laggards, and proposer delays.
- Adds an inclusion-latency floor and caps throughput under moderate load.
- Sensitive to topology, clock discipline, and recovery behavior at
  `T = 500ms`.

### Neutral

- Desirable operationally and for UX, but no current Arc application
  requires stable block times for correctness.

### Recommendation

Stable block times are worth pursuing, but only with a structurally
different mechanism.
Refinement of the current sleep-based approach cannot fix the root cause:
the lack of a shared anchor.
See [A.2](#a2-how-other-chains-approach-this) for how production chains
solve this by making time part of the protocol.


## Design Approaches

Two complementary strategies address the root problem of the design,
that controls the *duration* of each height but not *when* it starts:

- **Shared-time anchor**: introduce a global time anchor indicating to
  all nodes when each height should start, to bound drift.
- **Laggard recovery**: allow nodes to detect that they have fallen behind
  and exit the finalization sleep early.

The anchor eliminates drift where a trusted shared time reference is available;
recovery handles the fallback cases.
See [Appendix A.3](#a3-directions-not-yet-explored) for directions
not developed into concrete alternatives.

### Shared-Time Anchor

The rationale is to give all nodes a shared reference for starting a
height, replacing each node's independent local `s(h)` with a value that
all nodes observe identically.
There are two main variants, differing in the strength of the shared reference:

**Block-timestamp anchor**:
each block finalized in a height of consensus includes a timestamp field.
The block's timestamp is a *shared datum*: every node that receives the block
observes the same value.
But it is not a *shared clock*: the timestamp is a proposer input to consensus,
not a consensus output — it reflects one node's local clock reading,
not a value the protocol has agreed upon.
No external clock synchronization is required; fallback is needed for
multi-round, sync-decided, and catch-up heights.
Arc currently uses timestamps with second granularity, coarser than
`T = 500ms`;
millisecond-granularity timestamps are expected in a future block format.

**Wall-clock anchor**:
the anchor is an absolute, global wall-clock boundary, such as the nearest
multiple of `T` from genesis.
This preserves the same (informal) trust model as the current design: tight
clock synchronization.
Without it, nodes disagree on which slot boundary to anchor,
reproducing the same failure mode in a different form.
It is weaker than a block-timestamp anchor as it requires out-of-protocol clock
discipline rather than relying on data already agreed upon via consensus.

### Laggard Recovery

A node sleeping before finalizing height `h` that detects messages for a
height `>h` interrupts its sleep and finalizes `h` immediately.
Which messages qualify — and how many, to be robust against Byzantine
nodes — varies across the concrete solutions.
Reactive, not preventive: it shortens how long a laggard remains behind
and can restore voting participation, but does not fix the root cause of the
desynchronization.

### Cases to Handle

Any approach must address the following:

- **Slow heights**: no compensating adjustment after a height longer
  than `T`; whether to recover lost time is an open question.
- **Timestamp jumps**: a skewed proposer clock shifts all nodes' sleep
  targets; the payload timestamp validation
  ([ADR-0006](0006-proposer-timestamp-validation.md)) caps
  how much in the future a timestamp can be, but no explicit handling policy is
  defined.
- **Catching-up**: the configurable threshold (default `2s`) between wall-clock
  time and the latest block timestamp must be preserved in some form.
- **Sync-decided heights**: Malachite finalizes immediately; whether
  to keep skipping the sleep on these heights is an open question.
- **Non-round-0 timestamps**: a round `r > 0` proposal carries the
  round start time, not the height start time — using it as an anchor
  is incorrect; fallback to local-elapsed behavior is the working
  approach, with convergence consequences not fully evaluated.
- **Extended commits**: Malachite collects additional precommits for a decided
  value while the node sleeps between decision and finalization; bypassing the
  finalization wait trades commit certificate strength for tighter timing.


## Decision

The [issues](#limitations) and [alternatives](#alternatives-considered) for the
stable block times mechanism were discussed by the team and the current
conclusion is the following:

1. It is worth implementing a more robust stable block times mechanism for Arc
   `mainnet`.
2. Using a [shared-time anchor](#shared-time-anchor) stable block times mechanism,
   based on the combination of second-granularity block timestamps with a
   deterministic wall-clock anchor, covering the sub-second part of the
   timestamp, is the most promising approach.

The proposed solution is adapted from the [Alternatives](#alternatives-considered)'s
**Solution 2**, which required millisecond-granularity block timestamps.

## Consequences

### Positive

- Height target durations are computed based on the same block timestamp
  (shared anchor) rather than using local clocks.
- The solution includes a compensation when behind schedule (e.g., after a long
  height), shortening the following heights.
- Can be deployed immediately, as it was designed for the in production
  second-precision block timestamps.
- No changes to Malachite are required; the scheduling logic lives entirely on
  the Arc side.
- Improves _Block Participation_ for validators currently behaving as laggards.

### Negative

- Correction is one height delayed: the anchor from height `h` affects
  `h+1`'s duration, so convergence can be slow and gradual.
- Convergence speed depends on proposer timestamp accuracy: skewed or
  Byzantine proposer clocks slow down resynchronization.

### Neutral

- The shared-anchor benefit does not apply to sync-decided heights, and the
  existing catching-up logic is still required.
- Despite the adjustment when a node is behind schedule, the lost time is
  not recovered, leading to average block times above `T`.

## Detailed Solution

The solution computes an [effective duration](#target-duration) `T(h)` for each
height `h`, based on the configured **target block duration** `T`.

It also changes how the proposer produces [block timestamps](#block-timestamps),
considering the schedule of heights start times.

The notation follows the [current design](#current-design),
e.g., `s(h)` is the local start time of height `h`, with one addition:

- `ts(h)`: the millisecond-precision timestamp of the block decided at height `h`.

### Target Duration

The target duration of height `h+1` is derived from the timestamp of block `h`,
as follows:

    T(h+1) = clamp(ts(h) + 2·T − s(h+1), α·T, T)

The rationale for the formula is as follows:

- `ts(h)` is the [shared-time anchor](#shared-time-anchor) for height `h`:
  a value all nodes observe identically
- `ts(h) + T` is the scheduled _end_ of height `h` — equivalently, the
  scheduled _start_ of height `h+1`
- `ts(h) + 2·T` is the scheduled _end_ of height `h+1` — equivalently, the
  scheduled _start_ of height `h+2`

Height `h+1` actually starts at `s(h+1)`, according to the node's wall clock.
The formula considers an `adjustment`, the difference between the scheduled
and actual start time of height `h+1`: `adjustment = (ts(h) + T) − s(h+1)`.
This `adjustment` is added to the target block duration `T`, producing the
target duration for height `h+1`, that is then clamped to `[α·T, T]`:

- **Laggard catch-up**: a node that started height `h+1` _after_ its scheduled
  start time (`s(h+1) > ts(h) + T`) shortens its target duration
  down to a minimum of `α·T`, with `α` currently set to `90%`;
  consecutive shortened heights allow it to gradually catch up.
- **Early node bound**: a node that started height `h+1` _before_ its scheduled
  start time (`s(h+1) < ts(h) + T`) bounds its target duration to the
  configured constant `T`;
  this prevents a future-skewed or Byzantine timestamp from imposing a sleep longer than `T`.

The [exceptions](#exceptions) from the original design are preserved; they skip
the sleep entirely, overriding `T(h+1)`.

### Block Timestamps

`ts(h)` is the millisecond-precision shared-time anchor for height `h`, derived from block `h`'s timestamp.
Since Arc inherits Ethereum's second-precision block timestamps,
we define `ts(h)` as composed of two parts:

- **Second part**: `unix(h)` is the Unix timestamp stored in the block header,
  inherited from the Ethereum block format.
- **Sub-second part**: `offset(h) = (h × T) mod 1000` is the millisecond offset
  of height `h` within its `unix(h)` second.

Any node can compute `offset(h)` from `h` and the configured target block
duration `T`, while `unix(h)` is stored in block `h`.

A **proposer** of height `h+1` produces `unix(h+1)` (to store in block `h+1`) by
advancing `unix(h)` (stored in block `h`) by the number of seconds spanned when
stepping from `offset(h)` to `offset(h+1)`.
More specifically:

    unix(h+1) = unix(h) + ⌊(offset(h) + T) / 1000⌋

The second part `unix(h+1)` advances by `1s` when the offset step crosses a whole
second, and stays unchanged otherwise.
Note that `T` is expressed in milliseconds, and it is assumed `T ≤ 1000 = 1s`.

The round-0 **proposer** of height `h+1` then compares `ts(h+1) = ts(h) + T` to
its wall clock `s(h+1)`.  There are three possible outcomes:

- **Normal**: when `|ts(h+1) − s(h+1)| ≤ T`, the computed `unix(h+1)` is used
  as block `h+1` timestamp.
- **Hold**: when the computed timestamp `ts(h+1)` is more than `T` **ahead** of
  the wall clock (`ts(h+1) − s(h+1) > T`), it is not used;
  instead, block `h+1` holds the previous block's timestamp: `unix(h+1) = unix(h)`.
- **Reanchor**: when the computed timestamp `ts(h+1)` is more than `T`
  **behind** the wall clock (`s(h+1) − ts(h+1) > T`), it is not used;
  instead `unix(h+1)` is set to the whole second that places `ts(h+1)` nearest
  to the wall clock, re-grounding the lattice:

      unix(h+1) = ⌊(s(h+1) − offset(h+1) + 500) / 1000⌋

For blocks produced in rounds `r > 0`, the proposer's wall clock used in the
comparison above is not `s(h+1)` but the later time at which round `r` started.
Such a block naturally triggers **Reanchor** outcome, just like a long height,
and it is handled accordingly.

## Alternatives Considered

Eight alternatives were investigated, grouped into three families.

The recommendations and rejections recorded below are the authors' current
assessment; the binding choice is recorded in [Decision](#decision).

### Timestamp-anchored pacing

This family uses block timestamps
as a [shared-time anchor](#shared-time-anchor)
so that all nodes sleep relative to the same reference, eliminating
per-node drift.
The timestamp of a block is a proxy for the start time `s(h)` of the
proposer of height `h`.

**Solution 1 — Window of second-granularity timestamps.**
Current Arc block timestamps have second granularity, so a single timestamp
cannot distinguish two `T = 500ms` slots within the same second.
This solution derives the expected start time for a height `h` from a sliding
window of `W` past block timestamps: `s(h) = ts(h−W) + W × T`.
By comparing the computed or expected height start time `s(h)` to the actual,
local start time of height `h`, the node defines how long it should sleep in
the next height.
If the node is ahead of the computed `s(h)`, height `h+1` should be longer
than `T`; if it is behind `s(h)`, height `h+1` should be shorter than `T`.

This method tries to eliminate the inaccuracy in the computation of the ideal
`s(h)` when relying on second-granularity timestamps, with the adoption of a
window of `W` previous timestamps.
This would allow adopting this new solution immediately, without waiting for a
new block format and Arc release.
However, the exact formula for deriving `s(h)` from `W` timestamps and the
need of defining and evaluating multiple parameters, starting from the window
size itself, increase the complexity of this solution,
making it a good **backup solution**.

**Solution 2 — Arc-side next-height adjustment (ms timestamps).**
Requires millisecond-precision block timestamps (a breaking change).
When a node receives the round-0 proposal for height `h` carrying
proposer timestamp `ts(h)`, it adjusts height `h+1`'s target duration to
`500ms + (ts(h) − s(h))`, where `s(h)` is its local start time of `h`.
If the node started `h` early, `h+1` is stretched; if late,
compressed.

A core component of this solution is **smoothing**.
Since we cannot trust a timestamp, as its proposer can be Byzantine or
have a skewed clock, we limit the correction factor `(ts(h) - s(h))` to be a fraction
of the target block time `T`.
Good results have been observed by limiting the correction to `2%` of `T`,
namely using target block times in the interval `[490ms, 510ms]`.
It leads to a slow correction towards the shared time-anchor, while tolerating
well timestamps produced by skewed clocks or Byzantine proposers.

> This is the **simplest** solution of all proposed: it requires no changes to
> Malachite and only localized changes on the Arc size.
> The cost of which is to wait for a a new block format, a breaking change,
> that introduces millisecond-coarsed timestamps.

**Solution 3 — Malachite-side current-height adjustment (ms timestamps).**
Same shared-anchor idea but applied within height `h` itself.
Malachite substitutes the proposer's `ts(h)` for the local start time
`s(h)` when computing the remaining sleep: `remaining = (ts(h) + T) − now`.
Correction is immediate for fast round-0 heights.
Requires changes to Malachite, that should be aware of the proposal timestamp
and adjust its sleep behaviour accordingly.
**Dropped in favour of Solution 2**, which provides similar results while being less
intrusive.

**Solution 4 — Arc-side current-height adjustment
(ms timestamps, no Malachite changes).**
Achieves Solution 3's behavior while keeping all changes on the Arc side.
Malachite is instructed to not sleep between decision and finalization
(`target_time = 0`), and the sleep logic is implemented at Arc side.
The sleep period in Malachite has as an additional goal to collect further
precommits for a decided block, producing an extended commit certificate
delivered to the application upon finalization.
This is lost when `target_time = 0` is adopted.
**Dropped because it would require redesigning extended certificates logic**.

### Early-exit shortcuts

Solutions of this family detect that the network has already progressed and exit the
finalization sleep early.
They reduce laggard lag after the fact but do not eliminate the root
cause of drift; they are most useful as complements to
timestamp-anchored pacing.

**Solution 5 — Propose-triggered early exit.**
Malachite is patched in order to stop `MAX_NUDGE` ms before its target time to
check for proposals for the next height.
If one has arrived, the node finalizes immediately, skipping the remaining
sleep time.

**Solution 6 — f+1 future-height skip.**
Malachite is patched so that, when deciding whether to sleep before finalizing
height `h`, it checks for messages for the next height `h+1`.
If messages for height `h+1` from `f+1` distinct senders are received,
finalization is immediate.

**Solution 7 — f+1 buffered-precommit skip.**
At the start of height `h`, if `f+1` precommits for `h` are already
buffered, skip `h`'s sleep entirely.
This deals with an observed consequence of a validator being a laggard: it does
not precommit for the decided value.

**Solution 7bis — 2f+1 buffered-precommit skip.**
Raises Solution 7's threshold to a full quorum.
More conservative, but shares the same risk of amplifying phase spread across
the network and the same motivation: it is the threshold variant of Solution 7,
not a different idea.

From the solutions of this family, **Solution 5** is the most promising as a
**backup solution** in the case that **Solution 2** by itself is not enough.
Note that all solutions from this family require changes in Malachite's
internal logic, something that we prefer to avoid.

### Clock-slot anchoring

**Solution 8 — Snap to nearest 0.5 s UTC boundary (NTP-discipline).**
Instead of sleeping relative to the local height-start time,
snap the sleep target to the nearest 0.5 s boundary.
No consensus timestamps and no Malachite changes required.

This solution, as it is, was **dropped** because nodes with even modest
clock skew can snap to different 0.5 s boundaries, reproducing the same drift
pathology in a different form.
It is possible that in combination with some mechanism used by
timestamp-anchored solutions, such as smoothing, this approach can produce
better results.
In any case, the **strong reliance** on NTP and clock synchronization is a
pitfall.


---

## A.1: The Case for Stable Block Times

This appendix addresses the first question from the Context section: is
implementing a more robust stable block times mechanism for Arc `mainnet` worth
the effort at all?
It weighs the operational and UX benefits against the architectural costs,
and reaches a conclusion that frames the decision in the main body.

The case for stable block times rests on several practical benefits.

- **Predictability for applications and users.**
  Applications that use block numbers as a time proxy — for rate
  limiting, vesting schedules, or time-locked contracts — benefit from
  a consistent block cadence.
  This is not a correctness guarantee: slow heights, catch-up mode,
  restarted heights, and future governance changes to `T` all mean
  that `block.number` is not a reliable clock in a strict sense.
  The benefit is narrower but real: stable block times improve
  predictability for heuristics and UX, and reduce the need for
  application-level compensation logic.
  On-chain timestamps are the correct tool for time-sensitive
  correctness requirements; block numbers are a coarser, more
  convenient proxy that stable cadence makes more useful.

- **External system integration and operational predictability.**
  Indexers, explorers, relayers, and wallets that poll the chain
  benefit from knowing approximately when the next block will arrive.
  Stable block times help polling efficiency, reduce jitter in
  confirmation workflows, and allow RPC operators and downstream
  systems to provision around a narrower expected event rate and
  reason about SLOs.
  This benefit is real but not decisive on its own: most external
  systems already tolerate irregular arrivals because RPC latency,
  finality variance, and degraded-network episodes dominate exact
  inter-block timing.

- **Debugging, observability, and backlog attribution.**
  A fixed block cadence makes anomaly detection straightforward: any deviation
  from the expected rate is an immediate signal.
  It also makes backlog interpretation cleaner — changes in mempool depth and
  confirmation delay can be attributed to demand or node performance rather
  than to pacing variance.
  This was, in fact, the original motivation for the mechanism in Arc, and it
  served that purpose well on `devnet` and `testnet`.
  
- **Observability masking.**
  The same smoothing that helps anomaly detection can also hide useful health
  signals.
  Natural variability in block production that would otherwise reveal
  congestion, clock problems, or node degradation is suppressed, potentially
  delaying detection.

- **Transaction batching at low load.**
  Without a pacing delay between heights, the chain produces blocks at the
  maximum rate BFT consensus allows, most of them empty.
  A delay gives the transaction pool time to accumulate incoming transactions
  before the next proposal, increasing the chance that each block carries useful
  work.
  This does not require a specific sleep-based design: commit-relative pacing,
  slot-based proposal windows, or other mechanisms can provide the same
  batching effect.
  The benefit is therefore not specific to stable block times as an abstract
  goal, but to any design that intentionally leaves a short interval for work to
  accumulate before the next proposal.
  Other designs exist — slot-based proposal windows, mempool-aware proposal
  policies, or a commit-relative delay like CometBFT's — and the alternatives
  section considers them directly.

- **Governance knob and user messaging.**
  A stable target gives governance an explicit latency-versus-efficiency
  parameter: adjusting `T` is conceptually cleaner than letting
  effective cadence emerge implicitly from network conditions alone.
  It also enables cleaner user messaging: wallets and applications can
  communicate expected confirmation times more consistently when
  cadence is bounded.

- **Fee market predictability.**
  Arc's current base fee adjustment algorithm assumes a regular block
  interval.
  To the extent that users, tooling, and fee estimation logic have
  been built around that assumption, abandoning stable block times
  would create switching costs and require compensating changes
  elsewhere in the system.
  This is therefore less a first-principle benefit of stable block times than a
  cost of removing a property that other Arc components may already depend on.

- **Bridge and relayer simplicity.**
  Cross-chain protocols that wait for finality before triggering actions on a
  destination chain benefit from predictable source-chain timing.
  Irregular finality intervals complicate retry logic and increase the risk of
  timing-based failures in bridge relayers, which typically operate with fixed
  confirmation windows.

Against these, the drawbacks are significant.

- **Architectural misfit in BFT.**
  The fundamental problem in Arc today is not implementation complexity but
  architectural fit: the current local sleep-based pacing is in tension with
  quorum-based progress unless time is made part of the protocol itself.
  As the Current Design section shows, this mechanism introduces
  failure modes — initial drift, cumulative drift, laggards —
  that do not exist in the underlying consensus protocol.
  This is therefore a strong argument against the current approach, not against
  stable block times as a goal.
  A better mechanism may avoid these issues, but adopting one requires a
  structural change rather than a small refinement.

- **Inclusion latency floor.**
  A transaction arriving just after a block is proposed must wait for the next
  height to be included.
  With stable block times, that wait is at minimum `T`, regardless of how fast
  consensus could otherwise run.
  In a BFT chain like Arc where finality is at the block level,
  inclusion latency is finality latency — so the sleep directly
  delays settlement, not just ordering.
  Without the sleep, a healthy network with fast consensus would include and
  finalize transactions in the time consensus itself takes, which can be
  significantly less than `T`.
  This cost is symmetric with the throughput argument: both are only visible when
  consensus is fast; under slow consensus the sleep does not add latency.

- **Throughput cap under moderate load.**
  The mechanism caps block production at `1/T` blocks per second regardless of
  transaction demand.
  Under very high load, this cap is largely harmless: heights take longer than
  `T` naturally (case 2 applies, no sleep), so the mechanism does not add delay.
  The cap bites hardest at moderate load, where consensus completes quickly
  because the network is healthy and fast, but the transaction pool still holds
  pending transactions that could fill the next block immediately.
  In that regime, the sleep forces a wait that delays inclusion without any
  compensating benefit — the block time budget is spent idle rather than
  nodeing work.
  For a payment network where settlement latency matters, this is a meaningful
  cost.
  Additionally, stable pacing creates timing boundaries that sophisticated
  nodes may learn to exploit, particularly if transaction ordering or
  resource usage differs near those boundaries — introducing timing-sensitive
  behavior that should be considered part of the protocol surface.

- **Sensitivity to network topology.**
  `T = 500ms` is a tight target.
  When consensus itself consumes a significant fraction of `T` — because
  nodes are geographically distributed and round-trip latency is high — the
  local sleep window shrinks and the current mechanism becomes more sensitive to
  per-height jitter.
  Because the mechanism has no awareness of this margin and no way to adapt to
  it, its robustness depends on deployment topology in ways that are not
  visible in the configuration.
  This, again, is primarily a weakness of the present sleep-based design rather
  than of stable block times as a general objective.

- **Partition recovery.**
  After a network partition heals, nodes that ran independently for different
  durations will have accumulated different amounts of drift.
  The mechanism provides no resynchronization path: recovery relies entirely on
  the exception cases (catching up, sync decisions), which are heuristic and
  designed for lag, not for re-aligning nodes that ran correctly but
  independently.
  This reinforces the architectural misfit argument: the mechanism has no notion
  of a shared reference point to return to after a disruption.

On balance, stable block times are a desirable operational and UX property for
a production payment network, but no current Arc application is known to
require them for correctness.
The remaining design question is therefore not whether the property is useful,
but which mechanism Arc should adopt if it wants to preserve it.
Appendix [A.2](#a2-how-other-chains-approach-this) examines the relevant design
space, including commit-relative pacing, BFT-mediated timestamps, and
slot-based pacing.

---

## A.2: How Other Chains Approach This

Other production chains generally fall into four families, each representing a
different primary timing anchor.
These are not mutually exclusive categories — a protocol can combine elements
of more than one — but they capture the dominant mechanism in each design:

1. **Global slots**: a block _opportunity_ exists at fixed wall-clock times
   shared by all validators, derived from a genesis anchor.
2. **Commit-relative pacing**: the next height starts after a fixed delay from
   the previous commit.
3. **Timed proposer windows**: a bounded proposal schedule is derived from the
   parent block timestamp and enforced by block validity rules.
4. **BFT-mediated timestamps**: the protocol reaches consensus on block
   timestamps as part of BFT itself — typically a median of validator-reported
   times — and heights are scheduled from that agreed value rather than from
   each validator's local clock.
   Note that families 3 and 4 overlap when a timed-window design also requires
   the parent block timestamp to be BFT-agreed: the window enforces when to
   propose; the BFT timestamp defines the anchor from which that window is
   measured.

Arc's current design fits none of these. It is a fifth family:
**local start-relative sleep**, where each node independently tries to make
its own height duration equal to `T`. That is precisely what creates the drift
described above.

**Ethereum PoS** is the clearest example of a global-slot design.
The Ethereum consensus spec defines `SECONDS_PER_SLOT = 12` and bounds clock
disparity across honest validators with `MAX_CLOCK_DISPARITY = 500ms`
(see the
[beacon-chain phase0 spec](https://github.com/ethereum/consensus-specs/blob/dev/specs/phase0/beacon-chain.md#time-parameters)).
Validators therefore share the same absolute slot boundaries
(`slot_start = genesis_time + slot_number × 12s`).
If a validator misses its slot, the slot is empty; the next slot still starts
on schedule.
Ethereum therefore does **not** guarantee a block every 12 seconds, but it does
guarantee a globally shared schedule on which block production is attempted.
Fixed slots address the `s(h)` drift problem because slot boundaries are
protocol-defined rather than inferred from each node's local history.

Fixed slots do not eliminate clock problems, however — they transform them.
Per-node drift in height-start times is replaced by per-node drift against the
absolute slot boundary.
Ethereum handles this through attestation deadline penalties that enforce clock
discipline: validators attesting too early or too late receive reduced rewards
or risk slashing.
The synchronization requirement is externalized to infrastructure (NTP or
similar).
At 12-second slots, the resulting accuracy requirement is unremarkable.
At Arc's 500ms target, the same approach would require sub-10ms synchronization
accuracy — qualitatively harder than the sub-100ms that suffices for Ethereum.
Empty slots carry a further cost: a missed slot in Ethereum wastes 12 seconds
of block production opportunity, which at that cadence is tolerable.
At 500ms, a missed slot is a 500ms stall with no transactions nodeed; the
acceptable miss rate for a payment network would be far lower.

**Cardano (Ouroboros Praos)** uses the same broad pattern.
Time is divided into epochs and 1-second slots, but with an active-slot
coefficient `f = 0.05`, so roughly one in twenty slots produces a block and the
expected inter-block interval is approximately 20 seconds.
This is a useful comparison because it separates "stable time structure" from
"stable block arrival": the protocol gives applications and operators a fixed
rounding of time without claiming that every slot will contain a block.
Cardano tolerates this empty-slot rate because the long effective block time
makes occasional empty slots cheap.
For Arc, the architectural principle is transferable — slot-based time structure
is independent of whether every slot produces a block — but the specific
empty-slot policy is not: at 500ms, each empty slot represents meaningful
throughput and latency loss.

**Polkadot (BABE)** is another slot-based design.
Its validators participate in a VRF lottery for approximately 6-second slots,
and slot boundaries are again absolute rather than duration-relative.
Slots may still exhibit irregular block arrival because a primary slot can have
multiple winners, or a secondary slot can be needed as fallback; but the
important property is the same: time enters the protocol explicitly.
Ethereum (12s), Cardano (~20s effective), and Polkadot (6s) together
demonstrate that slot-based pacing works well at multi-second granularities.
None of them operate at sub-second block times, and the feasibility of the
required clock synchronization and slot-communication overhead at 500ms is an
open engineering question that their designs do not resolve.

**CometBFT** is the closest production analogue to Arc because it also supports
deliberate pacing between heights.
However, its
[`timeout_commit`](https://docs.cometbft.com/main/references/config/config.toml)
is measured from `d(h)` (after commit), not from `s(h)` (height start).
This is a crucial difference.
Commit times are already partially synchronized by the need to gather a quorum,
so delaying from `d(h)` naturally keeps validators closer together than
delaying from their independently drifting `s(h)`.
This does not make block times fully predictable — proposal and vote timeouts
still vary, and empty-block creation is configurable — but it is much better
aligned with BFT dynamics than Arc's current mechanism.
CometBFT's
[ADR-115](https://github.com/cometbft/cometbft/blob/main/docs/references/architecture/adr-115-predictable-block-times.md)
goes further, proposing the fourth family described above: block timestamps are
BFT-mediated — a median of validator-reported times agreed as part of consensus
— and the next height is scheduled from that agreed value rather than from any
local clock.
Instead of `s(h+1) = s(h) + T`, the formula becomes
`s(h+1) = ts_bft(h) + T`, where `ts_bft(h)` is a value all honest nodes
agree on.
Per-node drift is eliminated by construction, because the scheduling anchor
moves from each validator's independent clock to a BFT-agreed value.
Of the patterns reviewed here, this is closest to Arc's existing architecture
and represents the smallest structural change from the current design.
The Alternatives section evaluates it as a concrete candidate.

**Tempo** (Commonware Threshold Simplex) is one of the few production-oriented
examples operating in the same latency regime as Arc: its public documentation
reports blocks finalized approximately every 500ms on testnet.
Threshold Simplex emphasizes direct validator-to-validator voting and
threshold-signed certificates to achieve fast BFT finalization; conceptually it
sits closer to "fast BFT with local timeouts" than to slot-based scheduling.
Tempo is therefore useful as evidence that sub-second, payment-oriented BFT
finality is achievable at Arc's target cadence — and that doing so does not
require wall-clock-aligned block starts.
Its public documentation is clearer about the finality outcome than about the
pacing mechanism, however: it does not specify whether cadence is controlled by
a slot structure, a commit-relative delay, or a BFT-agreed anchor.
It supports the feasibility argument without prescribing a specific stable block
time design.

**Avalanche Snowman++** illustrates timed proposer windows.
Its ProposerVM derives a sequence of proposal windows from the parent block
timestamp.
Within each window, only the designated proposer may produce a valid block;
after the scheduled windows expire, block production opens more broadly to
preserve liveness.
What is genuinely novel here is that the schedule is enforced by block validity
rules rather than by each node sleeping until its locally computed start
time.
This approach requires the parent block timestamp to be trustworthy as a
scheduling anchor — in Snowman++ that holds because Avalanche's DAG consensus
provides it.
In Arc's BFT context, the equivalent guarantee requires block timestamps to be
BFT-agreed, which connects Snowman++'s validity-rule enforcement pattern
directly to the ADR-115 family: the window determines when to propose; the BFT
timestamp defines the anchor from which the window is measured.

**Sei** reports approximately 400ms block times with sub-second finality from
an aggressively optimized Tendermint-derived BFT stack ("Twin Turbo
Consensus").
Like Tempo, this is more directly relevant to Arc's latency target than
Ethereum, Cardano, or Polkadot: it demonstrates that sub-second BFT operation
is achievable in production-oriented infrastructure.
Also like Tempo, its public material focuses on execution, networking, and
timeout optimization rather than on a specific block-pacing rule, making it
better evidence for the feasibility of sub-second BFT than for a particular
stable block time design.

**Solana's Alpenglow** transition is relevant as a contrast case that also
sharpens Arc's specific problem statement.
The Alpenglow proposal explicitly replaces PoH and TowerBFT with a protocol
where validators act on short local timeouts, votes are sent directly between
validators, and absolute wall-clock time and clock skew have no significance to
the protocol.
This is evidence that a high-performance chain can move away from synchronized
time machinery and toward partially synchronous, timeout-driven BFT — and still
achieve very low finality latency.
It is not evidence that local timers alone produce stable wall-clock block
times: Alpenglow's local timeouts drive liveness and finalization, not a shared
global cadence.
Arc's problem is precisely the other use of local timers: sleeping from each
node's independent height-start time in order to impose a shared
wall-clock cadence.
"Local-timeout-based consensus" and "stable wall-clock block time mechanism"
are orthogonal design choices; Alpenglow illustrates one without the other, and
conflating them would misframe the problem this ADR is solving.

The main lesson from these comparisons is that production systems with the
strongest timing story make time part of the protocol structure itself — as a
genesis-anchored global schedule, a commit-relative delay, a proposer window
derived from a trusted parent timestamp, or a BFT-agreed value.
What they generally do **not** do is ask each node to maintain a shared
pace indirectly by measuring height duration on its own clock and sleeping
locally until that duration reaches a target.
Arc's current mechanism is therefore not just a rough version of Ethereum or
CometBFT; it is structurally a different design, and one that is inherently
more exposed to phase drift.

Fixing the laggard problem consequently requires a structural change, not
parameter tuning or additional exception handling.
Given Arc's constraints — a BFT consensus engine (Malachite), a 500ms target,
and a production network that cannot be redesigned wholesale — three candidates
emerge: slot-based pacing (highest coordination overhead, no sub-second
precedent), commit-relative pacing (CometBFT `timeout_commit` style, smallest
structural change, known behavior), and BFT-mediated timestamps (ADR-115 style,
directly eliminates per-node drift, moderate structural change).

---

## A.3: Directions Not Yet Explored

The [Design Approaches](#design-approaches) section covers the two main
strategies considered for Arc: shared-time anchoring (eliminating the root
cause of desynchronization) and laggard recovery (limiting its visible
effects).
The following directions were identified during that analysis but not developed
into concrete alternatives.
They range from best-effort coordination layers that complement the main
strategies to stronger mechanisms that would require more significant protocol
changes.

**Commit-relative pacing.**
Use the previous height's commit time `d(h)` as the anchor for `h+1`, rather
than the proposer-supplied timestamp or a local clock reading.
Because `d(h)` is the moment at which a 2f+1 quorum finalized the height, it
is a quorum-synchronized event: no single node's clock dominates, and all
honest nodes observe it within a narrow window.
This addresses the drift problem by anchoring to a shared event rather than by
introducing shared time in the strong sense — a distinction that matters.
Anchoring to a quorum event is likely cheaper to adopt than a full BFT-mediated
or slot-based design, but it provides phase coherence rather than wall-clock
predictability: block times converge toward `T` on average but are not tied to
absolute UTC.
If Arc's goal is predictable cadence rather than external wall-clock alignment,
this may be sufficient.
This is closer to CometBFT's `timeout_commit` model than to Solutions 2–4.

**Protocol-level slots and proposer windows.**
Make timing part of the protocol validity rules rather than local waiting logic.
In a slot-based design, each slot has a fixed wall-clock interval; a block is
only valid if it falls within the slot assigned to its proposer.
Processes reject proposals outside the window without further waiting.
This approach is broader than the wall-clock anchor sub-variant described in
[Design Approaches](#design-approaches): the key distinction is enforcement —
slot validity is a consensus rule, not a local sleep heuristic.
Ethereum's beacon chain, Cardano, and Polkadot use slot-based designs;
Avalanche's Snowman++ uses time-bounded proposer windows.
The cost for Arc is significant: it requires a tighter clock-synchronization
assumption than any of the current alternatives and represents a more invasive
change to the protocol structure.

**Feedback-control pacing.**
Treat pacing as a continuous control problem: measure the phase error between
the local schedule and a reference signal and adjust the target duration
continuously rather than applying a fixed anchor or a binary skip rule.
This is conceptually different from both timestamp anchoring and laggard
recovery — closer to a PLL or servo design — and could produce smoother
convergence with less overshoot than one-height correction schemes.
A critical dependency is the reference signal: without a trustworthy anchor,
feedback control risks collapsing into independent local schedules with smarter
knobs, which is exactly the class of design the [Limitations](#limitations)
section argues against.
Feedback control is therefore better understood as a refinement layer on top of
an existing anchor — making corrections smoother and less aggressive — rather
than a substitute for anchoring.
No concrete design has been evaluated for Arc.

**Gossip-based phase synchronization.**
Processes periodically exchange their current height-start times out of band
and nudge their own schedule toward the observed median.
This runs alongside consensus as an application-layer background protocol,
requires no block content changes and no hardfork, and targets cumulative drift
directly.
It fits neither the shared-anchor nor the laggard-recovery category cleanly: it
is a best-effort distributed correction layer that can reduce drift without
eliminating it.
It provides no Byzantine safety guarantee and is weaker than any of the primary
mechanisms, but it could serve as a low-risk interim measure while a more
robust fix is designed and deployed.
No concrete design has been developed for Arc.

**BFT-mediated timestamps.**
The consensus-timestamp anchor in Solutions 1–4 uses the round-0 proposer's
claimed start time — a single node's clock reading.
A proposer with a subtly drifted but valid clock still shifts every node's
sleep target.
The stronger form changes the anchor from a proposer input to a consensus
output: the agreed start time for `h+1` is `ts_bft(h+1) = ts_bft(h) + T`,
where `ts_bft(h)` is a value agreed by 2f+1 nodes rather than claimed by
one.
This eliminates single-node clock influence entirely and provides a stronger
wall-clock guarantee than commit-relative pacing, at the cost of making time
part of the consensus protocol itself — a more significant change than carrying
a timestamp in a payload field.
This approach is implemented by CometBFT ADR-115 and is described in
[A.2](#a2-how-other-chains-approach-this).

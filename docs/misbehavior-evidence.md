# Misbehavior evidence

Arc's consensus layer detects signed equivocations — a validator signing two
conflicting votes, or two conflicting proposals, for the same height and round —
and serves them from the consensus RPC:

```
GET /misbehavior-evidence?height=<h>&count=<n>
```

If you omit `height`, the node uses the latest committed height (the height of
its highest stored certificate). For a height it serves, the node returns
`200 OK` with an empty record if it has no recorded misbehavior at that height.
A request for one height returns `404 Not Found` if the node has no stored
commit certificates, if the height is above the latest committed height, or if
it is below the node's recorded history floor.
`count` defaults to `1`;
values above `1` require an explicit `height` and are capped at 10000. A range
returns an object rather than a single record: the per-height records under
`items`, plus `next` (`{"height": <h>}`, the first height not covered) when the
4 MiB budget of stored bytes stopped the page short. Resume by requesting from
`next.height`. Both versions use this envelope; under v2 each entry of `items` is
a v2 record.

## Versions

The endpoint is content-negotiated through the `Accept` header.

| `Accept` | Payload |
| --- | --- |
| absent, empty, `application/json`, `*/*` | v1 (default) |
| `application/vnd.arc.v1+json` | v1 |
| `application/vnd.arc.v2+json` | v2 |

v1 is a summary: it reports one height, round and vote type per *pair*, omits the
signer's public key, and omits each proposal's `pol_round`. It cannot be
independently verified — the exported `address` is `keccak256(pubkey)[..20]`, which
is not invertible, so no signature in the payload can be checked against a key.

v2 makes every signed message self-contained. An unsupported version returns
`406 Not Acceptable` with the supported list.

The `Accept` value must be exactly one of the values in the table. Whitespace
around it is ignored, but a list of types or a parameter such as `;q=0.9`
returns `406 Not Acceptable`.

## v2 schema

```json
{
  "evidence_format_version": 2,
  "sign_bytes_format": "ssz/v1",
  "height": 42,
  "validators": [
    {
      "address": "0x...",
      "double_votes": [{ "first": { }, "second": { } }],
      "double_proposals": [{ "first": { }, "second": { } }]
    }
  ]
}
```

`evidence_format_version` versions this envelope; `sign_bytes_format` names the
encoding `sign_bytes` uses, so a verifier can pin the schema it reimplements.

A record does not name the network it came from. Arc's sign bytes contain only the
message's own consensus fields, with no chain domain, so the same signature pair
verifies identically against any Arc network, and a validator key is often
registered on more than one. A consumer that must not accept cross-network evidence
has to scope it to the network it fetched it from.

Every `first` / `second` entry carries:

| Field | Authenticated | Meaning |
| --- | --- | --- |
| `sign_bytes` | — | Base64. The exact bytes the Ed25519 signature covers. Every field below marked "yes" is encoded inside it. |
| `signature` | — | Base64, 64 bytes. |
| `public_key` | — | `0x` + lowercase hex, 32 bytes, or `null`. |
| `verifiable` | no | Whether `public_key` is present *and* derives `validator_address`. Recomputable by the consumer. |
| `validator_address` | yes | `0x` + lowercase hex, 20 bytes. |
| `height`, `round` | yes | This message's own values, not the pair's. |
| `value_id` | yes | `0x` + hex block hash, or `null` for a nil vote. |
| `vote_type` | yes | Votes only: `"prevote"` or `"precommit"`. |
| `pol_round` | yes | Proposals only: the proof-of-lock round, or `null` when nil. Always present. |

The "authenticated" column says whether the field is covered by the signature —
not whether the JSON copy you are reading is trustworthy. Every such field is
decoded from `sign_bytes` by the serving node and re-rendered as JSON for
convenience. **The JSON copies are not themselves signed.** A node could emit
`validator_address`, `height`, `round`, `vote_type`, `value_id` or `pol_round`
that differ from what `sign_bytes` actually encodes, and both signatures would
still verify. Treat them as hints, and decode `sign_bytes` for anything you rely on.

## Verifying a pair

For each of the two messages (`first` and `second`) in a `double_votes` or
`double_proposals` entry:

1. Base64-decode `sign_bytes` and `signature`; hex-decode `public_key`.
2. Check `verifiable` is `true`.
3. Verify the Ed25519 signature over `sign_bytes` under `public_key`.
4. Decode `sign_bytes` as the SSZ `Vote` or `Proposal` it is (see
   `sign_bytes_format`), and confirm `keccak256(public_key)[..20]` equals its
   `validator_address`.

Then, for the pair:

5. Evaluate the equivocation predicate **on the decoded fields**: the two messages
   share `validator_address`, `height`, `round` and — for votes — `vote_type`, while
   differing in the proposed value.

Do not evaluate step 4 or the predicate on the JSON `validator_address` / `height` /
`round` / `vote_type` / `value_id` fields. They are unsigned copies, so two
perfectly valid *non*-conflicting messages — say two precommits at different
heights — can be re-labelled in JSON to look like a same-step conflict while both
signatures still verify. Only the decoded `sign_bytes` say what was actually signed.

Those steps establish that one key signed two conflicting messages. They do **not**
establish that the key belonged to a validator: a key that derives its own address
passes all five steps whether or not it was ever in the set. A consumer acting on
the evidence — slashing, for instance — also has to confirm that the decoded
`validator_address` was in the validator set at `height`, and that the record
belongs to the network it cares about, which nothing in the signed bytes records.
Establishing both is the consumer's job; this response does not carry the validator
set, and the endpoint serves one node's view of it.

## Records that cannot be verified

`public_key` is `null` and `verifiable` is `false` when the signer key was not
recorded alongside the evidence. That applies to records written before the store
began capturing the key, and to an offender that was absent from the validator set
at detection time. The key is resolved when the equivocation is detected rather
than when it is served, because the validator set may rotate — and history may be
pruned — in between.

A `verifiable: false` record still reports its messages, heights, rounds and
values; only the signature check is unavailable. The field is never inferred from
the address, and a key that does not derive the reported address is reported as
unverifiable rather than trusted.

## Retention

Evidence shares the certificate pruning window, so a polling consumer can miss
records if it falls far enough behind.

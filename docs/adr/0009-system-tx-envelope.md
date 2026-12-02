# ADR-0009: System Transaction Envelope

| Field         | Value                  |
|---------------|------------------------|
| Status        | Draft                  |
| Author(s)     | @tinwech               |
| Created       | 2026-10-05             |
| Updated       | 2026-10-08             |
| Supersedes    | -                      |
| Superseded by | -                      |

## Context

Arc protocol features, including PoS and Privacy Sector, need to execute actions
through transactions created by the protocol rather than submitted by users.
System transactions and their execution results must be exposed through existing
transaction, receipt, and log RPC methods.

In this ADR, a **protocol feature** is a subsystem that defines when a system
transaction is required and what it contains, such as PoS epoch advancement or
Privacy Sector batch delivery.

This ADR decides only how system transactions are represented.

## Decision

Arc reserves EIP-2718 type `0x77` for system transactions. Its canonical encoding
is:

```text
0x77 || rlp([chain_id, nonce, gas_limit, from, to, data])
```

| Field | Meaning |
|-------|---------|
| `chain_id` | Arc chain ID |
| `nonce` | Nonce of the system caller (`from`) |
| `gas_limit` | Maximum execution gas |
| `from` | System caller |
| `to` | Transaction destination |
| `data` | Transaction calldata |

The envelope is unsigned: `from` is supplied by the protocol rather than
recovered from a signature. The transaction hash is the Keccak-256 hash of the
typed encoding. The envelope omits value, gas price and fee-cap fields, signature
fields, access lists, blob fields, and authorization lists. Value and fees are
zero, and lists are empty. RPC exposes `r`, `s`, `v`, and `yParity` as zero;
these RPC-only fields are not encoded.

Type `0x77` alone does not authorize a transaction; each protocol feature defines
its own validation. RPC submission, the transaction pool, and peer transaction
gossip reject type `0x77`. The envelope remains dormant until a protocol feature
is enabled: nodes can decode it, but builders produce no system transactions and
block validation rejects every block containing type `0x77`.

System transactions are included in the transaction root and use typed receipt
prefix `0x77`. Block, receipt, storage, RPC, and Engine API paths preserve the
canonical typed encoding; existing Ethereum transaction and receipt encodings
remain unchanged. Feature-specific enablement, validation, ordering, gas
accounting, failure handling, and retry behavior are separate decisions.

## Consequences

### Positive

- PoS, Privacy Sector, and future protocol features share one envelope, and the
  type byte identifies system transactions explicitly.
- The caller and payload survive construction, execution, storage, and RPC
  without a synthetic signature.
- Ordinary Ethereum transaction encodings are unchanged.

### Negative

- Nodes, RPC clients, indexers, and storage codecs need explicit support for type
  `0x77`.
- External tooling must not assume every transaction has a valid signature.

### Neutral

- Policies for individual protocol features remain independent of the envelope.
- Enabling a protocol feature is a separate decision.

## Alternatives Considered

- **Legacy transaction with a synthetic signature.** Reuses the legacy wire type,
  but identifies a system transaction through reserved signature values instead
  of an explicit type. Users, clients, and indexers need protocol-specific context
  to recognize a zero-signature transaction, and clients that assume a valid
  signature for every legacy transaction cannot process it normally.
- **Signed legacy transaction.** Reuses the standard envelope and sender recovery,
  but requires a private key even though the key grants no protocol authority.
  The system caller is derived from and coupled to that key.
- **Externally submitted signed transactions.** Reuse the normal transaction path,
  but introduce key custody, account funding, transaction-pool inclusion, and
  proposer-ordering dependencies. These dependencies prevent guaranteed protocol
  execution.
- **Invisible EVM calls.** Avoids a transaction-format change, but does not expose
  the action, receipt, logs, or failure through transaction RPC methods.

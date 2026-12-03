# arc-snapshots

Download and restore Arc node snapshots.

## Overview

An Arc node stores two data layers, execution (EL) and consensus (CL).
`arc-snapshots` restores execution only for `minimal` and `full`, and restores
both layers for `archive`.

Published snapshots use reth's storage v2 format. Rather than shipping the
execution layer as one compressed archive, it publishes a manifest listing each
database component on its own, which is what lets `--el-profile` fetch part of a
snapshot instead of all of it. The consensus layer is still a single `.tar.lz4`
archive. The rest of this document simply calls these snapshots.

With no `--snapshot-url`, the tool asks
`https://snapshots.arc.network/api` for its list of snapshots and selects the
greatest storage v2 block. Minimal and full use only its execution manifest.
Archive also uses the consensus archive from that same entry.
`--snapshot-url` points the tool at a specific manifest or at another snapshot
server; see
[What `--snapshot-url` accepts](#what---snapshot-url-accepts).

When the tool selects the snapshot itself, it takes the entry with the greatest
block. Every published snapshot holds the full archive data, and `--el-profile`
decides how much of it is downloaded: `minimal` and `full` fetch part of the
execution components, and `archive` fetches all of them plus the consensus
snapshot (see
[Execution profiles](#execution-profiles-manifest-downloads)). A malformed
entry, including one without consensus, makes the whole list fail to read
instead of falling back to another entry.

A pruning node bootstraps from execution data alone and starts with an empty
consensus store. See the
[node bootstrap guidance](../../docs/running-an-arc-node.md#download-snapshots).
The minimal and full profiles implement that flow directly.

The consensus `.tar.lz4` archive contains:

| Archive | Contents |
|---------|----------|
| Consensus (`consensus.tar.lz4`) | `store.db` |

The consensus restore holds its archive to that layout: a consensus archive is
read in full and rejected unless it contains exactly one regular `store.db`,
before any of it is written. The consensus target is a node home that survives
the restore, so an archive naming anything else would write into it.

## `arc-snapshots` CLI

Restore execution with the default minimal profile:

```bash
arc-snapshots download --chain arc-testnet
```

Supported chains: `arc-testnet`, `arc-mainnet`.

To restore the newest snapshot from another snapshot server, pass the address
of its list, for example:

```bash
arc-snapshots download \
  --chain arc-testnet \
  --snapshot-url https://snapshots.example.com/api
```

To restore one specific snapshot, pass its manifest link:

```bash
arc-snapshots download \
  --chain arc-testnet \
  --el-profile full \
  --snapshot-url <manifest-link>
```

See [What `--snapshot-url` accepts](#what---snapshot-url-accepts) for the exact rules.

### What `--snapshot-url` accepts

`--snapshot-url` takes one of two kinds of link. The tool checks the value when
it reads the command line, before it downloads or deletes anything.

**A manifest link** names one snapshot. Its path ends in `/manifest.json`, for
example
`https://snapshots.arc.network/api/download/<path>/execution/manifest.json`.

- With `--el-profile minimal` or `full`, the tool hands the link to
  `arc-node-execution` and asks no server for anything. A local manifest can be
  given as `file:///path/to/manifest.json`.
- With `--el-profile archive`, the tool also needs the consensus snapshot
  published with the manifest. It takes the server's address from the link (the
  part before `/download/`), asks that server for its list of snapshots, and
  finds the entry for this manifest. The link must therefore have the form
  `<server>/download/<path>/manifest.json`. A link without `/download/`, such as
  one straight from a storage bucket, cannot be used for an archive restore.

**A server link** names a snapshot server: the address where it publishes its
list of snapshots, for example `https://snapshots.arc.network/api`. The tool
asks `<link>/snapshots?network=<network>` for the list and restores the newest
snapshot, for every profile. The link is used exactly as given, so it must be
the address of the list, not just the server's host. It must use `http` or
`https` and have no query string or fragment. A trailing `/` is ignored.

Anything else is rejected while the command line is read:

- a value that is not a URL, such as a plain file path;
- a link to any other file, recognised by a dot in the last part of its path,
  such as `.../consensus.tar.lz4`;
- a server link with a query string, a fragment, or a scheme other than `http`
  or `https`.

A link that passes these checks but is not really the address of a snapshot
list, such as a server's bare host or a folder, fails at the first request. The
error names the link and the address the tool asked. Nothing is downloaded or
deleted.

### Execution profiles (manifest downloads)

For a manifest download, `--el-profile` chooses how much execution-layer
history to fetch:

- `minimal`: state, all headers, and a small recent window. Suits validators
  and sentries.
- `full`: adds full transaction, receipt, and changeset history. Suits follow
  nodes.
- `archive`: every component, including transaction senders and rocksdb
  indices.

The flag defaults to `minimal`, including with an explicit
`--snapshot-url`. Pass the profile that matches the pruning preset the node
will run with: `--el-profile full` for a node started with `--full`. An archive
node must pass `--el-profile archive`; omitting it produces a minimal restore.

Do not pass a presigned manifest link, such as a link copied from a storage bucket.
The manifest downloads, but the files it lists do not, because the signature is not
passed on to them.
Use a link through the server's `/download/` route instead.

### Execution binary

`arc-snapshots` runs `arc-node-execution` to download the execution layer. It
looks for `arc-node-execution` on `PATH` by default; set
`ARC_EXECUTION_BINARY` to use a different name or an absolute path.

Before restoring either layer, a manifest restore checks that the binary can
perform the download it is about to be asked for. A binary that is missing, too
old, or otherwise unusable fails the restore with the existing data still in
place.

Stop both `arc-node-execution` and `arc-node-consensus` before running the
snapshot tool. A restore modifies their data directories and is not safe while
either process is using them.

### Options

| Flag | Description | Default |
|------|-------------|---------|
| `--el-profile` | Execution profile for a manifest download: `minimal`, `full`, or `archive` | `minimal` |
| `--chain` | Network: `arc-testnet`, `arc-mainnet` | required |
| `--snapshot-url` | A snapshot manifest link or a snapshot server link; see [What `--snapshot-url` accepts](#what---snapshot-url-accepts) | the newest snapshot on `https://snapshots.arc.network/api` |
| `--execution-path` | Directory for EL data | `~/.arc/execution` |
| `--consensus-path` | Directory for CL data | `~/.arc/consensus` |
| `--force` | Restore selected layers and reset consensus state, keeping the validator key and WAL | disabled |

`--chain` is always required. It selects the network whose snapshots the tool
looks for in a server's list, and is passed to `arc-node-execution` to select
the chainspec for every execution restore.

There is no `--consensus-url` option. Minimal and full never download
consensus. Archive selects the consensus artifact paired with the execution
manifest in one entry of the server's storage v2 list. `--consensus-path`
therefore applies only to an archive restore or to the consensus reset performed
by `--force`.

Listing tests use wiremock rather than the live service. The live response is
edge cached for five minutes and rate limited at roughly thirty requests in two
minutes, so it cannot provide deterministic fixtures or a reliable test loop.

### Restore behavior

The `--force` flag authorizes replacing data
that no prior snapshot restore recorded, and it resets the consensus home when
execution is restored. This is distinct from the reth `download --force` flag
that `arc-snapshots` always passes internally for an execution restore. Reth's
flag only clears reth-owned paths: `db`, `rocksdb`, `static_files`, and
`reth.toml`. It does not remove the execution datadir, so operator files such as
`discovery-secret` and `known-peers.json` survive.

The profile determines the consensus policy:

- **Minimal/full, execution already up to date:** nothing is restored, and the
  existing consensus home is left untouched.
- **Minimal/full, execution needs restoring:** consensus is never downloaded.
  If `store.db` exists, the command stops before changing either layer and
  requires `--force`. With `--force`, execution is restored first, then the
  consensus home is reset and left without `store.db`.
- **Archive:** the greatest storage v2 block is selected and both artifacts
  come from that one entry. Consensus is restored before execution. Without
  `--force`, an existing snapshot-managed `store.db` is replaced while other
  home files remain. With `--force`, the consensus archive is downloaded first,
  the home is reset, and then the new `store.db` is extracted.

A consensus reset deletes only what a consensus home is known to hold: the old
`store.db`, the snapshot marker, the `.snapshot-tmp` staging directory, and
every entry under `config/` and `wal/` except `config/priv_validator_key.json`
and `wal/consensus.wal`. Other files in the home are left alone, so a
`--consensus-path` or `--home` that points at the wrong directory loses only
those entries. To perform the same reset manually, stop both node processes
and delete those entries, keeping the key and WAL in place. Back up the key
and WAL before starting; the validator key is not recoverable from snapshot
data.

Under `config/`, the reset preserves only the default key path
`config/priv_validator_key.json`. A consensus layer started with
`arc-node-consensus start --private-key <path>` pointing at another file under
`config/` has that key deleted; a key anywhere else survives. After such a key
is deleted, a node using remote signing silently generates a new P2P identity
(a new enode, which a validator must have re-allowlisted), while a node using
local signing fails to start. Back up a custom key under `config/` before a
forced restore.

Execution and consensus each use a `.snapshot-url` marker written only after a
restore succeeds. The execution marker also records `--el-profile`, so changing
profiles triggers a new execution restore. A re-signed URL retains the same
identity, while other query parameters remain part of the identity.

Data with no marker is ambiguous: it can belong to a node that synced normally
or to an interrupted restore. The tool stops instead of deleting it. A marker
for a different snapshot proves that the tool owns the existing data, so it may
replace that snapshot without Arc's `--force` policy override.

Consensus archives are downloaded into `<consensus home>/.snapshot-tmp` before
extraction. If the download fails, existing consensus data is left as it was,
and the partial download stays in `.snapshot-tmp` so the next run for the same
snapshot resumes it. A forced archive restore keeps this directory while it
resets the home; a forced minimal or full restore deletes it. The consensus
volume needs room for the compressed archive plus the store while the restore
runs. Before extraction, the consensus marker is removed so a partial
extraction cannot appear complete. Earlier versions staged the archive in a
`.snapshot-tmp` directory next to the data directories. A partial download
left there is no longer used and can be deleted.

Execution has no equivalent staging step: reth downloads into the datadir after
clearing its own paths, and Arc writes the marker only after reth finishes. An
interrupted execution restore therefore needs `--force` on the next run.

An execution-only bootstrap must start `arc-node-consensus` with `--full` or
`--minimal`, or with a non-zero value for `--prune.certificates.distance` or
`--prune.certificates.before`.
The CL starts with an empty store and adopts the execution tip.

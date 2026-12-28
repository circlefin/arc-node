# Running an Arc Node

Arc is an open, EVM-compatible Layer-1 blockchain. Anyone can run an Arc node — no permission required. Running your own node gives you independent verification of the chain and direct API access to the network.

## Table of Contents

- [What Your Node Does](#what-your-node-does)
- [Network](#network)
- [Binaries](#binaries)
  - [Configure network and paths](#configure-network-and-paths)
  - [Setup directories](#setup-directories)
  - [Download snapshots](#download-snapshots)
  - [Initialize consensus layer](#initialize-consensus-layer)
  - [Start execution layer](#start-execution-layer)
  - [Start consensus layer](#start-consensus-layer)
  - [Verify operation](#verify-operation)
- [Docker](#docker)
  - [Prerequisites](#prerequisites)
  - [Set environment variables](#set-environment-variables)
  - [Prepare data directory](#prepare-data-directory)
  - [Download the compose file](#download-the-compose-file)
  - [Download the snapshot](#download-the-snapshot)
  - [Start](#start)
  - [Verify](#verify)
  - [Docker monitoring](#docker-monitoring)
  - [Stop](#stop)
  - [Restarts and upgrades](#restarts-and-upgrades)
  - [Snapshot restores](#snapshot-restores)
    - [Move to a newer snapshot](#move-to-a-newer-snapshot)
    - [Interrupted restore](#interrupted-restore)
- [Operational Guide](#operational-guide)
  - [System Requirements](#system-requirements)
  - [Production Deployment](#production-deployment)
    - [Execution Layer Service](#execution-layer-service)
    - [Consensus Layer Service](#consensus-layer-service)
    - [Enable and Start](#enable-and-start)
  - [Monitoring](#monitoring)
    - [Halted consensus alerts](#halted-consensus-alerts)
  - [Sync tuning](#sync-tuning)
  - [Pruning](#pruning)
  - [Upgrades and rollback](#upgrades-and-rollback)

## What Your Node Does

- **Verifies every block** — Every block is cryptographically verified against the signatures of the validator set before it is accepted. Your node independently confirms that validators finalized each block;
- **Executes every transaction** — Every transaction is re-executed locally through the EVM. Your node maintains its own copy of the complete blockchain state;
- **Exposes a local RPC endpoint** — Your node provides a standard Ethereum JSON-RPC API (`http://localhost:8545`) for querying blocks, balances, and transactions, and for submitting calls directly against your own verified state.

If you start from a snapshot, as this guide recommends, your node takes the snapshot's data as given up to the snapshot's block, and verifies and executes every block after that.

An Arc node is composed of two processes:

- **Execution Layer (EL)**: executes finalized transactions and maintains the state of the blockchain;
- **Consensus Layer (CL)**: fetches finalized blocks, verifies their cryptographic signatures, and passes them to the EL for execution.

You can run a node using [binaries](#binaries) or [Docker](#docker). Refer to the [installation](installation.md) instructions to obtain the binaries or Docker images.

## Network

The commands in this guide read the network from `ARC_NETWORK`: `mainnet` or `testnet`. For binaries, set it in `~/.arc_env`, as in [Configure network and paths](#configure-network-and-paths). For Docker, export it, as in [Set environment variables](#set-environment-variables). A new testnet node cannot sync from genesis, so restore a snapshot before its first start.

## Binaries

### Configure network and paths

This guide adopts the following variables to define the network and the paths of Arc components:

| Variable        | Meaning                                                                    | Default               |
| --------------- | -------------------------------------------------------------------------- | --------------------- |
| `ARC_NETWORK`   | Network the node runs: `mainnet` or `testnet`                              | `mainnet`             |
| `ARC_HOME`      | Base directory of installation. Base location of data directories.         | `~/.arc`              |
| `ARC_EXECUTION` | Data directory for the Execution layer (EL)                                | `$ARC_HOME/execution` |
| `ARC_CONSENSUS` | Data directory for the Consensus layer (CL)                                | `$ARC_HOME/consensus` |
| `ARC_BIN_DIR`   | Directory where Arc binaries are installed. Must be included in the `PATH` | `$ARC_HOME/bin`       |
| `ARC_RUN`       | Runtime directory for both Execution (EL) and Consensus (CL) layers.       | `/run/arc`            |

In a simplified version, define `$ARC_NETWORK`, `$ARC_HOME` and `$ARC_RUN` once, then use the derived variables in the remaining of this guide:

```sh
cat << "EOF" > ~/.arc_env
# Network to run: mainnet or testnet
ARC_NETWORK=mainnet

# Base directory for Arc node data (default: ~/.arc)
ARC_HOME="${ARC_HOME:-$HOME/.arc}"
ARC_BIN_DIR="${ARC_BIN_DIR:-$ARC_HOME/bin}"

# Linux runtime directory:
ARC_RUN="/run/arc"

# macOS runtime directory:
# ARC_RUN="$ARC_HOME/run"

ARC_EXECUTION=$ARC_HOME/execution
ARC_CONSENSUS=$ARC_HOME/consensus

export ARC_NETWORK ARC_HOME ARC_BIN_DIR ARC_RUN ARC_EXECUTION ARC_CONSENSUS
export PATH="$ARC_BIN_DIR:$PATH"
EOF
```

Source it to load these variables into your current shell session:

```sh
source ~/.arc_env
```

Or using the POSIX shorthand: `. ~/.arc_env`

### Setup directories

The standard `arcup` installation sets up `$ARC_HOME=~/.arc` as base directory. Create the **data directories** for the execution and consensus layers:

```sh
mkdir -p "$ARC_EXECUTION" "$ARC_CONSENSUS" "$ARC_BIN_DIR"
```

To set up the **runtime directory** in a **Linux** environment:

```sh
sudo install -d -o $USER "$ARC_RUN"
```

> When running Arc as a systemd service, `RuntimeDirectory=arc` sets up `/run/arc` automatically — the last command is not needed.

To set up the **runtime directory** in a **macOS** environment, uncomment the `ARC_RUN="$ARC_HOME/run"` line above and run:

```sh
mkdir -p "$ARC_RUN"
```

Confirm that the installed binaries are available before downloading snapshots:

```sh
arc-snapshots --version
arc-node-execution --version
arc-node-consensus --version
```

### Download snapshots

Restoring a **snapshot** is the strongly recommended way to bootstrap a node.
If you skip it, a mainnet node syncs from genesis, which is very slow, while a testnet node cannot sync from genesis at all.

To restore the latest snapshot for your network:

```sh
arc-snapshots download \
  --chain=arc-$ARC_NETWORK \
  --el-profile=full \
  --execution-path "$ARC_EXECUTION" \
  --consensus-path "$ARC_CONSENSUS"
```

Published execution snapshots use reth's storage v2 manifest format.
`--el-profile` chooses how much execution history to fetch: `minimal`, `full`,
or `archive`. It defaults to `minimal`, including for an explicit
`--snapshot-url`. The example passes `full` because the execution and consensus layers below
start with `--full`. An archive node must pass `--el-profile=archive`;
omitting the flag produces a minimal restore.

`minimal` and `full` restore execution only and never download consensus.
`archive` restores both artifacts from one storage v2 entry, consensus first.
Automatic resolution selects the greatest listed block.
`--snapshot-url` picks the snapshot instead: a manifest link restores that
snapshot, and a snapshot server link such as `https://snapshots.arc.network/api`
restores that server's newest one. For an archive restore, a manifest link must
have the form `<server>/download/.../manifest.json` and be in that server's
list, so its paired consensus archive can be selected. See
[What `--snapshot-url` accepts](../crates/snapshots/README.md#what---snapshot-url-accepts)
for the exact rules.
Note that, in `v0.9.0`, `--execution-url` was renamed `--snapshot-url`,
the `--consensus-url` flag was removed, `--chain` is now always required,
and `--consensus-path` applies only to archive restores and `--force` resets.

`arc-snapshots` invokes `arc-node-execution download --force` for every
execution restore (reth v2.3.0 or newer is required).
That internal reth flag selectively removes only reth-owned data. Files such as
`discovery-secret` and `known-peers.json` remain in the execution datadir.

Stop both node processes before running the snapshot tool.

Do not pass a presigned manifest URL to `--snapshot-url`. A presigned URL is a download link with a temporary signature at the end, and that signature only works for the one file the link points to. A snapshot is made of many files: the manifest lists them, and reth downloads each one with its own request. Those requests do not include the signature, so if the files can only be downloaded with one, the restore fails.

If the execution layer is already up to date, a minimal or full rerun leaves the
consensus home untouched.  If execution must be restored while consensus contains
`store.db`, the command stops before changing either layer and requires
`--force`. That flag authorizes replacing execution data and resets
the consensus home: it deletes `store.db`, the snapshot marker, the staging
directory, and everything under `config/` and `wal/` except
`config/priv_validator_key.json` and `wal/consensus.wal`. Other files in the
home are left alone. For archive, it resets the home before extracting the
downloaded `store.db`. A custom `--private-key` stored under `config/` is
deleted, so back it up first. See
[`crates/snapshots/README.md`](../crates/snapshots/README.md#restore-behavior)
for the complete rules.

> **Download sizes:** Minimal and full fetch only the execution components for
> their profiles. Archive additionally downloads the consensus artifact. Check
> the current snapshot listing and manifest when sizing storage and transfer
> capacity. For an archive restore, the consensus volume needs room for the
> compressed archive plus the store while the restore runs.

### Initialize consensus layer

This is a one-time setup. It creates a private key file that the consensus layer needs to start. A node in follow mode never uses the key itself: it signs nothing and creates a new temporary identity every time it starts.

```sh
arc-node-consensus init --home $ARC_CONSENSUS
```

### Start execution layer

The Execution Layer (EL) is deployed by the `arc-node-execution` binary and started as follows:

```sh
arc-node-execution node \
  --chain arc-$ARC_NETWORK \
  --datadir $ARC_EXECUTION \
  --full \
  --ipcpath $ARC_RUN/reth.ipc \
  --auth-ipc --auth-ipc.path $ARC_RUN/auth.ipc \
  --http --http.addr 127.0.0.1 --http.port 8545 \
  --http.api eth,net,web3,txpool,trace,debug \
  --arc.tx.relays https://rpc.$ARC_NETWORK.arc.io,https://rpc.drpc.$ARC_NETWORK.arc.io,https://rpc.blockdaemon.$ARC_NETWORK.arc.io,https://rpc.quicknode.$ARC_NETWORK.arc.io \
  --metrics 127.0.0.1:9001 \
  --disable-discovery \
  --enable-arc-rpc
```

The `--chain` parameter configures the genesis file. `--chain arc-$ARC_NETWORK` selects the genesis configuration bundled in the binary for that network. Replace with `--chain /path/to/genesis.json` if you have a custom genesis file.

The `--http`, `--http.addr`, and `--http.port` parameters expose a standard Ethereum [JSON-RPC API](https://reth.rs/jsonrpc/intro). The `--http.api` parameter defines the available RPC endpoints. `--arc.tx.relays` forwards `eth_sendRawTransaction` and `eth_sendRawTransactionSync` to those upstreams in the order written, and serves every other method from this node. `--arc.tx.relays.timeout` (default `10s`) is how long each upstream attempt may take before the node tries the next URL. See [Transaction forwarding](./tx-forwarding.md) for the failover rules. Do not also set `--rpc.forwarder`. The node refuses to start when both are set.

`arc-node-execution` accepts the parameters of a `reth` node, with these exceptions. It rejects `--builder.extradata`, because Arc stores the next block's base fee in that header field. It refuses a `--rpc.pending-block` value other than `none` unless you also pass `--arc.expose-pending-txs`. And, as noted above, it refuses `--rpc.forwarder` together with `--arc.tx.relays`. Arc also changes some of reth's defaults, so a default shown in reth's [documentation](https://reth.rs/cli/reth/node/) may not be the one Arc uses.

For externally-reachable nodes, consider adding `--public-api`. It enforces hiding of pending-tx RPCs (a potential MEV vector) and warns if `--http.api` / `--ws.api` exposes namespaces beyond the safe set (`eth`, `net`, `web3`, `rpc`).

On high-traffic public endpoints, raise `--rpc.max-connections` (default `250`) and `--rpc.max-subscriptions-per-connection` (default `32`) if clients see `MaxConnections` or `TooManySubscriptions` errors. The defaults bound WebSocket log-fanout memory growth and should only be raised, not lowered.

`--rpc.max-blocking-io-requests` (default `64`) limits how many `eth_call`, `eth_callMany`, `eth_simulateV1`, and `eth_getLogs` range scans run at once; further requests wait for a slot. Keep it below `--rpc.max-connections`, or it never takes effect.

A database read transaction held longer than `--db.read-transaction-timeout` seconds (default `60`) is aborted, and the request that opened it fails. This is usually a slow `eth_call`, `eth_getLogs`, or trace over old state. Raise it for heavy archive or tracing workloads; `0` removes the limit and is not recommended on public endpoints.

On nodes that serve RPC traffic, consider adding `--consensus-ipcpath $ARC_RUN/consensus.ipc`. It starts a second IPC server reserved for the consensus layer. That server runs its own `eth` API instance, with its own blocking-IO permits and state cache (sized by `--rpc.max-blocking-io-requests` and `--rpc-cache.*`, like the public one), so `eth_call`, `eth_getLogs`, and similar calls on HTTP, WS, or `--ipcpath` cannot use up the permits the consensus layer's calls need. It serves only `eth_chainId`, `eth_getBlockByNumber`, and `eth_call`, and its path must differ from `--ipcpath` and `--auth-ipc.path`.

For `eth_getLogs`, `--rpc.max-blocks-per-filter` limits the block range scanned
by one filter (default `100000`), while `--rpc.max-logs-per-response` limits the
number of logs returned by one response (default `20000`). These inherited Reth
limits apply to the node itself. The Arc public mainnet RPC currently rejects
ranges above 10,000 blocks with JSON-RPC error `-32600`
(`Query exceeds max block range of 10000`), so clients using the public gateway
should paginate below that limit. Other gateways or reverse proxies may enforce
different stricter limits independently.

### Start consensus layer

After starting the [execution layer](#start-execution-layer), in a different terminal, start the consensus layer:

```sh
arc-node-consensus start \
  --home $ARC_CONSENSUS \
  --full \
  --eth-socket $ARC_RUN/reth.ipc \
  --execution-socket $ARC_RUN/auth.ipc \
  --rpc.addr 127.0.0.1:31000 \
  --follow \
  --follow.endpoint https://rpc.$ARC_NETWORK.arc.io,wss=rpc.$ARC_NETWORK.arc.io \
  --follow.endpoint https://rpc.drpc.$ARC_NETWORK.arc.io,wss=rpc.drpc.$ARC_NETWORK.arc.io \
  --follow.endpoint https://rpc.blockdaemon.$ARC_NETWORK.arc.io,wss=rpc.blockdaemon.$ARC_NETWORK.arc.io/websocket \
  --follow.endpoint https://rpc.quicknode.$ARC_NETWORK.arc.io,wss=rpc.quicknode.$ARC_NETWORK.arc.io \
  --metrics 127.0.0.1:29000
```

The consensus layer attempts to connect to the execution layer via the provided `--eth-socket`. For this reason, always start the execution layer first. Otherwise, the consensus layer may fail to start, if it fails to connect to the companion execution layer.

If the execution layer runs with `--consensus-ipcpath`, pass that path as `--eth-socket`, for example `--eth-socket $ARC_RUN/consensus.ipc`.

The consensus layer operates in **follow** mode and retrieves finalized blocks from the endpoints above.

After a snapshot restore the node may still be behind the live tip. By default the consensus layer catches up height by height.

### Verify operation

After starting both the consensus and execution layer, wait about 30 seconds. Then, check the latest block height:

```sh
curl -s -X POST http://localhost:8545 \
  -H "Content-Type: application/json" \
  -d '{ "jsonrpc": "2.0", "method": "eth_blockNumber", "params": [], "id": 1}'
```

The produced output is in JSON format. The `result` field is the latest block height, in hexadecimal (you can use `printf "%0d"` to translate it into decimal). It should increase over time. If it does not, check the logs of the consensus layer for errors. Common causes are mismatched `$ARC_RUN` between the two processes, or the consensus layer not reaching any follow endpoint. If you restored a snapshot, the height should start at or above the snapshot's block. A height that starts near `0x0` means the node is not using the restored data and is attempting to sync from genesis: check that `--datadir` is the directory you passed to `arc-snapshots` as `--execution-path`.

> Notice that this command queries the execution layer's HTTP server offering a local JSON-RPC API. If the address and port of the HTTP endpoint are configured differently than the above example, adapt the command accordingly.

## Docker

As an alternative to running binaries directly, you can run an Arc node using Docker containers. See [Installation: Docker](installation.md#docker) for how to obtain the images.

### Prerequisites

- [Docker Engine](https://docs.docker.com/engine/install/) 24+ with BuildKit
- [Docker Compose](https://docs.docker.com/compose/install/) v2
- Meets the [system requirements](#system-requirements)

### Set environment variables

The compose file reads the network and images from environment variables. In each shell, set the network, version, data directory, and image references before running any `docker compose` command, including `logs` and `down`. Refer to the [Versions](installation.md#versions) table for the current release:

```sh
export ARC_NETWORK=mainnet   # or testnet
export ARC_VERSION=<version>
export ARC_HOME=~/.arc
```

If you pulled pre-built images from Cloudsmith:

```sh
export ARC_EXECUTION_IMAGE=docker.cloudsmith.io/circle/arc-network/arc-execution:$ARC_VERSION
export ARC_CONSENSUS_IMAGE=docker.cloudsmith.io/circle/arc-network/arc-consensus:$ARC_VERSION
```

If you built the images locally:

```sh
export ARC_EXECUTION_IMAGE=arc-execution:$ARC_VERSION
export ARC_CONSENSUS_IMAGE=arc-consensus:$ARC_VERSION
```

### Prepare data directory

Create both data directories on the host before running Docker Compose, so
Docker does not create them as root:

```sh
mkdir -p "$ARC_HOME/execution" "$ARC_HOME/consensus"
```

On Linux hosts running rootful Docker Engine, the Arc images run as UID and GID
999. Give that user ownership of the data directories and permission to
traverse `$ARC_HOME`:

```sh
sudo chown -R 999:999 \
  "$ARC_HOME/execution" \
  "$ARC_HOME/consensus"
chmod a+x "$ARC_HOME"
```

Limit the ownership change to these two data directories. The Binaries section
uses `$ARC_HOME/bin` for Arc binaries, and that directory should remain owned by
the host user. Docker Desktop users can skip the `chown` and `chmod` commands.

### Download the compose file

Download `docker-compose.yml` into a working directory:

```sh
curl -O https://raw.githubusercontent.com/circlefin/arc-node/v${ARC_VERSION}/deployments/docker-compose.yml
```

### Download the snapshot

Run from the directory containing `docker-compose.yml`:

```sh
docker compose run --rm arc-snapshots
```

This downloads the execution layer's data from the latest snapshot for the network in `ARC_NETWORK`, with the
`full` profile to match the node's `--full` pruning.
The consensus layer needs no download: it starts from the execution layer's tip.
To plan disk space and download time, see the **Download sizes** note under
[Download snapshots](#download-snapshots).
If you skip this step, a mainnet node syncs from genesis, which is very slow, while a testnet node cannot sync from genesis at all.

Do not use `docker compose --profile restore up`. It starts the download and the nodes at the same time, so the download and reth can write to the same execution directory.

### Start

Start the stack from the same directory:

```sh
docker compose up -d
```

On the first `up`, init containers automatically:

1. Initialize the consensus layer private key
2. Prepare the shared IPC socket volume

### Verify

After `docker compose up -d` starts the EL and CL containers, wait about 30 seconds, then check the latest block height:

```sh
curl -s -X POST http://localhost:8545 \
  -H "Content-Type: application/json" \
  -d '{ "jsonrpc": "2.0", "method": "eth_blockNumber", "params": [], "id": 1}'
```

The `result` field should increase over time as the node catches up with the network. If it does not, check logs:

```sh
docker compose logs -f
```

### Docker monitoring

The containers expose Prometheus metrics on the host:

| Endpoint                  | Description             |
| ------------------------- | ----------------------- |
| `localhost:9001/metrics`  | Execution Layer metrics |
| `localhost:29000/metrics` | Consensus Layer metrics |

Set up the [halted consensus alerts](#halted-consensus-alerts) on the consensus layer endpoint. `restart: unless-stopped` does not restart a consensus layer that has halted.

### Stop

```sh
docker compose down
```

Node data persists in `$ARC_HOME`. To remove all data and start fresh on Linux
with rootful Docker Engine, use `sudo` because the data directories belong to
UID 999. Docker Desktop users can omit `sudo`:

```sh
# down -v also removes the named sockets volume. The data is deleted only if it succeeds.
docker compose down -v && sudo rm -rf "${ARC_HOME:?}/execution" "${ARC_HOME:?}/consensus"
```

This also deletes the consensus layer's private key file. A node in follow mode does not use the key, and the next `docker compose up` creates a new one.

Before starting again, repeat [Prepare data directory](#prepare-data-directory). Otherwise Docker recreates the two directories as root, and the containers cannot write to them. Then repeat [Download the snapshot](#download-the-snapshot). Without it, a mainnet node syncs from genesis, which is very slow, while a testnet node cannot sync from genesis at all.

### Restarts and upgrades

To restart the node, stop the stack and start it again:

```sh
docker compose down
docker compose up -d
```

To upgrade to a new release:

1. Read the new release's section of [`BREAKING_CHANGES.md`](../BREAKING_CHANGES.md). Changes to metrics, log messages and RPC output apply to Docker nodes too, and so do changes to any flags you added to the compose file.
2. Stop the stack:

   ```sh
   docker compose down
   ```

3. If you might roll back, back up `$ARC_HOME/execution` and `$ARC_HOME/consensus` now.
4. Set `ARC_VERSION` to the new release and export both image variables again, as in [Set environment variables](#set-environment-variables). The image variables take the value of `$ARC_VERSION` when you export them, so changing `ARC_VERSION` alone does not change them. Make sure `ARC_NETWORK` is set to your node's network. The unmodified compose file shipped before v0.9.0 ran testnet.
5. Download the new release's compose file, as in [Download the compose file](#download-the-compose-file). It replaces the previous file, which can pass flags the new release no longer accepts.
6. Start the stack:

   ```sh
   docker compose up -d
   ```

To roll back, stop the stack, restore both directories with their original ownership, set `ARC_VERSION` back to the previous release, export the image variables again, download that release's compose file, and reapply any changes you had made to it. Compose files older than v0.9.0 do not read `ARC_NETWORK`; their unmodified configuration runs testnet.

### Snapshot restores

#### Move to a newer snapshot

Run these commands when you want to update the snapshot:

```sh
docker compose down
docker compose run --rm arc-snapshots --force
docker compose up -d
```

This re-downloads the execution snapshot and moves the node back to the snapshot's block.

#### Interrupted restore

Execution is marked as restored only after reth finishes.
An interrupted run leaves data without a restore record.
A rerun stops rather than replacing that data. Run this command before starting the stack:

```sh
docker compose run --rm arc-snapshots --force
```

`FORCE_SNAPSHOT_RESTORE=true` has no effect on this stack. `arc-snapshots` does not read it; `--force` is how a clean restore is requested.

The forced reset keeps the validator key and consensus WAL.
It deletes `store.db`, the snapshot marker, and the other files under
`/data/consensus/config` and `/data/consensus/wal`.
The CL then starts with an empty store and adopts the execution tip because this compose
configuration enables certificate pruning with `--full`.

## Operational Guide

### System Requirements

| Component | Minimum                            |
| --------- | ---------------------------------- |
| CPU       | Higher clock speed over core count |
| Memory    | 64 GB+                             |
| Storage   | 1 TB+ NVMe SSD (TLC recommended)   |
| Network   | Bandwidth: Stable 24 Mbps+         |

Check out [reth system requirements](https://reth.rs/run/system-requirements/) for more info on EL configuration.

**Note**: during periods of sustained high load, such as during startup or extended sync if the node is far behind, the execution layer memory may surge on some hardware. This should not be an issue if running with the suggested System Requirements.

The execution layer (Reth) applies soft persistence backpressure automatically. When the gap between the chain tip and the last block written to disk reaches its threshold (`--engine.persistence-backpressure-threshold`, default 16), Reth stops processing new Engine API requests and delays their replies until persistence catches up; it does not reject them. Because the consensus layer submits blocks one at a time and waits for each reply, this also throttles the consensus layer, which constrains memory growth. Avoid setting `--engine.persistence-backpressure-threshold` to a very large value, since that weakens this protection.

A sufficiently long persistence cycle can delay an Engine API reply past its timeout. During startup replay such a timeout is fatal: the consensus process exits and must be restarted. During value sync it is not fatal: the node simply requests the block again and keeps catching up.

Arc defaults the persistence threshold to 5, state masking (`--engine.num-state-masking-blocks`) to 0, and the backpressure threshold to 16. Reth keeps the newest 5 canonical blocks in memory and writes each block to disk once it is 5 blocks behind the head. If you override these, the backpressure threshold must be strictly greater than the persistence threshold (`--engine.persistence-threshold`), and a non-zero masking value plus the memory block buffer target (`--engine.memory-block-buffer-target`, default `min(threshold, 5)`) must be less than the persistence threshold, or Reth rejects the configuration at startup.

### Production Deployment

For production, run both processes as systemd services.

> **Note:** Your shell fills in `$USER`, `$ARC_NETWORK`, `$ARC_HOME`, `$ARC_EXECUTION`, `$ARC_CONSENSUS`, and `$(command -v …)` when it writes each service file. Run `source ~/.arc_env` first, and make sure the Arc binaries are on your `PATH`: `$(command -v …)` becomes the full path of each binary, wherever you installed it. Review the generated file with `sudo cat /etc/systemd/system/arc-execution.service` after creation to confirm the paths are correct.

#### Execution Layer Service

```sh
sudo tee /etc/systemd/system/arc-execution.service > /dev/null <<EOF
[Unit]
Description=Arc Node - Execution Layer
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$USER
Group=$USER
RuntimeDirectory=arc
Environment=RUST_LOG=info
WorkingDirectory=$ARC_HOME
ExecStart=$(command -v arc-node-execution) node \
  --chain arc-$ARC_NETWORK \
  --datadir $ARC_EXECUTION \
  --full \
  --disable-discovery \
  --ipcpath /run/arc/reth.ipc \
  --auth-ipc \
  --auth-ipc.path /run/arc/auth.ipc \
  --http \
  --http.addr 127.0.0.1 \
  --http.port 8545 \
  --http.api eth,net,web3,txpool,trace,debug \
  --metrics 127.0.0.1:9001 \
  --enable-arc-rpc \
  --arc.tx.relays https://rpc.$ARC_NETWORK.arc.io,https://rpc.drpc.$ARC_NETWORK.arc.io,https://rpc.blockdaemon.$ARC_NETWORK.arc.io,https://rpc.quicknode.$ARC_NETWORK.arc.io

Restart=always
RestartSec=10
KillSignal=SIGTERM
TimeoutStopSec=300
StandardOutput=journal
StandardError=journal
SyslogIdentifier=arc-execution
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
EOF
```

#### Consensus Layer Service

```sh
sudo tee /etc/systemd/system/arc-consensus.service > /dev/null <<EOF
[Unit]
Description=Arc Node - Consensus Layer
After=arc-execution.service
Requires=arc-execution.service

[Service]
Type=simple
User=$USER
Group=$USER
Environment=RUST_LOG=info
WorkingDirectory=$ARC_HOME
ExecStart=$(command -v arc-node-consensus) start \
  --home $ARC_CONSENSUS \
  --full \
  --eth-socket /run/arc/reth.ipc \
  --execution-socket /run/arc/auth.ipc \
  --rpc.addr 127.0.0.1:31000 \
  --follow \
  --follow.endpoint https://rpc.$ARC_NETWORK.arc.io,wss=rpc.$ARC_NETWORK.arc.io \
  --follow.endpoint https://rpc.drpc.$ARC_NETWORK.arc.io,wss=rpc.drpc.$ARC_NETWORK.arc.io \
  --follow.endpoint https://rpc.blockdaemon.$ARC_NETWORK.arc.io,wss=rpc.blockdaemon.$ARC_NETWORK.arc.io/websocket \
  --follow.endpoint https://rpc.quicknode.$ARC_NETWORK.arc.io,wss=rpc.quicknode.$ARC_NETWORK.arc.io \
  --metrics 127.0.0.1:29000

Restart=always
RestartSec=10
KillSignal=SIGTERM
TimeoutStopSec=300
StandardOutput=journal
StandardError=journal
SyslogIdentifier=arc-consensus
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
EOF
```

#### Enable and Start

```sh
sudo systemctl daemon-reload
sudo systemctl enable arc-execution arc-consensus
sudo systemctl start arc-execution arc-consensus
```

### Monitoring

For a Prometheus + Grafana setup on a single host, see [Monitoring an Arc Node](./monitoring.md).

```sh
# Check service status
sudo systemctl status arc-execution
sudo systemctl status arc-consensus

# Check block height (should be steadily increasing)
cast block-number --rpc-url http://localhost:8545

# Check latest block
cast block --rpc-url http://localhost:8545

# View logs
sudo journalctl -u arc-execution -f
sudo journalctl -u arc-consensus -f
```

> `cast` requires [Foundry](https://www.getfoundry.sh/introduction/installation).

For production monitoring, scrape the Prometheus metrics endpoints with Grafana:

| Endpoint                  | Description             |
| ------------------------- | ----------------------- |
| `localhost:9001/metrics`  | Execution Layer metrics |
| `localhost:29000/metrics` | Consensus Layer metrics |

#### Halted consensus alerts

In two failure states, the consensus layer stops making progress but keeps running, and its `/health` endpoint fails. Because the process does not exit, neither systemd (`Restart=always`) nor Docker (`restart: unless-stopped`) restarts it, and the node keeps serving JSON-RPC from a block height that no longer increases. To notice either state, configure these Prometheus alerts on the consensus layer metrics endpoint (recommended):

```yaml
- alert: ArcFinalizationRejected
  expr: arc_malachite_app_finalization_rejected == 1
  for: 0m
  labels:
    severity: critical
  annotations:
    summary: Execution layer rejected a decided block
    description: >-
      Consensus halted because the execution layer rejected a block that
      consensus had already decided. A restart replays the same block and
      halts again.
- alert: ArcConsensusSafetyFailure
  expr: malachitebft_core_consensus_node_safety_failure == 1
  for: 0m
  labels:
    severity: critical
  annotations:
    summary: Consensus halted on a safety failure
    description: >-
      The consensus engine stopped on a safety failure. Find and fix the
      cause before restarting the node.
```

- `arc_malachite_app_finalization_rejected` becomes `1` when the execution layer rejects a block that consensus has already decided. The node stays halted until it is stopped. A restart replays the same block and halts again, so restarting does not help.
- `malachitebft_core_consensus_node_safety_failure` becomes `1` when the consensus engine stops on a safety failure, for example when it cannot durably write a write-ahead log (WAL) entry. The gauge resets when the process restarts. Find and fix the cause, such as a disk problem, before you restart the node.

### Sync tuning

This section covers how a node in follow mode fetches blocks, and what to change when an endpoint is remote or slow.

For each range of heights, the node sends two JSON-RPC batch requests to one endpoint: `arc_getCertificate` for the commit certificates and `eth_getBlockByNumber` for the blocks, with full transaction bodies. Certificates are verified against the validator set before the blocks reach the execution layer, so an endpoint is trusted for availability, not correctness — but it must serve the `arc` namespace (`arc_getCertificate`), which `--enable-arc-rpc` exposes on the execution layer. A `newHeads` WebSocket subscription per endpoint is what tells the node an endpoint is ahead; if no header arrives within `--follow.stale-timeout` (default `30s`) the node treats the subscription as stale, reconnects, and increments `arc_rpc_sync_ws_stale_total`.

Repeat `--follow.endpoint` for multiple endpoints, as the [example above](#start-consensus-layer) does, and use at least two in production. A single endpoint is both the only peer a failed range can be retried against and the only source of head notifications, so sync stalls for as long as that one provider is unhealthy. With `--follow` and no `--follow.endpoint`, the node resolves a single built-in default for its chain: testnet has one, mainnet does not, so on mainnet at least one endpoint is required or startup fails.

| Variable | Default | Effect |
| --- | --- | --- |
| `ARC_SYNC_BATCH_SIZE` | `5` | Maximum heights per sync request. |
| `ARC_SYNC_REQUEST_TIMEOUT` | `10s` | How long to wait for a request before cancelling the fetch and re-requesting the range. |

The defaults suit a remote or public endpoint, so most operators need no tuning. Raise the timeout further, to `30s`, if requests still miss it over a very high-latency link or against consistently large blocks.

Both are read once at startup, so changes need a restart. Applied overrides are listed in the `Applied environment variable overrides to consensus config` log line.

What misses the deadline is response size, not request count, so a smaller batch helps and a larger one hurts. A longer timeout only bounds a slow attempt and costs nothing when fetches are healthy. A node that keeps missing the deadline re-requests the same range indefinitely: repeated `Fetch failed` warnings while local `eth_blockNumber` stays flat. Up to `ARC_SYNC_PARALLEL_REQUESTS` (default `5`) requests are in flight at once, so the batch size also scales what a rate-limited endpoint sees.

Set them on the consensus process: `Environment=` lines alongside `Environment=RUST_LOG=info` in the [consensus layer service](#consensus-layer-service), or an `environment:` block on the consensus service under [Docker Compose](#download-the-compose-file).

### Pruning

The `--full` and `--minimal` flags are accepted by both the CL and EL and will enable pruning.
On the CL, certificate pruning also lets the node start when the execution layer is ahead of the consensus layer, for example after an execution-only snapshot restore. The node resumes consensus one block above the execution tip and never fetches the certificates it skipped, so it cannot serve history below that height. Without certificate pruning, startup fails while the execution layer is ahead of the consensus layer. Pruning is enabled by `--full`, `--minimal`, or a positive `--prune.certificates.distance` or `--prune.certificates.before`. Keep it enabled on later restarts: turning it off while the consensus layer is behind the execution layer makes startup fail.

`--full` and `--minimal` are the execution layer's two pruning presets: both fully prune sender recovery. `--full` configures a distance of 237,600 for every other segment, roughly 33 hours at 0.5 seconds per block. `--minimal` configures a distance of 10,064 for account history, storage history, and block bodies, roughly 1.4 hours, and 64 for receipts and transaction lookup. Running with neither keeps everything (archive).

See the [execution binary reference](../crates/node/README.md) for the exact per-preset retention. Published snapshots are in `archive` format (i.e., not pruned), and `--el-profile` decides what profile to download, so start the node with the preset you passed to `arc-snapshots`. That combination needs nothing extra. Two other cases do need the offline procedure below:

> [!IMPORTANT] **One-time step when moving an existing `--minimal` node onto v0.9.0 or later.** v0.9.0 lowers the minimal preset's block body retention from a distance of 237,600 to 10,064. A node already running `--minimal` picks up the smaller window on its first start with the new binary, even though no flag changed: the CLI rewrites `reth.toml`, and the online pruner then deletes roughly 227,500 blocks of bodies while racing to tip, which can leave the node stuck in sync. Run the offline procedure below once, before that first start. Once a node has completed this procedure, later upgrades do not need it again.
>
> **Switching to a smaller preset.** Starting directly with `--minimal` on data from a `--full` or archive node, or with `--full` on data from an archive node, carries the same risk, for the same reason. Prune offline first. In the steps below, the target preset is `--minimal` for the one-time step above, or the preset you are switching to:
>
> 1. Stop `arc-node-execution` and `arc-node-consensus`.
> 2. Delete `$ARC_EXECUTION/reth.toml`.
> 3. Briefly start the EL with the target preset (plus your steady-state flags) until the `Saving prune config to toml file` log line, then stop it. The `prune` subcommand reads its target profile from `reth.toml`, not from the preset flag, so this step is what writes it.
> 4. Confirm `$ARC_EXECUTION/reth.toml` has a `[prune.segments.bodies_history]` section containing `distance = 10064` for `--minimal`, or `distance = 237600` for `--full`.
> 5. Run `arc-node-execution prune --chain arc-$ARC_NETWORK --datadir $ARC_EXECUTION`. Do not omit `--chain`; otherwise, the command assumes mainnet.
> 6. Start both layers with the target preset.
>
> To move to a larger preset (from `--minimal` to `--full`, or from either to archive), stop both layers, delete `reth.toml`, and restart with `--full`, or with neither preset flag for archive. Reth keeps more history from then on, but does not bring back history it already pruned. To get that history, restore a snapshot with the matching `--el-profile` instead, before restarting. The restore may need `--force`; see [Download snapshots](#download-snapshots).

### Upgrades and rollback

A release can change the on-disk format of the execution or consensus data, and an older release cannot read data in the newer format. The release notes say when this applies. v0.9.0 is such a release for both layers: v0.8.x cannot open data that v0.9.0 has run on.

If you might roll back, stop both layers and back up `$ARC_EXECUTION` and `$ARC_CONSENSUS` before the first start on the new release. To roll back, stop both layers, restore both backups, and start the previous release. On a validator, the `$ARC_CONSENSUS` backup contains `config/priv_validator_key.json`, so protect it as you would the key itself.

**Upgrading from v0.8.x to v0.9.0.** These steps are for nodes run from binaries. A Docker node needs only the procedure in [Restarts and upgrades](#restarts-and-upgrades), because the v0.9.0 compose file already contains the configuration changes.

1. Read the [v0.9.0 section of `BREAKING_CHANGES.md`](../BREAKING_CHANGES.md#v090).
2. Stop both layers.
3. If you might roll back, back up both data directories as described above.
4. Install the v0.9.0 binaries for both layers, without starting either, for example with `arcup --install v0.9.0` (see [Installation](installation.md)). Upgrade both layers together: running one layer on v0.8.x and the other on v0.9.0 is not supported. Then check that the node will run the new binaries:
   - `command -v arc-node-execution` and `command -v arc-node-consensus` print where the binaries are. Run each of those paths with `--version` and check that it prints `v0.9.0`.
   - If you run the node with systemd, `systemctl cat arc-execution arc-consensus | grep ExecStart` must show the same paths. Units written from the v0.8.x guide point at `/usr/local/bin`. If yours do, change only the `ExecStart` paths, then run `sudo systemctl daemon-reload`.
5. Update the launch configuration:
   - Remove `--execution-persistence-backpressure` and `--execution-persistence-backpressure-threshold` from the consensus layer command. The v0.9.0 consensus layer does not start with them. The execution layer now applies backpressure itself (see [System Requirements](#system-requirements)). If you run the node as a systemd service, edit `/etc/systemd/system/arc-consensus.service`, then run `sudo systemctl daemon-reload` so systemd picks up the change.
   - If the two layers run on separate hosts and connect over RPC (`--eth-rpc-endpoint`, `--execution-endpoint`, `--execution-ws-endpoint`, `--execution-jwt`), move them onto one host and connect them over IPC, as in [Start execution layer](#start-execution-layer) and [Start consensus layer](#start-consensus-layer). v0.9.0 removed these flags.
   - Set the node's network in your existing `~/.arc_env`. If you followed the v0.8.x guide, your node might be running testnet: add or update the line `export ARC_NETWORK=testnet`. If your node runs mainnet, use `export ARC_NETWORK=mainnet` instead. Edit the file rather than recreating it from [Configure network and paths](#configure-network-and-paths): that template replaces the whole file and sets `mainnet`. Then run `source ~/.arc_env`. The commands in this guide use `ARC_NETWORK` to select the node's network. Existing systemd units keep the values they were written with.
6. Start the node. If it runs with `--minimal`, follow the one-time offline procedure in [Pruning](#pruning), which ends by starting both layers. Otherwise, start the execution layer, then the consensus layer.

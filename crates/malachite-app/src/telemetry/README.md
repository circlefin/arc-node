# Call-home telemetry

Telemetry is opt-in and runs only on validator nodes. It sends consensus
diagnostics to help detect validator and network problems with minimal impact
on consensus.

## Run it

Add `--telemetry` to the validator's existing startup command:

```console
arc-node-consensus start [existing validator options] --validator --telemetry
```

Mainnet, testnet, and devnet use built-in HTTPS ingest endpoints. Localdev,
private networks, and endpoint overrides must also set an endpoint:

```console
arc-node-consensus start [existing validator options] --validator --telemetry \
  --telemetry.endpoint=https://example.com/v1
```

Plain HTTP is accepted only for loopback testing. Full, RPC, and follow nodes do
not start the sender even when telemetry is enabled. Look for
`Enabling call-home telemetry` at startup. Telemetry does not backfill past
heights: the cursor starts at the current decided height on first enable.
Disabling telemetry discards the stored cursor.

### Options

The defaults are suitable for normal operation:

| Option | Default | Description |
| --- | --- | --- |
| `--telemetry` | Disabled | Enables telemetry. |
| `--telemetry.endpoint` | Network endpoint | Uses the built-in mainnet, testnet, or devnet endpoint. Other networks require an override. |
| `--telemetry.db-poll-interval-ms` | `5000` ms | Interval between consensus database polls. |
| `--telemetry.api-poll-interval-ms` | `10000` ms | Interval between consensus state, network state, status, and metrics snapshots. `0` disables these snapshots but not the once-per-process configuration snapshot. |
| `--telemetry.max-heights-per-bundle` | `64` | Maximum heights per bundle. |
| `--telemetry.max-bundle-bytes` | `1048576` bytes (1 MiB) | Maximum compressed POST body size. |
| `--telemetry.request-timeout-ms` | `10000` ms | Timeout per POST. |
| `--telemetry.backoff-initial-ms` | `1000` ms | Initial retry delay. |
| `--telemetry.backoff-max-ms` | `300000` ms (5 minutes) | Maximum retry delay. |

## Monitor it

Monitor the validator's local Prometheus endpoint:

- `arc_malachite_app_telemetry_bundles_sent_count_total` should increase.
- `arc_malachite_app_telemetry_bundles_failed_count_total{stage=...}` should not increase continuously.
- `arc_malachite_app_telemetry_cursor_height` should track the validator's decided height.
- `arc_malachite_app_telemetry_gap_skipped_heights_count_total` may increase after pruned heights,
  unreadable commits, oversize drops, or ValSet rejoin (expected).
- `arc_malachite_app_telemetry_oversize_height_skipped_count_total`,
  `arc_malachite_app_telemetry_oversize_api_records_deferred_count_total`, and
  `arc_malachite_app_telemetry_oversize_config_abandoned_count_total` should remain zero.
- `arc_malachite_app_telemetry_send_time` should remain below the configured request timeout.

Only `200 OK` advances the persisted cursor, so delivery is at-least-once.
Failures do not block consensus and are retried with exponential backoff. The
sender pauses after the validator leaves the validator set; after rejoining, it
resumes at the current height without sending the paused backlog.

## What is sent

Signed, zstd-compressed bundles contain the validator's consensus address,
chain and height, timestamp, node version, and git commit. Records include:

- commit, proposal-monitor, misbehavior-evidence, and invalid-payload diagnostics;
- consensus state, network state, status, and the local CL Prometheus scrape;
- one runtime configuration snapshot per process.

Network diagnostics include P2P listen addresses and peer IDs/multiaddrs.
Rejected proposals can include complete `ExecutionPayloadV3` transaction and
withdrawal bytes.

## What is not sent

- The consensus private key never leaves its signer.
- Remote-signer endpoints and TLS paths are omitted from the configuration
  snapshot.

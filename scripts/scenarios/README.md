# Quake Test Scenarios

This directory contains test quake scenario scripts that can be run locally or in CI/CD pipelines.

Each scenario consists of three components:
- **Script:** `scripts/scenarios/<name>.sh` - Bash script that runs the test
- **Config:** `crates/quake/scenarios/<name>.toml` - Quake scenario configuration
- **Workflow:** `.github/workflows/<name>.yml` - GitHub Actions automation

Scripts should automatically build, test, collect results to `target/test-results/`, and clean up.

Shared helpers live in `scripts/scenarios/lib/` (e.g. `post_perturbation_gates.sh` for the hard-fail
`health:stability` + `validation:basic` gate used by chaos and upgrade nightlies).

GitHub Actions workflows run on schedule or can be manually triggered with configurable parameters.

## Available Scenarios

### nightly-upgrade

Tests rolling upgrades under transaction load. Validates that nodes can be upgraded one-by-one without disrupting consensus or transaction processing.

```bash
./scripts/scenarios/nightly-upgrade.sh [scenario] [load_duration] [load_rate] [next_hardfork]
```

- Tests parallel load and rolling upgrades
- Maintains consensus with 4/5 validators during upgrades
- Holds the network with 2 of 5 validators upgraded for `SPLIT_SOAK_SECONDS` (default 300) and fails if any CL persistent peer link drops or any node rejects a validator proof (`quake test net:cl_peer_stability`)
- Verifies nodes sync after upgrade
- Measures transaction throughput during disruption
- Schedules `next_hardfork` (default `zero9`) after the upgrade; `none` skips it
- After upgrades/restarts, hard-fails unless `quake test health:stability` and `quake test validation:basic` pass (rounds at 0, no height restarts, sync recovered, block-time bounds)

Results saved to `target/test-results/`: `load_results.txt`, `upgrade_results.txt`, `final_heights.txt`, `invalid_payloads.txt`, `peer_stability.txt`, `health_stability.log`, `validation_basic.log`

### nightly-chaos-testing

Tests network resilience under chaos (random kill/pause/restart and valset changes) with transaction load.

```bash
./scripts/scenarios/nightly-chaos-testing.sh [scenario] [spam_duration_seconds] [tx_rate]
```

- Default scenario: `crates/quake/scenarios/nightly-chaos-testing.toml`
- Runs spammer and chaos loop in parallel; results in `target/nightly-chaos-testing-results/`
- After chaos, hard-fails unless `quake test health:stability` and `quake test validation:basic` pass (rounds at 0, no height restarts, sync recovered, block-time bounds)

### nightly-tx-propagation

Tests transaction propagation from each fullnode after a quiet period in a sentry topology.

```bash
./scripts/scenarios/nightly-tx-propagation.sh [scenario] [quiet_period_seconds] [warmup_duration_seconds] [warmup_rate]
```

- Default scenario: `crates/quake/scenarios/nightly-tx-propagation.toml`
- Runs a short warmup load, waits with zero transaction load, then probes each fullnode individually
- Optional environment overrides: `WARMUP_TARGETS`, `FULLNODE_TARGETS`, `RECEIPT_NODE`, `RECEIPT_TIMEOUT_SECS`
- Writes per-node probe JSON and logs to `target/nightly-tx-propagation-results/probes/`

## Adding New Scenarios

1. Create or reuse a TOML config in `crates/quake/scenarios/<name>.toml`
2. Create a bash script in `scripts/scenarios/<name>.sh` (see `nightly-upgrade.sh` as example)
3. Create a GitHub workflow in `.github/workflows/<name>.yml` (see `nightly-upgrade.yml` as example)
4. Document the scenario in this README

**Script requirements:**
- Save results to `target/test-results/`
- Exit with 0 on success, non-zero on failure
- Clean up Docker resources

## Potential Future Scenarios

- **smoketest** - Run the smoke tests, with parameters, against various scenarios
- **network-partition** - Test consensus recovery after network splits
- **state-sync** - Test new nodes syncing from scratch or snapshots
- **gas-price-volatility** - Test under varying gas price conditions
- **reorg-resilience** - Test handling of chain reorganizations
- **validator-churn** - Test frequent validator set changes
- **byzantine-node** - Test behavior with malicious/faulty validators

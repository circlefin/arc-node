#!/usr/bin/env bash

# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.


set -euo pipefail

# Change to repository root (script is in scripts/scenarios/)
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"
# shellcheck source=scripts/scenarios/lib/post_perturbation_gates.sh
source "$SCRIPT_DIR/lib/post_perturbation_gates.sh"

echo "=== Nightly Upgrade Test Script ==="
echo "Repository root: $REPO_ROOT"

# Configuration
SCENARIO="${1:-crates/quake/scenarios/nightly-upgrade.toml}"
LOAD_DURATION="${2:-90}"
LOAD_RATE="${3:-100}"
NEXT_HARDFORK_NAME="${4:-zero9}"
# "none" skips scheduling a hardfork, for images that predate the default one.
if [ "$NEXT_HARDFORK_NAME" = "none" ]; then
  NEXT_HARDFORK_NAME=""
fi
# Once this many validators run the upgraded image, hold the mixed network for a soak period
# and require every CL persistent peer link to stay up.
SPLIT_UPGRADED_VALIDATORS=2
SPLIT_SOAK_SECONDS="${SPLIT_SOAK_SECONDS:-300}"
UPGRADE_TO_HARDFORK_BLOCKS=60      # block-based hardfork: activate this many blocks ahead
UPGRADE_TO_HARDFORK_SECONDS=60     # timestamp-based hardfork: activate this many seconds ahead
UPGRADE_TO_OSAKA_SECONDS=300       # osakaTime is always timestamp-patched; activate this many seconds ahead
GENESIS_FILE=.quake/nightly-upgrade/assets/genesis.json

# Determine activation kind for the next hardfork. Zero3-Zero6 are historical block-based
# forks; Zero7 onward activates by timestamp per Arc's EIP-2124 invariant — see
# crates/execution-config/src/hardforks.rs `test_no_future_block_forks_per_network`.
case "$NEXT_HARDFORK_NAME" in
  ""|zero3|zero4|zero5|zero6) HARDFORK_KIND=block ;;
  *) HARDFORK_KIND=time ;;
esac
HARDFORK_TARGET=0  # the block number (kind=block) or unix timestamp (kind=time) we patch in Step 8

echo "Configuration:"
echo "  Scenario: $SCENARIO"
echo "  Load duration: ${LOAD_DURATION}s"
echo "  Load rate: ${LOAD_RATE} tx/s"
echo "  Next hardfork name: ${NEXT_HARDFORK_NAME:-none}"
echo "  Next hardfork kind: ${HARDFORK_KIND}"
echo "  Split soak: ${SPLIT_SOAK_SECONDS}s with ${SPLIT_UPGRADED_VALIDATORS} validators upgraded"

RESULTS_DIR="target/test-results"

# Step 1: Build
echo "[1/10] Building (genesis, Docker images, quake)..."
make genesis
make build-docker
cargo build -p quake
QUAKE="./target/debug/quake"

# Step 2: Clean up using quake
echo "[2/10] Running quake cleanup..."
$QUAKE -f "$SCENARIO" clean 2>/dev/null || true

# Step 3: Create test results directory
echo "[3/10] Creating test results directory..."
mkdir -p "$RESULTS_DIR"
INVALID_PAYLOADS_LOG="$RESULTS_DIR/invalid_payloads.txt"
PEER_STABILITY_LOG="$RESULTS_DIR/peer_stability.txt"
: > "$INVALID_PAYLOADS_LOG"
: > "$PEER_STABILITY_LOG"

# Run `quake test <args>` and append its output and a PASS/FAIL line for <label> to <log>.
# The run's verdict is read back from the log at the end.
record_check() {
  local log="$1" label="$2"
  shift 2
  echo "=== $label" >> "$log"
  if $QUAKE test "$@" >> "$log" 2>&1; then
    echo "PASS $label" >> "$log"
  else
    echo "FAIL $label" >> "$log"
    echo "[$(date)] ✗ quake test $1 failed ($label), see $log"
  fi
}

# A check log fails the run if it recorded a failure, or never recorded a pass.
check_log_failed() {
  grep -q '^FAIL' "$1" || ! grep -q '^PASS' "$1"
}

# Record whether any node has counted an invalid payload. The counter resets when a
# consensus process restarts, so this runs before every CL restart and once at the end.
check_invalid_payloads() {
  record_check "$INVALID_PAYLOADS_LOG" "$1" health:invalid_payloads
}

# Step 4: Setup testnet
echo "[4/10] Setting up testnet..."
$QUAKE -f "$SCENARIO" setup

# Set directory permissions for non-root containers
# Published images (ghcr.io) run as 'arc' user (UID 999), need writable directories
# Required on Linux CI where bind mount permissions are strict (unlike macOS Docker Desktop)
TESTNET_NAME=$(basename "$SCENARIO" .toml)
QUAKE_DIR=".quake/${TESTNET_NAME}"
echo "Setting directory permissions in $QUAKE_DIR..."
# Create data directories and set permissions on all
for node_dir in "$QUAKE_DIR"/validator*; do
  echo "Creating directories in $node_dir..."
  mkdir -p "$node_dir/reth" "$node_dir/malachite"
done
echo "Running chmod -R 777 $QUAKE_DIR..."
chmod -R 777 "$QUAKE_DIR"
echo "Directory permissions after chmod:"
ls -la "$QUAKE_DIR"/validator1/

# Step 5: Start testnet
echo "[5/10] Starting testnet..."
$QUAKE start

# Step 6: Wait for network to stabilize
# Timeout needs to be generous because CL nodes may crash-loop while EL finishes
# its latency emulation setup, then need time to catch up once EL is ready.
echo "[6/10] Waiting for network to stabilize..."
$QUAKE wait height 10 --timeout 120

# Step 7: Run parallel tests
echo "[7/10] Running parallel load testing and rolling upgrade..."

# Start load test in background
echo "Starting load test (${LOAD_DURATION}s @ ${LOAD_RATE} tx/s)..."
$QUAKE load -t "$LOAD_DURATION" -r "$LOAD_RATE" --show-pool-status --reconnect-attempts=5 --reconnect-period=10s 2>&1 | tee "$RESULTS_DIR/load_results.txt" &
LOAD_PID=$!
echo "Load test PID: $LOAD_PID"

# Give load test time to start
sleep 10

# Start rolling upgrade
echo "Starting rolling upgrade of all validators..."
{
  UPGRADED=0
  for node in validator1 validator2 validator3 validator4 validator5; do
    echo "[$(date)] ===== Upgrading $node ====="
    check_invalid_payloads "before upgrading $node"

    if $QUAKE perturb upgrade "$node"; then
      echo "[$(date)] ✓ Successfully upgraded $node"
    else
      echo "[$(date)] ✗ ERROR: Failed to upgrade $node"
      exit 1
    fi

    echo "[$(date)] Waiting for consensus to settle after upgrading $node..."
    if $QUAKE wait rounds --timeout 60; then
      echo "[$(date)] ✓ Consensus rounds settled after upgrading $node"
    else
      echo "[$(date)] ✗ ERROR: Consensus rounds did not settle after upgrading $node"
      exit 1
    fi

    echo "[$(date)] Waiting for nodes to sync after upgrading $node..."
    if $QUAKE wait sync --timeout 60 --max-retries 10; then
      echo "[$(date)] ✓ Nodes synced after upgrading $node"
    else
      echo "[$(date)] ✗ ERROR: Nodes did not sync after upgrading $node"
      exit 1
    fi

    UPGRADED=$((UPGRADED + 1))
    if [ "$UPGRADED" -eq "$SPLIT_UPGRADED_VALIDATORS" ]; then
      echo "[$(date)] ===== Holding the split with $UPGRADED validators upgraded for ${SPLIT_SOAK_SECONDS}s ====="
      record_check "$PEER_STABILITY_LOG" "split after upgrading $node" \
        net:cl_peer_stability --set "duration_s=$SPLIT_SOAK_SECONDS"
    fi
  done
  echo "[$(date)] ===== All upgrades completed ====="
} 2>&1 | tee "$RESULTS_DIR/upgrade_results.txt" &
UPGRADE_PID=$!
echo "Upgrade test PID: $UPGRADE_PID"

# Monitor upgrade processes
MONITOR_COUNT=0
while kill -0 $UPGRADE_PID 2>/dev/null; do
  sleep 10
  MONITOR_COUNT=$((MONITOR_COUNT + 1))
  echo "=== Progress Check #$MONITOR_COUNT ($(date)) ==="

  if kill -0 $UPGRADE_PID 2>/dev/null; then
    echo "» Upgrade test still running"
  else
    echo "— Upgrade test completed"
  fi
done
wait $UPGRADE_PID
UPGRADE_EXIT=$?

# Step 8: Schedule the next hardfork at a future point and restart EL nodes so they
# pick up the patched genesis. The patch key (`zeroNBlock` vs `zeroNTime`) and the
# activation value are both chosen by HARDFORK_KIND set above.
echo "[8/10] Setting hardfork activation and restarting execution nodes..."
get_block_height() {
  cast block-number --rpc-url http://localhost:8545
}
get_block_timestamp() {
  # `cast block --field timestamp` returns the raw value (typically hex 0x...).
  # `cast --to-dec` normalises it to decimal so downstream arithmetic works.
  cast --to-dec "$(cast block latest --rpc-url http://localhost:8545 --field timestamp)"
}

if [ -n "$NEXT_HARDFORK_NAME" ]; then
  OSAKA_TIMESTAMP=$(( $(date +%s) + $UPGRADE_TO_OSAKA_SECONDS ))
  if [ "$HARDFORK_KIND" = "block" ]; then
    HARDFORK_TARGET=$(( $(get_block_height) + $UPGRADE_TO_HARDFORK_BLOCKS ))
    PATCH_KEY="${NEXT_HARDFORK_NAME}Block"
  else
    HARDFORK_TARGET=$(( $(date +%s) + $UPGRADE_TO_HARDFORK_SECONDS ))
    PATCH_KEY="${NEXT_HARDFORK_NAME}Time"
  fi
  echo "Patch $GENESIS_FILE: ${PATCH_KEY}=$HARDFORK_TARGET, osakaTime=$OSAKA_TIMESTAMP"
  cp "$GENESIS_FILE" "$GENESIS_FILE.bak"
  jq ".config.${PATCH_KEY}=$HARDFORK_TARGET | .config.osakaTime=$OSAKA_TIMESTAMP" \
    "$GENESIS_FILE.bak" > "$GENESIS_FILE"
else
  echo "No next hardfork name provided, skipping hardfork application"
fi

# Stop ALL CL nodes first, then restart all EL nodes, then start all CL nodes.
# Engine API calls (forkchoice_updated, new_payload) use NoRetry, so any
# transient connection error during an EL restart — even on a *different*
# validator — crashes the CL. Stopping every CL upfront avoids this.
echo "Restarting all nodes..."
{
  check_invalid_payloads "before stopping all CL nodes"
  echo "[$(date)] ===== Stopping all CL nodes ====="
  $QUAKE stop validator1_cl_u validator2_cl_u validator3_cl_u validator4_cl_u validator5_cl_u
  echo "[$(date)] ✓ All CL nodes stopped"

  echo "[$(date)] ===== Restarting all EL nodes ====="
  for node in validator1_el_u validator2_el_u validator3_el_u validator4_el_u validator5_el_u; do
    echo "[$(date)] ===== Restarting $node ====="
    if $QUAKE perturb restart "$node"; then
      echo "[$(date)] ✓ Successfully restarted $node"
    else
      echo "[$(date)] ✗ ERROR: Failed to restart $node"
      exit 1
    fi
  done
  echo "[$(date)] ✓ All EL nodes restarted"

  echo "[$(date)] ===== Restarting all CL nodes ====="
  for node in validator1_cl_u validator2_cl_u validator3_cl_u validator4_cl_u validator5_cl_u; do
    echo "[$(date)] Restarting $node..."
    if $QUAKE perturb restart "$node"; then
      echo "[$(date)] ✓ Successfully restarted $node"
    else
      echo "[$(date)] ✗ ERROR: Failed to restart $node"
      exit 1
    fi

    # Warning only: sync cannot complete until every CL is running again.
    echo "[$(date)] Waiting for nodes to sync after restarting $node..."
    if $QUAKE wait sync --timeout 60 --max-retries 10; then
      echo "[$(date)] ✓ Nodes synced after restarting $node"
    else
      echo "[$(date)] ⚠ WARNING: Nodes did not sync after restarting $node"
    fi
  done
  echo "[$(date)] ✓ All CL nodes restarted"

  echo "[$(date)] Waiting for consensus to settle after restarting all nodes..."
  if $QUAKE wait rounds --timeout 60; then
    echo "[$(date)] ✓ Consensus rounds settled after restarting all nodes"
  else
    echo "[$(date)] ✗ ERROR: Consensus rounds did not settle after restarting all nodes"
    exit 1
  fi

  echo "[$(date)] Waiting for nodes to sync..."
  if $QUAKE wait sync --timeout 120 --max-retries 10; then
    echo "[$(date)] ✓ All nodes are synced"
  else
    echo "[$(date)] ✗ ERROR: Timeout waiting for nodes to sync"
    exit 1
  fi
  echo "[$(date)] ===== All restarts completed ====="
} 2>&1 | tee "$RESULTS_DIR/restart_results.txt" &
RESTART_PID=$!
echo "Restart test PID: $RESTART_PID"

# Step 9: Wait for tests to complete
echo "[9/10] Waiting for tests to complete..."
MONITOR_COUNT=0
while kill -0 $LOAD_PID 2>/dev/null || kill -0 $RESTART_PID 2>/dev/null ; do
  sleep 10
  MONITOR_COUNT=$((MONITOR_COUNT + 1))
  echo "=== Progress Check #$MONITOR_COUNT ($(date)) ==="

  if kill -0 $LOAD_PID 2>/dev/null; then
    echo "» Load test still running"
  else
    echo "— Load test completed"
  fi

  if kill -0 $RESTART_PID 2>/dev/null; then
    echo "» Restart test still running"
  else
    echo "— Restart test completed"
  fi
done
# Wait for both to complete
wait $LOAD_PID
LOAD_EXIT=$?
wait $RESTART_PID
RESTART_EXIT=$?

# Make sure the hardfork is applied — poll the chain for progress past the activation
# point. For block-based hardforks we watch block height; for timestamp-based we watch
# the latest block's timestamp.
HARDFORK_APPLIED=1
if [ -n "$NEXT_HARDFORK_NAME" ]; then
  if [ "$HARDFORK_KIND" = "block" ]; then
    TARGET=$(( $HARDFORK_TARGET + 10 ))
    CURR=$(get_block_height)
    START=$CURR
    # Preserve the original heuristic bound for block-based polling.
    LOOP_BOUND=$(( ($START + $TARGET) / 2 + 1 ))
  else
    TARGET=$(( $HARDFORK_TARGET + 10 ))
    CURR=$(get_block_timestamp)
    START=$CURR
    # Timestamp polling: cap wall-clock wait at ~3 min — the heuristic above would
    # explode for unix-timestamp magnitudes.
    LOOP_BOUND=180
  fi
  for i in `seq $LOOP_BOUND`; do
    if [ $CURR -gt $TARGET ]; then
      HARDFORK_APPLIED=0 # success
      break
    fi
    if [ $i -gt 10 ] && [ $CURR -eq $START ]; then
      echo "Chain ${HARDFORK_KIND} value stuck for 10 seconds"
      HARDFORK_APPLIED=1 # failed
      break
    fi
    echo "Waiting for hardfork applied (kind=$HARDFORK_KIND)... current: $CURR, hardfork: $HARDFORK_TARGET, target: $TARGET"
    sleep 1
    if [ "$HARDFORK_KIND" = "block" ]; then
      CURR=$(get_block_height)
    else
      CURR=$(get_block_timestamp)
    fi
  done
fi

check_invalid_payloads "end of run"
INVALID_PAYLOADS_EXIT=0
if check_log_failed "$INVALID_PAYLOADS_LOG"; then
  INVALID_PAYLOADS_EXIT=1
fi
PEER_STABILITY_EXIT=0
if check_log_failed "$PEER_STABILITY_LOG"; then
  PEER_STABILITY_EXIT=1
fi

echo "=== Test Completion Summary ==="
echo "Load test exit code: $LOAD_EXIT"
echo "Upgrade test exit code: $UPGRADE_EXIT"
echo "Restart test exit code: $RESTART_EXIT"
echo "Invalid payload check exit code: $INVALID_PAYLOADS_EXIT"
echo "Peer stability check exit code: $PEER_STABILITY_EXIT"
if [ -n "$NEXT_HARDFORK_NAME" ]; then
  echo "Hardfork $NEXT_HARDFORK_NAME applied: $HARDFORK_APPLIED"
fi

# Collect final state
echo "=== Final Network State ==="
$QUAKE info heights --number 3 | tee "$RESULTS_DIR/final_heights.txt"

# Show results summary
echo "=== Load Test Summary ==="
grep -E "SUCCESS|FAILED|total|rate|transactions" "$RESULTS_DIR/load_results.txt" | tail -20 || true

echo "=== Upgrade Test Summary ==="
grep -E "Successfully upgraded" "$RESULTS_DIR/upgrade_results.txt" || true
SUCCESSFUL_UPGRADES=$(grep -c "Successfully upgraded" "$RESULTS_DIR/upgrade_results.txt" || echo "0")
echo "Successful upgrades: $SUCCESSFUL_UPGRADES / 5"

echo "=== Restart Test Summary ==="
grep -E "Successfully restarted" "$RESULTS_DIR/restart_results.txt" || true
SUCCESSFUL_RESTARTS=$(grep -c "Successfully restarted" "$RESULTS_DIR/restart_results.txt" || echo "0")
echo "Successful restarts: $SUCCESSFUL_RESTARTS / 10"

UPGRADE_OK=0
if [ "$LOAD_EXIT" -eq 0 ] && [ "$UPGRADE_EXIT" -eq 0 ] && [ "$RESTART_EXIT" -eq 0 ] && [ "$INVALID_PAYLOADS_EXIT" -eq 0 ] && { [ -z "$NEXT_HARDFORK_NAME" ] || [ "$HARDFORK_APPLIED" -eq 0 ]; }; then
  UPGRADE_OK=1
fi

GATES_OK=0
if [ "$UPGRADE_OK" -eq 1 ]; then
  echo "[10/10] Post-upgrade recovery gates..."
  if run_post_perturbation_gates "$RESULTS_DIR" "upgrade" --skip-waits -- "$QUAKE"; then
    GATES_OK=1
  fi
else
  echo "Skipping post-upgrade recovery gates because upgrade/load/restart/hardfork/invalid-payloads did not complete successfully"
fi

echo "=== Invalid Payload Checkpoints ==="
grep -E '^(PASS|FAIL) ' "$INVALID_PAYLOADS_LOG" || true

echo "=== Peer Stability During Split ==="
cat "$PEER_STABILITY_LOG"

# Final status
if [ "$UPGRADE_OK" -eq 1 ] && [ "$GATES_OK" -eq 1 ] && [ "$PEER_STABILITY_EXIT" -eq 0 ]; then
  echo "✓ SUCCESS: All tests completed successfully!"
  exit 0
else
  echo "✗ FAILURE: One or more tests failed"
  exit 1
fi

#!/usr/bin/env bash
#
# Nightly performance benchmark driver.
# Deploys a mainnet-shaped testnet, runs `quake run saturation` (a phased load
# sweep near the saturation point), and surfaces the resulting experiment.json
# as report.json for cross-day regression comparison.
#
# Usage: nightly-perf.sh [SCENARIO_TOML]
#
# Environment:
#   RESULTS_DIR       Output directory (default: target/nightly-perf-results)
#   RATES             Comma-separated offered tx/s targets (default: 250-1500:250)
#   PHASE_DURATION    Hold time per rate phase (default: 4m)
#   QUAKE_SKIP_BUILD  Skip the build steps when images + quake are prebuilt (default: unset)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"

echo "=== Nightly Performance Benchmark ($(date)) ==="

SCENARIO="${1:-crates/quake/scenarios/nightly-perf.toml}"
RESULTS_DIR="${RESULTS_DIR:-target/nightly-perf-results}"
RATES="${RATES:-250-1500:250}"
PHASE_DURATION="${PHASE_DURATION:-4m}"
EXPERIMENT_DIR="$RESULTS_DIR/experiment"
QUAKE="./target/release/quake"

echo "Configuration:"
echo "  Scenario:       $SCENARIO"
echo "  Results dir:    $RESULTS_DIR"
echo "  Rates:          $RATES tx/s"
echo "  Phase duration: $PHASE_DURATION"
echo ""

# Clear prior experiment artifacts so surfacing the newest report cannot pick up
# a stale run restored from the cached target dir.
rm -rf "$EXPERIMENT_DIR"
mkdir -p "$EXPERIMENT_DIR"

# --- Build ---
if [[ -z "${QUAKE_SKIP_BUILD:-}" ]]; then
  echo "[1/5] Building (genesis, Docker images, quake)..."
  make genesis
  make build-docker
  cargo build --release --bin quake
else
  echo "[1/5] Skipping build (QUAKE_SKIP_BUILD set)"
fi

# --- Clean ---
echo "[2/5] Cleaning previous state..."
"$QUAKE" -f "$SCENARIO" clean --all 2>/dev/null || true

# --- Setup + start ---
echo "[3/5] Setting up and starting testnet..."
"$QUAKE" -f "$SCENARIO" setup --num-extra-accounts 10000
"$QUAKE" -f "$SCENARIO" start

# --- Wait for stability ---
echo "[4/5] Waiting for network to stabilize..."
"$QUAKE" -f "$SCENARIO" wait height 10 --timeout 120

# --- Saturation sweep ---
# The runner deploys load itself, scrapes Prometheus per phase, detects
# saturation signals, and writes experiment.json + latency CSVs to output_dir.
echo "[5/5] Running saturation sweep..."
"$QUAKE" -f "$SCENARIO" run saturation \
  --rates "$RATES" \
  -d "$PHASE_DURATION" \
  --output-dir "$EXPERIMENT_DIR"

# --- Surface report ---
# `run saturation` writes to output_dir/saturation-<timestamp>/experiment.json.
# Expose the newest one at a stable path for the compare + archive steps.
experiment_json="$(find "$EXPERIMENT_DIR" -name experiment.json -type f | sort | tail -1)"
if [[ -z "$experiment_json" ]]; then
  echo "ERROR: no experiment.json produced under $EXPERIMENT_DIR" >&2
  exit 1
fi
# Stamp the commit so archived reports stay traceable (experiment.json omits it),
# and the host hardware alongside it. The runner fleet is not homogeneous: at
# 1000 tx/s, steady nights split into two disjoint block-build-time bands.
# Diagnostic only -- nothing gates on it. The runner is a pod, so both values
# describe the node it landed on, not the pod's CPU allowance.
commit="$(git rev-parse --short=7 HEAD 2>/dev/null || echo unknown)"
cpu_model="$(awk -F': ' '/^model name/ { print $2; exit }' /proc/cpuinfo 2>/dev/null)"
jq --arg c "$commit" \
   --arg model "${cpu_model:-unknown}" \
   --argjson cpus "$(nproc)" \
   '. + {commit: $c, runner: {cpu_model: $model, cpus: $cpus}}' \
   "$experiment_json" > "$RESULTS_DIR/report.json"

# --- Summary ---
echo ""
echo "=== Summary ==="
echo "Report: $RESULTS_DIR/report.json"
jq -r '.phases[] | "  \(.offered_tps) tx/s: actual=\(.metrics.actual_tps // "N/A") tps, latency_p95=\(.metrics.latency_p95_ms // "N/A") ms, fill=\(.metrics.fill_pct // "N/A")%"' \
  "$RESULTS_DIR/report.json" || true

echo ""
echo "=== Nightly Performance Benchmark Complete ($(date)) ==="

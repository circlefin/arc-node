#!/usr/bin/env bash
#
# EL pipeline-sync A/B driver.
#
# Brings up the pipeline-sync scenario (4 validators + three non-validator full
# nodes that join at height 50) and compares catch-up speed between:
#
#   full-baseline  libp2p,   pipeline sync OFF — catches up block-by-block via CL value sync
#   full-pipeline  libp2p,   pipeline sync ON  — probes the network tip and drives its EL
#                                                there over devp2p, then starts consensus at tip+1
#   follow         RPC-sync, pipeline sync ON  — same pipeline-sync path as full-pipeline, but
#                                                the CL follows over RPC instead of libp2p; its EL
#                                                still backfills over devp2p from its trusted peers
#
# For each node it runs `quake test sync:speed`, which stops the node, lets the
# network advance for DOWNTIME_S to build a gap, restarts it, and measures how
# fast it reaches the reference height. It also verifies the pipeline nodes
# actually engaged the pipeline-sync path (not a silent fall-back to CL sync).
#
# Usage: pipeline-sync.sh [SCENARIO_TOML]
#
# Environment:
#   START_HEIGHT  Height both full nodes join at; must match the scenario's
#                 `start_at` (default: 50). Used only for log messages.
#   DOWNTIME_S    Seconds to keep each node down before measuring, to build a
#                 catch-up gap (default: 90). Must produce a gap > the pipeline
#                 node's `pipeline_sync_min_gap` (32 in the example scenario).
#   REFERENCE     Reference node whose tip both nodes chase (default: validator1).
#   RESULTS_DIR   Output directory for captured logs (default: target/pipeline-sync)
#   KEEP_RUNNING  If "1", leave the testnet up on exit (default: 1). Set 0 to tear down.
#   SKIP_BUILD    If "1", skip the build step (default: 0).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"

SCENARIO="${1:-crates/quake/scenarios/examples/pipeline-sync.toml}"
START_HEIGHT="${START_HEIGHT:-50}"
DOWNTIME_S="${DOWNTIME_S:-90}"
REFERENCE="${REFERENCE:-validator1}"
RESULTS_DIR="${RESULTS_DIR:-target/pipeline-sync}"
KEEP_RUNNING="${KEEP_RUNNING:-1}"
SKIP_BUILD="${SKIP_BUILD:-0}"
# Reuse the already-running testnet instead of clean/setup/start (keeps the
# existing chain and its blocks). Skips build too. Only nodes that are actually
# up get measured; absent nodes (e.g. full-baseline on a testnet started before
# it was added) are skipped by `quake test sync:speed`.
REUSE_TESTNET="${REUSE_TESTNET:-0}"
# If "1", wipe each measured node's EL+CL database before measuring so it
# re-syncs from genesis against the current (far-ahead) tip. This makes the gap
# the whole chain instead of `DOWNTIME_S` worth of blocks — the realistic
# "fresh node joins an established network" scenario. Preserves nodekey/config.
# Under WIPE, pipeline nodes are measured from their single uninterrupted
# from-genesis drive (no sync:speed restart). The driver waits for that drive by
# polling the node's EL block number (via `quake rpc el eth_blockNumber`) until
# it is within CATCHUP_TOLERANCE (default 64) blocks of the reference tip.
# PIPELINE_WAIT_S bounds that wait (default 900).
WIPE="${WIPE:-0}"

QUAKE="./target/release/quake"
BASELINE_NODE="full-baseline"
PIPELINE_NODE="full-pipeline"
PIPELINE_CL_CONTAINER="${PIPELINE_NODE}_cl"
# Follow (RPC-sync) node — also runs pipeline sync, so it is measured with the
# same CL-log-derived batch metric as the libp2p pipeline node.
FOLLOW_NODE="follow"
FOLLOW_CL_CONTAINER="${FOLLOW_NODE}_cl"

# Preserve the sparse pipeline outcome markers when the Docker host rotates
# container logs before all three measurements finish.
PIPELINE_MARKER_PATTERN="Pipeline sync|Checkpoint sync|no peer advertised a usable tip|probe did not return|this pass will not drive|drive failed on pass|delete the EL and CL datadirs|EL state is unknown"
PIPELINE_NODE_CAPTURE_PID=""
FOLLOW_NODE_CAPTURE_PID=""

echo "=== EL pipeline-sync A/B ($(date)) ==="
echo "  Scenario:    $SCENARIO"
echo "  Join height: $START_HEIGHT"
echo "  Reference:   $REFERENCE"
echo "  Downtime:    ${DOWNTIME_S}s (gap builder)"
echo "  Results dir: $RESULTS_DIR"
echo ""

mkdir -p "$RESULTS_DIR"

cleanup() {
  for pid in "$PIPELINE_NODE_CAPTURE_PID" "$FOLLOW_NODE_CAPTURE_PID"; do
    if [[ -n "$pid" ]]; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  if [[ "$REUSE_TESTNET" == "1" ]]; then
    echo "REUSE_TESTNET=1 — leaving the existing testnet untouched."
    return
  fi
  if [[ "$KEEP_RUNNING" == "1" ]]; then
    echo "KEEP_RUNNING=1 — leaving testnet up (set KEEP_RUNNING=0 to tear down)."
    return
  fi
  echo "Tearing down testnet..."
  "$QUAKE" -f "$SCENARIO" clean --all 2>/dev/null || true
}
trap cleanup EXIT

if [[ "$REUSE_TESTNET" == "1" ]]; then
  # Reuse the already-running testnet: no build, no clean/setup/start. Keeps the
  # current chain (and all its blocks) intact.
  echo "[1/2] REUSE_TESTNET=1 — reusing the running testnet (no build, no setup)."
  if [[ ! -x "$QUAKE" ]]; then
    echo "ERROR: ${QUAKE} not found. Build it first (cargo build --release --bin quake)" >&2
    exit 1
  fi
else
  # --- Build ---
  if [[ "$SKIP_BUILD" == "1" ]]; then
    echo "[1/5] SKIP_BUILD=1 — skipping build."
  else
    echo "[1/5] Building (genesis, Docker images, quake)..."
    make genesis
    make build-docker
    cargo build --release --bin quake
  fi

  # --- Fresh start ---
  echo "[2/5] Cleaning previous state and starting testnet..."
  "$QUAKE" -f "$SCENARIO" clean --all 2>/dev/null || true
  "$QUAKE" -f "$SCENARIO" setup

  # `quake start` brings up the validators, waits for the network to reach the
  # full nodes' `start_at`, then starts them and waits for them to reach that
  # height — so a successful `start` means both nodes have joined and caught up.
  echo "[3/5] Starting testnet (validators bootstrap, then full nodes join at h=${START_HEIGHT})..."
  "$QUAKE" -f "$SCENARIO" start 2>&1 | tee "$RESULTS_DIR/start.log"
fi

# Wipe a node's EL+CL database (mirrors crates/quake/src/clean.rs subdirs and
# pipeline-sync-restart.sh). Keeps nodekey/jwt.hex/config so the node retains its
# identity and CL config across the restart.
wipe_node_data() {
  local node="$1"
  local stem node_dir
  stem="$(basename "${SCENARIO%.toml}")"
  node_dir=".quake/${stem}/${node}"
  if [[ ! -d "$node_dir" ]]; then
    echo "WARNING: ${node_dir} not found — cannot wipe ${node}, measuring as-is." >&2
    return 1
  fi
  local sub
  for sub in db static_files blobstore invalid_block_hooks; do
    rm -rf "${node_dir}/reth/${sub}"
  done
  for sub in store.db wal; do
    rm -rf "${node_dir}/malachite/${sub}"
  done
}

# Read a node's EL block number via RPC. Echoes the decimal height, or fails
# (non-zero) if the node isn't reachable yet. Returns reth's executed canonical
# head — during pipeline sync it only advances once a stage (incl. execution)
# commits, so it doubles as an execution-progress signal.
el_block_number() {
  local node="$1" hex
  hex="$("$QUAKE" -f "$SCENARIO" rpc el eth_blockNumber "$node" 2>/dev/null \
    | grep -oE '"result":"0x[0-9a-fA-F]+"' | grep -oE '0x[0-9a-fA-F]+' | head -n1)"
  [[ -n "$hex" ]] || return 1
  printf '%d\n' "$((hex))"
}

# Wait (bounded) for a pipeline node to catch up to the network tip, by polling
# its EL block number via RPC and comparing against the reference node's tip.
# This replaces log-scraping (`docker logs` is slow/unreliable on a loaded
# daemon). "Caught up" = within CATCHUP_TOLERANCE blocks of the moving reference
# tip. Because eth_blockNumber reflects the executed head, reaching the tip also
# means the drive's `driving EL … gap` + `Checkpoint sync: complete` markers are
# already logged, so the extractor can read them afterwards. Timeout via
# PIPELINE_WAIT_S.
wait_for_pipeline_sync() {
  local node="$1" waited=0
  local max_wait="${PIPELINE_WAIT_S:-900}"
  local tol="${CATCHUP_TOLERANCE:-64}"
  while true; do
    local ref_h node_h
    ref_h="$(el_block_number "$REFERENCE" || true)"
    node_h="$(el_block_number "$node" || true)"
    if [[ -n "$ref_h" && -n "$node_h" ]] && (( node_h + tol >= ref_h )); then
      echo "  ${node}: caught up to tip (node=${node_h} ref=${ref_h}) after ~${waited}s"
      return 0
    fi
    if (( waited >= max_wait )); then
      echo "WARNING: ${node}: timed out after ${max_wait}s (node=${node_h:-?} ref=${ref_h:-?})" >&2
      return 1
    fi
    sleep 3
    waited=$((waited + 3))
  done
}

# Poll only the recent Docker log window and persist pipeline markers outside
# Docker's rotation policy. Repeated lines are harmless and removed on stop.
start_pipeline_marker_capture() {
  local node="$1" container="$2"
  local marker_log="$RESULTS_DIR/${node}-pipeline-markers.log"
  : > "$marker_log"
  (
    while true; do
      docker logs --since 2s "$container" 2>&1 \
        | grep -E "$PIPELINE_MARKER_PATTERN" >> "$marker_log" || true
      sleep 1
    done
  ) &
  case "$node" in
    "$PIPELINE_NODE") PIPELINE_NODE_CAPTURE_PID=$! ;;
    "$FOLLOW_NODE") FOLLOW_NODE_CAPTURE_PID=$! ;;
  esac
}

stop_pipeline_marker_capture() {
  local node="$1" container="$2" pid=""
  local marker_log="$RESULTS_DIR/${node}-pipeline-markers.log"
  case "$node" in
    "$PIPELINE_NODE")
      pid="$PIPELINE_NODE_CAPTURE_PID"
      PIPELINE_NODE_CAPTURE_PID=""
      ;;
    "$FOLLOW_NODE")
      pid="$FOLLOW_NODE_CAPTURE_PID"
      FOLLOW_NODE_CAPTURE_PID=""
      ;;
  esac
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  docker logs --since 5s "$container" 2>&1 \
    | grep -E "$PIPELINE_MARKER_PATTERN" >> "$marker_log" || true
  if [[ -s "$marker_log" ]]; then
    awk '!seen[$0]++' "$marker_log" > "${marker_log}.tmp"
    mv "${marker_log}.tmp" "$marker_log"
  fi
}

# --- A/B measurement ---
# Measure one node's catch-up.
#   $1 = node
#   $2 = is_pipeline (1 = pipeline-sync node, metric derived from CL log markers;
#        0 = baseline, metric derived from `quake test sync:speed`).
#
# WIPE=1 + pipeline node: stop, wipe DB, start, then WAIT for the single
#   from-genesis drive to finish — do NOT run sync:speed. sync:speed's stop/
#   restart would interrupt the from-genesis checkpoint before it logs
#   completion, losing the measurement (or capturing only a tiny post-restart
#   recycle drive). The metric is read later from the (now complete) CL markers.
# WIPE=1 + baseline: stop, wipe DB, restart, then sync:speed measures the
#   from-genesis per-block value sync (downtime_s=0; the gap already exists).
#   The restart is harmless here — value sync commits each block, so there is no
#   EL-ahead-of-CL window to interrupt.
# WIPE=0 (all nodes): sync:speed stops the node, lets the network advance
#   DOWNTIME_S to build a gap, then restarts and measures. Pipeline nodes need
#   this restart to trigger a fresh drive, so they use sync:speed too here.
run_sync_speed() {
  local node="$1" is_pipeline="${2:-0}"
  local log="$RESULTS_DIR/${node}-syncspeed.log"
  local downtime="$DOWNTIME_S"
  local container=""

  if [[ "$is_pipeline" == "1" ]]; then
    case "$node" in
      "$PIPELINE_NODE") container="$PIPELINE_CL_CONTAINER" ;;
      "$FOLLOW_NODE") container="$FOLLOW_CL_CONTAINER" ;;
    esac
    start_pipeline_marker_capture "$node" "$container"
  fi

  if [[ "$WIPE" == "1" ]]; then
    "$QUAKE" -f "$SCENARIO" stop "$node" 2>/dev/null || true
    if wipe_node_data "$node"; then
      if [[ "$is_pipeline" == "1" ]]; then
        echo "[4/5] Wiping ${node} DB; from-genesis pipeline sync (uninterrupted)..."
        "$QUAKE" -f "$SCENARIO" start "$node"
        # `|| true`: a timeout is a warning, not fatal — keep measuring the
        # other arms and still emit whatever the CL markers captured.
        wait_for_pipeline_sync "$node" || true
        return 0
      fi
      echo "[4/5] Wiping ${node} DB and re-syncing from genesis against current tip..."
      "$QUAKE" -f "$SCENARIO" start "$node"
      downtime=0
    fi
  else
    echo "[4/5] Measuring catch-up for ${node} (downtime ${DOWNTIME_S}s)..."
  fi

  local status=0
  "$QUAKE" -f "$SCENARIO" test sync:speed \
    --set "node=${node}" \
    --set "reference=${REFERENCE}" \
    --set "downtime_s=${downtime}" \
    --set "timeout_s=0" \
    --set "min_bps=0" \
    2>&1 | tee "$log" || status=$?

  return "$status"
}

# Measure the pipeline arms first (fast, batch EL sync) and the libp2p baseline
# last — the baseline's per-block value sync can take many minutes against a
# far-ahead tip, so running it last lets the pipeline results land quickly.
run_sync_speed "$PIPELINE_NODE" 1
run_sync_speed "$FOLLOW_NODE" 1
run_sync_speed "$BASELINE_NODE" 0

# --- baseline metric: from sync:speed (steady per-block CL value sync) ---
# Pull the one-line summary the sync:speed run emits, e.g.
#   "full-baseline caught up to 342 in 1m5s (180 blocks, avg 2.8 blk/s)"
summary_line() {
  grep -hoE "$1 (caught up|measured syncing) to .*blk/s\)" "$RESULTS_DIR/$1-syncspeed.log" | tail -n1
}
avg_bps() {
  summary_line "$1" | grep -oE "avg [0-9.]+ blk/s" | grep -oE "[0-9.]+" | tail -n1
}

to_epoch() { # ISO8601 (e.g. 2026-07-01T18:25:42.450420Z) -> epoch seconds (float)
  local ts="${1%Z}"
  local whole="${ts%.*}"
  local frac="0"
  [[ "$ts" == *.* ]] && frac="0.${ts#*.}"
  local base
  base=$(date -u -j -f "%Y-%m-%dT%H:%M:%S" "$whole" +%s 2>/dev/null) \
    || base=$(date -u -d "${whole}Z" +%s 2>/dev/null) \
    || return 1
  awk -v b="$base" -v f="$frac" 'BEGIN { printf "%.3f", b + f }'
}

# --- pipeline metric: derived from the CL log markers ---
# sync:speed under-measures a pipeline node: pipeline sync advances the EL in a
# single batch forkchoice jump that usually completes before the first height
# sample, so it only counts the residual blocks produced afterwards. Instead,
# derive the true rate from the CL's own markers — the wall-clock between
# "🚀 ... driving EL ... gap=G" and the matching "🔄 Checkpoint sync: complete".
#
# Captures the node's CL log, decides whether pipeline sync engaged, and derives
# the batch rate. Prints three '|'-separated fields: <engaged>|<bps>|<summary>.
inspect_pipeline_node() {
  # Force default word-splitting: the caller reads our output with IFS='|', and
  # that assignment leaks into this process-substitution subshell, which would
  # otherwise corrupt the space-delimited `read` below.
  local IFS=$' \t\n'
  local node="$1" container="$2"
  local log="$RESULTS_DIR/${node}-cl.log"
  local marker_log="$RESULTS_DIR/${node}-pipeline-markers.log"
  docker logs "$container" > "$log" 2>&1 || \
    echo "WARNING: could not read logs from container ${container}" >&2
  if [[ -s "$marker_log" ]]; then
    grep -E "$PIPELINE_MARKER_PATTERN" "$marker_log" >> "$log" || true
  fi

  local engaged="unknown"
  if grep -qE "delete the EL and CL datadirs|Pipeline sync: drive failed on pass|EL state is unknown" "$log"; then
    engaged="fatal"
  elif grep -qE "🚀 Pipeline sync: EL advanced; consensus will start from here|🔄 Checkpoint sync: complete" "$log"; then
    engaged="yes"
  elif grep -qE "Pipeline sync skipped" "$log"; then
    engaged="no"
  fi

  # Pick the LARGEST-gap drive, not the last one. Under WIPE the node pipeline-
  # syncs from genesis (huge gap), but sync:speed then stops/restarts it once
  # more, producing a second small-gap drive; `tail -n1` would measure that
  # residual instead of the real from-genesis catch-up. The completion is then
  # matched to this drive by its `target_height`, so the pair can't straddle
  # two different runs.
  local bps="" summary="" drive_line done_line
  drive_line="$(grep -E "🚀 Pipeline sync: driving EL to network tip" "$log" \
    | awk '{ for (i=1;i<=NF;i++) if ($i ~ /^gap=/) { split($i,a,"="); if (a[2]+0 > max) { max=a[2]+0; line=$0 } } } END { if (line != "") print line }' || true)"
  if [[ -n "$drive_line" ]]; then
    local t_start gap target e_start
    t_start="$(awk '{print $1}' <<<"$drive_line")"
    gap="$(grep -oE "gap=[0-9]+" <<<"$drive_line" | grep -oE "[0-9]+" | head -n1)"
    target="$(grep -oE "target_height=[0-9]+" <<<"$drive_line" | grep -oE "[0-9]+" | head -n1)"
    done_line="$(grep -E "🔄 Checkpoint sync: complete height=${target}( |$)" "$log" | head -n1 || true)"
    e_start="$(to_epoch "$t_start" 2>/dev/null || true)"
    if [[ -n "$done_line" && -n "$e_start" && -n "$gap" ]]; then
      local t_end e_end metric dur
      t_end="$(awk '{print $1}' <<<"$done_line")"
      e_end="$(to_epoch "$t_end" 2>/dev/null || true)"
      # Only trust the pair when the completion comes after the drive (d > 0).
      metric="$(awk -v s="$e_start" -v e="$e_end" -v g="$gap" \
        'BEGIN { d = e - s; if (d > 0) printf "%.1f %.1f", d, g / d }')"
      if [[ -n "$metric" ]]; then
        read -r dur bps <<<"$metric"
        summary="advanced ${gap} blocks in ${dur}s (avg ${bps} blk/s, EL pipeline batch)"
      fi
    fi
  fi
  printf '%s|%s|%s\n' "$engaged" "$bps" "$summary"
}

BASELINE_SUMMARY="$(summary_line "$BASELINE_NODE" || true)"
BASELINE_BPS="$(avg_bps "$BASELINE_NODE" || true)"

# --- Verify pipeline actually engaged (libp2p + follow) and derive their rates ---
echo "[5/5] Inspecting ${PIPELINE_NODE} + ${FOLLOW_NODE} CL logs for pipeline-sync activity..."
stop_pipeline_marker_capture "$PIPELINE_NODE" "$PIPELINE_CL_CONTAINER"
stop_pipeline_marker_capture "$FOLLOW_NODE" "$FOLLOW_CL_CONTAINER"
PIPELINE_LOG="$RESULTS_DIR/${PIPELINE_NODE}-cl.log"
FOLLOW_LOG="$RESULTS_DIR/${FOLLOW_NODE}-cl.log"
IFS='|' read -r PIPELINE_ENGAGED PIPELINE_BPS PIPELINE_SUMMARY \
  < <(inspect_pipeline_node "$PIPELINE_NODE" "$PIPELINE_CL_CONTAINER")
IFS='|' read -r FOLLOW_ENGAGED FOLLOW_BPS FOLLOW_SUMMARY \
  < <(inspect_pipeline_node "$FOLLOW_NODE" "$FOLLOW_CL_CONTAINER")

# Print baseline-relative speedup for a pipeline node, if both rates are known.
speedup_line() {
  local label="$1" bps="$2"
  if [[ -n "$BASELINE_BPS" && -n "$bps" ]]; then
    local s
    s="$(awk -v p="$bps" -v b="$BASELINE_BPS" 'BEGIN { if (b > 0) printf "%.1f", p / b; else print "inf" }')"
    echo "  avg blk/s: baseline=${BASELINE_BPS}  ${label}=${bps}  speedup=${s}x"
  fi
}

echo ""
echo "======================= pipeline-sync A/B result ======================="
echo "  baseline (libp2p,   CL value sync)   : ${BASELINE_SUMMARY:-<no measurement>}"
echo "  pipeline (libp2p,   EL pipeline batch): ${PIPELINE_SUMMARY:-<no measurement>}"
echo "  follow   (RPC-sync, EL pipeline batch): ${FOLLOW_SUMMARY:-<no measurement>}"
echo ""
echo "  pipeline-sync engaged: ${PIPELINE_NODE}=${PIPELINE_ENGAGED}  ${FOLLOW_NODE}=${FOLLOW_ENGAGED}"
speedup_line "pipeline" "$PIPELINE_BPS"
speedup_line "follow" "$FOLLOW_BPS"
echo "========================================================================"

if [[ "$PIPELINE_ENGAGED" == "fatal" || "$FOLLOW_ENGAGED" == "fatal" ]]; then
  echo "RESULT: pipeline sync FAILED on at least one node (in-flight drive); restore a matched snapshot pair. ❌"
  grep -hE "drive failed on pass|delete the EL and CL datadirs|EL state is unknown" \
    "$PIPELINE_LOG" "$FOLLOW_LOG" 2>/dev/null | tail -n4 || true
elif [[ "$PIPELINE_ENGAGED" == "no" || "$FOLLOW_ENGAGED" == "no" ]]; then
  echo "RESULT: pipeline sync was SKIPPED on at least one node — check probe window / gap. ⚠"
  grep -hE "Pipeline sync skipped|no peer advertised a usable tip|probe did not return|this pass will not drive" \
    "$PIPELINE_LOG" "$FOLLOW_LOG" 2>/dev/null | tail -n4 || true
elif [[ "$PIPELINE_ENGAGED" == "yes" && "$FOLLOW_ENGAGED" == "yes" ]]; then
  echo "RESULT: pipeline sync ENGAGED on both libp2p and follow nodes; comparison captured. ✅"
else
  echo "RESULT: inconclusive — no pipeline-sync outcome logged (stale image? feature off?). ❌"
fi

echo ""
echo "Captured logs: $RESULTS_DIR/"
echo "=== EL pipeline-sync A/B complete ($(date)) ==="

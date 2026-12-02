#!/usr/bin/env bash
#
# Compare a saturation experiment against the pinned thresholds in
# baseline.json. Outputs a human-readable summary to stdout and writes
# comparison.json alongside the report.
#
# Consumes the `quake run saturation` experiment.json schema: per-phase metrics
# keyed by offered_tps under `.phases[]`.
#
# Usage: compare-reports.sh <current-report.json> <history-directory>
#
# Two properties the thresholds rely on:
#
#   Regime. A stage whose block time has stretched past the run's own floor is
#   draining a backlog, so its latency measures queueing delay rather than
#   service time and swings several-fold run to run. Latency gates only in the
#   steady regime, and only against same-regime history.
#
#   Median. Every gated value is the median of exactly SAMPLES values -- this
#   run plus the most recent same-regime nights -- never a single night, so one
#   outlier cannot fail the build and two consecutive bad nights can. A metric
#   with fewer than SAMPLES same-regime samples is reported, not gated.
#
# Requires: jq

set -euo pipefail

CURRENT_REPORT="${1:?Usage: compare-reports.sh <current-report.json> <history-directory>}"
HISTORY_DIR="${2:?Usage: compare-reports.sh <current-report.json> <history-directory>}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BASELINE="${BASELINE:-$SCRIPT_DIR/baseline.json}"
RESULTS_DIR="$(dirname "$CURRENT_REPORT")"

# Values per gated metric: this run plus the most recent same-regime nights.
# Three is the smallest window where the median discards a lone outlier.
SAMPLES=3

# Block time above this multiple of the run's own floor means the stage is
# queueing. Derived per run, so the knee is free to move with network shape.
QUEUEING_STRETCH=1.05

# Current report first, then history newest-first: sampling walks this list and
# stops at SAMPLES matches, so how far back it can reach is set by how many
# reports the caller put in the history directory.
SAMPLE_FILES=("$CURRENT_REPORT")
if [[ -d "$HISTORY_DIR" ]]; then
  while IFS= read -r f; do
    [[ -n "$f" ]] && SAMPLE_FILES+=("$f")
  done < <(find "$HISTORY_DIR" -name 'report-*.json' -type f | sort -r)
fi

# Gating metrics: field|display|direction|regime. `regime` is the regime a stage
# must be in for the metric to gate; `any` gates regardless. A metric gates at a
# stage only if baseline.json carries a threshold for it there.
GATE_METRICS=(
  "latency_p50_ms|latency_p50|max|steady"
  "latency_p95_ms|latency_p95|max|steady"
  "actual_tps|throughput|min|any"
)

# Informational only: printed for diagnosis, never gates. block_build and
# block_finalize localise a regression to the EL or the CL but are too noisy to
# gate -- block_build's steady-regime spread is 25% of its median at 250 tx/s.
INFO_METRICS=(
  "avg_block_build_time_ms|block_build"
  "avg_block_finalize_time_ms|block_finalize"
  "fill_pct|fill_pct"
  "max_mempool|max_mempool"
)

# Value of .metrics[$3] for the phase at offered rate $2 in report $1, or "null".
metric_at() {
  local file="$1" rate="$2" field="$3"
  jq -r --argjson r "$rate" --arg f "$field" \
    '((.phases[] | select(.offered_tps == $r) | .metrics[$f]) // null) | tostring' \
    "$file" 2>/dev/null || echo "null"
}

# "steady", "queueing", or "unknown" for the phase at offered rate $2 in report $1.
regime_at() {
  local file="$1" rate="$2"
  jq -r --argjson r "$rate" --argjson s "$QUEUEING_STRETCH" '
    ([.phases[].metrics.avg_block_time_s | select(. != null)] | min) as $floor
    | first(.phases[] | select(.offered_tps == $r) | .metrics.avg_block_time_s) as $blk
    | if $floor == null or $blk == null then "unknown"
      elif $blk > $floor * $s then "queueing"
      else "steady"
      end' "$file" 2>/dev/null || echo "unknown"
}

# One decimal place, or the value unchanged when it is not a number.
fmt() {
  if [[ "$1" =~ ^-?[0-9]+([.][0-9]+)?([eE][-+]?[0-9]+)?$ ]]; then
    LC_ALL=C printf '%.1f' "$1"
  else
    printf '%s' "$1"
  fi
}

# Median of the numeric arguments. Even counts take the lower middle.
median() {
  printf '%s\n' "$@" | sort -g | awk -v n=$# 'NR == int((n + 1) / 2)'
}

# Echoes "<median> <sample-count>" for $2 at rate $1 over the newest SAMPLES
# reports that carry it. When $3 names a regime, only samples whose stage was in
# that regime contribute, so a steady night is never medianed against a queueing
# one.
sample_median() {
  local rate="$1" field="$2" require_regime="${3:-any}"
  local -a vals=()
  local f v
  for f in "${SAMPLE_FILES[@]}"; do
    (( ${#vals[@]} >= SAMPLES )) && break
    if [[ "$require_regime" != "any" && "$(regime_at "$f" "$rate")" != "$require_regime" ]]; then
      continue
    fi
    v=$(metric_at "$f" "$rate" "$field")
    if [[ "$v" == "null" || -z "$v" ]]; then
      continue
    fi
    vals+=("$v")
  done
  if [[ ${#vals[@]} -eq 0 ]]; then
    echo "null 0"
  else
    echo "$(median "${vals[@]}") ${#vals[@]}"
  fi
}

# Threshold for stage $1, metric field $2, or "null" when the stage does not gate it.
threshold_for() {
  jq -r --arg s "$1" --arg f "$2" '(.stages[$s][$f] // null) | tostring' "$BASELINE"
}

# "BREACH" when $1 is worse than threshold $2 in direction $3, else "OK".
verdict() {
  awk -v v="$1" -v l="$2" -v d="$3" \
    'BEGIN { print ((d == "max" ? v > l : v < l) ? "BREACH" : "OK") }'
}

if [[ ! -f "$BASELINE" ]]; then
  echo "ERROR: baseline not found at $BASELINE"
  exit 1
fi

mapfile -t STAGES < <(jq -r '.phases[].offered_tps' "$CURRENT_REPORT")

commit=$(jq -r '.parameters.commit // .commit // "unknown"' "$CURRENT_REPORT")
report_date=$(jq -r '.started_at // .timestamp // "unknown"' "$CURRENT_REPORT" | cut -c1-10)
exp_status=$(jq -r '.status.type // "unknown"' "$CURRENT_REPORT")
runner=$(jq -r '.runner.cpu_model // "unrecorded"' "$CURRENT_REPORT")

echo "=== Nightly Performance Report (${report_date}) ==="
echo "Experiment: $(jq -r '.experiment_id // "unknown"' "$CURRENT_REPORT")"
echo "Status: ${exp_status}"
echo "Commit: ${commit}"
echo "Runner: ${runner}"
echo "Gating against pinned thresholds in $(basename "$BASELINE"), median of ${SAMPLES} samples"
echo ""

has_breach=false
health_failed=false
comparison_entries="[]"

# A report with no phases (a partial write from a crashed run) would silently
# skip the loop below. Fail loudly rather than relying on the health gate alone.
if [[ ${#STAGES[@]} -eq 0 ]]; then
  echo "ERROR: no phases found in report -- cannot compare"
  has_breach=true
fi

for stage in "${STAGES[@]}"; do
  regime=$(regime_at "$CURRENT_REPORT" "$stage")
  echo "Stage: ${stage} tx/s  (${regime})"

  for entry in "${GATE_METRICS[@]}"; do
    IFS='|' read -r field display direction need_regime <<< "$entry"

    limit=$(threshold_for "$stage" "$field")
    [[ "$limit" == "null" ]] && continue

    current=$(metric_at "$CURRENT_REPORT" "$stage" "$field")
    read -r med samples <<< "$(sample_median "$stage" "$field" "$need_regime")"

    if [[ "$need_regime" != "any" && "$regime" != "$need_regime" ]]; then
      status="INFO (${regime})"
    elif [[ "$med" == "null" ]]; then
      status="SKIP (no data)"
    elif (( samples < SAMPLES )); then
      status="INFO (${samples}/${SAMPLES} samples)"
    else
      status=$(verdict "$med" "$limit" "$direction")
      [[ "$status" == "BREACH" ]] && has_breach=true
    fi

    printf "  %-20s %10s  median %10s  limit %s %-8s  %s\n" \
      "${display}:" "$(fmt "$current")" "$(fmt "$med")" "$direction" "$limit" "$status"

    comparison_entries=$(echo "$comparison_entries" | jq \
      --arg stage "$stage" --arg metric "$display" --arg current "$current" \
      --arg median "$med" --arg limit "$limit" --arg direction "$direction" \
      --arg regime "$regime" --argjson samples "$samples" --arg status "$status" \
      '. + [{stage: $stage, metric: $metric, current: $current, median: $median,
             limit: $limit, direction: $direction, regime: $regime,
             samples: $samples, status: $status}]')
  done

  for entry in "${INFO_METRICS[@]}"; do
    IFS='|' read -r field display <<< "$entry"
    printf "  %-20s %10s  %s\n" "${display}:" \
      "$(fmt "$(metric_at "$CURRENT_REPORT" "$stage" "$field")")" "INFO"
  done
  echo ""
done

# The experiment must have completed. A Failed/TimedOut run means the network
# could not sustain the load; that gates regardless of sample count.
echo "Health:"
if [[ "$exp_status" == "completed" ]]; then
  printf "  %-20s %s\n" "experiment_status:" "OK (completed)"
else
  printf "  %-20s %s\n" "experiment_status:" "FAIL (${exp_status})"
  health_failed=true
fi
echo ""

if [[ "$has_breach" == "true" || "$health_failed" == "true" ]]; then
  overall="FAIL"
  echo "Result: FAIL (threshold breached)"
else
  overall="PASS"
  echo "Result: PASS"
fi

jq -n \
  --arg status "$overall" \
  --arg commit "$commit" \
  --arg date "$report_date" \
  --arg exp_status "$exp_status" \
  --arg runner "$runner" \
  --argjson entries "$comparison_entries" \
  '{
    status: $status,
    commit: $commit,
    date: $date,
    experiment_status: $exp_status,
    runner: $runner,
    metrics: $entries
  }' > "$RESULTS_DIR/comparison.json"

[[ "$overall" == "PASS" ]]

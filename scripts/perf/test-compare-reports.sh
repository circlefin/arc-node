#!/usr/bin/env bash
#
# Checks for compare-reports.sh, run against real archived nightly reports
# stripped down to the fields the comparator reads (testdata/).
#
# Usage: test-compare-reports.sh

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
COMPARE="$SCRIPT_DIR/compare-reports.sh"
DATA="$SCRIPT_DIR/testdata"

failures=0

# Runs the comparator with $1 as the current report and the remaining arguments
# as history. Echoes the output; sets EXIT to the exit code.
run_case() {
  local current="$1"; shift
  local dir
  dir="$(mktemp -d)"
  mkdir -p "$dir/history" "$dir/current"
  cp "$DATA/$current" "$dir/current/report.json"
  local h
  for h in "$@"; do cp "$DATA/$h" "$dir/history/"; done
  OUTPUT="$(bash "$COMPARE" "$dir/current/report.json" "$dir/history" 2>&1)"
  EXIT=$?
  rm -rf "$dir"
}

check() {
  local name="$1" expected="$2" actual="$3"
  if [[ "$expected" == "$actual" ]]; then
    echo "  ok    $name"
  else
    echo "  FAIL  $name: expected '$expected', got '$actual'"
    echo "$OUTPUT" | sed 's/^/        /'
    failures=$((failures + 1))
  fi
}

echo "compare-reports.sh"

# A night that stayed below the knee at every stage passes.
run_case report-2026-08-18T051343.json report-2026-08-16T051010.json report-2026-08-11T052800.json
check "steady night passes" 0 "$EXIT"

# 2026-08-25 crossed the knee at 1000 tx/s: p50 6549 ms against an 860 ms limit.
# Queueing latency must not gate, or every such night is a false alarm.
run_case report-2026-08-25T051557.json report-2026-08-16T051010.json report-2026-08-11T052800.json
check "queueing night passes" 0 "$EXIT"
check "queueing stage not gated" 1 \
  "$(echo "$OUTPUT" | grep -c 'latency_p50.*INFO (queueing)')"

# Three consecutive nights below the 1500 tx/s floor: 861, 953, 1037 tps.
run_case report-2026-08-31T051521.json report-2026-08-27T070601.json report-2026-08-30T052433.json
check "sustained throughput drop fails" 1 "$EXIT"
check "throughput is the reported breach" 1 \
  "$(echo "$OUTPUT" | grep -c 'throughput.*BREACH')"

# The same worst night alone, against healthy history, must not fail: one
# outlier cannot move a median of three.
run_case report-2026-08-31T051521.json report-2026-08-16T051010.json report-2026-08-11T052800.json
check "single bad night passes" 0 "$EXIT"

# Below the sample floor, metrics report but do not gate.
run_case report-2026-08-31T051521.json
check "insufficient samples do not gate" 0 "$EXIT"
check "insufficient samples annotated" 1 \
  "$(echo "$OUTPUT" | grep -c 'throughput.*INFO (1/3 samples)')"

# An experiment that did not complete gates regardless of sample count.
incomplete="$(mktemp -d)/report-2026-09-09T000000.json"
mkdir -p "$(dirname "$incomplete")"
jq '.status.type = "timed_out"' "$DATA/report-2026-08-18T051343.json" > "$incomplete"
cp "$incomplete" "$DATA/.tmp-incomplete.json"
run_case .tmp-incomplete.json report-2026-08-16T051010.json report-2026-08-11T052800.json
rm -f "$DATA/.tmp-incomplete.json"
check "incomplete experiment fails" 1 "$EXIT"

if (( failures > 0 )); then
  echo "$failures check(s) failed"
  exit 1
fi
echo "all checks passed"

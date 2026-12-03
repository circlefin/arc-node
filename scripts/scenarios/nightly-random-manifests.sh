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


# Nightly job: generate random quake manifests, run full test suite on each,
# and produce a report for any error that is not expected for a valid manifest
# (i.e. setup/start failures; test assertion failures are considered expected).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT"

GENERATED_DIR="target/nightly-random-manifests/manifests"
REPORT_DIR="target/nightly-random-manifests"
QUAKE="./target/debug/quake"
COUNT="${QUAKE_GENERATE_COUNT:-3}"

echo "=== Nightly Random Manifests ($(date)) ==="
echo "Repository root: $REPO_ROOT"
echo "Generated manifests dir: $GENERATED_DIR"
echo "Seed: ${QUAKE_GENERATE_SEED:-<random>}"
echo "Count: $COUNT"

mkdir -p "$REPORT_DIR"
mkdir -p "$GENERATED_DIR"

record_failure() {
  local manifest="$1"
  local phase="$2"
  local log_file="$3"

  echo ""
  echo "--- Failure ---"
  echo "Manifest: $manifest"
  echo "Phase: $phase"
  echo "Last 80 lines of log:"
  echo "-------------------"
  tail -n 80 "$log_file" || echo "(no log)"
  echo "-------------------"
  echo ""
}

# Dump every node's EL/CL container output for a failed manifest. The phase logs
# only capture quake's own stdout/stderr, not the per-container logs needed to
# see *why* a node never reached the target height (e.g. a non-consensus full
# node that never peers or whose Engine API stalls). Must run before `clean`,
# while the (possibly exited) containers still exist. Best-effort: never fails
# the run.
capture_container_logs() {
  local name="$1"
  local compose_file="$2"
  local out_dir="${REPORT_DIR}/container-logs_${name}"

  [[ -f "$compose_file" ]] || return 0
  mkdir -p "$out_dir"
  echo "Capturing container logs for $name -> $out_dir"

  local services
  services="$(docker compose -f "$compose_file" ps --all --services 2>/dev/null || true)"
  if [[ -z "$services" ]]; then
    docker compose -f "$compose_file" logs --no-color --timestamps \
      > "${out_dir}/all-containers.log" 2>&1 || true
    return 0
  fi

  while IFS= read -r svc; do
    [[ -n "$svc" ]] || continue
    docker compose -f "$compose_file" logs --no-color --timestamps "$svc" \
      > "${out_dir}/${svc}.log" 2>&1 || true
  done <<< "$services"
  return 0
}

errors_occurred=0

run_phase() {
  local manifest="$1"
  local phase="$2"
  echo "PHASE $phase: quake ${@:3}"
  shift 2
  local log_file="${REPORT_DIR}/phase_$(basename "$manifest" .toml)_${phase}.log"
  if "$QUAKE" -f "$manifest" "$@" > "$log_file" 2>&1; then
    return 0
  fi
  # `((...))` exits with status 1 when the result is 0 (i.e. first increment),
  # which would trigger set -e. The `|| true` suppresses that spurious failure.
  ((errors_occurred++)) || true
  record_failure "$manifest" "$phase" "$log_file"
  return 1
}

echo "[1/3] Building (genesis, Docker images, quake)..."
make genesis
# When QUAKE_SKIP_BUILD is set, the caller has already provided the
# arc_execution:latest / arc_consensus:latest images and the quake binary at
# target/debug/quake (e.g. restored from a build cache), so skip the expensive
# node image and quake builds.
if [[ -n "${QUAKE_SKIP_BUILD:-}" ]]; then
  echo "QUAKE_SKIP_BUILD set: reusing prebuilt node images and quake binary, skipping build"
else
  make build-docker
  cargo build --bin quake
fi

echo "[2/3] Generating random manifests..."
if [[ -n "${QUAKE_GENERATE_SEED:-}" ]]; then
  "$QUAKE" --seed "$QUAKE_GENERATE_SEED" generate --output-dir "$GENERATED_DIR" --count "$COUNT"
else
  "$QUAKE" generate --output-dir "$GENERATED_DIR" --count "$COUNT"
fi

shopt -s nullglob
manifests=("$GENERATED_DIR"/*.toml)
shopt -u nullglob

if [[ ${#manifests[@]} -eq 0 ]]; then
  echo "ERROR: No manifests generated in $GENERATED_DIR"
  exit 1
fi

echo "Generated ${#manifests[@]} manifest(s). Will test all of them."

tested=0
for manifest in "${manifests[@]}"; do
  name="$(basename "$manifest" .toml)"
  echo ""
  echo "[3/3] Testing manifest $name ($((tested + 1)) / ${#manifests[@]})..."
  QUAKE_DIR=".quake/${name}"
  COMPOSE_FILE="${QUAKE_DIR}/compose.yaml"

  failed_phase=""
  if ! run_phase "$manifest" "setup" setup --num-extra-accounts 100; then
    failed_phase="setup"
  fi
  # Skip the monitoring stack (Prometheus, Grafana, cAdvisor, Blockscout): the
  # quake test suite never queries it, and starting it for every manifest is a
  # large per-deploy resource cost on the shared dind runners.
  if [[ -z "$failed_phase" ]] && ! run_phase "$manifest" "start" start --monitoring=false; then
    failed_phase="start"
  fi
  if [[ -z "$failed_phase" ]] && ! run_phase "$manifest" "wait" wait height 140 --timeout 90; then  # timeout in seconds
    failed_phase="wait"
  fi
  if [[ -z "$failed_phase" ]] && ! run_phase "$manifest" "test" test --rpc-timeout 15s; then
    failed_phase="test"
  fi

  # Capture per-container logs before `clean` tears the testnet down, so a
  # setup/start/wait/test failure ships the node logs (not just quake's) to S3.
  if [[ -n "$failed_phase" ]]; then
    capture_container_logs "$name" "$COMPOSE_FILE" || true
  fi

  run_phase "$manifest" "clean" clean --all

  ((tested++)) || true
done

if [[ $errors_occurred -gt 0 ]]; then
  echo "FAILED: $errors_occurred errors occurred for valid manifest(s)."
  exit 1
fi

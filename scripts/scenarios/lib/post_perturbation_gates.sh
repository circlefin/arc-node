#!/usr/bin/env bash

# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Shared post-perturbation recovery gates for Quake nightly scenario drivers.
# Sourced by nightly scripts; caller decides whether the prior phase succeeded.
#
# Usage:
#   source "$SCRIPT_DIR/lib/post_perturbation_gates.sh"
#   run_post_perturbation_gates "$RESULTS_DIR" "chaos" -- \
#     "$QUAKE" --seed "$SEED" -f "$SCENARIO"
#
# Options before `--`:
#   --skip-waits  skip the `wait rounds` / `wait sync` steps (caller already ran them)

run_post_perturbation_gates() {
  local results_dir="$1"
  local label="$2"
  shift 2
  local skip_waits=0
  if [[ "${1:-}" == "--skip-waits" ]]; then
    skip_waits=1
    shift
  fi
  if [[ "${1:-}" == "--" ]]; then
    shift
  fi
  local -a quake=("$@")
  local health_exit=0
  local validation_exit=0

  if [[ -z "$results_dir" || -z "$label" || ${#quake[@]} -eq 0 ]]; then
    echo "ERROR: run_post_perturbation_gates <results_dir> <label> [--skip-waits] -- <quake argv...>" >&2
    return 1
  fi
  mkdir -p "$results_dir"

  echo "Post-${label} recovery gates (health:stability + validation:basic)..."
  if [[ "$skip_waits" -eq 0 ]]; then
    echo "Waiting for consensus rounds to settle..."
    if ! "${quake[@]}" wait rounds --timeout 180; then
      echo "ERROR: wait rounds failed after ${label}" >&2
      return 1
    fi

    echo "Waiting for nodes to finish syncing..."
    if ! "${quake[@]}" wait sync --timeout 180 --max-retries 10; then
      echo "ERROR: wait sync failed after ${label}" >&2
      return 1
    fi
  fi

  echo "Running: ${quake[*]} test health:stability"
  set +e
  "${quake[@]}" test health:stability 2>&1 | tee "$results_dir/health_stability.log"
  health_exit=${PIPESTATUS[0]}
  set -e

  echo "Running: ${quake[*]} test validation:basic"
  set +e
  "${quake[@]}" test validation:basic 2>&1 | tee "$results_dir/validation_basic.log"
  validation_exit=${PIPESTATUS[0]}
  set -e

  echo "health:stability exit code: $health_exit"
  echo "validation:basic exit code: $validation_exit"

  if [[ "$health_exit" -ne 0 || "$validation_exit" -ne 0 ]]; then
    echo "ERROR: post-${label} recovery gates failed" >&2
    return 1
  fi
  return 0
}

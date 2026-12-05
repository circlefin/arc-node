#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage:
  resolve-public-handoff-refs.sh --tag vX.Y.Z --public-base main [--release-ref-prefix test-]

Validates a public handoff tag and outputs release-refs metadata plus destination_ref.
USAGE
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/release-config.sh
source "${SCRIPT_DIR}/release-config.sh"

TAG=""
RELEASE_REF_PREFIX=""
PUBLIC_BASE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --tag) TAG="${2:?missing tag}"; shift 2 ;;
    --release-ref-prefix) RELEASE_REF_PREFIX="${2-}"; shift 2 ;;
    --public-base) PUBLIC_BASE="${2:?missing public-base}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 1 ;;
  esac
done

if [[ -z "$TAG" ]]; then echo "Set --tag" >&2; exit 1; fi
if [[ -z "$PUBLIC_BASE" ]]; then echo "Set --public-base" >&2; exit 1; fi
if ! git check-ref-format "refs/heads/${PUBLIC_BASE}" >/dev/null 2>&1; then
  echo "Invalid public_base: ${PUBLIC_BASE}" >&2; exit 1
fi

REFS="$("${SCRIPT_DIR}/release-refs.sh" --tag "$TAG" --release-ref-prefix "$RELEASE_REF_PREFIX")"

get_field() {
  awk -F= -v k="$1" '$1 == k {print $2}' <<< "$REFS"
}

if [[ "$(get_field is_release_candidate)" == "true" ]]; then
  echo "Public handoff only supports final tags, got ${TAG}" >&2
  exit 1
fi

release_branch="$(get_field release_branch)"
patch="$(get_field patch)"

if [[ "$patch" == "0" ]]; then
  destination_ref="$PUBLIC_BASE"
else
  destination_ref="$release_branch"
fi

printf '%s\n' "$REFS"
echo "destination_ref=${destination_ref}"

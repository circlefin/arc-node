#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage:
  check-public-tag-published.sh --tag vX.Y.Z [--public-repo <url>]

Prints published=true if the tag already exists on the public repo, published=false otherwise.
USAGE
}

TAG=""
PUBLIC_REPO="https://github.com/circlefin/arc-node.git"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --tag) TAG="${2:?missing tag}"; shift 2 ;;
    --public-repo) PUBLIC_REPO="${2:?missing public repo}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 1 ;;
  esac
done

if [[ -z "$TAG" ]]; then
  echo "Set --tag" >&2
  exit 1
fi

if git ls-remote --exit-code --tags "$PUBLIC_REPO" "refs/tags/${TAG}" >/dev/null 2>&1; then
  echo "published=true"
else
  rc=$?
  if [[ "$rc" -ne 2 ]]; then
    echo "::warning::git ls-remote failed with exit code ${rc}; assuming tag is unpublished"
  fi
  echo "published=false"
fi

#!/usr/bin/env bash

RELEASE_DOMAIN_GRAMMAR='[a-z0-9]+([_-][a-z0-9]+)*'

release_validate_domain() {
  local domain="${1:-}"

  if [[ -z "${domain}" ]]; then
    return 0
  fi
  # A domain starting with "rc" followed by a digit (e.g. "rc5", "rc1-erc20gas")
  # would be indistinguishable from a plain release candidate suffix once
  # attached to a tag (vX.Y.Z-rc5, vX.Y.Z-rc1-erc20gas).
  if [[ "${domain}" =~ ^rc[0-9] ]]; then
    return 1
  fi
  [[ "${domain}" =~ ^${RELEASE_DOMAIN_GRAMMAR}$ ]]
}

release_branch_prefix_from_domain() {
  local domain="${1:-}"

  release_validate_domain "${domain}" || return 1
  if [[ -z "${domain}" ]]; then
    printf 'release/\n'
  else
    printf 'release/%s/\n' "${domain}"
  fi
}

release_effective_branch_prefix() {
  local domain="${1:-}"

  release_branch_prefix_from_domain "${domain}"
}

release_tag_prefix_from_ref_prefix() {
  local ref_prefix="${1:-}"

  printf '%sv\n' "${ref_prefix}"
}

release_branch_prefix_from_ref_prefix() {
  local ref_prefix="${1:-}"

  printf '%srelease/\n' "${ref_prefix}"
}

# Domain-scoped tags carry the domain as a semver pre-release identifier
# (vX.Y.Z-domain, vX.Y.Z-domain.rcN) so the raw tag stays valid semver, unlike
# a path-style domain/vX.Y.Z prefix.
release_tag_version_for_domain() {
  local tag="$1"
  local domain="${2:-}"

  release_validate_domain "${domain}" || return 1

  if [[ -z "${domain}" ]]; then
    [[ "${tag}" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)(-rc[0-9]+)?$ ]] || return 1
    printf '%s%s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
    return 0
  fi

  [[ "${tag}" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)-(${RELEASE_DOMAIN_GRAMMAR})(\.rc([0-9]+))?$ ]] || return 1
  [[ "${BASH_REMATCH[2]}" == "${domain}" ]] || return 1

  if [[ -n "${BASH_REMATCH[5]}" ]]; then
    printf '%s-rc%s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[5]}"
  else
    printf '%s\n' "${BASH_REMATCH[1]}"
  fi
}

# Same suffix grammar as release_tag_version_for_domain, for callers (Docker
# builds) that must recover the domain from a tag without already knowing it.
# A bare "-rcN" is always treated as a domain-less release candidate; domain
# names starting with rc[0-9] are rejected by release_validate_domain to keep
# that unambiguous.
release_docker_parse_tag() {
  local tag="$1"
  local core domain rc

  if [[ "${tag}" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)-rc([0-9]+)$ ]]; then
    core="${BASH_REMATCH[1]}"; domain=""; rc="${BASH_REMATCH[2]}"
  elif [[ "${tag}" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)-(${RELEASE_DOMAIN_GRAMMAR})\.rc([0-9]+)$ ]]; then
    core="${BASH_REMATCH[1]}"; domain="${BASH_REMATCH[2]}"; rc="${BASH_REMATCH[4]}"
  elif [[ "${tag}" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)-(${RELEASE_DOMAIN_GRAMMAR})$ ]]; then
    core="${BASH_REMATCH[1]}"; domain="${BASH_REMATCH[2]}"; rc=""
  elif [[ "${tag}" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    core="${BASH_REMATCH[1]}"; domain=""; rc=""
  else
    return 1
  fi

  release_validate_domain "${domain}" || return 1

  printf '%s|%s|%s\n' "${core}" "${domain}" "${rc}"
}

release_docker_image_version_from_tag() {
  local tag="$1"
  local core domain rc image_version

  IFS='|' read -r core domain rc < <(release_docker_parse_tag "${tag}") || return 1

  image_version="${core}"
  [[ -n "${domain}" ]] && image_version="${image_version}-${domain}"
  [[ -n "${rc}" ]] && image_version="${image_version}-rc${rc}"

  if [[ ! "${image_version}" =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$ ]]; then
    return 1
  fi

  printf '%s\n' "${image_version}"
}

release_docker_image_metadata_from_tag() {
  local tag="$1"
  local image_version

  if ! image_version="$(release_docker_image_version_from_tag "${tag}")"; then
    return 1
  fi

  printf 'image_version=%s\n' "${image_version}"
}

# Formats a final (non-rc) tag for the given domain (empty for none). Shared by
# create-release-tag.sh's format_final_tag and release_latest_tag below, so the
# "vMAJOR.MINOR.PATCH[-domain]" shape is defined in exactly one place.
release_format_final_tag() {
  local domain="${1:-}" major="$2" minor="$3" patch="$4"

  if [[ -z "${domain}" ]]; then
    printf 'v%s.%s.%s\n' "${major}" "${minor}" "${patch}"
  else
    printf 'v%s.%s.%s-%s\n' "${major}" "${minor}" "${patch}" "${domain}"
  fi
}

# Highest tag for the given domain (empty for none), by version. An rc tag whose own final tag
# already exists is skipped -- once cut, the final always supersedes it for "latest" purposes,
# even though a plain version-sort would otherwise rank "vX.Y.Z-rcN" above "vX.Y.Z".
release_latest_tag() {
  local domain="${1:-}"
  local tag version major minor patch final_tag

  release_validate_domain "${domain}" || return 1

  while IFS= read -r tag; do
    [[ -z "${tag}" ]] && continue

    version="$(release_tag_version_for_domain "${tag}" "${domain}")" || continue
    if [[ "${version}" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)-rc[0-9]+$ ]]; then
      major="${BASH_REMATCH[1]}"; minor="${BASH_REMATCH[2]}"; patch="${BASH_REMATCH[3]}"
      final_tag="$(release_format_final_tag "${domain}" "${major}" "${minor}" "${patch}")"
      if git rev-parse --verify --quiet "refs/tags/${final_tag}" >/dev/null; then
        continue
      fi
    fi

    echo "${tag}"
    return
  done < <(git tag --list 'v[0-9]*' --sort=-v:refname)
}

# Highest existing domain-less final tag (no rc suffix) with version strictly less than
# <new_version>, which need not itself be an existing tag. Used to find the changelog diff base
# for a release before it's cut, without needing release-kind context: inserting the candidate
# into the sorted final-tag list and taking whatever comes immediately before it naturally
# excludes an already-tagged newer line (e.g. v0.8.0 while patching v0.7.4).
release_previous_final_tag() {
  local new_version="$1"

  { git tag --list 'v[0-9]*' | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$'; printf '%s\n' "${new_version}"; } \
    | sort -V \
    | awk -v want="${new_version}" '$0 == want { print prev; exit } { prev = $0 }'
}

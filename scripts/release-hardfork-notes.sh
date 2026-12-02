#!/usr/bin/env bash
# Print the GitHub release "Hardfork activation" section for the schedule on
# this tag. The changelog pull request lands on main after the tag is cut, and
# a patch tag is cut from a release branch that never receives that copy, so
# the release body is derived from docs/hardforks.md instead.
#
# Arguments:
#   [--names] print only the release-title fork names, not the section
#   current schedule file (docs/hardforks.md on the tag)
#   previous schedule file, or empty when that tag has no schedule
#   unix time at publish, used only when the previous file is missing
#
# With a previous file, a fork is listed when a mainnet or testnet cell
# changed to a real activation, or from one back to an unscheduled cell. Only
# a timestamp or block-height cell counts as an activation, so rewording the
# unscheduled cell between tags cannot produce phantom announcements. A
# removal is labeled "No longer scheduled:" and a removal-only group has no
# title name. The fork-name line is the schedule row's name, so it is not
# limited to a Zero prefix. With no previous file, only a timestamp still in
# the future is listed, so adding the historical table does not announce
# Zero3-Zero8. An empty diff prints the no-activation sentence. --names prints
# the names of the groups that activate something, joined by ", ", so the
# release title comes from the same grouping as the body instead of scraping
# the section's prose.
set -euo pipefail

mode="section"
if [[ "${1:-}" == "--names" ]]; then
  mode="names"
  shift
fi

current="${1:?current schedule file}"
previous="${2:-}"
now="${3:?unix time at publish}"

if [[ ! -f "${current}" ]]; then
  echo "current schedule not found: ${current}" >&2
  exit 2
fi
if [[ -n "${previous}" && ! -f "${previous}" ]]; then
  echo "previous schedule not found: ${previous}" >&2
  exit 2
fi

awk -v cur="${current}" -v prev="${previous}" -v now="${now}" -v mode="${mode}" '
function trim(s) {
  gsub(/^[ \t]+/, "", s)
  gsub(/[ \t]+$/, "", s)
  return s
}

function load(file, prefix, record_order,    line, parts, name, mainnet, testnet) {
  while ((getline line < file) > 0) {
    if (line !~ /^\|/) {
      continue
    }
    if (line ~ /^\| Hardfork / || line ~ /^\| ---/) {
      continue
    }
    if (split(line, parts, "|") < 5) {
      continue
    }
    name = trim(parts[2])
    mainnet = trim(parts[3])
    testnet = trim(parts[4])
    if (record_order && !(name in seen)) {
      seen[name] = 1
      order[++norder] = name
    }
    cell[prefix, name, "mainnet"] = mainnet
    cell[prefix, name, "testnet"] = testnet
  }
  close(file)
}

# A cell announces an activation only when it carries a concrete value: a
# backticked Unix timestamp or a block height. Every other string (Genesis,
# "Not yet scheduled", any future rewording) is simply not an activation, so
# the negative-cell wording can never produce phantom announcements when the
# previous tag page predates a rename. A cell that moves from an activation
# back to Genesis is reported as a removal; that move cannot happen on a live
# public chain, where a fork never returns to genesis.
function is_activation(s) {
  return s ~ /^`[0-9]+`/ || s ~ /^Block [0-9]/
}

function removal_only(testnet, mainnet) {
  if (testnet == "" && mainnet == "") {
    return 0
  }
  if (is_activation(testnet) || is_activation(mainnet)) {
    return 0
  }
  return 1
}

function future_timestamp(s,    t) {
  t = s
  if (t !~ /`[0-9]+`/) {
    return 0
  }
  sub(/^[^`]*`/, "", t)
  sub(/`.*/, "", t)
  return (t + 0 > now + 0)
}

BEGIN {
  load(cur, "c", 1)
  if (prev != "") {
    load(prev, "p", 0)
  }
  for (i = 1; i <= norder; i++) {
    name = order[i]
    current_mainnet = cell["c", name, "mainnet"]
    current_testnet = cell["c", name, "testnet"]
    show_mainnet = 0
    show_testnet = 0
    prev_mainnet = ""
    prev_testnet = ""
    if (prev == "") {
      if (future_timestamp(current_mainnet)) {
        show_mainnet = 1
      }
      if (future_timestamp(current_testnet)) {
        show_testnet = 1
      }
    } else {
      prev_mainnet = cell["p", name, "mainnet"]
      prev_testnet = cell["p", name, "testnet"]
      if (current_mainnet != prev_mainnet && \
          (is_activation(current_mainnet) || is_activation(prev_mainnet))) {
        show_mainnet = 1
      }
      if (current_testnet != prev_testnet && \
          (is_activation(current_testnet) || is_activation(prev_testnet))) {
        show_testnet = 1
      }
    }
    if (!show_mainnet && !show_testnet) {
      continue
    }
    key = (show_testnet ? current_testnet : "") SUBSEP (show_mainnet ? current_mainnet : "")
    remove_mainnet = (show_mainnet && !is_activation(current_mainnet) && is_activation(prev_mainnet))
    remove_testnet = (show_testnet && !is_activation(current_testnet) && is_activation(prev_testnet))
    if (!(key in group_of)) {
      group_of[key] = ++ngroups
      group_test[ngroups] = show_testnet ? current_testnet : ""
      group_main[ngroups] = show_mainnet ? current_mainnet : ""
      group_removal[ngroups] = removal_only(group_test[ngroups], group_main[ngroups])
      group_remove_test[ngroups] = remove_testnet
      group_remove_main[ngroups] = remove_mainnet
    }
    g = group_of[key]
    if (group_names[g] == "") {
      group_names[g] = name
    } else {
      group_names[g] = group_names[g] ", " name
    }
  }
  if (mode == "names") {
    names = ""
    for (g = 1; g <= ngroups; g++) {
      if (group_removal[g]) {
        continue
      }
      names = names == "" ? group_names[g] : names ", " group_names[g]
    }
    print names
    exit 0
  }
  if (ngroups == 0) {
    print "## Hardfork activation"
    print ""
    print "No hardfork activates on mainnet or testnet in this release."
    exit 0
  }
  print "## Hardfork activation"
  print ""
  for (g = 1; g <= ngroups; g++) {
    if (g > 1) {
      print ""
    }
    label = group_names[g]
    if (group_removal[g]) {
      label = "No longer scheduled: " label
    }
    print label
    print "| Network | Activation |"
    print "| --- | --- |"
    if (group_test[g] != "") {
      print "| Testnet | " group_test[g] " |"
    }
    if (group_main[g] != "") {
      print "| Mainnet | " group_main[g] " |"
    }
    if (!group_removal[g] && (group_remove_test[g] || group_remove_main[g])) {
      sides = ""
      if (group_remove_test[g]) {
        sides = "Testnet"
      }
      if (group_remove_main[g]) {
        sides = sides ? sides " and Mainnet" : "Mainnet"
      }
      print ""
      print "No longer scheduled: " group_names[g] " on " sides
    }
  }
}
'

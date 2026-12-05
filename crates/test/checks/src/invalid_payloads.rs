// Copyright 2026 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Check that no node has counted an invalid payload since its consensus process started.

use crate::types::{CheckResult, Report};

/// Counter family registered by the consensus app, one series per `source` label.
const FAMILY: &str = "arc_malachite_app_invalid_payloads_count";

/// Check every `(node_name, raw_metrics)` scrape for invalid payloads.
///
/// A node fails when any series is non-zero, or when its scrape lacks the family's
/// `# TYPE` line: `fetch_all_text` returns empty text for an unreachable node.
pub fn check_invalid_payloads(raw_metrics: &[(String, String)]) -> Report {
    Report {
        checks: raw_metrics
            .iter()
            .map(|(name, raw)| check_node(name, raw))
            .collect(),
    }
}

fn check_node(name: &str, raw: &str) -> CheckResult {
    let type_line = format!("# TYPE {FAMILY} counter");
    if !raw.lines().any(|line| line == type_line) {
        return CheckResult {
            name: name.to_string(),
            passed: false,
            message: format!("unreadable: scrape has no {FAMILY} counter"),
        };
    }

    let series = nonzero_series(raw);
    CheckResult {
        name: name.to_string(),
        passed: series.is_empty(),
        message: if series.is_empty() {
            "0 invalid payloads".to_string()
        } else {
            format!("invalid payloads: {}", series.join(", "))
        },
    }
}

/// Non-zero series rendered as `labels=value`, e.g. `source="engine_reject"=2`.
fn nonzero_series(raw: &str) -> Vec<String> {
    let prefix = format!("{FAMILY}_total{{");
    raw.lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .filter_map(|rest| rest.rsplit_once("} "))
        .filter_map(|(labels, value)| {
            let value = value.parse::<f64>().ok()?;
            (value > 0.0).then(|| format!("{labels}={value}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "# HELP arc_malachite_app_invalid_payloads_count Number of invalid payloads observed and persisted for forensics\n\
                          # TYPE arc_malachite_app_invalid_payloads_count counter\n";

    fn check_one(raw: &str) -> CheckResult {
        check_invalid_payloads(&[("validator1".to_string(), raw.to_string())])
            .checks
            .remove(0)
    }

    #[test]
    fn registered_family_without_series_passes() {
        let check = check_one(HEADER);
        assert!(check.passed, "{}", check.message);
        assert_eq!(check.message, "0 invalid payloads");
    }

    #[test]
    fn zero_valued_series_pass() {
        let raw = format!(
            "{HEADER}arc_malachite_app_invalid_payloads_count_total{{source=\"engine_reject\"}} 0\n"
        );
        assert!(check_one(&raw).passed);
    }

    #[test]
    fn nonzero_series_fail_and_name_each_source() {
        let raw = format!(
            "{HEADER}\
             arc_malachite_app_invalid_payloads_count_total{{source=\"engine_reject\"}} 2\n\
             arc_malachite_app_invalid_payloads_count_total{{source=\"sync_decode\"}} 0\n\
             arc_malachite_app_invalid_payloads_count_total{{source=\"payload_parent\"}} 1\n"
        );
        let check = check_one(&raw);
        assert!(!check.passed);
        assert_eq!(
            check.message,
            "invalid payloads: source=\"engine_reject\"=2, source=\"payload_parent\"=1"
        );
    }

    #[test]
    fn empty_scrape_fails_as_unreadable() {
        let check = check_one("");
        assert!(!check.passed);
        assert!(check.message.starts_with("unreadable"), "{}", check.message);
    }

    #[test]
    fn scrape_without_family_fails_as_unreadable() {
        let raw = "# TYPE arc_malachite_app_sync_fell_behind_count counter\n\
                   arc_malachite_app_sync_fell_behind_count_total 0\n";
        let check = check_one(raw);
        assert!(!check.passed);
        assert!(check.message.starts_with("unreadable"), "{}", check.message);
    }

    #[test]
    fn unrelated_metrics_are_ignored() {
        let raw = format!(
            "{HEADER}\
             arc_malachite_app_invalid_payloads_count_other_total{{source=\"engine_reject\"}} 5\n\
             arc_malachite_app_sync_fell_behind_count_total 3\n"
        );
        assert!(check_one(&raw).passed);
    }

    #[test]
    fn each_node_is_checked_independently() {
        let bad = format!(
            "{HEADER}arc_malachite_app_invalid_payloads_count_total{{source=\"engine_reject\"}} 1\n"
        );
        let report = check_invalid_payloads(&[
            ("validator1".to_string(), HEADER.to_string()),
            ("validator2".to_string(), bad),
            ("validator3".to_string(), String::new()),
        ]);
        let outcomes: Vec<(&str, bool)> = report
            .checks
            .iter()
            .map(|c| (c.name.as_str(), c.passed))
            .collect();
        assert_eq!(
            outcomes,
            [
                ("validator1", true),
                ("validator2", false),
                ("validator3", false)
            ]
        );
    }
}

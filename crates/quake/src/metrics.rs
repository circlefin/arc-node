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

//! Mode-agnostic Prometheus metrics download for Quake testnets.
//!
//! Queries the Prometheus `query_range` API directly over HTTP at
//! `prometheus_url` and bundles the JSON responses into a `.tar.gz`.
//! Local testnets expose Prometheus on a host port via Docker; remote
//! testnets forward the same local port to CC via SSM tunnel, so the
//! same code path handles both without infra-specific dispatch.
//!
//! Defaults match what `download-metrics.sh` did on CC, so this function is
//! a drop-in replacement for `RemoteInfra::download_metrics`.

use std::path::Path;
use std::time::Duration;

use color_eyre::eyre::{eyre, Result, WrapErr};
use tracing::{info, warn};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Fallback scrape interval (seconds) used to floor the auto-step when Prometheus'
/// configured value can't be read — matches the remote Prometheus scrape interval
/// so a failed lookup samples at the real remote resolution.
const FALLBACK_SCRAPE_INTERVAL_SECS: i64 = 10;

/// Query Prometheus and bundle each metric's response into a tarball at `dest`.
///
/// `metric_names` empty → fetch every metric name reported by
/// `/api/v1/label/__name__/values` (matches the old shell script).
/// `from` `None` → use Prometheus' `headStats.minTime` (current head block start).
/// `to` `None` → now.
/// `step` `None` → the coarser of ceil((to - from)/10 000) seconds (keeps the
/// response below Prometheus' 11 000-point limit) and the server's configured
/// scrape interval, so an omitted step never samples finer than the data exists.
///
/// Per-metric query failures are logged at warn and skipped — the archive is
/// always produced even if some series aren't currently available.
pub(crate) async fn download_to_tarball(
    prometheus_url: &str,
    metric_names: &[&str],
    from: Option<i64>,
    to: Option<i64>,
    step: Option<&str>,
    dest: &Path,
) -> Result<()> {
    // User-supplied names are interpolated into the response filename, so
    // reject anything outside the Prometheus identifier alphabet to prevent
    // path traversal (e.g. `../../etc/passwd`) and PromQL expressions
    // (e.g. `rate(http_requests_total[5m])`) that wouldn't make a valid file.
    for name in metric_names {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
        {
            return Err(eyre!(
                "Invalid metric name '{name}': must match [a-zA-Z0-9_:]+"
            ));
        }
    }

    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()?;

    let now = chrono::Utc::now().timestamp();
    let to = to.unwrap_or(now);
    let from = match from {
        Some(f) => f,
        None => match query_head_min_time(&client, prometheus_url).await {
            Ok(t) => t,
            Err(err) => {
                warn!(%err, "Failed to read Prometheus headStats.minTime; falling back to epoch 0 (archive may cover an unexpectedly sparse range)");
                0
            }
        },
    };

    let scrape_secs = scrape_interval_secs(&client, prometheus_url).await;
    let step_owned;
    let step = match step {
        Some(s) => {
            warn_if_finer_than_scrape(s, scrape_secs, from, to);
            s
        }
        None => {
            step_owned = auto_step(from, to, scrape_secs);
            &step_owned
        }
    };

    let names_owned: Vec<String>;
    let names: Vec<&str> = if metric_names.is_empty() {
        names_owned = list_all_metrics(&client, prometheus_url)
            .await
            .wrap_err("list metric names")?;
        names_owned.iter().map(String::as_str).collect()
    } else {
        metric_names.to_vec()
    };

    let tmp = tempfile::tempdir().wrap_err("create metrics temp dir")?;
    let url = format!("{prometheus_url}/api/v1/query_range");
    let mut written: usize = 0;
    for name in &names {
        let body = match client
            .get(&url)
            .query(&[
                ("query", *name),
                ("start", &from.to_string()),
                ("end", &to.to_string()),
                ("step", step),
            ])
            .send()
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(resp) => match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    warn!("metric query failed: {name}: read body: {e}");
                    continue;
                }
            },
            Err(e) => {
                warn!("metric query failed: {name}: {e}");
                continue;
            }
        };
        std::fs::write(tmp.path().join(format!("{name}.json")), body)
            .wrap_err_with(|| format!("write {name}.json"))?;
        written = written.saturating_add(1);
    }
    if written == 0 {
        warn!(
            "Metrics tarball will be empty: all {} queries against {prometheus_url} failed (or no series were available)",
            names.len()
        );
    }

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("create output dir {}", parent.display()))?;
    }
    // Shell out to `tar` to avoid pulling in flate2/gzip crates for a one-time use.
    let status = std::process::Command::new("tar")
        .arg("czf")
        .arg(dest)
        .arg("-C")
        .arg(tmp.path())
        .arg(".")
        .status()
        .wrap_err("run tar")?;
    if !status.success() {
        return Err(eyre!("tar exited with {status}"));
    }
    info!(path = %dest.display(), "Metrics downloaded");
    Ok(())
}

/// Auto-select the `query_range` step for an omitted `--step`.
///
/// `ceil((to - from) / 10 000)` seconds keeps the response under Prometheus'
/// ~11 000-point cap, but the step is never finer than `scrape_secs`: querying
/// below the scrape interval only returns forward-filled duplicates while
/// multiplying Control Center load.
fn auto_step(from: i64, to: i64, scrape_secs: i64) -> String {
    // `to`/`from` are CLI-supplied, so saturate rather than risk an overflow panic;
    // `.max(1)` still floors an inverted or empty span at 1s.
    let span = (to.saturating_sub(from)).max(1);
    let by_cap = span.saturating_add(9_999) / 10_000;
    let s = by_cap.max(scrape_secs).max(1);
    format!("{s}s")
}

/// Warn when an explicit `--step` is finer than the scrape interval: sub-interval
/// resolution is mostly forward-filled duplicates but still multiplies Control
/// Center load, so surface the estimated points-per-metric before the query runs.
fn warn_if_finer_than_scrape(step: &str, scrape_secs: i64, from: i64, to: i64) {
    if let Some(points_per_metric) = sub_scrape_points_per_metric(step, scrape_secs, from, to) {
        warn!(
            step,
            scrape_interval_secs = scrape_secs,
            points_per_metric,
            "Explicit --step is finer than Prometheus' scrape interval; the extra points \
             are forward-filled duplicates that add Control Center load — consider matching \
             the scrape interval or coarser"
        );
    }
}

/// Estimated points-per-metric when an explicit `--step` is finer than the scrape
/// interval (warrants a load warning), or `None` when the step is coarse enough or
/// unparseable (skip the heuristic rather than fail a valid download). Sub-second
/// steps parse to 0 and are treated as finer-than-scrape — the exact incident case.
fn sub_scrape_points_per_metric(step: &str, scrape_secs: i64, from: i64, to: i64) -> Option<i64> {
    let step_secs = parse_duration_secs(step)?;
    if step_secs >= scrape_secs {
        return None;
    }
    let span = (to.saturating_sub(from)).max(1);
    Some(span / step_secs.max(1))
}

/// Prometheus' configured global scrape interval in seconds, or the remote
/// scrape-interval fallback when it can't be read.
async fn scrape_interval_secs(client: &reqwest::Client, prometheus_url: &str) -> i64 {
    match query_scrape_interval(client, prometheus_url).await {
        Ok(secs) => secs,
        Err(err) => {
            warn!(
                %err,
                fallback_secs = FALLBACK_SCRAPE_INTERVAL_SECS,
                "Could not read Prometheus scrape interval; flooring auto-step at fallback"
            );
            FALLBACK_SCRAPE_INTERVAL_SECS
        }
    }
}

/// Read Prometheus' configured global `scrape_interval` via `/api/v1/status/config`.
async fn query_scrape_interval(client: &reqwest::Client, prometheus_url: &str) -> Result<i64> {
    let url = format!("{prometheus_url}/api/v1/status/config");
    let resp: serde_json::Value = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let yaml = resp["data"]["yaml"]
        .as_str()
        .ok_or_else(|| eyre!("missing data.yaml in /status/config response"))?;
    let raw = global_scrape_interval(yaml)
        .ok_or_else(|| eyre!("no global.scrape_interval in Prometheus config"))?;
    match parse_duration_secs(&raw) {
        Some(secs) if secs > 0 => Ok(secs),
        _ => Err(eyre!("nonsensical global.scrape_interval '{raw}'")),
    }
}

/// Extract `global.scrape_interval` from Prometheus' YAML config text.
///
/// Scans the `global:` block only, so per-job `scrape_interval` overrides under
/// `scrape_configs` are ignored — the global value is the one that applies unless
/// a job opts out, and it is the safe floor for a whole-config metrics pull.
fn global_scrape_interval(yaml: &str) -> Option<String> {
    let mut in_global = false;
    for line in yaml.lines() {
        let is_top_level = !line.is_empty() && !line.starts_with(char::is_whitespace);
        if is_top_level {
            in_global = line.trim_end().starts_with("global:");
            continue;
        }
        if in_global {
            if let Some(rest) = line.trim().strip_prefix("scrape_interval:") {
                return Some(rest.trim().to_string());
            }
        }
    }
    None
}

/// Parse a Prometheus duration (`30s`, `1m`, `5m`, `2h`, `1d`, or a bare number of
/// seconds) into whole seconds. Returns `None` for forms we don't recognize;
/// sub-second values truncate to 0 (callers guard with `.max(1)`).
fn parse_duration_secs(s: &str) -> Option<i64> {
    let s = s.trim();
    let (num, mult) = match s.bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1.0),
        Some(b'm') => (&s[..s.len() - 1], 60.0),
        Some(b'h') => (&s[..s.len() - 1], 3_600.0),
        Some(b'd') => (&s[..s.len() - 1], 86_400.0),
        Some(c) if c.is_ascii_digit() => (s, 1.0),
        _ => return None,
    };
    let value: f64 = num.trim().parse().ok()?;
    if value.is_finite() && value >= 0.0 {
        Some((value * mult) as i64)
    } else {
        None
    }
}

/// Read Prometheus' current head-block start time (seconds since epoch).
async fn query_head_min_time(client: &reqwest::Client, prometheus_url: &str) -> Result<i64> {
    let url = format!("{prometheus_url}/api/v1/status/tsdb");
    let resp: serde_json::Value = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let min_ms = resp["data"]["headStats"]["minTime"]
        .as_i64()
        .ok_or_else(|| eyre!("missing data.headStats.minTime in /status/tsdb response"))?;
    Ok(min_ms / 1_000)
}

/// List every metric name Prometheus currently knows about.
async fn list_all_metrics(client: &reqwest::Client, prometheus_url: &str) -> Result<Vec<String>> {
    let url = format!("{prometheus_url}/api/v1/label/__name__/values");
    let resp: serde_json::Value = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let arr = resp["data"]
        .as_array()
        .ok_or_else(|| eyre!("missing data array in /label/__name__/values response"))?;
    Ok(arr
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_step_floors_at_scrape_interval() {
        // 5-minute and the ~1h23m incident window: the point-cap divisor yields
        // 1s, which is floored up to the 10s remote scrape interval.
        assert_eq!(auto_step(0, 300, 10), "10s");
        assert_eq!(auto_step(0, 4_980, 10), "10s");
    }

    #[test]
    fn auto_step_keeps_fine_resolution_for_fine_scrape() {
        // Local testnets scrape at 1s, so a short window keeps 1s resolution.
        assert_eq!(auto_step(0, 300, 1), "1s");
    }

    #[test]
    fn auto_step_point_cap_wins_over_floor_on_wide_windows() {
        // Beyond ~27.8h the point cap needs a step coarser than the 10s scrape
        // interval to stay under the 11k-point bound, so it wins over the floor.
        assert_eq!(auto_step(0, 1_000_000, 10), "100s");
    }

    #[test]
    fn auto_step_handles_zero_and_inverted_span() {
        assert_eq!(auto_step(5, 5, 10), "10s");
        assert_eq!(auto_step(10, 0, 10), "10s");
    }

    #[test]
    fn global_scrape_interval_reads_global_block() {
        let yaml = "global:\n  scrape_interval: 10s\n  evaluation_interval: 30s\n";
        assert_eq!(global_scrape_interval(yaml).as_deref(), Some("10s"));
    }

    #[test]
    fn global_scrape_interval_ignores_per_job_overrides() {
        // The per-job override must not shadow the global value.
        let yaml = "global:\n  scrape_interval: 10s\nscrape_configs:\n  - job_name: cadvisor\n    scrape_interval: 5s\n";
        assert_eq!(global_scrape_interval(yaml).as_deref(), Some("10s"));
    }

    #[test]
    fn global_scrape_interval_absent_returns_none() {
        let yaml = "global:\n  evaluation_interval: 30s\nscrape_configs: []\n";
        assert_eq!(global_scrape_interval(yaml), None);
    }

    #[test]
    fn sub_scrape_points_warns_only_for_finer_than_scrape() {
        // Finer than the 10s scrape over the ~1h23m incident window → warns with
        // the per-metric estimate; sub-second steps (parsed to 0) warn too.
        assert_eq!(
            sub_scrape_points_per_metric("1s", 10, 0, 4_980),
            Some(4_980)
        );
        assert_eq!(
            sub_scrape_points_per_metric("0.5s", 10, 0, 4_980),
            Some(4_980)
        );
        // Matching or coarser than the scrape interval → no warning.
        assert_eq!(sub_scrape_points_per_metric("10s", 10, 0, 4_980), None);
        assert_eq!(sub_scrape_points_per_metric("30s", 10, 0, 4_980), None);
        // Local 1s scrape: a 1s step matches the resolution → no warning.
        assert_eq!(sub_scrape_points_per_metric("1s", 1, 0, 300), None);
        // Unparseable step → skip the heuristic.
        assert_eq!(sub_scrape_points_per_metric("???", 10, 0, 4_980), None);
    }

    #[test]
    fn parse_duration_secs_handles_units() {
        assert_eq!(parse_duration_secs("30s"), Some(30));
        assert_eq!(parse_duration_secs("1m"), Some(60));
        assert_eq!(parse_duration_secs("5m"), Some(300));
        assert_eq!(parse_duration_secs("2h"), Some(7_200));
        assert_eq!(parse_duration_secs("1d"), Some(86_400));
        assert_eq!(parse_duration_secs("15"), Some(15));
        assert_eq!(parse_duration_secs("0.5s"), Some(0));
        assert_eq!(parse_duration_secs("garbage"), None);
        assert_eq!(parse_duration_secs(""), None);
        // Rejected by the sign guard rather than the parse, with and without a unit suffix.
        assert_eq!(parse_duration_secs("-5s"), None);
        assert_eq!(parse_duration_secs("-5"), None);
    }
}

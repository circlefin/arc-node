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

//! Snapshot resolution and consensus archive restoration.
//!
//! Execution snapshots are reth manifests handled by
//! `arc-node-execution download`. Consensus snapshots remain `.tar.lz4`
//! archives containing bare paths such as `store.db`.

use std::{
    fs::OpenOptions,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use eyre::{Result, WrapErr};
use lz4::Decoder;
use reqwest::{
    blocking::Client as BlockingClient,
    header::{CONTENT_RANGE, RANGE},
    Client, StatusCode,
};
use serde::Deserialize;
use tar::Archive;
use tokio::task;
use tracing::{info, warn};
use url::Url;

use crate::manifest::ElProfile;

/// Base URL for the snapshot listing and download API.
pub const SNAPSHOT_API_BASE_URL: &str = "https://snapshots.arc.network/api";

const BYTE_UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
const MAX_DOWNLOAD_RETRIES: u32 = 10;
const RETRY_BACKOFF_SECS: u64 = 5;
const INVALID_URL_ERROR: &str = "not a URL; give a snapshot server link such as https://snapshots.arc.network/api, or a manifest link ending in /manifest.json";
const OTHER_FILE_ERROR: &str = "the link points at a file that is not manifest.json; give a manifest link ending in /manifest.json, or a snapshot server link such as https://snapshots.arc.network/api";
const INVALID_SERVER_ERROR: &str = "a snapshot server link must use http or https and have no query string or fragment, such as https://snapshots.arc.network/api";

/// The value of `--snapshot-url`, checked when the command line is parsed.
#[derive(Clone, Debug)]
pub enum SnapshotUrl {
    /// A link to the manifest file of one snapshot.
    Manifest {
        /// The link in the standard form `Url` writes, for example with a lowercase
        /// host. Minimal and full restores hand this link to `arc-node-execution`.
        url: String,
        /// The address of the server that hosts the manifest: the part of the link
        /// before `/download/`, for example `https://snapshots.arc.network/api`. An
        /// archive restore asks this server for its list of snapshots, to find the
        /// consensus snapshot that belongs with the manifest. It is `None` when the
        /// link has no `/download/`, and then an archive restore cannot use it.
        server_url: Option<String>,
    },
    /// A link to a snapshot server. The tool asks it for its list of snapshots
    /// and restores the newest one.
    Server {
        /// The server's address as given, for example
        /// `https://snapshots.arc.network/api`, without a final `/`.
        url: String,
    },
}

/// Returns the address of a snapshot server, taken from a link.
///
/// For a manifest link, the caller passes the number of path parts from
/// `download` to the end, and they are removed:
/// `https://repo.example/api/download/x/manifest.json` gives
/// `https://repo.example/api`. For a server link, it passes 0. In both cases
/// the query string, the fragment and a final `/` are removed too, because the
/// resolver later builds new links from this address, such as
/// `<address>/snapshots` for the list and `<address>/download/<key>` for each
/// file.
fn server_address(mut url: Url, pop_segments: usize) -> Result<String, String> {
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| INVALID_SERVER_ERROR.to_string())?;
        for _ in 0..pop_segments {
            path.pop();
        }
    }
    url.set_query(None);
    url.set_fragment(None);

    let address = url.to_string();
    Ok(match address.strip_suffix('/') {
        Some(without_slash) => without_slash.to_string(),
        None => address,
    })
}

/// Checks the value of `--snapshot-url` and returns it as a [`SnapshotUrl`].
///
/// A link whose last part is `manifest.json` is a manifest. A link to any
/// other file is rejected. Any other `http` or `https` link without a query
/// string or fragment is a server, used exactly as given: if it is not really
/// a server, the first request to it fails, before anything is downloaded or
/// deleted.
pub fn parse_snapshot_url(value: &str) -> Result<SnapshotUrl, String> {
    let parsed = Url::parse(value).map_err(|_| INVALID_URL_ERROR.to_string())?;
    let path_segments = parsed
        .path_segments()
        .map(|segments| segments.collect::<Vec<_>>());
    let last_segment = path_segments
        .as_ref()
        .and_then(|segments| segments.last())
        .copied();

    // A link like `urn:manifest.json` has no path segments, so it is not taken
    // for a manifest.
    if last_segment == Some("manifest.json") {
        let url = parsed.to_string();
        let segments = path_segments
            .as_ref()
            .ok_or_else(|| INVALID_SERVER_ERROR.to_string())?;
        // The keys in a server's list never contain a `download` segment, so
        // the last one marks where the server's address ends.
        let download_index = segments.iter().rposition(|segment| *segment == "download");
        let server_url = match download_index {
            Some(index) => {
                let pop_segments = segments.len().saturating_sub(index);
                Some(server_address(parsed.clone(), pop_segments)?)
            }
            None => None,
        };
        return Ok(SnapshotUrl::Manifest { url, server_url });
    }

    if last_segment.is_some_and(|segment| segment.contains('.')) {
        return Err(OTHER_FILE_ERROR.to_string());
    }

    // The download code only fetches http and https links, so a server link
    // with any other scheme could never be reached.
    if matches!(parsed.scheme(), "http" | "https")
        && parsed.query().is_none()
        && parsed.fragment().is_none()
    {
        let url = server_address(parsed, 0)?;
        return Ok(SnapshotUrl::Server { url });
    }

    Err(INVALID_SERVER_ERROR.to_string())
}

/// Chain identifier for snapshot URL selection.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Chain {
    #[value(name = "arc-testnet")]
    Testnet,
    #[value(name = "arc-devnet")]
    Devnet,
    #[value(name = "arc-mainnet")]
    Mainnet,
}

impl Chain {
    /// Default execution data directory (same for all chains).
    pub fn default_execution_path() -> Option<PathBuf> {
        directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".arc").join("execution"))
    }

    /// Default consensus home directory (same for all chains).
    pub fn default_consensus_path() -> Option<PathBuf> {
        directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".arc").join("consensus"))
    }

    /// The chain name to pass to `arc-node-execution download --chain`, which
    /// wants the `arc-` prefixed form.
    ///
    /// That binary decides which names it accepts, not this crate — the list is
    /// `ArcChainSpecParser::SUPPORTED_CHAINS` in `arc-execution-config`.
    pub fn arc_chain_arg(&self) -> &'static str {
        match self {
            Self::Testnet => "arc-testnet",
            Self::Devnet => "arc-devnet",
            Self::Mainnet => "arc-mainnet",
        }
    }
}

impl std::fmt::Display for Chain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Testnet => write!(f, "testnet"),
            Self::Devnet => write!(f, "devnet"),
            Self::Mainnet => write!(f, "mainnet"),
        }
    }
}

/// One entry from the storage v2 snapshot listing.
///
/// Deserialized so the resolver can pick a block and read both its layer URLs
/// from a single record.
#[derive(Debug, Deserialize)]
struct V2SnapshotEntry {
    network: String,
    #[serde(rename = "blockNumber")]
    block_number: u64,
    execution: V2Execution,
    consensus: V2Consensus,
}

/// The execution half of a v2 listing entry, holding the manifest object key.
///
/// A struct so serde reads `manifestKey` from the nested object.
/// The key is routed through `{base}/download/{key}`, not used as a URL directly.
#[derive(Debug, Deserialize)]
struct V2Execution {
    #[serde(rename = "manifestKey")]
    manifest_key: String,
}

/// The consensus half of a v2 listing entry, holding the archive object key.
///
/// A struct so serde reads `key` from the nested object.
#[derive(Debug, Deserialize)]
struct V2Consensus {
    key: String,
}

/// The deserialized snapshot listing, holding only the `v2Snapshots` array.
#[derive(Debug, Deserialize)]
struct SnapshotListResponse {
    #[serde(rename = "v2Snapshots")]
    v2_snapshots: Vec<V2SnapshotEntry>,
}

/// Everything in `url` before the query string or fragment.
fn url_path(url: &str) -> &str {
    url.split_once(['?', '#']).map_or(url, |(path, _)| path)
}

/// Query parameters a signer regenerates on every resolution, by name prefix.
const SIGNATURE_PARAM_PREFIXES: [&str; 2] = ["x-amz-", "x-goog-"];

/// Query parameters a pre-SigV4 signer regenerates, by exact name.
const SIGNATURE_PARAM_NAMES: [&str; 3] = ["signature", "expires", "awsaccesskeyid"];

/// Whether `param` is `name=value` for something a signer rewrites each time.
fn is_signature_param(param: &str) -> bool {
    let name = param
        .split_once('=')
        .map_or(param, |(name, _)| name)
        .to_ascii_lowercase();
    SIGNATURE_PARAM_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || SIGNATURE_PARAM_NAMES.contains(&name.as_str())
}

/// Produces a stable name for the snapshot a URL points at.
///
/// The name is stored in `.snapshot-url` and compared across runs to tell whether
/// a restore is already done, so the same snapshot must always map to the same
/// name and different snapshots to different names. Drops the query parameters a
/// pre-signed URL regenerates each time, keeps the rest (such as `network`, which
/// identifies the snapshot), and sorts them so order does not matter.
pub fn url_identity(url: &str) -> String {
    let path = url_path(url);
    let Some((_, query)) = url.split_once('?') else {
        return path.to_string();
    };
    let mut kept: Vec<&str> = query
        .split_once('#')
        .map_or(query, |(query, _)| query)
        .split('&')
        .filter(|param| !param.is_empty() && !is_signature_param(param))
        .collect();

    if kept.is_empty() {
        return path.to_string();
    }
    kept.sort_unstable();
    format!("{path}?{}", kept.join("&"))
}

/// Fetches the consensus snapshot URL from the latest storage v2 entry.
///
/// Using the paired publication record keeps standalone consensus resolution on
/// the same block that automatic execution resolution would select.
pub async fn fetch_latest_consensus_url(chain: Chain) -> Result<String> {
    fetch_latest_consensus_url_from(chain, SNAPSHOT_API_BASE_URL).await
}

/// Resolves the consensus download URL from the latest storage v2
/// entry at `base_url`. Split from
/// [`fetch_latest_consensus_url`] so tests can inject a mock server URL.
async fn fetch_latest_consensus_url_from(chain: Chain, base_url: &str) -> Result<String> {
    let request = SnapshotSourceRequest {
        chain,
        profile: ElProfile::Archive,
        snapshot_url: None,
    };
    resolve_snapshot_sources_from(request, base_url)
        .await?
        .consensus_url
        .ok_or_else(|| eyre::eyre!("archive snapshot resolution returned no consensus URL"))
}

/// Inputs that determine which snapshot layers and entry to resolve.
pub struct SnapshotSourceRequest {
    /// Network whose entries are eligible for automatic or archive resolution.
    pub chain: Chain,
    /// Execution profile, which also determines whether consensus is restored.
    pub profile: ElProfile,
    /// Optional manifest or server link supplied by the operator.
    pub snapshot_url: Option<SnapshotUrl>,
}

/// Snapshot URLs selected for an execution-profile restore.
#[derive(Debug, PartialEq)]
pub struct SnapshotSources {
    /// URL of the reth manifest handed to `arc-node-execution download`.
    pub manifest_url: String,
    /// URL of the matching consensus archive, present only for archive restores.
    pub consensus_url: Option<String>,
}

/// Resolves the snapshot sources required by an execution profile.
///
/// Minimal and full restores use only an execution manifest. Archive restores
/// select both layer URLs from the same storage v2 entry.
pub async fn resolve_snapshot_sources(request: SnapshotSourceRequest) -> Result<SnapshotSources> {
    resolve_snapshot_sources_from(request, SNAPSHOT_API_BASE_URL).await
}

/// Finds the download links for the snapshot to restore.
///
/// A link given on the command line brings its own server, and `default_api`
/// is used only when there is none. The function is separate from
/// [`resolve_snapshot_sources`] so tests can pass a mock server as the default.
async fn resolve_snapshot_sources_from(
    request: SnapshotSourceRequest,
    default_api: &str,
) -> Result<SnapshotSources> {
    let SnapshotSourceRequest {
        chain,
        profile,
        snapshot_url,
    } = request;

    let (server_url, requested_manifest, link) = match snapshot_url {
        Some(SnapshotUrl::Manifest { url, server_url }) => {
            if profile != ElProfile::Archive {
                return Ok(SnapshotSources {
                    manifest_url: url,
                    consensus_url: None,
                });
            }
            let server_url = server_url.ok_or_else(|| {
                eyre::eyre!(
                    "an archive restore needs a manifest link of the form \
                     <server>/download/.../manifest.json, so the tool can find \
                     the server's list of snapshots"
                )
            })?;
            let link = url.clone();
            (server_url, Some(url), link)
        }
        Some(SnapshotUrl::Server { url }) => {
            let link = url.clone();
            (url, None, link)
        }
        None => {
            let link = default_api.to_string();
            (link.clone(), None, link)
        }
    };

    let entries = fetch_v2_snapshot_entries(chain, &server_url, &link).await?;
    let entry = if let Some(manifest_url) = requested_manifest {
        // Signature parameters and the fragment do not change which file a
        // link points to, so `url_identity` removes them before comparing.
        let requested = url_identity(&manifest_url);
        entries
            .into_iter()
            .find(|entry| {
                let listed = manifest_download_url(&server_url, entry);
                url_identity(&listed) == requested
            })
            .ok_or_else(|| {
                eyre::eyre!(
                    "the manifest {link} is not in the {chain} list of snapshots \
                     at {server_url}; an archive restore needs a manifest from \
                     that list to find its consensus snapshot"
                )
            })?
    } else {
        entries
            .into_iter()
            .max_by_key(|entry| entry.block_number)
            .ok_or_else(|| {
                eyre::eyre!(
                    "no storage v2 snapshot found for {chain} with {profile} \
                     profile at {link}"
                )
            })?
    };

    info!(block = entry.block_number, "Selected storage v2 snapshot");

    let manifest_url = manifest_download_url(&server_url, &entry);
    let consensus_url = format!("{}/download/{}", server_url, entry.consensus.key);
    Ok(SnapshotSources {
        manifest_url,
        consensus_url: (profile == ElProfile::Archive).then_some(consensus_url),
    })
}

/// Builds the canonical manifest download URL for one listing entry.
fn manifest_download_url(base_url: &str, entry: &V2SnapshotEntry) -> String {
    format!("{}/download/{}", base_url, entry.execution.manifest_key)
}

/// Fetches and network-filters the storage v2 entries listed for `chain`.
///
/// The server honors the case-sensitive query and [`Chain`] renders its bare
/// network name. The client filter remains as defense in depth so a server
/// regression cannot silently select another network's snapshot.
async fn fetch_v2_snapshot_entries(
    chain: Chain,
    base_url: &str,
    link: &str,
) -> Result<Vec<V2SnapshotEntry>> {
    let listing_url = format!("{}/snapshots?network={}", base_url, chain);

    let response = read_snapshot_list(&listing_url).await.wrap_err_with(|| {
        format!("could not read the Arc snapshot list for {link} at {listing_url}")
    })?;
    let network = chain.to_string();
    Ok(response
        .v2_snapshots
        .into_iter()
        .filter(|e| e.network == network)
        .collect())
}

/// Returns the decoded snapshot list from `listing_url`.
///
/// This keeps all list reading failures under one error context.
async fn read_snapshot_list(listing_url: &str) -> Result<SnapshotListResponse> {
    let response = Client::new()
        .get(listing_url)
        .send()
        .await?
        .error_for_status()?;
    let body = response.bytes().await?;
    let list = serde_json::from_slice(&body)?;
    Ok(list)
}

/// Progress of an in-flight download: bytes received, the total, and timing.
///
/// [`DownloadProgress::update`] folds in each chunk and, at most every 100ms,
/// prints the percentage and ETA to stdout. [`ProgressWriter`] drives it as the
/// response body streams through.
struct DownloadProgress {
    downloaded: u64,
    total_size: u64,
    last_displayed: Instant,
    started_at: Instant,
}

impl DownloadProgress {
    fn new(total_size: u64) -> Self {
        let now = Instant::now();
        Self {
            downloaded: 0,
            total_size,
            last_displayed: now,
            started_at: now,
        }
    }

    #[allow(clippy::arithmetic_side_effects)] // f64 division and index bounded by BYTE_UNITS.len()
    fn format_size(size: u64) -> String {
        let mut size = size as f64;
        let mut unit_index = 0;
        while size >= 1024.0 && unit_index < BYTE_UNITS.len() - 1 {
            size /= 1024.0;
            unit_index += 1;
        }
        format!("{:.2} {}", size, BYTE_UNITS[unit_index])
    }

    #[allow(clippy::arithmetic_side_effects)] // divisors are non-zero constants
    fn format_duration(duration: Duration) -> String {
        let secs = duration.as_secs();
        if secs < 60 {
            format!("{secs}s")
        } else if secs < 3600 {
            format!("{}m {}s", secs / 60, secs % 60)
        } else {
            format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
        }
    }

    #[allow(clippy::arithmetic_side_effects)] // progress display math, total_size > 0 guarded
    fn update(&mut self, chunk_size: u64) -> Result<()> {
        self.downloaded = self.downloaded.saturating_add(chunk_size);
        if self.total_size == 0 {
            return Ok(());
        }
        if self.last_displayed.elapsed() >= Duration::from_millis(100) {
            let formatted_downloaded = Self::format_size(self.downloaded);
            let formatted_total = Self::format_size(self.total_size);
            let progress = (self.downloaded as f64 / self.total_size as f64) * 100.0;
            let elapsed = self.started_at.elapsed();
            let eta = if self.downloaded > 0 {
                let remaining = self.total_size.saturating_sub(self.downloaded);
                let speed = self.downloaded as f64 / elapsed.as_secs_f64();
                if speed > 0.0 {
                    Duration::from_secs_f64(remaining as f64 / speed)
                } else {
                    Duration::ZERO
                }
            } else {
                Duration::ZERO
            };
            let eta_str = Self::format_duration(eta);
            print!(
                "\rDownloading... {progress:.2}% ({formatted_downloaded} / {formatted_total}) ETA: {eta_str}     ",
            );
            io::stdout().flush()?;
            self.last_displayed = Instant::now();
        }
        Ok(())
    }
}

struct ProgressWriter<W> {
    inner: W,
    progress: DownloadProgress,
}

impl<W: Write> Write for ProgressWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        let _ = self.progress.update(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn file_name_from_url(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.path_segments()?.next_back().map(|s| s.to_string()))
        .unwrap_or_else(|| "snapshot.tar.lz4".to_string())
}

fn parse_total_size(response: &reqwest::blocking::Response) -> Option<u64> {
    if response.status() == StatusCode::PARTIAL_CONTENT {
        response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split('/').next_back())
            .and_then(|v| v.parse().ok())
    } else {
        response.content_length()
    }
}

fn parse_content_range_start(response: &reqwest::blocking::Response) -> Option<u64> {
    let range = response.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    let range = range.strip_prefix("bytes ")?;
    let (range, _) = range.split_once('/')?;
    let (start, _) = range.split_once('-')?;
    start.parse().ok()
}

fn open_part_file(part_path: &Path, append: bool) -> Result<std::fs::File> {
    if append {
        OpenOptions::new()
            .append(true)
            .open(part_path)
            .map_err(|e| eyre::eyre!("Failed to open part file {}: {e}", part_path.display()))
    } else {
        std::fs::File::create(part_path)
            .map_err(|e| eyre::eyre!("Failed to create part file {}: {e}", part_path.display()))
    }
}

/// Ensures retry logic can append only to bytes downloaded from `url`.
///
/// A stale part is deleted before its marker changes. If the marker changed first
/// and the process stopped before deletion, a later run could append to stale bytes.
/// This ordering keeps the ownership transition safe across process termination.
fn prepare_partial_download(url: &str, part_path: &Path, marker_path: &Path) -> Result<()> {
    let identity = url_identity(url);
    if matches!(std::fs::read_to_string(marker_path), Ok(saved) if saved == identity) {
        return Ok(());
    }

    match std::fs::remove_file(part_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(eyre::eyre!(
                "Failed to remove stale part file {}: {error}",
                part_path.display()
            ))
        }
    }

    std::fs::write(marker_path, identity).map_err(|error| {
        eyre::eyre!(
            "Failed to write partial download marker {}: {error}",
            marker_path.display()
        )
    })
}

/// Performs a single download attempt, appending to `part_path` if the server honours the
/// Range request. Returns the total file size reported by the server.
fn attempt_download(client: &BlockingClient, url: &str, part_path: &Path) -> Result<u64> {
    let existing_size = std::fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);

    let mut request = client.get(url);
    if existing_size > 0 {
        request = request.header(RANGE, format!("bytes={existing_size}-"));
    }

    let mut response = request.send().and_then(|r| r.error_for_status())?;

    let is_partial = response.status() == StatusCode::PARTIAL_CONTENT;
    if is_partial && existing_size > 0 {
        let range_start = parse_content_range_start(&response)
            .ok_or_else(|| eyre::eyre!("Server did not provide a valid Content-Range header"))?;
        if range_start != existing_size {
            std::fs::remove_file(part_path).map_err(|error| {
                eyre::eyre!(
                    "Failed to discard mismatched partial download {}: {error}",
                    part_path.display()
                )
            })?;
            return Err(eyre::eyre!(
                "Server returned Content-Range starting at {range_start}, expected {existing_size}; discarded partial download"
            ));
        }
    }

    let total = parse_total_size(&response).ok_or_else(|| {
        eyre::eyre!("Server did not provide Content-Length or Content-Range header")
    })?;

    let file = open_part_file(part_path, is_partial && existing_size > 0)?;
    let mut progress = DownloadProgress::new(total);
    progress.downloaded = if is_partial { existing_size } else { 0 };
    let mut writer = ProgressWriter {
        inner: BufWriter::new(file),
        progress,
    };

    let result = io::copy(&mut response, &mut writer).and_then(|_| writer.inner.flush());
    println!();
    result.wrap_err_with(|| format!("Failed to download into {}", part_path.display()))?;

    Ok(total)
}

/// Downloads a file with resume support using HTTP Range requests.
/// Returns the path to the downloaded file and its total size.
fn resumable_download(url: &str, target_dir: &Path) -> Result<(PathBuf, u64)> {
    std::fs::create_dir_all(target_dir)
        .wrap_err_with(|| format!("Failed to create directory {}", target_dir.display()))?;

    let file_name = file_name_from_url(url);
    let final_path = target_dir.join(&file_name);
    let part_path = target_dir.join(format!("{file_name}.part"));
    let marker_path = target_dir.join(format!("{file_name}.part.url"));

    prepare_partial_download(url, &part_path, &marker_path)?;

    let client = BlockingClient::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()?;

    let mut last_error: Option<eyre::Error> = None;

    for attempt in 1..=MAX_DOWNLOAD_RETRIES {
        let existing_size = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        if attempt > 1 {
            info!("Retry attempt {attempt}/{MAX_DOWNLOAD_RETRIES} - resuming from {existing_size} bytes");
        } else if existing_size > 0 {
            info!("Resuming download from {existing_size} bytes");
        }

        match attempt_download(&client, url, &part_path) {
            Ok(total) => {
                std::fs::rename(&part_path, &final_path).wrap_err_with(|| {
                    format!(
                        "Failed to rename {} to {}",
                        part_path.display(),
                        final_path.display()
                    )
                })?;
                if let Err(error) = std::fs::remove_file(&marker_path) {
                    warn!(
                        marker = %marker_path.display(),
                        %error,
                        "Failed to remove partial download marker after promotion"
                    );
                }
                info!("Download complete: {}", final_path.display());
                return Ok((final_path, total));
            }
            Err(e) => {
                last_error = Some(e);
                if attempt < MAX_DOWNLOAD_RETRIES {
                    info!("Download failed, retrying in {RETRY_BACKOFF_SECS} seconds...");
                    std::thread::sleep(Duration::from_secs(RETRY_BACKOFF_SECS));
                }
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| eyre::eyre!("Download failed after {MAX_DOWNLOAD_RETRIES} attempts")))
}

/// Opens a `.tar.lz4` archive so its entries can be read.
fn open_archive(archive_path: &Path) -> Result<Archive<Decoder<std::fs::File>>> {
    let file = std::fs::File::open(archive_path)
        .wrap_err_with(|| format!("Failed to open archive {}", archive_path.display()))?;
    let decoder = Decoder::new(file)
        .wrap_err_with(|| format!("Failed to read lz4 archive {}", archive_path.display()))?;
    Ok(Archive::new(decoder))
}

/// Extracts all entries from a `.tar.lz4` archive directly into `dest_dir`.
/// Entry paths are written verbatim — no prefix stripping.
/// Aborts with an error on path traversal (absolute paths or `..` components).
fn extract_archive(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)
        .wrap_err_with(|| format!("Failed to create directory {}", dest_dir.display()))?;

    let read_failed = || format!("Failed to read archive {}", archive_path.display());
    let mut archive = open_archive(archive_path)?;

    for entry in archive.entries().wrap_err_with(read_failed)? {
        let mut entry = entry.wrap_err_with(read_failed)?;
        let entry_path = entry.path().wrap_err_with(read_failed)?.into_owned();

        if entry_path.as_os_str().is_empty() {
            continue;
        }

        // Reject symlinks: a symlink entry pointing outside dest_dir combined with a
        // subsequent regular-file entry through it bypasses the path checks below
        // (zip-slip via symlink).
        let entry_type = entry.header().entry_type();
        if entry_type == tar::EntryType::Symlink || entry_type == tar::EntryType::Link {
            return Err(eyre::eyre!(
                "Symlink entry rejected in archive (potential path traversal): {}",
                entry_path.display()
            ));
        }

        // Guard against path traversal: abort on ".." components or absolute paths.
        // An archive containing such entries is a strong indicator of tampering.
        if entry_path.is_absolute()
            || entry_path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(eyre::eyre!(
                "Path traversal detected in archive entry: {}",
                entry_path.display()
            ));
        }

        let dest_path = dest_dir.join(&entry_path);

        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)
                .wrap_err_with(|| format!("Failed to create directory {}", parent.display()))?;
        }

        entry
            .unpack(&dest_path)
            .wrap_err_with(|| format!("Failed to unpack archive {}", archive_path.display()))?;
    }

    info!("Extraction complete");
    Ok(())
}

/// Downloads the archive at `url` into `tmp_dir` and returns where it landed.
///
/// Creates `tmp_dir` itself, and when the download fails it leaves behind what it
/// managed to fetch as a `.part` file. A later request for the same snapshot
/// continues from there instead of transferring tens of gigabytes again.
///
/// That is why callers delete `tmp_dir` only once this has returned successfully. A
/// download failure is supposed to leave it alone; a failure while unpacking is
/// not, because a broken archive is not worth resuming.
fn download_archive(url: &str, tmp_dir: &Path) -> Result<PathBuf> {
    info!(url, "Downloading snapshot");
    let (archive_path, _total_size) = resumable_download(url, tmp_dir)?;
    Ok(archive_path)
}

fn extract_downloaded_archive(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    info!("Extracting snapshot");
    extract_archive(archive_path, dest_dir)
}

/// Whether `dir` already holds execution data restored from a manifest.
pub fn execution_snapshot_exists(dir: &Path) -> bool {
    dir.join("db/mdbx.dat").exists()
}

pub fn consensus_snapshot_exists(dir: &Path) -> bool {
    dir.join(CONSENSUS_STORE_ENTRY).exists()
}

/// The consensus store, and the only entry a consensus archive may hold.
const CONSENSUS_STORE_ENTRY: &str = "store.db";
/// Name of the marker file a restore leaves in a data directory to record which
/// snapshot it holds.
const SNAPSHOT_MARKER_FILE: &str = ".snapshot-url";
/// Directory inside the consensus home for archive downloads before extraction.
const SNAPSHOT_STAGING_DIR: &str = ".snapshot-tmp";
/// Subdirectory of [`SNAPSHOT_STAGING_DIR`] that holds the consensus archive.
/// Earlier versions of `arc-node-consensus download` left partial downloads
/// here, so renaming it would stop them from resuming.
const CONSENSUS_STAGING_DIR: &str = "consensus";

/// Writes the snapshot marker in `dir`, recording which snapshot it holds.
///
/// Call this only after a restore finishes, so the marker's presence marks the
/// snapshot complete for [`should_download`]. Stores the [`url_identity`] so a
/// re-signed URL still matches and no signature lands on disk.
pub fn write_snapshot_marker(dir: &Path, url: &str) -> Result<()> {
    let marker_path = dir.join(SNAPSHOT_MARKER_FILE);
    std::fs::write(&marker_path, url_identity(url))
        .wrap_err_with(|| format!("Failed to write snapshot marker {}", marker_path.display()))?;
    Ok(())
}

/// Removes the snapshot marker in `dir`, treating an absent marker as success.
///
/// Call this before a restore that writes into a directory it does not remove,
/// so a failure partway cannot leave a marker claiming the snapshot is complete.
pub fn remove_snapshot_marker(dir: &Path) -> Result<()> {
    match std::fs::remove_file(dir.join(SNAPSHOT_MARKER_FILE)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(eyre::eyre!(
            "failed to clear the snapshot marker in {}: {e}",
            dir.display()
        )),
    }
}

/// Whether the layer in `dir` needs restoring from `url`, or the run must stop.
///
/// The marker decides, not the directory contents:
///
/// - no data, or `force` — restore.
/// - marker names `url` — nothing to do.
/// - marker names another snapshot — restore. What is there is a snapshot this
///   tool wrote, so replacing it costs only the download.
/// - data with no marker — an error. It may be a node that synced from genesis
///   or a validator that has been signing since `arc-node-consensus init`, and
///   the tool cannot tell that from a restore that died before writing its
///   marker. Deleting either without being asked is worse than stopping, and
///   skipping would report success over what may be half a snapshot. `--force`
///   is how an operator says which it is.
///
/// `url` is compared as [`url_identity`], matching what
/// [`write_snapshot_marker`] stored.
pub fn should_download(
    layer: &str,
    dir: &Path,
    url: &str,
    exists: bool,
    force: bool,
) -> Result<bool> {
    if force || !exists {
        return Ok(true);
    }
    match std::fs::read_to_string(dir.join(SNAPSHOT_MARKER_FILE)) {
        Ok(saved) if saved.trim() == url_identity(url) => {
            info!(dir = %dir.display(), "{layer} data already exists and is up to date, skipping download");
            Ok(false)
        }
        Ok(_) => {
            info!(dir = %dir.display(), "Newer {layer} snapshot available, re-downloading");
            Ok(true)
        }
        Err(_) => eyre::bail!(
            "{} holds data in {} that no snapshot restore recorded; pass --force to replace it",
            layer,
            dir.display()
        ),
    }
}

/// Checks a staged consensus archive against the layout a restore may write.
///
/// Extraction writes each entry an archive names into a directory that survives
/// the restore, next to `config/priv_validator_key.json` and
/// `wal/consensus.wal`. Confining entries to the target directory, as
/// [`extract_archive`] does, is not enough here: the layout itself is the
/// contract, and only a single regular `store.db` satisfies it. Requiring that
/// entry to be present also separates a real snapshot from an empty archive,
/// which would otherwise be recorded as a complete restore that replaced
/// nothing.
///
/// The whole archive is read before the caller writes anything, so a rejected
/// archive leaves the consensus home and its marker as they were. The cost is
/// decompressing the archive twice.
///
/// Accepting only `store.db` subsumes [`extract_archive`]'s traversal and link
/// checks — an absolute path, a `..` component, a symlink or a hard link is
/// either not that name or not a regular file.
fn validate_consensus_archive(archive_path: &Path) -> Result<()> {
    let read_failed = || format!("Failed to read archive {}", archive_path.display());
    let mut archive = open_archive(archive_path)?;

    let mut seen_store = false;

    for entry in archive.entries().wrap_err_with(read_failed)? {
        let entry = entry.wrap_err_with(read_failed)?;
        let entry_type = entry.header().entry_type();

        // Archive-wide metadata: surfaced as an entry, unpacks to nothing. Per-entry
        // extended headers and GNU long names are folded into the entry they
        // describe, so only the global one reaches here.
        if entry_type == tar::EntryType::XGlobalHeader {
            continue;
        }

        // Entry paths are recorded verbatim, so a producer that archived the
        // directory rather than the file names entries `./store.db` and the walk
        // root `./`. Dropping the prefix leaves the root as the empty path.
        let entry_path: PathBuf = entry
            .path()
            .wrap_err_with(read_failed)?
            .components()
            .filter(|c| *c != std::path::Component::CurDir)
            .collect();

        if entry_path.as_os_str().is_empty() {
            continue;
        }

        // `EntryType` cannot be matched exhaustively, and an entry type this does
        // not name is refused below. A sparse file is a regular file the producer
        // recorded without its holes.
        let is_regular_file = matches!(
            entry_type,
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse
        );

        if !is_regular_file || entry_path != Path::new(CONSENSUS_STORE_ENTRY) {
            return Err(eyre::eyre!(
                "Unexpected entry in consensus archive, which holds only a regular {CONSENSUS_STORE_ENTRY}: {} ({entry_type:?})",
                entry_path.display()
            ));
        }

        if seen_store {
            return Err(eyre::eyre!(
                "Duplicate {CONSENSUS_STORE_ENTRY} entry in consensus archive"
            ));
        }
        seen_store = true;
    }

    if !seen_store {
        return Err(eyre::eyre!(
            "Consensus archive holds no {CONSENSUS_STORE_ENTRY} entry"
        ));
    }

    Ok(())
}

/// Unpacks a staged consensus archive over the store in `consensus_dir`.
///
/// The archive is checked against its layout before anything is written, so a
/// rejected archive leaves the consensus home as it was.
fn extract_consensus_store(archive_path: &Path, consensus_dir: &Path, url: &str) -> Result<()> {
    validate_consensus_archive(archive_path)?;
    write_consensus_store(archive_path, consensus_dir, url)
}

/// Writes an archive that already passed [`validate_consensus_archive`] into
/// `consensus_dir`, then writes the marker file that records which snapshot
/// the store holds.
///
/// Every consensus restore writes the store through this function. The
/// directory itself is never deleted, so the old marker stays unless this
/// function deletes it, which it does before extracting. If extraction then
/// fails partway, the directory holds a damaged `store.db` and no marker, and
/// the next run refuses to touch it without `--force`. Had the old marker
/// stayed, a later run for the snapshot it names would skip the download and
/// leave the node on the damaged store.
fn write_consensus_store(archive_path: &Path, consensus_dir: &Path, url: &str) -> Result<()> {
    remove_snapshot_marker(consensus_dir)?;
    extract_downloaded_archive(archive_path, consensus_dir)?;
    write_snapshot_marker(consensus_dir, url)
}

/// Downloads the consensus archive at `url` and unpacks it over the store.
///
/// Staging happens before anything is written, so a failed download changes
/// nothing at all.
fn replace_consensus_store(url: &str, consensus_dir: &Path, staging_dir: &Path) -> Result<()> {
    let archive_path = download_archive(url, staging_dir)?;
    let result = extract_consensus_store(&archive_path, consensus_dir, url);
    let _ = std::fs::remove_dir_all(staging_dir);
    result
}

/// Removes an entry without following directory symlinks.
fn remove_consensus_data(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .wrap_err_with(|| format!("Failed to read metadata for {}", path.display()))?;
    if metadata.file_type().is_dir() {
        std::fs::remove_dir_all(path)
            .wrap_err_with(|| format!("Failed to remove directory {}", path.display()))?;
    } else {
        std::fs::remove_file(path)
            .wrap_err_with(|| format!("Failed to remove file {}", path.display()))?;
    }
    Ok(())
}

/// Clears `dir` except for the one child at `kept`.
fn clear_consensus_dir_except(dir: &Path, kept: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        // Absent: nothing to clear.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("Failed to read metadata for {}", dir.display()))
        }
    };
    if metadata.file_type().is_symlink() {
        // A symlinked config/ or wal/ may point at a shared mount holding the
        // key or WAL. Do not traverse it (that deletes outside the home) or
        // delete it (that drops the key). Leave it untouched.
        return Ok(());
    }
    if !metadata.is_dir() {
        // A plain file where a directory was expected: remove it.
        return remove_consensus_data(dir);
    }

    let entries = std::fs::read_dir(dir)
        .wrap_err_with(|| format!("Failed to read directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry
            .wrap_err_with(|| format!("Failed to read entry in directory {}", dir.display()))?;
        if entry.path() != kept {
            remove_consensus_data(&entry.path())?;
        }
    }
    Ok(())
}

/// Deletes the consensus state a restore replaces: `store.db`, the snapshot
/// marker, the staging directory, and every entry under `config/` and `wal/`
/// except the validator key and the WAL. Other entries are left alone.
pub fn reset_consensus_home(consensus_dir: &Path) -> Result<()> {
    reset_consensus_home_with(consensus_dir, Staging::Delete)
}

/// What a consensus home reset does with the `.snapshot-tmp` staging directory.
#[derive(Clone, Copy, PartialEq)]
enum Staging {
    /// Keep it, because it holds the archive the restore is about to extract.
    Keep,
    /// Delete it with the rest of the home.
    Delete,
}

fn reset_consensus_home_with(consensus_dir: &Path, staging: Staging) -> Result<()> {
    remove_consensus_entry(&consensus_dir.join(CONSENSUS_STORE_ENTRY))?;
    remove_consensus_entry(&consensus_dir.join(SNAPSHOT_MARKER_FILE))?;
    if staging == Staging::Delete {
        remove_consensus_entry(&consensus_dir.join(SNAPSHOT_STAGING_DIR))?;
    }

    let config = consensus_dir.join("config");
    clear_consensus_dir_except(&config, &config.join("priv_validator_key.json"))?;
    let wal = consensus_dir.join("wal");
    clear_consensus_dir_except(&wal, &wal.join("consensus.wal"))
}

/// Removes `path` without following symlinks, treating an absent entry as success.
fn remove_consensus_entry(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => remove_consensus_data(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).wrap_err_with(|| format!("Failed to read metadata for {}", path.display()))
        }
    }
}

/// Restores a consensus store from a `.tar.lz4` archive, if [`should_download`]
/// says so.
///
/// The archive is staged in `<consensus home>/.snapshot-tmp`, on the volume the
/// operator gave to consensus. Staging next to the data directories would need
/// write access to their parent, and that parent is often owned by root when
/// execution and consensus are separate volumes mounted under it.
///
/// The archive is checked before consensus data is changed, so a failed
/// download or a rejected archive leaves existing data untouched. A failed
/// download keeps its partial file in the staging directory, and the next run
/// for the same snapshot resumes from it. When `force` is false, only
/// `store.db` and its marker are replaced, and the rest of the home is kept.
/// When `force` is true, the home is first reset with [`reset_consensus_home`],
/// keeping the staging directory so the downloaded archive survives, and then
/// the new store is extracted.
fn restore_consensus(url: &str, consensus_dir: &Path, force: bool) -> Result<()> {
    if !should_download(
        "Consensus layer",
        consensus_dir,
        url,
        consensus_snapshot_exists(consensus_dir),
        force,
    )? {
        return Ok(());
    }

    let tmp_dir = consensus_dir.join(SNAPSHOT_STAGING_DIR);
    let staging_dir = tmp_dir.join(CONSENSUS_STAGING_DIR);
    let result = if force {
        let archive_path = download_archive(url, &staging_dir)?;
        let result = validate_consensus_archive(&archive_path)
            .and_then(|()| reset_consensus_home_with(consensus_dir, Staging::Keep))
            .and_then(|()| write_consensus_store(&archive_path, consensus_dir, url));
        let _ = std::fs::remove_dir_all(&staging_dir);
        result
    } else {
        replace_consensus_store(url, consensus_dir, &staging_dir)
    };
    let _ = std::fs::remove_dir(tmp_dir);
    result
}

/// Async wrapper: runs the consensus restore on a blocking thread.
pub async fn stream_restore_consensus(
    url: String,
    consensus_dir: PathBuf,
    force: bool,
) -> Result<()> {
    task::spawn_blocking(move || restore_consensus(&url, &consensus_dir, force)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------------------

    /// Build an in-memory `.tar.lz4` archive containing the given `(path, content)` entries.
    fn build_tar_lz4(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
        let buf = Vec::new();
        let encoder = lz4::EncoderBuilder::new().build(buf)?;
        let mut builder = tar::Builder::new(encoder);
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, *content)?;
        }
        let (buf, result) = builder.into_inner()?.finish();
        result?;
        Ok(buf)
    }

    /// Build a `.tar.lz4` archive writing entry names and types verbatim.
    ///
    /// `Header::set_path` strips `.` components, so an entry named `./store.db` —
    /// what a producer that archived the directory rather than the file emits — is
    /// reachable only by writing the name into the header directly.
    fn build_tar_lz4_raw(entries: &[(&str, tar::EntryType, &[u8])]) -> Result<Vec<u8>> {
        let buf = Vec::new();
        let encoder = lz4::EncoderBuilder::new().build(buf)?;
        let mut builder = tar::Builder::new(encoder);
        for (name, entry_type, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*entry_type);
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            let gnu = header.as_gnu_mut().expect("gnu header");
            gnu.name[..name.len()].copy_from_slice(name.as_bytes());
            if *entry_type == tar::EntryType::GNUSparse {
                // Read back and reconciled against the sparse map, which is empty.
                gnu.set_real_size(0);
            }
            header.set_cksum();
            builder.append(&header, *content)?;
        }
        let (buf, result) = builder.into_inner()?.finish();
        result?;
        Ok(buf)
    }

    /// Write `data` to `<dir>/<name>` and return the path.
    fn write_file(dir: &std::path::Path, name: &str, data: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        path
    }

    fn seed_partial_download(
        target_dir: &Path,
        url: &str,
        data: &[u8],
    ) -> Result<(PathBuf, PathBuf)> {
        std::fs::create_dir_all(target_dir)?;
        let file_name = file_name_from_url(url);
        let part_path = target_dir.join(format!("{file_name}.part"));
        let marker_path = target_dir.join(format!("{file_name}.part.url"));
        std::fs::write(&part_path, data)?;
        std::fs::write(&marker_path, url_identity(url))?;
        Ok((part_path, marker_path))
    }

    async fn run_resumable_download(url: String, target_dir: PathBuf) -> Result<(PathBuf, u64)> {
        tokio::task::spawn_blocking(move || resumable_download(&url, &target_dir)).await?
    }

    async fn mount_full_download(server: &wiremock::MockServer, request_path: &str, body: &[u8]) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("GET"))
            .and(path(request_path))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.to_vec())
                    .append_header("Content-Length", body.len().to_string().as_str()),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    async fn request_range(server: &wiremock::MockServer) -> Result<Option<String>> {
        let requests = server
            .received_requests()
            .await
            .ok_or_else(|| eyre::eyre!("Request recording is disabled"))?;
        if requests.len() != 1 {
            return Err(eyre::eyre!(
                "Expected one request, received {}",
                requests.len()
            ));
        }
        requests[0]
            .headers
            .get("range")
            .map(|value| value.to_str().map(str::to_string).map_err(Into::into))
            .transpose()
    }

    #[test]
    fn resumable_download_names_the_target_directory_on_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("file");
        std::fs::write(&file, b"not a directory")?;
        let target = file.join("staging");

        let err = resumable_download("http://unreachable.invalid/x.tar.lz4", &target)
            .expect_err("directory creation below a file must fail");

        assert!(
            err.to_string().contains(&target.display().to_string()),
            "unexpected: {err}"
        );
        assert_eq!(
            err.root_cause()
                .downcast_ref::<io::Error>()
                .map(io::Error::kind),
            Some(io::ErrorKind::NotADirectory)
        );
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_resumes_the_same_url() -> Result<()> {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let url = format!("{}/snap/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        seed_partial_download(dir.path(), &url, b"prefix-")?;
        Mock::given(method("GET"))
            .and(path("/snap/consensus.tar.lz4"))
            .and(header("range", "bytes=7-"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(b"rest".to_vec())
                    .append_header("Content-Range", "bytes 7-10/11"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let (path, total) = run_resumable_download(url, dir.path().to_path_buf()).await?;

        assert_eq!(std::fs::read(path)?, b"prefix-rest");
        assert_eq!(total, 11);
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_rejects_mismatched_content_range_start() -> Result<()> {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let url = format!("{}/snap/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        let (part_path, _) = seed_partial_download(dir.path(), &url, b"prefix-")?;
        Mock::given(method("GET"))
            .and(path("/snap/consensus.tar.lz4"))
            .and(header("range", "bytes=7-"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(b"pref".to_vec())
                    .append_header("Content-Range", "bytes 0-3/11"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let download_part_path = part_path.clone();
        let result = tokio::task::spawn_blocking(move || {
            let client = BlockingClient::new();
            attempt_download(&client, &url, &download_part_path)
        })
        .await?;

        assert!(
            result.is_err(),
            "mismatched Content-Range should not append to the existing .part file"
        );
        assert!(
            !part_path.exists(),
            "a mismatched partial response should discard the stale .part file"
        );
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_recovers_from_mismatched_content_range_start() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let url = format!("{}/snap/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        let (part_path, marker_path) = seed_partial_download(dir.path(), &url, b"prefix-")?;

        Mock::given(method("GET"))
            .and(path("/snap/consensus.tar.lz4"))
            .respond_with(|request: &wiremock::Request| {
                if request.headers.contains_key("range") {
                    ResponseTemplate::new(206)
                        .set_body_bytes(b"pref".to_vec())
                        .append_header("Content-Range", "bytes 0-3/11")
                } else {
                    ResponseTemplate::new(200)
                        .set_body_bytes(b"prefix-rest".to_vec())
                        .append_header("Content-Length", "11")
                }
            })
            .mount(&server)
            .await;

        let (downloaded_path, total) =
            run_resumable_download(url, dir.path().to_path_buf()).await?;

        let requests = server
            .received_requests()
            .await
            .ok_or_else(|| eyre::eyre!("Request recording is disabled"))?;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0]
                .headers
                .get("range")
                .expect("first request should resume")
                .to_str()?,
            "bytes=7-"
        );
        assert!(!requests[1].headers.contains_key("range"));
        assert_eq!(std::fs::read(downloaded_path)?, b"prefix-rest");
        assert_eq!(total, 11);
        assert!(!part_path.exists());
        assert!(!marker_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_resumes_with_a_refreshed_signature() -> Result<()> {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let bare_url = format!("{}/snap/consensus.tar.lz4", server.uri());
        let old_url = format!("{bare_url}?X-Amz-Signature=old");
        let new_url = format!("{bare_url}?X-Amz-Signature=new");
        let dir = tempfile::tempdir()?;
        seed_partial_download(dir.path(), &old_url, b"prefix-")?;
        Mock::given(method("GET"))
            .and(path("/snap/consensus.tar.lz4"))
            .and(header("range", "bytes=7-"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(b"rest".to_vec())
                    .append_header("Content-Range", "bytes 7-10/11"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let (path, _) = run_resumable_download(new_url, dir.path().to_path_buf()).await?;

        assert_eq!(std::fs::read(path)?, b"prefix-rest");
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_discards_a_different_path_with_the_same_name() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        let old_url = format!("{}/block-a/consensus.tar.lz4", server.uri());
        let new_url = format!("{}/block-b/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        seed_partial_download(dir.path(), &old_url, b"block-a-prefix")?;
        mount_full_download(&server, "/block-b/consensus.tar.lz4", b"block-b-archive").await;

        let (path, _) = run_resumable_download(new_url, dir.path().to_path_buf()).await?;

        assert_eq!(request_range(&server).await?, None);
        assert_eq!(std::fs::read(path)?, b"block-b-archive");
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_discards_the_same_path_from_another_host() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        let path = "/block/consensus.tar.lz4";
        let old_url = format!("http://snapshot.example{path}");
        let new_url = format!("{}{path}", server.uri());
        let dir = tempfile::tempdir()?;
        seed_partial_download(dir.path(), &old_url, b"other-host")?;
        mount_full_download(&server, path, b"current-host").await;

        let (downloaded_path, _) =
            run_resumable_download(new_url, dir.path().to_path_buf()).await?;

        assert_eq!(request_range(&server).await?, None);
        assert_eq!(std::fs::read(downloaded_path)?, b"current-host");
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_discards_a_non_signature_query_change() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        let bare_url = format!("{}/consensus.tar.lz4", server.uri());
        let old_url = format!("{bare_url}?network=devnet");
        let new_url = format!("{bare_url}?network=testnet");
        let dir = tempfile::tempdir()?;
        seed_partial_download(dir.path(), &old_url, b"devnet")?;
        mount_full_download(&server, "/consensus.tar.lz4", b"testnet").await;

        let (path, _) = run_resumable_download(new_url, dir.path().to_path_buf()).await?;

        assert_eq!(request_range(&server).await?, None);
        assert_eq!(std::fs::read(path)?, b"testnet");
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_discards_a_part_without_a_marker() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        let url = format!("{}/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        let (_, marker_path) = seed_partial_download(dir.path(), &url, b"unowned")?;
        std::fs::remove_file(marker_path)?;
        mount_full_download(&server, "/consensus.tar.lz4", b"fresh").await;

        let (path, _) = run_resumable_download(url, dir.path().to_path_buf()).await?;

        assert_eq!(request_range(&server).await?, None);
        assert_eq!(std::fs::read(path)?, b"fresh");
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_discards_an_unreadable_or_mismatched_marker() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let url = format!("{}/consensus.tar.lz4", server.uri());
        Mock::given(method("GET"))
            .and(path("/consensus.tar.lz4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(b"fresh".to_vec())
                    .append_header("Content-Length", "5"),
            )
            .expect(2)
            .mount(&server)
            .await;

        for marker in [b"\xff".as_slice(), b"different identity".as_slice()] {
            let dir = tempfile::tempdir()?;
            let (_, marker_path) = seed_partial_download(dir.path(), &url, b"stale")?;
            std::fs::write(marker_path, marker)?;

            let (path, _) = run_resumable_download(url.clone(), dir.path().to_path_buf()).await?;

            assert_eq!(std::fs::read(path)?, b"fresh");
        }

        let requests = server
            .received_requests()
            .await
            .ok_or_else(|| eyre::eyre!("Request recording is disabled"))?;
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|request| request.headers.get("range").is_none()));
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_stops_when_the_marker_cannot_be_written() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/consensus.tar.lz4"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let url = format!("{}/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        let part_path = dir.path().join("consensus.tar.lz4.part");
        let marker_path = dir.path().join("consensus.tar.lz4.part.url");
        std::fs::write(&part_path, b"stale")?;
        std::fs::create_dir(&marker_path)?;

        let error = run_resumable_download(url, dir.path().to_path_buf())
            .await
            .expect_err("an unwritable marker must stop the download");

        assert!(error.to_string().contains("partial download marker"));
        assert!(!part_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_removes_the_marker_after_promotion() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        let url = format!("{}/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        mount_full_download(&server, "/consensus.tar.lz4", b"complete").await;

        let (path, _) = run_resumable_download(url, dir.path().to_path_buf()).await?;

        assert_eq!(std::fs::read(path)?, b"complete");
        assert!(!dir.path().join("consensus.tar.lz4.part").exists());
        assert!(!dir.path().join("consensus.tar.lz4.part.url").exists());
        Ok(())
    }

    #[tokio::test]
    async fn resumable_download_succeeds_when_the_marker_cannot_be_removed() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let url = format!("{}/consensus.tar.lz4", server.uri());
        let dir = tempfile::tempdir()?;
        let marker_path = dir.path().join("consensus.tar.lz4.part.url");
        let responder_marker = marker_path.clone();
        Mock::given(method("GET"))
            .and(path("/consensus.tar.lz4"))
            .respond_with(move |_request: &wiremock::Request| {
                std::fs::remove_file(&responder_marker)
                    .expect("the ownership marker must exist before the request");
                std::fs::create_dir(&responder_marker)
                    .expect("the marker path must become unremovable as a file");
                ResponseTemplate::new(200)
                    .set_body_bytes(b"complete".to_vec())
                    .append_header("Content-Length", "8")
            })
            .expect(1)
            .mount(&server)
            .await;

        let (downloaded_path, total) =
            run_resumable_download(url, dir.path().to_path_buf()).await?;

        assert_eq!(std::fs::read(downloaded_path)?, b"complete");
        assert_eq!(total, 8);
        assert!(marker_path.is_dir());
        Ok(())
    }

    // ---------------------------------------------------------------------------
    // Chain
    // ---------------------------------------------------------------------------

    #[test]
    fn chain_display() {
        assert_eq!(Chain::Testnet.to_string(), "testnet");
        assert_eq!(Chain::Devnet.to_string(), "devnet");
        assert_eq!(Chain::Mainnet.to_string(), "mainnet");
    }

    #[test]
    fn arc_chain_arg_matches_the_clap_value_name() {
        // `arc_chain_arg` restates the #[value(name = ...)] strings, so nothing
        // but this keeps the two in step. Iterating value_variants() covers a
        // new chain automatically.
        use clap::ValueEnum;

        for chain in Chain::value_variants() {
            let value = chain.to_possible_value().unwrap();
            assert_eq!(chain.arc_chain_arg(), value.get_name());
            // The two renderings are deliberately different: Display is the
            // snapshot API's network name, arc_chain_arg is reth's.
            assert_ne!(chain.arc_chain_arg(), chain.to_string());
        }
    }

    #[test]
    fn parse_snapshot_url_accepts_manifest_links() {
        for (input, expected_server_url) in [
            ("https://repo.example/api/download/x/manifest.json", Some("https://repo.example/api")),
            ("https://repo.example/snapshots/api/download/x/manifest.json", Some("https://repo.example/snapshots/api")),
            ("https://repo.example/download/x/manifest.json", Some("https://repo.example")),
            ("https://repo.example/api/download/x/manifest.json?X-Amz-Date=now&X-Amz-Signature=dead", Some("https://repo.example/api")),
            ("https://repo.example/api/download/x/manifest.json#part", Some("https://repo.example/api")),
            ("https://bucket.example/snapshots/x/manifest.json", None),
            ("file:///tmp/manifest.json", None),
        ] {
            match parse_snapshot_url(input).unwrap() {
                SnapshotUrl::Manifest { url, server_url } => {
                    assert_eq!(url, input);
                    assert_eq!(server_url.as_deref(), expected_server_url);
                }
                SnapshotUrl::Server { .. } => {
                    panic!("{input} was parsed as a server link");
                }
            }
        }
    }

    #[test]
    fn parse_snapshot_url_accepts_server_links() {
        for (input, expected_url) in [
            ("https://repo.example/api", "https://repo.example/api"),
            ("https://repo.example/api/", "https://repo.example/api"),
            (
                "https://repo.example/snapshots/api",
                "https://repo.example/snapshots/api",
            ),
            (
                "http://repo.example:8080/api",
                "http://repo.example:8080/api",
            ),
        ] {
            match parse_snapshot_url(input).unwrap() {
                SnapshotUrl::Server { url } => assert_eq!(url, expected_url),
                SnapshotUrl::Manifest { .. } => {
                    panic!("{input} was parsed as a manifest link");
                }
            }
        }
    }

    #[test]
    fn parse_snapshot_url_rejects_other_values() {
        // These values are not URLs.
        let expected = "not a URL; give a snapshot server link such as https://snapshots.arc.network/api, or a manifest link ending in /manifest.json";
        for input in ["/tmp/manifest.json", "repo.example/api"] {
            assert_eq!(parse_snapshot_url(input).unwrap_err(), expected);
        }

        // These links point at another file.
        let expected = "the link points at a file that is not manifest.json; give a manifest link ending in /manifest.json, or a snapshot server link such as https://snapshots.arc.network/api";
        for input in [
            "https://repo.example/api/download/x/consensus.tar.lz4",
            "https://repo.example/api/download/x/SHA256SUMS.sig",
        ] {
            assert_eq!(parse_snapshot_url(input).unwrap_err(), expected);
        }

        // These values cannot be snapshot server links.
        let expected = "a snapshot server link must use http or https and have no query string or fragment, such as https://snapshots.arc.network/api";
        for input in [
            "https://repo.example/api?network=testnet",
            "https://repo.example/api#part",
            "s3://bucket.example/api",
            "file:///api",
        ] {
            assert_eq!(parse_snapshot_url(input).unwrap_err(), expected);
        }
    }

    /// Builds a testnet source request for resolver tests.
    fn source_request(
        profile: ElProfile,
        snapshot_url: Option<SnapshotUrl>,
    ) -> SnapshotSourceRequest {
        SnapshotSourceRequest {
            chain: Chain::Testnet,
            profile,
            snapshot_url,
        }
    }

    #[tokio::test]
    async fn resolve_snapshot_sources_prefers_manifest() {
        let (uri, result) = resolve_listing(&[v2_snapshot_entry("testnet", "archive", 200)]).await;

        let sources = result.unwrap();
        assert_eq!(
            sources.manifest_url,
            format!("{uri}/download/testnet/storage-v2/archive/200/execution/manifest.json")
        );
        assert_eq!(
            sources.consensus_url,
            Some(format!(
                "{uri}/download/testnet/storage-v2/archive/200/consensus.tar.lz4"
            ))
        );
        assert!(!sources.manifest_url.contains('?'));
        assert!(!sources.consensus_url.unwrap().contains('?'));
    }

    #[tokio::test]
    async fn resolve_snapshot_sources_selects_the_highest_complete_v2_block() {
        let (uri, result) = resolve_listing(&[
            v2_snapshot_entry("testnet", "archive", 100),
            v2_snapshot_entry("testnet", "archive", 300),
            v2_snapshot_entry("testnet", "archive", 200),
        ])
        .await;

        let sources = result.unwrap();
        assert_eq!(
            sources.manifest_url,
            format!("{uri}/download/testnet/storage-v2/archive/300/execution/manifest.json")
        );
        assert!(sources.consensus_url.unwrap().contains("/archive/300/"));
    }

    #[tokio::test]
    async fn pruning_profiles_select_the_greatest_block_without_consensus() {
        for profile in [ElProfile::Minimal, ElProfile::Full] {
            let entries = [
                v2_snapshot_entry("testnet", "archive", 100),
                v2_snapshot_entry("testnet", "pruned", 300),
                v2_snapshot_entry("testnet", "archive", 200),
            ];
            let (uri, result) = resolve_profile_listing(&entries, profile).await;
            let sources = result.unwrap();
            assert!(sources.manifest_url.contains("/pruned/300/"));
            assert_eq!(sources.consensus_url, None);
            assert!(sources.manifest_url.starts_with(&uri));
        }
    }

    #[tokio::test]
    async fn explicit_pruning_profiles_make_no_listing_request() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for profile in [ElProfile::Minimal, ElProfile::Full] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/snapshots"))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(&server)
                .await;
            let manifest_url = format!("{}/api/download/explicit/manifest.json", server.uri());
            let snapshot_url = parse_snapshot_url(&manifest_url).unwrap();
            let request = source_request(profile, Some(snapshot_url));
            let sources = resolve_snapshot_sources_from(request, "file:///unused/api")
                .await
                .unwrap();
            assert_eq!(sources.manifest_url, manifest_url);
            assert_eq!(sources.consensus_url, None);
        }
    }

    #[tokio::test]
    async fn explicit_archive_matches_the_listed_manifest_identity() {
        let entries = [v2_snapshot_entry("testnet", "archive", 200)];
        let bare = "$BASE/download/testnet/storage-v2/archive/200/execution/manifest.json";
        for query in [
            "X-Amz-Date=now&X-Amz-Signature=dead",
            "X-Amz-Signature=dead&X-Amz-Date=now",
        ] {
            let signed = format!("{bare}?{query}");
            let (uri, result) =
                resolve_profile_listing_with_url(&entries, ElProfile::Archive, signed).await;
            let sources = result.unwrap();
            assert_eq!(sources.manifest_url, bare.replace("$BASE", &uri));
            assert!(sources.consensus_url.unwrap().contains("/archive/200/"));
        }
    }

    #[tokio::test]
    async fn explicit_archive_needs_a_download_link() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/snapshots"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let snapshot_url =
            parse_snapshot_url("https://bucket.example/snapshots/x/manifest.json").unwrap();
        let request = source_request(ElProfile::Archive, Some(snapshot_url));
        let default_api = format!("{}/api", server.uri());

        let error = resolve_snapshot_sources_from(request, &default_api)
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            "an archive restore needs a manifest link of the form <server>/download/.../manifest.json, so the tool can find the server's list of snapshots"
        );
    }

    #[tokio::test]
    async fn explicit_server_uses_its_list() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let entries = [v2_snapshot_entry("testnet", "archive", 200)];
        Mock::given(method("GET"))
            .and(path("/snapshots/api/snapshots"))
            .respond_with(ResponseTemplate::new(200).set_body_string(snapshot_listing(&entries)))
            .expect(1)
            .mount(&server)
            .await;
        let server_url = format!("{}/snapshots/api", server.uri());
        let snapshot_url = parse_snapshot_url(&server_url).unwrap();
        let request = source_request(ElProfile::Archive, Some(snapshot_url));

        let sources = resolve_snapshot_sources_from(request, "file:///unused/api")
            .await
            .unwrap();

        assert_eq!(
            sources.manifest_url,
            format!("{server_url}/download/testnet/storage-v2/archive/200/execution/manifest.json")
        );
        assert_eq!(
            sources.consensus_url,
            Some(format!(
                "{server_url}/download/testnet/storage-v2/archive/200/consensus.tar.lz4"
            ))
        );
    }

    #[tokio::test]
    async fn an_unreachable_server_names_its_link_and_list() {
        let snapshot_url = parse_snapshot_url("http://127.0.0.1:1/api").unwrap();
        let request = source_request(ElProfile::Minimal, Some(snapshot_url));

        let error = resolve_snapshot_sources_from(request, "file:///unused/api")
            .await
            .unwrap_err();
        let error_chain = format!("{error:#}");

        assert!(
            error_chain.contains("could not read the Arc snapshot list for http://127.0.0.1:1/api at http://127.0.0.1:1/api/snapshots?network=testnet"),
            "unexpected error: {error_chain}"
        );
    }

    #[tokio::test]
    async fn explicit_archive_absent_from_listing_names_link_chain_and_server() {
        let entries = [v2_snapshot_entry("testnet", "archive", 200)];
        let link = "$BASE/download/testnet/storage-v2/archive/999/execution/manifest.json";
        let (base, result) =
            resolve_profile_listing_with_url(&entries, ElProfile::Archive, link.to_string()).await;
        let error = result.unwrap_err().to_string();
        let expected_link = link.replace("$BASE", &base);
        assert_eq!(
            error,
            format!(
                "the manifest {expected_link} is not in the testnet list of \
                 snapshots at {base}; an archive restore needs a manifest from \
                 that list to find its consensus snapshot"
            )
        );
    }

    #[tokio::test]
    async fn both_resolvers_select_from_the_same_v2_entry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let entries = [
            v2_snapshot_entry("testnet", "archive", 100),
            v2_snapshot_entry("testnet", "archive", 200),
        ];
        Mock::given(method("GET"))
            .and(path("/snapshots"))
            .respond_with(ResponseTemplate::new(200).set_body_string(snapshot_listing(&entries)))
            .expect(2)
            .mount(&server)
            .await;

        let request = source_request(ElProfile::Archive, None);
        let sources = resolve_snapshot_sources_from(request, &server.uri())
            .await
            .unwrap();
        let standalone = fetch_latest_consensus_url_from(Chain::Testnet, &server.uri())
            .await
            .unwrap();

        assert_eq!(sources.consensus_url, Some(standalone.clone()));
        assert!(standalone.contains("/archive/200/"));
    }

    #[tokio::test]
    async fn an_entry_without_consensus_fails_the_listing() {
        // Publication is atomic, so a well-formed entry always carries consensus.
        // An absent or null field is malformed and must fail the whole listing
        // rather than be silently skipped.
        let mut absent = v2_snapshot_entry("testnet", "archive", 300);
        absent.as_object_mut().unwrap().remove("consensus");
        assert!(resolve_listing(&[absent]).await.1.is_err());

        let mut null = v2_snapshot_entry("testnet", "archive", 300);
        null["consensus"] = serde_json::Value::Null;
        assert!(resolve_listing(&[null]).await.1.is_err());
    }

    #[tokio::test]
    async fn resolve_snapshot_sources_ignores_another_network() {
        let (_uri, result) = resolve_listing(&[
            v2_snapshot_entry("devnet", "archive", 999),
            v2_snapshot_entry("testnet", "archive", 200),
        ])
        .await;

        let sources = result.unwrap();
        let consensus_url = sources.consensus_url.unwrap();
        assert!(consensus_url.contains("/testnet/"));
        assert!(!consensus_url.contains("/devnet/"));
    }

    #[tokio::test]
    async fn legacy_snapshot_contents_do_not_affect_v2_selection() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = serde_json::json!({
            "snapshots": [
                "arbitrary",
                { "blockNumber": 999999, "key": "testnet/v1.tar.lz4" }
            ],
            "v2Snapshots": [v2_snapshot_entry("testnet", "archive", 200)],
        });
        Mock::given(method("GET"))
            .and(path("/snapshots"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;

        let request = source_request(ElProfile::Archive, None);
        let sources = resolve_snapshot_sources_from(request, &server.uri())
            .await
            .unwrap();

        assert!(sources.consensus_url.unwrap().contains("/archive/200/"));
    }

    #[tokio::test]
    async fn an_empty_v2_listing_reports_the_storage_v2_error() {
        let (_uri, result) = resolve_listing(&[]).await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("testnet"), "unexpected: {error}");
        assert!(error.contains("archive profile"), "unexpected: {error}");
    }

    #[tokio::test]
    async fn an_empty_v2_listing_names_the_server_link() {
        let (base, result) =
            resolve_profile_listing_with_url(&[], ElProfile::Archive, "$BASE".to_string()).await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains(&base), "unexpected: {error}");
    }

    #[tokio::test]
    async fn an_absent_v2_listing_reports_the_serde_field_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/snapshots"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "snapshots": [] })),
            )
            .mount(&server)
            .await;

        let request = source_request(ElProfile::Archive, None);
        let error = resolve_snapshot_sources_from(request, &server.uri())
            .await
            .unwrap_err();
        let error_chain = format!("{error:#}");

        assert!(
            error_chain.contains("missing field `v2Snapshots`"),
            "unexpected: {error_chain}"
        );
        assert!(
            error_chain.contains("could not read the Arc snapshot list for "),
            "unexpected: {error_chain}"
        );
    }

    #[tokio::test]
    async fn v2_retention_values_compete_on_block_number_alone() {
        let (_uri, result) = resolve_listing(&[
            v2_snapshot_entry("testnet", "archive", 200),
            v2_snapshot_entry("testnet", "pruned", 300),
        ])
        .await;

        let sources = result.unwrap();
        assert!(sources.manifest_url.contains("/pruned/300/"));
        assert!(sources.consensus_url.unwrap().contains("/pruned/300/"));
    }

    /// Serves `entries` as a v2 listing and resolves sources from it.
    async fn resolve_listing(entries: &[serde_json::Value]) -> (String, Result<SnapshotSources>) {
        resolve_profile_listing(entries, ElProfile::Archive).await
    }

    async fn resolve_profile_listing(
        entries: &[serde_json::Value],
        profile: ElProfile,
    ) -> (String, Result<SnapshotSources>) {
        resolve_profile_listing_inner(entries, profile, None).await
    }

    /// Serves a listing and resolves it with an explicit link.
    async fn resolve_profile_listing_with_url(
        entries: &[serde_json::Value],
        profile: ElProfile,
        snapshot_url: String,
    ) -> (String, Result<SnapshotSources>) {
        resolve_profile_listing_inner(entries, profile, Some(snapshot_url)).await
    }

    /// Serves a listing and resolves it with an optional explicit link.
    async fn resolve_profile_listing_inner(
        entries: &[serde_json::Value],
        profile: ElProfile,
        snapshot_url: Option<String>,
    ) -> (String, Result<SnapshotSources>) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/snapshots"))
            .respond_with(ResponseTemplate::new(200).set_body_string(snapshot_listing(entries)))
            .mount(&server)
            .await;

        let uri = format!("{}/api", server.uri());
        let snapshot_url = snapshot_url.map(|url| {
            let url = url.replace("$BASE", &uri);
            parse_snapshot_url(&url).unwrap()
        });
        let default_api = if snapshot_url.is_some() {
            "file:///unused/api"
        } else {
            uri.as_str()
        };
        let request = source_request(profile, snapshot_url);
        let result = resolve_snapshot_sources_from(request, default_api).await;
        (uri, result)
    }

    #[test]
    fn chain_default_execution_path_ends_with_arc_execution() {
        // BaseDirs resolves on any OS with a home dir; in CI HOME is always set.
        if let Some(p) = Chain::default_execution_path() {
            assert!(p.ends_with(".arc/execution"));
        }
    }

    #[test]
    fn chain_default_consensus_path_ends_with_arc_consensus() {
        if let Some(p) = Chain::default_consensus_path() {
            assert!(p.ends_with(".arc/consensus"));
        }
    }

    // ---------------------------------------------------------------------------
    // DownloadProgress helpers
    // ---------------------------------------------------------------------------

    #[test]
    fn format_size_bytes() {
        assert_eq!(DownloadProgress::format_size(0), "0.00 B");
        assert_eq!(DownloadProgress::format_size(512), "512.00 B");
    }

    #[test]
    fn format_size_kilobytes() {
        assert_eq!(DownloadProgress::format_size(1024), "1.00 KB");
        assert_eq!(DownloadProgress::format_size(2048), "2.00 KB");
    }

    #[test]
    fn format_size_megabytes() {
        assert_eq!(DownloadProgress::format_size(1024 * 1024), "1.00 MB");
    }

    #[test]
    fn format_size_gigabytes() {
        assert_eq!(DownloadProgress::format_size(1024 * 1024 * 1024), "1.00 GB");
    }

    #[test]
    fn format_duration_seconds() {
        assert_eq!(
            DownloadProgress::format_duration(Duration::from_secs(45)),
            "45s"
        );
    }

    #[test]
    fn format_duration_minutes() {
        assert_eq!(
            DownloadProgress::format_duration(Duration::from_secs(90)),
            "1m 30s"
        );
    }

    #[test]
    fn format_duration_hours() {
        assert_eq!(
            DownloadProgress::format_duration(Duration::from_secs(3660)),
            "1h 1m"
        );
    }

    #[test]
    fn progress_update_zero_total_size_is_noop() {
        let mut p = DownloadProgress::new(0);
        // Should not divide-by-zero or panic
        assert!(p.update(100).is_ok());
    }

    // ---------------------------------------------------------------------------
    // extract_archive
    // ---------------------------------------------------------------------------

    #[test]
    fn extract_archive_bare_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data = build_tar_lz4(&[("db/mdbx.dat", b"mdbx-data"), ("store.db", b"store-data")])?;
        let archive_path = write_file(dir.path(), "test.tar.lz4", &data);
        let dest = dir.path().join("dest");

        extract_archive(&archive_path, &dest)?;

        assert!(dest.join("db/mdbx.dat").exists());
        assert!(dest.join("store.db").exists());
        Ok(())
    }

    #[test]
    fn extract_archive_creates_dest_dir_if_missing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data = build_tar_lz4(&[("hello.txt", b"hi")])?;
        let archive_path = write_file(dir.path(), "a.tar.lz4", &data);
        let dest = dir.path().join("new/nested/dest");

        extract_archive(&archive_path, &dest)?;

        assert!(dest.join("hello.txt").exists());
        Ok(())
    }

    #[test]
    fn extract_archive_preserves_file_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let content = b"exact content check";
        let data = build_tar_lz4(&[("file.txt", content)])?;
        let archive_path = write_file(dir.path(), "a.tar.lz4", &data);
        let dest = dir.path().join("dest");

        extract_archive(&archive_path, &dest)?;

        assert_eq!(std::fs::read(dest.join("file.txt"))?, content);
        Ok(())
    }

    #[test]
    fn extract_archive_rejects_absolute_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("dest");

        // Craft absolute path directly in the GNU header name field to bypass tar crate checks.
        let buf = Vec::new();
        let encoder = lz4::EncoderBuilder::new().build(buf)?;
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o644);
        let name_bytes = b"/etc/crontab\0";
        header.as_gnu_mut().unwrap().name[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_cksum();
        builder.append(&header, b"evil".as_ref())?;
        let (buf, result) = builder.into_inner()?.finish();
        result?;
        let archive_path = write_file(dir.path(), "evil.tar.lz4", &buf);

        let err = extract_archive(&archive_path, &dest).unwrap_err();
        assert!(err.to_string().contains("Path traversal"));
        Ok(())
    }

    #[test]
    fn extract_archive_rejects_symlink() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("dest");

        let buf = Vec::new();
        let encoder = lz4::EncoderBuilder::new().build(buf)?;
        let mut builder = tar::Builder::new(encoder);

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        // link name (target of symlink)
        header.as_gnu_mut().unwrap().linkname[..b"/etc\0".len()].copy_from_slice(b"/etc\0");
        let name_bytes = b"db/link\0";
        header.as_gnu_mut().unwrap().name[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_cksum();
        builder.append(&header, b"".as_ref())?;
        let (buf, result) = builder.into_inner()?.finish();
        result?;
        let archive_path = write_file(dir.path(), "symlink.tar.lz4", &buf);

        let err = extract_archive(&archive_path, &dest).unwrap_err();
        assert!(err.to_string().contains("Symlink entry rejected"));
        Ok(())
    }

    // ---------------------------------------------------------------------------
    // validate_consensus_archive
    // ---------------------------------------------------------------------------

    /// Stage `entries` as an archive and return what the layout check made of it.
    fn validate_archive(dir: &std::path::Path, body: &[u8]) -> Result<()> {
        validate_consensus_archive(&write_file(dir, "cl.tar.lz4", body))
    }

    #[test]
    fn validate_consensus_archive_accepts_a_lone_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        validate_archive(dir.path(), &build_tar_lz4(&[("store.db", b"data")])?)
    }

    #[test]
    fn validate_consensus_archive_accepts_a_producer_that_archived_the_directory() -> Result<()> {
        // `tar -C home -cf - .` records the walk root and prefixes every member.
        let dir = tempfile::tempdir()?;
        let body = build_tar_lz4_raw(&[
            ("./", tar::EntryType::Directory, b""),
            ("./store.db", tar::EntryType::Regular, b"data"),
        ])?;
        validate_archive(dir.path(), &body)
    }

    #[test]
    fn validate_consensus_archive_accepts_a_pax_global_header() -> Result<()> {
        // GNU tar emits it as an entry, and it unpacks to nothing.
        let dir = tempfile::tempdir()?;
        let body = build_tar_lz4_raw(&[
            ("pax_global_header", tar::EntryType::XGlobalHeader, b""),
            ("store.db", tar::EntryType::Regular, b"data"),
        ])?;
        validate_archive(dir.path(), &body)
    }

    #[test]
    fn validate_consensus_archive_accepts_a_sparse_store() -> Result<()> {
        // A store recorded without its holes is still a regular file.
        let dir = tempfile::tempdir()?;
        let body = build_tar_lz4_raw(&[("store.db", tar::EntryType::GNUSparse, b"")])?;
        validate_archive(dir.path(), &body)
    }

    #[test]
    fn validate_consensus_archive_refuses_an_unexpected_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for entry in [
            "config/priv_validator_key.json",
            "wal/consensus.wal",
            SNAPSHOT_MARKER_FILE,
            "nested/store.db",
            "store.db.bak",
        ] {
            let body = build_tar_lz4(&[("store.db", b"data"), (entry, b"extra")])?;
            let err = validate_archive(dir.path(), &body)
                .expect_err("an entry beyond the store must be refused");
            assert!(
                err.to_string()
                    .contains("Unexpected entry in consensus archive"),
                "{entry}: unexpected: {err}"
            );
        }
        Ok(())
    }

    #[test]
    fn validate_consensus_archive_refuses_a_store_that_is_not_a_regular_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for entry_type in [
            tar::EntryType::Directory,
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Fifo,
        ] {
            let body = build_tar_lz4_raw(&[("store.db", entry_type, b"")])?;
            let err = validate_archive(dir.path(), &body)
                .expect_err("the store must arrive as a regular file");
            assert!(
                err.to_string()
                    .contains("Unexpected entry in consensus archive"),
                "{entry_type:?}: unexpected: {err}"
            );
        }
        Ok(())
    }

    #[test]
    fn validate_consensus_archive_refuses_a_duplicate_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let body = build_tar_lz4(&[("store.db", b"first"), ("store.db", b"second")])?;
        let err =
            validate_archive(dir.path(), &body).expect_err("a second store entry must be refused");
        assert!(
            err.to_string().contains("Duplicate store.db entry"),
            "unexpected: {err}"
        );
        Ok(())
    }

    #[test]
    fn validate_consensus_archive_refuses_an_archive_without_a_store() -> Result<()> {
        // Extraction would succeed and the marker would then record a complete
        // restore of a store the archive never carried.
        let dir = tempfile::tempdir()?;
        let err = validate_archive(dir.path(), &build_tar_lz4(&[])?)
            .expect_err("an archive with no store must be refused");
        assert!(
            err.to_string().contains("holds no store.db entry"),
            "unexpected: {err}"
        );
        Ok(())
    }

    // ---------------------------------------------------------------------------
    // replace_consensus_store via local HTTP server (wiremock)
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn replace_consensus_store_fetches_and_extracts() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let data = build_tar_lz4(&[("store.db", b"consensus-data")])?;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/snapshot.tar.lz4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(data.clone())
                    .append_header("Content-Length", data.len().to_string().as_str()),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("dest");
        let tmp = dir.path().join("tmp");
        let url = format!("{}/snapshot.tar.lz4", server.uri());

        tokio::task::spawn_blocking(move || replace_consensus_store(&url, &dest, &tmp)).await??;

        assert!(dir.path().join("dest/store.db").exists());
        assert!(dir.path().join("dest").join(SNAPSHOT_MARKER_FILE).exists());
        // tmp dir should be cleaned up
        assert!(!dir.path().join("tmp").exists());
        Ok(())
    }

    // ---------------------------------------------------------------------------
    // restore_consensus
    // ---------------------------------------------------------------------------

    /// Serves `body` at `route` and returns its URL.
    async fn serve_archive_bytes(
        server: &wiremock::MockServer,
        route: &str,
        body: Vec<u8>,
    ) -> String {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.clone())
                    .append_header("Content-Length", body.len().to_string().as_str()),
            )
            .mount(server)
            .await;
        format!("{}{route}", server.uri())
    }

    /// Serves one `.tar.lz4` archive containing `store.db` and returns its URL.
    async fn serve_consensus_archive(server: &wiremock::MockServer) -> Result<String> {
        let data = build_tar_lz4(&[("store.db", b"fresh-consensus-data")])?;
        Ok(serve_archive_bytes(server, "/cl.tar.lz4", data).await)
    }

    #[tokio::test]
    async fn restore_consensus_skips_when_the_marker_matches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let consensus = dir.path().join("consensus");
        std::fs::create_dir_all(&consensus)?;
        std::fs::write(consensus.join("store.db"), b"existing")?;
        write_snapshot_marker(&consensus, "http://unreachable.invalid/cl.tar.lz4")?;

        // No mock server: reaching the network would fail the test.
        restore_consensus("http://unreachable.invalid/cl.tar.lz4", &consensus, false)?;

        assert_eq!(std::fs::read(consensus.join("store.db"))?, b"existing");
        Ok(())
    }

    #[tokio::test]
    async fn restore_consensus_keeps_the_malachite_home_under_force() -> Result<()> {
        // The consensus directory is the malachite home. --force replaces the
        // store, but deleting the directory would take the validator's private
        // key and the consensus WAL with it — see `restore_consensus`.
        let server = wiremock::MockServer::start().await;
        let url = serve_consensus_archive(&server).await?;

        let dir = tempfile::tempdir()?;
        let consensus = dir.path().join("consensus");
        std::fs::create_dir_all(consensus.join("config"))?;
        std::fs::create_dir_all(consensus.join("wal"))?;
        std::fs::write(consensus.join("store.db"), b"stale")?;
        std::fs::write(
            consensus.join("config/priv_validator_key.json"),
            b"validator-key",
        )?;
        std::fs::write(consensus.join("wal/consensus.wal"), b"wal-entries")?;
        let (consensus_arg, url_arg) = (consensus.clone(), url.clone());
        tokio::task::spawn_blocking(move || restore_consensus(&url_arg, &consensus_arg, true))
            .await??;

        // The store is replaced...
        assert_eq!(
            std::fs::read(consensus.join("store.db"))?,
            b"fresh-consensus-data"
        );
        assert_eq!(
            std::fs::read_to_string(consensus.join(SNAPSHOT_MARKER_FILE))?,
            url
        );
        // ...and the node's identity survives.
        assert_eq!(
            std::fs::read(consensus.join("config/priv_validator_key.json"))?,
            b"validator-key"
        );
        // So does the WAL. Malachite wipes it when its height does not match the
        // one the restored node starts at, and replays it when it does — and that
        // replay is what makes the node re-cast the vote it cast before.
        assert_eq!(
            std::fs::read(consensus.join("wal/consensus.wal"))?,
            b"wal-entries"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restore_consensus_refuses_an_archive_naming_a_home_file() -> Result<()> {
        // The consensus home survives the restore, so any entry beyond `store.db`
        // is written into it. Each of these names a file the restore must leave
        // alone: the node's identity, the WAL it replays, and the marker that
        // records which snapshot the store holds.
        for (entry, route) in [
            ("config/priv_validator_key.json", "/key.tar.lz4"),
            ("wal/consensus.wal", "/wal.tar.lz4"),
            (SNAPSHOT_MARKER_FILE, "/marker.tar.lz4"),
        ] {
            let server = wiremock::MockServer::start().await;
            let data = build_tar_lz4(&[
                ("store.db", b"fresh-consensus-data"),
                (entry, b"replacement"),
            ])?;
            let url = serve_archive_bytes(&server, route, data).await;

            let dir = tempfile::tempdir()?;
            let consensus = dir.path().join("consensus");
            std::fs::create_dir_all(consensus.join("config"))?;
            std::fs::create_dir_all(consensus.join("wal"))?;
            std::fs::write(consensus.join("store.db"), b"stale")?;
            std::fs::write(
                consensus.join("config/priv_validator_key.json"),
                b"validator-key",
            )?;
            std::fs::write(consensus.join("wal/consensus.wal"), b"wal-entries")?;
            write_snapshot_marker(&consensus, "http://previous.invalid/cl.tar.lz4")?;

            let consensus_arg = consensus.clone();
            let err =
                tokio::task::spawn_blocking(move || restore_consensus(&url, &consensus_arg, true))
                    .await?
                    .expect_err("an archive naming a consensus home file must be refused");
            assert!(
                err.to_string()
                    .contains("Unexpected entry in consensus archive"),
                "{entry}: unexpected: {err}"
            );

            // Refused before extraction, so the home is untouched: the store
            // still holds what it did, and the marker still names the snapshot
            // that is actually there.
            assert_eq!(
                std::fs::read(consensus.join("config/priv_validator_key.json"))?,
                b"validator-key",
                "{entry}: the validator key was replaced"
            );
            assert_eq!(
                std::fs::read(consensus.join("wal/consensus.wal"))?,
                b"wal-entries",
                "{entry}: the WAL was replaced"
            );
            assert_eq!(
                std::fs::read(consensus.join("store.db"))?,
                b"stale",
                "{entry}: the store was replaced"
            );
            assert_eq!(
                std::fs::read_to_string(consensus.join(SNAPSHOT_MARKER_FILE))?,
                "http://previous.invalid/cl.tar.lz4",
                "{entry}: the marker was rewritten"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn forced_restore_keeps_in_home_staging_on_volume() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        let url = serve_consensus_archive(&server).await?;
        let root = tempfile::tempdir()?;
        let consensus = root.path().join("consensus");
        std::fs::create_dir_all(&consensus)?;
        std::fs::write(consensus.join("store.db"), b"old")?;
        let sentinel = root
            .path()
            .join(".snapshot-tmp")
            .join("consensus")
            .join("sentinel");
        std::fs::create_dir_all(sentinel.parent().unwrap())?;
        std::fs::write(&sentinel, b"keep")?;
        let consensus_arg = consensus.clone();
        tokio::task::spawn_blocking(move || restore_consensus(&url, &consensus_arg, true))
            .await??;

        assert!(sentinel.exists());
        assert_eq!(
            std::fs::read(consensus.join("store.db"))?,
            b"fresh-consensus-data"
        );
        assert!(consensus.join(SNAPSHOT_MARKER_FILE).exists());
        assert!(!consensus.join(".snapshot-tmp").exists());
        Ok(())
    }

    #[tokio::test]
    async fn forced_restore_resumes_a_partial_download_staged_in_the_home() -> Result<()> {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let archive = build_tar_lz4(&[("store.db", b"fresh-consensus-data")])?;
        let (head, tail) = archive.split_at(8);
        let server = MockServer::start().await;
        let url = format!("{}/cl.tar.lz4", server.uri());
        Mock::given(method("GET"))
            .and(path("/cl.tar.lz4"))
            .and(header("range", "bytes=8-"))
            .respond_with(
                ResponseTemplate::new(206)
                    .set_body_bytes(tail.to_vec())
                    .append_header(
                        "Content-Range",
                        format!(
                            "bytes 8-{}/{}",
                            archive.len().saturating_sub(1),
                            archive.len()
                        )
                        .as_str(),
                    ),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        // Without a resume, the restore downloads the whole archive and the
        // Range assertion below fails, instead of retrying for a minute.
        Mock::given(method("GET"))
            .and(path("/cl.tar.lz4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(archive.clone())
                    .append_header("Content-Length", archive.len().to_string().as_str()),
            )
            .mount(&server)
            .await;

        let root = tempfile::tempdir()?;
        let consensus = root.path().join("consensus");
        std::fs::create_dir_all(&consensus)?;
        std::fs::write(consensus.join("store.db"), b"old")?;
        seed_partial_download(
            &consensus
                .join(SNAPSHOT_STAGING_DIR)
                .join(CONSENSUS_STAGING_DIR),
            &url,
            head,
        )?;

        let (url_arg, consensus_arg) = (url.clone(), consensus.clone());
        tokio::task::spawn_blocking(move || restore_consensus(&url_arg, &consensus_arg, true))
            .await??;

        assert_eq!(request_range(&server).await?.as_deref(), Some("bytes=8-"));
        assert_eq!(
            std::fs::read(consensus.join("store.db"))?,
            b"fresh-consensus-data"
        );
        assert_eq!(
            std::fs::read_to_string(consensus.join(SNAPSHOT_MARKER_FILE))?,
            url
        );
        assert!(!consensus.join(SNAPSHOT_STAGING_DIR).exists());
        Ok(())
    }

    #[tokio::test]
    async fn failed_force_download_keeps_existing_data() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cl.tar.lz4"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let root = tempfile::tempdir()?;
        let consensus = root.path().join("consensus");
        std::fs::create_dir_all(consensus.join("config"))?;
        std::fs::create_dir_all(consensus.join("wal"))?;
        std::fs::write(consensus.join("store.db"), b"old-store")?;
        std::fs::write(consensus.join(SNAPSHOT_MARKER_FILE), b"old-marker")?;
        std::fs::write(
            consensus.join("config/priv_validator_key.json"),
            b"validator-key",
        )?;
        std::fs::write(consensus.join("wal/consensus.wal"), b"wal-entries")?;

        let url = format!("{}/cl.tar.lz4", server.uri());
        let consensus_arg = consensus.clone();
        let result =
            tokio::task::spawn_blocking(move || restore_consensus(&url, &consensus_arg, true))
                .await?;

        assert!(result.is_err());
        assert_eq!(std::fs::read(consensus.join("store.db"))?, b"old-store");
        assert_eq!(
            std::fs::read(consensus.join(SNAPSHOT_MARKER_FILE))?,
            b"old-marker"
        );
        assert_eq!(
            std::fs::read(consensus.join("config/priv_validator_key.json"))?,
            b"validator-key"
        );
        assert_eq!(
            std::fs::read(consensus.join("wal/consensus.wal"))?,
            b"wal-entries"
        );
        Ok(())
    }

    #[test]
    fn reset_consensus_home_handles_missing_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        let consensus = root.path().join("missing");
        reset_consensus_home(&consensus)?;
        assert!(!consensus.exists());

        std::fs::create_dir_all(&consensus)?;
        std::fs::write(consensus.join("store.db"), b"remove")?;
        reset_consensus_home(&consensus)?;
        assert!(consensus.exists());
        assert!(std::fs::read_dir(&consensus)?.next().is_none());
        Ok(())
    }

    #[test]
    fn reset_consensus_home_preserves_symlinked_directories() -> Result<()> {
        for name in ["config", "wal"] {
            let root = tempfile::tempdir()?;
            let consensus = root.path().join("consensus");
            let external = root.path().join("external");
            let linked = consensus.join(name);
            std::fs::create_dir(&consensus)?;
            std::fs::create_dir(&external)?;
            std::fs::write(external.join("sentinel"), b"external")?;
            std::os::unix::fs::symlink(&external, &linked)?;
            std::fs::write(consensus.join("store.db"), b"remove")?;

            reset_consensus_home(&consensus)?;

            assert_eq!(std::fs::read(external.join("sentinel"))?, b"external");
            let metadata = std::fs::symlink_metadata(&linked)?;
            assert!(metadata.file_type().is_symlink());
            assert!(!consensus.join("store.db").exists());
        }
        Ok(())
    }

    #[test]
    fn reset_consensus_home_deletes_node_state_and_keeps_the_rest() -> Result<()> {
        let root = tempfile::tempdir()?;
        let consensus = root.path().join("consensus");
        std::fs::create_dir_all(consensus.join("config"))?;
        std::fs::create_dir_all(consensus.join("wal"))?;
        std::fs::create_dir_all(consensus.join("other/child"))?;
        std::fs::write(consensus.join("config/priv_validator_key.json"), b"key")?;
        std::fs::write(consensus.join("config/config.toml"), b"remove")?;
        std::fs::write(consensus.join("wal/consensus.wal"), b"wal")?;
        std::fs::write(consensus.join("wal/other.wal"), b"remove")?;
        std::fs::write(consensus.join("store.db"), b"remove")?;
        std::fs::write(consensus.join(SNAPSHOT_MARKER_FILE), b"remove")?;
        std::fs::create_dir_all(consensus.join(SNAPSHOT_STAGING_DIR))?;
        std::fs::write(
            consensus.join(SNAPSHOT_STAGING_DIR).join("archive.part"),
            b"remove",
        )?;

        reset_consensus_home(&consensus)?;

        assert_eq!(
            std::fs::read(consensus.join("config/priv_validator_key.json"))?,
            b"key"
        );
        assert_eq!(std::fs::read(consensus.join("wal/consensus.wal"))?, b"wal");
        assert!(!consensus.join("config/config.toml").exists());
        assert!(!consensus.join("wal/other.wal").exists());
        assert!(consensus.join("other").exists());
        assert!(!consensus.join("store.db").exists());
        assert!(!consensus.join(SNAPSHOT_MARKER_FILE).exists());
        assert!(!consensus.join(SNAPSHOT_STAGING_DIR).exists());
        Ok(())
    }

    #[test]
    fn reset_keeping_staging_preserves_the_staging_dir() -> Result<()> {
        let root = tempfile::tempdir()?;
        let consensus = root.path().join("consensus");
        let staging_dir = consensus.join(SNAPSHOT_STAGING_DIR);
        let key = consensus.join("config/priv_validator_key.json");
        std::fs::create_dir_all(consensus.join("config"))?;
        std::fs::create_dir_all(consensus.join("wal"))?;
        std::fs::create_dir_all(staging_dir.join("consensus"))?;
        std::fs::write(key, b"key")?;
        std::fs::write(consensus.join("wal/consensus.wal"), b"wal")?;
        std::fs::write(staging_dir.join("consensus/archive.part"), b"staging")?;
        std::fs::write(consensus.join("store.db"), b"remove")?;
        std::fs::write(consensus.join("unrelated"), b"remove")?;

        reset_consensus_home_with(&consensus, Staging::Keep)?;

        assert_eq!(
            std::fs::read(consensus.join("config/priv_validator_key.json"))?,
            b"key"
        );
        assert_eq!(std::fs::read(consensus.join("wal/consensus.wal"))?, b"wal");
        assert_eq!(
            std::fs::read(staging_dir.join("consensus/archive.part"))?,
            b"staging"
        );
        assert!(!consensus.join("store.db").exists());
        assert!(consensus.join("unrelated").exists());
        Ok(())
    }

    #[test]
    fn url_identity_drops_a_regenerated_signature() {
        // Keeping one would make every freshly signed URL for the same snapshot
        // read as a new snapshot and re-fetch the whole layer.
        let bare = "https://x.example/testnet/manifest.json";
        for query in [
            "X-Amz-Signature=deadbeef&X-Amz-Date=20260813T000000Z",
            "x-amz-signature=deadbeef",
            "X-Goog-Signature=deadbeef",
            "AWSAccessKeyId=AKIA&Expires=1&Signature=deadbeef",
        ] {
            assert_eq!(url_identity(&format!("{bare}?{query}")), bare, "{query}");
        }
    }

    #[test]
    fn url_identity_keeps_a_parameter_that_addresses_the_snapshot() {
        // The failure this prevents is silent: two chains sharing one identity
        // means restoring either reports the other as up to date, and the node
        // starts on a datadir for the wrong network.
        let devnet = url_identity("https://x.example/manifest.json?network=arc-devnet");
        let testnet = url_identity("https://x.example/manifest.json?network=arc-testnet");
        assert_ne!(devnet, testnet);
        assert!(devnet.contains("network=arc-devnet"));

        // And a signature alongside one is still dropped.
        assert_eq!(
            url_identity("https://x.example/manifest.json?network=arc-devnet&X-Amz-Signature=dead"),
            devnet
        );
    }

    #[test]
    fn url_identity_ignores_parameter_order() {
        // A resolver reordering its parameters must not count as a new snapshot.
        assert_eq!(
            url_identity("https://x.example/m.json?a=1&b=2"),
            url_identity("https://x.example/m.json?b=2&a=1")
        );
    }

    #[test]
    fn url_identity_drops_the_fragment_and_normalizes_once() {
        // A fragment never reaches the server, so it addresses nothing.
        assert_eq!(
            url_identity("https://x.example/cl.tar.lz4#part"),
            "https://x.example/cl.tar.lz4"
        );
        assert_eq!(
            url_identity("https://x.example/m.json?network=devnet#part"),
            "https://x.example/m.json?network=devnet"
        );
        // Idempotent, so normalizing an already-composed marker is harmless.
        let once = url_identity("https://x.example/m.json?a=1");
        assert_eq!(url_identity(&once), once);
    }

    #[tokio::test]
    async fn restore_consensus_ignores_a_changed_query_string() -> Result<()> {
        // A pre-signed URL is re-signed on every resolution. The marker records
        // the snapshot, not the signature, so the second run must skip rather
        // than re-download an identical archive.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let data = build_tar_lz4(&[("store.db", b"fresh-consensus-data")])?;
        let mock = Mock::given(method("GET"))
            .and(path("/cl.tar.lz4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(data.clone())
                    .append_header("Content-Length", data.len().to_string().as_str()),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let dir = tempfile::tempdir()?;
        let consensus = dir.path().join("consensus");
        let base = format!("{}/cl.tar.lz4", server.uri());

        for signature in ["aaa", "bbb"] {
            let url = format!("{base}?X-Amz-Signature={signature}");
            let consensus_arg = consensus.clone();
            tokio::task::spawn_blocking(move || restore_consensus(&url, &consensus_arg, false))
                .await??;
        }

        // No signature persisted, and only one download happened.
        assert_eq!(
            std::fs::read_to_string(consensus.join(SNAPSHOT_MARKER_FILE))?,
            base
        );
        drop(mock);
        Ok(())
    }

    #[tokio::test]
    async fn restore_consensus_cleans_up_the_staging_directory() -> Result<()> {
        let server = wiremock::MockServer::start().await;
        let url = serve_consensus_archive(&server).await?;

        let dir = tempfile::tempdir()?;
        let consensus = dir.path().join("consensus");

        let consensus_arg = consensus.clone();
        tokio::task::spawn_blocking(move || restore_consensus(&url, &consensus_arg, false))
            .await??;

        assert!(consensus.join("store.db").exists());
        // Both the staging subdirectory and its parent are removed.
        assert!(!consensus.join(".snapshot-tmp").exists());
        Ok(())
    }

    #[tokio::test]
    async fn restore_consensus_withdraws_the_marker_before_extracting() -> Result<()> {
        // Without --force the home is kept, so the restore itself must delete
        // the marker before extracting. Here the marker names the previous
        // snapshot and extraction fails, so the marker must be gone afterwards.
        let server = wiremock::MockServer::start().await;
        let url = serve_consensus_archive(&server).await?;

        let dir = tempfile::tempdir()?;
        let consensus = dir.path().join("consensus");
        // A non-empty directory under the store's name passes the layout check,
        // which reads only the archive, and then cannot be unpacked over.
        std::fs::create_dir_all(consensus.join("store.db").join("occupied"))?;
        write_snapshot_marker(&consensus, "http://previous.invalid/cl.tar.lz4")?;

        let (consensus_arg, url_arg) = (consensus.clone(), url.clone());
        let err =
            tokio::task::spawn_blocking(move || restore_consensus(&url_arg, &consensus_arg, false))
                .await?
                .expect_err("a failed extraction must not report success");

        assert!(!consensus.join(SNAPSHOT_MARKER_FILE).exists(), "{err}");
        let rerun = should_download("Consensus layer", &consensus, &url, true, false)
            .expect_err("a store no restore replaced must not read as up to date");
        assert!(rerun.to_string().contains("--force"), "unexpected: {rerun}");
        Ok(())
    }

    // ---------------------------------------------------------------------------
    // Snapshot listing helpers + consensus URL resolver
    // ---------------------------------------------------------------------------

    fn snapshot_listing(entries: &[serde_json::Value]) -> String {
        serde_json::to_string(&serde_json::json!({
            "snapshots": [{ "ignored": true }],
            "v2Snapshots": entries,
        }))
        .unwrap()
    }

    fn v2_snapshot_entry(network: &str, retention: &str, block_number: u64) -> serde_json::Value {
        let prefix = format!("{network}/storage-v2/{retention}/{block_number}/");
        serde_json::json!({
            "network": network,
            "retention": retention,
            "blockNumber": block_number,
            "timestamp": "2026-08-27T12:20:00Z",
            "prefix": prefix,
            "execution": {
                "manifestKey": format!("{prefix}execution/manifest.json"),
                "components": [{ "name": "state", "size": 55864490224_u64 }],
            },
            "consensus": {
                "key": format!("{prefix}consensus.tar.lz4"),
            },
        })
    }

    #[tokio::test]
    async fn fetch_latest_consensus_url_returns_latest_complete_v2_entry() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = snapshot_listing(&[
            v2_snapshot_entry("testnet", "archive", 100),
            v2_snapshot_entry("testnet", "archive", 200),
        ]);
        Mock::given(method("GET"))
            .and(path("/snapshots"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;

        let url = fetch_latest_consensus_url_from(Chain::Testnet, &server.uri()).await?;

        assert_eq!(
            url,
            format!(
                "{}/download/testnet/storage-v2/archive/200/consensus.tar.lz4",
                server.uri()
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn fetch_latest_consensus_url_filters_by_network() -> Result<()> {
        // The listing API returns entries for every network; only the requested
        // network's consensus snapshot may be selected, even when another
        // network has a higher block.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let body = snapshot_listing(&[
            v2_snapshot_entry("devnet", "archive", 99999),
            v2_snapshot_entry("testnet", "archive", 100),
        ]);
        Mock::given(method("GET"))
            .and(path("/snapshots"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;

        let url = fetch_latest_consensus_url_from(Chain::Testnet, &server.uri()).await?;

        assert!(
            url.contains("testnet/storage-v2/archive/100"),
            "devnet entry must not be selected; got {url}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_listing_queries_the_bare_network_name() {
        // The API's ?network= takes `devnet`, not `arc-devnet`. Each mock answers
        // only the bare name, so rendering the reth-facing value here would 404
        // and fail the call — which is how this would otherwise break: silently.
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (chain, network) in [
            (Chain::Testnet, "testnet"),
            (Chain::Devnet, "devnet"),
            (Chain::Mainnet, "mainnet"),
        ] {
            let server = MockServer::start().await;
            let body = snapshot_listing(&[v2_snapshot_entry(network, "archive", 1)]);
            Mock::given(method("GET"))
                .and(path("/snapshots"))
                .and(query_param("network", network))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;

            assert!(
                fetch_latest_consensus_url_from(chain, &server.uri())
                    .await
                    .is_ok(),
                "{chain} must query network={network}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_latest_consensus_url_propagates_http_error() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/snapshots"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let err = fetch_latest_consensus_url_from(Chain::Testnet, &server.uri())
            .await
            .unwrap_err();
        let error_chain = format!("{err:#}");

        // reqwest's error_for_status surfaces the HTTP status code.
        assert!(
            error_chain.contains("500"),
            "unexpected error: {error_chain}"
        );
        assert!(
            error_chain.contains("could not read the Arc snapshot list for "),
            "unexpected error: {error_chain}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn replace_consensus_store_cleans_tmp_on_extraction_failure() -> Result<()> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Serve a corrupted archive that will fail extraction (symlink entry)
        let buf = Vec::new();
        let encoder = lz4::EncoderBuilder::new().build(buf)?;
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.as_gnu_mut().unwrap().linkname[..b"/etc\0".len()].copy_from_slice(b"/etc\0");
        let name_bytes = b"link\0";
        header.as_gnu_mut().unwrap().name[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_cksum();
        builder.append(&header, b"".as_ref())?;
        let (evil_data, result) = builder.into_inner()?.finish();
        result?;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bad.tar.lz4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(evil_data.clone())
                    .append_header("Content-Length", evil_data.len().to_string().as_str()),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("dest");
        let tmp = dir.path().join("tmp");
        let url = format!("{}/bad.tar.lz4", server.uri());

        let result =
            tokio::task::spawn_blocking(move || replace_consensus_store(&url, &dest, &tmp)).await?;

        assert!(result.is_err());
        // tmp should be cleaned up even on failure
        assert!(!dir.path().join("tmp").exists());
        Ok(())
    }
}

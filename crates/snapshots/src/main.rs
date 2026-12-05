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

//! arc-snapshots — download and extract Arc node snapshots.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use eyre::Result;
use tokio::task;
use tracing::info;

use arc_snapshots::download::{
    self, parse_snapshot_url, Chain, SnapshotSourceRequest, SnapshotSources, SnapshotUrl,
};
use arc_snapshots::manifest::{self, ElProfile};

/// Environment variable that overrides the execution binary.
const EXECUTION_BINARY_ENV: &str = "ARC_EXECUTION_BINARY";

/// Default execution binary, resolved on PATH unless overridden.
const DEFAULT_EXECUTION_BINARY: &str = "arc-node-execution";

#[derive(Debug, Parser)]
#[command(
    name = "arc-snapshots",
    version = arc_version::SHORT_VERSION,
    long_version = arc_version::LONG_VERSION,
    about = "Arc node snapshot utilities",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Restore snapshot layers selected by the execution profile.
    Download(DownloadArgs),
}

/// Download Arc node snapshots.
///
/// Hands the execution manifest to `arc-node-execution download`. Archive
/// restores also extract the matching consensus snapshot.
#[derive(Debug, Parser)]
struct DownloadArgs {
    /// Link to a snapshot manifest, or to a snapshot server.
    ///
    /// A manifest link ends in /manifest.json, and the tool restores that snapshot.
    /// For an archive restore, the link must have the form <server>/download/.../
    /// manifest.json: the tool asks <server> for its list of snapshots to find the
    /// matching consensus snapshot.
    ///
    /// A server link is the address where a server publishes its list of snapshots,
    /// such as https://snapshots.arc.network/api. The tool asks the link for the
    /// list and restores the newest snapshot. The link is used exactly as given:
    /// it must use http or https and have no query string or fragment. A link that
    /// is not a server fails at that first request, before anything is downloaded
    /// or deleted.
    ///
    /// A link to any other file, such as consensus.tar.lz4, is rejected before the
    /// tool does any work. Without this flag, the tool restores the latest snapshot
    /// from https://snapshots.arc.network/api.
    #[arg(long, value_parser = parse_snapshot_url)]
    snapshot_url: Option<SnapshotUrl>,

    /// Network to download a snapshot for.
    ///
    /// Selects the snapshot API network and the chainspec used by
    /// arc-node-execution.
    #[arg(long)]
    chain: Chain,

    /// Directory to extract execution layer data into.
    ///
    /// Defaults to ~/.arc/execution.
    #[arg(long)]
    execution_path: Option<PathBuf>,

    /// Consensus home used by archive restores and the --force consensus reset.
    ///
    /// Defaults to ~/.arc/consensus.
    #[arg(long)]
    consensus_path: Option<PathBuf>,

    /// Restore the layers selected by --el-profile regardless of current data.
    ///
    /// Also resets the consensus home to match: deletes store.db, the snapshot
    /// marker and staging directory, and everything under config/ and wal/
    /// except config/priv_validator_key.json and wal/consensus.wal. Other files
    /// in the home are left alone.
    #[arg(long = "force")]
    force_redownload: bool,

    /// Execution component preset: minimal, full, or archive.
    ///
    /// Defaults to minimal.
    #[arg(long, value_enum, default_value_t = ElProfile::Minimal)]
    el_profile: ElProfile,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Basic tracing to stdout
    tracing_subscriber::fmt()
        .with_target(false)
        .with_level(true)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Download(args) => run_download(args).await,
    }
}

/// The execution and consensus directories a restore writes to.
struct SnapshotDirs {
    execution: PathBuf,
    consensus: PathBuf,
}

pub(crate) async fn run_download(args: DownloadArgs) -> Result<()> {
    let execution = args
        .execution_path
        .or_else(Chain::default_execution_path)
        .ok_or_else(|| {
            eyre::eyre!("Could not determine default execution path; use --execution-path")
        })?;
    let consensus = args
        .consensus_path
        .or_else(Chain::default_consensus_path)
        .ok_or_else(|| {
            eyre::eyre!("Could not determine default consensus path; use --consensus-path")
        })?;
    let dirs = SnapshotDirs {
        execution,
        consensus,
    };

    let sources = resolve_sources(SnapshotSourceRequest {
        chain: args.chain,
        profile: args.el_profile,
        snapshot_url: args.snapshot_url,
    })
    .await?;
    let restore = ManifestRestore {
        chain: args.chain,
        profile: args.el_profile,
        manifest_url: sources.manifest_url,
        consensus_url: sources.consensus_url,
        dirs,
        force_redownload: args.force_redownload,
        binary: execution_binary()?,
    };
    run_download_manifest_snapshot(restore, manifest::CommandDownloader).await?;

    info!("Snapshot operation complete");
    Ok(())
}

/// A manifest restore: which snapshot, where it goes, and how much of the
/// execution layer to fetch.
struct ManifestRestore {
    /// Chain passed to `arc-node-execution download --chain`.
    chain: Chain,
    /// Execution component preset to fetch.
    profile: ElProfile,
    /// URL of the reth `manifest.json`.
    manifest_url: String,
    /// URL of the consensus archive, present only for archive restores.
    consensus_url: Option<String>,
    /// Restore targets.
    dirs: SnapshotDirs,
    /// Whether to discard existing data instead of skipping up-to-date layers.
    force_redownload: bool,
    /// Execution binary the manifest is handed to.
    binary: OsString,
}

/// Restores execution from a reth manifest and, for archive, restores consensus.
///
/// `downloader` is a parameter so tests can record the invocation instead of
/// launching a process.
async fn run_download_manifest_snapshot<D>(restore: ManifestRestore, downloader: D) -> Result<()>
where
    D: manifest::ExecutionDownloader + Send + 'static,
{
    let ManifestRestore {
        chain,
        profile,
        manifest_url,
        consensus_url,
        dirs,
        force_redownload,
        binary,
    } = restore;

    let marker = manifest::manifest_marker(&manifest_url, profile);
    // Before any restore, so a datadir this tool must not touch stops the run
    // rather than aborting it with one layer already replaced.
    let restore_execution = download::should_download(
        "Execution layer",
        &dirs.execution,
        &marker,
        download::execution_snapshot_exists(&dirs.execution),
        force_redownload,
    )?;

    let restores_consensus = profile == ElProfile::Archive;
    if restores_consensus {
        let url = consensus_url
            .as_deref()
            .ok_or_else(|| eyre::eyre!("archive restore resolved no consensus snapshot URL"))?;
        download::should_download(
            "Consensus layer",
            &dirs.consensus,
            url,
            download::consensus_snapshot_exists(&dirs.consensus),
            force_redownload,
        )?;
    } else if restore_execution
        && !force_redownload
        && download::consensus_snapshot_exists(&dirs.consensus)
    {
        eyre::bail!(
            "consensus home {} contains store.db; pass --force to reset it \
             before restoring execution with the {profile} profile",
            dirs.consensus.display()
        );
    }

    if restore_execution {
        downloader.ensure_available(&binary)?;
    }

    info!(
        chain = %chain,
        manifest_url = %manifest_url,
        execution_dir = %dirs.execution.display(),
        consensus_dir = %dirs.consensus.display(),
        "Starting snapshot download"
    );

    if restores_consensus {
        let url = consensus_url
            .ok_or_else(|| eyre::eyre!("archive restore resolved no consensus snapshot URL"))?;
        download::stream_restore_consensus(url, dirs.consensus.clone(), force_redownload).await?;
    }

    if restore_execution {
        // reth's --force does not touch the marker, so remove it before starting
        // the next restore.
        download::remove_snapshot_marker(&dirs.execution)?;

        let el_dir = dirs.execution.clone();
        let el_url = manifest_url.clone();
        task::spawn_blocking(move || {
            let opts = manifest::ExecutionDownload {
                chain,
                profile,
                datadir: &el_dir,
                manifest_url: el_url.as_str(),
            };
            manifest::run_execution_download(&downloader, &binary, &opts)
        })
        .await??;

        if !restores_consensus && force_redownload {
            download::reset_consensus_home(&dirs.consensus)?;
        }

        // Reached only on success, so the marker records a complete snapshot;
        // an interrupted restore does not write a marker.
        download::write_snapshot_marker(&dirs.execution, &marker)?;
    }

    Ok(())
}

/// Determines the snapshot URLs required by the requested execution profile.
async fn resolve_sources(request: SnapshotSourceRequest) -> Result<SnapshotSources> {
    info!(
        chain = %request.chain,
        profile = %request.profile,
        "Resolving snapshot URLs"
    );
    download::resolve_snapshot_sources(request).await
}

/// The execution binary a manifest download is handed to.
///
/// Defaults to `arc-node-execution` on `PATH`; `ARC_EXECUTION_BINARY`
/// overrides it with another name or an absolute path.
fn execution_binary() -> Result<OsString> {
    resolve_execution_binary(std::env::var_os(EXECUTION_BINARY_ENV))
}

/// Applies the override rules to a raw `ARC_EXECUTION_BINARY` lookup. Split
/// from [`execution_binary`] so every outcome is testable without mutating the
/// process environment.
///
/// An unset variable falls back to the default. A variable that is set but holds
/// nothing usable is an error rather than a silent fallback, or the operator is
/// left wondering why the override did nothing — a blank entry in an env file is
/// how that happens.
///
/// The value stays an `OsString`: a path need not be UTF-8, and converting would
/// only add a failure mode for a configuration that works.
fn resolve_execution_binary(value: Option<OsString>) -> Result<OsString> {
    match value {
        None => Ok(OsString::from(DEFAULT_EXECUTION_BINARY)),
        Some(binary) if binary.to_string_lossy().trim().is_empty() => eyre::bail!(
            "{EXECUTION_BINARY_ENV} is set but empty; unset it to use \
             `{DEFAULT_EXECUTION_BINARY}` from PATH"
        ),
        Some(binary) => Ok(binary),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    /// One recorded `arc-node-execution download` invocation.
    struct RecordedCall {
        binary: OsString,
        argv: Vec<OsString>,
        /// Whether Arc's completion marker remained at hand-off time.
        marker_exists: bool,
    }

    /// How the fake behaves when a restore reaches it.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum FakeOutcome {
        /// Probe and download both succeed.
        Succeeds,
        /// The probe rejects the binary, standing in for one that is missing or
        /// too old for a manifest download.
        ProbeFails,
        /// The probe passes and the download fails partway, leaving behind the
        /// partial state reth extracts as it goes.
        RunFailsPartway,
        /// The download exits zero having written state but never finishing, so
        /// no `reth.toml` appears. reth's download returns success when the
        /// process is signalled, so a zero exit does not mean it completed.
        RunSucceedsWithoutFinishing,
    }

    /// Records how the execution binary would have been invoked instead of
    /// launching it.
    struct RecordingDownloader {
        calls: Arc<Mutex<Vec<RecordedCall>>>,
        outcome: FakeOutcome,
    }

    impl RecordingDownloader {
        fn new(outcome: FakeOutcome) -> (Self, Arc<Mutex<Vec<RecordedCall>>>) {
            let calls = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    calls: Arc::clone(&calls),
                    outcome,
                },
                calls,
            )
        }
    }

    impl manifest::ExecutionDownloader for RecordingDownloader {
        fn ensure_available(&self, binary: &OsStr) -> Result<()> {
            if self.outcome == FakeOutcome::ProbeFails {
                eyre::bail!(
                    "execution binary `{}` is unusable",
                    binary.to_string_lossy()
                );
            }
            Ok(())
        }

        fn run(&self, binary: &OsStr, argv: &[OsString]) -> Result<()> {
            let datadir = argv
                .iter()
                .position(|a| a == "--datadir")
                .and_then(|i| argv.get(i.saturating_add(1)))
                .map(PathBuf::from);
            self.calls.lock().unwrap().push(RecordedCall {
                binary: binary.to_os_string(),
                argv: argv.to_vec(),
                marker_exists: datadir
                    .as_deref()
                    .is_some_and(|dir| dir.join(".snapshot-url").exists()),
            });

            if let Some(datadir) = &datadir {
                // reth extracts into the datadir as it goes, so any run that got
                // started leaves state behind.
                std::fs::create_dir_all(datadir.join("db"))?;
                std::fs::write(datadir.join("db/mdbx.dat"), b"partial")?;
                // ...and writes reth.toml at the end, only once it has finished.
                if self.outcome == FakeOutcome::Succeeds {
                    std::fs::write(datadir.join("reth.toml"), b"[stages]")?;
                }
            }

            if self.outcome == FakeOutcome::RunFailsPartway {
                eyre::bail!("execution download failed");
            }
            Ok(())
        }
    }

    const TEST_MANIFEST_URL: &str = "http://x.example/testnet/manifest.json";
    const TEST_CONSENSUS_URL: &str = "http://unreachable.invalid/cl.tar.lz4";

    /// Builds an offline restore for one execution profile.
    fn offline_restore(root: &Path, profile: ElProfile) -> ManifestRestore {
        let execution = root.join("execution");
        let consensus = root.join("consensus");
        let consensus_url = if profile == ElProfile::Archive {
            std::fs::create_dir_all(&consensus).unwrap();
            std::fs::write(consensus.join("store.db"), b"cl").unwrap();
            download::write_snapshot_marker(&consensus, TEST_CONSENSUS_URL).unwrap();
            Some(TEST_CONSENSUS_URL.to_string())
        } else {
            None
        };

        ManifestRestore {
            chain: Chain::Testnet,
            profile,
            manifest_url: TEST_MANIFEST_URL.to_string(),
            consensus_url,
            dirs: SnapshotDirs {
                execution,
                consensus,
            },
            force_redownload: false,
            binary: OsString::from("arc-node-execution"),
        }
    }

    /// Writes the `db/mdbx.dat` and marker an already-restored datadir has.
    fn seed_execution_dir(dir: &Path, marker: &str) {
        std::fs::create_dir_all(dir.join("db")).unwrap();
        std::fs::write(dir.join("db/mdbx.dat"), b"state").unwrap();
        download::write_snapshot_marker(dir, marker).unwrap();
    }

    /// Writes files owned by an operator rather than reth's snapshot data.
    fn seed_operator_files(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("discovery-secret"), b"secret").unwrap();
        std::fs::write(dir.join("known-peers.json"), b"[]").unwrap();
        std::fs::write(dir.join("operator-notes.txt"), b"keep me").unwrap();
    }

    /// Asserts that a manifest hand-off preserved operator-owned files.
    fn assert_operator_files_survive(dir: &Path) {
        assert_eq!(
            std::fs::read(dir.join("discovery-secret")).unwrap(),
            b"secret"
        );
        assert_eq!(std::fs::read(dir.join("known-peers.json")).unwrap(), b"[]");
        assert_eq!(
            std::fs::read(dir.join("operator-notes.txt")).unwrap(),
            b"keep me"
        );
    }

    fn seed_consensus_home(dir: &Path, with_store: bool) {
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::create_dir_all(dir.join("wal")).unwrap();
        std::fs::write(dir.join("config/priv_validator_key.json"), b"key").unwrap();
        std::fs::write(dir.join("wal/consensus.wal"), b"wal").unwrap();
        std::fs::write(dir.join("config/config.toml"), b"stale").unwrap();
        std::fs::write(dir.join("unrelated"), b"other").unwrap();
        if with_store {
            std::fs::write(dir.join("store.db"), b"old-store").unwrap();
            download::write_snapshot_marker(dir, "http://old/cl").unwrap();
        }
    }

    fn assert_consensus_home_reset(dir: &Path, has_store: bool) {
        assert_eq!(
            std::fs::read(dir.join("config/priv_validator_key.json")).unwrap(),
            b"key"
        );
        assert_eq!(
            std::fs::read(dir.join("wal/consensus.wal")).unwrap(),
            b"wal"
        );
        assert!(!dir.join("config/config.toml").exists());
        assert_eq!(std::fs::read(dir.join("unrelated")).unwrap(), b"other");
        assert_eq!(dir.join("store.db").exists(), has_store);
    }

    #[tokio::test]
    async fn manifest_restore_hands_the_manifest_to_the_execution_binary() {
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), ElProfile::Full);
        let execution_dir = restore.dirs.execution.clone();
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].binary, OsStr::new("arc-node-execution"));
        assert_eq!(
            calls[0].argv,
            [
                OsString::from("download"),
                OsString::from("--force"),
                OsString::from("--chain"),
                OsString::from("arc-testnet"),
                OsString::from("--datadir"),
                OsString::from(&execution_dir),
                OsString::from("--full"),
                OsString::from("--manifest-url"),
                OsString::from(TEST_MANIFEST_URL),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(execution_dir.join(".snapshot-url")).unwrap(),
            manifest::manifest_marker(TEST_MANIFEST_URL, ElProfile::Full)
        );
    }

    #[tokio::test]
    async fn explicit_manifest_without_a_profile_uses_minimal() {
        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--snapshot-url",
            TEST_MANIFEST_URL,
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), args.el_profile);
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].argv.contains(&OsString::from("--minimal")));
    }

    #[tokio::test]
    async fn arbitrary_explicit_snapshot_url_reaches_the_downloader_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let arbitrary_url =
            "https://repo.example/api/download/x/manifest.json?X-Amz-Signature=dead";
        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--snapshot-url",
            arbitrary_url,
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        let sources = resolve_sources(SnapshotSourceRequest {
            chain: args.chain,
            profile: args.el_profile,
            snapshot_url: args.snapshot_url,
        })
        .await
        .unwrap();
        let mut restore = offline_restore(root.path(), ElProfile::Minimal);
        restore.manifest_url = sources.manifest_url;
        restore.consensus_url = sources.consensus_url;
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        let manifest_position = calls[0]
            .argv
            .iter()
            .position(|arg| arg == "--manifest-url")
            .unwrap();
        assert_eq!(
            calls[0].argv.get(manifest_position + 1),
            Some(&OsString::from(arbitrary_url))
        );
    }

    #[tokio::test]
    async fn manifest_execution_and_consensus_archive_restore_together() {
        let root = tempfile::tempdir().unwrap();
        let (_server, consensus_url) = serve_consensus_archive().await;
        let mut restore = offline_restore(root.path(), ElProfile::Archive);
        let consensus_dir = restore.dirs.consensus.clone();
        std::fs::remove_file(consensus_dir.join("store.db")).unwrap();
        std::fs::remove_file(consensus_dir.join(".snapshot-url")).unwrap();
        restore.consensus_url = Some(consensus_url.clone());
        let execution_dir = restore.dirs.execution.clone();
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(execution_dir.join("reth.toml").exists());
        assert_eq!(
            std::fs::read(consensus_dir.join("store.db")).unwrap(),
            b"cl"
        );
        assert_eq!(
            std::fs::read_to_string(consensus_dir.join(".snapshot-url")).unwrap(),
            consensus_url
        );
    }

    #[tokio::test]
    async fn archive_restore_stages_inside_the_consensus_home() {
        let root = tempfile::tempdir().unwrap();
        let sibling_staging = root.path().join(".snapshot-tmp");
        std::fs::write(&sibling_staging, b"operator-data").unwrap();
        let (_server, consensus_url) = serve_consensus_archive().await;
        let mut restore = offline_restore(root.path(), ElProfile::Archive);
        let consensus_dir = restore.dirs.consensus.clone();
        std::fs::remove_file(consensus_dir.join("store.db")).unwrap();
        std::fs::remove_file(consensus_dir.join(".snapshot-url")).unwrap();
        restore.consensus_url = Some(consensus_url);
        let (downloader, _) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&sibling_staging).unwrap(), b"operator-data");
        assert!(!consensus_dir.join(".snapshot-tmp").exists());
    }

    #[tokio::test]
    async fn archive_force_resets_home_before_extracting_the_new_store() {
        let root = tempfile::tempdir().unwrap();
        let (_server, consensus_url) = serve_consensus_archive().await;
        let mut restore = offline_restore(root.path(), ElProfile::Archive);
        restore.force_redownload = true;
        restore.consensus_url = Some(consensus_url.clone());
        seed_consensus_home(&restore.dirs.consensus, true);
        let consensus = restore.dirs.consensus.clone();
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_consensus_home_reset(&consensus, true);
        assert_eq!(std::fs::read(consensus.join("store.db")).unwrap(), b"cl");
        assert_eq!(
            std::fs::read_to_string(consensus.join(".snapshot-url")).unwrap(),
            consensus_url
        );
    }

    #[tokio::test]
    async fn archive_execution_failure_keeps_restored_consensus() {
        let root = tempfile::tempdir().unwrap();
        let (_server, consensus_url) = serve_consensus_archive().await;
        let mut restore = offline_restore(root.path(), ElProfile::Archive);
        std::fs::remove_file(restore.dirs.consensus.join("store.db")).unwrap();
        std::fs::remove_file(restore.dirs.consensus.join(".snapshot-url")).unwrap();
        restore.consensus_url = Some(consensus_url.clone());
        let consensus = restore.dirs.consensus.clone();
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::RunFailsPartway);

        let error = run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("execution download failed"));
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read(consensus.join("store.db")).unwrap(), b"cl");
        assert_eq!(
            std::fs::read_to_string(consensus.join(".snapshot-url")).unwrap(),
            consensus_url
        );
    }

    #[tokio::test]
    async fn manifest_restore_skips_the_hand_off_when_the_marker_matches() {
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), ElProfile::Minimal);
        seed_execution_dir(
            &restore.dirs.execution,
            &manifest::manifest_marker(TEST_MANIFEST_URL, ElProfile::Minimal),
        );
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pruning_profile_up_to_date_leaves_consensus_untouched() {
        for profile in [ElProfile::Minimal, ElProfile::Full] {
            let root = tempfile::tempdir().unwrap();
            let restore = offline_restore(root.path(), profile);
            seed_execution_dir(
                &restore.dirs.execution,
                &manifest::manifest_marker(TEST_MANIFEST_URL, profile),
            );
            seed_consensus_home(&restore.dirs.consensus, true);
            let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

            run_download_manifest_snapshot(restore, downloader)
                .await
                .unwrap();

            assert!(calls.lock().unwrap().is_empty());
            assert_eq!(
                std::fs::read(root.path().join("consensus/unrelated")).unwrap(),
                b"other"
            );
            assert_eq!(
                std::fs::read(root.path().join("consensus/store.db")).unwrap(),
                b"old-store"
            );
        }
    }

    #[tokio::test]
    async fn pruning_restore_without_store_makes_no_consensus_change() {
        for profile in [ElProfile::Minimal, ElProfile::Full] {
            let root = tempfile::tempdir().unwrap();
            let restore = offline_restore(root.path(), profile);
            seed_consensus_home(&restore.dirs.consensus, false);
            let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

            run_download_manifest_snapshot(restore, downloader)
                .await
                .unwrap();

            assert_eq!(calls.lock().unwrap().len(), 1);
            assert_eq!(
                std::fs::read(root.path().join("consensus/unrelated")).unwrap(),
                b"other"
            );
            assert!(!root.path().join("consensus/store.db").exists());
        }
    }

    #[tokio::test]
    async fn pruning_restore_with_store_requires_force_before_touching_either() {
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), ElProfile::Minimal);
        seed_execution_dir(&restore.dirs.execution, "http://old/manifest");
        seed_consensus_home(&restore.dirs.consensus, true);
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        let error = run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("--force"));
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(
            std::fs::read(root.path().join("execution/db/mdbx.dat")).unwrap(),
            b"state"
        );
        assert_eq!(
            std::fs::read(root.path().join("consensus/store.db")).unwrap(),
            b"old-store"
        );
    }

    #[tokio::test]
    async fn pruning_force_resets_consensus_after_execution_succeeds() {
        for with_store in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut restore = offline_restore(root.path(), ElProfile::Full);
            restore.force_redownload = true;
            seed_consensus_home(&restore.dirs.consensus, with_store);
            let consensus = restore.dirs.consensus.clone();
            let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

            run_download_manifest_snapshot(restore, downloader)
                .await
                .unwrap();

            assert_eq!(calls.lock().unwrap().len(), 1);
            assert_consensus_home_reset(&consensus, false);
            assert!(!consensus.join(".snapshot-url").exists());
        }
    }

    #[tokio::test]
    async fn manifest_restore_repeats_the_hand_off_when_the_profile_changes() {
        // Same manifest URL, different profile: the component set differs, so
        // the restore must run rather than report the datadir as up to date.
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), ElProfile::Archive);
        seed_execution_dir(
            &restore.dirs.execution,
            &manifest::manifest_marker(TEST_MANIFEST_URL, ElProfile::Minimal),
        );
        seed_operator_files(&restore.dirs.execution);
        let execution_dir = restore.dirs.execution.clone();
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].argv.contains(&OsString::from("--archive")));
        assert!(
            calls[0].argv.contains(&OsString::from("--force")),
            "reth's cleanup must not depend on Arc's policy --force"
        );
        assert!(!calls[0].marker_exists);
        assert_operator_files_survive(&execution_dir);
    }

    #[tokio::test]
    async fn manifest_restore_writes_no_marker_when_the_hand_off_fails() {
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), ElProfile::Minimal);
        let execution_dir = restore.dirs.execution.clone();
        let (downloader, _calls) = RecordingDownloader::new(FakeOutcome::RunFailsPartway);

        let err = run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("execution download failed"));
        assert!(!execution_dir.join(".snapshot-url").exists());
        // The datadir is left half-populated, which is the state a rerun has to
        // deal with: reth writes in place, so there is nothing to roll back.
        assert!(download::execution_snapshot_exists(&execution_dir));
    }

    #[tokio::test]
    async fn manifest_restore_records_nothing_when_the_hand_off_stops_early() {
        // The child exits zero without finishing, which is what reth does when it
        // is signalled. Trusting the exit code would write a marker over part of a
        // snapshot, and the next run would then skip the layer as up to date.
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), ElProfile::Minimal);
        let execution_dir = restore.dirs.execution.clone();
        let (downloader, calls) =
            RecordingDownloader::new(FakeOutcome::RunSucceedsWithoutFinishing);

        let err = run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("reth.toml"), "unexpected: {err}");
        assert_eq!(calls.lock().unwrap().len(), 1, "the hand-off did happen");
        assert!(!execution_dir.join(".snapshot-url").exists());
    }

    #[tokio::test]
    async fn manifest_restore_refuses_a_datadir_it_did_not_restore() {
        // State and no marker: a node that synced from genesis, a datadir placed
        // by hand, or the hand-off above dying partway. Indistinguishable, so the
        // run stops and names --force rather than deleting one of them.
        let root = tempfile::tempdir().unwrap();
        let restore = offline_restore(root.path(), ElProfile::Minimal);
        let execution_dir = restore.dirs.execution.clone();
        std::fs::create_dir_all(execution_dir.join("db")).unwrap();
        std::fs::write(execution_dir.join("db/mdbx.dat"), b"self-synced").unwrap();
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);

        let err = run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("--force"), "unexpected: {err}");
        assert!(calls.lock().unwrap().is_empty(), "no hand-off may happen");
        assert_eq!(
            std::fs::read(execution_dir.join("db/mdbx.dat")).unwrap(),
            b"self-synced"
        );
    }

    #[tokio::test]
    async fn manifest_restore_needs_force_after_an_interrupted_hand_off() {
        // A hand-off that dies partway leaves state and no marker. The worst
        // outcome would be the next run reporting success over it, so the plain
        // rerun stops; --force is how the operator says to redo the restore.
        let root = tempfile::tempdir().unwrap();
        let (downloader, _calls) = RecordingDownloader::new(FakeOutcome::RunFailsPartway);
        let err = run_download_manifest_snapshot(
            offline_restore(root.path(), ElProfile::Minimal),
            downloader,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("execution download failed"));

        let restore = offline_restore(root.path(), ElProfile::Minimal);
        let execution_dir = restore.dirs.execution.clone();
        assert!(download::execution_snapshot_exists(&execution_dir));
        assert!(!execution_dir.join(".snapshot-url").exists());

        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);
        let err = run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("--force"), "unexpected: {err}");
        assert!(calls.lock().unwrap().is_empty());

        let mut restore = offline_restore(root.path(), ElProfile::Minimal);
        restore.consensus_url = None;
        restore.force_redownload = true;
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::Succeeds);
        run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap();

        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "--force must redo the restore"
        );
        assert_eq!(
            std::fs::read_to_string(execution_dir.join(".snapshot-url")).unwrap(),
            manifest::manifest_marker(TEST_MANIFEST_URL, ElProfile::Minimal)
        );
    }

    #[tokio::test]
    async fn manifest_restore_touches_nothing_when_the_probe_fails() {
        // --force makes reth clear its owned data, so the probe has to reject
        // the binary before that happens. This proves the guarantee for archive
        // (which restores consensus) and pruned profiles (which reset it).
        use ElProfile::{Archive, Full, Minimal};

        for profile in [Minimal, Full, Archive] {
            let root = tempfile::tempdir().unwrap();
            let mut restore = offline_restore(root.path(), profile);
            restore.force_redownload = true;
            let execution_dir = restore.dirs.execution.clone();
            let consensus_dir = restore.dirs.consensus.clone();
            if !consensus_dir.join("store.db").exists() {
                std::fs::create_dir_all(&consensus_dir).unwrap();
                std::fs::write(consensus_dir.join("store.db"), b"cl").unwrap();
            }
            seed_execution_dir(&execution_dir, "http://old/manifest.json");
            let outcome = FakeOutcome::ProbeFails;
            let (downloader, calls) = RecordingDownloader::new(outcome);

            let err = run_download_manifest_snapshot(restore, downloader)
                .await
                .unwrap_err();

            assert!(
                err.to_string().contains("is unusable"),
                "{profile:?}: unexpected: {err}"
            );
            assert!(
                calls.lock().unwrap().is_empty(),
                "{profile:?}: no hand-off may happen"
            );
            // Both layers are as they were: an unusable binary must cost
            // nothing.
            assert_eq!(
                std::fs::read(execution_dir.join("db/mdbx.dat")).unwrap(),
                b"state",
                "{profile:?}: execution changed"
            );
            assert_eq!(
                std::fs::read(consensus_dir.join("store.db")).unwrap(),
                b"cl",
                "{profile:?}: consensus changed"
            );
        }
    }

    #[tokio::test]
    async fn manifest_restore_failure_under_force_preserves_operator_files() {
        let root = tempfile::tempdir().unwrap();
        let mut restore = offline_restore(root.path(), ElProfile::Minimal);
        restore.force_redownload = true;
        let execution_dir = restore.dirs.execution.clone();
        let consensus_dir = restore.dirs.consensus.clone();
        seed_consensus_home(&consensus_dir, true);
        let marker = manifest::manifest_marker(TEST_MANIFEST_URL, ElProfile::Minimal);
        seed_execution_dir(&execution_dir, &marker);
        seed_operator_files(&execution_dir);
        let (downloader, calls) = RecordingDownloader::new(FakeOutcome::RunFailsPartway);

        let err = run_download_manifest_snapshot(restore, downloader)
            .await
            .unwrap_err();

        let calls = calls.lock().unwrap();
        assert!(err.to_string().contains("execution download failed"));
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].argv.contains(&OsString::from("--force")),
            "reth's cleanup must always be requested"
        );
        assert!(!calls[0].marker_exists);
        assert!(!execution_dir.join(".snapshot-url").exists());
        assert_operator_files_survive(&execution_dir);
        assert_eq!(
            std::fs::read(consensus_dir.join("store.db")).unwrap(),
            b"old-store"
        );
        assert_eq!(
            std::fs::read(consensus_dir.join("unrelated")).unwrap(),
            b"other"
        );
    }

    /// Serves a minimal consensus archive from a local mock server. The server
    /// is returned so the caller can keep it alive.
    async fn serve_consensus_archive() -> (wiremock::MockServer, String) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let encoder = lz4::EncoderBuilder::new().build(Vec::new()).unwrap();
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "store.db", b"cl".as_ref())
            .unwrap();
        let (body, result) = builder.into_inner().unwrap().finish();
        result.unwrap();

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cl.tar.lz4"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body.clone())
                    .append_header("Content-Length", body.len().to_string().as_str()),
            )
            .mount(&server)
            .await;

        let url = format!("{}/cl.tar.lz4", server.uri());
        (server, url)
    }

    #[test]
    fn parse_download_with_explicit_paths() {
        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--snapshot-url",
            TEST_MANIFEST_URL,
            "--execution-path",
            "/tmp/el",
            "--consensus-path",
            "/tmp/cl",
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        match args.snapshot_url {
            Some(SnapshotUrl::Manifest { url, server_url }) => {
                assert_eq!(url, TEST_MANIFEST_URL);
                assert_eq!(server_url, None);
            }
            Some(SnapshotUrl::Server { .. }) => {
                panic!("{TEST_MANIFEST_URL} was parsed as a server link");
            }
            None => panic!("{TEST_MANIFEST_URL} was not parsed"),
        }
        assert_eq!(args.execution_path, Some(PathBuf::from("/tmp/el")));
        assert_eq!(args.consensus_path, Some(PathBuf::from("/tmp/cl")));
    }

    #[test]
    fn parse_download_chain_is_required() {
        let error = parse(&["arc-snapshots", "download"]).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn parse_download_explicit_chain_devnet() {
        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-devnet",
            "--snapshot-url",
            TEST_MANIFEST_URL,
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        assert!(matches!(args.chain, Chain::Devnet));
    }

    #[test]
    fn parse_download_explicit_chain_mainnet() {
        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-mainnet",
            "--snapshot-url",
            TEST_MANIFEST_URL,
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        assert!(matches!(args.chain, Chain::Mainnet));
    }

    #[test]
    fn parse_download_chain_is_required_with_explicit_urls() {
        let error = parse(&[
            "arc-snapshots",
            "download",
            "--snapshot-url",
            TEST_MANIFEST_URL,
            "--execution-path",
            "/tmp/el",
            "--consensus-path",
            "/tmp/cl",
        ])
        .unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn parse_download_bare_chain_name_is_error() {
        // "testnet" without the "arc-" prefix must be rejected
        assert!(parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "testnet",
            "--snapshot-url",
            TEST_MANIFEST_URL,
        ])
        .is_err());
    }

    #[test]
    fn parse_download_invalid_chain_is_error() {
        assert!(parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "not-a-chain",
            "--snapshot-url",
            TEST_MANIFEST_URL,
        ])
        .is_err());
    }

    #[test]
    fn parse_no_subcommand_is_error() {
        assert!(parse(&["arc-snapshots"]).is_err());
    }

    #[test]
    fn parse_download_with_force_flag() {
        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--force",
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        assert!(args.force_redownload);
    }

    #[test]
    fn parse_download_without_force_defaults_to_false() {
        let cli = parse(&["arc-snapshots", "download", "--chain", "arc-testnet"]).unwrap();
        let Commands::Download(args) = cli.command;
        assert!(!args.force_redownload);
    }

    #[test]
    fn parse_download_el_profile() {
        let cli = parse(&["arc-snapshots", "download", "--chain", "arc-testnet"]).unwrap();
        let Commands::Download(args) = cli.command;
        assert_eq!(args.el_profile, ElProfile::Minimal);

        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--el-profile",
            "archive",
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        assert_eq!(args.el_profile, ElProfile::Archive);

        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--el-profile",
            "minimal",
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        assert_eq!(args.el_profile, ElProfile::Minimal);

        let cli = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--el-profile",
            "full",
        ])
        .unwrap();
        let Commands::Download(args) = cli.command;
        assert_eq!(args.el_profile, ElProfile::Full);
    }

    #[test]
    fn download_help_advertises_the_minimal_profile_default() {
        use clap::CommandFactory;

        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("download")
            .unwrap()
            .render_long_help()
            .to_string();

        assert!(
            help.contains("[default: minimal]"),
            "unexpected help: {help}"
        );
    }

    #[test]
    fn resolve_execution_binary_prefers_the_override() {
        assert_eq!(
            resolve_execution_binary(Some(OsString::from("/opt/arc/bin/arc-node-execution")))
                .unwrap(),
            OsStr::new("/opt/arc/bin/arc-node-execution")
        );
    }

    #[test]
    fn resolve_execution_binary_falls_back_when_unset() {
        assert_eq!(
            resolve_execution_binary(None).unwrap(),
            OsStr::new(DEFAULT_EXECUTION_BINARY)
        );
    }

    #[test]
    fn resolve_execution_binary_rejects_an_empty_override() {
        // A blank env-file entry sets the variable without giving it a value.
        // Falling back silently would leave the operator wondering why their
        // override did nothing, and `Command::new("")` reports the binary as not
        // found — advising them to set a variable they did set.
        for blank in ["", "   "] {
            let err = resolve_execution_binary(Some(OsString::from(blank)))
                .unwrap_err()
                .to_string();
            assert!(err.contains("ARC_EXECUTION_BINARY"), "unexpected: {err}");
            assert!(err.contains("set but empty"), "unexpected: {err}");
        }
    }

    #[test]
    fn resolve_execution_binary_accepts_a_non_utf8_path() {
        // Paths are not required to be UTF-8, so an OsString override is passed
        // through rather than rejected.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;

            let path = OsString::from_vec(b"/opt/arc/\xff/arc-node-execution".to_vec());
            assert_eq!(resolve_execution_binary(Some(path.clone())).unwrap(), path);
        }
    }

    #[test]
    fn parse_download_rejects_consensus_url() {
        let error = parse(&[
            "arc-snapshots",
            "download",
            "--chain",
            "arc-testnet",
            "--consensus-url",
            "http://x/cl",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }
}

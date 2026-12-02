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

use std::collections::BTreeSet;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use clap::Subcommand;
use color_eyre::eyre::{bail, Context, Result};
use rand::rngs::StdRng;
use rand::{seq::IteratorRandom, Rng, SeedableRng};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::infra::InfraProvider;
use crate::node::{Container, ContainerName, SubnetName, UPGRADED_SUFFIX};
use crate::nodes::{NodeOrContainerName, NodesMetadata};
use crate::parse_duration;

pub(crate) const PERTURB_MIN_TIME_OFF: &str = "5s";
pub(crate) const PERTURB_MAX_TIME_OFF: &str = "10s";
const CHAOS_DURATION: &str = "5m";
const CHAOS_MIN_WAIT_BETWEEN_PERTURBATIONS: &str = "10s";
const CHAOS_MAX_WAIT_BETWEEN_PERTURBATIONS: &str = "20s";

/// A perturbation is an action that temporarily affects the node components.
#[derive(Debug, Subcommand, Clone)]
pub(crate) enum Perturbation {
    /// Disconnect containers from the network, wait some time, then reconnect them.
    Disconnect {
        /// Node or container name as defined in the manifest
        targets: Vec<NodeOrContainerName>,
        /// How long the node should be offline.
        #[arg(short, long, value_parser = parse_duration)]
        time_off: Option<Duration>,
    },
    /// Kill containers, wait some time, then restart them.
    Kill {
        /// Node or container name as defined in the manifest
        targets: Vec<NodeOrContainerName>,
        /// How long the node should remain killed before being restarted.
        #[arg(short, long, value_parser = parse_duration)]
        time_off: Option<Duration>,
    },
    /// Pause containers, wait some time, then unpause them.
    Pause {
        /// Node or container name as defined in the manifest
        targets: Vec<NodeOrContainerName>,
        /// How long the node should be paused.
        #[arg(short, long, value_parser = parse_duration)]
        time_off: Option<Duration>,
    },
    /// Restart containers.
    Restart {
        /// Node or container name as defined in the manifest
        targets: Vec<NodeOrContainerName>,
    },
    /// Upgrade containers by stopping them and restarting them with a different image tag.
    Upgrade {
        /// Node or container name as defined in the manifest
        targets: Vec<NodeOrContainerName>,
        /// How long the node should remain stopped before being restarted with upgraded image.
        #[arg(short, long, value_parser = parse_duration)]
        time_off: Option<Duration>,
    },
    /// Chaos testing: apply random perturbations to the given nodes or containers.
    ///
    /// Perturbations are applied during a specified time, at random intervals.
    ///
    /// Each perturbation is picked at random from an allowed list of perturbations and applied to a random subset of the matched targets.
    /// By default, the subset size is capped at the smaller of the matched target count and one third of the cluster's CL and EL containers.
    /// Targets are containers matched by node or container selectors.
    ///
    /// The time the targets are offline before recovering from the last perturbation
    /// is a random value between the configured minimum and maximum time-off values.
    ///
    /// The time to wait before applying the next perturbation is a random value between
    /// the configured minimum and maximum wait values.
    #[clap(alias = "shake")]
    #[command(verbatim_doc_comment)]
    Chaos {
        /// Node or container name (as defined in the manifest) to target perturbations (all if not specified)
        targets: Vec<NodeOrContainerName>,
        /// Duration of the chaos test event
        #[arg(short, long, value_parser = parse_duration, default_value = CHAOS_DURATION)]
        duration: Duration,
        /// Perturbations to apply (comma-separated list of 'disconnect', 'kill', 'pause', 'restart', 'upgrade')
        #[arg(
            short = 'p',
            long,
            value_parser = Perturbation::from_str,
            value_delimiter = ',',
            default_value = "disconnect,kill,pause,restart"
        )]
        perturbations: Vec<Perturbation>,
        /// Minimum time to wait before applying the next perturbation
        #[arg(short = 'w', long, value_parser = parse_duration, default_value = CHAOS_MIN_WAIT_BETWEEN_PERTURBATIONS)]
        min_wait: Duration,
        /// Maximum time to wait before applying the next perturbation
        #[arg(short = 'W', long, value_parser = parse_duration, default_value = CHAOS_MAX_WAIT_BETWEEN_PERTURBATIONS)]
        max_wait: Duration,
        /// Additional cap on the number of containers to perturb simultaneously per round.
        /// The cluster and matched-target caps still apply.
        #[arg(short = 'm', long)]
        max_targets: Option<NonZeroUsize>,
    },
}

impl Perturbation {
    pub fn from_str(s: &str) -> Result<Self> {
        let targets = Vec::new();
        let time_off = None;
        match s.trim().to_lowercase().as_str() {
            "disconnect" => Ok(Perturbation::Disconnect { targets, time_off }),
            "kill" => Ok(Perturbation::Kill { targets, time_off }),
            "pause" => Ok(Perturbation::Pause { targets, time_off }),
            "restart" => Ok(Perturbation::Restart { targets }),
            "upgrade" => Ok(Perturbation::Upgrade {
                targets,
                time_off: None,
            }),
            "chaos" => bail!("chaos is not an individual perturbation"),
            value => bail!("invalid perturbation: {value}"),
        }
    }

    pub fn target_names(&self) -> &Vec<NodeOrContainerName> {
        match self {
            Perturbation::Disconnect { targets, .. } => targets,
            Perturbation::Kill { targets, .. } => targets,
            Perturbation::Pause { targets, .. } => targets,
            Perturbation::Restart { targets } => targets,
            Perturbation::Upgrade { targets, .. } => targets,
            Perturbation::Chaos { targets, .. } => targets,
        }
    }

    /// The list of containers overrides the targets in the perturbation.
    #[allow(clippy::too_many_arguments)]
    pub async fn apply(
        &self,
        infra: &dyn InfraProvider,
        nodes_metadata: &NodesMetadata,
        containers: &[ContainerName],
        seed: u64,
        min_time_off: Duration,
        max_time_off: Duration,
        num_nodes: usize,
    ) -> Result<Vec<ContainerName>> {
        if nodes_metadata.contains_signer_container(containers) && !self.supports_signer_targets() {
            bail!("disconnect and upgrade perturbations do not support signer container targets");
        }

        let mut rng = StdRng::seed_from_u64(seed);
        let mut upgraded = Vec::new();
        match self {
            Perturbation::Disconnect { time_off, .. } => {
                apply_disconnect(
                    infra,
                    &nodes_metadata.to_containers(containers),
                    *time_off,
                    min_time_off,
                    max_time_off,
                    &mut rng,
                )
                .await?
            }
            Perturbation::Kill { time_off, .. } => {
                apply_kill(
                    infra,
                    containers,
                    *time_off,
                    min_time_off,
                    max_time_off,
                    &mut rng,
                )
                .await?;
            }
            Perturbation::Pause { time_off, .. } => {
                apply_pause(
                    infra,
                    containers,
                    *time_off,
                    min_time_off,
                    max_time_off,
                    &mut rng,
                )
                .await?;
            }
            Perturbation::Restart { .. } => {
                apply_restart(infra, containers).await?;
            }
            Perturbation::Upgrade { time_off, .. } => {
                upgraded = apply_upgrade(
                    infra,
                    containers,
                    *time_off,
                    min_time_off,
                    max_time_off,
                    &mut rng,
                )
                .await?;
            }
            Perturbation::Chaos {
                duration,
                perturbations,
                min_wait,
                max_wait,
                max_targets,
                ..
            } => {
                let containers_str = containers.join(", ");
                info!("🌪️ Chaos testing for {duration:?} on {containers_str}");

                apply_chaos(
                    infra,
                    nodes_metadata,
                    num_nodes,
                    containers,
                    *duration,
                    perturbations,
                    min_time_off,
                    max_time_off,
                    min_wait,
                    max_wait,
                    max_targets.map(NonZeroUsize::get),
                    &mut rng,
                )
                .await?;

                info!("🌪️ Finished chaos testing on {containers_str}");
            }
        };
        Ok(upgraded)
    }

    fn supports_signer_targets(&self) -> bool {
        match self {
            Self::Kill { .. } | Self::Pause { .. } | Self::Restart { .. } => true,
            Self::Chaos { perturbations, .. } => {
                perturbations.iter().all(Self::supports_signer_targets)
            }
            Self::Disconnect { .. } | Self::Upgrade { .. } => false,
        }
    }
}

impl std::fmt::Display for Perturbation {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Perturbation::Disconnect {
                targets,
                time_off: _,
            } => {
                write!(f, "'disconnect {}'", targets.join(", "))
            }
            Perturbation::Kill {
                targets,
                time_off: _,
            } => {
                write!(f, "'kill {}'", targets.join(", "))
            }
            Perturbation::Pause {
                targets,
                time_off: _,
            } => {
                write!(f, "'pause {}'", targets.join(", "))
            }
            Perturbation::Restart { targets } => {
                write!(f, "'restart {}'", targets.join(", "))
            }
            Perturbation::Upgrade {
                targets,
                time_off: _,
            } => {
                write!(f, "'upgrade {}'", targets.join(", "))
            }
            Perturbation::Chaos { targets, .. } => {
                write!(f, "'chaos {}'", targets.join(", "))
            }
        }
    }
}

/// Generate a random duration between the min and max perturbation times
pub(crate) fn rand_duration(rng: &mut StdRng, min: Duration, max: Duration) -> Duration {
    let range = min.as_millis()..=max.as_millis();
    if range.is_empty() {
        warn!("range of random duration is empty: min ({min:?}) is greater or equal to max ({max:?}); using the lower value");
        return min;
    }
    Duration::from_millis(rng.gen_range(range) as u64)
}

async fn apply_disconnect(
    infra: &dyn InfraProvider,
    containers: &[&Container],
    time_off: Option<Duration>,
    min_time_off: Duration,
    max_time_off: Duration,
    rng: &mut StdRng,
) -> Result<()> {
    let time_off = time_off.unwrap_or_else(|| rand_duration(rng, min_time_off, max_time_off));

    let containers_str = containers
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    info!("🛜 Disconnecting from the network for {time_off:?}: {containers_str}");

    // Get all the subnets each container is connected to
    let containers_subnets = containers
        .iter()
        .map(|c| (*c, c.subnet_ip_map().keys().collect::<Vec<&SubnetName>>()))
        .collect::<Vec<_>>();
    let containers_subnets = containers_subnets
        .iter()
        .map(|(c, subnets)| (*c, subnets.as_slice()))
        .collect::<Vec<_>>();
    let container_names = containers
        .iter()
        .map(|container| container.name().clone())
        .collect::<Vec<_>>();

    // Disconnect every target, then always reconnect them all. A target that is
    // still detached after the start-and-retry path is fatal because it corrupts
    // every later chaos round and liveness check.
    if let Err(err) = infra.disconnect(&containers_subnets) {
        warn!(
            "Some or all containers may not have been disconnected; reconnecting them anyway: {err:#}"
        );
    }
    debug!("Waiting {time_off:?} before reconnecting...");
    tokio::time::sleep(time_off).await;
    if let Err(err) = infra.connect(&containers_subnets) {
        warn!("Reconnect failed, starting targets without dependencies before retrying: {err:#}");
        infra
            .start_without_deps(&container_names)
            .wrap_err_with(|| format!("failed to start disconnected targets: {containers_str}"))?;
        infra.connect(&containers_subnets).wrap_err_with(|| {
            format!("failed to reconnect containers after restart: {containers_str}")
        })?;
    }

    info!("🛜 Reconnected after {time_off:?}: {containers_str}");
    Ok(())
}

async fn apply_kill(
    infra: &dyn InfraProvider,
    containers: &[ContainerName],
    time_off: Option<Duration>,
    min_time_off: Duration,
    max_time_off: Duration,
    rng: &mut StdRng,
) -> Result<()> {
    let time_off = time_off.unwrap_or_else(|| rand_duration(rng, min_time_off, max_time_off));

    let containers_str = containers.join(", ");
    info!("💀 Killing and waiting {time_off:?}: {containers_str}");

    // Kill every target, then always restart them; only a failed restart is fatal.
    if let Err(err) = infra.kill(containers) {
        warn!("Some containers could not be killed, restarting them anyway: {err:#}");
    }
    debug!("Waiting {time_off:?} before restarting...");
    tokio::time::sleep(time_off).await;
    // Restore only the killed containers: their dependencies were left running,
    // and resolving them would let an unrelated dependency's state — paused by a
    // concurrent perturbation, or unhealthy because of it — fail the restore.
    infra
        .start_without_deps(containers)
        .wrap_err_with(|| format!("failed to restart containers after kill: {containers_str}"))?;

    info!("💀 Killed and restarted after {time_off:?}: {containers_str}");
    Ok(())
}

async fn apply_pause(
    infra: &dyn InfraProvider,
    containers: &[ContainerName],
    time_off: Option<Duration>,
    min_time_off: Duration,
    max_time_off: Duration,
    rng: &mut StdRng,
) -> Result<()> {
    let time_off = time_off.unwrap_or_else(|| rand_duration(rng, min_time_off, max_time_off));

    let containers_str = containers.join(", ");
    info!("⏯️  Pausing for {time_off:?}: {containers_str}");

    // `unpause` fails on a container that is not paused, so freeze targets one at
    // a time and unfreeze only the ones that actually froze. Freezing is
    // best-effort; unfreezing what we froze is strict.
    let mut frozen = Vec::new();
    for container in containers {
        match infra.pause(std::slice::from_ref(container)) {
            Ok(()) => frozen.push(container.clone()),
            Err(err) => warn!("Skipping {container}, could not pause it: {err:#}"),
        }
    }

    debug!("Waiting {time_off:?} before unpausing...");
    tokio::time::sleep(time_off).await;

    if frozen.is_empty() {
        info!("⏯️  No containers were paused: {containers_str}");
        return Ok(());
    }

    let frozen_str = frozen.join(", ");
    infra
        .unpause(&frozen)
        .wrap_err_with(|| format!("failed to unpause containers after pause: {frozen_str}"))?;

    info!("⏯️  Unpaused after {time_off:?}: {frozen_str}");
    Ok(())
}

async fn apply_restart(infra: &dyn InfraProvider, containers: &[ContainerName]) -> Result<()> {
    let containers_str = containers.join(", ");
    info!("🔄 Restarting {containers_str}");

    infra.restart(containers)?;

    info!("🔄 Restarted {containers_str}");
    Ok(())
}

/// Returns the containers that were actually upgraded, which is what the caller
/// must record: claiming an upgrade that did not happen would exclude the
/// container from every later upgrade round.
async fn apply_upgrade(
    infra: &dyn InfraProvider,
    containers: &[ContainerName],
    time_off: Option<Duration>,
    min_time_off: Duration,
    max_time_off: Duration,
    rng: &mut StdRng,
) -> Result<Vec<ContainerName>> {
    let time_off = time_off.unwrap_or_else(|| rand_duration(rng, min_time_off, max_time_off));

    let containers_str = containers.join(", ");
    info!("⬆️  Upgrading (waiting {time_off:?} before restart): {containers_str}");

    // Stop targets one at a time and upgrade only the ones that actually stopped:
    // a container and its `_u` variant share the validator identity, key and data
    // volume, so starting the upgraded variant while the original still runs would
    // run one validator twice. Stopping is best-effort; bringing up what we
    // stopped is strict.
    let mut stopped = Vec::new();
    for container in containers {
        match infra.stop(std::slice::from_ref(container)) {
            Ok(()) => stopped.push(container.clone()),
            Err(err) => warn!("Skipping {container}, could not stop it: {err:#}"),
        }
    }

    tokio::time::sleep(time_off).await;

    if stopped.is_empty() {
        info!("⬆️  No containers were stopped: {containers_str}");
        return Ok(Vec::new());
    }

    // Update the container names to use the '_u' suffix denoting the containers
    // using the upgraded image in the docker compose file.
    let upgraded_containers: Vec<ContainerName> = stopped
        .iter()
        .map(|c| format!("{c}_{UPGRADED_SUFFIX}"))
        .collect();

    let stopped_str = stopped.join(", ");
    // The originals were stopped and their dependencies left running, so the
    // upgraded variants must not resolve them; see `apply_kill`.
    infra
        .start_without_deps(&upgraded_containers)
        .wrap_err_with(|| format!("failed to start upgraded containers: {stopped_str}"))?;

    info!("⬆️  Upgraded after {time_off:?}: {stopped_str}");
    Ok(stopped)
}

#[allow(clippy::too_many_arguments)]
async fn apply_chaos(
    infra: &dyn InfraProvider,
    nodes_metadata: &NodesMetadata,
    num_nodes: usize,
    containers: &[ContainerName],
    duration: Duration,
    perturbations: &[Perturbation],
    min_time_off: Duration,
    max_time_off: Duration,
    min_wait: &Duration,
    max_wait: &Duration,
    max_targets: Option<usize>,
    rng: &mut StdRng,
) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < duration {
        // Pick a perturbation at random
        let perturbation = perturbations.iter().choose(&mut *rng).unwrap();

        // Pick a subset of targets at random, with size at most 1/3 of all the
        // containers, further capped by --max-targets when provided.
        let num_targets = chaos_target_limit(containers.len(), num_nodes, max_targets);
        let size = rng.gen_range(1..=num_targets);
        let targets = containers.iter().cloned().choose_multiple(&mut *rng, size);

        match *perturbation {
            Perturbation::Disconnect { .. } => {
                let containers = nodes_metadata.to_containers(&targets);
                apply_disconnect(infra, &containers, None, min_time_off, max_time_off, rng).await?
            }
            Perturbation::Kill { .. } => {
                apply_kill(infra, &targets, None, min_time_off, max_time_off, rng).await?;
            }
            Perturbation::Pause { .. } => {
                apply_pause(infra, &targets, None, min_time_off, max_time_off, rng).await?
            }
            Perturbation::Restart { .. } => {
                apply_restart(infra, &targets).await?;
            }
            Perturbation::Upgrade { .. } => {
                apply_upgrade(infra, &targets, None, min_time_off, max_time_off, rng).await?;
            }
            _ => bail!("invalid perturbation for chaos testing: {perturbation}"),
        }

        // Wait for a random duration before applying the next perturbation
        let duration = rand_duration(rng, *min_wait, *max_wait);
        info!("Waiting {duration:?} before applying the next perturbation");
        tokio::time::sleep(duration).await;
    }
    Ok(())
}

/// Return the largest target set a chaos round may select.
fn chaos_target_limit(target_count: usize, num_nodes: usize, max_targets: Option<usize>) -> usize {
    // num_nodes * 2 (CL + EL per node) is the whole-cluster container budget.
    // An explicit smaller target set, such as signer proxies, is bounded by
    // target_count before the optional CLI cap is applied.
    let cluster_limit = (num_nodes * 2) / 3;
    let configured_limit = max_targets.unwrap_or(usize::MAX);
    target_count.min(cluster_limit).min(configured_limit).max(1)
}

/// Load the set of upgraded containers recorded in the tracking file
/// .quake/upgraded_containers.
/// It assumes that the given file path is an existing file.
/// Returns an empty set if the file does not exist or is empty.
pub(crate) async fn load_upgraded_containers_set<P: AsRef<Path>>(
    upgraded_containers_file_path: P,
) -> Result<BTreeSet<ContainerName>> {
    let path = upgraded_containers_file_path.as_ref();

    let contents = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeSet::new());
        }
        Err(e) => {
            return Err(e).wrap_err_with(|| format!("failed to read file {}", path.display()));
        }
    };

    let set = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect::<BTreeSet<_>>();

    Ok(set)
}

/// Filter out containers that were previously upgraded.
/// Returns Ok(true) if there are containers left to process after filtering, Ok
/// (false) if all were skipped.
pub(crate) fn filter_upgraded_containers(containers: &mut Vec<ContainerName>) -> Result<bool> {
    if containers.is_empty() {
        return Ok(false);
    }

    let original_len = containers.len();
    let mut skipped: Vec<ContainerName> = Vec::new();

    // Keep only containers that do NOT have the `_u` suffix (i.e. have not been
    // upgraded yet)
    let upgraded_suffix = format!("_{}", UPGRADED_SUFFIX);
    containers.retain(|c| {
        let upgraded = c.ends_with(&upgraded_suffix);
        if upgraded {
            skipped.push(c.clone());
        }
        !upgraded
    });

    if !skipped.is_empty() {
        info!(
            "Skipping already-upgraded containers: {}",
            skipped.join(", ")
        );
    }

    if containers.is_empty() {
        info!(
            "All target containers ({} total) were already upgraded; nothing to do",
            original_len
        );
        return Ok(false);
    }

    Ok(true)
}

/// Persist the set of upgraded containers to a file, so that quake can correctly
/// reference them in subsequent runs of the same testnet.
/// It assumes that the given file path is an existing file.
pub(crate) async fn persist_upgraded_containers<P: AsRef<Path>>(
    upgraded_containers_file_path: P,
    containers: Vec<ContainerName>,
) -> Result<()> {
    if containers.is_empty() {
        return Ok(());
    }

    let mut upgraded_containers = load_upgraded_containers_set(&upgraded_containers_file_path)
        .await
        .wrap_err("failed to load the upgraded containers list")?;

    for c in containers.into_iter() {
        upgraded_containers.insert(c);
    }

    save_upgraded_containers_set(upgraded_containers_file_path, upgraded_containers)
        .await
        .wrap_err("failed to save the upgraded containers list")?;

    Ok(())
}

/// Updates the .upgraded_containers file with the current set of upgraded
/// containers.
/// It assumes that the given file path is an existing file.
pub(crate) async fn save_upgraded_containers_set<P: AsRef<Path>>(
    upgraded_containers_file_path: P,
    containers_set: BTreeSet<ContainerName>,
) -> Result<()> {
    if containers_set.is_empty() {
        return Ok(());
    }

    let path = upgraded_containers_file_path.as_ref().to_path_buf();

    let write_to_file = tokio::task::spawn_blocking(move || -> Result<()> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .wrap_err_with(|| {
                format!(
                    "failed to open file to write upgraded containers list: {}",
                    path.display()
                )
            })?;

        let mut w = std::io::BufWriter::new(file);

        for container in containers_set {
            writeln!(w, "{container}").wrap_err_with(|| {
                format!(
                    "failed to write to file the upgraded containers list: {}",
                    path.display()
                )
            })?;
        }
        w.flush()?;

        Ok(())
    });

    write_to_file.await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::BuildProfile;
    use crate::node::{ContainerKind, NodeName, SubnetIps};
    use std::sync::Mutex;
    use std::{env, fs};

    /// In-memory `InfraProvider` that records the order of `kill`/`start` calls
    /// and returns configurable success/failure for each.
    struct RecordingInfra {
        kill_ok: bool,
        start_ok: bool,
        calls: Mutex<Vec<&'static str>>,
        /// Containers whose `pause` fails; every other container pauses fine.
        unpausable: Vec<ContainerName>,
        /// Whether `unpause` succeeds.
        unpause_ok: bool,
        /// Containers passed to each `pause` / `unpause` call, in order.
        paused: Mutex<Vec<ContainerName>>,
        unpaused: Mutex<Vec<ContainerName>>,
        /// Configured `disconnect` and `connect` outcomes.
        disconnect_ok: bool,
        connect_failures_remaining: Mutex<usize>,
        /// Containers whose `stop` fails; every other container stops fine.
        unstoppable: Vec<ContainerName>,
        /// Containers passed to each `stop` / `start_without_deps` call, in order.
        stopped: Mutex<Vec<ContainerName>>,
        started: Mutex<Vec<ContainerName>>,
    }

    impl RecordingInfra {
        fn new(kill_ok: bool, start_ok: bool) -> Self {
            Self {
                kill_ok,
                start_ok,
                calls: Mutex::new(Vec::new()),
                unpausable: Vec::new(),
                unpause_ok: true,
                paused: Mutex::new(Vec::new()),
                unpaused: Mutex::new(Vec::new()),
                disconnect_ok: true,
                connect_failures_remaining: Mutex::new(0),
                unstoppable: Vec::new(),
                stopped: Mutex::new(Vec::new()),
                started: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }

        fn paused(&self) -> Vec<ContainerName> {
            self.paused.lock().unwrap().clone()
        }

        fn unpaused(&self) -> Vec<ContainerName> {
            self.unpaused.lock().unwrap().clone()
        }

        fn stopped(&self) -> Vec<ContainerName> {
            self.stopped.lock().unwrap().clone()
        }

        fn started(&self) -> Vec<ContainerName> {
            self.started.lock().unwrap().clone()
        }
    }

    impl InfraProvider for RecordingInfra {
        fn kill(&self, _containers: &[ContainerName]) -> Result<()> {
            self.calls.lock().unwrap().push("kill");
            if self.kill_ok {
                Ok(())
            } else {
                bail!("kill failed")
            }
        }

        fn start(&self, _targets: &[NodeOrContainerName]) -> Result<()> {
            self.calls.lock().unwrap().push("start");
            if self.start_ok {
                Ok(())
            } else {
                bail!("start failed")
            }
        }

        fn start_without_deps(&self, containers: &[ContainerName]) -> Result<()> {
            self.calls.lock().unwrap().push("start_without_deps");
            self.started
                .lock()
                .unwrap()
                .extend(containers.iter().cloned());
            if self.start_ok {
                Ok(())
            } else {
                bail!("start failed")
            }
        }

        fn build(&self, _profile: BuildProfile) -> Result<()> {
            Ok(())
        }
        fn is_setup(&self, _nodes: &[NodeName]) -> Result<()> {
            Ok(())
        }
        fn stop(&self, targets: &[NodeOrContainerName]) -> Result<()> {
            self.calls.lock().unwrap().push("stop");
            self.stopped.lock().unwrap().extend(targets.iter().cloned());
            match targets.iter().find(|t| self.unstoppable.contains(t)) {
                Some(target) => bail!("stop failed for {target}"),
                None => Ok(()),
            }
        }
        fn down(&self, _targets: &[NodeOrContainerName]) -> Result<()> {
            Ok(())
        }
        fn logs(&self, _containers: &[NodeOrContainerName], _follow: bool) -> Result<()> {
            Ok(())
        }
        fn disconnect(&self, _containers_subnets: &[(&Container, &[&SubnetName])]) -> Result<()> {
            self.calls.lock().unwrap().push("disconnect");
            if self.disconnect_ok {
                Ok(())
            } else {
                bail!("disconnect failed")
            }
        }
        fn connect(&self, _containers_subnets: &[(&Container, &[&SubnetName])]) -> Result<()> {
            self.calls.lock().unwrap().push("connect");
            let mut failures_remaining = self.connect_failures_remaining.lock().unwrap();
            if *failures_remaining > 0 {
                *failures_remaining -= 1;
                bail!("connect failed")
            }
            Ok(())
        }
        fn pause(&self, containers: &[ContainerName]) -> Result<()> {
            self.calls.lock().unwrap().push("pause");
            self.paused
                .lock()
                .unwrap()
                .extend(containers.iter().cloned());
            match containers.iter().find(|c| self.unpausable.contains(c)) {
                Some(container) => bail!("pause failed for {container}"),
                None => Ok(()),
            }
        }
        fn unpause(&self, containers: &[ContainerName]) -> Result<()> {
            self.calls.lock().unwrap().push("unpause");
            self.unpaused
                .lock()
                .unwrap()
                .extend(containers.iter().cloned());
            if self.unpause_ok {
                Ok(())
            } else {
                bail!("unpause failed")
            }
        }
        fn restart(&self, _containers: &[ContainerName]) -> Result<()> {
            Ok(())
        }
        fn start_monitoring(&self) -> Result<()> {
            Ok(())
        }
        fn stop_monitoring(&self) -> Result<()> {
            Ok(())
        }
        fn clean_monitoring_data(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn run_apply_kill(infra: &RecordingInfra) -> Result<()> {
        let mut rng = StdRng::seed_from_u64(0);
        let containers = vec!["validator1_cl".to_string()];
        apply_kill(
            infra,
            &containers,
            Some(Duration::ZERO),
            Duration::ZERO,
            Duration::ZERO,
            &mut rng,
        )
        .await
    }

    #[tokio::test]
    async fn apply_kill_restarts_targets_when_kill_reports_errors() {
        let infra = RecordingInfra::new(false, true);
        let result = run_apply_kill(&infra).await;
        assert!(result.is_ok());
        assert_eq!(infra.calls(), vec!["kill", "start_without_deps"]);
    }

    #[tokio::test]
    async fn apply_kill_fails_when_restart_fails() {
        let infra = RecordingInfra::new(true, false);
        let result = run_apply_kill(&infra).await;
        assert!(result.is_err());
        assert_eq!(infra.calls(), vec!["kill", "start_without_deps"]);
    }

    #[tokio::test]
    async fn apply_kill_succeeds_when_kill_and_restart_succeed() {
        let infra = RecordingInfra::new(true, true);
        let result = run_apply_kill(&infra).await;
        assert!(result.is_ok());
        assert_eq!(infra.calls(), vec!["kill", "start_without_deps"]);
    }

    #[tokio::test]
    async fn apply_kill_restores_targets_without_resolving_dependencies() {
        // `start` resolves each target's dependencies, so a dependency paused or
        // made unhealthy by a concurrent perturbation would fail the restore.
        let infra = RecordingInfra::new(true, true);
        let result = run_apply_kill(&infra).await;
        assert!(result.is_ok());
        assert!(!infra.calls().contains(&"start"));
    }

    async fn run_apply_pause(infra: &RecordingInfra, containers: &[ContainerName]) -> Result<()> {
        let mut rng = StdRng::seed_from_u64(0);
        apply_pause(
            infra,
            containers,
            Some(Duration::ZERO),
            Duration::ZERO,
            Duration::ZERO,
            &mut rng,
        )
        .await
    }

    fn two_containers() -> Vec<ContainerName> {
        vec!["validator1_cl".to_string(), "validator2_cl".to_string()]
    }

    #[tokio::test]
    async fn apply_pause_unpauses_only_the_containers_it_froze() {
        let containers = two_containers();
        let infra = RecordingInfra {
            unpausable: vec!["validator1_cl".to_string()],
            ..RecordingInfra::new(true, true)
        };

        let result = run_apply_pause(&infra, &containers).await;

        assert!(result.is_ok());
        assert_eq!(infra.paused(), containers);
        assert_eq!(infra.unpaused(), vec!["validator2_cl".to_string()]);
    }

    #[tokio::test]
    async fn apply_pause_skips_unpause_when_nothing_froze() {
        let containers = two_containers();
        let infra = RecordingInfra {
            unpausable: containers.clone(),
            ..RecordingInfra::new(true, true)
        };

        let result = run_apply_pause(&infra, &containers).await;

        assert!(result.is_ok());
        assert!(infra.unpaused().is_empty());
        assert!(!infra.calls().contains(&"unpause"));
    }

    #[tokio::test]
    async fn apply_pause_fails_when_a_frozen_container_cannot_be_unpaused() {
        let containers = two_containers();
        let infra = RecordingInfra {
            unpause_ok: false,
            ..RecordingInfra::new(true, true)
        };

        let result = run_apply_pause(&infra, &containers).await;

        assert!(result.is_err());
        assert_eq!(infra.unpaused(), containers);
    }

    async fn run_apply_disconnect(infra: &RecordingInfra) -> Result<()> {
        let mut rng = StdRng::seed_from_u64(0);
        let subnet = "default".to_string();
        let subnet_ips = SubnetIps::from(ContainerKind::Consensus, &[(subnet, 21)], 1);
        let container = Container::new(
            &"validator1".to_string(),
            ContainerKind::Consensus,
            &subnet_ips,
        );
        apply_disconnect(
            infra,
            &[&container],
            Some(Duration::ZERO),
            Duration::ZERO,
            Duration::ZERO,
            &mut rng,
        )
        .await
    }

    async fn run_apply_upgrade(
        infra: &RecordingInfra,
        containers: &[ContainerName],
    ) -> Result<Vec<ContainerName>> {
        let mut rng = StdRng::seed_from_u64(0);
        apply_upgrade(
            infra,
            containers,
            Some(Duration::ZERO),
            Duration::ZERO,
            Duration::ZERO,
            &mut rng,
        )
        .await
    }

    #[tokio::test]
    async fn apply_upgrade_starts_upgraded_variants_of_stopped_containers_only() {
        // Starting `{c}_u` while `{c}` still runs would run one validator twice.
        let containers = two_containers();
        let infra = RecordingInfra {
            unstoppable: vec!["validator1_cl".to_string()],
            ..RecordingInfra::new(true, true)
        };

        let upgraded = run_apply_upgrade(&infra, &containers).await.unwrap();

        assert_eq!(infra.stopped(), containers);
        assert_eq!(upgraded, vec!["validator2_cl".to_string()]);
        assert_eq!(
            infra.started(),
            vec![format!("validator2_cl_{UPGRADED_SUFFIX}")]
        );
    }

    #[tokio::test]
    async fn apply_upgrade_skips_start_when_nothing_stopped() {
        let containers = two_containers();
        let infra = RecordingInfra {
            unstoppable: containers.clone(),
            ..RecordingInfra::new(true, true)
        };

        let upgraded = run_apply_upgrade(&infra, &containers).await.unwrap();

        assert!(upgraded.is_empty());
        assert!(infra.started().is_empty());
        assert!(!infra.calls().contains(&"start_without_deps"));
    }

    #[tokio::test]
    async fn apply_upgrade_fails_when_an_upgraded_variant_cannot_start() {
        let containers = two_containers();
        let infra = RecordingInfra {
            start_ok: false,
            ..RecordingInfra::new(true, true)
        };

        let result = run_apply_upgrade(&infra, &containers).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn apply_upgrade_restores_variants_without_resolving_dependencies() {
        let containers = two_containers();
        let infra = RecordingInfra::new(true, true);

        run_apply_upgrade(&infra, &containers).await.unwrap();

        assert!(!infra.calls().contains(&"start"));
    }

    #[tokio::test]
    async fn apply_disconnect_reconnects_when_disconnect_reports_errors() {
        let infra = RecordingInfra {
            disconnect_ok: false,
            ..RecordingInfra::new(true, true)
        };
        let result = run_apply_disconnect(&infra).await;
        assert!(result.is_ok());
        assert_eq!(infra.calls(), vec!["disconnect", "connect"]);
    }

    #[tokio::test]
    async fn apply_disconnect_starts_targets_and_retries_when_reconnect_fails() {
        let infra = RecordingInfra {
            connect_failures_remaining: Mutex::new(1),
            ..RecordingInfra::new(true, true)
        };
        let result = run_apply_disconnect(&infra).await;
        assert!(result.is_ok());
        assert_eq!(
            infra.calls(),
            vec!["disconnect", "connect", "start_without_deps", "connect"]
        );
        assert_eq!(infra.started(), vec!["validator1_cl".to_string()]);
    }

    #[tokio::test]
    async fn apply_disconnect_fails_when_target_remains_detached() {
        let infra = RecordingInfra {
            connect_failures_remaining: Mutex::new(2),
            ..RecordingInfra::new(true, true)
        };
        let result = run_apply_disconnect(&infra).await;
        assert!(result.is_err());
        assert_eq!(
            infra.calls(),
            vec!["disconnect", "connect", "start_without_deps", "connect"]
        );
    }

    #[test]
    fn filter_upgraded_containers_all_upgraded() {
        let upgraded_suffix = format!("_{}", UPGRADED_SUFFIX);
        let mut containers = vec![
            format!("validator1_cl{}", upgraded_suffix),
            format!("validator2_el{}", upgraded_suffix),
        ];
        let kept = filter_upgraded_containers(&mut containers).unwrap();
        assert!(!kept);
        assert!(containers.is_empty());
    }

    #[test]
    fn filter_upgraded_containers_none_upgraded() {
        let mut containers = vec!["validator1_cl".to_string(), "validator2_el".to_string()];
        let kept = filter_upgraded_containers(&mut containers).unwrap();
        assert!(kept);
        assert_eq!(
            containers,
            vec!["validator1_cl".to_string(), "validator2_el".to_string()]
        );
    }

    #[test]
    fn filter_upgraded_containers_empty_vec() {
        let mut containers: Vec<ContainerName> = vec![];
        let kept = filter_upgraded_containers(&mut containers).unwrap();
        assert!(!kept);
        assert!(containers.is_empty());
    }

    #[tokio::test]
    async fn load_upgraded_containers_set_returns_empty_if_missing() {
        let test_dir = env::temp_dir().join("upgraded_empty_set");

        fs::create_dir_all(&test_dir).unwrap();

        let file_path = test_dir.join(".upgraded_containers");
        let set = load_upgraded_containers_set(file_path).await.unwrap();

        fs::remove_dir_all(&test_dir).unwrap();

        assert_eq!(set.len(), 0);
    }

    #[tokio::test]
    async fn load_upgraded_containers_set_parses_lines() {
        let test_dir = env::temp_dir().join("upgraded_set");
        fs::create_dir_all(&test_dir).unwrap();

        let file_path = test_dir.join(".upgraded_containers");
        fs::write(&file_path, "validator1_cl\nvalidator2_el\nvalidator3_cl\n").unwrap();

        let set = load_upgraded_containers_set(file_path).await.unwrap();

        fs::remove_dir_all(&test_dir).unwrap();

        assert_eq!(set.len(), 3);
        assert!(set.contains("validator1_cl"));
        assert!(set.contains("validator2_el"));
        assert!(set.contains("validator3_cl"));
    }

    #[tokio::test]
    async fn persist_upgraded_containers_writes_expected_lines() {
        let test_dir = env::temp_dir().join("persist_upgraded_write");
        fs::create_dir_all(&test_dir).unwrap();

        let file_path = test_dir.join(".upgraded_containers");
        let containers = vec!["val1_cl".to_string(), "val2_el".to_string()];
        persist_upgraded_containers(&file_path, containers)
            .await
            .unwrap();

        let contents = fs::read_to_string(file_path).unwrap();

        fs::remove_dir_all(&test_dir).unwrap();

        assert_eq!(contents, "val1_cl\nval2_el\n");
    }

    #[tokio::test]
    async fn persist_upgraded_containers_overwrites_existing_file() {
        let test_dir = env::temp_dir().join("persist_upgraded_overwrite");
        fs::create_dir_all(&test_dir).unwrap();

        let file_path = test_dir.join(".upgraded_containers");
        fs::write(&file_path, "val1_cl\n").unwrap();

        let containers = vec!["val1_cl".to_string(), "val2_cl".to_string()];
        persist_upgraded_containers(&file_path, containers)
            .await
            .unwrap();

        let contents = fs::read_to_string(file_path).unwrap();

        fs::remove_dir_all(&test_dir).unwrap();

        assert_eq!(contents, "val1_cl\nval2_cl\n");
    }

    #[test]
    fn from_str_upgrade_has_no_time_off() {
        let p = Perturbation::from_str("upgrade").unwrap();
        match p {
            Perturbation::Upgrade { targets, time_off } => {
                assert!(targets.is_empty());
                assert!(time_off.is_none());
            }
            _ => panic!("expected Perturbation::Upgrade"),
        }
    }

    fn chaos_with(perturbations: Vec<Perturbation>) -> Perturbation {
        Perturbation::Chaos {
            targets: Vec::new(),
            duration: Duration::ZERO,
            perturbations,
            min_wait: Duration::ZERO,
            max_wait: Duration::ZERO,
            max_targets: None,
        }
    }

    #[test]
    fn signer_targets_support_kill_pause_and_restart() {
        let action = chaos_with(vec![
            Perturbation::from_str("kill").unwrap(),
            Perturbation::from_str("pause").unwrap(),
            Perturbation::from_str("restart").unwrap(),
        ]);

        assert!(action.supports_signer_targets());
    }

    #[test]
    fn signer_targets_reject_disconnect_and_upgrade() {
        let disconnect = Perturbation::from_str("disconnect").unwrap();
        let upgrade = Perturbation::from_str("upgrade").unwrap();

        assert!(!disconnect.supports_signer_targets());
        assert!(!upgrade.supports_signer_targets());
        assert!(!chaos_with(vec![disconnect]).supports_signer_targets());
        assert!(!chaos_with(vec![upgrade]).supports_signer_targets());
    }

    #[test]
    fn rand_duration_returns_value_within_range() {
        let mut rng = StdRng::seed_from_u64(42);
        let min = Duration::from_secs(10);
        let max = Duration::from_secs(20);
        let result = rand_duration(&mut rng, min, max);
        assert!(result >= min && result <= max);
    }

    #[test]
    fn rand_duration_with_equal_min_max() {
        let mut rng = StdRng::seed_from_u64(42);
        let d = Duration::from_secs(5);
        let result = rand_duration(&mut rng, d, d);
        assert_eq!(result, d);
    }

    #[test]
    fn rand_duration_with_min_greater_than_max_returns_min() {
        let mut rng = StdRng::seed_from_u64(42);
        let min = Duration::from_secs(30);
        let max = Duration::from_secs(10);
        let result = rand_duration(&mut rng, min, max);
        assert_eq!(result, min);
    }

    #[test]
    fn rand_duration_is_deterministic_for_same_seed() {
        let min = Duration::from_secs(1);
        let max = Duration::from_secs(100);
        let mut rng_a = StdRng::seed_from_u64(99);
        let mut rng_b = StdRng::seed_from_u64(99);
        let a = rand_duration(&mut rng_a, min, max);
        let b = rand_duration(&mut rng_b, min, max);
        assert_eq!(a, b);
    }

    #[test]
    fn rand_duration_varies_with_different_seeds() {
        let min = Duration::from_secs(1);
        let max = Duration::from_secs(1000);
        let mut rng_a = StdRng::seed_from_u64(1);
        let mut rng_b = StdRng::seed_from_u64(2);
        let a = rand_duration(&mut rng_a, min, max);
        let b = rand_duration(&mut rng_b, min, max);
        assert_ne!(a, b);
    }

    #[test]
    fn rand_duration_advances_rng_state() {
        let mut rng = StdRng::seed_from_u64(42);
        let min = Duration::from_secs(1);
        let max = Duration::from_secs(1000);
        let a = rand_duration(&mut rng, min, max);
        let b = rand_duration(&mut rng, min, max);
        assert_ne!(a, b);
    }

    #[test]
    fn chaos_target_limit_applies_cluster_and_cli_caps() {
        assert_eq!(chaos_target_limit(3, 12, None), 3);
        assert_eq!(chaos_target_limit(3, 12, Some(2)), 2);
        assert_eq!(chaos_target_limit(3, 12, Some(10)), 3);
        assert_eq!(chaos_target_limit(20, 12, None), 8);
    }

    #[test]
    fn chaos_target_limit_keeps_a_target_for_small_testnets() {
        assert_eq!(chaos_target_limit(2, 1, None), 1);
    }
}

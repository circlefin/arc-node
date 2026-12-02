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

use std::fmt::Debug;
use std::future::Future;
use std::time::Duration;

use tracing::warn;

use arc_consensus_types::Height;
use malachitebft_app_channel::{ConsensusRequest, NetworkRequest};

use crate::request::{AppRequest, Status};
use crate::rpc::types::{RpcAppStatus, RpcConsensusStateDump, RpcNetworkStateDump};

use crate::utils::body_cap::read_body_limited;

use super::super::bundle::{RecordCategory, TelemetryRecord};
use super::super::records::{TelemetryAppStatus, TelemetryMetricsScrape, TelemetryNetworkState};
use super::{CollectError, NodeCollector};

/// Per-collect deadline for actor API dumps and the loopback metrics scrape —
/// independent of the ingest client's request timeout.
const COLLECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Reject metrics scrapes larger than this so a runaway `/metrics` cannot be
/// re-encoded, signed, and POSTed every poll interval.
const MAX_METRICS_SCRAPE_BYTES: usize = 4 * 1024 * 1024;

impl NodeCollector {
    pub(super) async fn consensus_state_record(
        &self,
        height: Height,
    ) -> Result<TelemetryRecord, CollectError> {
        let state = await_actor_dump(
            ConsensusRequest::dump_state(&self.tx_consensus_req),
            "consensus state dump",
        )
        .await?;
        let Some(state) = state else {
            return Err(CollectError::ApiUnavailable);
        };
        TelemetryRecord::new(
            RecordCategory::ConsensusState,
            height.as_u64(),
            &RpcConsensusStateDump::from(&state),
        )
        .map_err(CollectError::from)
    }

    pub(super) async fn network_state_record(
        &self,
        height: Height,
    ) -> Result<TelemetryRecord, CollectError> {
        let state = await_actor_dump(
            NetworkRequest::dump_state(&self.tx_network_req),
            "network state dump",
        )
        .await?;
        let Some(state) = state else {
            return Err(CollectError::ApiUnavailable);
        };
        let payload = TelemetryNetworkState::from(RpcNetworkStateDump::from(state));
        TelemetryRecord::new(RecordCategory::NetworkState, height.as_u64(), &payload)
            .map_err(CollectError::from)
    }

    async fn fetch_status(&self) -> Result<Status, CollectError> {
        await_actor_dump(AppRequest::get_status(&self.tx_app_req), "status request").await
    }

    pub(super) async fn status_record(
        &self,
        height: Height,
    ) -> Result<TelemetryRecord, CollectError> {
        let status = self.fetch_status().await?;
        let payload = TelemetryAppStatus::from(RpcAppStatus::from(status));
        TelemetryRecord::new(RecordCategory::Status, height.as_u64(), &payload)
            .map_err(CollectError::from)
    }

    pub(super) async fn metrics_record(
        &self,
        height: Height,
    ) -> Result<TelemetryRecord, CollectError> {
        let response = match self
            .http
            .get(&self.metrics_url)
            .timeout(COLLECT_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                warn!(error = %e, url = %self.metrics_url, "telemetry: metrics scrape failed");
                return Err(CollectError::ApiUnavailable);
            }
        };

        if !response.status().is_success() {
            warn!(
                status = %response.status(),
                url = %self.metrics_url,
                "telemetry: metrics scrape returned non-success"
            );
            return Err(CollectError::ApiUnavailable);
        }

        let body = match read_body_limited(response, MAX_METRICS_SCRAPE_BYTES).await {
            Ok(Some(body)) => String::from_utf8_lossy(&body).into_owned(),
            Ok(None) => {
                warn!(
                    max_bytes = MAX_METRICS_SCRAPE_BYTES,
                    "telemetry: metrics scrape exceeded size cap; skipping API record"
                );
                return Err(CollectError::ApiUnavailable);
            }
            Err(e) => {
                warn!(error = %e, "telemetry: metrics body read failed");
                return Err(CollectError::ApiUnavailable);
            }
        };

        TelemetryRecord::new(
            RecordCategory::Metrics,
            height.as_u64(),
            &TelemetryMetricsScrape { body },
        )
        .map_err(CollectError::from)
    }
}

/// Await an actor dump under [`COLLECT_TIMEOUT`], mapping errors/timeouts to
/// [`CollectError::ApiUnavailable`].
async fn await_actor_dump<T, E, Fut>(fut: Fut, label: &'static str) -> Result<T, CollectError>
where
    Fut: Future<Output = Result<T, E>>,
    E: Debug,
{
    match tokio::time::timeout(COLLECT_TIMEOUT, fut).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => {
            warn!(error = ?e, label, "telemetry actor dump failed");
            Err(CollectError::ApiUnavailable)
        }
        Err(_) => Err(CollectError::ApiUnavailable),
    }
}

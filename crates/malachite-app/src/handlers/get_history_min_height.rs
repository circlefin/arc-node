// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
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

use alloy_rpc_types_eth::BlockNumberOrTag;
use tracing::{debug, error, warn};

use arc_consensus_types::Height;
use arc_eth_engine::engine::{Engine, EthereumAPI};
use malachitebft_app_channel::Reply;

use crate::handlers::history_window::read_history_window;
use crate::state::State;
use crate::store::Store;

/// Handles the `GetHistoryMinHeight` message from the consensus engine.
///
/// This is called when the consensus engine requests the minimum height of the application's
/// history. The application retrieves the certificate-history floor from the consensus store and
/// the earliest available block from the execution layer, taking the maximum of the two as the
/// floor. If a target halt height is configured and is less than the latest height, it further
/// caps the minimum height to the target halt height. This ensures that the consensus engine does
/// not request history at heights where either the CL store or EL no longer has data, and does not
/// go below the configured halt height which typically corresponds to a hard fork at the
/// consensus level.
///
/// The lookup runs in a separate task, so that a slow store or EL does not delay the main
/// application loop. A CL store read error replies with height 0, the same as an empty store.
pub fn handle(state: &State, engine: &Engine, reply: Reply<Height>) {
    let store = state.store().clone();
    let engine = engine.clone();
    let metrics = state.metrics().clone();
    let halt_height = state.env_config().halt_height;

    tokio::spawn(async move {
        let _guard = metrics.start_msg_process_timer("GetHistoryMinHeight");
        let lookup = lookup_history_min_height(&store, engine.eth.as_ref(), halt_height);
        serve_history_min_height(reply, lookup).await;
    });
}

/// Run `lookup` and send the result on `reply`.
///
/// Value sync closes `reply` when it stops waiting for the answer. The lookup then stops.
async fn serve_history_min_height<F>(mut reply: Reply<Height>, lookup: F)
where
    F: Future<Output = Height>,
{
    let min_height = tokio::select! {
        biased;
        () = reply.closed() => {
            debug!("GetHistoryMinHeight: Value sync stopped waiting, stopping the lookup");
            return;
        }
        min_height = lookup => min_height,
    };

    if reply.send(min_height).is_err() {
        debug!("GetHistoryMinHeight: Value sync stopped waiting before the reply was sent");
    }
}

async fn lookup_history_min_height(
    store: &Store,
    eth: impl EthereumAPI,
    halt_height: Option<Height>,
) -> Height {
    let (cl_latest_height, cl_history_min_height) = match read_history_window(store).await {
        Ok(window) => window,
        Err(e) => {
            error!("GetHistoryMinHeight: Failed to read history window from the store: {e}");
            return Height::new(0);
        }
    };

    let el_earliest_height = match eth.get_block_by_number(BlockNumberOrTag::Earliest).await {
        Ok(Some(block)) => Height::new(block.block_number),
        Ok(None) => {
            warn!("EL returned no block for 'earliest', falling back to CL-only");
            cl_history_min_height
        }
        Err(e) => {
            warn!("Failed to get EL earliest block, falling back to CL-only: {e:#}");
            cl_history_min_height
        }
    };

    debug!(
        %cl_history_min_height,
        %el_earliest_height,
        %cl_latest_height,
        halt_height = halt_height.map(|h| h.to_string()).unwrap_or_else(|| "None".to_string()),
        "History bounds"
    );

    get_history_min_height(
        cl_history_min_height,
        el_earliest_height,
        cl_latest_height,
        halt_height,
    )
}

pub fn get_history_min_height(
    cl_history_min_height: Height,
    el_earliest_height: Height,
    cl_latest_height: Height,
    target_halt_height: Option<Height>,
) -> Height {
    let floor = cl_history_min_height.max(el_earliest_height);

    if let Some(halt_height) = target_halt_height
        && halt_height < cl_latest_height
    {
        floor.max(halt_height)
    } else {
        floor
    }
}

#[cfg(test)]
mod tests {
    use arc_consensus_types::BlockHash;
    use arc_eth_engine::json_structures::ExecutionBlock;

    use crate::state::open_state_with_halt;

    use super::*;

    const fn h(n: u64) -> Height {
        Height::new(n)
    }

    fn el_with_earliest(
        earliest: eyre::Result<Option<u64>>,
    ) -> arc_eth_engine::mocks::MockEthereumAPI {
        let mut eth = arc_eth_engine::mocks::MockEthereumAPI::new();
        eth.expect_get_block_by_number()
            .withf(|block| *block == BlockNumberOrTag::Earliest)
            .return_once(move |_| {
                earliest.map(|number| {
                    number.map(|block_number| ExecutionBlock {
                        block_hash: BlockHash::repeat_byte(1),
                        block_number,
                        parent_hash: BlockHash::repeat_byte(0),
                        timestamp: 0,
                    })
                })
            });
        eth
    }

    #[tokio::test]
    async fn serve_history_min_height_sends_lookup_result() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        serve_history_min_height(tx, async { h(42) }).await;
        assert_eq!(rx.await.expect("reply"), h(42));
    }

    #[tokio::test]
    async fn serve_history_min_height_stops_lookup_when_reply_closes() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();

        let lookup = async move {
            let _ = started_tx.send(());
            std::future::pending::<Height>().await
        };
        let task = tokio::spawn(serve_history_min_height(tx, lookup));

        started_rx.await.expect("lookup started");
        drop(rx);
        task.await.expect("serve task stops without panicking");
    }

    #[tokio::test]
    async fn lookup_history_min_height_uses_el_earliest_above_cl_floor() {
        let (state, _dir) = open_state_with_halt(None).await;
        let min_height =
            lookup_history_min_height(state.store(), el_with_earliest(Ok(Some(7))), None).await;
        assert_eq!(min_height, h(7));
    }

    #[tokio::test]
    async fn lookup_history_min_height_falls_back_to_cl_when_el_fails() {
        let (state, _dir) = open_state_with_halt(None).await;
        state
            .store()
            .advance_history_min_height(h(5))
            .await
            .expect("advance CL floor");
        let min_height = lookup_history_min_height(
            state.store(),
            el_with_earliest(Err(eyre::eyre!("EL unavailable"))),
            None,
        )
        .await;
        assert_eq!(min_height, h(5));
    }

    #[test]
    fn test_get_history_min_height() {
        // No halt height configured, CL and EL agree
        assert_eq!(get_history_min_height(h(10), h(10), h(100), None), h(10));

        // Halt height greater than max decided block height
        assert_eq!(
            get_history_min_height(h(10), h(10), h(100), Some(h(150))),
            h(10)
        );

        // Halt height less than max decided block height, but greater than earliest height
        assert_eq!(
            get_history_min_height(h(10), h(10), h(100), Some(h(50))),
            h(50)
        );

        // Halt height less than both max decided block height and earliest height
        assert_eq!(
            get_history_min_height(h(60), h(60), h(100), Some(h(50))),
            h(60)
        );
    }

    #[test]
    fn test_el_earliest_higher_than_cl() {
        // EL has pruned blocks, so its earliest is higher than CL's
        assert_eq!(get_history_min_height(h(10), h(50), h(100), None), h(50));
    }

    #[test]
    fn test_cl_earliest_higher_than_el() {
        // CL earliest is higher than EL earliest
        assert_eq!(get_history_min_height(h(50), h(10), h(100), None), h(50));
    }

    #[test]
    fn test_el_earliest_with_halt_height() {
        // EL earliest (50) > halt height (30), halt height < latest (100)
        // floor = max(10, 50) = 50, then max(50, 30) = 50
        assert_eq!(
            get_history_min_height(h(10), h(50), h(100), Some(h(30))),
            h(50)
        );

        // EL earliest (20) < halt height (50), halt height < latest (100)
        // floor = max(10, 20) = 20, then max(20, 50) = 50
        assert_eq!(
            get_history_min_height(h(10), h(20), h(100), Some(h(50))),
            h(50)
        );
    }

    #[test]
    fn test_halt_height_equals_latest_height() {
        // halt_height == cl_latest_height: halt has not been passed yet, so it is ignored
        assert_eq!(
            get_history_min_height(h(10), h(10), h(100), Some(h(100))),
            h(10)
        );
    }
}

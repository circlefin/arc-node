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

//! RPC Peers
//!
//! Maps RPC endpoints to malachite PeerIds. Each RPC endpoint is treated
//! as a "peer" that malachite's sync actor can request blocks from.
//! Height updates travel as `NetworkEvent::Status` from the WebSocket
//! subscription task; this map only resolves an endpoint to a peer id.

use std::collections::HashMap;

use multihash::Multihash;
use sha3::{Digest, Keccak256};
use tracing::info;
use url::Url;

use arc_consensus_types::rpc_sync::SyncEndpointUrl;
use malachitebft_peer::PeerId;

/// RPC peer information
#[derive(Debug, Clone)]
pub struct RpcPeer {
    /// HTTP RPC endpoint URL
    pub http_url: Url,
    /// Derived PeerId for this endpoint
    pub peer_id: PeerId,
    /// WebSocket RPC endpoint URL
    pub ws_url: Url,
}

impl RpcPeer {
    /// Create a new RPC peer from an endpoint URL
    pub fn new(url: SyncEndpointUrl) -> Self {
        let peer_id = url_to_peer_id(url.http());

        Self {
            http_url: url.http().clone(),
            peer_id,
            ws_url: url.websocket(),
        }
    }
}

/// Collection of RPC peers
#[derive(Debug, Clone)]
pub struct RpcPeers {
    /// Map from PeerId to RpcPeer
    peers: HashMap<PeerId, RpcPeer>,
}

impl RpcPeers {
    /// Create a new RpcPeers collection from a list of endpoint URLs
    pub fn new(endpoints: Vec<SyncEndpointUrl>) -> Self {
        let mut peers = HashMap::new();

        for url in endpoints {
            let peer = RpcPeer::new(url);
            info!(
                peer_id = %peer.peer_id,
                http_url = %peer.http_url,
                ws_url = %peer.ws_url,
                "Added RPC peer"
            );
            peers.insert(peer.peer_id, peer);
        }

        Self { peers }
    }

    /// Get all peers
    pub fn all(&self) -> impl Iterator<Item = &RpcPeer> {
        self.peers.values()
    }

    /// Get the HTTP URL for a PeerId
    pub fn url_for_peer(&self, peer_id: &PeerId) -> Option<&Url> {
        self.peers.get(peer_id).map(|p| &p.http_url)
    }
}

/// Derive a PeerId from an endpoint URL
///
/// Uses Keccak256 hash of the URL to create a deterministic PeerId.
/// This ensures the same URL always maps to the same PeerId.
fn url_to_peer_id(url: &Url) -> PeerId {
    // Hash the URL to get 32 bytes
    let mut hasher = Keccak256::new();
    hasher.update(url.as_str().as_bytes());
    let hash = hasher.finalize();

    // Create PeerId using identity multihash format:
    // [0x00, 0x20] = identity hash code + 32 byte length
    // followed by 32 bytes of hash
    let multihash = Multihash::wrap(0x00, &hash[..32]).expect("Valid multihash from URL hash");
    PeerId::from_multihash(multihash).expect("Valid peer ID from multihash")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url_to_peer_id_deterministic() {
        let url = Url::parse("http://localhost:8545").unwrap();
        let peer_id1 = url_to_peer_id(&url);
        let peer_id2 = url_to_peer_id(&url);
        assert_eq!(peer_id1, peer_id2);
    }

    #[test]
    fn test_url_to_peer_id_different_urls() {
        let peer_id1 = url_to_peer_id(&"http://localhost:8545".parse().unwrap());
        let peer_id2 = url_to_peer_id(&"http://localhost:8546".parse().unwrap());
        assert_ne!(peer_id1, peer_id2);
    }

    #[test]
    fn test_rpc_peers_creation() {
        let endpoints = vec![
            "http://localhost:8545".parse().unwrap(),
            "http://localhost:8546".parse().unwrap(),
        ];
        let peers = RpcPeers::new(endpoints.clone());

        assert_eq!(peers.all().count(), 2);
        for endpoint in &endpoints {
            let peer_id = url_to_peer_id(endpoint.http());
            assert_eq!(peers.url_for_peer(&peer_id), Some(endpoint.http()));
        }
    }
}

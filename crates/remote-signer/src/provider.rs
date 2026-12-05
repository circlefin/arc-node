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

//! Remote signing provider for Malachite consensus

use std::sync::Arc;

use async_trait::async_trait;
use eyre::eyre;

use malachitebft_core_types::{
    Context, Round, SignedExtension, SignedProposal, SignedVote, ValidatorProof,
    VoteExtensionScope, VoteType,
};
use malachitebft_signing::{Error as SigningError, Signer, VerificationResult, Verifier};

use arc_consensus_types::signing::{
    ArcVerifier, PublicKey, Signature as ConsensusSignature, SigningMetadata, SigningProvider,
    WatermarkTuple,
};
use arc_consensus_types::{ArcContext, Height, Proposal, Vote, B256};
use tokio::sync::RwLock;

use crate::client::RemoteSignerClient;
use crate::config::RemoteSigningConfig;
use crate::error::RemoteSigningError;
use crate::metrics::RemoteSigningMetrics;

/// Remote signing provider for Malachite consensus
///
/// This provider bridges between the async RemoteSignerClient and the sync SigningProvider trait.
pub struct RemoteSigningProvider {
    pub(crate) client: RemoteSignerClient,
    public_key_cache: Arc<RwLock<Option<PublicKey>>>,
}

/// Convert raw signature bytes to Ed25519 consensus signature
pub fn bytes_to_signature(signature_bytes: &[u8]) -> Result<ConsensusSignature, SigningError> {
    if signature_bytes.len() == 64 {
        let mut sig_array = [0u8; 64];
        sig_array.copy_from_slice(signature_bytes);
        Ok(ConsensusSignature::from_bytes(sig_array))
    } else {
        Err(SigningError::from_source(eyre!(
            "Invalid signature length: expected 64 bytes, got {}",
            signature_bytes.len()
        )))
    }
}

// Async methods implementation
impl RemoteSigningProvider {
    /// Create a new consensus remote signing provider.
    ///
    /// Fetches the public key from the signer and caches it. When the configuration sets
    /// `expected_public_key`, a different key returns [`RemoteSigningError::PublicKeyMismatch`].
    pub async fn new(config: RemoteSigningConfig) -> Result<Self, RemoteSigningError> {
        let client = RemoteSignerClient::new(config).await?;

        let provider = Self {
            client,
            public_key_cache: Arc::new(RwLock::new(None)),
        };

        provider.public_key().await?;

        Ok(provider)
    }

    /// Get the public key, using cache if available
    pub async fn public_key(&self) -> Result<PublicKey, RemoteSigningError> {
        // Check cache first
        {
            let cache = self.public_key_cache.read().await;
            if let Some(cached_key) = cache.as_ref() {
                return Ok(*cached_key);
            }
        }

        // Take the lock on the cache
        let mut cache = self.public_key_cache.write().await;

        // Double-check after acquiring write lock
        if let Some(cached_key) = cache.as_ref() {
            return Ok(*cached_key);
        }

        // Fetch from external service using the async method
        let public_key_bytes = self.client.get_public_key().await?;
        let public_key_array: [u8; 32] = public_key_bytes.try_into().map_err(|pk| {
            RemoteSigningError::InvalidResponse(format!(
                "Invalid public key bytes from signer: expected 32 bytes, got 0x{}",
                hex::encode(pk)
            ))
        })?;
        let public_key = PublicKey::from_bytes(public_key_array).map_err(|e| {
            RemoteSigningError::InvalidResponse(format!(
                "Invalid public key bytes from signer: {e}"
            ))
        })?;

        if let Some(expected_public_key) = self.client.config().expected_public_key {
            if public_key != expected_public_key {
                return Err(RemoteSigningError::PublicKeyMismatch {
                    expected: B256::from(*expected_public_key.as_bytes()),
                    actual: B256::from(*public_key.as_bytes()),
                });
            }
        }

        // Update cache
        *cache = Some(public_key);

        Ok(public_key)
    }

    /// Clear the public key cache
    pub async fn clear_cache(&self) {
        let mut cache = self.public_key_cache.write().await;
        *cache = None;
    }

    /// Get the client configuration
    pub fn config(&self) -> &RemoteSigningConfig {
        self.client.config()
    }

    /// Get the client metrics
    pub fn metrics(&self) -> &RemoteSigningMetrics {
        self.client.metrics()
    }

    /// Sign bytes once without the production retry loop (telemetry best-effort path).
    pub async fn sign_bytes_once(
        &self,
        bytes: &[u8],
        metadata: SigningMetadata,
    ) -> Result<ConsensusSignature, SigningError> {
        let signature_bytes = self
            .client
            .sign_message_once(bytes, metadata)
            .await
            .map_err(SigningError::from_source)?;

        bytes_to_signature(&signature_bytes)
    }

    /// The retrying signing path, for every kind. Its no-retry counterpart is
    /// [`Self::sign_bytes_once`].
    async fn sign_with_metadata(
        &self,
        bytes: &[u8],
        metadata: SigningMetadata,
    ) -> Result<ConsensusSignature, SigningError> {
        let signature_bytes = self
            .client
            .sign_message(bytes, metadata)
            .await
            // Every variant collapses to an opaque SigningError here. The watermarked
            // kinds take `sign_refusable` instead, which can report a refusal; the
            // kinds left on this path have no way to express one.
            .map_err(SigningError::from_source)?;

        bytes_to_signature(&signature_bytes)
    }

    /// The signing path for a message consensus can abstain on.
    ///
    /// A [`SignerFailureClass::Watermark`] answer is a refusal, not a failure. It is
    /// reported as `Ok(None)` so the driver abstains. Every other class keeps its
    /// meaning and stays an `Err`.
    ///
    /// The three watermark codes are already counted apart by
    /// [`RemoteSigningMetrics::record_watermark_outcome`] on the client path.
    async fn sign_refusable(
        &self,
        bytes: &[u8],
        metadata: SigningMetadata,
    ) -> Result<Option<ConsensusSignature>, SigningError> {
        match self.client.sign_message(bytes, metadata).await {
            Ok(signature_bytes) => bytes_to_signature(&signature_bytes).map(Some),
            Err(e) => refusal_or_failure(e),
        }
    }
}

/// Resolve a signing failure for a message consensus can abstain on.
///
/// Split from the I/O so the mapping can be tested without a signer.
fn refusal_or_failure<T>(error: RemoteSigningError) -> Result<Option<T>, SigningError> {
    if error.is_watermark() {
        Ok(None)
    } else {
        Err(SigningError::from_source(error))
    }
}

/// Build the watermark tuple for a consensus message.
///
/// Rejects a nil round and height 0, neither of which the contract can encode.
/// Neither is reachable for a message consensus signs: consensus starts at height 1,
/// and every round reaching here is a defined round — on the vote and proposal paths
/// `to_sign_bytes` asserts that first, and a streamed proposal takes its round from
/// the block being streamed.
///
/// Runs under V1 too, where the metadata is then discarded.
fn watermark_tuple(height: Height, round: Round) -> Result<WatermarkTuple, SigningError> {
    WatermarkTuple::new(height.as_u64(), round.as_i64()).map_err(SigningError::from_source)
}

/// Derive the signing metadata for a vote.
///
/// Split out so the kind mapping is testable: prevote and precommit have
/// independent watermarks, so transposing them would make the signer refuse a
/// validator's own precommit as an equivocation.
fn metadata_for_vote(vote: &Vote) -> Result<SigningMetadata, SigningError> {
    let tuple = watermark_tuple(vote.height, vote.round)?;

    Ok(match vote.typ {
        VoteType::Prevote => SigningMetadata::Prevote(tuple),
        VoteType::Precommit => SigningMetadata::Precommit(tuple),
    })
}

fn metadata_for_proposal(proposal: &Proposal) -> Result<SigningMetadata, SigningError> {
    Ok(SigningMetadata::Proposal(watermark_tuple(
        proposal.height,
        proposal.round,
    )?))
}

impl Clone for RemoteSigningProvider {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            public_key_cache: Arc::clone(&self.public_key_cache),
        }
    }
}

#[async_trait]
impl Signer<ArcContext> for RemoteSigningProvider {
    async fn sign_vote(&self, vote: Vote) -> Result<Option<SignedVote<ArcContext>>, SigningError> {
        // to_sign_bytes asserts on a nil round; keep it first so that stays a panic.
        let vote_bytes = vote.to_sign_bytes();
        let metadata = metadata_for_vote(&vote)?;

        Ok(self
            .sign_refusable(&vote_bytes, metadata)
            .await?
            .map(|signature| SignedVote::new(vote, signature)))
    }

    async fn sign_proposal(
        &self,
        proposal: Proposal,
    ) -> Result<Option<SignedProposal<ArcContext>>, SigningError> {
        // to_sign_bytes asserts on a nil round; keep it first so that stays a panic.
        let proposal_bytes = proposal.to_sign_bytes();
        let metadata = metadata_for_proposal(&proposal)?;

        Ok(self
            .sign_refusable(&proposal_bytes, metadata)
            .await?
            .map(|signature| SignedProposal::new(proposal, signature)))
    }

    async fn sign_vote_extension(
        &self,
        _scope: VoteExtensionScope<ArcContext>,
        _extension: <ArcContext as Context>::Extension,
    ) -> Result<SignedExtension<ArcContext>, SigningError> {
        unreachable!("Vote extensions are not supported in Arc");
    }

    async fn sign_validator_proof(
        &self,
        public_key: Vec<u8>,
        peer_id: Vec<u8>,
    ) -> Result<ValidatorProof<ArcContext>, SigningError> {
        // Binds a consensus key to a libp2p peer id at network setup. Not watermarked.
        let signing_bytes = ValidatorProof::<ArcContext>::signing_bytes(&public_key, &peer_id);
        let signature = self
            .sign_with_metadata(&signing_bytes, SigningMetadata::ValidatorProof)
            .await?;

        Ok(ValidatorProof::new(public_key, peer_id, signature))
    }
}

/// Verification needs no private key, so each method here uses [`ArcVerifier`] and never reaches the
/// remote signer. A remote-signer validator then checks a signature exactly as a local-key one does,
/// including the nil-round guard that keeps wire data away from the assert in `to_sign_bytes`.
#[async_trait]
impl Verifier<ArcContext> for RemoteSigningProvider {
    async fn verify_signed_vote(
        &self,
        vote: &Vote,
        signature: &ConsensusSignature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        ArcVerifier
            .verify_signed_vote(vote, signature, public_key)
            .await
    }

    async fn verify_signed_proposal(
        &self,
        proposal: &Proposal,
        signature: &ConsensusSignature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        ArcVerifier
            .verify_signed_proposal(proposal, signature, public_key)
            .await
    }

    async fn verify_signed_vote_extension(
        &self,
        scope: &VoteExtensionScope<ArcContext>,
        extension: &<ArcContext as Context>::Extension,
        signature: &ConsensusSignature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        ArcVerifier
            .verify_signed_vote_extension(scope, extension, signature, public_key)
            .await
    }

    async fn verify_validator_proof(
        &self,
        proof: &ValidatorProof<ArcContext>,
    ) -> Result<VerificationResult, SigningError> {
        ArcVerifier.verify_validator_proof(proof).await
    }
}

#[async_trait]
impl SigningProvider<ArcContext> for RemoteSigningProvider {
    async fn sign_proposal_parts(
        &self,
        hash: &[u8],
        height: Height,
        round: Round,
    ) -> Result<Option<ConsensusSignature>, SigningError> {
        let metadata = SigningMetadata::ProposalParts(watermark_tuple(height, round)?);

        self.sign_refusable(hash, metadata).await
    }

    /// Verification is local — it needs only the public key, so it never involves
    /// the remote signer.
    async fn verify_signed_bytes(
        &self,
        bytes: &[u8],
        signature: &ConsensusSignature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        Ok(VerificationResult::from_bool(
            public_key
                .verify(bytes, signature)
                .inspect_err(|e| {
                    use base64::Engine;
                    tracing::error!(
                        signature =
                            base64::engine::general_purpose::STANDARD.encode(signature.to_bytes()),
                        public_key = format!("0x{}", hex::encode(public_key.as_bytes())),
                        "Signature verification failed: {e}"
                    );
                })
                .is_ok(),
        ))
    }
}

#[cfg(test)]
mod metadata_derivation {
    use super::*;

    use arc_consensus_types::{Address, BlockHash, Value, ValueId};
    use malachitebft_core_types::NilOrVal;

    fn vote(typ: VoteType, height: u64, round: u32) -> Vote {
        let value = NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0xAB)));
        let address = Address::repeat_byte(0x01);

        match typ {
            VoteType::Prevote => {
                Vote::new_prevote(Height::new(height), Round::new(round), value, address)
            }
            VoteType::Precommit => {
                Vote::new_precommit(Height::new(height), Round::new(round), value, address)
            }
        }
    }

    /// Prevote and precommit have independent watermarks, so transposing these two
    /// arms would make the signer answer a validator's own precommit at a tuple it
    /// already prevoted with `WatermarkViolation` — equivocating against itself.
    #[test]
    fn vote_kinds_are_never_interchanged() {
        let prevote = metadata_for_vote(&vote(VoteType::Prevote, 9, 2)).expect("valid vote");
        let precommit = metadata_for_vote(&vote(VoteType::Precommit, 9, 2)).expect("valid vote");

        assert!(matches!(prevote, SigningMetadata::Prevote(_)));
        assert!(matches!(precommit, SigningMetadata::Precommit(_)));
    }

    #[test]
    fn vote_metadata_takes_the_tuple_from_the_vote() {
        let metadata = metadata_for_vote(&vote(VoteType::Prevote, 12, 4)).expect("valid vote");
        let tuple = metadata.tuple().expect("prevote is watermarked");

        assert_eq!(tuple.height(), 12);
        assert_eq!(tuple.round(), 4);
    }

    #[test]
    fn proposal_metadata_takes_the_tuple_from_the_proposal() {
        let proposal = Proposal::new(
            Height::new(15),
            Round::new(0),
            Value::new(BlockHash::repeat_byte(0xCD)),
            Round::Nil,
            Address::repeat_byte(0x02),
        );

        let metadata = metadata_for_proposal(&proposal).expect("valid proposal");
        let tuple = metadata.tuple().expect("proposal is watermarked");

        assert!(matches!(metadata, SigningMetadata::Proposal(_)));
        assert_eq!(tuple.height(), 15);
        assert_eq!(tuple.round(), 0);
    }

    #[test]
    fn a_nil_round_cannot_be_watermarked() {
        // Reached only if a caller bypasses `to_sign_bytes`, whose assert fires
        // first on the real signing paths.
        let mut nil_round_vote = vote(VoteType::Prevote, 9, 0);
        nil_round_vote.round = Round::Nil;

        assert!(metadata_for_vote(&nil_round_vote).is_err());
    }
}

#[cfg(test)]
mod refusal_mapping {
    use super::*;

    #[test]
    fn every_watermark_code_resolves_to_a_refusal() {
        // The signer answered, and declined. Consensus abstains for the round rather
        // than failing the actor, so each of these must be `Ok(None)` and not an error.
        for error in [
            RemoteSigningError::WatermarkStale("below watermark".into()),
            RemoteSigningError::WatermarkViolation("conflicting message".into()),
            RemoteSigningError::OtherReplicaSigned("other node signed".into()),
        ] {
            let rendered = error.to_string();
            let outcome = refusal_or_failure::<ConsensusSignature>(error);

            assert!(
                matches!(outcome, Ok(None)),
                "{rendered} is a refusal, not a failure"
            );
        }
    }

    #[test]
    fn a_signer_failure_is_not_a_refusal() {
        // `WatermarkIndeterminate` is the trap: it names the watermark but classifies
        // transient, because the signer gave no answer to abstain on.
        for error in [
            RemoteSigningError::Timeout("slow".into()),
            RemoteSigningError::ServiceUnavailable("down".into()),
            RemoteSigningError::WatermarkIndeterminate("no verdict".into()),
            RemoteSigningError::WatermarkUnconfirmed {
                retries: 3,
                detail: "still unknown".into(),
            },
            RemoteSigningError::Configuration("bad endpoint".into()),
            RemoteSigningError::Authentication("denied".into()),
        ] {
            let rendered = error.to_string();
            let outcome = refusal_or_failure::<ConsensusSignature>(error);

            assert!(
                outcome.is_err(),
                "{rendered} is a signer failure and must stay an error"
            );
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use arc_consensus_types::signing::PrivateKey;
    use arc_consensus_types::{Address, BlockHash, Height, Round, Value, ValueId};
    use malachitebft_core_types::{NilOrVal, VoteType};

    use super::*;

    #[test]
    fn test_bytes_to_signature_valid_length() {
        let valid_sig_bytes = [1u8; 64];

        let signature = bytes_to_signature(&valid_sig_bytes).unwrap();
        assert_eq!(signature.to_bytes(), valid_sig_bytes);
    }

    #[test]
    fn test_bytes_to_signature_invalid_length() {
        let short_sig = [1u8; 32];
        assert!(bytes_to_signature(&short_sig).is_err());

        let long_sig = [1u8; 128];
        assert!(bytes_to_signature(&long_sig).is_err());

        let empty_sig = [];
        assert!(bytes_to_signature(&empty_sig).is_err());
    }

    #[test]
    fn signing_provider_verify_flows() {
        let private_key = PrivateKey::generate(rand::thread_rng());
        let public_key = private_key.public_key();

        // Vote
        let vote = Vote {
            typ: VoteType::Prevote,
            height: Height::new(1),
            round: Round::new(0),
            value: NilOrVal::Val(ValueId::new(BlockHash::new([1u8; 32]))),
            validator_address: Address::new([2u8; 20]),
            extension: None,
        };
        let vote_bytes = vote.to_sign_bytes();
        let vote_sig = private_key.sign(&vote_bytes);
        assert!(public_key.verify(&vote_bytes, &vote_sig).is_ok());

        // Proposal
        let proposal = Proposal {
            height: Height::new(1),
            round: Round::new(0),
            value: Value::new(BlockHash::new([3u8; 32])),
            pol_round: Round::Nil,
            validator_address: Address::new([4u8; 20]),
        };
        let proposal_bytes = proposal.to_sign_bytes();
        let proposal_sig = private_key.sign(&proposal_bytes);
        assert!(public_key.verify(&proposal_bytes, &proposal_sig).is_ok());

        // Negative case: flip a byte in the vote signature
        let mut bad_sig_bytes = vote_sig.to_bytes();
        bad_sig_bytes[0] ^= 0x01;
        let bad_sig = ConsensusSignature::from_bytes(bad_sig_bytes);
        assert!(public_key.verify(&vote_bytes, &bad_sig).is_err());
    }
}

#[cfg(all(test, feature = "integration-remote-signer"))]
mod integration_tests {
    use std::thread;

    use arc_consensus_types::{Address, BlockHash, Height, Round, Value, ValueId};
    use malachitebft_core_types::{NilOrVal, VoteType};

    use crate::RemoteSigningError;

    use super::*;

    async fn create_provider() -> Result<RemoteSigningProvider, RemoteSigningError> {
        let config = RemoteSigningConfig::default();
        RemoteSigningProvider::new(config).await
    }

    fn create_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to create Tokio runtime")
    }

    #[tokio::test]
    async fn provider_creation_success() {
        let config = RemoteSigningConfig::default();
        let result = RemoteSigningProvider::new(config.clone()).await;

        assert!(
            result.is_ok(),
            "Provider creation should succeed in integration tests. \
             Please ensure the remote signer service is running at {}",
            config.endpoint
        );
    }

    #[tokio::test]
    async fn provider_creation_failure() {
        let config = RemoteSigningConfig::new("http://localhost:9999".to_string());
        let result = RemoteSigningProvider::new(config).await;

        assert!(
            result.is_err(),
            "provider creation must validate the signer"
        );
    }

    #[tokio::test]
    async fn provider_config_access() {
        let config = RemoteSigningConfig::default();
        let provider = RemoteSigningProvider::new(config)
            .await
            .expect("Failed to create provider");

        let provider_config = provider.config();
        assert_eq!(provider_config.endpoint, "http://127.0.0.1:10340");
    }

    #[tokio::test]
    async fn cache_operations() {
        let provider = create_provider().await.expect("Failed to create provider");

        // Test cache clearing - should not panic
        provider.clear_cache().await;

        // Verify cache is cleared by checking public key retrieval still works
        let public_key_result = provider.public_key().await;
        assert!(
            public_key_result.is_ok(),
            "Public key retrieval should work after cache clear"
        );
    }

    #[tokio::test]
    async fn public_key_caching() {
        let provider = create_provider().await.expect("Failed to create provider");

        // Construction fetches the key, so subsequent calls use the cache.
        let public_key1 = provider.public_key().await.unwrap();

        // Second call should use cache (we can't directly verify this in integration test,
        // but we can verify the keys are the same)
        let public_key2 = provider.public_key().await.unwrap();

        assert_eq!(public_key1, public_key2, "Cached key should match original");

        // Clear cache and fetch again
        provider.clear_cache().await;
        let public_key3 = provider.public_key().await.unwrap();

        assert_eq!(
            public_key1, public_key3,
            "Key after cache clear should match original"
        );
    }

    #[tokio::test]
    async fn signature_validation_workflow() {
        let provider = create_provider().await.expect("Failed to create provider");
        let public_key = provider
            .public_key()
            .await
            .expect("Failed to get public key");

        let message = b"test message for validation";

        let signature_bytes = provider
            .client
            .sign_message(message, SigningMetadata::ValidatorProof)
            .await
            .unwrap();
        let signature = bytes_to_signature(&signature_bytes).expect("Invalid signature");

        assert!(
            public_key.verify(message.as_slice(), &signature).is_ok(),
            "Self-signed signature should be valid"
        );
    }

    #[tokio::test]
    async fn tls_configuration() {
        let config = RemoteSigningConfig::default().with_tls(Some("/path/to/cert.pem".to_string()));

        assert!(config.enable_tls, "TLS should be enabled");
        assert_eq!(config.tls_cert_path, Some("/path/to/cert.pem".to_string()));
    }

    // Sync facade tests - testing the sync wrapper functionality
    #[test]
    fn sync_provider_creation() {
        let rt = create_runtime();
        let config = RemoteSigningConfig::default();

        let provider = rt.block_on(async { RemoteSigningProvider::new(config).await });

        assert!(
            provider.is_ok(),
            "Provider creation should succeed in integration tests"
        );
    }

    #[test]
    fn sync_public_key_retrieval() {
        let rt = create_runtime();
        let config = RemoteSigningConfig::default();

        let provider = rt
            .block_on(async { RemoteSigningProvider::new(config).await })
            .expect("Failed to create provider");

        // Test the async method through runtime
        let public_key = rt.block_on(provider.public_key());

        assert!(public_key.is_ok());
    }

    #[test]
    fn sync_message_signing() {
        let rt = create_runtime();
        let config = RemoteSigningConfig::default();

        let provider = rt
            .block_on(RemoteSigningProvider::new(config))
            .expect("Failed to create provider");

        let message = b"test message to sign";

        // Use the client's async method through runtime
        let signature = rt
            .block_on(
                provider
                    .client
                    .sign_message(message, SigningMetadata::ValidatorProof),
            )
            .expect("Failed to sign message");

        assert!(!signature.is_empty(), "Signature should not be empty");
        assert_eq!(signature.len(), 64, "Signature should be exactly 64 bytes");
    }

    #[test]
    fn sync_signature_validation() {
        let rt = create_runtime();
        let config = RemoteSigningConfig::default();

        let provider = rt
            .block_on(async { RemoteSigningProvider::new(config).await })
            .expect("Failed to create provider");

        let public_key = rt
            .block_on(provider.public_key())
            .expect("Failed to get public key");

        let message = b"test message for validation";

        let signature_bytes = rt
            .block_on(async {
                provider
                    .client
                    .sign_message(message, SigningMetadata::ValidatorProof)
                    .await
            })
            .expect("Failed to sign message");

        let signature = bytes_to_signature(&signature_bytes).expect("Invalid signature");
        assert!(
            public_key.verify(message.as_slice(), &signature).is_ok(),
            "Self-signed signature should be valid"
        );
    }

    #[test]
    fn sync_validate_with_specific_key() {
        let rt = create_runtime();
        let config = RemoteSigningConfig::default();

        let provider = rt
            .block_on(RemoteSigningProvider::new(config))
            .expect("Failed to create provider");

        let public_key = rt
            .block_on(provider.public_key())
            .expect("Failed to get public key");

        let message = b"test message";

        let signature_bytes = rt
            .block_on(async {
                provider
                    .client
                    .sign_message(message, SigningMetadata::ValidatorProof)
                    .await
            })
            .expect("Failed to sign message");

        assert_eq!(signature_bytes.len(), 64, "Signature should be 64 bytes");

        let signature = bytes_to_signature(&signature_bytes).expect("Invalid signature");
        assert!(
            public_key.verify(message.as_slice(), &signature).is_ok(),
            "Signature validation should succeed"
        );
    }

    #[test]
    fn sync_concurrent_operations() {
        let rt = create_runtime();
        let config = RemoteSigningConfig::default();

        let provider = rt
            .block_on(RemoteSigningProvider::new(config))
            .expect("Failed to create provider");

        // Test concurrent operations from multiple threads
        let handles: Vec<_> = (0..5)
            .map(|i| {
                let provider_clone = provider.clone();
                let rt_handle = rt.handle().clone();
                thread::spawn(move || {
                    let message = format!("test message {i}");
                    rt_handle.block_on(async move {
                        provider_clone
                            .client
                            .sign_message(message.as_bytes(), SigningMetadata::ValidatorProof)
                            .await
                    })
                })
            })
            .collect();

        // Collect all results
        let results: Vec<Result<Vec<u8>, _>> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();

        // Verify all signatures were successful
        for (i, result) in results.iter().enumerate() {
            assert!(result.is_ok(), "Signing should succeed for message {i}");
            let signature = result.as_ref().unwrap();
            assert!(!signature.is_empty(), "Signature {i} should not be empty");
        }
    }

    /// Test the signing/verify flows for the remote signing provider via the `Signer` and `Verifier` traits.
    #[tokio::test]
    async fn remote_signing_provider_sign_verify_flows() {
        use super::{Signer, Verifier};

        let provider = create_provider().await.expect("Failed to create provider");

        let public_key = provider
            .public_key()
            .await
            .expect("Failed to get public key");

        // Vote
        let vote = Vote {
            typ: VoteType::Prevote,
            height: Height::new(1),
            round: Round::new(0),
            value: NilOrVal::Val(ValueId::new(BlockHash::new([1u8; 32]))),
            validator_address: Address::new([2u8; 20]),
            extension: None,
        };
        let signed_vote = provider
            .sign_vote(vote)
            .await
            .unwrap()
            .expect("the mock signer does not refuse");
        let result = provider
            .verify_signed_vote(&signed_vote.message, &signed_vote.signature, &public_key)
            .await
            .unwrap();
        assert!(result.is_valid());

        // Proposal
        let proposal = Proposal {
            height: Height::new(1),
            round: Round::new(0),
            value: Value::new(BlockHash::new([3u8; 32])),
            pol_round: Round::Nil,
            validator_address: Address::new([4u8; 20]),
        };
        let signed_proposal = provider
            .sign_proposal(proposal)
            .await
            .unwrap()
            .expect("the mock signer does not refuse");
        let result = provider
            .verify_signed_proposal(
                &signed_proposal.message,
                &signed_proposal.signature,
                &public_key,
            )
            .await
            .unwrap();
        assert!(result.is_valid());

        // Proposal-parts hash
        let bytes = b"test message";
        let signature = provider
            .sign_proposal_parts(bytes, Height::new(1), Round::new(0))
            .await
            .unwrap()
            .expect("the mock signer does not refuse");
        let result = provider
            .verify_signed_bytes(bytes, &signature, &public_key)
            .await
            .unwrap();
        assert!(result.is_valid());

        // Vote extensions
        // NOTE: Disabled due to vote extensions not being supported in Arc at this time
        // let ext = MockExtension;
        // let signed_ext = provider.sign_vote_extension(ext).await;
        // let result = provider
        //     .verify_signed_vote_extension(&signed_ext.message, &signed_ext.signature, &public_key)
        //     .await;
        // assert!(result);
    }
}

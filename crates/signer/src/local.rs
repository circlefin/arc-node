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

use async_trait::async_trait;
use bytes::Bytes;

use arc_consensus_types::signing::{
    vote_extension_sign_bytes, ArcVerifier, SignedExtension, SignedProposal, SignedVote,
};
use arc_consensus_types::signing::{
    Signer, SigningError, SigningProvider, VerificationResult, Verifier,
};

use crate::{ArcContext, Proposal, Vote};
use arc_consensus_types::Height;
use malachitebft_core_types::{Round, ValidatorProof, VoteExtensionScope};

pub use malachitebft_signing_ed25519::*;

#[derive(Clone)]
pub struct LocalSigningProvider {
    private_key: PrivateKey,
}

impl std::fmt::Debug for LocalSigningProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSigningProvider")
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl LocalSigningProvider {
    pub fn new(private_key: PrivateKey) -> Self {
        Self { private_key }
    }

    pub fn public_key(&self) -> PublicKey {
        self.private_key.public_key()
    }

    pub fn private_key(&self) -> &PrivateKey {
        &self.private_key
    }

    pub fn sign(&self, data: &[u8]) -> Signature {
        self.private_key.sign(data)
    }

    pub fn verify(&self, data: &[u8], signature: &Signature, public_key: &PublicKey) -> bool {
        public_key
            .inner()
            .verify(signature.inner(), data)
            .inspect_err(|e| {
                use base64::Engine;
                tracing::error!(
                    signature =
                        base64::engine::general_purpose::STANDARD.encode(signature.to_bytes()),
                    public_key = format!("0x{}", hex::encode(public_key.as_bytes())),
                    "Signature verification failed: {e}"
                );
            })
            .is_ok()
    }
}

#[async_trait]
// A local key is always available, so it never declines: every sign is `Ok(Some(..))`.
impl Signer<ArcContext> for LocalSigningProvider {
    async fn sign_vote(&self, vote: Vote) -> Result<Option<SignedVote<ArcContext>>, SigningError> {
        let signature = self.sign(&vote.to_sign_bytes());
        Ok(Some(SignedVote::new(vote, signature)))
    }

    async fn sign_proposal(
        &self,
        proposal: Proposal,
    ) -> Result<Option<SignedProposal<ArcContext>>, SigningError> {
        let signature = self.private_key.sign(&proposal.to_sign_bytes());
        Ok(Some(SignedProposal::new(proposal, signature)))
    }

    async fn sign_vote_extension(
        &self,
        scope: VoteExtensionScope<ArcContext>,
        extension: Bytes,
    ) -> Result<SignedExtension<ArcContext>, SigningError> {
        let preimage = vote_extension_sign_bytes(&scope, &extension);
        let signature = self.private_key.sign(&preimage);
        Ok(SignedExtension::new(extension, signature))
    }

    async fn sign_validator_proof(
        &self,
        public_key: Vec<u8>,
        peer_id: Vec<u8>,
    ) -> Result<ValidatorProof<ArcContext>, SigningError> {
        let signing_bytes = ValidatorProof::<ArcContext>::signing_bytes(&public_key, &peer_id);
        let signature = self.sign(&signing_bytes);
        Ok(ValidatorProof::new(public_key, peer_id, signature))
    }
}

/// Verification needs no private key, so each method here uses [`ArcVerifier`]. A validator and a
/// follower then check the same signature the same way.
#[async_trait]
impl Verifier<ArcContext> for LocalSigningProvider {
    async fn verify_signed_vote(
        &self,
        vote: &Vote,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        ArcVerifier
            .verify_signed_vote(vote, signature, public_key)
            .await
    }

    async fn verify_signed_proposal(
        &self,
        proposal: &Proposal,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        ArcVerifier
            .verify_signed_proposal(proposal, signature, public_key)
            .await
    }

    async fn verify_signed_vote_extension(
        &self,
        scope: &VoteExtensionScope<ArcContext>,
        extension: &Bytes,
        signature: &Signature,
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
impl SigningProvider<ArcContext> for LocalSigningProvider {
    /// A local key has no watermark, so height and round are ignored.
    async fn sign_proposal_parts(
        &self,
        hash: &[u8],
        _height: Height,
        _round: Round,
    ) -> Result<Option<Signature>, SigningError> {
        Ok(Some(self.sign(hash)))
    }

    async fn verify_signed_bytes(
        &self,
        bytes: &[u8],
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        Ok(VerificationResult::from_bool(
            self.verify(bytes, signature, public_key),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use arc_consensus_types::{Address, BlockHash, Height, Value, ValueId};
    use malachitebft_core_types::{NilOrVal, Round};

    fn test_provider() -> LocalSigningProvider {
        let private_key = PrivateKey::generate(rand::thread_rng());
        LocalSigningProvider::new(private_key)
    }

    fn test_scope(validator_byte: u8) -> VoteExtensionScope<ArcContext> {
        VoteExtensionScope::new(
            Height::new(7),
            Round::new(2),
            ValueId::new(BlockHash::repeat_byte(0xAB)),
            Address::repeat_byte(validator_byte),
        )
    }

    #[test]
    fn debug_impl_redacts_private_key() {
        let provider = test_provider();
        let debug_output = format!("{:?}", provider);
        assert!(
            debug_output.contains("<redacted>"),
            "Debug output must contain <redacted> placeholder"
        );
        assert_eq!(
            debug_output,
            "LocalSigningProvider { private_key: \"<redacted>\" }"
        );
    }

    #[test]
    fn verify_rejects_invalid_signature() {
        let provider = test_provider();
        let other = test_provider();
        let data = b"test message";
        let signature = other.sign(data);
        assert!(!provider.verify(data, &signature, &provider.public_key()));
    }

    #[tokio::test]
    async fn vote_extension_sign_verify_roundtrip() {
        let provider = test_provider();
        let scope = test_scope(0x01);
        let extension = Bytes::from_static(b"test extension");

        let signed = provider
            .sign_vote_extension(scope.clone(), extension.clone())
            .await
            .unwrap();
        assert_eq!(signed.message, extension);

        let result = provider
            .verify_signed_vote_extension(
                &scope,
                &signed.message,
                &signed.signature,
                &provider.public_key(),
            )
            .await
            .unwrap();
        assert!(result.is_valid());
    }

    // The `Verifier` methods here delegate to `ArcVerifier`, so a validator and a keyless follower
    // must reach the same answer for the same signature. This test fails if a method stops
    // delegating.
    #[tokio::test]
    async fn verification_agrees_with_the_keyless_verifier() {
        let signer_provider = test_provider();
        let checker = test_provider();
        let public_key = signer_provider.public_key();
        let scope = test_scope(0x01);

        let vote = Vote::new_precommit(
            Height::new(7),
            Round::new(2),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0xAB))),
            Address::repeat_byte(0x01),
        );
        let vote_signature = signer_provider.sign(&vote.to_sign_bytes());

        let proposal = Proposal::new(
            Height::new(7),
            Round::new(2),
            Value::new(BlockHash::repeat_byte(0xAB)),
            Round::Nil,
            Address::repeat_byte(0x01),
        );
        let proposal_signature = signer_provider.sign(&proposal.to_sign_bytes());

        let extension = Bytes::from_static(b"test extension");
        let signed_extension = signer_provider
            .sign_vote_extension(scope.clone(), extension.clone())
            .await
            .unwrap();

        let proof = signer_provider
            .sign_validator_proof(public_key.as_bytes().to_vec(), b"peer".to_vec())
            .await
            .unwrap();

        assert_eq!(
            checker
                .verify_signed_vote(&vote, &vote_signature, &public_key)
                .await
                .unwrap()
                .is_valid(),
            ArcVerifier
                .verify_signed_vote(&vote, &vote_signature, &public_key)
                .await
                .unwrap()
                .is_valid()
        );
        assert_eq!(
            checker
                .verify_signed_proposal(&proposal, &proposal_signature, &public_key)
                .await
                .unwrap()
                .is_valid(),
            ArcVerifier
                .verify_signed_proposal(&proposal, &proposal_signature, &public_key)
                .await
                .unwrap()
                .is_valid()
        );
        assert_eq!(
            checker
                .verify_signed_vote_extension(
                    &scope,
                    &signed_extension.message,
                    &signed_extension.signature,
                    &public_key,
                )
                .await
                .unwrap()
                .is_valid(),
            ArcVerifier
                .verify_signed_vote_extension(
                    &scope,
                    &signed_extension.message,
                    &signed_extension.signature,
                    &public_key,
                )
                .await
                .unwrap()
                .is_valid()
        );
        assert_eq!(
            checker
                .verify_validator_proof(&proof)
                .await
                .unwrap()
                .is_valid(),
            ArcVerifier
                .verify_validator_proof(&proof)
                .await
                .unwrap()
                .is_valid()
        );
    }

    // A signature produced for one scope must not verify against a different
    // scope; this guards the domain separation in `vote_extension_sign_bytes`.
    #[tokio::test]
    async fn vote_extension_signature_is_bound_to_scope() {
        let provider = test_provider();
        let extension = Bytes::from_static(b"test extension");

        let signed = provider
            .sign_vote_extension(test_scope(0x01), extension.clone())
            .await
            .unwrap();

        let result = provider
            .verify_signed_vote_extension(
                &test_scope(0x02),
                &signed.message,
                &signed.signature,
                &provider.public_key(),
            )
            .await
            .unwrap();
        assert!(!result.is_valid());
    }
}

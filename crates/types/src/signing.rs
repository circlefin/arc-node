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

pub use malachitebft_core_types::{
    SignedExtension, SignedProposal, SignedVote, ValidatorProof, VoteExtensionScope,
};
pub use malachitebft_signing::{
    Error as SigningError, Signer, VerificationResult, Verifier, VerifierExt,
};
pub use malachitebft_signing_ed25519::{Ed25519, PrivateKey, PublicKey, Signature};

use async_trait::async_trait;
use malachitebft_core_types::{Context, NilOrVal, Round, SigningScheme};

use crate::{ArcContext, Proposal, Vote};

/// The payload a vote extension carries, as [`ArcContext`] defines it.
///
/// Named here so a crate that implements [`Verifier`] does not have to depend on `bytes` to spell
/// one parameter, and does not have to notice that this is not `alloy_primitives::Bytes`.
pub type VoteExtension = bytes::Bytes;

const VOTE_EXTENSION_DOMAIN: &[u8] = b"malachitebft/vote-extension/v1\0";

/// The bytes a vote extension signature covers.
///
/// Shared by the signing and the verification side so the two cannot describe different bytes. The
/// domain prefix and the length prefixes bind the extension to one precommit scope, so a signature
/// made for one scope does not verify against another.
pub fn vote_extension_sign_bytes(
    scope: &VoteExtensionScope<ArcContext>,
    extension: &VoteExtension,
) -> Vec<u8> {
    let precommit = Vote::new_precommit(
        scope.height,
        scope.round,
        NilOrVal::Val(scope.value_id),
        scope.validator_address,
    );
    let precommit_bytes = precommit.to_sign_bytes();

    let mut buf = Vec::new();
    buf.extend_from_slice(VOTE_EXTENSION_DOMAIN);
    buf.extend_from_slice(&(precommit_bytes.len() as u64).to_be_bytes());
    buf.extend_from_slice(&precommit_bytes);
    buf.extend_from_slice(&(extension.len() as u64).to_be_bytes());
    buf.extend_from_slice(extension);
    buf
}

/// Domain tag of a telemetry signature (ADR-0008). The trailing NUL keeps `v1` from being a
/// prefix of `v10`.
pub const TELEMETRY_DOMAIN: &[u8; 17] = b"arc/telemetry/v1\0";

/// Length of the digest a telemetry signature covers.
pub const TELEMETRY_DIGEST_LEN: usize = 32;

/// Length of the bytes a telemetry signature covers. The v2 signer refuses any other length.
pub const TELEMETRY_SIGN_BYTES_LEN: usize = TELEMETRY_DOMAIN.len() + TELEMETRY_DIGEST_LEN;

/// The bytes a telemetry signature covers: [`TELEMETRY_DOMAIN`], then the digest.
///
/// Shared by the node that builds them and the remote-signer client that checks them before
/// sending, so the two cannot disagree on the shape the signer enforces.
pub fn telemetry_sign_bytes(digest: &[u8; TELEMETRY_DIGEST_LEN]) -> [u8; TELEMETRY_SIGN_BYTES_LEN] {
    let mut bytes = [0u8; TELEMETRY_SIGN_BYTES_LEN];
    let (domain, rest) = bytes.split_at_mut(TELEMETRY_DOMAIN.len());
    domain.copy_from_slice(TELEMETRY_DOMAIN);
    rest.copy_from_slice(digest);
    bytes
}

/// Whether `bytes` has the shape the v2 signer requires of a telemetry request.
pub fn is_telemetry_sign_bytes(bytes: &[u8]) -> bool {
    bytes.len() == TELEMETRY_SIGN_BYTES_LEN && bytes.starts_with(TELEMETRY_DOMAIN)
}

/// Ed25519 verification that holds no key material.
///
/// Every check runs against the public key it is given, so verification needs no private key. That
/// is why consensus splits [`Verifier`] from [`Signer`]: all nodes verify, and only validators sign.
/// Use this wherever a node checks a signature it did not produce — a follower, a syncing node, or
/// any component that reads consensus signatures and never makes them.
///
/// `LocalSigningProvider` holds a private key because it signs, and its own [`Verifier`] work comes
/// from this type, so the two cannot become different.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArcVerifier;

impl ArcVerifier {
    /// Whether `signature` over `bytes` belongs to `public_key`.
    ///
    /// The counterpart of [`SigningProvider::verify_signed_bytes`] for a node that has no
    /// provider at all.
    /// Both providers already verify this way, so the check needs no key and no provider. The caller
    /// owns the domain separation of `bytes`, as it does for the signing side.
    pub fn verify_signed_bytes(
        bytes: &[u8],
        signature: &Signature,
        public_key: &PublicKey,
    ) -> VerificationResult {
        VerificationResult::from_bool(public_key.verify(bytes, signature).is_ok())
    }
}

#[async_trait]
impl Verifier<ArcContext> for ArcVerifier {
    async fn verify_signed_vote(
        &self,
        vote: &Vote,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        // `Vote::to_sign_bytes` asserts that the round is defined, and a failed assert stops the
        // node. `verify_commit_certificate` makes each precommit from the round in the certificate,
        // which comes off the wire, and it does not check that round. Reject a nil round here so no
        // peer can reach the assert.
        if !vote.round.is_defined() {
            return Ok(VerificationResult::Invalid);
        }

        Ok(VerificationResult::from_bool(
            public_key.verify(&vote.to_sign_bytes(), signature).is_ok(),
        ))
    }

    async fn verify_signed_proposal(
        &self,
        proposal: &Proposal,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        // `Proposal::to_sign_bytes` asserts the same invariant as the vote path, and
        // `Proposal::from_proto` takes the round straight from the wire. No proposal in a defined
        // round loses by this check.
        if !proposal.round.is_defined() {
            return Ok(VerificationResult::Invalid);
        }

        Ok(VerificationResult::from_bool(
            public_key
                .verify(&proposal.to_sign_bytes(), signature)
                .is_ok(),
        ))
    }

    async fn verify_signed_vote_extension(
        &self,
        scope: &VoteExtensionScope<ArcContext>,
        extension: &VoteExtension,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, SigningError> {
        let preimage = vote_extension_sign_bytes(scope, extension);
        Ok(VerificationResult::from_bool(
            public_key.verify(&preimage, signature).is_ok(),
        ))
    }

    async fn verify_validator_proof(
        &self,
        proof: &ValidatorProof<ArcContext>,
    ) -> Result<VerificationResult, SigningError> {
        let public_key = proof
            .decoded_public_key()
            .map_err(|e| SigningError::from_source(format!("Invalid public key: {e}")))?;
        Ok(VerificationResult::from_bool(
            public_key
                .verify(&proof.preimage(), &proof.signature)
                .is_ok(),
        ))
    }
}

/// Combined signing and verification provider.
///
/// Extends [`Signer`] + [`Verifier`] with the one signing kind the consensus
/// engine knows nothing about: streamed proposal parts, which sign the bare
/// Keccak256 hash of init + data parts. Like the consensus signing traits, it is
/// purpose-named rather than an untyped byte oracle: every signature it produces
/// carries a domain, and a backend that watermarks can derive the `(height, round)`
/// it needs.
///
/// Telemetry — the other Arc-local protocol, signing
/// `arc/telemetry/v1\0 || sha256(canonical_bundle)` — does not go through this
/// trait. It signs through the inherent `ArcSigningProvider::sign_bytes_best_effort`.
#[async_trait]
pub trait SigningProvider<Ctx>: Signer<Ctx> + Verifier<Ctx>
where
    Ctx: Context,
{
    /// Sign the hash of a streamed proposal's parts.
    ///
    /// `height` and `round` identify the proposal being streamed; a backend that
    /// enforces an equivocation watermark orders the request by them.
    ///
    /// `Ok(None)` is a refusal: the signer was reached, is healthy, and declined to
    /// sign for this height and round.
    async fn sign_proposal_parts(
        &self,
        hash: &[u8],
        height: Ctx::Height,
        round: Round,
    ) -> Result<Option<<Ctx::SigningScheme as SigningScheme>::Signature>, SigningError>;

    /// Verification stays untyped: it is keyless, never reaches the signer, and so
    /// is not an oracle. The asymmetry with signing is deliberate.
    async fn verify_signed_bytes(
        &self,
        bytes: &[u8],
        signature: &<Ctx::SigningScheme as SigningScheme>::Signature,
        public_key: &<Ctx::SigningScheme as SigningScheme>::PublicKey,
    ) -> Result<VerificationResult, SigningError>;
}

/// A `(kind, height, round)` that the signing contract cannot express.
#[derive(Debug, thiserror::Error)]
pub enum SigningMetadataError {
    #[error("height must be greater than zero")]
    ZeroHeight,

    #[error("round {0} is nil or negative and cannot be watermarked")]
    NilRound(i64),
}

/// The `(height, round)` pair a watermarked signing request is ordered by.
///
/// Constructed only through [`Self::new`], which rejects the two tuples the
/// equivocation watermark cannot express: height 0, and a nil round, which
/// Malachite represents as a negative `i64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatermarkTuple {
    height: u64,
    round: u64,
}

impl WatermarkTuple {
    pub fn new(height: u64, round: i64) -> Result<Self, SigningMetadataError> {
        if height == 0 {
            return Err(SigningMetadataError::ZeroHeight);
        }

        let round = u64::try_from(round).map_err(|_| SigningMetadataError::NilRound(round))?;

        Ok(Self { height, round })
    }

    pub fn height(self) -> u64 {
        self.height
    }

    pub fn round(self) -> u64 {
        self.round
    }
}

/// What a signing request is, for the equivocation watermark that orders it.
///
/// The four watermarked kinds each carry a mandatory [`WatermarkTuple`];
/// [`Self::ValidatorProof`] structurally cannot, because it binds a consensus key
/// to a libp2p peer id at network setup and has no consensus tuple to order. That
/// makes both of the signing contract's constraints unrepresentable rather than
/// merely checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningMetadata {
    Prevote(WatermarkTuple),
    Precommit(WatermarkTuple),
    Proposal(WatermarkTuple),
    ProposalParts(WatermarkTuple),
    ValidatorProof,
    Telemetry,
}

impl SigningMetadata {
    /// Stable metric and log label for the message kind.
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Prevote(_) => "prevote",
            Self::Precommit(_) => "precommit",
            Self::Proposal(_) => "proposal",
            Self::ProposalParts(_) => "proposal_parts",
            Self::ValidatorProof => "validator_proof",
            Self::Telemetry => "telemetry",
        }
    }

    /// The tuple this request is watermarked by, or `None` when the kind sits
    /// outside the watermark.
    pub fn tuple(&self) -> Option<WatermarkTuple> {
        match self {
            Self::Prevote(t) | Self::Precommit(t) | Self::Proposal(t) | Self::ProposalParts(t) => {
                Some(*t)
            }
            Self::ValidatorProof | Self::Telemetry => None,
        }
    }
}

#[cfg(test)]
mod watermark_tuple {
    use arc_shared::assertions::assert_err_matches;

    use super::{SigningMetadata, SigningMetadataError, WatermarkTuple};

    #[test]
    fn height_zero_is_rejected() {
        assert_err_matches!(WatermarkTuple::new(0, 0), SigningMetadataError::ZeroHeight);
    }

    #[test]
    fn nil_round_is_rejected() {
        // Malachite encodes a nil round as -1; the wire format has no encoding for
        // it, so it must be refused before it reaches the signer.
        assert_err_matches!(
            WatermarkTuple::new(5, -1),
            SigningMetadataError::NilRound(round) if round == -1,
        );
    }

    #[test]
    fn round_zero_is_accepted() {
        // Round 0 is the first round of every height, so rejecting it would refuse
        // the majority of requests.
        let tuple = WatermarkTuple::new(7, 0).expect("round 0 is valid");

        assert_eq!(tuple.height(), 7);
        assert_eq!(tuple.round(), 0);
    }

    #[test]
    fn accessors_round_trip_their_inputs() {
        let tuple = WatermarkTuple::new(42, 3).expect("valid tuple");

        assert_eq!(tuple.height(), 42);
        assert_eq!(tuple.round(), 3);
    }

    #[test]
    fn unwatermarked_kinds_hold_no_tuple() {
        for metadata in [SigningMetadata::ValidatorProof, SigningMetadata::Telemetry] {
            assert_eq!(metadata.tuple(), None, "{}", metadata.kind_label());
        }
    }

    #[test]
    fn watermarked_kinds_expose_their_tuple() {
        let tuple = WatermarkTuple::new(9, 1).expect("valid tuple");

        for metadata in [
            SigningMetadata::Prevote(tuple),
            SigningMetadata::Precommit(tuple),
            SigningMetadata::Proposal(tuple),
            SigningMetadata::ProposalParts(tuple),
        ] {
            assert_eq!(metadata.tuple(), Some(tuple), "{}", metadata.kind_label());
        }
    }
}

#[cfg(test)]
mod tests {
    use arc_shared::assertions::assert_ok;
    use malachitebft_core_types::Round;

    use super::*;
    use crate::{Address, BlockHash, Height, Value, ValueId};

    /// A reproducible key with the address that comes from it, as a certificate names it.
    fn signer(seed: u8) -> (PrivateKey, Address) {
        let key = PrivateKey::from([seed; 32]);
        let address = Address::from_public_key(&key.public_key());
        (key, address)
    }

    fn precommit_at(height: Height, address: Address) -> Vote {
        Vote::new_precommit(
            height,
            Round::new(0),
            NilOrVal::Val(ValueId::new(BlockHash::repeat_byte(0xAB))),
            address,
        )
    }

    fn scope(address: Address) -> VoteExtensionScope<ArcContext> {
        VoteExtensionScope::new(
            Height::new(7),
            Round::new(0),
            ValueId::new(BlockHash::repeat_byte(0xAB)),
            address,
        )
    }

    fn validator_proof(key: &PrivateKey, peer_id: &[u8]) -> ValidatorProof<ArcContext> {
        let public_key = key.public_key().as_bytes().to_vec();
        let signature = key.sign(&ValidatorProof::<ArcContext>::signing_bytes(
            &public_key,
            peer_id,
        ));
        ValidatorProof::new(public_key, peer_id.to_vec(), signature)
    }

    #[tokio::test]
    async fn accepts_a_genuine_precommit_signature() {
        let (key, address) = signer(1);
        let vote = precommit_at(Height::new(7), address);
        let signature = key.sign(&vote.to_sign_bytes());

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_vote(&vote, &signature, &key.public_key())
                .await
        );

        assert!(result.is_valid());
    }

    #[tokio::test]
    async fn rejects_a_precommit_signature_from_another_key() {
        let (key, address) = signer(1);
        let (impostor, _) = signer(2);
        let vote = precommit_at(Height::new(7), address);
        let signature = impostor.sign(&vote.to_sign_bytes());

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_vote(&vote, &signature, &key.public_key())
                .await
        );

        assert!(result.is_invalid());
    }

    // A signature covers the exact vote bytes, so a correct precommit at another height fails. This
    // is what makes the height in a commit certificate reliable.
    #[tokio::test]
    async fn rejects_a_precommit_signature_replayed_onto_another_height() {
        let (key, address) = signer(1);
        let signature = key.sign(&precommit_at(Height::new(7), address).to_sign_bytes());
        let elsewhere = precommit_at(Height::new(8), address);

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_vote(&elsewhere, &signature, &key.public_key())
                .await
        );

        assert!(result.is_invalid());
    }

    // `verify_commit_certificate` makes each precommit from the round in the certificate and does
    // not check it. Without the guard in `verify_signed_vote`, this test stops the process on the
    // assert in `Vote::to_sign_bytes`.
    #[tokio::test]
    async fn rejects_a_precommit_whose_round_is_not_defined() {
        let (key, address) = signer(1);
        let signed = precommit_at(Height::new(7), address);
        let signature = key.sign(&signed.to_sign_bytes());
        let nil_round = Vote {
            round: Round::Nil,
            ..signed
        };

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_vote(&nil_round, &signature, &key.public_key())
                .await
        );

        assert!(result.is_invalid());
    }

    // `Proposal::to_sign_bytes` asserts the same invariant, and `Proposal::from_proto` takes the
    // round from the wire. Without the guard in `verify_signed_proposal`, this test stops the
    // process.
    #[tokio::test]
    async fn rejects_a_proposal_whose_round_is_not_defined() {
        let (key, address) = signer(1);
        let signed = Proposal::new(
            Height::new(7),
            Round::new(0),
            Value::new(BlockHash::repeat_byte(0xAB)),
            Round::Nil,
            address,
        );
        let signature = key.sign(&signed.to_sign_bytes());
        let nil_round = Proposal {
            round: Round::Nil,
            ..signed
        };

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_proposal(&nil_round, &signature, &key.public_key())
                .await
        );

        assert!(result.is_invalid());
    }

    #[tokio::test]
    async fn accepts_a_genuine_proposal_signature() {
        let (key, address) = signer(1);
        let proposal = Proposal::new(
            Height::new(7),
            Round::new(0),
            Value::new(BlockHash::repeat_byte(0xAB)),
            Round::Nil,
            address,
        );
        let signature = key.sign(&proposal.to_sign_bytes());

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_proposal(&proposal, &signature, &key.public_key())
                .await
        );

        assert!(result.is_valid());
    }

    #[tokio::test]
    async fn rejects_a_proposal_signature_from_another_key() {
        let (key, address) = signer(1);
        let (impostor, _) = signer(2);
        let proposal = Proposal::new(
            Height::new(7),
            Round::new(0),
            Value::new(BlockHash::repeat_byte(0xAB)),
            Round::Nil,
            address,
        );
        let signature = impostor.sign(&proposal.to_sign_bytes());

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_proposal(&proposal, &signature, &key.public_key())
                .await
        );

        assert!(result.is_invalid());
    }

    #[tokio::test]
    async fn accepts_a_genuine_vote_extension_signature() {
        let (key, address) = signer(1);
        let extension = VoteExtension::from_static(b"extension");
        let signature = key.sign(&vote_extension_sign_bytes(&scope(address), &extension));

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_vote_extension(
                    &scope(address),
                    &extension,
                    &signature,
                    &key.public_key(),
                )
                .await
        );

        assert!(result.is_valid());
    }

    // The domain and length prefixes bind the signature to one scope, so an extension cannot be
    // moved to another validator, height, round, or value.
    #[tokio::test]
    async fn rejects_a_vote_extension_signature_bound_to_another_scope() {
        let (key, address) = signer(1);
        let (_, other_address) = signer(2);
        let extension = VoteExtension::from_static(b"extension");
        let signature = key.sign(&vote_extension_sign_bytes(&scope(address), &extension));

        let result = assert_ok!(
            ArcVerifier
                .verify_signed_vote_extension(
                    &scope(other_address),
                    &extension,
                    &signature,
                    &key.public_key(),
                )
                .await
        );

        assert!(result.is_invalid());
    }

    #[tokio::test]
    async fn accepts_a_genuine_validator_proof() {
        let (key, _) = signer(1);

        let result = assert_ok!(
            ArcVerifier
                .verify_validator_proof(&validator_proof(&key, b"peer"))
                .await
        );

        assert!(result.is_valid());
    }

    // The proof carries the public key it claims, so a signature by any other key must fail.
    #[tokio::test]
    async fn rejects_a_validator_proof_signed_by_another_key() {
        let (key, _) = signer(1);
        let (impostor, _) = signer(2);
        let mut proof = validator_proof(&key, b"peer");
        proof.signature = impostor.sign(&proof.preimage());

        let result = assert_ok!(ArcVerifier.verify_validator_proof(&proof).await);

        assert!(result.is_invalid());
    }
}

#[cfg(test)]
mod telemetry_sign_bytes {
    use super::{
        is_telemetry_sign_bytes, telemetry_sign_bytes, TELEMETRY_DOMAIN, TELEMETRY_SIGN_BYTES_LEN,
    };

    #[test]
    fn the_bytes_are_the_domain_tag_then_the_digest() {
        let digest = [0xab; 32];
        let bytes = telemetry_sign_bytes(&digest);

        // Pinned to the v2 signer contract: 17 bytes of domain, 32 of digest.
        assert_eq!(TELEMETRY_SIGN_BYTES_LEN, 49);
        assert_eq!(&bytes[..17], b"arc/telemetry/v1\0");
        assert_eq!(&bytes[17..], digest);
        assert!(is_telemetry_sign_bytes(&bytes));
    }

    #[test]
    fn any_other_shape_is_refused() {
        let valid = telemetry_sign_bytes(&[0xab; 32]);

        let mut wrong_domain = valid;
        wrong_domain[0] = b'x';

        let mut missing_nul = valid.to_vec();
        missing_nul.remove(TELEMETRY_DOMAIN.len() - 1);

        let mut too_long = valid.to_vec();
        too_long.push(0);

        for (bytes, why) in [
            (&wrong_domain[..], "wrong domain"),
            (&missing_nul[..], "domain without its NUL"),
            (&valid[..48], "digest one byte short"),
            (&too_long[..], "one byte too many"),
            (&valid[TELEMETRY_DOMAIN.len()..], "bare digest"),
            (&[][..], "empty"),
        ] {
            assert!(!is_telemetry_sign_bytes(bytes), "{why}");
        }
    }
}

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

//! Telemetry signing: preimage is [`telemetry_sign_bytes`] of the digest (ADR-0008).

use std::time::Duration;

use arc_consensus_types::signing::{telemetry_sign_bytes, TELEMETRY_DIGEST_LEN};
use arc_signer::{ArcSigningProvider, Signature, SigningError};
use tokio::time::timeout;
use tracing::debug;

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use arc_signer::{PublicKey, SigningProvider, VerificationResult};

/// Short deadline for best-effort telemetry signing (ADR-0008).
const TELEMETRY_SIGN_TIMEOUT: Duration = Duration::from_millis(200);

/// Failure while signing a telemetry digest (provider error or deadline).
#[derive(Debug, thiserror::Error)]
pub(crate) enum SignError {
    #[error(transparent)]
    Signing(#[from] SigningError),

    /// Remote/local sign exceeded [`TELEMETRY_SIGN_TIMEOUT`].
    #[error("telemetry signing timed out")]
    TimedOut,
}

/// Signs telemetry digests with the consensus key (short timeout, no remote retries).
#[derive(Clone)]
pub(crate) struct TelemetryBundleSigner {
    provider: ArcSigningProvider,
    #[cfg(test)]
    sign_calls: Arc<AtomicU64>,
    #[cfg(test)]
    sign_timeout: Duration,
    #[cfg(test)]
    artificial_delay: Option<Duration>,
}

impl TelemetryBundleSigner {
    pub(crate) fn new(provider: ArcSigningProvider) -> Self {
        Self {
            provider,
            #[cfg(test)]
            sign_calls: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            sign_timeout: TELEMETRY_SIGN_TIMEOUT,
            #[cfg(test)]
            artificial_delay: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn sign_call_count(&self) -> u64 {
        self.sign_calls.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn with_sign_timeout(mut self, sign_timeout: Duration) -> Self {
        self.sign_timeout = sign_timeout;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_artificial_sign_delay(mut self, delay: Duration) -> Self {
        self.artificial_delay = Some(delay);
        self
    }

    pub(crate) async fn sign(
        &self,
        digest: &[u8; TELEMETRY_DIGEST_LEN],
    ) -> Result<Signature, SignError> {
        #[cfg(test)]
        self.sign_calls.fetch_add(1, Ordering::Relaxed);
        let preimage = telemetry_sign_bytes(digest);
        let sign_timeout = {
            #[cfg(test)]
            {
                self.sign_timeout
            }
            #[cfg(not(test))]
            {
                TELEMETRY_SIGN_TIMEOUT
            }
        };
        let sign_fut = async {
            #[cfg(test)]
            if let Some(delay) = self.artificial_delay {
                tokio::time::sleep(delay).await;
            }
            self.provider.sign_bytes_best_effort(&preimage).await
        };
        match timeout(sign_timeout, sign_fut).await {
            Ok(Ok(signature)) => Ok(signature),
            Ok(Err(e)) => Err(SignError::Signing(e)),
            Err(_) => {
                debug!("telemetry: sign timed out");
                Err(SignError::TimedOut)
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn verify(
        &self,
        digest: &[u8; TELEMETRY_DIGEST_LEN],
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<bool, SigningError> {
        let result = self
            .provider
            .verify_signed_bytes(&telemetry_sign_bytes(digest), signature, public_key)
            .await?;
        Ok(matches!(result, VerificationResult::Valid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_signer::local::{LocalSigningProvider, PrivateKey};
    use rand::rngs::OsRng;

    fn local_signer() -> (TelemetryBundleSigner, PublicKey) {
        let provider = LocalSigningProvider::new(PrivateKey::generate(OsRng));
        let public_key = provider.public_key();
        (
            TelemetryBundleSigner::new(ArcSigningProvider::Local(provider)),
            public_key,
        )
    }

    #[tokio::test]
    async fn signature_verifies_over_the_same_digest() {
        let (signer, public_key) = local_signer();
        let digest = [0xab; 32];

        let signature = signer.sign(&digest).await.unwrap();

        assert!(signer
            .verify(&digest, &signature, &public_key)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn signature_does_not_verify_over_a_different_digest() {
        let (signer, public_key) = local_signer();

        let signature = signer.sign(&[0xab; 32]).await.unwrap();

        assert!(!signer
            .verify(&[0xcd; 32], &signature, &public_key)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn a_signature_under_another_domain_does_not_verify_as_telemetry() {
        let provider = LocalSigningProvider::new(PrivateKey::generate(OsRng));
        let public_key = provider.public_key();
        let digest = [0xab; 32];

        let mut foreign_preimage = b"arc/not-telemetry/v1\0".to_vec();
        foreign_preimage.extend_from_slice(&digest);
        let foreign = provider.sign(&foreign_preimage);

        let signer = TelemetryBundleSigner::new(ArcSigningProvider::Local(provider));
        assert!(
            !signer.verify(&digest, &foreign, &public_key).await.unwrap(),
            "a signature made under a different domain must not verify as telemetry"
        );
    }

    #[tokio::test]
    async fn a_signature_over_the_bare_digest_does_not_verify_as_telemetry() {
        let provider = LocalSigningProvider::new(PrivateKey::generate(OsRng));
        let public_key = provider.public_key();
        let digest = [0xab; 32];

        let bare = provider.sign(&digest);

        let signer = TelemetryBundleSigner::new(ArcSigningProvider::Local(provider));
        assert!(
            !signer.verify(&digest, &bare, &public_key).await.unwrap(),
            "the domain tag, not the digest alone, is what a telemetry signature commits to"
        );
    }

    #[tokio::test]
    async fn two_keys_produce_mutually_invalid_signatures() {
        let (signer_a, key_a) = local_signer();
        let (signer_b, key_b) = local_signer();
        let digest = [0x11; 32];

        let signature_a = signer_a.sign(&digest).await.unwrap();

        assert!(signer_a
            .verify(&digest, &signature_a, &key_a)
            .await
            .unwrap());
        assert!(
            !signer_b
                .verify(&digest, &signature_a, &key_b)
                .await
                .unwrap(),
            "another validator's key must not verify this bundle"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_sign_times_out() {
        let (signer, _) = local_signer();
        let signer = signer
            .with_sign_timeout(Duration::from_millis(10))
            .with_artificial_sign_delay(Duration::from_secs(1));

        let err = signer
            .sign(&[0x11; 32])
            .await
            .expect_err("sign that exceeds the deadline must fail");
        assert!(
            matches!(err, SignError::TimedOut),
            "sign that exceeds the deadline must surface TimedOut"
        );
    }
}

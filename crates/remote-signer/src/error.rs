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

//! Error types for consensus remote signing operations

use thiserror::Error;

use arc_consensus_types::B256;

/// Error types for consensus remote signing operations
#[derive(Debug, Error)]
pub enum RemoteSigningError {
    #[error("gRPC transport error: {0}")]
    Transport(#[from] tonic::transport::Error),

    #[error("gRPC status error: {0}")]
    Status(Box<tonic::Status>),

    #[error("Authentication error: {0}")]
    Authentication(String),

    #[error("Invalid response: {0}")]
    InvalidResponse(String),

    #[error("Remote signer public key mismatch: expected {expected}, got {actual}")]
    PublicKeyMismatch { expected: B256, actual: B256 },

    #[error("Timeout error: {0}")]
    Timeout(String),

    #[error("Retry exhausted after {retries} attempts")]
    RetryExhausted { retries: usize },

    #[error("Configuration error: {0}")]
    Configuration(String),

    #[error("Service unavailable: {0}")]
    ServiceUnavailable(String),

    /// Metadata that the v2 contract would reject, caught before it is sent.
    ///
    /// A client defect rather than a runtime condition: the signer answers the
    /// same shape with `INVALID_ARGUMENT`.
    #[error("Invalid signing metadata: {0}")]
    InvalidMetadata(String),

    /// `FAILED_PRECONDITION` — the signer holds a different message for this
    /// `(kind, height, round)`, or the request breaks the vote order: it comes
    /// before a message of another kind that the signer signed, in the order
    /// proposal, prevote, precommit of each round. A correct node sends neither,
    /// so the request is refused.
    /// Safety-relevant.
    ///
    /// Deterministic: the same candidate gets the same answer every time, so
    /// retrying only burns the budget.
    #[error("{0}")]
    WatermarkViolation(String),

    /// `OUT_OF_RANGE` — the request is below the stored watermark.
    ///
    /// The signer has advanced past this tuple and no longer holds the message
    /// signed at it, so whether this request would have been a benign re-sign or
    /// an equivocation is unknowable. Routine after a failover promotion, where a
    /// backup inherits a watermark above the round it is starting from — but that
    /// is the likely cause, not a proven one. Handled identically to
    /// [`Self::WatermarkViolation`]; see [`SignerFailureClass`].
    #[error("{0}")]
    WatermarkStale(String),

    /// `ABORTED` — another node owns this height: a different replica name already
    /// signed a message of any kind at this height or above.
    ///
    /// The node identity check that stops cross-node amnesia, and an expected
    /// answer at a failover promotion, like [`Self::WatermarkStale`]. Deterministic,
    /// so it is never retried.
    #[error("{0}")]
    OtherReplicaSigned(String),

    /// `INTERNAL` with "watermark result indeterminate" — the signer could not
    /// establish whether the watermark write landed.
    ///
    /// The contract's answer is to resend the byte-identical candidate, so this is
    /// retryable. The other two `INTERNAL` details (state corrupt, repository
    /// failure) are not.
    #[error("{0}")]
    WatermarkIndeterminate(String),

    /// The retry budget ran out while the watermark result was still
    /// indeterminate, so whether the watermark advanced is unknown.
    ///
    /// Distinct from [`Self::RetryExhausted`]: only a byte-identical candidate is
    /// safe to resend, since a rebuilt one at an already-advanced tuple reads as
    /// equivocation. The contract asks for unbounded retries; we bound them so a
    /// consensus round cannot be held past its timeout.
    #[error("Watermark result still indeterminate after {retries} attempts: {detail}")]
    WatermarkUnconfirmed { retries: usize, detail: String },

    /// The signer does not serve `arc.signer.v2`.
    ///
    /// A node configured for v2 must fail closed and refuse to act as a validator;
    /// falling back to v1 would bypass the watermark entirely.
    ///
    /// Classified [`SignerFailureClass::Transient`], not permanent. The contract
    /// registers v2 only after the durable repository is constructed, so a signer
    /// whose DynamoDB was briefly unreachable serves v1 and answers v2 with
    /// `UNIMPLEMENTED` until its own restart fixes it. Restart-looping fails closed
    /// throughout and recovers unattended; parking would leave a node idle after
    /// the signer became healthy, and a parked process passes every liveness check
    /// while a crash-looping one pages someone. A genuine misconfiguration still
    /// surfaces loudly through the log at the call site.
    #[error("Remote signer does not implement arc.signer.v2: {0}")]
    V2Unsupported(String),
}

/// How a remote-signer failure should be acted on.
///
/// A watermark answer is neither transient nor permanent: retrying does not change
/// it, and parking would take a healthy validator offline, so it gets its own
/// class. See ADR-0007 and the `WatermarkStale` docs above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignerFailureClass {
    /// Recoverable by trying again, or by restarting once the signer recovers.
    Transient,
    /// Retrying and restarting are both futile; a human has to intervene.
    Permanent,
    /// An answer from the watermark, not a health verdict: the signer is working as
    /// designed, and the failure says nothing about its reachability. What to do
    /// depends on where it arrives — at runtime the round is skipped, while at
    /// startup it is a defect, since startup signs nothing watermarked.
    Watermark,
}

impl RemoteSigningError {
    /// Which of the three action classes this failure belongs to.
    ///
    /// The only way to make the exit-or-park decision: a bare boolean cannot say
    /// "this is not a health verdict at all".
    ///
    /// Deliberately exhaustive with no wildcard, so adding a variant forces someone
    /// to classify it rather than defaulting it into `Permanent`, which parks.
    pub fn classify(&self) -> SignerFailureClass {
        match self {
            Self::WatermarkViolation(_) | Self::WatermarkStale(_) | Self::OtherReplicaSigned(_) => {
                SignerFailureClass::Watermark
            }

            Self::Transport(_)
            | Self::ServiceUnavailable(_)
            | Self::Timeout(_)
            | Self::WatermarkIndeterminate(_)
            | Self::RetryExhausted { .. }
            | Self::V2Unsupported(_) => SignerFailureClass::Transient,

            Self::Authentication(_)
            | Self::InvalidResponse(_)
            | Self::PublicKeyMismatch { .. }
            | Self::Configuration(_)
            | Self::InvalidMetadata(_)
            | Self::WatermarkUnconfirmed { .. } => SignerFailureClass::Permanent,

            Self::Status(status) => {
                if Self::is_retryable_code(status.code()) {
                    SignerFailureClass::Transient
                } else {
                    SignerFailureClass::Permanent
                }
            }
        }
    }

    /// Build an error from a v2 `Sign` or `PublicKey` status, lifting the stable
    /// contract codes out of the generic [`Self::Status`] variant.
    ///
    /// Everything else stays a `Status` so the existing transient/permanent
    /// classification continues to apply unchanged.
    pub fn from_v2_status(status: tonic::Status) -> Self {
        match status.code() {
            tonic::Code::FailedPrecondition => {
                Self::WatermarkViolation(status.message().to_string())
            }
            tonic::Code::OutOfRange => Self::WatermarkStale(status.message().to_string()),
            tonic::Code::Aborted => Self::OtherReplicaSigned(status.message().to_string()),
            tonic::Code::Unimplemented => Self::V2Unsupported(status.message().to_string()),
            tonic::Code::InvalidArgument => Self::InvalidMetadata(status.message().to_string()),
            _ => Self::Status(Box::new(status)),
        }
    }

    /// Whether this is a watermark answer rather than a signer failure.
    pub fn is_watermark(&self) -> bool {
        matches!(self.classify(), SignerFailureClass::Watermark)
    }

    /// Whether this failure is transient — recoverable by trying again, rather than
    /// a permanent error (configuration, authentication, malformed response) where
    /// retrying or restarting is futile.
    ///
    /// A view of [`Self::classify`] rather than a second policy: a watermark answer
    /// is not a health verdict, and this cannot say so, which is why the
    /// exit-or-park decision goes through `classify` instead.
    pub fn is_transient(&self) -> bool {
        matches!(self.classify(), SignerFailureClass::Transient)
    }

    /// Exhaustive on purpose: adding a variant must break the build here so that
    /// somebody decides whether it is retryable.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_)
            | Self::ServiceUnavailable(_)
            | Self::Timeout(_)
            | Self::WatermarkIndeterminate(_) => true,

            Self::Status(status) => Self::is_retryable_code(status.code()),

            Self::Authentication(_)
            | Self::InvalidResponse(_)
            | Self::PublicKeyMismatch { .. }
            | Self::Configuration(_)
            | Self::RetryExhausted { .. }
            | Self::WatermarkViolation(_)
            | Self::WatermarkStale(_)
            | Self::OtherReplicaSigned(_)
            | Self::InvalidMetadata(_)
            | Self::V2Unsupported(_)
            | Self::WatermarkUnconfirmed { .. } => false,
        }
    }

    /// Transient gRPC codes: the signer may recover within the round.
    ///
    /// A v2 `Aborted` never reaches here: [`Self::from_v2_status`] turns it into
    /// [`Self::OtherReplicaSigned`] first, so this only governs v1.
    fn is_retryable_code(code: tonic::Code) -> bool {
        matches!(
            code,
            tonic::Code::Unavailable
                | tonic::Code::DeadlineExceeded
                | tonic::Code::Cancelled
                | tonic::Code::Aborted
                | tonic::Code::ResourceExhausted
                // Tonic reports a connection lost mid-call as Unknown, not Transport.
                // Retried anyway: a wasted retry costs less than a stopped validator.
                | tonic::Code::Unknown
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_transport_failures_are_transient() {
        assert!(RemoteSigningError::ServiceUnavailable("down".into()).is_transient());
        assert!(RemoteSigningError::Timeout("slow".into()).is_transient());
    }

    #[test]
    fn permanent_failures_are_not_transient() {
        assert!(!RemoteSigningError::Configuration("bad endpoint".into()).is_transient());
        assert!(!RemoteSigningError::Authentication("denied".into()).is_transient());
        assert!(!RemoteSigningError::InvalidResponse("garbage".into()).is_transient());
        let mismatch = RemoteSigningError::PublicKeyMismatch {
            expected: B256::repeat_byte(0x11),
            actual: B256::repeat_byte(0x22),
        };
        assert_eq!(mismatch.classify(), SignerFailureClass::Permanent);
        assert!(!mismatch.is_transient());
    }

    #[test]
    fn retry_exhausted_is_transient_but_not_retryable() {
        // RetryExhausted is only ever produced after exhausting retries on a
        // retryable failure, so a restart may recover; the spent budget means it
        // must not be retried again.
        let err = RemoteSigningError::RetryExhausted { retries: 3 };
        assert!(err.is_transient());
        assert!(!err.is_retryable());
    }

    #[test]
    fn transient_grpc_status_codes_are_transient() {
        for code in [
            tonic::Code::Unavailable,
            tonic::Code::DeadlineExceeded,
            tonic::Code::Cancelled,
            tonic::Code::Aborted,
            tonic::Code::ResourceExhausted,
            tonic::Code::Unknown,
        ] {
            let err = RemoteSigningError::Status(Box::new(tonic::Status::new(code, "transient")));
            assert!(err.is_transient(), "{code:?} should be transient");
        }
    }

    #[test]
    fn permanent_grpc_status_codes_are_not_transient() {
        for code in [
            tonic::Code::InvalidArgument,
            tonic::Code::Unauthenticated,
            tonic::Code::PermissionDenied,
            tonic::Code::Internal,
        ] {
            let err = RemoteSigningError::Status(Box::new(tonic::Status::new(code, "permanent")));
            assert!(!err.is_transient(), "{code:?} should not be transient");
        }
    }

    #[test]
    fn signer_killed_mid_call_is_transient() {
        // A connection lost mid-call arrives as Unknown, not as Transport.
        let status = tonic::Status::new(tonic::Code::Unknown, "transport error");
        let err = RemoteSigningError::Status(Box::new(status));
        assert_eq!(err.classify(), SignerFailureClass::Transient);
        assert!(err.is_retryable());
    }

    #[test]
    fn transient_grpc_status_codes_are_retryable() {
        for code in [
            tonic::Code::Unavailable,
            tonic::Code::DeadlineExceeded,
            tonic::Code::Cancelled,
            tonic::Code::Aborted,
            tonic::Code::ResourceExhausted,
            tonic::Code::Unknown,
        ] {
            let err = RemoteSigningError::Status(Box::new(tonic::Status::new(code, "transient")));
            assert!(err.is_retryable(), "{code:?} should be retryable");
        }
    }

    #[test]
    fn permanent_grpc_status_codes_are_not_retryable() {
        for code in [
            tonic::Code::InvalidArgument,
            tonic::Code::Unauthenticated,
            tonic::Code::PermissionDenied,
            tonic::Code::Internal,
        ] {
            let err = RemoteSigningError::Status(Box::new(tonic::Status::new(code, "permanent")));
            assert!(!err.is_retryable(), "{code:?} should not be retryable");
        }
    }

    #[test]
    fn permanent_errors_are_not_retryable() {
        assert!(!RemoteSigningError::Authentication("denied".into()).is_retryable());
        assert!(!RemoteSigningError::InvalidResponse("garbage".into()).is_retryable());
        assert!(!RemoteSigningError::PublicKeyMismatch {
            expected: B256::repeat_byte(0x11),
            actual: B256::repeat_byte(0x22),
        }
        .is_retryable());
        assert!(!RemoteSigningError::Configuration("bad endpoint".into()).is_retryable());
        assert!(!RemoteSigningError::RetryExhausted { retries: 3 }.is_retryable());
    }

    #[test]
    fn watermark_answers_are_neither_transient_nor_permanent() {
        // A stale watermark says nothing about the signer's health, so it must not
        // be answered by the transient/permanent split that decides exit-vs-park.
        for err in [
            RemoteSigningError::WatermarkStale("below watermark".into()),
            RemoteSigningError::WatermarkViolation("conflicting message".into()),
            RemoteSigningError::OtherReplicaSigned("other node signed".into()),
        ] {
            assert_eq!(err.classify(), SignerFailureClass::Watermark);
            assert!(err.is_watermark());
            assert!(
                !err.is_retryable(),
                "{err} is deterministic, so retrying only burns the budget"
            );
        }
    }

    #[test]
    fn watermark_codes_are_distinct_outcomes() {
        // None may collapse into another or into a generic status: violation is
        // safety-relevant, stale is routine, and other-replica-signed is the identity
        // check, which carries different evidence from both.
        let violation = RemoteSigningError::from_v2_status(tonic::Status::new(
            tonic::Code::FailedPrecondition,
            "watermark violation",
        ));
        let stale = RemoteSigningError::from_v2_status(tonic::Status::new(
            tonic::Code::OutOfRange,
            "watermark stale",
        ));
        let other_replica = RemoteSigningError::from_v2_status(tonic::Status::new(
            tonic::Code::Aborted,
            "other node signed",
        ));

        assert!(matches!(
            violation,
            RemoteSigningError::WatermarkViolation(_)
        ));
        assert!(matches!(stale, RemoteSigningError::WatermarkStale(_)));
        assert!(matches!(
            other_replica,
            RemoteSigningError::OtherReplicaSigned(_)
        ));
    }

    #[test]
    fn other_replica_signed_is_a_watermark_answer_and_never_retried() {
        // ABORTED is retryable in generic gRPC usage. Retrying it here would resend
        // to a signer that refuses identically, burn the budget, and surface as
        // RetryExhausted, losing the fact that another node owns the height.
        let err = RemoteSigningError::from_v2_status(tonic::Status::new(
            tonic::Code::Aborted,
            "other node signed",
        ));

        assert_eq!(err.classify(), SignerFailureClass::Watermark);
        assert!(!err.is_retryable());
        assert!(!err.is_transient());
    }

    #[test]
    fn missing_v2_fails_closed_and_is_transient() {
        // A node configured for v2 must refuse to validate rather than fall back to
        // v1. It restart-loops rather than parking, because the contract registers
        // v2 only after the durable repository is constructed: a signer whose
        // storage was briefly unreachable recovers on its own restart, and a parked
        // node would not notice.
        let err = RemoteSigningError::from_v2_status(tonic::Status::new(
            tonic::Code::Unimplemented,
            "unknown service arc.signer.v2.SignerService",
        ));

        assert!(matches!(err, RemoteSigningError::V2Unsupported(_)));
        assert_eq!(err.classify(), SignerFailureClass::Transient);
        assert!(
            !err.is_retryable(),
            "retrying within the round cannot make the signer register v2"
        );
    }

    #[test]
    fn invalid_metadata_is_a_permanent_client_defect() {
        let err = RemoteSigningError::from_v2_status(tonic::Status::new(
            tonic::Code::InvalidArgument,
            "invalid watermark candidate",
        ));

        assert!(matches!(err, RemoteSigningError::InvalidMetadata(_)));
        assert_eq!(err.classify(), SignerFailureClass::Permanent);
        assert!(!err.is_retryable());
    }

    #[test]
    fn indeterminate_watermark_is_retryable_but_not_a_watermark_answer() {
        // The signer could not tell whether the write landed, so the contract asks
        // for the identical candidate again. That is a retry, not a refusal, and it
        // must not be classed with the two watermark answers.
        let err = RemoteSigningError::WatermarkIndeterminate(
            "watermark result indeterminate; retry the exact same request".into(),
        );

        assert!(err.is_retryable());
        assert!(!err.is_watermark());
        assert_eq!(err.classify(), SignerFailureClass::Transient);
    }

    #[test]
    fn unconfirmed_watermark_is_terminal_and_not_a_plain_retry_exhaustion() {
        // Giving up on an indeterminate write leaves the watermark state unknown,
        // which is a different situation from an unreachable signer: only a
        // byte-identical candidate is safe to resend. Flattening it into
        // RetryExhausted would lose that.
        let err = RemoteSigningError::WatermarkUnconfirmed {
            retries: 3,
            detail: "watermark result indeterminate; retry the exact same request".into(),
        };

        assert!(!err.is_retryable(), "the budget is already spent");
        assert!(!err.is_watermark(), "the signer gave no watermark answer");
        assert_eq!(err.classify(), SignerFailureClass::Permanent);
        assert_eq!(
            RemoteSigningError::RetryExhausted { retries: 3 }.classify(),
            SignerFailureClass::Transient,
            "a spent budget on a reachable signer is still worth a restart"
        );
        assert_eq!(
            err.to_string(),
            "Watermark result still indeterminate after 3 attempts: \
             watermark result indeterminate; retry the exact same request"
        );
    }

    #[test]
    fn from_v2_status_promotes_no_internal_detail() {
        // All three watermark INTERNAL cases share one code. `from_v2_status` maps by
        // code alone, so none of them is promoted here — including the indeterminate
        // one, which only `map_v2_sign_status` treats specially.
        for detail in [
            "watermark state corrupt; operator action required",
            "watermark repository failure",
            // Promoted to WatermarkIndeterminate by `map_v2_sign_status` on the sign
            // path only; `from_v2_status` must leave it a plain Status.
            "watermark result indeterminate; retry the exact same request",
        ] {
            let err = RemoteSigningError::from_v2_status(tonic::Status::new(
                tonic::Code::Internal,
                detail,
            ));

            assert!(matches!(err, RemoteSigningError::Status(_)), "{detail}");
            assert!(!err.is_retryable(), "{detail}");
            assert_eq!(err.classify(), SignerFailureClass::Permanent, "{detail}");
        }
    }

    #[test]
    fn transient_v2_statuses_keep_their_existing_classification() {
        let err = RemoteSigningError::from_v2_status(tonic::Status::new(
            tonic::Code::Unavailable,
            "signer restarting",
        ));

        assert_eq!(err.classify(), SignerFailureClass::Transient);
        assert!(err.is_retryable());
    }
}

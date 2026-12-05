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

//! Types for storing and representing misbehavior evidence.

use malachitebft_app_channel::app::types::MisbehaviorEvidence;
use malachitebft_core_types::{SignedProposal, SignedVote};

use crate::signing::PublicKey;
use crate::validator_set::ValidatorSet;
use crate::{Address, ArcContext, Height};

/// A pair of conflicting votes from the same validator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoubleVote {
    pub first: SignedVote<ArcContext>,
    pub second: SignedVote<ArcContext>,
}

/// A pair of conflicting proposals from the same validator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoubleProposal {
    pub first: SignedProposal<ArcContext>,
    pub second: SignedProposal<ArcContext>,
}

/// Evidence of misbehavior for a single validator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatorEvidence {
    pub address: Address,
    pub double_votes: Vec<DoubleVote>,
    pub double_proposals: Vec<DoubleProposal>,
    /// Signer key resolved at detection time. `None` on records stored before
    /// store V2, whose signatures are therefore unverifiable — `address` is
    /// `keccak256(pubkey)[..20]` and cannot be inverted.
    pub public_key: Option<PublicKey>,
}

/// Whether `key` derives `address`, so that signatures attributed to `address`
/// can be checked with it. A key that does not is treated as unusable rather than
/// trusted over the address.
pub fn key_derives(key: &PublicKey, address: &Address) -> bool {
    Address::from_public_key(key) == *address
}

impl ValidatorEvidence {
    /// Whether a consumer holding only this record can check its signatures:
    /// a key is stored and it [derives](key_derives) the reported address.
    pub fn is_verifiable(&self) -> bool {
        self.public_key
            .is_some_and(|key| key_derives(&key, &self.address))
    }
}

/// Misbehavior evidence collected during a height.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredMisbehaviorEvidence {
    pub height: Height,
    pub validators: Vec<ValidatorEvidence>,
}

impl StoredMisbehaviorEvidence {
    /// Build the stored form, resolving each offender's signing key from
    /// `validator_set`.
    ///
    /// The key is captured here because it is not recoverable later: `Address` is
    /// `keccak256(pubkey)[..20]`, and the validator set may rotate before the
    /// evidence is served. An offender missing from the set yields `None`, and the
    /// record is reported as unverifiable.
    pub fn from_misbehavior_evidence(
        height: Height,
        evidence: &MisbehaviorEvidence<ArcContext>,
        validator_set: &ValidatorSet,
    ) -> Self {
        use std::collections::BTreeMap;

        let signer_key = |addr: &Address| {
            validator_set
                .get_by_address(addr)
                .map(|validator| validator.public_key)
        };

        // Merge proposal and vote evidence per validator
        let mut validator_map: BTreeMap<Address, ValidatorEvidence> = BTreeMap::new();

        // Process vote evidence
        for (addr, double_votes) in evidence.votes.iter() {
            let double_votes = double_votes
                .iter()
                .map(|(first, second)| DoubleVote {
                    first: first.to_owned(),
                    second: second.to_owned(),
                })
                .collect();

            validator_map
                .entry(addr.to_owned())
                .or_insert_with(|| ValidatorEvidence {
                    address: addr.to_owned(),
                    double_votes: Vec::new(),
                    double_proposals: Vec::new(),
                    public_key: signer_key(addr),
                })
                .double_votes = double_votes;
        }

        // Process proposal evidence
        for (addr, double_proposals) in evidence.proposals.iter() {
            let double_proposals = double_proposals
                .iter()
                .map(|(first, second)| DoubleProposal {
                    first: first.to_owned(),
                    second: second.to_owned(),
                })
                .collect();

            validator_map
                .entry(addr.to_owned())
                .or_insert_with(|| ValidatorEvidence {
                    address: addr.to_owned(),
                    double_votes: Vec::new(),
                    double_proposals: Vec::new(),
                    public_key: signer_key(addr),
                })
                .double_proposals = double_proposals;
        }

        Self {
            height,
            validators: validator_map.into_values().collect(),
        }
    }

    /// Create an empty evidence struct for a given height.
    pub fn empty(height: Height) -> Self {
        Self {
            height,
            validators: Vec::new(),
        }
    }

    /// Check if there is any evidence.
    pub fn is_empty(&self) -> bool {
        self.validators.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signing::PrivateKey;
    use crate::validator_set::Validator;

    fn evidence(address: Address, public_key: Option<PublicKey>) -> ValidatorEvidence {
        ValidatorEvidence {
            address,
            double_votes: Vec::new(),
            double_proposals: Vec::new(),
            public_key,
        }
    }

    /// A detected pair of conflicting precommits from `address`.
    ///
    /// The evidence-map types live in crates this one does not depend on, so they
    /// are built through `Default` and reached by method call rather than named.
    fn detected_double_vote(height: Height, address: Address) -> MisbehaviorEvidence<ArcContext> {
        use malachitebft_core_types::{NilOrVal, SignedMessage};

        use crate::signing::Signature;
        use crate::{Round, ValueId, Vote, B256};

        let round = Round::new(0);
        let signature = Signature::from_bytes([0xef; 64]);

        let vote = |byte: u8| {
            SignedMessage::new(
                Vote::new_precommit(
                    height,
                    round,
                    NilOrVal::Val(ValueId::new(B256::repeat_byte(byte))),
                    address,
                ),
                signature,
            )
        };

        let mut evidence = MisbehaviorEvidence::<ArcContext> {
            proposals: Default::default(),
            votes: Default::default(),
        };
        evidence.votes.add(vote(0x11), vote(0x22));
        evidence
    }

    #[test]
    fn from_misbehavior_evidence_binds_the_offender_to_its_validator_set_key() {
        let key = PrivateKey::from([0x07; 32]).public_key();
        let validator = Validator::new(key, 10);
        let set = ValidatorSet::new(vec![validator.clone()]);
        let height = Height::new(4);

        let stored = StoredMisbehaviorEvidence::from_misbehavior_evidence(
            height,
            &detected_double_vote(height, validator.address),
            &set,
        );

        assert_eq!(stored.height, height);
        assert_eq!(stored.validators.len(), 1);
        assert_eq!(stored.validators[0].address, validator.address);
        assert_eq!(stored.validators[0].public_key, Some(key));
        assert_eq!(stored.validators[0].double_votes.len(), 1);
        assert!(stored.validators[0].is_verifiable());
    }

    #[test]
    fn from_misbehavior_evidence_leaves_an_offender_outside_the_set_without_a_key() {
        // An offender that has already rotated out of the set has no resolvable key,
        // and the record must say so rather than guess.
        let set = ValidatorSet::new(vec![Validator::new(
            PrivateKey::from([0x07; 32]).public_key(),
            10,
        )]);
        let height = Height::new(4);
        let stranger = Address::new([0x5a; 20]);

        let stored = StoredMisbehaviorEvidence::from_misbehavior_evidence(
            height,
            &detected_double_vote(height, stranger),
            &set,
        );

        assert_eq!(stored.validators.len(), 1);
        assert_eq!(stored.validators[0].address, stranger);
        assert_eq!(stored.validators[0].public_key, None);
        assert!(!stored.validators[0].is_verifiable());
    }

    #[test]
    fn is_verifiable_when_the_key_derives_the_reported_address() {
        let key = PrivateKey::from([0x07; 32]).public_key();
        let validator = Validator::new(key, 10);

        // A validator set lookup is what supplies the key in production, so pin
        // that its address and key agree by construction.
        let set = ValidatorSet::new(vec![validator.clone()]);
        let resolved = set.get_by_address(&validator.address).map(|v| v.public_key);
        assert_eq!(resolved, Some(key));

        assert!(evidence(validator.address, resolved).is_verifiable());
    }

    #[test]
    fn is_not_verifiable_without_a_key() {
        // How pre-store-V2 records and offenders absent from the set look.
        assert!(!evidence(Address::new([0x5a; 20]), None).is_verifiable());
    }

    #[test]
    fn is_not_verifiable_when_the_key_does_not_match_the_address() {
        let key = PrivateKey::from([0x07; 32]).public_key();
        assert!(!evidence(Address::new([0x5a; 20]), Some(key)).is_verifiable());
    }

    #[test]
    fn offender_absent_from_the_set_resolves_to_no_key() {
        let set = ValidatorSet::new(vec![Validator::new(
            PrivateKey::from([0x07; 32]).public_key(),
            10,
        )]);
        let stranger = Address::new([0x5a; 20]);

        assert!(set.get_by_address(&stranger).is_none());
        assert!(!evidence(stranger, None).is_verifiable());
    }
}

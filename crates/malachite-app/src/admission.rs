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

//! Checks proposed values against what consensus would keep at its per-round cap,
//! so Arc skips validating and storing values consensus would drop.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use malachitebft_app_channel::app::consensus::ValueAdmission;
use malachitebft_app_channel::app::engine::util::value_admission::ValueAdmissionReader;

use arc_consensus_types::{ArcContext, BlockHash, Height, Round, ValueId};

use crate::store::repositories::UndecidedBlocksRepository;

/// What consensus would keep at its per-round cap.
pub(crate) trait AdmissionCheck: Send {
    /// The height the check covers, or `None` until consensus is running.
    fn height(&self) -> Option<Height>;

    /// Whether consensus would keep `value_id` at `height` and `round`. An admitted
    /// value is recorded, so it counts toward the cap for later calls.
    fn admit(&mut self, height: Height, round: Round, value_id: &ValueId) -> bool;

    /// Whether [`Self::admit`] would keep `value_id`, without recording it.
    fn would_admit(&self, height: Height, round: Round, value_id: &ValueId) -> bool;
}

impl AdmissionCheck for ValueAdmission<ArcContext> {
    fn height(&self) -> Option<Height> {
        ValueAdmission::height(self)
    }

    fn admit(&mut self, height: Height, round: Round, value_id: &ValueId) -> bool {
        ValueAdmission::admit(self, height, round, value_id)
    }

    fn would_admit(&self, height: Height, round: Round, value_id: &ValueId) -> bool {
        self.clone().admit(height, round, value_id)
    }
}

/// Hands out checks against the latest snapshot consensus published.
pub(crate) trait AdmissionSource: Sync {
    fn check(&self) -> Box<dyn AdmissionCheck>;
}

impl AdmissionSource for ValueAdmissionReader<ArcContext> {
    fn check(&self) -> Box<dyn AdmissionCheck> {
        Box::new(self.snapshot())
    }
}

/// A check for one height, seeded with the undecided values Arc holds for it.
pub(crate) struct ValueGate {
    check: Box<dyn AdmissionCheck>,
    height: Height,
}

/// Per-height, per-round hashes of invalid proposals whose self-reported hash is
/// not canonical.
///
/// Such a proposal can never be stored as an undecided block (consensus must not
/// see a non-canonical value), so the store cannot seed it back into the next
/// admission gate. Without this record each fresh stream id at the same round
/// would bypass the per-round admission cap, costing one engine validation and
/// one forensic record every time. Recording the hash keeps it counted toward
/// the cap and makes an exact retry free.
#[derive(Default)]
pub(crate) struct NonCanonicalInvalidTombstones {
    by_height: Mutex<HashMap<Height, HashMap<Round, BTreeSet<BlockHash>>>>,
}

impl NonCanonicalInvalidTombstones {
    /// Records `hash` as an invalid non-canonical proposal at `height`/`round`.
    /// Entries for earlier heights are dropped so the map stays bounded.
    pub(crate) fn insert(&self, height: Height, round: Round, hash: BlockHash) {
        let mut by_height = self
            .by_height
            .lock()
            .expect("non-canonical tombstone lock poisoned");
        by_height.retain(|h, _| *h >= height);
        by_height
            .entry(height)
            .or_default()
            .entry(round)
            .or_default()
            .insert(hash);
    }

    /// Whether `hash` was already recorded at `height`/`round`.
    pub(crate) fn contains(&self, height: Height, round: Round, hash: &BlockHash) -> bool {
        let by_height = self
            .by_height
            .lock()
            .expect("non-canonical tombstone lock poisoned");
        by_height
            .get(&height)
            .and_then(|rounds| rounds.get(&round))
            .is_some_and(|hashes| hashes.contains(hash))
    }

    /// Every recorded `(round, hash)` at `height`, for seeding an admission gate.
    pub(crate) fn at_height(&self, height: Height) -> Vec<(Round, BlockHash)> {
        let by_height = self
            .by_height
            .lock()
            .expect("non-canonical tombstone lock poisoned");
        by_height
            .get(&height)
            .map(|rounds| {
                rounds
                    .iter()
                    .flat_map(|(round, hashes)| hashes.iter().map(move |hash| (*round, *hash)))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl ValueGate {
    /// The snapshot can lag behind consensus and miss values Arc already handed
    /// over, so every undecided value held for `height` is admitted first and
    /// counts toward the cap.
    pub(crate) async fn seeded<R: UndecidedBlocksRepository>(
        mut check: Box<dyn AdmissionCheck>,
        undecided_blocks: &R,
        height: Height,
    ) -> Result<Self, R::Error> {
        if check.height() == Some(height) {
            for (round, hash) in undecided_blocks.get_keys_by_height(height).await? {
                check.admit(height, round, &ValueId::new(hash));
            }
        }

        Ok(Self { check, height })
    }

    /// A gate that admits every value, as before consensus runs.
    #[cfg(test)]
    pub(crate) fn admitting_everything(height: Height) -> Self {
        Self {
            check: Box::new(testing::CapCheck::default()),
            height,
        }
    }

    /// Whether consensus would keep the value with self-reported hash `hash` at
    /// `round` of the gate's height. An admitted value counts toward the cap for
    /// later calls.
    pub(crate) fn admit(&mut self, round: Round, hash: BlockHash) -> bool {
        self.check.admit(self.height, round, &ValueId::new(hash))
    }

    /// Whether this gate enforces the per-round cap for its height, i.e. consensus
    /// has published a snapshot that covers it. Before that, every value is admitted.
    pub(crate) fn tracks_cap(&self) -> bool {
        self.check.height() == Some(self.height)
    }

    /// Whether [`Self::admit`] would keep the value, without counting it.
    pub(crate) fn would_admit(&self, round: Round, hash: BlockHash) -> bool {
        self.check
            .would_admit(self.height, round, &ValueId::new(hash))
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    use malachitebft_app_channel::app::consensus::{Params, State, ThresholdParams, ValuePayload};
    use malachitebft_app_channel::app::types::core::{NilOrVal, SignedMessage};

    use arc_consensus_types::signing::Signature;
    use arc_consensus_types::{ValidatorSet, Vote};

    use super::*;

    /// Consensus's own snapshot for `height`, from a fresh core `State` for
    /// `validator_set`, with a polka for each `(round, value_id)` formed by a
    /// prevote from every validator.
    pub(crate) fn real_snapshot(
        height: Height,
        validator_set: &ValidatorSet,
        polkas: &[(Round, ValueId)],
    ) -> ValueAdmission<ArcContext> {
        let address = validator_set.get_by_index(0).expect("a validator").address;
        let params = Params {
            address,
            threshold_params: ThresholdParams::default(),
            value_payload: ValuePayload::ProposalAndParts,
            enabled: true,
        };
        let mut state = State::new(
            ArcContext::new(),
            height,
            validator_set.clone(),
            params,
            16,
            16,
        );
        for (round, value_id) in polkas {
            for validator in validator_set.iter() {
                let vote =
                    Vote::new_prevote(height, *round, NilOrVal::Val(*value_id), validator.address);
                state
                    .driver
                    .votes_mut()
                    .apply_vote(SignedMessage::new(vote, Signature::test()), *round);
            }
        }
        state.value_admission()
    }

    impl AdmissionSource for ValueAdmission<ArcContext> {
        fn check(&self) -> Box<dyn AdmissionCheck> {
            Box::new(self.clone())
        }
    }

    /// A stand-in for consensus's snapshot: at its height, each round keeps up to
    /// `cap` distinct values, plus the values in `beyond_cap` (a polka or a
    /// matching entry at another round). Other heights admit every value.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct CapCheck {
        pub(crate) height: Option<Height>,
        pub(crate) cap: usize,
        pub(crate) beyond_cap: BTreeSet<ValueId>,
        pub(crate) rounds: BTreeMap<Round, BTreeSet<ValueId>>,
        /// Every `admit` call, in order, with its verdict.
        pub(crate) calls: Arc<Mutex<Vec<(Round, ValueId, bool)>>>,
    }

    impl CapCheck {
        pub(crate) fn at(height: Height, cap: usize) -> Self {
            Self {
                height: Some(height),
                cap,
                ..Self::default()
            }
        }

        pub(crate) fn calls(&self) -> Vec<(Round, ValueId, bool)> {
            self.calls.lock().expect("calls lock poisoned").clone()
        }
    }

    impl AdmissionCheck for CapCheck {
        fn height(&self) -> Option<Height> {
            self.height
        }

        fn admit(&mut self, height: Height, round: Round, value_id: &ValueId) -> bool {
            let admitted = self.would_admit(height, round, value_id);
            if admitted && self.height == Some(height) {
                self.rounds.entry(round).or_default().insert(*value_id);
            }
            self.calls
                .lock()
                .expect("calls lock poisoned")
                .push((round, *value_id, admitted));
            admitted
        }

        fn would_admit(&self, height: Height, round: Round, value_id: &ValueId) -> bool {
            if self.height != Some(height) {
                return true;
            }
            let held = self.rounds.get(&round);
            held.is_some_and(|values| values.contains(value_id))
                || held.map_or(0, |values| values.len()) < self.cap
                || self.beyond_cap.contains(value_id)
        }
    }

    impl AdmissionSource for CapCheck {
        fn check(&self) -> Box<dyn AdmissionCheck> {
            Box::new(self.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{real_snapshot, CapCheck};
    use super::*;

    use arc_consensus_types::{Validator, ValidatorSet};
    use arc_signer::local::PrivateKey;

    use crate::store::repositories::mocks::MockUndecidedBlocksRepository;

    fn id(byte: u8) -> ValueId {
        ValueId::new(BlockHash::repeat_byte(byte))
    }

    #[tokio::test]
    async fn seeded_gate_counts_held_values_toward_the_cap() {
        let height = Height::new(7);
        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_keys_by_height()
            .withf(move |h| *h == height)
            .times(1)
            .returning(|_| {
                Ok(vec![
                    (Round::new(0), BlockHash::repeat_byte(1)),
                    (Round::new(0), BlockHash::repeat_byte(2)),
                ])
            });

        let check = CapCheck::at(height, 2);
        let calls = check.clone();
        let mut gate = ValueGate::seeded(Box::new(check), &undecided_blocks, height)
            .await
            .unwrap();

        assert!(
            gate.admit(Round::new(0), BlockHash::repeat_byte(1)),
            "held value"
        );
        assert!(
            !gate.admit(Round::new(0), BlockHash::repeat_byte(3)),
            "past the cap"
        );
        assert!(
            gate.admit(Round::new(1), BlockHash::repeat_byte(3)),
            "other round"
        );
        assert_eq!(
            calls.calls()[..2],
            [(Round::new(0), id(1), true), (Round::new(0), id(2), true)],
            "held values are admitted before any new value"
        );
    }

    /// Against consensus's own snapshot, a value held at round 0 matches an
    /// entry there, so it is admitted at a round 1 already full with two others.
    #[tokio::test]
    async fn seeded_gate_admits_a_value_held_at_another_round_past_the_real_cap() {
        let height = Height::new(7);
        let (held, first, second, fresh) = (
            BlockHash::repeat_byte(1),
            BlockHash::repeat_byte(2),
            BlockHash::repeat_byte(3),
            BlockHash::repeat_byte(4),
        );
        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks
            .expect_get_keys_by_height()
            .times(1)
            .returning(move |_| {
                Ok(vec![
                    (Round::new(0), held),
                    (Round::new(1), first),
                    (Round::new(1), second),
                ])
            });
        let signing_key = PrivateKey::generate(rand::rngs::OsRng);
        let validator_set = ValidatorSet::new(vec![Validator::new(signing_key.public_key(), 1)]);
        let snapshot = real_snapshot(height, &validator_set, &[]);

        let mut gate = ValueGate::seeded(Box::new(snapshot), &undecided_blocks, height)
            .await
            .unwrap();

        assert!(!gate.admit(Round::new(1), fresh), "round 1 is full");
        assert!(
            gate.admit(Round::new(1), held),
            "matches the entry at round 0"
        );
    }

    #[tokio::test]
    async fn seeded_gate_skips_the_listing_for_another_height() {
        let height = Height::new(7);
        let mut undecided_blocks = MockUndecidedBlocksRepository::new();
        undecided_blocks.expect_get_keys_by_height().times(0);

        let mut not_running =
            ValueGate::seeded(Box::new(CapCheck::default()), &undecided_blocks, height)
                .await
                .unwrap();
        assert!(not_running.admit(Round::new(0), BlockHash::repeat_byte(9)));

        let mut earlier = ValueGate::seeded(
            Box::new(CapCheck::at(Height::new(6), 0)),
            &undecided_blocks,
            height,
        )
        .await
        .unwrap();
        assert!(earlier.admit(Round::new(0), BlockHash::repeat_byte(9)));
    }

    #[test]
    fn default_snapshot_admits_every_value() {
        let mut snapshot = ValueAdmission::<ArcContext>::default();
        let check: &mut dyn AdmissionCheck = &mut snapshot;
        assert_eq!(check.height(), None);
        assert!(check.admit(Height::new(1), Round::new(0), &id(1)));
    }
}

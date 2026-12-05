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

// adapted from https://github.com/informalsystems/malachite/tree/v0.4.0/code/crates/test
use core::slice;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::Arc;

use tracing::warn;

use alloy_primitives::keccak256;
use malachitebft_core_types::VotingPower;
use serde::{Deserialize, Serialize};
use ssz::Encode as _;
use ssz_derive::Encode;

use crate::signing::PublicKey;
use crate::{Address, ArcContext, B256};

/// Byte length of an ed25519 public key.
const PUBLIC_KEY_LEN: usize = 32;

/// Byte length of one [`Validator`] in the SSZ encoding (public key plus `u64` voting power).
const VALIDATOR_SSZ_LEN: usize = PUBLIC_KEY_LEN + size_of::<u64>();

/// A validator is a public key and voting power
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Validator {
    pub address: Address,
    pub public_key: PublicKey,
    pub voting_power: VotingPower,
}

impl Validator {
    pub fn new(public_key: PublicKey, voting_power: VotingPower) -> Self {
        Self {
            address: Address::from_public_key(&public_key),
            public_key,
            voting_power,
        }
    }
}

impl malachitebft_core_types::Validator<ArcContext> for Validator {
    fn address(&self) -> &Address {
        &self.address
    }

    fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    fn voting_power(&self) -> VotingPower {
        self.voting_power
    }
}

/// SSZ encoding of a validator: the ed25519 public key then the `u64` voting power. The address is
/// left out because the key already commits to it (`keccak256(public_key)[..20]`).
impl ssz::Encode for Validator {
    fn is_ssz_fixed_len() -> bool {
        true
    }

    fn ssz_append(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(self.public_key.as_bytes());
        self.voting_power.ssz_append(buf);
    }

    fn ssz_fixed_len() -> usize {
        VALIDATOR_SSZ_LEN
    }

    fn ssz_bytes_len(&self) -> usize {
        VALIDATOR_SSZ_LEN
    }
}

/// A validator set contains a list of validators ordered by voting power
/// (descending), then address, then public key. [`ValidatorSet::hash`] commits to this order.
///
/// The SSZ `Encode` here is unversioned: the bytes are just the validator list, with no schema tag.
/// [`ValidatorSet::hash`] commits to those bytes and a block header stores the result. The bytes
/// also depend on how `ValidatorSet::sort_validators` orders and deduplicates the set. If the
/// encoding or those rules ever change, gate the change behind a hardfork and bump the ArcPayload
/// and Header version with it. Otherwise a header written under the old rules and a node hashing
/// the same set under the new rules disagree on the hash.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Encode)]
#[ssz(struct_behaviour = "transparent")]
pub struct ValidatorSet {
    pub validators: Arc<Vec<Validator>>,
}

impl ValidatorSet {
    pub fn new(validators: impl IntoIterator<Item = Validator>) -> Self {
        let mut validators: Vec<_> = validators.into_iter().collect();
        ValidatorSet::sort_validators(&mut validators);

        assert!(!validators.is_empty());

        Self {
            validators: Arc::new(validators),
        }
    }

    /// Get the number of validators in the set
    pub fn len(&self) -> usize {
        self.validators.len()
    }

    /// Check if the set is empty
    pub fn is_empty(&self) -> bool {
        self.validators.is_empty()
    }

    /// Iterate over the validators in the set
    pub fn iter(&self) -> slice::Iter<'_, Validator> {
        self.validators.iter()
    }

    /// The total voting power of the validator set
    pub fn total_voting_power(&self) -> VotingPower {
        self.validators
            .iter()
            .try_fold(0u64, |acc, v| acc.checked_add(v.voting_power))
            .expect("total voting power overflow")
    }

    /// Get a validator by its index
    pub fn get_by_index(&self, index: usize) -> Option<&Validator> {
        self.validators.get(index)
    }

    /// Get a validator by its address
    pub fn get_by_address(&self, address: &Address) -> Option<&Validator> {
        self.validators.iter().find(|v| &v.address == address)
    }

    pub fn get_by_public_key(&self, public_key: &PublicKey) -> Option<&Validator> {
        self.validators.iter().find(|v| &v.public_key == public_key)
    }

    /// Sort by voting power (descending) and address (ascending), then keep one
    /// validator per address. A repeated address keeps the highest voting power.
    /// Equal power keeps the lesser public key, so the choice does not depend on
    /// input order.
    ///
    /// [`ValidatorSet::hash`] depends on these rules, so changing them must be gated behind a
    /// hardfork (see [`ValidatorSet`]).
    fn sort_validators(vals: &mut Vec<Validator>) {
        // Tendermint v0.34 orders validators by power descending, then address ascending.
        // Public key breaks ties for the same address so the kept entry is deterministic.
        use core::cmp::Reverse;
        vals.sort_unstable_by(|v1, v2| {
            let a = (Reverse(v1.voting_power), &v1.address, &v1.public_key);
            let b = (Reverse(v2.voting_power), &v2.address, &v2.public_key);
            a.cmp(&b)
        });

        let mut kept = HashMap::with_capacity(vals.len());
        vals.retain(|validator| match kept.entry(validator.address) {
            Entry::Vacant(slot) => {
                slot.insert((validator.voting_power, validator.public_key));
                true
            }
            Entry::Occupied(slot) => {
                let (voting_power, public_key) = *slot.get();
                if voting_power != validator.voting_power || public_key != validator.public_key {
                    warn!(
                        address = %validator.address,
                        "dropping a validator whose address is already kept"
                    );
                }
                false
            }
        });
    }

    pub fn get_keys(&self) -> Vec<PublicKey> {
        self.validators.iter().map(|v| v.public_key).collect()
    }

    /// Canonical, deterministic `keccak256` hash of the validator set.
    ///
    /// Hashes the set's SSZ encoding (each validator's public key and voting power) in
    /// `self.validators` order, so the caller must pass a set already in canonical order. Every set
    /// from [`ValidatorSet::new`] qualifies. A set assembled out of order (through the public field
    /// or an unsorted deserialized value) hashes to a different, non-canonical value.
    ///
    /// The block header stores this hash, so changing the encoding or the `sort_validators` rules
    /// must be gated behind a hardfork (see [`ValidatorSet`]).
    pub fn hash(&self) -> B256 {
        keccak256(self.as_ssz_bytes())
    }
}

impl malachitebft_core_types::ValidatorSet<ArcContext> for ValidatorSet {
    fn count(&self) -> usize {
        self.validators.len()
    }

    fn total_voting_power(&self) -> VotingPower {
        self.total_voting_power()
    }

    fn get_by_address(&self, address: &Address) -> Option<&Validator> {
        self.get_by_address(address)
    }

    fn get_by_index(&self, index: usize) -> Option<&Validator> {
        self.validators.get(index)
    }
}

#[cfg(test)]
mod tests {
    use core::cmp::Reverse;
    use std::collections::hash_map::Entry;
    use std::collections::{HashMap, HashSet};

    use proptest::prelude::*;
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;
    use rand::SeedableRng;
    use ssz::Encode as _;

    use super::*;
    use crate::signing::PrivateKey;
    use crate::B256;

    fn validator(seed: u8, voting_power: u64) -> Validator {
        Validator::new(PrivateKey::from([seed; 32]).public_key(), voting_power)
    }

    fn three_validators() -> ValidatorSet {
        ValidatorSet::new([validator(1, 100), validator(2, 200), validator(3, 300)])
    }

    /// keccak256 of the empty set encoding (an empty validator list, so zero bytes).
    const EMPTY_SET_HASH: B256 =
        alloy_primitives::b256!("c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470");

    #[test]
    fn hash_is_stable() {
        let set = three_validators();
        goldie::assert_json!(&serde_json::json!({
            "ssz": alloy_primitives::hex::encode(set.as_ssz_bytes()),
            "hash": format!("{}", set.hash()),
        }));
    }

    #[test]
    fn hash_is_stable_across_sort_rules() {
        let a = validator(1, 100);
        let b = validator(2, 200);
        let c = validator(3, 300);
        let d = validator(4, 300);
        let other_key = validator(5, 200).public_key;

        let set = ValidatorSet::new([
            Validator {
                voting_power: 50,
                ..a.clone()
            },
            Validator {
                public_key: other_key,
                ..b.clone()
            },
            d.clone(),
            b.clone(),
            a.clone(),
            c.clone(),
        ]);

        assert_eq!(set.len(), 4);
        assert_eq!(
            set.get_by_address(&a.address).map(|v| v.voting_power),
            Some(100)
        );
        assert_eq!(
            set.get_by_address(&b.address).map(|v| v.public_key),
            Some(b.public_key.min(other_key))
        );
        let mut tied = [c.address, d.address];
        tied.sort();
        assert_eq!([set.validators[0].address, set.validators[1].address], tied);

        goldie::assert_json!(&serde_json::json!({
            "ssz": alloy_primitives::hex::encode(set.as_ssz_bytes()),
            "hash": format!("{}", set.hash()),
        }));
    }

    #[test]
    fn new_canonicalizes_so_hash_ignores_input_order() {
        let a = validator(1, 10);
        let b = validator(2, 20);
        let c = validator(3, 30);
        let forward = ValidatorSet::new([a.clone(), b.clone(), c.clone()]);
        let reversed = ValidatorSet::new([c, b, a]);
        assert_eq!(forward.hash(), reversed.hash());
    }

    #[test]
    fn hash_changes_when_voting_power_changes() {
        let changed = ValidatorSet::new([validator(1, 100), validator(2, 201), validator(3, 300)]);
        assert_ne!(three_validators().hash(), changed.hash());
    }

    #[test]
    fn hash_changes_when_a_public_key_changes() {
        let changed = ValidatorSet::new([validator(1, 100), validator(2, 200), validator(4, 300)]);
        assert_ne!(three_validators().hash(), changed.hash());
    }

    #[test]
    fn hash_changes_when_a_validator_is_dropped() {
        let dropped = ValidatorSet::new([validator(1, 100), validator(2, 200)]);
        assert_ne!(three_validators().hash(), dropped.hash());
    }

    #[test]
    fn empty_set_hash_is_pinned_and_nonzero() {
        let empty = ValidatorSet::default();
        assert!(empty.is_empty());
        assert_eq!(empty.hash(), EMPTY_SET_HASH);
        assert_ne!(empty.hash(), B256::ZERO);
    }

    fn validator_set_strategy() -> impl Strategy<Value = ValidatorSet> {
        prop::collection::vec((any::<[u8; 32]>(), any::<u64>()), 1..=6).prop_map(|entries| {
            ValidatorSet::new(
                entries.into_iter().map(|(seed, power)| {
                    Validator::new(PrivateKey::from(seed).public_key(), power)
                }),
            )
        })
    }

    proptest! {
        #[test]
        fn hash_matches_rebuild_and_separates_distinct_sets(
            a in validator_set_strategy(),
            b in validator_set_strategy(),
        ) {
            let rebuilt = ValidatorSet::new(a.iter().cloned());
            prop_assert_eq!(a.hash(), rebuilt.hash());

            if a.validators == b.validators {
                prop_assert_eq!(a.hash(), b.hash());
            } else {
                prop_assert_ne!(a.hash(), b.hash());
            }
        }
    }

    fn keys_from_seed(seed: u64, n: usize) -> Vec<PublicKey> {
        let mut rng = StdRng::seed_from_u64(seed);
        (0..n)
            .map(|_| PrivateKey::generate(&mut rng).public_key())
            .collect()
    }

    /// Build validators that may share addresses: each entry picks an address key and
    /// a public key from the pool (they need not match), plus a voting power.
    fn validators_from_entries(
        seed: u64,
        key_count: usize,
        entries: &[(usize, usize, u64)],
    ) -> Vec<Validator> {
        let keys = keys_from_seed(seed, key_count);
        entries
            .iter()
            .map(
                |&(address_key_idx, public_key_idx, voting_power)| Validator {
                    address: Address::from_public_key(&keys[address_key_idx]),
                    public_key: keys[public_key_idx],
                    voting_power,
                },
            )
            .collect()
    }

    /// Order-independent spec of [`ValidatorSet::sort_validators`]: one winner per
    /// address (highest voting power, then lesser public key), then Tendermint order.
    fn reference_collapse(vals: &[Validator]) -> Vec<Validator> {
        let mut winners: HashMap<Address, Validator> = HashMap::new();
        for validator in vals {
            match winners.entry(validator.address) {
                Entry::Vacant(slot) => {
                    slot.insert(validator.clone());
                }
                Entry::Occupied(mut slot) => {
                    let current = slot.get();
                    if (Reverse(validator.voting_power), &validator.public_key)
                        < (Reverse(current.voting_power), &current.public_key)
                    {
                        slot.insert(validator.clone());
                    }
                }
            }
        }

        let mut collapsed: Vec<Validator> = winners.into_values().collect();
        collapsed.sort_unstable_by(|v1, v2| {
            (Reverse(v1.voting_power), &v1.address, &v1.public_key).cmp(&(
                Reverse(v2.voting_power),
                &v2.address,
                &v2.public_key,
            ))
        });
        collapsed
    }

    /// Non-empty validator lists that may contain duplicate addresses.
    fn arb_validators() -> impl Strategy<Value = Vec<Validator>> {
        (1usize..=16).prop_flat_map(|key_count| {
            (
                any::<u64>(),
                prop::collection::vec((0..key_count, 0..key_count, 0u64..=10_000), 1..=32),
            )
                .prop_map(move |(seed, entries)| validators_from_entries(seed, key_count, &entries))
        })
    }

    #[test]
    #[should_panic(expected = "total voting power overflow")]
    fn total_voting_power_overflow_panics() {
        let mut rng = StdRng::seed_from_u64(0x42);

        let sk1 = PrivateKey::generate(&mut rng);
        let sk2 = PrivateKey::generate(&mut rng);

        let v1 = Validator::new(sk1.public_key(), u64::MAX);
        let v2 = Validator::new(sk2.public_key(), 1);

        let vs = ValidatorSet::new(vec![v1, v2]);
        let _ = vs.total_voting_power();
    }

    #[test]
    #[should_panic]
    fn new_empty_panics() {
        let _ = ValidatorSet::new(Vec::<Validator>::new());
    }

    proptest! {
        /// With unique addresses, the public-key tiebreaker and address retain are
        /// no-ops, so the result matches the Tendermint v0.34 (power, address) order.
        #[test]
        fn unique_addresses_match_legacy_power_address_order(
            seed in any::<u64>(),
            powers in prop::collection::vec(any::<u64>(), 1..=64),
        ) {
            let mut rng = StdRng::seed_from_u64(seed);
            let validators: Vec<Validator> = powers
                .into_iter()
                .map(|voting_power| {
                    Validator::new(PrivateKey::generate(&mut rng).public_key(), voting_power)
                })
                .collect();

            let mut seen = HashSet::with_capacity(validators.len());
            prop_assume!(validators.iter().all(|v| seen.insert(v.address)));

            let mut expected = validators.clone();
            expected.sort_unstable_by(|v1, v2| {
                (Reverse(v1.voting_power), &v1.address)
                    .cmp(&(Reverse(v2.voting_power), &v2.address))
            });

            let mut actual = validators;
            ValidatorSet::sort_validators(&mut actual);

            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn sort_validators_matches_reference(validators in arb_validators()) {
            let expected = reference_collapse(&validators);
            let mut actual = validators;
            ValidatorSet::sort_validators(&mut actual);
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn validator_set_new_is_order_independent(
            validators in arb_validators(),
            shuffle_seed in any::<u64>(),
        ) {
            let mut shuffled = validators.clone();
            shuffled.shuffle(&mut StdRng::seed_from_u64(shuffle_seed));

            prop_assert_eq!(
                ValidatorSet::new(validators),
                ValidatorSet::new(shuffled),
            );
        }

        #[test]
        fn total_voting_power_matches_kept_sum(validators in arb_validators()) {
            let set = ValidatorSet::new(validators);
            let Some(expected) = set
                .validators
                .iter()
                .try_fold(0u64, |acc, v| acc.checked_add(v.voting_power))
            else {
                // Overflow is covered by `total_voting_power_overflow_panics`.
                return Ok(());
            };
            prop_assert_eq!(set.total_voting_power(), expected);
        }
    }
}

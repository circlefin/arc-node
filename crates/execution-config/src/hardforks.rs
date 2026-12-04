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

extern crate alloc;

use alloc::vec;
use alloy_primitives::U256;
use alloy_serde::OtherFields;
use once_cell::sync::Lazy as LazyLock;
use reth_chainspec::hardfork;
use reth_ethereum_forks::{ChainHardforks, EthereumHardfork, ForkCondition, Hardfork};

// ref: [OpHardfork](https://docs.rs/alloy-op-hardforks/latest/alloy_op_hardforks/enum.OpHardfork.html)
hardfork!(
    #[derive(serde::Serialize, serde::Deserialize, Default)]
    ArcHardfork {
        Zero3, // v0.3 hardfork, align to Ethereum Prague
        Zero4, // v0.4 hardfork, align to Ethereum Prague
        Zero5, // v0.5 hardfork, align to Ethereum Prague
        #[default]
        Zero6, // v0.6 hardfork
        Zero7, // v0.7 hardfork — batch (Multicall3From) and memo contracts
        Zero8, // v0.8 hardfork — delegatecall rejections charge the uniform early-revert penalty
        Zero9, // v0.9 hardfork
        Poseidon2BabyBear16, // opt-in Poseidon2 permutation for custom genesis files
    }
);

// define our extra genesis info (hardfork table)
// ref: [OpGenesisInfo](https://docs.rs/op-alloy-rpc-types/0.19.0/op_alloy_rpc_types/struct.OpGenesisInfo.html)
#[derive(Default, Debug, Clone, Copy, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcGenesisInfo {
    /// v0.3 hardfork block
    pub zero_3_block: Option<u64>,
    /// v0.4 hardfork block
    pub zero_4_block: Option<u64>,
    /// v0.5 hardfork block
    pub zero_5_block: Option<u64>,
    /// v0.6 hardfork block
    pub zero_6_block: Option<u64>,
    /// v0.7 hardfork timestamp for genesis-configured chains.
    ///
    /// Built-in network schedules are defined in `ARC_*_HARDFORKS` and may activate
    /// earlier Arc hardforks by timestamp, e.g. testnet Zero5/Zero6.
    pub zero_7_time: Option<u64>,
    /// v0.8 hardfork timestamp for genesis-configured chains.
    pub zero_8_time: Option<u64>,
    /// v0.9 hardfork timestamp for genesis-configured chains.
    pub zero_9_time: Option<u64>,
    /// Activate the experimental BabyBear permutation on a custom chain.
    pub poseidon2_baby_bear16_time: Option<u64>,
}

impl ArcGenesisInfo {
    /// Extract the Arc-specific genesis info from a genesis file.
    pub fn extract_from(others: &OtherFields) -> Option<Self> {
        Self::try_from(others).ok()
    }

    pub fn get_hardfork_conditions(&self) -> Vec<(ArcHardfork, ForkCondition)> {
        let mut hardforks = Vec::new();
        for (fork_block, hardfork) in [
            (self.zero_3_block, ArcHardfork::Zero3),
            (self.zero_4_block, ArcHardfork::Zero4),
            (self.zero_5_block, ArcHardfork::Zero5),
            (self.zero_6_block, ArcHardfork::Zero6),
        ] {
            if let Some(fork_block) = fork_block {
                hardforks.push((hardfork, ForkCondition::Block(fork_block)));
            }
        }
        // Zero7+ activate by timestamp (see field doc on ArcGenesisInfo).
        if let Some(time) = self.zero_7_time {
            hardforks.push((ArcHardfork::Zero7, ForkCondition::Timestamp(time)));
        }
        if let Some(time) = self.zero_8_time {
            hardforks.push((ArcHardfork::Zero8, ForkCondition::Timestamp(time)));
        }
        if let Some(time) = self.zero_9_time {
            hardforks.push((ArcHardfork::Zero9, ForkCondition::Timestamp(time)));
        }
        if let Some(time) = self.poseidon2_baby_bear16_time {
            hardforks.push((
                ArcHardfork::Poseidon2BabyBear16,
                ForkCondition::Timestamp(time),
            ));
        }
        hardforks
    }
}

impl TryFrom<&OtherFields> for ArcGenesisInfo {
    type Error = serde_json::Error;

    fn try_from(others: &OtherFields) -> Result<Self, Self::Error> {
        others.deserialize_as()
    }
}

/// Feature-flag style hardfork information for EVM level.
///
/// Each hardfork can be independently enabled without implying other hardforks.
/// This allows different networks to have different hardfork activation orders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArcHardforkFlags {
    zero3: bool,
    zero4: bool,
    zero5: bool,
    zero6: bool,
    zero7: bool,
    zero8: bool,
    zero9: bool,
    poseidon2_baby_bear16: bool,
}

impl ArcHardforkFlags {
    /// Check if a specific hardfork is active.
    pub fn is_active(&self, hardfork: ArcHardfork) -> bool {
        match hardfork {
            ArcHardfork::Zero3 => self.zero3,
            ArcHardfork::Zero4 => self.zero4,
            ArcHardfork::Zero5 => self.zero5,
            ArcHardfork::Zero6 => self.zero6,
            ArcHardfork::Zero7 => self.zero7,
            ArcHardfork::Zero8 => self.zero8,
            ArcHardfork::Zero9 => self.zero9,
            ArcHardfork::Poseidon2BabyBear16 => self.poseidon2_baby_bear16,
        }
    }

    /// Set a specific hardfork flag.
    fn set(&mut self, hardfork: ArcHardfork, value: bool) {
        match hardfork {
            ArcHardfork::Zero3 => self.zero3 = value,
            ArcHardfork::Zero4 => self.zero4 = value,
            ArcHardfork::Zero5 => self.zero5 = value,
            ArcHardfork::Zero6 => self.zero6 = value,
            ArcHardfork::Zero7 => self.zero7 = value,
            ArcHardfork::Zero8 => self.zero8 = value,
            ArcHardfork::Zero9 => self.zero9 = value,
            ArcHardfork::Poseidon2BabyBear16 => self.poseidon2_baby_bear16 = value,
        }
    }

    /// Create flags from chain hardforks at a given (block, timestamp).
    ///
    /// Arc hardfork activation is network-specific: some forks activate by block and
    /// others by timestamp. Evaluate both dimensions so timestamp-based testnet
    /// Zero5/Zero6 and block-based devnet Zero5/Zero6 are both handled correctly.
    pub fn from_chain_hardforks(hardforks: &ChainHardforks, block: u64, timestamp: u64) -> Self {
        let mut flags = Self::default();
        for &hf in ArcHardfork::VARIANTS {
            if hardforks.is_fork_active_at_block(hf, block)
                || hardforks.is_fork_active_at_timestamp(hf, timestamp)
            {
                flags.set(hf, true);
            }
        }
        flags
    }

    /// Create flags with specific hardforks enabled.
    #[cfg(any(feature = "test-utils", test))]
    pub fn with(hardforks: &[ArcHardfork]) -> Self {
        let mut flags = Self::default();
        for &hf in hardforks {
            flags.set(hf, true);
        }
        flags
    }

    /// Returns an iterator over all possible hardfork flag combinations (2^n for n hardforks).
    ///
    /// This is useful for exhaustive testing to ensure code works correctly
    /// regardless of which hardforks are active, including non-sequential
    /// activation (e.g., Zero4 without Zero3).
    #[cfg(any(feature = "test-utils", test))]
    pub fn all_combinations() -> impl Iterator<Item = Self> {
        let n = ArcHardfork::VARIANTS.len();
        // generate 2^n combinations
        (0..(1 << n)).map(move |bits| {
            let mut flags = Self::default();
            for (i, &hf) in ArcHardfork::VARIANTS.iter().enumerate() {
                if bits & (1 << i) != 0 {
                    flags.set(hf, true);
                }
            }
            flags
        })
    }
}

/// Checks whether an Arc hardfork is active at the given `(block_number, block_timestamp)`,
/// covering both block-based and timestamp-based activation.
///
/// **Use this for any runtime gating of Arc hardforks.** Zero7+ activates by timestamp on
/// every network, and Zero5/Zero6 activate by timestamp on testnet. A bare
/// `is_fork_active_at_block(hf, n)` silently returns `false` for timestamp-activated forks,
/// so the corresponding EVM/validation behaviour would never trigger.
///
/// The OR is safe by construction: `ForkCondition::active_at_block` and `active_at_timestamp`
/// both pattern-match the variant before comparing values, so a `Timestamp(_)` fork never
/// matches the block branch and vice versa — the two checks are mutually exclusive per fork.
///
/// Mirrors the dual-check pattern in [`ArcHardforkFlags::from_chain_hardforks`].
pub fn is_arc_fork_active<CS: reth_chainspec::Hardforks>(
    chain_spec: &CS,
    fork: ArcHardfork,
    block_number: u64,
    block_timestamp: u64,
) -> bool {
    chain_spec.is_fork_active_at_block(fork, block_number)
        || chain_spec.is_fork_active_at_timestamp(fork, block_timestamp)
}

// Reference Ethereum forks
// - https://github.com/ethereum/execution-specs/blob/forks/osaka/README.md
// - https://github.com/paradigmxyz/reth/blob/91defb2f9c9522007436ba6f41098d73e41cc34c/crates/ethereum/hardforks/src/hardforks/dev.rs#L14
pub(crate) static BASE_FORKS: LazyLock<ChainHardforks> = LazyLock::new(|| {
    ChainHardforks::new(vec![
        (EthereumHardfork::Frontier.boxed(), ForkCondition::Block(0)),
        (EthereumHardfork::Homestead.boxed(), ForkCondition::Block(0)),
        (EthereumHardfork::Tangerine.boxed(), ForkCondition::Block(0)),
        (
            EthereumHardfork::SpuriousDragon.boxed(),
            ForkCondition::Block(0),
        ),
        (EthereumHardfork::Byzantium.boxed(), ForkCondition::Block(0)),
        (
            EthereumHardfork::Constantinople.boxed(),
            ForkCondition::Block(0),
        ),
        (
            EthereumHardfork::Petersburg.boxed(),
            ForkCondition::Block(0),
        ),
        (EthereumHardfork::Istanbul.boxed(), ForkCondition::Block(0)),
        (
            EthereumHardfork::MuirGlacier.boxed(),
            ForkCondition::Block(0),
        ),
        (EthereumHardfork::Berlin.boxed(), ForkCondition::Block(0)),
        (EthereumHardfork::London.boxed(), ForkCondition::Block(0)),
        (
            EthereumHardfork::ArrowGlacier.boxed(),
            ForkCondition::Block(0),
        ),
        (
            EthereumHardfork::GrayGlacier.boxed(),
            ForkCondition::Block(0),
        ),
        (
            EthereumHardfork::Paris.boxed(),
            ForkCondition::TTD {
                activation_block_number: 0,
                fork_block: None,
                total_difficulty: U256::ZERO,
            },
        ),
        (
            EthereumHardfork::Shanghai.boxed(),
            ForkCondition::Timestamp(0),
        ),
        (
            EthereumHardfork::Cancun.boxed(),
            ForkCondition::Timestamp(0),
        ),
        (
            EthereumHardfork::Prague.boxed(),
            ForkCondition::Timestamp(0),
        ),
    ])
});

/// Localdev includes the base Ethereum forks, Osaka, and all Arc forks except opt-in ones.
#[cfg(test)]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "Fork counts are bounded by the enum sizes"
)]
pub(crate) fn expected_localdev_fork_count() -> usize {
    let bundled_arc_forks = ArcHardfork::VARIANTS
        .iter()
        .filter(|&&fork| fork != ArcHardfork::Poseidon2BabyBear16)
        .count();
    BASE_FORKS.len() + 1 + bundled_arc_forks
}

/// Arc Local Dev network (1337) hardforks.
pub static ARC_LOCALDEV_HARDFORKS: LazyLock<ChainHardforks> = LazyLock::new(|| {
    let mut forks = BASE_FORKS.clone();
    forks.insert(ArcHardfork::Zero3.boxed(), ForkCondition::Block(0));
    forks.insert(ArcHardfork::Zero4.boxed(), ForkCondition::Block(0));
    // Zero5 : Osaka — paired per convention above
    forks.insert(EthereumHardfork::Osaka.boxed(), ForkCondition::Timestamp(0));
    forks.insert(ArcHardfork::Zero5.boxed(), ForkCondition::Block(0));
    forks.insert(ArcHardfork::Zero6.boxed(), ForkCondition::Block(0));
    // Zero7+ activate by timestamp to keep the EIP-2124 fork-id stable across
    // mixed-version peers (block-based forks declared after a timestamp fork break
    // ForkFilter's BTreeMap ordering).
    forks.insert(ArcHardfork::Zero7.boxed(), ForkCondition::Timestamp(0));
    forks.insert(ArcHardfork::Zero8.boxed(), ForkCondition::Timestamp(0));
    forks.insert(ArcHardfork::Zero9.boxed(), ForkCondition::Timestamp(0));
    forks
});

/// Arc Mainnet network (5042) hardforks.
pub static ARC_MAINNET_HARDFORKS: LazyLock<ChainHardforks> = LazyLock::new(|| {
    let mut forks = BASE_FORKS.clone();
    forks.insert(ArcHardfork::Zero3.boxed(), ForkCondition::Block(0));
    forks.insert(ArcHardfork::Zero4.boxed(), ForkCondition::Block(0));
    // Zero5 : Osaka — paired per convention above
    forks.insert(EthereumHardfork::Osaka.boxed(), ForkCondition::Timestamp(0));
    forks.insert(ArcHardfork::Zero5.boxed(), ForkCondition::Block(0));
    forks.insert(ArcHardfork::Zero6.boxed(), ForkCondition::Block(0));
    forks.insert(
        ArcHardfork::Zero7.boxed(),
        ForkCondition::Timestamp(ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET),
    );
    forks.insert(
        ArcHardfork::Zero8.boxed(),
        ForkCondition::Timestamp(ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET),
    );
    forks.insert(
        ArcHardfork::Zero9.boxed(),
        ForkCondition::Timestamp(ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET),
    );
    forks
});

/// Arc Devnet network (5042001) hardforks.
pub static ARC_DEVNET_HARDFORKS: LazyLock<ChainHardforks> = LazyLock::new(|| {
    let mut forks = BASE_FORKS.clone();
    forks.insert(
        ArcHardfork::Zero3.boxed(),
        ForkCondition::Block(ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_DEVNET),
    );
    forks.insert(
        ArcHardfork::Zero4.boxed(),
        ForkCondition::Block(ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_DEVNET),
    );
    forks.insert(
        EthereumHardfork::Osaka.boxed(),
        ForkCondition::Timestamp(ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET),
    );
    forks.insert(
        ArcHardfork::Zero5.boxed(),
        ForkCondition::Block(ARC_ZERO5_HARDFORK_BLOCK_ACTIVATION_DEVNET),
    );
    forks.insert(
        ArcHardfork::Zero6.boxed(),
        ForkCondition::Block(ARC_ZERO6_HARDFORK_BLOCK_ACTIVATION_DEVNET),
    );
    forks.insert(
        ArcHardfork::Zero7.boxed(),
        ForkCondition::Timestamp(ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET),
    );
    forks.insert(
        ArcHardfork::Zero8.boxed(),
        ForkCondition::Timestamp(ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET),
    );
    forks.insert(
        ArcHardfork::Zero9.boxed(),
        ForkCondition::Timestamp(ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET),
    );
    forks
});

/// Arc Testnet network (5042002) hardforks.
pub static ARC_TESTNET_HARDFORKS: LazyLock<ChainHardforks> = LazyLock::new(|| {
    let mut forks = BASE_FORKS.clone();
    forks.insert(
        ArcHardfork::Zero3.boxed(),
        ForkCondition::Block(ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_TESTNET),
    );
    forks.insert(
        ArcHardfork::Zero4.boxed(),
        ForkCondition::Block(ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_TESTNET),
    );
    forks.insert(
        EthereumHardfork::Osaka.boxed(),
        ForkCondition::Timestamp(ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET),
    );
    // Zero5/Zero6 must activate by timestamp
    // (not block) — declaring them as Block-after-Osaka would trigger the EIP-2124
    // BTreeMap-ordering bug for any peer that doesn't have them declared yet.
    forks.insert(
        ArcHardfork::Zero5.boxed(),
        ForkCondition::Timestamp(ARC_ZERO5_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET),
    );
    forks.insert(
        ArcHardfork::Zero6.boxed(),
        ForkCondition::Timestamp(ARC_ZERO6_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET),
    );
    forks.insert(
        ArcHardfork::Zero7.boxed(),
        ForkCondition::Timestamp(ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET),
    );
    forks.insert(
        ArcHardfork::Zero8.boxed(),
        ForkCondition::Timestamp(ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET),
    );
    forks.insert(
        ArcHardfork::Zero9.boxed(),
        ForkCondition::Timestamp(ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET),
    );

    forks
});

/// Constants
/// Zero3
pub const ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_DEVNET: u64 = 7437594;
pub const ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_TESTNET: u64 = 11172019;
/// Zero4
pub const ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_DEVNET: u64 = 19491165;
pub const ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_TESTNET: u64 = 26148086;
/// Zero5
pub const ARC_ZERO5_HARDFORK_BLOCK_ACTIVATION_DEVNET: u64 = 32371192;
// Zero5/Zero6 and Osaka are already activated on testnet/mainnet.
pub const ARC_ZERO5_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET: u64 = 1779894517;
/// Zero6
pub const ARC_ZERO6_HARDFORK_BLOCK_ACTIVATION_DEVNET: u64 = 40033853;
pub const ARC_ZERO6_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET: u64 = 1779894517;
/// Osaka (paired with Zero5)
pub const ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET: u64 = 1775483400;
pub const ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET: u64 = 1779890400;
/// Zero7
pub const ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET: u64 = 1780495200;
pub const ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET: u64 = 1781791200;
pub const ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET: u64 = 1789052400;
/// Zero8
pub const ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET: u64 = 1787756400;
pub const ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET: u64 = 1788447600;
pub const ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET: u64 = 1789052400;
/// Zero9
pub const ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET: u64 = 1795618800;
pub const ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET: u64 = 1796655600;
pub const ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET: u64 = 1797346800;

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_genesis::Genesis;

    #[test]
    fn test_arc_hardfork_names() {
        assert_eq!(ArcHardfork::Zero3.name(), "Zero3");
        assert_eq!(ArcHardfork::Zero4.name(), "Zero4");
        assert_eq!(ArcHardfork::Zero5.name(), "Zero5");
        assert_eq!(ArcHardfork::Zero6.name(), "Zero6");
        assert_eq!(ArcHardfork::Zero7.name(), "Zero7");
        assert_eq!(ArcHardfork::Zero8.name(), "Zero8");
        assert_eq!(ArcHardfork::Zero9.name(), "Zero9");
    }

    #[test]
    fn test_arc_hardfork_flags() {
        // Test default (no hardforks active)
        let flags = ArcHardforkFlags::default();
        assert!(!flags.is_active(ArcHardfork::Zero3));
        assert!(!flags.is_active(ArcHardfork::Zero4));
        assert!(!flags.is_active(ArcHardfork::Zero5));
        assert!(!flags.is_active(ArcHardfork::Zero6));
        assert!(!flags.is_active(ArcHardfork::Zero7));
        assert!(!flags.is_active(ArcHardfork::Zero8));
        assert!(!flags.is_active(ArcHardfork::Zero9));

        // Test from chain hardforks - localdev has all Arc hardforks active at genesis
        let flags = ArcHardforkFlags::from_chain_hardforks(&ARC_LOCALDEV_HARDFORKS, 0, 0);
        assert!(flags.is_active(ArcHardfork::Zero3));
        assert!(flags.is_active(ArcHardfork::Zero4));
        assert!(flags.is_active(ArcHardfork::Zero5));
        assert!(flags.is_active(ArcHardfork::Zero6));
        assert!(flags.is_active(ArcHardfork::Zero7));
        assert!(flags.is_active(ArcHardfork::Zero8));
        assert!(flags.is_active(ArcHardfork::Zero9));

        // Test from chain hardforks - devnet has Zero3 and Zero4 active after their activation blocks
        let flags = ArcHardforkFlags::from_chain_hardforks(
            &ARC_DEVNET_HARDFORKS,
            ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_DEVNET,
            0,
        );
        assert!(flags.is_active(ArcHardfork::Zero3));
        assert!(flags.is_active(ArcHardfork::Zero4));
        assert!(!flags.is_active(ArcHardfork::Zero5));
        assert!(!flags.is_active(ArcHardfork::Zero6));
        assert!(!flags.is_active(ArcHardfork::Zero7));
        assert!(!flags.is_active(ArcHardfork::Zero8));
        assert!(!flags.is_active(ArcHardfork::Zero9));

        // Test from chain hardforks - devnet before Zero4 activation
        let flags = ArcHardforkFlags::from_chain_hardforks(
            &ARC_DEVNET_HARDFORKS,
            ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_DEVNET - 1,
            0,
        );
        assert!(flags.is_active(ArcHardfork::Zero3));
        assert!(!flags.is_active(ArcHardfork::Zero4));

        // Test from chain hardforks - devnet before Zero3 activation
        let flags = ArcHardforkFlags::from_chain_hardforks(
            &ARC_DEVNET_HARDFORKS,
            ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_DEVNET - 1,
            0,
        );
        assert!(!flags.is_active(ArcHardfork::Zero3));
        assert!(!flags.is_active(ArcHardfork::Zero4));

        // Test with() helper
        let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero3]);
        assert!(flags.is_active(ArcHardfork::Zero3));
        assert!(!flags.is_active(ArcHardfork::Zero4));

        let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero4]);
        assert!(!flags.is_active(ArcHardfork::Zero3));
        assert!(flags.is_active(ArcHardfork::Zero4));

        let flags = ArcHardforkFlags::with(&[ArcHardfork::Zero3, ArcHardfork::Zero4]);
        assert!(flags.is_active(ArcHardfork::Zero3));
        assert!(flags.is_active(ArcHardfork::Zero4));

        let flags = ArcHardforkFlags::with(&[]);
        assert!(!flags.is_active(ArcHardfork::Zero3));
        assert!(!flags.is_active(ArcHardfork::Zero4));

        // Test all_combinations() helper - should yield 2^n combinations for n hardforks
        let combinations: Vec<_> = ArcHardforkFlags::all_combinations().collect();
        assert_eq!(combinations.len(), 1 << ArcHardfork::VARIANTS.len());

        // Verify some key combinations are present
        assert!(combinations.contains(&ArcHardforkFlags::with(&[])));
        assert!(combinations.contains(&ArcHardforkFlags::with(&[ArcHardfork::Zero3])));
        assert!(combinations.contains(&ArcHardforkFlags::with(&[ArcHardfork::Zero4])));
        assert!(combinations.contains(&ArcHardforkFlags::with(&[
            ArcHardfork::Zero3,
            ArcHardfork::Zero4
        ])));
        assert!(combinations.contains(&ArcHardforkFlags::with(&[
            ArcHardfork::Zero3,
            ArcHardfork::Zero4,
            ArcHardfork::Zero5,
            ArcHardfork::Zero6,
            ArcHardfork::Zero7,
            ArcHardfork::Zero8,
            ArcHardfork::Zero9,
        ])));
    }

    #[test]
    fn poseidon2_custom_genesis_timestamp() {
        let genesis: Genesis =
            serde_json::from_str(r#"{ "config": {"poseidon2BabyBear16Time": 123} }"#)
                .expect("valid test genesis");
        let info = ArcGenesisInfo::extract_from(&genesis.config.extra_fields).expect("Arc fields");
        let mut forks = BASE_FORKS.clone();
        for (fork, condition) in info.get_hardfork_conditions() {
            forks.insert(fork, condition);
        }
        assert!(!ArcHardforkFlags::from_chain_hardforks(&forks, 1000, 122)
            .is_active(ArcHardfork::Poseidon2BabyBear16));
        assert!(ArcHardforkFlags::from_chain_hardforks(&forks, 1000, 123)
            .is_active(ArcHardfork::Poseidon2BabyBear16));
        for bundled in [
            &*ARC_LOCALDEV_HARDFORKS,
            &*ARC_MAINNET_HARDFORKS,
            &*ARC_DEVNET_HARDFORKS,
            &*ARC_TESTNET_HARDFORKS,
        ] {
            assert!(bundled.get(ArcHardfork::Poseidon2BabyBear16).is_none());
        }
    }

    #[test]
    fn test_parse_arc_hardfork_from_genesis() {
        let s = r#"{ "config": { "zero3Block": 123123, "zero4Block": 223881, "zero5Block": 323496, "zero6Block": 423000, "zero7Time": 1800000000, "zero8Time": 1900000000, "zero9Time": 2000000000 } }"#;

        let genesis = serde_json::from_str::<Genesis>(s).expect("Failed to parse genesis");
        let info = ArcGenesisInfo::extract_from(&genesis.config.extra_fields)
            .expect("Failed to extract genesis info");
        assert_eq!(info.zero_3_block, Some(123123));
        assert_eq!(info.zero_4_block, Some(223881));
        assert_eq!(info.zero_5_block, Some(323496));
        assert_eq!(info.zero_6_block, Some(423000));
        assert_eq!(info.zero_7_time, Some(1800000000));
        assert_eq!(info.zero_8_time, Some(1900000000));
        assert_eq!(info.zero_9_time, Some(2000000000));
    }

    // Verify ethereum hardforks are supported for all networks.
    fn assert_base_hardforks(forks: &ChainHardforks) {
        assert!(!forks.is_empty());

        // Ethereum hardforks not supported
        assert_eq!(forks.get(EthereumHardfork::Dao), None);

        // Ethereum hardforks supported
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Frontier, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Homestead, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Tangerine, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::SpuriousDragon, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Byzantium, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Constantinople, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Petersburg, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Istanbul, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Berlin, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::London, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::Paris, 0));
        // hardforks for delay the difficulty bomb
        assert!(forks.is_fork_active_at_block(EthereumHardfork::MuirGlacier, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::ArrowGlacier, 0));
        assert!(forks.is_fork_active_at_block(EthereumHardfork::GrayGlacier, 0));
        // Time based hardforks
        assert!(forks.is_fork_active_at_timestamp(EthereumHardfork::Shanghai, 0));
        assert!(forks.is_fork_active_at_timestamp(EthereumHardfork::Cancun, 0));
        assert!(forks.is_fork_active_at_timestamp(EthereumHardfork::Prague, 0));
    }

    #[test]
    fn test_arc_base_hardforks() {
        let forks = BASE_FORKS.clone();
        assert_base_hardforks(&forks);
        assert_eq!(forks.len(), 17);
    }

    #[test]
    fn test_arc_localdev_forks() {
        let forks = ARC_LOCALDEV_HARDFORKS.clone();
        assert_base_hardforks(&forks);
        assert_eq!(forks.len(), expected_localdev_fork_count());

        // verify hardfork zero3 block
        assert!(!forks.is_fork_active_at_timestamp(ArcHardfork::Zero3, 0));
        assert!(forks.is_fork_active_at_block(ArcHardfork::Zero3, 0));

        // verify hardfork zero4 block
        assert!(!forks.is_fork_active_at_timestamp(ArcHardfork::Zero4, 0));
        assert!(forks.is_fork_active_at_block(ArcHardfork::Zero4, 0));

        // verify hardfork zero5 block
        assert!(!forks.is_fork_active_at_timestamp(ArcHardfork::Zero5, 0));
        assert!(forks.is_fork_active_at_block(ArcHardfork::Zero5, 0));

        // verify hardfork zero6 block
        assert!(!forks.is_fork_active_at_timestamp(ArcHardfork::Zero6, 0));
        assert!(forks.is_fork_active_at_block(ArcHardfork::Zero6, 0));

        // Zero7 activates by timestamp (Arc convention from Zero7 onward).
        assert!(forks.is_fork_active_at_timestamp(ArcHardfork::Zero7, 0));
        assert!(!forks.is_fork_active_at_block(ArcHardfork::Zero7, 0));

        // Zero8 activates by timestamp (Arc convention from Zero7 onward).
        assert!(forks.is_fork_active_at_timestamp(ArcHardfork::Zero8, 0));
        assert!(!forks.is_fork_active_at_block(ArcHardfork::Zero8, 0));

        // Zero9 activates by timestamp (Arc convention from Zero7 onward).
        assert!(forks.is_fork_active_at_timestamp(ArcHardfork::Zero9, 0));
        assert!(!forks.is_fork_active_at_block(ArcHardfork::Zero9, 0));
    }

    #[test]
    fn test_arc_devnet_forks() {
        let forks = ARC_DEVNET_HARDFORKS.clone();
        assert_base_hardforks(&forks);
        assert_eq!(forks.len(), 25);

        // verify hardfork zero3 block
        assert_eq!(
            forks.get(ArcHardfork::Zero3),
            Some(ForkCondition::Block(
                ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_block(
            ArcHardfork::Zero3,
            ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_block(
            ArcHardfork::Zero3,
            ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_DEVNET
        ));

        // verify hardfork zero4 block
        assert_eq!(
            forks.get(ArcHardfork::Zero4),
            Some(ForkCondition::Block(
                ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_block(
            ArcHardfork::Zero4,
            ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_block(
            ArcHardfork::Zero4,
            ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_DEVNET
        ));

        // verify hardfork zero5 block
        assert_eq!(
            forks.get(ArcHardfork::Zero5),
            Some(ForkCondition::Block(
                ARC_ZERO5_HARDFORK_BLOCK_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_block(
            ArcHardfork::Zero5,
            ARC_ZERO5_HARDFORK_BLOCK_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_block(
            ArcHardfork::Zero5,
            ARC_ZERO5_HARDFORK_BLOCK_ACTIVATION_DEVNET
        ));

        // verify osaka timestamp
        assert_eq!(
            forks.get(EthereumHardfork::Osaka),
            Some(ForkCondition::Timestamp(
                ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            EthereumHardfork::Osaka,
            ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            EthereumHardfork::Osaka,
            ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
        ));

        // verify hardfork zero6 block
        assert_eq!(
            forks.get(ArcHardfork::Zero6),
            Some(ForkCondition::Block(
                ARC_ZERO6_HARDFORK_BLOCK_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_block(
            ArcHardfork::Zero6,
            ARC_ZERO6_HARDFORK_BLOCK_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_block(
            ArcHardfork::Zero6,
            ARC_ZERO6_HARDFORK_BLOCK_ACTIVATION_DEVNET
        ));

        // verify hardfork zero7 timestamp
        assert_eq!(
            forks.get(ArcHardfork::Zero7),
            Some(ForkCondition::Timestamp(
                ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero7,
            ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero7,
            ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
        ));
        // verify hardfork zero8 timestamp
        assert_eq!(
            forks.get(ArcHardfork::Zero8),
            Some(ForkCondition::Timestamp(
                ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero8,
            ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero8,
            ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
        ));
        // verify hardfork zero9 timestamp
        assert_eq!(
            forks.get(ArcHardfork::Zero9),
            Some(ForkCondition::Timestamp(
                ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero9,
            ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero9,
            ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_DEVNET
        ));
    }

    #[test]
    fn test_arc_testnet_forks() {
        let forks = ARC_TESTNET_HARDFORKS.clone();
        assert_base_hardforks(&forks);
        assert_eq!(forks.len(), 25);

        // verify hardfork zero3 block
        assert_eq!(
            forks.get(ArcHardfork::Zero3),
            Some(ForkCondition::Block(
                ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_block(
            ArcHardfork::Zero3,
            ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_block(
            ArcHardfork::Zero3,
            ARC_ZERO3_HARDFORK_BLOCK_ACTIVATION_TESTNET
        ));

        // verify hardfork zero4 block
        assert_eq!(
            forks.get(ArcHardfork::Zero4),
            Some(ForkCondition::Block(
                ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_block(
            ArcHardfork::Zero4,
            ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_block(
            ArcHardfork::Zero4,
            ARC_ZERO4_HARDFORK_BLOCK_ACTIVATION_TESTNET
        ));

        // verify osaka timestamp
        assert_eq!(
            forks.get(EthereumHardfork::Osaka),
            Some(ForkCondition::Timestamp(
                ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            EthereumHardfork::Osaka,
            ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            EthereumHardfork::Osaka,
            ARC_OSAKA_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
        ));

        // verify hardfork zero5 timestamp (testnet activates Zero5 by timestamp)
        assert_eq!(
            forks.get(ArcHardfork::Zero5),
            Some(ForkCondition::Timestamp(
                ARC_ZERO5_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero5,
            ARC_ZERO5_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero5,
            ARC_ZERO5_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
        ));

        // verify hardfork zero6 timestamp (testnet activates Zero6 by timestamp)
        assert_eq!(
            forks.get(ArcHardfork::Zero6),
            Some(ForkCondition::Timestamp(
                ARC_ZERO6_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero6,
            ARC_ZERO6_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero6,
            ARC_ZERO6_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
        ));

        // verify hardfork zero7 timestamp
        assert_eq!(
            forks.get(ArcHardfork::Zero7),
            Some(ForkCondition::Timestamp(
                ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero7,
            ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero7,
            ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
        ));

        // verify hardfork zero8 timestamp
        assert_eq!(
            forks.get(ArcHardfork::Zero8),
            Some(ForkCondition::Timestamp(
                ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero8,
            ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero8,
            ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
        ));

        // verify hardfork zero9 timestamp
        assert_eq!(
            forks.get(ArcHardfork::Zero9),
            Some(ForkCondition::Timestamp(
                ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
            ))
        );
        assert!(!forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero9,
            ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET - 1
        ));
        assert!(forks.is_fork_active_at_timestamp(
            ArcHardfork::Zero9,
            ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_TESTNET
        ));
    }

    /// Per-network policy: from a given cutoff hardfork (inclusive) onward, all
    /// declarations MUST activate by timestamp.
    ///
    /// Background — once any timestamp-based fork is in a network's `ChainHardforks`,
    /// adding a future `ForkCondition::Block(n>0)` to the same table breaks EIP-2124
    /// peering with binaries that don't have the new fork declared (the BTreeMap
    /// ordering in alloy-eip2124 folds the new Block key into the existing Time
    /// entry's cumulative hash). The cutoff is per-network:
    ///
    ///  - mainnet: Zero7+ (Zero3-Zero6 are at Block(0), filtered out by alloy
    ///    before the cumulative hash is built — they don't trigger the bug).
    ///  - devnet: Zero7+. Zero5/Zero6 were declared as Block before this invariant
    ///    was understood; the v0.6.1↔v0.7.1 mismatch was the operational cost.
    ///    Going forward, Zero7+ MUST be Timestamp to prevent recurrence.
    ///  - testnet: Zero5+. Testnet has external validators we cannot coordinate
    ///    a chainspec change with, so the cutoff is stricter — every fork after
    ///    Osaka must be Timestamp.
    ///
    /// Localdev is intentionally omitted: it activates everything at genesis, and
    /// `Block(0)` / `Timestamp(0)` keys are filtered out by alloy-eip2124, so no
    /// future-block-fork shape can arise.
    #[test]
    fn test_no_future_block_forks_per_network() {
        // `ArcHardfork::VARIANTS` is the canonical ordering (Zero3, Zero4, ..., Zero7,
        // and any future variants appended to the enum). The cutoff names where the
        // timestamp-only invariant starts taking effect.
        let policy: &[(&str, &ChainHardforks, ArcHardfork)] = &[
            ("devnet", &*ARC_DEVNET_HARDFORKS, ArcHardfork::Zero7),
            ("testnet", &*ARC_TESTNET_HARDFORKS, ArcHardfork::Zero5),
            ("mainnet", &*ARC_MAINNET_HARDFORKS, ArcHardfork::Zero7),
        ];

        for &(name, forks, cutoff) in policy {
            let cutoff_idx = ArcHardfork::VARIANTS
                .iter()
                .position(|hf| *hf == cutoff)
                .expect("cutoff hardfork must be in ArcHardfork::VARIANTS");

            for hf in ArcHardfork::VARIANTS[cutoff_idx..].iter().copied() {
                let Some(cond) = forks.get(hf) else { continue };
                match cond {
                    ForkCondition::Timestamp(_) => {}
                    ForkCondition::Block(0) => {} // genesis-equivalent, filtered by alloy-eip2124
                    other => panic!(
                        "{name}: hardfork {hf:?} must activate by timestamp \
                         (or be Block(0)), got {other:?}. Cutoff for this network \
                         is {cutoff:?}+. See test_arc_hardfork_ids for the EIP-2124 \
                         invariant.",
                    ),
                }
            }
        }
    }

    /// `is_arc_fork_active` must dispatch on the fork's condition variant — a block-based
    /// fork only cares about `block_number`, a timestamp-based fork only cares about
    /// `block_timestamp`. The OR cannot cross-talk between dimensions.
    #[test]
    fn test_is_arc_fork_active_dispatches_by_variant() {
        // Build a minimal chainspec with Zero3 as Block(100) and Zero5 as Timestamp(2_000).
        let mut forks = BASE_FORKS.clone();
        forks.insert(ArcHardfork::Zero3.boxed(), ForkCondition::Block(100));
        forks.insert(ArcHardfork::Zero5.boxed(), ForkCondition::Timestamp(2_000));
        let spec = crate::chainspec::ArcChainSpec::new(reth_chainspec::ChainSpec {
            hardforks: forks,
            ..reth_chainspec::ChainSpec::from_genesis(alloy_genesis::Genesis::default())
        });

        // Zero3 is Block(100). Only block_number matters.
        assert!(!is_arc_fork_active(&spec, ArcHardfork::Zero3, 99, 0));
        assert!(is_arc_fork_active(&spec, ArcHardfork::Zero3, 100, 0));
        // A block_timestamp huge enough to exceed Zero5's Timestamp(2_000) must NOT
        // accidentally activate Zero3 — Zero3's variant is Block, so the timestamp branch
        // returns false for it regardless of value.
        assert!(!is_arc_fork_active(&spec, ArcHardfork::Zero3, 99, u64::MAX));

        // Zero5 is Timestamp(2_000). Only block_timestamp matters.
        assert!(!is_arc_fork_active(&spec, ArcHardfork::Zero5, 0, 1_999));
        assert!(is_arc_fork_active(&spec, ArcHardfork::Zero5, 0, 2_000));
        // Likewise a block_number that coincidentally exceeds Zero5's u64 value (2_000)
        // must NOT activate Zero5 — Zero5's variant is Timestamp, the block branch is false.
        assert!(!is_arc_fork_active(
            &spec,
            ArcHardfork::Zero5,
            u64::MAX,
            1_999
        ));

        // Undeclared fork: both branches false.
        assert!(!is_arc_fork_active(
            &spec,
            ArcHardfork::Zero7,
            u64::MAX,
            u64::MAX
        ));
    }
}

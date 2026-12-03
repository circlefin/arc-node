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

//! Default CLI args for the Reth `node` subcommand.
//!
//! Sets Arc's default values on the node subcommand's args.
//! User-passed flags override these defaults as usual.

use std::collections::HashMap;

use clap::Command;

/// Built-in Arc default flags for the `node` subcommand (used to derive arg default overrides).
pub(crate) const ARC_DEFAULT_NODE_FLAGS: &[&str] = &[
    // Reads at `latest` need the head block to stay in memory until it is
    // persisted; with no memory block buffer target set, reth keeps the newest
    // `min(threshold, 5)` blocks. Masking must be 0: reth requires
    // `masking + buffer < threshold` otherwise.
    "--engine.num-state-masking-blocks=0",
    "--engine.persistence-backpressure-threshold=16",
    "--engine.persistence-threshold=5",
    "--rpc.pending-block=none",
    "--rpc.txfeecap=1000",
    // Pending transactions do not survive a restart.
    "--txpool.disable-transactions-backup",
    // Caps the per-request gas budget on `eth_call`, `eth_estimateGas`, and
    // the trace/debug call variants. 30M matches genesis `blockGasLimit` and
    // stays well below every chainspec ceiling. Operators raise it via
    // `--rpc.gascap N`.
    "--rpc.gascap=30000000",
    // Aborts a database read transaction held longer than this many seconds,
    // failing the request that opened it. Reth's 300 s default let slow RPC
    // reads hold transactions for minutes. `0` removes the limit.
    "--db.read-transaction-timeout=60",
];

// Subcommand name for the `node` subcommand.
const NODE_SUBCOMMAND: &str = "node";

/// Patches the node subcommand's args so their default values are Arc's.
pub fn patch_node_command_defaults(root_cmd: Command) -> Command {
    let overrides: HashMap<_, _> = arc_node_arg_default_overrides().collect();
    root_cmd.mut_subcommand(NODE_SUBCOMMAND, |subcmd| {
        subcmd.mut_args(|arg| {
            if let Some(long_name) = arg.get_long() {
                if let Some(&arc_val) = overrides.get(long_name) {
                    return arg.default_value(arc_val);
                }
            }
            arg
        })
    })
}

/// Returns `(long_name, value)` for each flag in `ARC_DEFAULT_NODE_FLAGS`.
/// Flags with `=` use that value; flags without (e.g. `--http`, `--ws`) get `"true"`.
fn arc_node_arg_default_overrides() -> impl Iterator<Item = (&'static str, &'static str)> {
    ARC_DEFAULT_NODE_FLAGS.iter().filter_map(|f| {
        let s = f.strip_prefix("--")?;
        let (name, val) = s.split_once('=').unwrap_or((s, "true"));
        Some((name, val))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Arg, Args, Command, FromArgMatches};
    use reth_node_core::args::EngineArgs;
    use std::collections::HashMap;

    #[test]
    fn test_arg_default_overrides_derived_from_const() {
        let overrides: HashMap<_, _> = arc_node_arg_default_overrides().collect();
        let mut expected = HashMap::new();
        expected.insert("engine.num-state-masking-blocks", "0");
        expected.insert("engine.persistence-backpressure-threshold", "16");
        expected.insert("engine.persistence-threshold", "5");
        expected.insert("rpc.pending-block", "none");
        expected.insert("rpc.txfeecap", "1000");
        expected.insert("rpc.gascap", "30000000");
        expected.insert("db.read-transaction-timeout", "60");
        expected.insert("txpool.disable-transactions-backup", "true");

        assert_eq!(
            overrides, expected,
            "Overrides should match expected defaults"
        );
    }

    #[test]
    fn test_patch_node_command_defaults_applies_default() {
        let cmd = Command::new("bin").subcommand(
            Command::new(NODE_SUBCOMMAND).arg(
                Arg::new("rpc.txfeecap")
                    .long("rpc.txfeecap")
                    .default_value("1.0"),
            ),
        );
        let patched = patch_node_command_defaults(cmd);
        let args_matches = patched.get_matches_from(["bin", "node"]);
        let node_matches = args_matches.subcommand_matches(NODE_SUBCOMMAND).unwrap();

        assert_eq!(
            node_matches.get_one::<String>("rpc.txfeecap").cloned(),
            Some("1000".to_string()),
            "Arc default overrides Reth default"
        );
    }

    /// Arc's engine defaults pass reth's startup validation and keep the
    /// newest 5 canonical blocks in memory.
    #[test]
    fn test_engine_defaults_pass_reth_validation() {
        let node = EngineArgs::augment_args(Command::new(NODE_SUBCOMMAND));
        let patched = patch_node_command_defaults(Command::new("bin").subcommand(node));
        let args_matches = patched.get_matches_from(["bin", "node"]);
        let node_matches = args_matches.subcommand_matches(NODE_SUBCOMMAND).unwrap();
        let engine = EngineArgs::from_arg_matches(node_matches).unwrap();

        engine
            .validate()
            .expect("reth accepts Arc's engine defaults");
        assert_eq!(engine.persistence_threshold, 5);
        assert_eq!(engine.memory_block_buffer_target(), 5);
        assert_eq!(engine.num_state_masking_blocks(), 0);
        assert_eq!(engine.persistence_backpressure_threshold(), 16);
    }

    /// `--rpc.gascap` default flips from Reth's 50M to Arc's 30M when the
    /// operator does not pass the flag.
    #[test]
    fn test_rpc_gascap_default_is_thirty_million() {
        let cmd = Command::new("bin").subcommand(
            Command::new(NODE_SUBCOMMAND).arg(
                Arg::new("rpc.gascap")
                    .long("rpc.gascap")
                    .default_value("50000000"),
            ),
        );
        let patched = patch_node_command_defaults(cmd);
        let args_matches = patched.get_matches_from(["bin", "node"]);
        let node_matches = args_matches.subcommand_matches(NODE_SUBCOMMAND).unwrap();

        assert_eq!(
            node_matches.get_one::<String>("rpc.gascap").cloned(),
            Some("30000000".to_string()),
            "Arc default (30M) overrides Reth's stock 50M"
        );
    }

    /// Explicit `--rpc.gascap` from the operator wins over Arc's default.
    #[test]
    fn test_explicit_rpc_gascap_overrides_arc_default() {
        let cmd = Command::new("bin").subcommand(
            Command::new(NODE_SUBCOMMAND).arg(
                Arg::new("rpc.gascap")
                    .long("rpc.gascap")
                    .default_value("50000000"),
            ),
        );
        let patched = patch_node_command_defaults(cmd);
        let args_matches = patched.get_matches_from(["bin", "node", "--rpc.gascap=12345"]);
        let node_matches = args_matches.subcommand_matches(NODE_SUBCOMMAND).unwrap();

        assert_eq!(
            node_matches.get_one::<String>("rpc.gascap").cloned(),
            Some("12345".to_string()),
            "Explicit operator value beats the Arc default"
        );
    }
}

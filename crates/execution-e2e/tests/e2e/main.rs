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

#![allow(clippy::arithmetic_side_effects)]

mod arc_rpc_namespace;
mod base_fee;
mod beneficiary_blocklist;
mod block_hash_history;
mod block_production;
mod call_from_trace;
mod call_from_trace_corner_cases;
mod call_from_trace_differential;
mod denylist;
mod denylist_startup_status;
mod eip161_empty_account_clearing;
mod eip7708_denylist;
mod eip7708_edge_cases;
mod eip7708_hardfork_transition;
mod eip7708_log_format;
mod eip7708_native_transfer;
mod eip7708_nested;
mod eip7708_payload_validation;
mod eip7708_precompile;
mod eip7708_staticcall;
mod eip7708_zero_address;
mod evict_unincludable_txs;
mod execution_cache_recreated_account;
mod gas_limit_validation;
mod hardfork_transition;
mod header_version;
mod helpers;
mod invalid_tx_list;
mod ipc_only_rpc_methods;
mod native_transfer_balance;
mod new_payload_params;
mod p256_precompile;
mod pending_rpc;
mod pq_precompile;
mod proposer;
mod raw_tx_params_shapes;
mod selfdestruct_beneficiary;
mod selfdestruct_constructor_halt;
mod simulate_trace_transfers;
mod simulated_block_timestamp;
mod sparse_trie_payload_state_root;
mod static_rpc_gas_cap;
mod system_txs;
mod trace_byte_limit;
mod trace_log_visibility;
mod transaction;
mod withdrawals_payload_validation;

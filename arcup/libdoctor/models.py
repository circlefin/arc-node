# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from typing import Any, Callable, Optional

SCHEMA_VERSION = "1.0"
DEFAULT_EL_URL = "http://127.0.0.1:8545"
DEFAULT_CL_URL = "http://127.0.0.1:31000"
TESTNET_CHAIN_ID = 5042002
TESTNET_REFERENCE_URL = "https://rpc.testnet.arc.network"
DEFAULT_OBSERVE_SECONDS = 15.0
DEFAULT_TIMEOUT_SECONDS = 5.0
HISTORY_DEPTH = 100
CL_ACCEPT = "application/vnd.arc.v1+json"

EXIT_HEALTHY = 0
EXIT_UNHEALTHY = 1
EXIT_INCOMPLETE = 2

SleepFn = Callable[[float], None]


class OverallState(str, Enum):
    HEALTHY = "HEALTHY"
    DEGRADED = "DEGRADED"
    UNHEALTHY = "UNHEALTHY"
    UNKNOWN = "UNKNOWN"


class CheckStatus(str, Enum):
    PASS = "PASS"
    WARN = "WARN"
    FAIL = "FAIL"
    UNKNOWN = "UNKNOWN"


@dataclass
class CheckResult:
    id: str
    status: CheckStatus
    summary: str
    detail: dict[str, Any] = field(default_factory=dict)


@dataclass
class DoctorConfig:
    el_url: str = DEFAULT_EL_URL
    cl_url: str = DEFAULT_CL_URL
    reference_url: Optional[str] = None
    observe_seconds: float = DEFAULT_OBSERVE_SECONDS
    timeout_seconds: float = DEFAULT_TIMEOUT_SECONDS
    output_format: str = "text"


@dataclass
class HeightSample:
    el_height: Optional[int] = None
    cl_height: Optional[int] = None
    reference_height: Optional[int] = None
    el_error: Optional[str] = None
    cl_error: Optional[str] = None
    reference_error: Optional[str] = None


@dataclass
class ElSnapshot:
    url: str
    unreachable: bool = False
    error: Optional[str] = None
    chain_id: Optional[int] = None
    syncing: Any = None
    syncing_error: Optional[str] = None
    peer_count: Optional[int] = None
    peer_count_error: Optional[str] = None
    arc_version: Any = None
    arc_version_error: Optional[str] = None
    client_version: Any = None
    client_version_error: Optional[str] = None


@dataclass
class ClSnapshot:
    url: str
    unreachable: bool = False
    error: Optional[str] = None
    health: Any = None
    ready_status: Optional[int] = None
    ready_body: Any = None
    ready_error: Optional[str] = None
    status: Any = None
    height: Optional[int] = None
    db_latest_height: Optional[int] = None
    history_min_height: Optional[int] = None
    round: Any = None
    address: Optional[str] = None
    public_key: Optional[str] = None
    sync_state: Optional[str] = None
    is_validator: bool = False
    voting_power: Any = None
    version: Any = None
    version_error: Optional[str] = None
    network_error: Optional[str] = None
    peer_count: Optional[int] = None
    connected_peer_ids: list[str] = field(default_factory=list)
    persistent_peer_ids: Optional[list[str]] = None
    missing_persistent_peers: list[str] = field(default_factory=list)
    peer_id: Optional[str] = None


@dataclass
class ReferenceSnapshot:
    url: Optional[str] = None
    missing_url: bool = False
    unreachable: bool = False
    error: Optional[str] = None
    chain_id: Optional[int] = None


@dataclass
class Participation:
    commit_records: Optional[int] = None
    signed_commit_heights: Optional[int] = None
    assigned_live_proposals: Optional[int] = None
    successful_live_proposals: Optional[int] = None
    failed_live_proposals: Optional[int] = None
    error: Optional[str] = None


@dataclass
class HistoryWindow:
    start_height: int
    count: int


@dataclass
class Observation:
    el: ElSnapshot
    cl: ClSnapshot
    reference: ReferenceSnapshot
    sample_first: HeightSample = field(default_factory=HeightSample)
    sample_second: HeightSample = field(default_factory=HeightSample)
    participation: Participation = field(default_factory=Participation)
    history: Optional[HistoryWindow] = None


@dataclass
class DiagnosticReport:
    schema_version: str
    overall: OverallState
    checks: list[CheckResult]
    observation: Observation
    exit_code: int

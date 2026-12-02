# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

from typing import Optional

from libdoctor.models import (
    CheckResult,
    CheckStatus,
    Observation,
    OverallState,
    Participation,
)


def check_el_reachable(obs: Observation) -> Optional[CheckResult]:
    el = obs.el
    if el.unreachable:
        return CheckResult(
            id="el_reachable",
            status=CheckStatus.FAIL,
            summary="Execution JSON-RPC is unreachable or malformed",
            detail={"error": el.error},
        )
    return CheckResult(
        id="el_reachable",
        status=CheckStatus.PASS,
        summary="Execution JSON-RPC is reachable",
        detail={
            "chain_id": el.chain_id,
            "version": el.arc_version,
            "client_version": el.client_version,
        },
    )


def check_cl_reachable(obs: Observation) -> Optional[CheckResult]:
    cl = obs.cl
    if cl.unreachable:
        return CheckResult(
            id="cl_reachable",
            status=CheckStatus.FAIL,
            summary="Consensus REST API is unreachable or malformed",
            detail={"error": cl.error},
        )
    return CheckResult(
        id="cl_reachable",
        status=CheckStatus.PASS,
        summary="Consensus REST API is reachable",
        detail={
            "health": cl.health,
            "ready": cl.ready_status,
            "sync_state": cl.sync_state,
            "version": cl.version,
        },
    )


def check_reference_rpc(obs: Observation) -> Optional[CheckResult]:
    ref = obs.reference
    if ref.missing_url:
        return CheckResult(
            id="reference_rpc",
            status=CheckStatus.UNKNOWN,
            summary="Reference RPC is not configured",
            detail={"error": ref.error},
        )
    if ref.unreachable:
        return CheckResult(
            id="reference_rpc",
            status=CheckStatus.UNKNOWN,
            summary="Reference RPC is unreachable or malformed",
            detail={"error": ref.error},
        )
    return None


def check_chain_id(obs: Observation) -> Optional[CheckResult]:
    local = obs.el.chain_id
    remote = obs.reference.chain_id
    if not isinstance(remote, int):
        return None
    if not isinstance(local, int):
        return CheckResult(
            id="chain_id",
            status=CheckStatus.UNKNOWN,
            summary="Local chain ID is unavailable for comparison",
            detail={"local_chain_id": local, "reference_chain_id": remote},
        )
    if local != remote:
        return CheckResult(
            id="chain_id",
            status=CheckStatus.FAIL,
            summary="Local and reference chain IDs differ",
            detail={"local_chain_id": local, "reference_chain_id": remote},
        )
    return CheckResult(
        id="chain_id",
        status=CheckStatus.PASS,
        summary="Local and reference chain IDs match",
        detail={"chain_id": remote},
    )


def check_el_syncing(obs: Observation) -> Optional[CheckResult]:
    if obs.el.unreachable:
        return None
    if obs.el.syncing_error:
        return CheckResult(
            id="el_syncing",
            status=CheckStatus.UNKNOWN,
            summary="Could not read execution sync status",
            detail={"error": obs.el.syncing_error},
        )
    syncing = obs.el.syncing
    if syncing is True or (isinstance(syncing, dict) and syncing):
        return CheckResult(
            id="el_syncing",
            status=CheckStatus.WARN,
            summary="Execution layer reports syncing",
            detail={"syncing": syncing},
        )
    if syncing is False:
        return CheckResult(
            id="el_syncing",
            status=CheckStatus.PASS,
            summary="Execution layer is not syncing",
        )
    return None


def check_cl_ready(obs: Observation) -> Optional[CheckResult]:
    if obs.cl.unreachable:
        return None
    cl = obs.cl
    if cl.ready_status == 503 or cl.sync_state == "CatchingUp":
        return CheckResult(
            id="cl_ready",
            status=CheckStatus.WARN,
            summary="Consensus layer is catching up",
            detail={"ready_status": cl.ready_status, "sync_state": cl.sync_state},
        )
    if cl.ready_status == 200 or cl.sync_state == "InSync":
        return CheckResult(
            id="cl_ready",
            status=CheckStatus.PASS,
            summary="Consensus layer reports ready / in sync",
            detail={"ready_status": cl.ready_status, "sync_state": cl.sync_state},
        )
    if cl.ready_error:
        return CheckResult(
            id="cl_ready",
            status=CheckStatus.UNKNOWN,
            summary="Could not read consensus ready status",
            detail={"error": cl.ready_error},
        )
    return None


def check_cl_peers(obs: Observation) -> Optional[CheckResult]:
    if obs.cl.unreachable:
        return None
    if obs.cl.peer_count is None:
        return CheckResult(
            id="cl_peers",
            status=CheckStatus.UNKNOWN,
            summary="Could not read consensus peer count",
            detail={"error": obs.cl.network_error},
        )
    if obs.cl.peer_count == 0:
        return CheckResult(
            id="cl_peers",
            status=CheckStatus.FAIL,
            summary="No consensus peers are connected",
            detail={"peer_count": 0},
        )
    return CheckResult(
        id="cl_peers",
        status=CheckStatus.PASS,
        summary=f"{obs.cl.peer_count} consensus peer(s) connected",
        detail={"peer_count": obs.cl.peer_count, "el_peer_count": obs.el.peer_count},
    )


def check_persistent_peers(obs: Observation) -> Optional[CheckResult]:
    configured = obs.cl.persistent_peer_ids
    if configured is None:
        return None
    missing = obs.cl.missing_persistent_peers
    if missing:
        return CheckResult(
            id="persistent_peers",
            status=CheckStatus.WARN,
            summary="Configured persistent peers are not all connected",
            detail={
                "missing": missing,
                "configured": configured,
                "connected": obs.cl.connected_peer_ids,
            },
        )
    return CheckResult(
        id="persistent_peers",
        status=CheckStatus.PASS,
        summary="Configured persistent peers are connected",
        detail={"configured": configured},
    )


def check_height_progress(obs: Observation) -> Optional[CheckResult]:
    first, second, ref = obs.sample_first, obs.sample_second, obs.reference
    first_gap = None
    second_gap = None
    if isinstance(first.reference_height, int) and isinstance(first.el_height, int):
        first_gap = first.reference_height - first.el_height
    if isinstance(second.reference_height, int) and isinstance(second.el_height, int):
        second_gap = second.reference_height - second.el_height

    local_advanced = (
        isinstance(first.el_height, int)
        and isinstance(second.el_height, int)
        and second.el_height > first.el_height
    )
    local_stalled = (
        isinstance(first.el_height, int)
        and isinstance(second.el_height, int)
        and second.el_height <= first.el_height
    )
    reference_advanced = (
        isinstance(first.reference_height, int)
        and isinstance(second.reference_height, int)
        and second.reference_height > first.reference_height
    )

    samples_complete = (
        isinstance(first.el_height, int)
        and isinstance(second.el_height, int)
        and isinstance(first.reference_height, int)
        and isinstance(second.reference_height, int)
    )
    if (
        first.reference_error
        or second.reference_error
        or first.el_error
        or second.el_error
        or ref.unreachable
        or ref.missing_url
        or not samples_complete
    ):
        return CheckResult(
            id="height_progress",
            status=CheckStatus.UNKNOWN,
            summary="Cannot compare local height to the reference network",
            detail={
                "first_gap": first_gap,
                "second_gap": second_gap,
                "first_el_error": first.el_error,
                "second_el_error": second.el_error,
                "first_reference_error": first.reference_error,
                "second_reference_error": second.reference_error,
            },
        )
    if local_stalled and reference_advanced:
        return CheckResult(
            id="height_progress",
            status=CheckStatus.FAIL,
            summary="Local height stalled while the reference network advanced",
            detail={
                "first_el": first.el_height,
                "second_el": second.el_height,
                "first_reference": first.reference_height,
                "second_reference": second.reference_height,
                "first_gap": first_gap,
                "second_gap": second_gap,
            },
        )
    if (
        local_advanced
        and isinstance(first_gap, int)
        and isinstance(second_gap, int)
        and second_gap > first_gap
    ):
        return CheckResult(
            id="height_progress",
            status=CheckStatus.WARN,
            summary="Local height is advancing but the gap to reference is growing",
            detail={
                "first_gap": first_gap,
                "second_gap": second_gap,
                "first_el": first.el_height,
                "second_el": second.el_height,
                "first_reference": first.reference_height,
                "second_reference": second.reference_height,
            },
        )
    return CheckResult(
        id="height_progress",
        status=CheckStatus.PASS,
        summary="Local height is tracking the reference network",
        detail={
            "el_height": second.el_height,
            "reference_height": second.reference_height,
            "gap": second_gap,
            "delta_el": second.el_height - first.el_height,
        },
    )


def check_commit_participation(obs: Observation) -> Optional[CheckResult]:
    part = obs.participation
    if part.error and part.commit_records is None:
        return CheckResult(
            id="commit_participation",
            status=CheckStatus.UNKNOWN,
            summary="Could not load recent commit participation",
            detail={"error": part.error},
        )
    signed = part.signed_commit_heights
    records = part.commit_records
    in_sync = obs.cl.sync_state == "InSync" or obs.cl.ready_status == 200
    if (
        obs.cl.is_validator
        and in_sync
        and isinstance(signed, int)
        and isinstance(records, int)
        and records > 0
        and signed == 0
    ):
        return CheckResult(
            id="commit_participation",
            status=CheckStatus.FAIL,
            summary="Validator is in sync but signed no recent commits",
            detail=_participation_detail(part),
        )
    if isinstance(records, int) and records == 0:
        return CheckResult(
            id="commit_participation",
            status=CheckStatus.UNKNOWN,
            summary="No commit records in the observed history window",
            detail=_participation_detail(part),
        )
    if isinstance(signed, int) and records:
        return CheckResult(
            id="commit_participation",
            status=CheckStatus.PASS,
            summary=f"Signed {signed}/{records} recent commit height(s)",
            detail=_participation_detail(part),
        )
    return None


def check_proposal_outcomes(obs: Observation) -> Optional[CheckResult]:
    part = obs.participation
    if part.error and part.assigned_live_proposals is None:
        return CheckResult(
            id="proposal_outcomes",
            status=CheckStatus.UNKNOWN,
            summary="Could not load recent proposal outcomes",
            detail={"error": part.error},
        )
    failed = part.failed_live_proposals
    assigned = part.assigned_live_proposals
    successful = part.successful_live_proposals
    if isinstance(failed, int) and failed > 0:
        return CheckResult(
            id="proposal_outcomes",
            status=CheckStatus.WARN,
            summary=f"{failed} recent assigned live proposal(s) failed",
            detail=_participation_detail(part),
        )
    if isinstance(assigned, int) and assigned == 0:
        return CheckResult(
            id="proposal_outcomes",
            status=CheckStatus.UNKNOWN,
            summary="No assigned live proposals in the observed history window",
            detail=_participation_detail(part),
        )
    if isinstance(assigned, int) and assigned > 0:
        resolved = (successful or 0) + (failed or 0)
        if resolved < assigned:
            return CheckResult(
                id="proposal_outcomes",
                status=CheckStatus.UNKNOWN,
                summary="Assigned live proposal outcome(s) are still pending",
                detail=_participation_detail(part),
            )
        return CheckResult(
            id="proposal_outcomes",
            status=CheckStatus.PASS,
            summary=(
                f"{successful or 0}/{assigned} recent assigned live proposal(s) succeeded"
            ),
            detail=_participation_detail(part),
        )
    return None


def _participation_detail(part: Participation) -> dict:
    detail = {
        "commit_records": part.commit_records,
        "signed_commit_heights": part.signed_commit_heights,
        "assigned_live_proposals": part.assigned_live_proposals,
        "successful_live_proposals": part.successful_live_proposals,
        "failed_live_proposals": part.failed_live_proposals,
    }
    if part.error:
        detail["error"] = part.error
    return detail


CHECKS = (
    check_el_reachable,
    check_cl_reachable,
    check_reference_rpc,
    check_chain_id,
    check_el_syncing,
    check_cl_ready,
    check_cl_peers,
    check_persistent_peers,
    check_height_progress,
    check_commit_participation,
    check_proposal_outcomes,
)


def rollup(checks: list[CheckResult]) -> OverallState:
    if any(check.status == CheckStatus.FAIL for check in checks):
        return OverallState.UNHEALTHY
    if any(check.status == CheckStatus.WARN for check in checks):
        return OverallState.DEGRADED
    if any(check.status == CheckStatus.UNKNOWN for check in checks):
        return OverallState.UNKNOWN
    return OverallState.HEALTHY


def classify(observation: Observation) -> tuple[OverallState, list[CheckResult]]:
    checks = [result for fn in CHECKS if (result := fn(observation)) is not None]
    return rollup(checks), checks

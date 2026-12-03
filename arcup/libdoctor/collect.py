# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

import time
from typing import Any, Optional

from libdoctor.http import (
    normalize_url,
    parse_hex_quantity,
    safe_cl_get,
    safe_cl_get_status,
    safe_rpc,
)
from libdoctor.models import (
    HISTORY_DEPTH,
    TESTNET_CHAIN_ID,
    TESTNET_REFERENCE_URL,
    ClSnapshot,
    DoctorConfig,
    ElSnapshot,
    Observation,
    HeightSample,
    HistoryWindow,
    Participation,
    ReferenceSnapshot,
    SleepFn,
)


def resolve_reference_url(
    chain_id: Optional[int], explicit: Optional[str]
) -> tuple[Optional[str], Optional[str]]:
    if explicit:
        return normalize_url(explicit), None
    if chain_id is None:
        return None, "local chain ID unavailable; pass --reference-url"
    if chain_id == TESTNET_CHAIN_ID:
        return TESTNET_REFERENCE_URL, None
    return None, (
        f"no built-in reference RPC for chain ID {chain_id}; "
        "pass --reference-url"
    )


def _address_in_signatures(signatures: Any, address: str) -> bool:
    if not isinstance(signatures, list):
        return False
    target = address.lower()
    for entry in signatures:
        if not isinstance(entry, dict):
            continue
        sig_address = entry.get("address")
        if isinstance(sig_address, str) and sig_address.lower() == target:
            return True
    return False


def _normalize_records(payload: Any) -> list[dict[str, Any]]:
    if payload is None:
        return []
    if isinstance(payload, list):
        return [item for item in payload if isinstance(item, dict)]
    if isinstance(payload, dict):
        return [payload]
    return []


def _history_window(
    latest_height: int,
    *,
    depth: int = HISTORY_DEPTH,
    history_min_height: Optional[int] = None,
) -> Optional[HistoryWindow]:
    if latest_height < 1:
        return None
    count = min(depth, latest_height)
    start = latest_height - count + 1
    if isinstance(history_min_height, int) and history_min_height >= 1:
        start = max(start, history_min_height)
    if start > latest_height:
        return None
    return HistoryWindow(start_height=start, count=latest_height - start + 1)


def collect_history(
    cl_url: str,
    *,
    latest_height: int,
    timeout: float,
    depth: int = HISTORY_DEPTH,
    history_min_height: Optional[int] = None,
) -> tuple[Optional[list[dict[str, Any]]], Optional[list[dict[str, Any]]], Optional[str]]:
    window = _history_window(
        latest_height, depth=depth, history_min_height=history_min_height
    )
    if window is None:
        return None, None, "history window is empty after clamping to history_min_height"
    query = {"height": window.start_height, "count": window.count}
    commits, commit_err = safe_cl_get(cl_url, "/commit", timeout=timeout, query=query)
    proposals, proposal_err = safe_cl_get(
        cl_url, "/proposal-monitor", timeout=timeout, query=query
    )
    errors = [err for err in (commit_err, proposal_err) if err]
    err_message = "; ".join(errors) if errors else None
    commit_records = None if commit_err else _normalize_records(commits)
    proposal_records = None if proposal_err else _normalize_records(proposals)
    return commit_records, proposal_records, err_message


def analyze_participation(
    address: str,
    commits: list[dict[str, Any]],
    proposals: list[dict[str, Any]],
) -> Participation:
    signed_heights = sum(
        1 for commit in commits if _address_in_signatures(commit.get("signatures"), address)
    )
    assigned = 0
    successful = 0
    failed = 0
    for proposal in proposals:
        proposer = proposal.get("proposer")
        if not isinstance(proposer, str) or proposer.lower() != address.lower():
            continue
        if proposal.get("synced") is True:
            continue
        assigned += 1
        success = proposal.get("successful")
        if success is True:
            successful += 1
        elif success is False:
            failed += 1
    return Participation(
        commit_records=len(commits),
        signed_commit_heights=signed_heights,
        assigned_live_proposals=assigned,
        successful_live_proposals=successful,
        failed_live_proposals=failed,
    )


def sample_heights(
    el_url: str,
    cl_url: str,
    reference_url: Optional[str],
    *,
    timeout: float,
) -> HeightSample:
    sample = HeightSample()
    el_result, sample.el_error = safe_rpc(el_url, "eth_blockNumber", timeout=timeout)
    if sample.el_error is None:
        sample.el_height = parse_hex_quantity(el_result)
        if sample.el_height is None:
            sample.el_error = "eth_blockNumber returned a non-quantity result"

    status, sample.cl_error = safe_cl_get(cl_url, "/status", timeout=timeout)
    if sample.cl_error is None:
        if isinstance(status, dict) and isinstance(status.get("height"), int):
            sample.cl_height = status["height"]
        else:
            sample.cl_error = "/status missing integer height"

    if reference_url:
        ref_result, sample.reference_error = safe_rpc(
            reference_url, "eth_blockNumber", timeout=timeout
        )
        if sample.reference_error is None:
            sample.reference_height = parse_hex_quantity(ref_result)
            if sample.reference_height is None:
                sample.reference_error = (
                    "reference eth_blockNumber returned a non-quantity result"
                )
    return sample


def _collect_el(el: ElSnapshot, timeout: float) -> None:
    chain_id_raw, chain_err = safe_rpc(el.url, "eth_chainId", timeout=timeout)
    if chain_err:
        el.unreachable = True
        el.error = chain_err
        return
    el.chain_id = parse_hex_quantity(chain_id_raw)
    if el.chain_id is None:
        el.unreachable = True
        el.error = "eth_chainId returned a non-quantity result"
        return

    probes = (
        ("eth_syncing", "syncing", "syncing_error", None),
        ("net_peerCount", "peer_count", "peer_count_error", parse_hex_quantity),
        ("web3_clientVersion", "client_version", "client_version_error", None),
    )
    for method, attr, err_attr, transform in probes:
        result, err = safe_rpc(el.url, method, timeout=timeout)
        if err:
            setattr(el, err_attr, err)
            continue
        setattr(el, attr, transform(result) if transform else result)

    arc_version, arc_err = safe_rpc(el.url, "arc_getVersion", timeout=timeout)
    if arc_err:
        el.arc_version_error = arc_err
    elif isinstance(arc_version, dict):
        el.arc_version = arc_version.get("git_version") or arc_version
    else:
        el.arc_version = arc_version


def _collect_cl(cl: ClSnapshot, timeout: float) -> None:
    health, health_err = safe_cl_get(cl.url, "/health", timeout=timeout)
    if health_err:
        cl.unreachable = True
        cl.error = health_err
        return
    cl.health = health

    ready_status, ready_body, ready_err = safe_cl_get_status(
        cl.url, "/ready", timeout=timeout
    )
    if ready_err:
        cl.ready_error = ready_err
    else:
        cl.ready_status = ready_status
        cl.ready_body = ready_body

    status, status_err = safe_cl_get(cl.url, "/status", timeout=timeout)
    if status_err or not isinstance(status, dict):
        cl.unreachable = True
        cl.error = status_err or "/status returned a non-object"
        return

    cl.status = status
    cl.height = status.get("height") if isinstance(status.get("height"), int) else None
    cl.db_latest_height = (
        status.get("db_latest_height")
        if isinstance(status.get("db_latest_height"), int)
        else None
    )
    cl.history_min_height = (
        status.get("history_min_height")
        if isinstance(status.get("history_min_height"), int)
        else None
    )
    cl.round = status.get("round")
    cl.address = status.get("address") if isinstance(status.get("address"), str) else None
    cl.public_key = status.get("public_key")
    cl.sync_state = status.get("sync_state")
    validators = (status.get("validator_set") or {}).get("validators") or []
    if cl.address:
        for validator in validators:
            if (
                isinstance(validator, dict)
                and isinstance(validator.get("address"), str)
                and validator["address"].lower() == cl.address.lower()
            ):
                cl.is_validator = True
                cl.voting_power = validator.get("voting_power")
                break

    version, version_err = safe_cl_get(cl.url, "/version", timeout=timeout)
    if version_err:
        cl.version_error = version_err
    else:
        cl.version = version

    network, network_err = safe_cl_get(cl.url, "/network-state", timeout=timeout)
    if network_err or not isinstance(network, dict):
        cl.network_error = network_err or "malformed /network-state"
        return

    peers = network.get("peers") or []
    cl.peer_count = len(peers) if isinstance(peers, list) else 0
    if isinstance(peers, list):
        cl.connected_peer_ids = [
            str(peer["peer_id"])
            for peer in peers
            if isinstance(peer, dict) and peer.get("peer_id") is not None
        ]
    persistent_ids = [str(item) for item in (network.get("persistent_peer_ids") or [])]
    cl.persistent_peer_ids = persistent_ids
    connected_set = set(cl.connected_peer_ids)
    cl.missing_persistent_peers = [
        peer_id for peer_id in persistent_ids if peer_id not in connected_set
    ]
    local_node = network.get("local_node") or {}
    if isinstance(local_node, dict):
        cl.peer_id = local_node.get("peer_id")
        if local_node.get("is_validator") is True:
            cl.is_validator = True


def collect_observation(config: DoctorConfig, *, sleeper: SleepFn = time.sleep) -> Observation:
    el = ElSnapshot(url=normalize_url(config.el_url))
    cl = ClSnapshot(url=normalize_url(config.cl_url))
    reference = ReferenceSnapshot()
    timeout = config.timeout_seconds

    _collect_el(el, timeout)
    _collect_cl(cl, timeout)

    reference_url, reference_cfg_error = resolve_reference_url(el.chain_id, config.reference_url)
    if reference_cfg_error:
        reference.missing_url = True
        reference.error = reference_cfg_error
    else:
        reference.url = reference_url
        ref_chain_raw, ref_chain_err = safe_rpc(
            reference_url or "", "eth_chainId", timeout=timeout
        )
        if ref_chain_err:
            reference.unreachable = True
            reference.error = ref_chain_err
        else:
            reference.chain_id = parse_hex_quantity(ref_chain_raw)

    observation = Observation(el=el, cl=cl, reference=reference)
    observation.sample_first = sample_heights(el.url, cl.url, reference.url, timeout=timeout)
    if config.observe_seconds > 0:
        sleeper(config.observe_seconds)
    observation.sample_second = sample_heights(el.url, cl.url, reference.url, timeout=timeout)

    latest_height = cl.db_latest_height
    if cl.unreachable:
        observation.participation.error = cl.error
    elif not isinstance(cl.address, str):
        pass
    elif not isinstance(latest_height, int):
        observation.participation.error = "/status missing integer db_latest_height"
    else:
        commits, proposals, history_err = collect_history(
            cl.url,
            latest_height=latest_height,
            history_min_height=cl.history_min_height,
            timeout=timeout,
        )
        observation.participation = Participation(error=history_err)
        if commits is not None:
            observation.participation = analyze_participation(
                cl.address, commits, proposals or []
            )
            if proposals is None:
                observation.participation.assigned_live_proposals = None
                observation.participation.successful_live_proposals = None
                observation.participation.failed_live_proposals = None
            observation.participation.error = history_err
        observation.history = _history_window(
            latest_height, history_min_height=cl.history_min_height
        )
    return observation

#!/usr/bin/env python3
# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

"""Unit tests for arcup/doctor.py using local fake HTTP servers."""

from __future__ import annotations

import json
import threading
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import StringIO
from typing import Any, Optional
from urllib.parse import parse_qs, urlparse

from doctor import (
    CheckStatus,
    DoctorConfig,
    OverallState,
    main,
    report_to_dict,
    run_doctor,
)
from libdoctor.collect import resolve_reference_url
from libdoctor.http import http_post_json
from libdoctor.models import TESTNET_CHAIN_ID, TESTNET_REFERENCE_URL


class FixtureState:
    def __init__(self) -> None:
        self.el_chain_id = hex(5042002)
        self.el_height = 1000
        self.el_syncing: Any = False
        self.el_peer_count = "0x2"
        self.arc_version = {"git_version": "v0.6.0"}
        self.client_version = "reth/v1.0.0"
        self.ref_chain_id = hex(5042002)
        self.ref_height = 1005
        self.cl_health = {"status": "ok"}
        self.cl_ready_status = 200
        self.cl_status = {
            "height": 1001,
            "db_latest_height": 1000,
            "history_min_height": 1,
            "round": 0,
            "address": "0xabc",
            "public_key": "0xpk",
            "sync_state": "InSync",
            "validator_set": {
                "total_voting_power": 100,
                "count": 1,
                "validators": [
                    {
                        "address": "0xabc",
                        "voting_power": 100,
                        "public_key_hex": "0xpk",
                    }
                ],
            },
        }
        self.cl_version = {"git_version": "v0.6.0"}
        self.network = {
            "local_node": {
                "peer_id": "peer-local",
                "is_validator": True,
            },
            "peers": [
                {"peer_id": "peer-1", "moniker": "sentry-1"},
                {"peer_id": "peer-2", "moniker": "sentry-2"},
            ],
            "persistent_peer_ids": ["peer-1", "peer-2"],
            "persistent_peer_addrs": [],
        }
        self.commits = [
            {
                "height": h,
                "round": 0,
                "block_hash": "0x1",
                "signatures": [{"address": "0xabc", "signature": "aa"}],
                "proposer": "0xabc",
                "extended": False,
            }
            for h in range(901, 1001)
        ]
        self.proposals = [
            {
                "height": 1000,
                "proposer": "0xabc",
                "successful": True,
                "synced": False,
                "proposal_delay_ms": 12,
            }
        ]
        self.malformed_el = False
        self.malformed_cl = False
        self.el_down = False
        self.cl_down = False
        self.ref_down = False
        self.commit_unavailable = False
        self.fail_el_block_on_sample = 0
        self.height_bump_on_second_el = 0
        self.height_bump_on_second_ref = 0
        self._el_sample = 0
        self._ref_sample = 0


def make_handler(state: FixtureState, role: str):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A003
            return

        def _send(self, code: int, payload: Any) -> None:
            body = b"" if payload is None else json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if body:
                self.wfile.write(body)

        def do_GET(self) -> None:  # noqa: N802
            if role != "cl" or state.cl_down:
                self._send(503, {"error": "down"})
                return
            if state.malformed_cl:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b"{not-json")
                return

            parsed = urlparse(self.path)
            path = parsed.path
            query = parse_qs(parsed.query)
            if path == "/health":
                self._send(200, state.cl_health)
            elif path == "/ready":
                self._send(state.cl_ready_status, {"sync_state": state.cl_status["sync_state"]})
            elif path == "/status":
                self._send(200, state.cl_status)
            elif path == "/version":
                self._send(200, state.cl_version)
            elif path == "/network-state":
                self._send(200, state.network)
            elif path == "/commit":
                if state.commit_unavailable:
                    self._send(
                        400,
                        {
                            "error": "partial range unavailable",
                            "reason": "above_current_head",
                        },
                    )
                    return
                self._send(200, _range(state.commits, query))
            elif path == "/proposal-monitor":
                self._send(200, _range(state.proposals, query))
            else:
                self._send(404, {"error": "not found"})

        def do_POST(self) -> None:  # noqa: N802
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            try:
                payload = json.loads(raw.decode("utf-8"))
            except json.JSONDecodeError:
                self._send(400, {"error": "bad json"})
                return
            method = payload.get("method")

            if role == "el":
                if state.el_down:
                    self._send(503, {"error": "down"})
                    return
                if state.malformed_el:
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(b"{bad")
                    return
                if method == "eth_blockNumber":
                    state._el_sample += 1
                    if state.fail_el_block_on_sample == state._el_sample:
                        self._send(503, {"error": "down"})
                        return
                    height = state.el_height
                    if state._el_sample >= 2:
                        height += state.height_bump_on_second_el
                    result = hex(height)
                else:
                    result = _el_result(state, method)
            elif role == "ref":
                if state.ref_down:
                    self._send(503, {"error": "down"})
                    return
                result = _ref_result(state, method)
            else:
                self._send(404, {"error": "not found"})
                return

            if result is _MISSING:
                self._send(
                    200,
                    {
                        "jsonrpc": "2.0",
                        "id": payload.get("id"),
                        "error": {"code": -32601, "message": "method not found"},
                    },
                )
                return
            self._send(
                200,
                {"jsonrpc": "2.0", "id": payload.get("id"), "result": result},
            )

    return Handler


_MISSING = object()


def _el_result(state: FixtureState, method: str) -> Any:
    if method == "eth_chainId":
        return state.el_chain_id
    if method == "eth_syncing":
        return state.el_syncing
    if method == "net_peerCount":
        return state.el_peer_count
    if method == "arc_getVersion":
        return state.arc_version
    if method == "web3_clientVersion":
        return state.client_version
    return _MISSING


def _ref_result(state: FixtureState, method: str) -> Any:
    if method == "eth_chainId":
        return state.ref_chain_id
    if method == "eth_blockNumber":
        state._ref_sample += 1
        height = state.ref_height
        if state._ref_sample >= 2:
            height += state.height_bump_on_second_ref
        return hex(height)
    return _MISSING


def _range(records: list[dict[str, Any]], query: dict[str, list[str]]) -> Any:
    if "height" not in query:
        return records[-1] if records else {}
    height = int(query["height"][0])
    count = int(query.get("count", ["1"])[0])
    selected = [
        item
        for item in records
        if isinstance(item.get("height"), int)
        and height <= item["height"] < height + count
    ]
    if count == 1:
        return selected[0] if selected else {}
    return selected


class ServerCluster:
    def __init__(self, state: FixtureState) -> None:
        self.state = state
        self.el = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state, "el"))
        self.cl = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state, "cl"))
        self.ref = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state, "ref"))
        for server in (self.el, self.cl, self.ref):
            server.allow_reuse_address = True
        self._threads = [
            threading.Thread(target=self.el.serve_forever, daemon=True),
            threading.Thread(target=self.cl.serve_forever, daemon=True),
            threading.Thread(target=self.ref.serve_forever, daemon=True),
        ]

    def start(self) -> None:
        for thread in self._threads:
            thread.start()

    def stop(self) -> None:
        for server in (self.el, self.cl, self.ref):
            server.shutdown()
            server.server_close()

    @property
    def el_url(self) -> str:
        return f"http://127.0.0.1:{self.el.server_address[1]}"

    @property
    def cl_url(self) -> str:
        return f"http://127.0.0.1:{self.cl.server_address[1]}"

    @property
    def ref_url(self) -> str:
        return f"http://127.0.0.1:{self.ref.server_address[1]}"


class DoctorTests(unittest.TestCase):
    def setUp(self) -> None:
        self.state = FixtureState()
        self.cluster = ServerCluster(self.state)
        self.cluster.start()

    def tearDown(self) -> None:
        self.cluster.stop()

    def _config(self, **kwargs: Any) -> DoctorConfig:
        values = {
            "el_url": self.cluster.el_url,
            "cl_url": self.cluster.cl_url,
            "reference_url": self.cluster.ref_url,
            "observe_seconds": 0,
            "timeout_seconds": 1.0,
        }
        values.update(kwargs)
        return DoctorConfig(**values)

    def _run(self, **kwargs: Any):
        return run_doctor(self._config(**kwargs), sleeper=lambda _: None)

    def test_healthy(self) -> None:
        self.state.height_bump_on_second_el = 5
        self.state.height_bump_on_second_ref = 5
        report = self._run()
        self.assertEqual(report.overall, OverallState.HEALTHY)
        self.assertEqual(report.exit_code, 0)
        payload = report_to_dict(report)
        self.assertEqual(payload["schema_version"], "1.0")
        self.assertTrue(any(c["id"] == "cl_peers" for c in payload["checks"]))
        self.assertFalse(any(c["id"] == "identity" for c in payload["checks"]))
        self.assertEqual(payload["identity"]["address"], "0xabc")

    def test_missing_identity_does_not_veto_healthy(self) -> None:
        self.state.cl_status["address"] = None
        self.state.cl_status["validator_set"]["validators"] = []
        self.state.network["local_node"]["is_validator"] = False
        self.state.height_bump_on_second_el = 5
        self.state.height_bump_on_second_ref = 5
        report = self._run()
        self.assertEqual(report.overall, OverallState.HEALTHY)
        self.assertFalse(any(c.id == "identity" for c in report.checks))

    def test_catching_up_is_degraded(self) -> None:
        self.state.cl_ready_status = 503
        self.state.cl_status["sync_state"] = "CatchingUp"
        self.state.height_bump_on_second_el = 2
        self.state.height_bump_on_second_ref = 2
        report = self._run()
        self.assertEqual(report.overall, OverallState.DEGRADED)
        self.assertEqual(report.exit_code, 1)
        ready = next(c for c in report.checks if c.id == "cl_ready")
        self.assertEqual(ready.status, CheckStatus.WARN)

    def test_stalled_while_reference_advances(self) -> None:
        self.state.height_bump_on_second_el = 0
        self.state.height_bump_on_second_ref = 10
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNHEALTHY)
        progress = next(c for c in report.checks if c.id == "height_progress")
        self.assertEqual(progress.status, CheckStatus.FAIL)

    def test_no_vote_while_in_sync(self) -> None:
        for commit in self.state.commits:
            commit["signatures"] = [{"address": "0xdef", "signature": "bb"}]
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNHEALTHY)
        participation = next(c for c in report.checks if c.id == "commit_participation")
        self.assertEqual(participation.status, CheckStatus.FAIL)

    def test_no_peers(self) -> None:
        self.state.network["peers"] = []
        self.state.network["persistent_peer_ids"] = ["peer-1"]
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNHEALTHY)
        peers = next(c for c in report.checks if c.id == "cl_peers")
        self.assertEqual(peers.status, CheckStatus.FAIL)
        persistent = next(c for c in report.checks if c.id == "persistent_peers")
        self.assertEqual(persistent.status, CheckStatus.WARN)

    def test_chain_mismatch(self) -> None:
        self.state.ref_chain_id = "0x13b2"  # 5042
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNHEALTHY)
        chain = next(c for c in report.checks if c.id == "chain_id")
        self.assertEqual(chain.status, CheckStatus.FAIL)

    def test_malformed_cl_response(self) -> None:
        self.state.malformed_cl = True
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNHEALTHY)
        reachable = next(c for c in report.checks if c.id == "cl_reachable")
        self.assertEqual(reachable.status, CheckStatus.FAIL)

    def test_reference_unavailable(self) -> None:
        self.state.ref_down = True
        self.state.height_bump_on_second_el = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        self.assertEqual(report.exit_code, 1)
        progress = next(c for c in report.checks if c.id == "height_progress")
        self.assertEqual(progress.status, CheckStatus.UNKNOWN)

    def test_failed_proposals_are_degraded(self) -> None:
        self.state.proposals = [
            {
                "height": 1000,
                "proposer": "0xabc",
                "successful": False,
                "synced": False,
            }
        ]
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.DEGRADED)
        self.assertEqual(report.exit_code, 1)
        proposals = next(c for c in report.checks if c.id == "proposal_outcomes")
        self.assertEqual(proposals.status, CheckStatus.WARN)

    def test_growing_gap_is_degraded(self) -> None:
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 20
        report = self._run()
        self.assertEqual(report.overall, OverallState.DEGRADED)
        progress = next(c for c in report.checks if c.id == "height_progress")
        self.assertEqual(progress.status, CheckStatus.WARN)

    def test_json_and_help_cli(self) -> None:
        self.state.height_bump_on_second_el = 5
        self.state.height_bump_on_second_ref = 5
        buf = StringIO()
        with redirect_stdout(buf):
            code = main(
                [
                    "--el-url",
                    self.cluster.el_url,
                    "--cl-url",
                    self.cluster.cl_url,
                    "--reference-url",
                    self.cluster.ref_url,
                    "--observe-seconds",
                    "0",
                    "--format",
                    "json",
                ]
            )
        self.assertEqual(code, 0)
        payload = json.loads(buf.getvalue())
        self.assertEqual(payload["schema_version"], "1.0")
        self.assertEqual(payload["overall"], "HEALTHY")
        self.assertTrue(payload["checks"])
        self.assertIn("observation", payload)
        self.assertNotIn("evidence", payload)

    def test_el_unreachable_is_unhealthy(self) -> None:
        self.state.el_down = True
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNHEALTHY)
        self.assertEqual(report.exit_code, 1)
        reachable = next(c for c in report.checks if c.id == "el_reachable")
        self.assertEqual(reachable.status, CheckStatus.FAIL)
        chain = next(c for c in report.checks if c.id == "chain_id")
        self.assertEqual(chain.status, CheckStatus.UNKNOWN)

    def test_commit_range_unavailable_is_unknown(self) -> None:
        self.state.commit_unavailable = True
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        self.assertEqual(report.exit_code, 1)
        participation = next(c for c in report.checks if c.id == "commit_participation")
        self.assertEqual(participation.status, CheckStatus.UNKNOWN)

    def test_second_el_sample_failure_is_unknown(self) -> None:
        self.state.fail_el_block_on_sample = 2
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        progress = next(c for c in report.checks if c.id == "height_progress")
        self.assertEqual(progress.status, CheckStatus.UNKNOWN)

    def test_first_el_sample_failure_is_unknown(self) -> None:
        self.state.fail_el_block_on_sample = 1
        self.state.height_bump_on_second_el = 5
        self.state.height_bump_on_second_ref = 5
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        progress = next(c for c in report.checks if c.id == "height_progress")
        self.assertEqual(progress.status, CheckStatus.UNKNOWN)

    def test_pending_proposal_is_unknown(self) -> None:
        self.state.proposals = [
            {
                "height": 1000,
                "proposer": "0xabc",
                "successful": None,
                "synced": False,
            }
        ]
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        proposals = next(c for c in report.checks if c.id == "proposal_outcomes")
        self.assertEqual(proposals.status, CheckStatus.UNKNOWN)

    def test_missing_db_latest_height_is_unknown(self) -> None:
        del self.state.cl_status["db_latest_height"]
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        participation = next(c for c in report.checks if c.id == "commit_participation")
        self.assertEqual(participation.status, CheckStatus.UNKNOWN)

    def test_resolve_reference_url_testnet(self) -> None:
        url, err = resolve_reference_url(TESTNET_CHAIN_ID, None)
        self.assertEqual(url, TESTNET_REFERENCE_URL)
        self.assertIsNone(err)

    def test_resolve_reference_url_other_chain(self) -> None:
        url, err = resolve_reference_url(1337, None)
        self.assertIsNone(url)
        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn("no built-in", err)

    def test_missing_reference_url_non_testnet_is_unknown(self) -> None:
        self.state.el_chain_id = hex(1337)
        self.state.height_bump_on_second_el = 1
        report = self._run(reference_url=None)
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        self.assertEqual(report.exit_code, 1)
        reference = next(c for c in report.checks if c.id == "reference_rpc")
        self.assertEqual(reference.status, CheckStatus.UNKNOWN)

    def test_http_post_json_drains_http_error(self) -> None:
        with self.assertRaises(ValueError) as caught:
            http_post_json(self.cluster.cl_url, {"jsonrpc": "2.0"}, timeout=1.0)
        self.assertIn("HTTP 404", str(caught.exception))

    def test_empty_commit_window_is_unknown(self) -> None:
        self.state.commits = []
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        participation = next(c for c in report.checks if c.id == "commit_participation")
        self.assertEqual(participation.status, CheckStatus.UNKNOWN)

    def test_empty_proposal_window_is_unknown(self) -> None:
        self.state.proposals = []
        self.state.height_bump_on_second_el = 1
        self.state.height_bump_on_second_ref = 1
        report = self._run()
        self.assertEqual(report.overall, OverallState.UNKNOWN)
        proposals = next(c for c in report.checks if c.id == "proposal_outcomes")
        self.assertEqual(proposals.status, CheckStatus.UNKNOWN)

    def test_unexpected_exception_is_incomplete(self) -> None:
        with patch("libdoctor.cli.run_doctor", side_effect=RuntimeError("boom")):
            code = main(["--observe-seconds", "0"])
        self.assertEqual(code, 2)

    def test_invalid_timeout(self) -> None:
        code = main(["--timeout", "0"])
        self.assertEqual(code, 2)

    def test_help_exits_zero(self) -> None:
        code = main(["--help"])
        self.assertEqual(code, 0)


if __name__ == "__main__":
    unittest.main()

# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

from dataclasses import asdict, is_dataclass
from enum import Enum
from typing import Any

from libdoctor.models import DiagnosticReport, Observation


def identity_fields(observation: Observation) -> dict[str, Any]:
    cl = observation.cl
    return {
        "address": cl.address,
        "public_key": cl.public_key,
        "is_validator": cl.is_validator,
        "peer_id": cl.peer_id,
        "voting_power": cl.voting_power,
    }


def _jsonable(value: Any) -> Any:
    if isinstance(value, Enum):
        return value.value
    if is_dataclass(value) and not isinstance(value, type):
        return {key: _jsonable(item) for key, item in asdict(value).items()}
    if isinstance(value, dict):
        return {key: _jsonable(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_jsonable(item) for item in value]
    return value


def report_to_dict(report: DiagnosticReport) -> dict[str, Any]:
    payload = _jsonable(report)
    payload["identity"] = identity_fields(report.observation)
    return payload


def render_text(report: DiagnosticReport) -> str:
    lines = [f"Validator status: {report.overall.value}", ""]
    for check in report.checks:
        lines.append(f"{check.status.value:7} {check.id}: {check.summary}")
    identity = identity_fields(report.observation)
    lines.extend(["", "Identity:"])
    for key, value in identity.items():
        lines.append(f"  {key}: {value}")
    first = report.observation.sample_first
    second = report.observation.sample_second
    lines.extend(
        [
            "",
            "Heights:",
            (
                "  first:  "
                f"el={first.el_height} cl={first.cl_height} "
                f"ref={first.reference_height}"
            ),
            (
                "  second: "
                f"el={second.el_height} cl={second.cl_height} "
                f"ref={second.reference_height}"
            ),
        ]
    )
    part = report.observation.participation
    if part.commit_records is not None or part.error:
        lines.extend(["", "Participation:"])
        for key, value in _jsonable(part).items():
            if value is not None:
                lines.append(f"  {key}: {value}")
    lines.extend(["", f"schema_version: {report.schema_version}"])
    return "\n".join(lines)

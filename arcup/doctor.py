#!/usr/bin/env python3
# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

"""Read-only Arc validator diagnostic (arcup doctor). Requires Python 3.10+."""

from __future__ import annotations

import sys
from pathlib import Path

_ROOT = Path(__file__).resolve().parent
if str(_ROOT) not in sys.path:
    sys.path.insert(0, str(_ROOT))

from libdoctor.cli import main
from libdoctor.engine import run_doctor
from libdoctor.models import CheckStatus, DoctorConfig, OverallState
from libdoctor.render import report_to_dict

__all__ = [
    "CheckStatus",
    "DoctorConfig",
    "OverallState",
    "main",
    "report_to_dict",
    "run_doctor",
]


if __name__ == "__main__":
    sys.exit(main())

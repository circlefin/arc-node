# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

import argparse
import json
import sys
from typing import Optional

from libdoctor.engine import run_doctor
from libdoctor.models import (
    DEFAULT_CL_URL,
    DEFAULT_EL_URL,
    DEFAULT_OBSERVE_SECONDS,
    DEFAULT_TIMEOUT_SECONDS,
    EXIT_HEALTHY,
    EXIT_INCOMPLETE,
    DoctorConfig,
)
from libdoctor.render import render_text, report_to_dict


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="arcup doctor",
        description="Read-only Arc validator health diagnostic",
    )
    parser.add_argument("--el-url", default=DEFAULT_EL_URL)
    parser.add_argument("--cl-url", default=DEFAULT_CL_URL)
    parser.add_argument("--reference-url", default=None)
    parser.add_argument("--observe-seconds", type=float, default=DEFAULT_OBSERVE_SECONDS)
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_SECONDS,
        dest="timeout_seconds",
    )
    parser.add_argument(
        "--format",
        choices=("text", "json"),
        default="text",
        dest="output_format",
    )
    return parser


def main(argv: Optional[list[str]] = None) -> int:
    if sys.version_info < (3, 10):
        print("error: arcup doctor requires Python 3.10+", file=sys.stderr)
        return EXIT_INCOMPLETE

    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        if exc.code in (0, None):
            return EXIT_HEALTHY
        return EXIT_INCOMPLETE

    if args.observe_seconds < 0 or args.timeout_seconds <= 0:
        print(
            "error: --observe-seconds must be >= 0 and --timeout must be > 0",
            file=sys.stderr,
        )
        return EXIT_INCOMPLETE

    config = DoctorConfig(
        el_url=args.el_url,
        cl_url=args.cl_url,
        reference_url=args.reference_url,
        observe_seconds=args.observe_seconds,
        timeout_seconds=args.timeout_seconds,
        output_format=args.output_format,
    )
    try:
        report = run_doctor(config)
    except KeyboardInterrupt:
        print("error: interrupted", file=sys.stderr)
        return EXIT_INCOMPLETE
    except Exception as exc:
        print(f"error: incomplete run: {exc}", file=sys.stderr)
        return EXIT_INCOMPLETE

    if config.output_format == "json":
        print(json.dumps(report_to_dict(report), indent=2, sort_keys=True))
    else:
        print(render_text(report))
    return report.exit_code

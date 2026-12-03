# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

import time

from libdoctor.classify import classify
from libdoctor.collect import collect_observation
from libdoctor.models import (
    EXIT_HEALTHY,
    EXIT_UNHEALTHY,
    SCHEMA_VERSION,
    DiagnosticReport,
    DoctorConfig,
    OverallState,
    SleepFn,
)


def run_doctor(config: DoctorConfig, *, sleeper: SleepFn = time.sleep) -> DiagnosticReport:
    observation = collect_observation(config, sleeper=sleeper)
    overall, checks = classify(observation)
    exit_code = EXIT_HEALTHY if overall == OverallState.HEALTHY else EXIT_UNHEALTHY
    return DiagnosticReport(
        schema_version=SCHEMA_VERSION,
        overall=overall,
        checks=checks,
        observation=observation,
        exit_code=exit_code,
    )

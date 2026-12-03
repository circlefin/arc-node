# Copyright 2026 Circle Internet Group, Inc. All rights reserved.
#
# SPDX-License-Identifier: Apache-2.0

from __future__ import annotations

import json
import urllib.error
import urllib.request
from typing import Any, Optional
from urllib.parse import urlencode

from libdoctor.models import CL_ACCEPT

PROBE_ERRORS = (
    urllib.error.URLError,
    TimeoutError,
    ValueError,
    json.JSONDecodeError,
    OSError,
)


def normalize_url(url: str) -> str:
    return url.rstrip("/")


def parse_hex_quantity(value: Any) -> Optional[int]:
    if value is None:
        return None
    if isinstance(value, int):
        return value
    if not isinstance(value, str):
        return None
    text = value.strip()
    if text.startswith(("0x", "0X")):
        try:
            return int(text, 16)
        except ValueError:
            return None
    try:
        return int(text, 10)
    except ValueError:
        return None


def http_get(url: str, *, timeout: float, headers: Optional[dict[str, str]] = None) -> tuple[int, str]:
    request = urllib.request.Request(url, headers=headers or {}, method="GET")
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = response.read().decode("utf-8")
            return response.status, body
    except urllib.error.HTTPError as exc:
        try:
            body = exc.read().decode("utf-8")
        finally:
            exc.close()
        return exc.code, body


def http_get_json(
    url: str,
    *,
    timeout: float,
    headers: Optional[dict[str, str]] = None,
) -> Any:
    status, body = http_get(url, timeout=timeout, headers=headers)
    if status >= 400:
        raise ValueError(f"HTTP {status} for {url}")
    if not body:
        return None
    return json.loads(body)


def http_post_json(url: str, payload: dict[str, Any], *, timeout: float) -> Any:
    data = json.dumps(payload).encode("utf-8")
    request = urllib.request.Request(
        url,
        data=data,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        try:
            exc.read()
        finally:
            exc.close()
        raise ValueError(f"HTTP {exc.code} for {url}") from exc


def rpc_call(
    url: str,
    method: str,
    *,
    timeout: float,
    params: Optional[list[Any]] = None,
    request_id: int = 1,
) -> Any:
    payload = {
        "jsonrpc": "2.0",
        "method": method,
        "params": params or [],
        "id": request_id,
    }
    response = http_post_json(url, payload, timeout=timeout)
    if not isinstance(response, dict):
        raise ValueError(f"{method}: malformed JSON-RPC response")
    if response.get("error") is not None:
        raise ValueError(f"{method}: {response['error']}")
    if "result" not in response:
        raise ValueError(f"{method}: missing result")
    return response["result"]


def cl_url(cl_base: str, path: str, query: Optional[dict[str, Any]] = None) -> str:
    url = f"{normalize_url(cl_base)}{path}"
    if query:
        url = f"{url}?{urlencode(query)}"
    return url


def cl_get(cl_base: str, path: str, *, timeout: float, query: Optional[dict[str, Any]] = None) -> Any:
    return http_get_json(
        cl_url(cl_base, path, query),
        timeout=timeout,
        headers={"Accept": CL_ACCEPT},
    )


def cl_get_status(
    cl_base: str,
    path: str,
    *,
    timeout: float,
) -> tuple[int, Any]:
    status, body = http_get(
        cl_url(cl_base, path),
        timeout=timeout,
        headers={"Accept": CL_ACCEPT},
    )
    if not body:
        return status, None
    try:
        return status, json.loads(body)
    except json.JSONDecodeError:
        return status, body


def safe_rpc(url: str, method: str, *, timeout: float) -> tuple[Optional[Any], Optional[str]]:
    try:
        return rpc_call(url, method, timeout=timeout), None
    except PROBE_ERRORS as exc:
        return None, str(exc)


def safe_cl_get(
    cl_base: str,
    path: str,
    *,
    timeout: float,
    query: Optional[dict[str, Any]] = None,
) -> tuple[Optional[Any], Optional[str]]:
    try:
        return cl_get(cl_base, path, timeout=timeout, query=query), None
    except PROBE_ERRORS as exc:
        return None, str(exc)


def safe_cl_get_status(
    cl_base: str,
    path: str,
    *,
    timeout: float,
) -> tuple[Optional[int], Any, Optional[str]]:
    try:
        status, body = cl_get_status(cl_base, path, timeout=timeout)
        return status, body, None
    except PROBE_ERRORS as exc:
        return None, None, str(exc)

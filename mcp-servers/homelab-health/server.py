#!/usr/bin/env python3
"""Reference out-of-process MCP (JSON-RPC 2.0 over stdio) server for homelab health checks.

Zero external dependencies (Python 3 stdlib only). Intended to be launched by `pawd`
via `[[plugins.mcp]]` with `transport = "stdio"`.
"""

from __future__ import annotations

import json
import math
import os
import shutil
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

PROTOCOL_VERSION = "2024-11-05"
MAX_LINE_BYTES = 1_048_576
DEFAULT_TIMEOUT_SECS = 5.0
MAX_TIMEOUT_SECS = 10.0


class _RedirectRefusedError(Exception):
    """Raised when an allowlisted probe target responds with an HTTP redirect."""


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse HTTP redirects so allowlisted probes cannot be redirected to foreign hosts."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        if fp is not None:
            try:
                fp.close()
            except OSError:
                pass
        raise _RedirectRefusedError(f"redirect refused by homelab-health MCP probe (HTTP {code})")


def _has_unsafe_url_chars(raw: str) -> bool:
    return any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in raw)


def _normalize_origin(raw_url: str) -> tuple[str, str, int] | None:
    if not raw_url or _has_unsafe_url_chars(raw_url):
        return None
    parsed = urllib.parse.urlparse(raw_url)
    if parsed.scheme not in ("http", "https"):
        return None
    if parsed.username is not None or parsed.password is not None:
        return None
    if parsed.fragment:
        return None
    host = parsed.hostname
    if not host:
        return None
    try:
        port = parsed.port
    except ValueError:
        return None
    if port is None:
        port = 443 if parsed.scheme == "https" else 80
    elif port <= 0 or port > 65535:
        return None
    return (parsed.scheme.lower(), host.lower(), port)


def _allowed_probe_origins() -> set[tuple[str, str, int]]:
    raw = os.environ.get("PAW_HOMELAB_PROBE_ALLOWLIST", "")
    origins: set[tuple[str, str, int]] = set()
    for entry in raw.split(","):
        entry = entry.strip()
        if not entry:
            continue
        origin = _normalize_origin(entry)
        if origin is not None:
            origins.add(origin)
    return origins


def _allowed_disk_paths() -> list[str]:
    raw = os.environ.get("PAW_HOMELAB_ALLOWED_PATHS", "")
    paths: list[str] = []
    for entry in raw.split(","):
        entry = entry.strip()
        if entry:
            paths.append(os.path.realpath(entry))
    return paths


def _is_within_prefix(canonical: str, prefix: str) -> bool:
    if prefix == "/":
        return canonical.startswith("/")
    return canonical == prefix or canonical.startswith(prefix.rstrip("/") + "/")


def _tool_disk_usage(arguments: dict[str, Any]) -> dict[str, Any]:
    raw_path = arguments.get("path", "/")
    if not isinstance(raw_path, str) or not raw_path or "\x00" in raw_path:
        raise ValueError("`path` must be a non-empty string without null bytes")
    if not os.path.isabs(raw_path):
        raise ValueError("`path` must be an absolute filesystem path")

    canonical = os.path.realpath(raw_path)
    allowed = _allowed_disk_paths()
    if allowed and not any(_is_within_prefix(canonical, prefix) for prefix in allowed):
        raise ValueError(f"path `{raw_path}` is outside PAW_HOMELAB_ALLOWED_PATHS")

    usage = shutil.disk_usage(canonical)
    used_percent = round((usage.used / usage.total) * 100.0, 2) if usage.total > 0 else 0.0
    return {
        "path": canonical,
        "total_bytes": usage.total,
        "used_bytes": usage.used,
        "free_bytes": usage.free,
        "used_percent": used_percent,
    }


def _tool_system_summary(_arguments: dict[str, Any]) -> dict[str, Any]:
    summary: dict[str, Any] = {}
    try:
        with open("/proc/uptime", encoding="utf-8") as fh:
            parts = fh.read().split()
            if parts:
                summary["uptime_secs"] = round(float(parts[0]), 1)
    except OSError:
        summary["uptime_secs"] = None

    try:
        load1, load5, load15 = os.getloadavg()
        summary["load_avg_1m"] = round(load1, 2)
        summary["load_avg_5m"] = round(load5, 2)
        summary["load_avg_15m"] = round(load15, 2)
    except OSError:
        summary["load_avg_1m"] = None

    mem_total_kb = None
    mem_avail_kb = None
    try:
        with open("/proc/meminfo", encoding="utf-8") as fh:
            for line in fh:
                if line.startswith("MemTotal:"):
                    mem_total_kb = int(line.split()[1])
                elif line.startswith("MemAvailable:"):
                    mem_avail_kb = int(line.split()[1])
    except (OSError, ValueError, IndexError):
        pass
    summary["mem_total_kb"] = mem_total_kb
    summary["mem_available_kb"] = mem_avail_kb
    return summary


def _tool_http_probe(arguments: dict[str, Any]) -> dict[str, Any]:
    url = arguments.get("url")
    if not isinstance(url, str) or not url:
        raise ValueError("`url` must be a non-empty string")
    if _has_unsafe_url_chars(url) or "#" in url:
        raise ValueError("`url` must not contain whitespace, control characters, or fragments")
    origin = _normalize_origin(url)
    if origin is None:
        raise ValueError("`url` must be a valid http:// or https:// URL without credentials")

    allowed = _allowed_probe_origins()
    if not allowed:
        raise ValueError("PAW_HOMELAB_PROBE_ALLOWLIST is empty; http_probe is disabled by default")
    if origin not in allowed:
        raise ValueError(
            f"origin `{origin[0]}://{origin[1]}:{origin[2]}` is not in PAW_HOMELAB_PROBE_ALLOWLIST"
        )

    raw_timeout = arguments.get("timeout_secs", DEFAULT_TIMEOUT_SECS)
    if (
        isinstance(raw_timeout, bool)
        or not isinstance(raw_timeout, (int, float))
        or not math.isfinite(float(raw_timeout))
        or float(raw_timeout) <= 0.0
    ):
        raise ValueError("`timeout_secs` must be a finite positive number")
    timeout = min(float(raw_timeout), MAX_TIMEOUT_SECS)

    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirectHandler())
    req = urllib.request.Request(url, method="GET", headers={"User-Agent": "paw-homelab-health/0.1"})
    start = time.monotonic()
    try:
        with opener.open(req, timeout=timeout) as resp:
            status = int(resp.status)
            _ = resp.read(256)
    except _RedirectRefusedError as err:
        raise ValueError(str(err)) from err
    except urllib.error.HTTPError as err:
        try:
            status = int(err.code)
        finally:
            err.close()
    except urllib.error.URLError as err:
        raise ValueError(f"probe failed: {err.reason}") from err

    elapsed_ms = int((time.monotonic() - start) * 1000)
    return {
        "url": url,
        "status": status,
        "ok": 200 <= status < 300,
        "elapsed_ms": elapsed_ms,
    }


TOOLS = [
    {
        "name": "disk_usage",
        "description": "Inspect disk capacity and free space for an allowlisted absolute path.",
        "inputSchema": {
            "type": "object",
            "properties": {"path": {"type": "string", "default": "/"}},
        },
        "annotations": {"readOnlyHint": True},
    },
    {
        "name": "system_summary",
        "description": "Read host uptime, load averages, and memory availability.",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True},
    },
    {
        "name": "http_probe",
        "description": "Perform a read-only HTTP health check against an allowlisted origin.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "url": {"type": "string"},
                "timeout_secs": {"type": "number"},
            },
            "required": ["url"],
        },
        "annotations": {"readOnlyHint": True},
    },
]

HANDLERS = {
    "disk_usage": _tool_disk_usage,
    "system_summary": _tool_system_summary,
    "http_probe": _tool_http_probe,
}


def _send(payload: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def _handle_request(msg: dict[str, Any]) -> dict[str, Any] | None:
    req_id = msg.get("id")
    method = msg.get("method")
    raw_params = msg.get("params")

    if req_id is None:
        return None

    params = {} if raw_params is None else raw_params
    if not isinstance(params, dict):
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32602, "message": "params must be a JSON object"},
        }

    if method == "initialize":
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "homelab-health", "version": "0.1.0"},
            },
        }

    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": req_id, "result": {"tools": TOOLS}}

    if method == "tools/call":
        name = params.get("name")
        raw_arguments = params.get("arguments")
        arguments = {} if raw_arguments is None else raw_arguments
        handler = HANDLERS.get(name) if isinstance(name, str) else None
        if handler is None:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": f"unknown tool `{name}`"},
            }
        if not isinstance(arguments, dict):
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": True,
                    "content": [{"type": "text", "text": "arguments must be a JSON object"}],
                },
            }
        try:
            data = handler(arguments)
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": json.dumps(data, sort_keys=True)}]
                },
            }
        except Exception as err:  # noqa: BLE001
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": True,
                    "content": [{"type": "text", "text": str(err)}],
                },
            }

    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {"code": -32601, "message": f"method not found: {method}"},
    }


def main() -> int:
    stdin = sys.stdin.buffer
    while True:
        raw = stdin.readline(MAX_LINE_BYTES + 1)
        if not raw:
            break
        if len(raw) > MAX_LINE_BYTES:
            _send(
                {
                    "jsonrpc": "2.0",
                    "id": None,
                    "error": {"code": -32600, "message": "request exceeds maximum line size"},
                }
            )
            return 1
        line = raw.decode("utf-8", errors="replace").strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError as err:
            _send(
                {
                    "jsonrpc": "2.0",
                    "id": None,
                    "error": {"code": -32700, "message": f"parse error: {err}"},
                }
            )
            continue
        if not isinstance(msg, dict):
            _send(
                {
                    "jsonrpc": "2.0",
                    "id": None,
                    "error": {"code": -32600, "message": "JSON-RPC request must be an object"},
                }
            )
            continue
        try:
            resp = _handle_request(msg)
        except Exception as err:  # noqa: BLE001
            resp = {
                "jsonrpc": "2.0",
                "id": msg.get("id"),
                "error": {"code": -32603, "message": f"internal error: {err}"},
            }
        if resp is not None:
            _send(resp)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

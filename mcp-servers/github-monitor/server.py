#!/usr/bin/env python3
"""Reference out-of-process MCP (JSON-RPC 2.0 over stdio) server for GitHub PR/CI monitoring.

Zero external dependencies (Python 3 stdlib only). Intended to be launched by `pawd`
via `[[plugins.mcp]]` with `transport = "stdio"`.
"""

from __future__ import annotations

import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

PROTOCOL_VERSION = "2024-11-05"
MAX_LINE_BYTES = 1_048_576
MAX_RESPONSE_BYTES = 2_097_152
HTTP_TIMEOUT_SECS = 10.0
MAX_COMMENT_CHARS = 65_536
REPO_RE = re.compile(r"\A[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+\Z")


class _RedirectRefusedError(Exception):
    """Raised when an upstream response attempts an HTTP redirect."""


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse HTTP redirects so Authorization headers are never leaked across hosts."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        if fp is not None:
            try:
                fp.close()
            except OSError:
                pass
        raise _RedirectRefusedError(
            f"redirect refused by github-monitor MCP server (HTTP {code})"
        )


def _redact(text: str) -> str:
    raw = os.environ.get("GITHUB_TOKEN", "")
    stripped = raw.strip()
    out = text
    if raw:
        out = out.replace(raw, "[REDACTED]")
    if stripped and stripped != raw:
        out = out.replace(stripped, "[REDACTED]")
    return out


def _api_base() -> str:
    raw = os.environ.get("PAW_GITHUB_API_BASE", "https://api.github.com").strip()
    if any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in raw):
        raise ValueError("PAW_GITHUB_API_BASE must not contain whitespace or control characters")
    parsed = urllib.parse.urlparse(raw)
    if parsed.username is not None or parsed.password is not None:
        raise ValueError("PAW_GITHUB_API_BASE must not contain embedded credentials")
    if parsed.query or parsed.fragment:
        raise ValueError("PAW_GITHUB_API_BASE must not contain query or fragment")
    try:
        port = parsed.port
    except ValueError as err:
        raise ValueError("PAW_GITHUB_API_BASE contains an invalid port") from err
    if port is not None and (port <= 0 or port > 65535):
        raise ValueError("PAW_GITHUB_API_BASE port out of range")
    clean = raw.rstrip("/")
    if parsed.scheme == "https" and parsed.hostname:
        return clean
    if parsed.scheme == "http" and parsed.hostname in ("127.0.0.1", "localhost", "::1"):
        return clean
    raise ValueError(
        "PAW_GITHUB_API_BASE must use https:// (or loopback http:// for local testing)"
    )


def _validate_repo(raw: Any) -> str:
    if not isinstance(raw, str) or REPO_RE.fullmatch(raw) is None:
        raise ValueError("`repo` must match `owner/name`")
    owner, name = raw.split("/", 1)
    if owner in (".", "..") or name in (".", ".."):
        raise ValueError("`repo` cannot use relative path segments")

    allowlist_raw = os.environ.get("PAW_GITHUB_ALLOWED_REPOS", "").strip()
    if allowlist_raw:
        allowed = {item.strip().lower() for item in allowlist_raw.split(",") if item.strip()}
        if raw.lower() not in allowed:
            raise ValueError(f"repository `{raw}` is not in PAW_GITHUB_ALLOWED_REPOS")
    return raw


def _github_request(method: str, path: str, payload: dict[str, Any] | None = None) -> Any:
    url = f"{_api_base()}{path}"
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "paw-github-monitor/0.1",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    token = os.environ.get("GITHUB_TOKEN", "").strip()
    if token:
        headers["Authorization"] = f"Bearer {token}"

    data = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")

    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirectHandler())
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with opener.open(req, timeout=HTTP_TIMEOUT_SECS) as resp:
            raw = resp.read(MAX_RESPONSE_BYTES + 1)
            if len(raw) > MAX_RESPONSE_BYTES:
                raise ValueError(f"github response exceeded {MAX_RESPONSE_BYTES}-byte limit")
            return json.loads(raw.decode("utf-8"))
    except _RedirectRefusedError as err:
        raise ValueError(str(err)) from err
    except urllib.error.HTTPError as err:
        try:
            snippet = _redact(err.read(256).decode("utf-8", errors="replace"))
        finally:
            err.close()
        raise ValueError(f"github HTTP {err.code}: {snippet}") from err
    except urllib.error.URLError as err:
        raise ValueError(_redact(f"github transport error: {err.reason}")) from err


def _bounded_int(raw: Any, default: int, minimum: int, maximum: int, name: str) -> int:
    if raw is None:
        return default
    if isinstance(raw, bool) or not isinstance(raw, int):
        raise ValueError(f"`{name}` must be an integer")
    return max(minimum, min(raw, maximum))


def _tool_list_pull_requests(arguments: dict[str, Any]) -> dict[str, Any]:
    repo = _validate_repo(arguments.get("repo"))
    state = arguments.get("state", "open")
    if state not in ("open", "closed", "all"):
        raise ValueError("`state` must be `open`, `closed`, or `all`")
    limit = _bounded_int(arguments.get("limit"), 10, 1, 50, "limit")

    query = urllib.parse.urlencode({"state": state, "per_page": limit})
    items = _github_request("GET", f"/repos/{repo}/pulls?{query}")
    if not isinstance(items, list):
        raise ValueError("unexpected GitHub pulls response shape")

    prs = [
        {
            "number": pr.get("number"),
            "title": pr.get("title"),
            "state": pr.get("state"),
            "draft": bool(pr.get("draft", False)),
            "user": (pr.get("user") or {}).get("login"),
            "head_ref": (pr.get("head") or {}).get("ref"),
            "url": pr.get("html_url"),
        }
        for pr in items
        if isinstance(pr, dict)
    ]
    return {"repo": repo, "count": len(prs), "pull_requests": prs}


def _tool_get_ci_status(arguments: dict[str, Any]) -> dict[str, Any]:
    repo = _validate_repo(arguments.get("repo"))
    limit = _bounded_int(arguments.get("limit"), 5, 1, 30, "limit")
    params: dict[str, Any] = {"per_page": limit}
    branch = arguments.get("branch")
    if branch is not None:
        if not isinstance(branch, str) or not branch.strip():
            raise ValueError("`branch` must be a non-empty string when provided")
        params["branch"] = branch.strip()

    query = urllib.parse.urlencode(params)
    data = _github_request("GET", f"/repos/{repo}/actions/runs?{query}")
    runs_raw = data.get("workflow_runs") if isinstance(data, dict) else None
    if not isinstance(runs_raw, list):
        raise ValueError("unexpected GitHub actions/runs response shape")

    runs = [
        {
            "id": run.get("id"),
            "name": run.get("name"),
            "status": run.get("status"),
            "conclusion": run.get("conclusion"),
            "head_branch": run.get("head_branch"),
            "url": run.get("html_url"),
        }
        for run in runs_raw
        if isinstance(run, dict)
    ]
    return {"repo": repo, "count": len(runs), "workflow_runs": runs}


def _tool_create_issue_comment(arguments: dict[str, Any]) -> dict[str, Any]:
    repo = _validate_repo(arguments.get("repo"))
    issue_number = arguments.get("issue_number")
    if isinstance(issue_number, bool) or not isinstance(issue_number, int) or issue_number <= 0:
        raise ValueError("`issue_number` must be a positive integer")
    body = arguments.get("body")
    if not isinstance(body, str) or not body.strip():
        raise ValueError("`body` must be a non-empty string")
    if len(body) > MAX_COMMENT_CHARS:
        raise ValueError(f"`body` exceeds {MAX_COMMENT_CHARS} characters")

    created = _github_request(
        "POST",
        f"/repos/{repo}/issues/{issue_number}/comments",
        {"body": _redact(body)},
    )
    if not isinstance(created, dict):
        raise ValueError("unexpected GitHub comment response shape")
    return {"id": created.get("id"), "url": created.get("html_url")}


TOOLS = [
    {
        "name": "list_pull_requests",
        "description": "List pull requests for an allowlisted GitHub repository.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repo": {"type": "string"},
                "state": {"type": "string", "enum": ["open", "closed", "all"]},
                "limit": {"type": "integer"},
            },
            "required": ["repo"],
        },
        "annotations": {"readOnlyHint": True},
    },
    {
        "name": "get_ci_status",
        "description": "Inspect recent GitHub Actions workflow runs for an allowlisted repository.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repo": {"type": "string"},
                "branch": {"type": "string"},
                "limit": {"type": "integer"},
            },
            "required": ["repo"],
        },
        "annotations": {"readOnlyHint": True},
    },
    {
        "name": "create_issue_comment",
        "description": "Post a comment to a GitHub issue or pull request (Tier 2 external effect).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repo": {"type": "string"},
                "issue_number": {"type": "integer"},
                "body": {"type": "string"},
            },
            "required": ["repo", "issue_number", "body"],
        },
        "annotations": {"readOnlyHint": False, "destructiveHint": False},
    },
]

HANDLERS = {
    "list_pull_requests": _tool_list_pull_requests,
    "get_ci_status": _tool_get_ci_status,
    "create_issue_comment": _tool_create_issue_comment,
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
                "serverInfo": {"name": "github-monitor", "version": "0.1.0"},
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
            rendered = _redact(json.dumps(data, sort_keys=True))
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": rendered}]},
            }
        except Exception as err:  # noqa: BLE001
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": True,
                    "content": [{"type": "text", "text": _redact(str(err))}],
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
                "error": {"code": -32603, "message": _redact(f"internal error: {err}")},
            }
        if resp is not None:
            _send(resp)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

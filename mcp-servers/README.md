# Reference Out-of-Process MCP Servers

These standalone, zero-dependency Python 3 stdio MCP servers (`JSON-RPC 2.0`, protocol `2024-11-05`) demonstrate `paw`'s polyglot out-of-process plugin boundary. Every tool call is discovered and executed through `paw-plugins`'s `McpClient` and governed by `paw-policy`'s risk tiers, taint rules, and `max_risk_tier` ceilings.

## Included Servers

### 1. `homelab-health/server.py`
Read-only host & homelab monitoring (`Tier0ReadOnly`):
- `homelab.disk_usage` — Disk capacity & utilization for an absolute path (optionally restricted via `PAW_HOMELAB_ALLOWED_PATHS`).
- `homelab.system_summary` — Linux uptime, load average, and memory stats.
- `homelab.http_probe` — Read-only HTTP health probe strictly restricted to origins listed in `PAW_HOMELAB_PROBE_ALLOWLIST` (redirects refused).

### 2. `github-monitor/server.py`
GitHub PR & CI workflow monitoring plus approval-gated commenting:
- `github.list_pull_requests` (`Tier0ReadOnly`) — List open/closed PRs for an allowlisted `owner/repo`.
- `github.get_ci_status` (`Tier0ReadOnly`) — Inspect recent GitHub Actions workflow runs.
- `github.create_issue_comment` (`Tier2ExternalEffect`) — Post a comment to an issue/PR (gated by owner approval in `paw-policy`; blocked outright if `max_risk_tier = "tier0_read_only"`).

Environment variables (passed explicitly via `[plugins.mcp.env]`; `pawd` clears inherited parent env):
- `GITHUB_TOKEN` — Optional GitHub personal access token (`${PAW_GITHUB_TOKEN}`).
- `PAW_GITHUB_ALLOWED_REPOS` — Optional comma-separated `owner/repo` allowlist.
- `PAW_GITHUB_API_BASE` — Optional API base URL (`https://...` or loopback `http://` for testing).

## Example `config.toml`

```toml
[[plugins.mcp]]
name = "homelab"
command = "python3"
args = ["/path/to/paw/mcp-servers/homelab-health/server.py"]
transport = "stdio"
timeout_secs = 10
max_risk_tier = "tier0_read_only"
[plugins.mcp.env]
PAW_HOMELAB_ALLOWED_PATHS = "/,/home"
PAW_HOMELAB_PROBE_ALLOWLIST = "http://127.0.0.1:8787"

[[plugins.mcp]]
name = "github"
command = "python3"
args = ["/path/to/paw/mcp-servers/github-monitor/server.py"]
transport = "stdio"
timeout_secs = 15
max_risk_tier = "tier2_external"
[plugins.mcp.env]
GITHUB_TOKEN = "${PAW_GITHUB_TOKEN}"
PAW_GITHUB_ALLOWED_REPOS = "itsemon245/paw"
```

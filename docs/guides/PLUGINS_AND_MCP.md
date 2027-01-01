# Plugins & MCP Servers Guide

`paw` separates core orchestration from integrations. Every capability attaches either as a **decoupled native Rust plugin** (`plugins/*`) or as an **out-of-process MCP server** (`[[plugins.mcp]]`) over stdio or Unix domain sockets. Every tool—native or MCP—is governed by the same `PolicyEngine`.

---

## 1. How CLI Brains Invoke Tools (`paw-tool-call`)

HTTP backends (`openai_compat`) use standard function/tool calling. CLI executors (`agy` and `claude`) do not speak an HTTP tool-call schema natively, so `paw-llm` bridges them automatically:

1. When a job has registered tools, `paw` appends a `[tools]` catalog (tool names, descriptions, and JSON `input_schema`) to the prompt sent to the CLI brain.
2. To call a tool, the brain emits a fenced `paw-tool-call` block containing a JSON object (or JSON array for multiple calls):

````markdown
```paw-tool-call
{"name": "worktree.stage_and_test", "arguments": {"repo": "paw", "source_branch": "feat/auth"}}
```
````

3. `paw` extracts only valid calls matching registered tool names, strips the tool-call fence from the user-facing text, evaluates every call through `PolicyEngine`, executes allowed tools (or pauses for approval on Tier 2), and feeds tool outputs back into the next step.

---

## 2. Built-In Native Plugins

Enable any subset of built-in plugins in `~/.config/paw/config.toml` under `[plugins]`:

```toml
[plugins]
enabled = ["briefing", "slack", "worktree-runner"]
```

You can enable plugins during `paw init` or add them at any time later—just update `config.toml` (and `pawd.env` if secrets are required) and run `paw restart`.

### 2.1 `briefing` — Scheduled Personalized Digests

**When it triggers:**
- Automatically on its configured cron schedules (default: `0 8 * * *` and `0 20 * * *` UTC).
- On demand from any chat surface using `/brief`.

**Tools & risk tiers:**
- `briefing.fetch_digest` (`tier0_readonly`) — Fetches configured feeds, deduplicates against SQLite `seen_items`, and ranks items using `~/.local/share/paw/memory/interests.md`.
- `briefing.mark_seen` (`tier1_isolated`) — Marks delivered item keys as seen so future briefings never repeat them.

**Configuration (`~/.config/paw/config.toml`):**

```toml
[plugins]
enabled = ["briefing"]

[plugins.settings.briefing]
schedules = ["0 8 * * *", "0 20 * * *"]
interests_path = "~/.local/share/paw/memory/interests.md"
max_items = 15
timeout_secs = 20

[[plugins.settings.briefing.feeds]]
name = "rust_blog"
kind = "atom" # "rss", "atom", "hacker_news", or "github_releases"
url = "https://blog.rust-lang.org/feed.xml"

[[plugins.settings.briefing.feeds]]
name = "paw_releases"
kind = "github_releases"
url = "itsemon245/paw" # shorthand owner/repo expands to GitHub releases.atom
```

No secrets are required in `pawd.env`.

---

### 2.2 `slack` — Socket Mode Listener, Triage & Approval-Gated Replies

**When it triggers:**
- Continuously via a persistent Slack Socket Mode WebSocket connection (`app_token`).
- Every incoming Slack message is tagged `ExternalUntrusted` and runs through a zero-token deterministic pre-filter (ignoring bots and `muted_channels`, matching mentions of `owner_user_id`, DMs, `watched_channels`, or `watched_keywords`).
- Passing messages are triaged into `ignore`, `digest`, `urgent_notify`, or `actionable_work`. Urgent alerts notify your chat surfaces immediately; actionable work spawns an `ExternalUntrusted` background investigation job.

**Tools & risk tiers:**
- `slack.read_thread` (`tier0_readonly`) — Read messages in a Slack thread.
- `slack.search_messages` (`tier0_readonly`) — Search Slack messages.
- `slack.draft_reply` (`tier1_isolated`) — Draft a reply locally without posting.
- `slack.post_message` (`tier2_external`) — Post a message to a channel (always requires owner approval).
- `slack.reply_thread` (`tier2_external`) — Reply to a thread (always requires owner approval).

**Secrets (`~/.config/paw/pawd.env`):**

```bash
PAW_SLACK_APP_TOKEN=xapp-1-...   # Socket Mode app-level token (connections:write)
PAW_SLACK_BOT_TOKEN=xoxb-...     # Bot user OAuth token (channels:history, chat:write, search:read, etc.)
```

**Configuration (`~/.config/paw/config.toml`):**

```toml
[plugins]
enabled = ["slack"]

[plugins.settings.slack]
app_token = "${PAW_SLACK_APP_TOKEN}"
bot_token = "${PAW_SLACK_BOT_TOKEN}"
owner_user_id = "U01234567"
watched_channels = ["C01234567"]
muted_channels = []
watched_keywords = ["paw", "staging"]
workspace = "company" # whose project notes these jobs may use; none if left out
```

---

### 2.3 `worktree-runner` — Isolated Git Worktree Staging & Test Runner

**When it triggers:**
- Invoked by a background job when you ask `paw` over chat or CLI (e.g., `paw run "merge feat/auth into staging and run tests"`) or during a triaged investigation.
- Creates a throwaway worktree under `<state_dir>/worktrees/<job_id>/`—never modifying your active working directory.
- Authoritatively enforces `[policy].allowed_repos` and `[policy].protected_paths`; plugin settings cannot widen those boundaries.

**Tools & risk tiers:**
- `worktree.stage_and_test` (`tier1_isolated`) — Fetches remote, creates isolated worktree from `staging`, merges `source_branch`, runs configured `verify_commands`, reports diff stats and any protected files touched.
- `worktree.push_branch` (`tier2_external`) — Pushes the staged branch to the remote (requires explicit owner approval).
- `worktree.cleanup` (`tier1_isolated`) — Removes the temporary worktree and branch.

**Configuration (`~/.config/paw/config.toml`):**

```toml
[policy]
allowed_repos = ["~/Projects/paw"]

[plugins]
enabled = ["worktree-runner"]

[plugins.settings.worktree-runner]
default_staging_branch = "staging"
default_remote = "origin"
git_timeout_secs = 120

[plugins.settings.worktree-runner.repos.paw]
path = "~/Projects/paw"
staging_branch = "staging"
auto_resolve_conflicts = false

[[plugins.settings.worktree-runner.repos.paw.verify_commands]]
command = "make"
args = ["verify"]
timeout_secs = 300
```

No secrets are required in `pawd.env` (uses your local git/SSH credentials).

---

## 3. Out-of-Process MCP Servers (`[[plugins.mcp]]`)

Any standard MCP (JSON-RPC 2.0) server written in any language (Python, TypeScript, Go, Rust) can be attached declaratively under `[[plugins.mcp]]` using either:
- `transport = "stdio"` (requires `command`, optional `args` and `env`)
- `transport = "unix"` (requires `socket_path`)

`paw` namespaces every MCP tool as `<mcp_name>.<tool_name>`, caps its tier with `max_risk_tier` (`"tier0_readonly"`, `"tier1_isolated"`, `"tier2_external"`, `"tier3_destructive"`), and supports per-tool tightening via `[plugins.mcp.tool_overrides]`.

`paw` ships two zero-dependency Python 3 stdlib reference MCP servers under `mcp-servers/`.

### 3.1 `homelab-health` ([`mcp-servers/homelab-health/server.py`](../../mcp-servers/homelab-health/server.py))

Read-only host and service health checks with strict path and origin allowlists (HTTP redirects are refused).

**Exposed tools** (when `name = "homelab"`):
- `homelab.disk_usage` — Disk capacity and free space for an allowlisted absolute path.
- `homelab.system_summary` — Host uptime, 1/5/15m load averages, and memory availability (`/proc/uptime`, `/proc/meminfo`).
- `homelab.http_probe` — Read-only HTTP GET health check against an allowlisted origin (`PAW_HOMELAB_PROBE_ALLOWLIST` is empty/disabled by default).

**Configuration (`~/.config/paw/config.toml`):**

```toml
[[plugins.mcp]]
name = "homelab"
command = "python3"
args = ["/path/to/paw/mcp-servers/homelab-health/server.py"]
transport = "stdio"
timeout_secs = 10
max_risk_tier = "tier0_readonly"

[plugins.mcp.env]
PAW_HOMELAB_ALLOWED_PATHS = "/,/home"
PAW_HOMELAB_PROBE_ALLOWLIST = "http://127.0.0.1:8787"
```

### 3.2 `github-monitor` ([`mcp-servers/github-monitor/server.py`](../../mcp-servers/github-monitor/server.py))

Inspects pull requests and GitHub Actions CI runs, and can post issue/PR comments with Tier 2 approval. Refuses HTTP redirects and redacts `GITHUB_TOKEN` from all outputs.

**Exposed tools** (when `name = "github"`):
- `github.list_pull_requests` (`tier0_readonly`) — List PRs for an allowlisted `owner/name` repo.
- `github.get_ci_status` (`tier0_readonly`) — Inspect recent GitHub Actions workflow runs.
- `github.create_issue_comment` (`tier2_external`) — Post a comment on an issue or PR (requires owner approval).

**Secrets (`~/.config/paw/pawd.env`):**

```bash
PAW_GITHUB_TOKEN=github_pat_...
```

**Configuration (`~/.config/paw/config.toml`):**

```toml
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

[plugins.mcp.tool_overrides]
"github.create_issue_comment" = "tier2_external"
```

---

## 4. Adding a Plugin or MCP Server After Onboarding

1. Add any required secrets to `~/.config/paw/pawd.env` (keep permissions `0600`).
2. Add the plugin name to `[plugins].enabled` and its `[plugins.settings.<name>]` block—or append a `[[plugins.mcp]]` entry—in `~/.config/paw/config.toml`.
3. Validate before restarting:
   ```bash
   pawd --config ~/.config/paw/config.toml --self-check
   ```
4. Apply changes and verify:
   ```bash
   paw restart
   paw status
   ```

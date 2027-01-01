# Technical Specification: Modular Core & v0.1 Architecture

This document defines the architecture for achieving the [Immediate Goal](IMMEDIATE_GOAL.md) while establishing the exact modular boundaries needed to grow into the [Ultimate Vision](VISION.md) without rewriting the core.

---

## 1. High-Level System Architecture

The system follows a **Microkernel + Nodes + Plugins** design:

- **Core Daemon (`pawd`)**: A single small, compiled **Rust** binary owning the event bus, durable job engine, policy kernel, memory store, model router, and plugin registry. It knows *nothing* specific about Slack, Telegram, Git, RSS, or Hyprland.
- **Plugins / Connectors**: Independent adapters that attach to `pawd` either as **in-process Rust crates** (zero overhead) or **out-of-process workers over MCP / JSON-RPC over stdio or Unix sockets** (write integrations in Rust, Go, Python, or TypeScript with zero core recompilation).
- **Nodes** *(seam for 24/7 + Desktop split)*: Remote or local capability hosts that expose machine-specific tools and streams to `pawd` over an authenticated RPC link (Unix socket locally, mTLS/Noise over Tailscale/WireGuard remotely).

```text
                       ┌───────────────────────────────────────────┐
                       │      MULTI-SURFACE INTERACTION HUB        │
                       │  v0.1: Telegram (first) + CLI (`paw`)     │
                       │  Extensible: Matrix / Discord / Slack DM  │
                       │  Future: Android App / Wayland HUD / Voice│
                       └─────────────────────┬─────────────────────┘
                                             │ Channel / Surface API
┌────────────────────────────────────────────▼────────────────────────────────────────────┐
│                                 CORE DAEMON (pawd - Rust)                               │
│                                                                                         │
│  ┌──────────────┐   ┌────────────────────┐   ┌───────────────────┐   ┌───────────────┐  │
│  │  Event Bus   │──▶│ Fast-Path Router   │──▶│  Job Engine &     │──▶│ Policy Kernel │  │
│  │ (Typed Bus + │   │ (Rules, Filters,   │   │  Agent Runtime    │   │ (Risk Tiers,  │  │
│  │  Scheduler)  │   │  Local Reflexes)   │   │ (Durable SQLite   │   │  Taint Rules, │  │
│  └──────▲───────┘   └────────────────────┘   │  State Machine)   │   │  Approvals)   │  │
│         │                                    └─────────┬─────────┘   └───────┬───────┘  │
│         │           ┌────────────────────┐             │                     │          │
│         │           │  Memory Subsystem  │◀────────────┤                     │          │
│         │           │ (SQLite+FTS5+Vec + │             ▼                     ▼          │
│         │           │  Markdown Views)   │   ┌───────────────────┐   ┌───────────────┐  │
│         │           └────────────────────┘   │ Model & Executor  │   │ Plugin & Node │  │
│         │                                    │ Router (Frontier, │   │ Registry      │  │
│         │                                    │ Local LLM, CLI)   │   │ (Native, MCP, │  │
│         │                                    └───────────────────┘   │  Remote Node) │  │
└─────────┼────────────────────────────────────────────────────────────────────┬──────────┘
          │ EventSource streams                                                │ Tool Calls
    ┌─────┴─────────────────────────────┐           ┌──────────────────────────┴──────────┐
    │       v0.1 PLUGINS / ADAPTERS     │           │      FUTURE NODES & MODALITIES      │
    │ • Cron / RSS / News Briefing      │           │ • Desktop Node (Hyprland IPC,       │
    │ • Slack Socket Mode Listener      │           │   AT-SPI2, D-Bus, PipeWire, uinput) │
    │ • Git Worktree & Test Runner      │           │ • Voice Pipeline (VAD / STT / TTS)  │
    │ • Any future MCP / CLI connector  │           │ • Webcam CV + wgpu AR Layer-Shell   │
    └───────────────────────────────────┘           └─────────────────────────────────────┘
```

### Why Rust for the Core?
1. **Tiny 24/7 footprint:** Idle daemon runs in ~10–25 MB RAM as a single static-ish binary under `systemd`.
2. **Future-proof for real-time desktop/AR:** When Phases 4–5 add PipeWire DMA-BUF, Wayland `smithay-client-toolkit`, `wgpu`, `uinput`, and native bindings to `whisper.cpp` / `llama.cpp` / ONNX Runtime, they live natively in the same language with no CGO or GC pause jitter.
3. **Polyglot edges:** Because out-of-process plugins speak MCP / JSON-RPC, quick integrations or ML experiments can still be written in Go, Python, or TypeScript anytime.

---

## 2. Core Primitives & Extension Contracts

Every capability in the entire system reduces to **six core traits / contracts**. Keeping these six interfaces small and stable is what makes the system endlessly extensible.

### 2.1 `EventSource` (Triggers & Sensors)
Anything that observes the world and emits typed `Event` envelopes onto the internal bus.

```rust
pub enum TrustLevel {
    OwnerDirect,      // Direct message/command from the owner (authenticated chat/CLI/voice)
    SystemInternal,   // Scheduler tick, daemon lifecycle, local OS signal
    ExternalUntrusted // Slack message from others, RSS item, webhook, webpage, PR comment
}

pub struct Event {
    pub id: EventId,
    pub source: String,          // e.g., "cron.morning_briefing", "slack.message", "hyprland.focus"
    pub kind: String,            // typed event name
    pub trust: TrustLevel,       // propagated as taint into any spawned job!
    pub timestamp: DateTime<Utc>,
    pub payload: serde_json::Value,
    pub dedupe_key: Option<String>,
}
```

- **v0.1 sources:** `cron`, `slack_socket`, `chat_inbound`, `git_poll` (or webhook).
- **Ultimate vision sources:** `hyprland_ipc` (`socket2.sock`), `dbus_notify`, `voice_vad`, `webcam_gesture`. Same bus, same `Event` struct.

### 2.2 `Tool` (Capabilities & Actions)
Every action the agent can take is a declared `Tool` with explicit safety metadata.

```rust
pub enum RiskTier {
    Tier0ReadOnly,         // Fetch, search, read, inspect
    Tier1IsolatedWrite,    // Write agent memory, create worktree, run local tests, create draft
    Tier2ExternalEffect,   // Send Slack msg, git push, merge remote, create PR, call mutating API
    Tier3Destructive,      // rm, force-push, prod infra, protected policy/auth files
}

pub struct ToolSpec {
    pub name: String,                  // namespaced: "git.worktree_merge", "slack.post_message"
    pub description: String,
    pub input_schema: serde_json::Value,
    pub risk_tier: RiskTier,
    pub supports_dry_run: bool,
    pub required_node: Option<String>, // e.g., Some("desktop") for Hyprland tools
}
```

### 2.3 `PolicyEngine` (The Immutable Security Kernel)
**No tool executes without passing through `PolicyEngine::authorize(...)`.**

The policy engine evaluates:
1. **Tool Risk Tier** (`Tier0`..`Tier3`).
2. **Job Taint / Trust Level** (`TrustLevel`):
   - *Hard rule:* If a job was triggered by or ingested `ExternalUntrusted` data (e.g., a Slack message from someone else or an RSS article), **Tier 2 and Tier 3 actions can never auto-execute**, even if a user-configured rule normally relaxes a Tier 2 tool. They *always* require an explicit out-of-band approval token signed/confirmed by the owner on an `OwnerDirect` channel.
3. **Path / Target Guards:**
   - Protected paths (e.g., `crates/paw-policy/`, auth configs, `~/.ssh`, `.env` secrets) are automatically elevated to `Tier3Destructive` (or read-blocked).
   - Git operations must target registered workspace roots and run inside managed worktrees for mutations.
4. **Rate & Budget Limits:** Per-job token budget, max tool calls, max wall-clock time, and daily API spend cap.
5. **Approval Tokens:** When `PolicyDecision::RequireApproval(ApprovalRequest)` is returned, the Job Engine pauses the job in `waiting_approval`, renders a concise preview/diff to the owner's `UiSurface`, and resumes only when a valid, single-use, time-bounded approval for that exact `(job_id, tool_name, args_hash)` arrives from the owner.

### 2.4 `UiSurface` & Multi-Surface Channel Hub
Abstracts *every* place the owner interacts with `paw` behind one surface-agnostic contract. `pawd` runs a **Channel Hub** that can host **multiple active surfaces simultaneously** (fan-out notifications, route replies/approvals from whichever surface the owner taps first, and keep job state synchronized across all of them):

- Receives normalized owner commands and approval decisions (`approve <id>`, `reject <id>`, `steer <id> <text>`, `cancel <id>`).
- Renders structured, surface-agnostic payloads (each adapter translates to its native UI):
  - Plain notifications / briefings.
  - Live-updating job progress cards (edited in place on Telegram/Matrix/Slack, or pushed via WebSocket to a mobile/desktop client).
  - Interactive Approval Cards (summary + diff snippet + `[Approve]` / `[Reject]` / `[Edit]` controls).
- **v0.1 surfaces:** **Telegram Bot** (lowest friction, configurable from your phone in a minute via `@BotFather`) + local CLI (`paw`).
- **Extensible chat adapters:** Matrix, Discord, Slack DM — each implements the same `UiSurface` trait with zero core changes.
- **Future native clients:** Because `pawd` also exposes a clean authenticated Gateway API (HTTP + WebSocket/gRPC over Tailscale/WireGuard), a **dedicated Android companion app** (for push notifications, biometric/1-tap approvals, live job dashboards, and voice ergonomics) and a **Wayland `wlr-layer-shell` overlay HUD** plug in as first-class surfaces without touching the core engine.

### 2.5 `ModelProvider` & `AgentExecutor` (Swappable Brains)
Decouples *how reasoning and execution happen* from the daemon, supporting both **CLI-backed agent subscriptions** and **direct HTTP inference APIs** behind one profile-based router:

1. **Profile Router (`fast`, `balanced`, `reasoning`, `coding`, `embed`):**
   - Workflows request a *capability profile*, never a hardcoded vendor.
   - Supports ordered fallbacks (e.g., if one CLI/provider hits a subscription rate limit or quota wall, automatically fall back to the secondary backend).
2. **CLI Agent Executors (`AgentExecutor` — primary `v0.1` backends):**
   - **`agy` (Antigravity CLI) adapter:** Dispatches tasks/prompts via the local Antigravity CLI, capturing structured output, progress streams, and exit status.
   - **`claude` (Claude Code CLI / Claude credits) adapter:** Dispatches tasks/prompts via Claude CLI (leveraging existing monthly Claude credits) inside isolated worktrees/working dirs.
   - Both run under the same subprocess sandbox, timeout, log-streaming, and diff-inspection wrapper — `pawd`'s `PolicyEngine` still gates all external side effects (push, merge, external messages).
3. **Direct HTTP `ModelProvider`s (API & Local LLMs):**
   - OpenAI-compatible HTTP adapter (works for OpenAI, Gemini, OpenRouter, and **local `llama.cpp` / `vLLM` / Ollama** servers) plus native Anthropic/Gemini adapters as needed.
   - Moving to local models later is changing `profiles.fast = "local-qwen"` in `config.toml`.

### 2.6 `PluginHost` (In-Process + Out-of-Process MCP)
To make adding new integrations effortless:
- **Tier A — Native Rust plugins:** Compiled in or registered in `plugins/*` for core/high-frequency capabilities (scheduler, git worktree, future Hyprland/PipeWire).
- **Tier B — Out-of-process MCP / JSON-RPC plugins:** Declared declaratively in `config.toml` (command, args, env, allowed risk ceiling, timeout). Any standard **MCP server** (existing community servers or tiny custom Python/Go/TS scripts you write in 30 minutes) works immediately as a first-class tool provider — still governed by the exact same `PolicyEngine`!

```toml
# Example declarative plugin registration in config.toml
[[plugins.mcp]]
name = "github"
command = "github-mcp-server"
transport = "stdio"
max_risk_tier = "tier2_external"
# Override specific tools to enforce stricter approval
[plugins.mcp.tool_overrides]
"github.merge_pull_request" = "tier2_external"
"github.delete_branch" = "tier3_destructive"
```

---

## 3. Durable Job State Machine & Fast-Path Routing

### Two-Speed Dispatch
When an `Event` arrives on the Event Bus:
1. **Deterministic Rules / Fast-Path Router** evaluates first (microseconds, zero LLM tokens):
   - Deduplicates repeated events.
   - Drops irrelevant noise (e.g., muted Slack channels, non-matching keywords).
   - Executes pure deterministic actions directly if configured (e.g., local reflex or direct CLI command).
   - Only spawns a **Job** when reasoning or multi-step workflow execution is actually required.

### Durable Job Lifecycle (SQLite)
Every non-trivial task becomes a persisted `Job`:

```text
  queued ──▶ running ──▶ waiting_approval ──▶ running ──▶ completed
                │                │               │
                ├──▶ paused      └──(reject)──▶ cancelled
                └──▶ failed (with retry policy)
```

- Each step writes an append-only `job_steps` record (tool called, redacted args, output summary, tokens used, latency).
- On daemon restart, any `running` job is recovered cleanly (or marked interrupted with a resume prompt) and any `waiting_approval` job remains actionable.
- The owner can inspect any job via CLI or chat (`/jobs`, `/status <id>`, `/logs <id>`, `/cancel <id>`).

---

## 4. Memory Subsystem

Semantic facts live in **Markdown files**, which are the master copy. **SQLite** holds an index that is rebuilt from them, plus the job history. The folder is `<state_dir>/memory` unless `[memory] dir` says otherwise, so it can be a private git repository that another agent can also read.

| Layer | Implementation | Later |
| :--- | :--- | :--- |
| **Working memory** | Active job context and recent chat thread. | Active window, clipboard and voice. |
| **Episodic memory** | `events`, `jobs` and `job_steps` tables plus daily summaries. Never recalled into prompts. | Searchable past sessions. |
| **Semantic memory** | `profile.md`, `people.md`, `interests.md`, `projects/*.md`, indexed in `memory_facts` and `memory_fact_history`. | Suggested changes from edited drafts and PR reviews; rechecks of old facts. |
| **Procedural memory** | Planned: playbooks in the same folder. | Changes kept only if the private test cases still pass. |

### Facts
A fact is one line with optional details: `source`, `verified` (a date) and `replaced <date>` (an earlier value).

- Changing a value keeps the old one as `replaced` and drops a `verified` date that is older than the change.
- Removing a line or file removes the fact from the index. A missing memory folder changes nothing.
- Replaced values are never recalled or returned by search.
- A file edited while the nightly pass is running is left alone until the next pass.
- Two files for the same project are refused, because edits in one could be lost.

### Recall Into Jobs
Before a job starts, `JobRunner` refreshes the index from the files and adds at most `recall_limit` relevant facts to the prompt, with their source and last-verified date. The facts used are recorded as a `memory.recall` step.

- **Rule-based and repeatable:** the score counts shared word roots, weighted by how rare they are and whether they name the fact. Weak matches are dropped, so a job may receive nothing.
- **Workspace filter:** project facts come from one workspace only, listed in `workspaces.toml` in the memory folder. A job uses the workspace it was given, or else the one that holds every project its owner names. If that is not certain, it gets no project facts. Outside text never decides the workspace; its source is configured with one. An unlisted project stands alone.
- **Project filter:** naming a project limits project facts to it and to facts that mention it.
- **Trust filter:** jobs that start from outside text receive project facts only, never `profile` or `people`. An owner job that reads outside text later keeps the facts it already has; stage 2.2 closes that gap. Episodic records, which may contain outside text, are never recalled.
- **Known limit:** words with the same meaning but a different root are not matched. A local embedding model is added if the owner's confirmed cases need it.

`paw memory eval <cases.toml>` scores recall against a private case file with a throwaway index.

**Privacy rule:** Secrets (API keys, tokens, passwords) are scrubbed via a redaction filter *before* persistence in logs, memory, or chat transcripts.

---

## 5. Workspace & Repository Layout (Rust Cargo Workspace)

Structured intentionally to be **AI-navigable** with small, focused crates and clean dependency direction so the autonomous agent can reliably work on this codebase later:

```text
paw/
├── Cargo.toml                     # Rust workspace manifest & strict anti-shortcut lints
├── clippy.toml                    # Test-only unwrap/expect/panic allowances
├── Makefile                       # `make verify` (fmt, clippy, rules, test, self-check)
├── config.example.toml            # Documented configuration template
├── AGENTS.md                      # Canonical agent routing map (CLAUDE.md / GEMINI.md symlink here)
├── .agents/rules/                 # Modular engineering rules (.claude / .gemini symlink here)
├── .githooks/                     # Pre-commit secret/rule guard & conventional commit-msg guard
├── .gitleaks.toml                 # Secret scan rules
├── .github/workflows/ci.yml       # Node 24 CI: `make verify` + verified gitleaks binary
├── docs/                          # Vision, Immediate Goal, Spec, Roadmap, Security ledger
├── CHECKLIST.md                   # Ordered build backlog
├── crates/
│   ├── paw-core/                  # [Done] Domain types, config loader, canonical hashing, IPC, redaction
│   ├── paw-policy/                # [Done][PROTECTED] PolicyEngine, taint rules, path guards, approval tokens
│   ├── paw-store/                 # [Done] SQLite WAL migrations, jobs, steps, approvals, FTS5 memory, recovery
│   ├── paw-llm/                   # [Done] BrainRouter (`agy`, `claude`, OpenAI-compat HTTP) with fallback
│   ├── paw-plugins/               # [Done] PluginRegistry, native trait, MCP stdio/socket client
│   ├── paw-runtime/               # [Done] EventBus, CronScheduler, FastPathRouter, policy-gated JobRunner
│   ├── paw-channels/              # [Done] UiSurface trait, ChannelHub, command parser, Telegram/Discord/Matrix adapters
│   ├── paw-daemon/                # [Done] `pawd` binary, redacted tracing, `0600` Unix IPC, Gateway API, `paw-node` RPC, `--self-check`
│   ├── paw-cli/                   # [Done] `paw` CLI (`status`, `jobs`, `logs`, `approve`, `reject`, `cancel`, `run`, `memory`)
│   ├── paw-node/                  # [Done] `paw-node` remote capability node client (24/7 Core + Desktop split)
│   └── paw-harness/               # [Done][PROTECTED] Suppression lockdown, crate boundaries, anti-drift tests
├── plugins/                       # [Done] Built-in reference plugins (decoupled from core; paw-core only)
│   ├── briefing/                  # Scheduled RSS/Atom/HN/GitHub feed fetcher + personalized digest
│   ├── slack/                     # Slack Socket Mode listener + pre-filter/triage + approval-gated tools
│   └── worktree-runner/           # Isolated git worktree manager, merge-to-staging, test runner, Tier 2 push
├── mcp-servers/                   # [Done] Reference out-of-process stdio MCP servers (homelab-health, github-monitor)
├── skills/                        # [Planned] Declarative workflow prompts & playbooks (Markdown/TOML)
├── deploy/                        # [Done] Hardened systemd unit, rollout/rollback script, ops guide
└── tests/                         # [Planned] End-to-end integration tests
```

> **Dependency rule:** `plugins/*` may depend on `paw-core` only — never on `paw-runtime` or each other. Removing all three reference plugins must still compile `pawd` cleanly.

---

## 6. Reference Plugin Specs (v0.1 Proof Points)

### Plugin 1: Personalized Briefing (`plugins/briefing`)
- **Trigger:** Cron schedule (e.g., `0 8 * * *` and `0 20 * * *`) or on-demand chat command (`/brief`).
- **Sources:** Config-driven list of RSS/Atom feeds, Hacker News/GitHub release feeds, or pluggable fetchers.
- **Pipeline:**
  1. Fetch items deterministically in Rust; deduplicate against `seen_items` in SQLite.
  2. Read `interests.md` + recent project context from Memory.
  3. Rank & summarize via `fast`/`balanced` model profile into a crisp, high-signal digest with links and "why this matters to you."
  4. Send to primary `UiSurface`.
- **Risk Tier:** `Tier0ReadOnly` + `Tier1IsolatedWrite` (mark seen). Fully autonomous.

### Plugin 2: Slack Triage & Orchestrator (`plugins/slack`)
- **Trigger:** Slack Socket Mode WebSocket stream (or polling fallback) emitting `ExternalUntrusted` events.
- **Fast-Path Filter:** Ignore bots, muted channels, or non-relevant chatter unless user is mentioned, DM'd, or a watched keyword/project matches.
- **Triage Flow:**
  1. Classify urgency (`ignore` / `digest` / `urgent_notify` / `actionable_work`).
  2. For `urgent_notify`: immediately send concise summary + deep link to owner's chat.
  3. For `actionable_work` (e.g., bug report, staging deploy request, question about a repo):
     - Autonomously run Tier 0/1 investigation (search codebase, inspect logs, draft a reply or test-merge in a worktree).
     - Present findings + drafted Slack reply / proposed action with `[Approve]` / `[Reject]` buttons.
- **Risk Tiers:** Read/search = `Tier0`; draft/investigate = `Tier1`; `slack.post_message` = `Tier2ExternalEffect` (approval required, enforced by taint rule).

### Plugin 3: Isolated Worktree & Staging Runner (`plugins/worktree-runner`)
- **Trigger:** Owner command over chat (e.g., *"merge feat/auth into staging and test"*) or approved follow-up from a triaged event.
- **Execution Steps:**
  1. Validate repository is in `allowed_repos` config.
  2. `git fetch origin` (read-only).
  3. Create an isolated worktree under `<state_dir>/worktrees/<job_id>/` checked out to a temporary branch from `origin/staging`. **Never touches the user's primary working directory.**
  4. Attempt merge of target branch (`git merge --no-ff origin/<branch>`).
     - If clean: proceed to tests.
     - If conflicts exist: either report conflicts immediately or (if enabled) invoke `ExternalCliExecutor` in the isolated worktree to propose a conflict resolution.
  5. Run the repo's configured verification commands (e.g., test suite, linter, build) with timeout & output capture.
  6. Stream step updates to the job card in chat; post concise diff stats + test pass/fail summary.
  7. Request **Tier 2 approval** to push the merged staging branch (and optionally notify Slack).
  8. Clean up worktree after push or cancellation.

---

## 7. Self-Hosted Evolution Protocol (Agent Improving Its Own Repo)

Once `v0.1` is running, this repository is added to `allowed_repos` as a managed project under **Self-Evolution Guardrails**:

1. **Never mutate live runtime:** All changes happen in an isolated `git worktree` on branch `paw/<job-id>-<slug>`.
2. **Protected kernel paths:** `crates/paw-policy/**`, `crates/paw-harness/**`, `deploy/**`, `.agents/**`, `.githooks/**`, and auth/approval modules are marked `protected` — the agent may draft proposals, but they are flagged `HIGH RISK` and never eligible for any relaxed auto-merge rules.
3. **Mandatory verification gate:** Every self-authored branch must pass:
   - `cargo fmt --check`
   - `cargo clippy --all-targets -- -D warnings`
   - `cargo test --workspace` (including policy-engine security invariant tests)
4. **Human-gated merge & safe rollout:**
   - Agent pushes the feature branch / opens a PR (after Tier 2 approval) with summary, test results, and risk audit.
   - Rollout script (`deploy/rollout.sh`) builds the new binary alongside the current binary (`pawd.new`), runs `pawd.new --self-check`, atomically swaps the symlink, restarts `systemd`, and automatically reverts to `pawd.prev` if healthcheck fails within 15 seconds.

---

## 8. Built-In Extension Seams for the Ultimate Vision

To ensure we never paint ourselves into a corner for Phases 4–6, `v0.1` establishes these exact seams upfront:

| Ultimate Feature | Seam Established in `v0.1` | Why No Rewrite Is Needed |
| :--- | :--- | :--- |
| **24/7 Core + Desktop Split** | `Node` registry + `ToolSpec.required_node` over RPC. | Run `pawd` on a homelab/VPS 24/7; your Hyprland PC connects as `node:desktop` when awake. |
| **Hyprland / AT-SPI2 / D-Bus** | `EventSource` + `Tool` traits. | Hyprland `socket2` is just another `EventSource`; window/focus/input actions are just `Tool`s hosted on `node:desktop`. |
| **PipeWire Screen & Audio** | Separate data-plane stream channel (shared memory / Unix socket FD passing) kept out of JSON-RPC. | Control plane stays clean JSON/protobuf; high-bandwidth video/audio frames never serialize through the event bus. |
| **Voice Loop (VAD/STT/TTS)** | `UiSurface` + Fast-Path Router. | Local VAD/STT emits `OwnerDirect` events; fast-path handles reflexes locally (<150ms); complex intents enter the Job Engine. |
| **Webcam + AR Virtual Canvas** | `UiSurface` overlay capability + `node:desktop` plugin. | `wgpu` + `wlr-layer-shell` renders job cards, approvals, and spatial annotations by subscribing to the same Job & Event streams as Telegram. |
| **Dedicated Android Companion App** | `UiSurface` contract + authenticated Gateway API (HTTP/WebSocket over Tailscale/WireGuard). | Mobile app gets live job streams, push alerts, voice input, and fluent approval UX using the exact same events as Telegram/CLI. |
| **Full Local LLM Transition** | `ModelProvider` & `AgentExecutor` capability profiles (`fast`, `reasoning`, `coding`, `embed`). | Swap CLI/API backends for local `llama.cpp` / `vLLM` endpoints per profile as local models/hardware improve. |

---

## 9. Deployment & Topology (Host-Agnostic)

`pawd` is packaged as a self-contained Linux binary + local SQLite database with zero hard dependency on where it runs. The exact same build and config deploy cleanly on:

1. **Main Linux PC** (`systemd --user` service) — simplest for initial development and testing.
2. **Homelab or Dedicated 24/7 Linux Server** (`systemd` service over Tailscale/WireGuard) — true always-on availability even when your desktop sleeps.
3. **Split Core + Desktop Node** — `pawd` runs 24/7 on your homelab/VPS while `paw-node` runs on your Hyprland PC and registers desktop-local tools/sensors whenever your PC is online.

---

## 10. Locked `v0.1` Decisions

| Decision | Choice | Extensibility Guarantee |
| :--- | :--- | :--- |
| **Project / Binary Names** | `paw` (CLI), `pawd` (daemon), `paw-node` (remote node) | Consistent across crates, systemd units, and state dirs. |
| **Initial Remote Chat Surface** | **Telegram Bot** (fastest phone setup via `@BotFather`, native inline buttons & editable progress cards) + local `paw` CLI | Multi-surface **Channel Hub** allows adding Matrix, Discord, Slack DM, Wayland HUD, and a **dedicated Android app** over the same `UiSurface` / Gateway API without core changes. |
| **Initial Brains / Executors** | **Antigravity CLI (`agy`)** + **Claude (`claude` CLI / monthly Claude credits)** | Unified profile router with fallback supports both CLI-backed executors and HTTP `ModelProvider`s (API or local `llama.cpp`/`vLLM`). |
| **24/7 Host Target** | **Host-agnostic Linux** (develop locally; deploy identically to main PC, homelab, or dedicated 24/7 server) | Single binary + SQLite + `paw-node` split seam. |

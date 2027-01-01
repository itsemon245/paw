# Implementation Checklist

Track progress top-to-bottom. Each section maps directly to [docs/ROADMAP.md](docs/ROADMAP.md) and [docs/SPEC.md](docs/SPEC.md).

---

## Phase 0: Decisions & Workspace Bootstrap

- [x] Choose final project name and rename local directory / binary names (`paw`, `pawd`)
- [x] Create GitHub repository and push initial docs (`https://github.com/itsemon245/paw`)
- [ ] Configure branch protection on `main`
- [x] Pick primary remote chat surface for `v0.1`: **Telegram Bot** (inside a multi-surface Channel Hub; future Matrix/Discord/Slack DM + dedicated Android app)
- [x] Pick initial LLM / executor backends for `v0.1`: **Antigravity CLI (`agy`)** + **Claude (`claude` CLI / Claude credits)** behind a pluggable profile router
- [x] Decide initial 24/7 host strategy: **Host-agnostic Linux** (develop locally; runs identically on main PC, homelab, or dedicated server)
- [x] Initialize Rust Cargo workspace (`Cargo.toml` + `crates/*` + `plugins/*` skeleton)
- [x] Add `config.example.toml` with strongly typed config loader (`serde` + `toml` + env secret resolution)
- [x] Set up structured logging (`tracing` + `tracing-subscriber`) and secret-redaction filter
- [x] Add local verification script / Makefile (`cargo fmt --check`, `cargo clippy`, `cargo test`)
- [x] Add agentic engineering guardrails & anti-drift harness (`AGENTS.md`, `.agents/rules/*`, tracked agent symlinks, `clippy.toml` shortcut bans, `paw-harness` architectural/suppression/drift checks, `.githooks/*`, `.gitleaks.toml`, `.github/workflows/ci.yml`)

---

## Phase 1 (`v0.1`): 24/7 Autonomous Core & Reference Plugins

### 1.1 Core Contracts, Policy Kernel & Persistence
- [x] **`paw-core`**: Define `Event`, `TrustLevel`, `Job`, `JobStatus`, `JobStep`, `ToolSpec`, `RiskTier`, `ApprovalRequest`, `ApprovalDecision`
- [x] **`paw-policy`**: Implement deterministic `PolicyEngine::authorize()`
  - [x] Risk-tier defaults (`Tier0` auto, `Tier1` auto+log, `Tier2` approval, `Tier3` deny/override)
  - [x] Taint rule: jobs touching `ExternalUntrusted` data can never auto-execute `Tier2`/`Tier3` tools
  - [x] Protected path guards (`crates/paw-policy/**`, `deploy/**`, `~/.ssh`, `.env*`, secret files)
  - [x] Single-use, time-bounded approval tokens bound to `(job_id, tool_name, args_hash)`
  - [x] Per-job & daily token/spend/step/wall-clock budget enforcement
  - [x] Secret redaction utility for logs, memory, and outbound chat messages
  - [x] Security invariant test suite proving prompt-injected / tainted jobs cannot bypass approval
- [x] **`paw-store`**: SQLite store (WAL mode + versioned migrations)
  - [x] Tables: `events`, `jobs`, `job_steps`, `approvals`, `memory_facts`, `seen_items`, `audit_log`
  - [x] FTS5 virtual table for fast keyword recall over memory & past jobs
  - [x] Crash-recovery query for interrupted `running` jobs on startup

### 1.2 Runtime, Brain Router & Multi-Surface Remote Control
- [x] **`paw-llm` & Executor Backends**: Implement unified `ModelProvider` + `AgentExecutor` profile router (`fast`, `balanced`, `reasoning`, `coding`) with rate-limit/quota fallback
  - [x] **Antigravity CLI (`agy`)** executor adapter (structured output, timeout, streamed logs)
  - [x] **Claude (`claude` CLI / Claude credits)** executor adapter (isolated cwd/worktree, timeout, streamed logs)
  - [x] OpenAI-compatible HTTP adapter (ready for direct APIs and local `llama.cpp` / `vLLM` / Ollama)
- [x] **`paw-runtime`**:
  - [x] Typed async Event Bus (`tokio::sync::broadcast` / bounded channels + persistence + dedupe)
  - [x] Cron scheduler emitting `SystemInternal` events
  - [x] Deterministic Fast-Path Router (filter/drop/direct-execute before waking any LLM)
  - [x] Durable Job Runner state machine (`queued → running → waiting_approval → completed/failed/cancelled`)
  - [x] Built-in ReAct / tool-calling loop + CLI executor orchestration with policy interception
- [x] **`paw-channels` (Multi-Surface Channel Hub)**:
  - [x] Define surface-agnostic `UiSurface` trait + `ChannelHub` supporting multiple simultaneous surfaces (fan-out + first-winner approval routing)
  - [x] Implement **Telegram Bot** adapter (phone-configurable via `@BotFather`, owner chat-ID allowlist, editable live progress cards, inline `[Approve]` / `[Reject]` buttons)
  - [x] Support commands: freeform prompt, `/jobs`, `/status <id>`, `/logs <id>`, `/cancel <id>`, `/steer <id> <msg>`, `/brief`
- [x] **`paw-cli` (`paw`) & `paw-daemon` (`pawd`)**:
  - [x] Local Unix socket control API between `paw` and `pawd`
  - [x] `pawd --self-check` health verification mode
  - [x] `paw status`, `jobs`, `logs`, `approve`, `reject`, `run`

### 1.3 Plugin Runtime & Reference Plugins
- [x] **`paw-plugins`**:
  - [x] Native Rust plugin trait + registry (decoupled from `paw-runtime`)
  - [x] Out-of-process **MCP client** (stdio + Unix socket transport) with declarative `config.toml` registration and per-tool risk-tier overrides
  - [x] Verify core compiles and runs with zero plugins enabled
- [x] **Plugin 1 — Personalized Briefing (`plugins/briefing`)**:
  - [x] Configurable RSS/Atom + GitHub/HN feed fetcher with SQLite deduplication (`seen_items`)
  - [x] Load personal interest profile (`memory/interests.md`) for ranking & filtering
  - [x] Cron schedule (morning/evening) + on-demand `/brief` command
- [x] **Plugin 2 — Slack Listener & Orchestrator (`plugins/slack`)**:
  - [x] Slack Socket Mode WebSocket listener emitting `ExternalUntrusted` events
  - [x] Deterministic pre-filter (mentions, DMs, watched channels/keywords, bot/noise suppression)
  - [x] Triage job: classify urgency, ping owner for urgent items, draft replies, or spawn isolated Tier 0/1 investigation jobs
  - [x] `slack.post_message` / `slack.reply_thread` gated at `Tier2ExternalEffect`
- [x] **Plugin 3 — Isolated Worktree Runner (`plugins/worktree-runner`)**:
  - [x] Repo allowlist validation (`allowed_repos` in config)
  - [x] Isolated `git worktree` creation under `<state_dir>/worktrees/<job_id>/` (never touching active workspace)
  - [x] Automated branch merge into staging + conflict detection (optional `ExternalCliExecutor` conflict resolution)
  - [x] Configurable per-repo test/build command execution with live progress streaming to chat
  - [x] Concise diff + test report + `Tier2` approval gate before `git push`
  - [x] Guaranteed worktree cleanup on completion, rejection, or timeout

### 1.4 Deployment & 24/7 Soak Test
- [x] Add `deploy/pawd.service` (`systemd` unit with restart policy & hardened environment)
- [x] Add `deploy/rollout.sh` (build → `--self-check` → atomic symlink swap → restart → auto-rollback on failed healthcheck)
- The 7-day trial moved to stage 2.4, so it runs on real work.

---

## Phase 2 (`v0.2`): Work Assistant — Current Priority

Work top to bottom. Do not start a stage before the previous exit check passes. See [docs/IMMEDIATE_GOAL.md](docs/IMMEDIATE_GOAL.md).

### 2.1 Memory
- [x] Make Markdown files the master copy of semantic facts, with SQLite as a rebuildable index
- [x] Record source, last-verified date and replaced values for each fact
- [x] Never recall replaced or removed facts
- [x] Pass relevant facts into jobs, filtered by project and trust, and record which ones were used
- [x] Keep company, client and personal projects apart with workspaces
- [x] Make the memory folder configurable, so it can be a private git repository
- [x] Add `paw memory eval` to score recall against a private case file
- [x] Stop keyword search missing facts over word endings and common words
- [x] Owner confirms 20 real cases; at least 18 recall the right fact
- [ ] Add a local embedding model if the confirmed cases show keyword search is not enough
- [ ] Commit memory changes to git after each nightly pass
- [ ] Flag facts not verified for 90 days and recheck them

### 2.2 Safety and Evidence
- [ ] Sandbox the `claude` and `agy` executors; allow only tools granted by `paw`
- [ ] Keep personal facts away from outside text that an owner job reads partway through
- [ ] Show the full action in approval cards (recipient, text, command, diff)
- [ ] Record real cost for every backend, so budgets work
- [ ] Evidence gate: claims carry sources, code verifies them, a second model checks support
- [ ] Extend the private cases to score answers as well as recall

### 2.3 Work Tools
- [ ] Read-only log reports over MCP, with sensitive values removed
- [ ] Read-only repository search over `allowed_repos`
- [ ] Search over past agent sessions
- [ ] Apply workspaces to repositories, chats, tickets and logins, not only to notes

### 2.4 Drafts and 7-Day Trial
- [ ] Answer questions as drafts in the owner's channel, with sources
- [ ] One "needs you" list for questions, approvals and failures
- [ ] Turn edited drafts into suggested memory changes
- [ ] Run for 7 days of real use; tune noise filters, budgets and prompts

### 2.5 Pull Request Loop
- [ ] Worktree fix, repository review skill, fix findings, open PR, fix CI; at most 3 rounds
- [ ] Turn PR review comments into suggested playbook changes

### 2.6 Always On
- [ ] Separate host, read-only accounts and API key, approved by the system owners

---

## Phase 3 (`v0.3`): Self-Hosting & Extensibility — Frozen

- [ ] Register this repository in `allowed_repos` with `protected` path rules enabled
- [ ] Complete first end-to-end self-improvement PR authored by the agent in an isolated worktree (passes `fmt` + `clippy` + `test`, merged by human)
- [x] Add vector indexing + hybrid FTS5/vector memory retrieval (SQLite `memory_embeddings` + RRF fusion + local/HTTP embeddings)
- [x] Add human-editable Markdown memory projections (`profile.md`, `interests.md`, `projects/*.md`, `people.md`)
- [x] Implement nightly memory consolidation job ("sleep pass")
- [x] Add `paw-node` remote node protocol (authenticated RPC over Tailscale/WireGuard) for 24/7 Core + Desktop split
- [ ] Expose authenticated `pawd` Gateway API (HTTP + WebSocket — **done**) and build **dedicated Android companion app** (pending local Android SDK/device)
- [x] Add additional chat channel adapters (`DiscordSurface` + `MatrixSurface`) plugged into `ChannelHub`
- [x] Connect 2+ additional personal workflow integrations via MCP plugins (`mcp-servers/homelab-health` + `mcp-servers/github-monitor`)

---

## Phase 4 (`v0.5`): Linux Desktop Nervous System & Voice — Frozen

- [ ] Build `node:desktop` daemon connecting to `pawd`
- [ ] Hyprland IPC (`socket2.sock`) `EventSource` + window/workspace inspection tools
- [ ] D-Bus & AT-SPI2 semantic desktop inspection tools
- [ ] PipeWire screen & audio stream pipeline (separate binary/DMA-BUF data plane)
- [ ] Controlled desktop actions (`hyprctl`, D-Bus, `uinput`/Wayland virtual input with policy guardrails)
- [ ] Wayland `wlr-layer-shell` overlay HUD v1 (live status, notifications, quick approval prompts)
- [ ] Local voice loop: Silero VAD + fast local STT + streaming TTS + <150ms fast-path reflexes

---

## Phase 5 (`v0.8`): Webcam Perception & AR Virtual Canvas — Frozen

- [ ] Webcam capture + local ONNX/MediaPipe hand, gaze, and presence pipeline
- [ ] GPU-accelerated `wgpu` + `wlr-layer-shell` click-through AR overlay canvas
- [ ] Camera-to-screen spatial calibration & jitter smoothing
- [ ] Multimodal grounding combining active desktop state + webcam visual context + voice

---

## Phase 6 (`v1.0`): Local-First Brain & Continuous Learning

- [ ] Move `fast`, `embed`, and vision-perception profiles to 100% local inference
- [ ] Build replay/eval benchmark suite from redacted historical jobs to benchmark local models
- [ ] Implement autonomous skill extraction (turning recurring multi-step jobs into deterministic tools/skills)
- [ ] Optional privacy-scrubbed local fine-tuning / LoRA pipeline when local hardware & models justify it

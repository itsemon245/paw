# Immediate Goal (v0.1): `paw` — 24/7 Autonomous Personal Workflow Agent

## Objective

Before building webcam tracking, AR overlays, or full GUI control, build the **always-on autonomous core** that solves an immediate daily need:

> A lightweight, 24/7 personal background agent deeply wired into your real workflow that monitors incoming signals, handles safe non-destructive tasks autonomously, orchestrates background work (including coding/testing tasks), streams live progress to you remotely over chat, and asks for quick 1-tap approval before taking external or risky actions.

Crucially, this `v0.1` is **not a throwaway prototype**. It is the exact Core Daemon (event bus, plugin runtime, durable job engine, policy guardrails, memory store, remote control plane) that all future desktop, voice, and AR capabilities will plug into.

---

## What v0.1 Must Do

### 1. Run Reliably 24/7 with Minimal Footprint
- Single lightweight Rust daemon managed by `systemd` (can run on your main Linux PC or an always-on Linux box / homelab, with clean remote node support).
- Event-driven + cron-scheduled wakeups so idle overhead is negligible and LLM API tokens are only spent when useful work is triggered.
- Durable SQLite state so crashes or restarts never lose running job context, pending approvals, or memory.

### 2. Remote Chat Control & Live Visibility
- Control the agent from your phone or desktop via a remote chat channel (e.g., Telegram or Matrix as the first channel adapter, extensible to others).
- Send ad-hoc instructions remotely (*"check if staging is green"*, *"summarize what happened in #eng while I was away"*, *"merge branch X into staging and run tests"*).
- Receive structured live progress updates per background job (`queued → running → waiting_approval → done/failed`).
- Approve, reject, or steer sensitive actions inline with a single tap/reply.

### 3. Extensible Integration Platform (Not Hardcoded Workflows)
The core must make adding a new integration (Slack, Email, GitHub/GitLab, Linear/Jira, Calendar, RSS, Homelab checks, local CLI tools, future Hyprland/Voice nodes) fast and uniform via a clean plugin/connector model (native Rust or out-of-process MCP / JSON-RPC).

To validate the core end-to-end, `v0.1` ships with **three initial reference integrations** representing three distinct workload shapes:

1. **Scheduled Intelligence — Personalized Briefings**
   - *Shape:* Cron trigger → multi-source fetch (RSS/news/GitHub/custom feeds) → personal-interest filtering & deduplication via memory → concise remote chat briefing.
   - *Autonomy:* Fully autonomous (read-only).
2. **Real-Time Event Triage — Slack Listener & Background Orchestrator**
   - *Shape:* Persistent event stream (Slack Socket Mode) → cheap deterministic pre-filter → LLM urgency/intent triage → either silent log, urgent summary ping, drafted reply, or spawning a safe background investigation job.
   - *Autonomy:* Read + triage + draft autonomously; sending public messages or taking external side effects requires approval.
3. **Autonomous Engineering — Isolated Worktree Runner**
   - *Shape:* Triggered via chat or triaged event → creates an isolated `git worktree` (never touching your active working copy) → merges target branch into staging (or delegates fixes to a coding-agent executor) → runs test suite / checks → posts diff summary & test results to chat → waits for approval before pushing/merging remotely.
   - *Autonomy:* Local worktree + test runs are autonomous; `git push`, remote merge, or deploy require 1-tap approval.

These three are simply the **first plug-ins** proving the scheduler, event-stream, and long-running job-executor paths. Any future workflow plugs into the exact same interfaces.

### 4. Bootstrap Self-Improvement ("Self-Hosting Milestone")
Once `v0.1` is stable:
- Register this repository itself as a managed workspace.
- Ask the agent remotely (or let it propose tasks) to add new integrations, fix bugs, write tests, and refine its own prompts/skills — strictly via isolated worktrees, full test gates, and human PR approval.

---

## Autonomy & Safety Model for v0.1

| Tier | Description | Examples | Default Policy |
| :--- | :--- | :--- | :--- |
| **Tier 0 — Read-Only** | Observes state; no mutations anywhere. | Read Slack, fetch RSS/news, `git status/diff`, search memory, read logs. | **Auto-allow** |
| **Tier 1 — Isolated Local Write** | Mutates only agent-owned state or throwaway sandboxes. | Write memory/notes, create isolated `git worktree`, run local tests, generate drafts. | **Auto-allow** (logged) |
| **Tier 2 — External / Shared Side Effect** | Visible to other people or shared systems. | Send Slack message, `git push`, merge to staging/main, open/comment on PR, trigger CI/deploy. | **Require 1-tap approval** |
| **Tier 3 — Destructive / Sensitive** | Irreversible, privileged, or touches secrets/protected kernel files. | `rm`, force-push, prod DB/server changes, editing `policy/` kernel code, reading secret vaults. | **Deny by default** (explicit override + confirmation) |

---

## Explicit Non-Goals for v0.1

To ship fast and keep the core rock-solid, `v0.1` intentionally defers:
- Hyprland / Wayland GUI control, AT-SPI2 scraping, and PipeWire screen capture *(Phase 3)*.
- Local voice pipeline (VAD/STT/TTS) *(Phase 3)*.
- Webcam perception and Wayland AR virtual canvas *(Phase 4)*.
- Training or fine-tuning custom local LLMs *(Phase 5 — though local OpenAI-compatible inference endpoints will already work via the provider trait)*.
- Multi-user / cloud SaaS hosting *(single-owner personal system only)*.

---

## Current Progress Snapshot

- **Done:** Phase 0 bootstrap + guardrails/CI, Milestone 1.1 (`paw-core`, `paw-policy`, `paw-store` SQLite WAL + FTS5 + crash recovery), Milestone 1.2 (`paw-llm` `agy`/`claude`/HTTP router, `paw-runtime` event bus/cron/job runner, `paw-channels` `ChannelHub`/Telegram, and `paw` ↔ `pawd` Unix IPC), Milestone 1.3 (`paw-plugins` native + out-of-process MCP stdio/Unix-socket host, the three decoupled reference plugins `briefing`, `slack`, and `worktree-runner`, plus live Telegram polling, command dispatch, and persisted approval resumption in `pawd`), and Milestone 1.4 ops automation (`deploy/pawd.service`, `deploy/rollout.sh` atomic swap + auto-rollback, `sd_notify`/watchdog, and backoff hardening).
- **Up Next:** 7-day real-world soak test on a live Linux host, and Phase 2 (`v0.2`) memory, Gateway API, `paw-node`, and channel/MCP expansion. See [CHECKLIST.md](../CHECKLIST.md) for exact item tracking.

## Definition of Done for v0.1

`v0.1` is complete when all of the following work smoothly in daily real life for at least one full week:

1. Daemon runs continuously under `systemd` with clean restarts and zero lost job state.
2. Remote chat lets you kick off jobs, inspect live status, cancel jobs, and approve/reject Tier 2 actions from your phone.
3. All three reference integrations run as decoupled plugins (removing or adding one requires zero changes to core engine code).
4. Policy engine provably blocks Tier 2/3 actions without an approval token — including when triggered by untrusted external Slack input.
5. The agent successfully executes at least one real self-improvement task on this repository in an isolated worktree, passes `cargo test`, and awaits your approval to push.

# Project Roadmap

This roadmap sequences the project so every milestone delivers real daily utility while progressively unlocking the [Ultimate Vision](VISION.md).

---

## Phase 0 — Decisions & Workspace Bootstrap *(Done)*
**Goal:** Lock core choices and lay down a clean, testable Rust Cargo workspace with anti-drift guardrails.

- Finalized project name (`paw` / `pawd`), GitHub remote, primary chat surface (Telegram inside multi-surface `ChannelHub`), initial backends (`agy` + `claude` + OpenAI-compat HTTP), and host-agnostic Linux deployment.
- Initialized Rust Cargo workspace (`edition = "2024"`), strict Clippy shortcut bans, `AGENTS.md` + `.agents/rules/`, `paw-harness` architectural/drift suite, `.githooks/`, `.gitleaks.toml`, and GitHub Actions CI.

**Exit criteria:** Met (`make verify` passes cleanly with 0 warnings).

---

## Phase 1 (`v0.1`) — 24/7 Autonomous Core & Reference Plugins *(Code Done; 7-Day Trial Moved to Stage 2.4)*
**Goal:** Ship a lightweight, always-on personal helper agent running 24/7 with remote control, hard guardrails, and a modular plugin architecture.

### Milestone 1.1 — Kernel, Store & Policy Engine *(Done)*
- `paw-core` domain contracts (`Event`, `Job`, `JobStep`, `ToolSpec`, `RiskTier`, `TrustLevel`, `ApprovalGrant`, canonical SHA-256 argument hashing, IPC types, `Redactor`).
- `paw-policy` security kernel: risk-tier enforcement, `ExternalUntrusted` taint rules, normalized protected-path & secret-file guards, budget limits, bound single-use approval verification, and invariant tests.
- `paw-store` bundled SQLite WAL persistence with versioned migrations, FTS5 memory search, atomic single-use approval consumption, secret redaction, and crash recovery.

### Milestone 1.2 — Runtime, Brain Router & Multi-Surface Remote Control *(Done)*
- `paw-llm` `BrainRouter` supporting **Antigravity CLI (`agy`)**, **Claude (`claude` CLI / Claude credits)**, and OpenAI-compatible HTTP endpoints behind `fast` / `balanced` / `reasoning` / `coding` profiles with rate-limit/quota fallback.
- `paw-runtime` persisted/deduped `EventBus`, 5-field `CronScheduler`, deterministic `FastPathRouter`, and policy-gated `JobRunner` tool loop.
- `paw-channels` surface-agnostic `ChannelHub` + **Telegram Bot** adapter (owner chat-ID allowlist, editable live job cards, inline `[Approve]` / `[Reject]` buttons, command parser) + `0600` Unix socket IPC (`paw` ↔ `pawd`).

### Milestone 1.3 — Plugin Runtime & Three Reference Plugins *(Done)*
- `paw-plugins` native registry + out-of-process **MCP (stdio / Unix socket)** plugin host so new integrations can be added in any language without touching core.
- Reference Plugin A: **Personalized Briefing** (cron + RSS/feeds + memory-based filtering).
- Reference Plugin B: **Slack Triage & Background Orchestrator** (Socket Mode listener + fast filter + urgency triage + draft/investigate + approval-gated replies).
- Reference Plugin C: **Isolated Worktree Runner** (`git worktree` isolation + merge-to-staging + test runner + diff report + approval-gated push + optional CLI coding-agent delegation).

### Milestone 1.4 — 24/7 Operations & Hardening *(Done)*
- Hardened `systemd` service unit (`deploy/pawd.service`), native `sd_notify` / watchdog heartbeats + `SIGTERM` shutdown, capped exponential backoff, and safe atomic rollout/rollback script (`deploy/rollout.sh`).
- The 7-day soak test now runs as stage 2.4, on real work instead of an idle daemon.

**Exit criteria:** Met for code. Daily use is proven in [stage 2.4](#stage-24--drafts-and-7-day-trial).

---

## Phase 2 (`v0.2`) — Work Assistant *(Current Priority)*
**Goal:** Use `paw` every working day to answer questions with evidence and open small reviewed pull requests. Scope and design rules are in the [Immediate Goal](IMMEDIATE_GOAL.md). Stages run in order.

### Stage 2.1 — Memory
- Markdown files are the master copy of semantic facts; SQLite is a rebuildable index.
- Facts carry a source, a last-verified date and their replaced values. Replaced and removed facts are never recalled.
- Jobs receive the few facts relevant to their prompt, filtered by project and by trust.
- Workspaces keep company, client and personal project facts apart.
- `paw memory eval` scores recall against a private case file.

**Exit criteria:** The right fact is recalled in at least 18 of 20 owner-confirmed cases.

### Stage 2.2 — Safety and Evidence
- Run the `claude` and `agy` executors in a sandbox with only the tools `paw` grants.
- Approval cards show exactly what will be sent or run.
- Evidence gate: claims need sources, code checks the sources, a second model checks support.

**Exit criteria:** No unsupported claim passes across the test cases. Employer data may be used only after this.

### Stage 2.3 — Work Tools
- Read-only tools over MCP: rule-based log reports, repository search, past-session search.
- Sensitive values are removed before results reach a model.

**Exit criteria:** The test cases can be answered without manual lookups.

### Stage 2.4 — Drafts and 7-Day Trial
- Questions are answered as drafts for the owner; nothing is sent without approval.
- The difference between a draft and what the owner sent becomes a suggested memory change.
- This is also the 7-day trial carried over from `v0.1`.

**Exit criteria:** Seven days without lost jobs, and 20 drafts of one type sent unedited. If it cannot run reliably, move the memory and tools to an existing agent product.

### Stage 2.5 — Pull Request Loop
- Isolated worktree, fix, the repository's review skill, fix findings, open PR, fix CI. At most 3 rounds, then ask.
- Never merges or deploys.

**Exit criteria:** Reviewers rarely find real problems.

### Stage 2.6 — Always On
- Dedicated host, separate read-only accounts and its own API key.

**Exit criteria:** Approved by whoever owns the systems it reads.

---

## Phase 3 (`v0.3`) — Self-Hosting & Ecosystem Expansion *(Frozen Until Phase 2 Is in Daily Use)*
**Goal:** Put the agent to work on its own codebase and widen its integrations.

Already built, and kept working without new features: hybrid search, nightly consolidation, the Gateway API, `paw-node`, the Discord and Matrix adapters, and two reference MCP servers.

- **Self-hosting:** Register this repository as a managed workspace; enforce protected kernel paths; let the agent propose fixes through worktree PRs and CI gates.
- **Workflow expansion:** Email, calendar, issue trackers and more chat channels, as MCP plugins.
- **Android companion app:** Approvals, job dashboards and voice over the Gateway API.

**Exit criteria:** The agent routinely ships small reviewed PRs to its own repo and connects to new integrations without core changes.

---

## Phase 4 (`v0.5`) — Linux Desktop Nervous System & Real-Time Voice *(Frozen)*
**Goal:** Bridge the always-on brain into your live Linux/Hyprland desktop with sub-second responsiveness.

- **Desktop Node (`node:desktop`):**
  - Hyprland IPC (`socket2.sock`) `EventSource` for real-time window/workspace/focus context.
  - D-Bus & AT-SPI2 semantic UI inspection tools.
  - PipeWire screen capture (on-demand frame + change detection via DMA-BUF/shared memory).
  - Controlled input actions (`hyprctl` dispatchers, D-Bus actions, `uinput` / Wayland virtual input with strict guardrails).
- **Wayland Overlay HUD (v1):** Transparent `wlr-layer-shell` status & approval overlay so confirmations, live job progress, and agent focus indicators appear natively on your monitor without switching windows.
- **Local Voice Loop:** Always-on Silero VAD + fast local STT (`whisper.cpp` / Parakeet / Moonshine) + streaming TTS with barge-in; fast-path router executes common desktop reflexes locally in <150ms.

**Exit criteria:** You can talk to your PC, see instant overlay feedback, and have the agent understand your current screen/window context with negligible overhead.

---

## Phase 5 (`v0.8`) — Webcam Perception & Augmented Reality Virtual Canvas *(Frozen)*
**Goal:** Turn your webcam and monitor into a shared, low-latency interactive visual canvas.

- **Webcam CV Pipeline:** Local ONNX/MediaPipe pipeline for presence detection, hand/pointing gestures, gaze estimation, and physical-object/whiteboard capture.
- **GPU AR Canvas (`wgpu` + `wlr-layer-shell`):** Full-screen click-through transparent GPU layer rendering spatial annotations, UI element callouts, floating context cards, and gesture-driven controls at native refresh rate.
- **Multimodal Grounding:** Combine screen state + webcam visual input + voice ("explain what I'm pointing at", "pin this reference beside my editor").

**Exit criteria:** Stable 60fps click-through AR overlay driven by real-time agent events and webcam/voice cues without interfering with normal tiled desktop workflows.

---

## Phase 6 (`v1.0`) — Local-First Brain & Continuous Personalization
**Goal:** Transition from cloud frontier dependence to fully local intelligence as hardware and models mature.

- Route `fast`, `embed`, and vision-perception profiles 100% locally (`llama.cpp` / `vLLM` / ONNX).
- Add offline benchmark suite from anonymized/redacted historical jobs to evaluate local open-weight models against frontier baselines before promoting them.
- Optional LoRA / preference-tuning pipeline over curated personal interaction traces (strictly opt-in, privacy-scrubbed).
- Autonomous skill synthesis: agent extracts repeated multi-step runs into deterministic skills/tools to cut latency and token use over time.

**Exit criteria:** Full daily operation works offline/locally on your own hardware with optional frontier fallback only when explicitly desired.

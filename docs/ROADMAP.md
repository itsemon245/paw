# Project Roadmap

This roadmap sequences the project so every milestone delivers real daily utility while progressively unlocking the [Ultimate Vision](VISION.md).

---

## Phase 0 — Decisions & Workspace Bootstrap *(Done)*
**Goal:** Lock core choices and lay down a clean, testable Rust Cargo workspace with anti-drift guardrails.

- Finalized project name (`paw` / `pawd`), GitHub remote, primary chat surface (Telegram inside multi-surface `ChannelHub`), initial backends (`agy` + `claude` + OpenAI-compat HTTP), and host-agnostic Linux deployment.
- Initialized Rust Cargo workspace (`edition = "2024"`), strict Clippy shortcut bans, `AGENTS.md` + `.agents/rules/`, `paw-harness` architectural/drift suite, `.githooks/`, `.gitleaks.toml`, and GitHub Actions CI.

**Exit criteria:** Met (`make verify` passes cleanly with 0 warnings).

---

## Phase 1 (`v0.1`) — 24/7 Autonomous Core & Reference Plugins *(In Progress — M1.1–M1.3 Done, M1.4 Next)*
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

### Milestone 1.4 — 24/7 Operations & Hardening *(In Progress — Service & Rollout Done; 7-Day Soak Pending Local Host)*
- Hardened `systemd` service unit (`deploy/pawd.service`), native `sd_notify` / watchdog heartbeats + `SIGTERM` shutdown, capped exponential backoff, and safe atomic rollout/rollback script (`deploy/rollout.sh`).
- Remaining on local 24/7 host: 7-day soak test tuning noise filters, budgets, and prompt templates.

**Exit criteria:** All criteria in [docs/IMMEDIATE_GOAL.md](IMMEDIATE_GOAL.md#definition-of-done-for-v01) pass in daily use.

---

## Phase 2 (`v0.2`) — Self-Hosting, Second-Brain Memory & Ecosystem Expansion
**Goal:** Put the agent to work improving its own codebase and deepen memory + integrations.

- **Self-Hosting Milestone:** Register this repository as a managed workspace; enforce protected kernel paths (`paw-policy/`, `deploy/`); let the agent implement new plugins and fixes via worktree PRs + CI gates.
- **Hybrid Memory Upgrade:** Add `sqlite-vec` embeddings + FTS5 hybrid search, human-editable Markdown projections (`profile.md`, `interests.md`, `projects/*.md`), and nightly background memory consolidation ("sleep pass").
- **Workflow Expansion (via MCP / plugins):** Add additional personal integrations as needed (GitHub/GitLab PRs & CI, Email/Calendar, Linear/Jira, Homelab health checks, custom CLI tools) and additional chat channels (Matrix, Discord, Slack DM).
- **Gateway API & Dedicated Android Companion App (v1):** Expose an authenticated HTTP + WebSocket Gateway API on `pawd` (over Tailscale/WireGuard) and build a dedicated Android client for richer ergonomics — push notifications, 1-tap/biometric approvals, live job dashboards, and mobile voice control.
- **Split-Node Protocol (`paw-node`):** Add authenticated remote node registration (over Tailscale/WireGuard) so `pawd` can run 24/7 on an always-on host (homelab/VPS) while dispatching desktop-local tools to your Linux PC when online.

**Exit criteria:** The agent routinely ships small reviewed PRs to its own repo and connects smoothly to additional integrations via config/MCP without core changes.

---

## Phase 3 (`v0.5`) — Linux Desktop Nervous System & Real-Time Voice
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

## Phase 4 (`v0.8`) — Webcam Perception & Augmented Reality Virtual Canvas
**Goal:** Turn your webcam and monitor into a shared, low-latency interactive visual canvas.

- **Webcam CV Pipeline:** Local ONNX/MediaPipe pipeline for presence detection, hand/pointing gestures, gaze estimation, and physical-object/whiteboard capture.
- **GPU AR Canvas (`wgpu` + `wlr-layer-shell`):** Full-screen click-through transparent GPU layer rendering spatial annotations, UI element callouts, floating context cards, and gesture-driven controls at native refresh rate.
- **Multimodal Grounding:** Combine screen state + webcam visual input + voice ("explain what I'm pointing at", "pin this reference beside my editor").

**Exit criteria:** Stable 60fps click-through AR overlay driven by real-time agent events and webcam/voice cues without interfering with normal tiled desktop workflows.

---

## Phase 5 (`v1.0`) — Local-First Brain & Continuous Personalization
**Goal:** Transition from cloud frontier dependence to fully local intelligence as hardware and models mature.

- Route `fast`, `embed`, and vision-perception profiles 100% locally (`llama.cpp` / `vLLM` / ONNX).
- Add offline benchmark suite from anonymized/redacted historical jobs to evaluate local open-weight models against frontier baselines before promoting them.
- Optional LoRA / preference-tuning pipeline over curated personal interaction traces (strictly opt-in, privacy-scrubbed).
- Autonomous skill synthesis: agent extracts repeated multi-step runs into deterministic skills/tools to cut latency and token use over time.

**Exit criteria:** Full daily operation works offline/locally on your own hardware with optional frontier fallback only when explicitly desired.

# paw

A local-first, Linux-native personal AI daemon (`pawd`) and CLI (`paw`) designed to evolve in two stages:

1. **Immediate Goal (`v0.1`):** A lightweight, 24/7 autonomous workflow agent that monitors your ecosystem, takes safe non-destructive actions in the background, runs isolated coding/testing tasks, and reports progress + asks for 1-tap approvals over remote chat.
2. **Ultimate Goal (`v1.0+`):** A real-time, low-latency second brain deeply integrated into your Linux desktop (Wayland/Hyprland, PipeWire, voice, webcam perception, and an AR overlay canvas) that continuously learns and eventually runs fully locally.

Once the core runtime and guardrails are live, `paw` itself will be used to help develop, test, and extend this repository through isolated worktrees and PR review.

## Quickstart

**Option 1 — Prebuilt Linux binaries (fastest, SHA-256 verified):**
```bash
curl -fsSL --proto '=https' --tlsv1.2 https://raw.githubusercontent.com/itsemon245/paw/main/install.sh | sh
paw init              # guided setup: detects agy/claude, generates 0600 tokens, writes ~/.config/paw/
paw start             # starts pawd in the background (or via systemd --user if enabled)
paw doctor            # single-command health check (config, brains, daemon IPC, gateway, storage)
```

**Option 2 — Build from source:**
```bash
make install          # builds & installs `paw`, `pawd`, `paw-node` into ~/.local/bin
paw init && paw start && paw doctor
```

## Current Status

| Phase / Milestone | Status | Summary |
| :--- | :--- | :--- |
| **Phase 0 — Bootstrap & Guardrails** | Done | Rust workspace (`edition = "2024"`), strict Clippy/shortcut bans, `AGENTS.md` + `.agents/rules/`, `paw-harness` drift checks, git hooks, and GitHub Actions CI. |
| **Phase 1 (`v0.1`) — 24/7 Core & Plugins** | Code Done | `paw-core`, protected `paw-policy`, `paw-store` (SQLite WAL/FTS5), `paw-llm` (`agy`/`claude`/HTTP), `paw-runtime`, `paw-plugins` (native + MCP), `briefing`/`slack`/`worktree-runner`, `deploy/pawd.service`, `deploy/rollout.sh`. Ready for 7-day live soak test. |
| **Phase 2 (`v0.2`) — Memory, Gateway, Nodes & MCP** | Backend Done | Hybrid FTS5+vector memory, Markdown projections, nightly sleep pass, authenticated HTTP+WS Gateway API, `paw-node` RPC, Discord/Matrix adapters, and `homelab-health`/`github-monitor` MCP servers. Remaining: Android companion app + live self-hosting PR. |
| **Phases 3–5 (`v0.5`–`v1.0`) — Desktop, Voice, AR, Local ML** | Planned | Hyprland/Wayland/AT-SPI2/PipeWire, local VAD/STT/TTS, webcam/AR `wgpu` overlay, and local GPU inference. |

### Developer Verification

```bash
make install-hooks
make verify
```

## Documentation Index

| Document | Purpose |
| :--- | :--- |
| [AGENTS.md](AGENTS.md) | Routing map, locked decisions, workspace boundaries, and agent rules (`.agents/rules/`). |
| [docs/VISION.md](docs/VISION.md) | The ultimate long-term ambition, design philosophy, and target capabilities. |
| [docs/IMMEDIATE_GOAL.md](docs/IMMEDIATE_GOAL.md) | Scope, workflows, guardrails, and success criteria for the immediate `v0.1` 24/7 agent. |
| [docs/SPEC.md](docs/SPEC.md) | Technical architecture and implementation spec — built for `v0.1` with clean extension seams for the ultimate vision. |
| [docs/ROADMAP.md](docs/ROADMAP.md) | Phased execution plan from `v0.1` daemon through self-hosting, desktop integration, AR, and local LLMs. |
| [docs/security/README.md](docs/security/README.md) | Security advisory ledger and audit history. |
| [CHECKLIST.md](CHECKLIST.md) | Actionable, ordered implementation checklist to track progress. |

## Core Design Principles

- **Core is tiny; everything else is a plugin.** Triggers, chat channels, external integrations, model providers, and desktop nodes all plug into one small Rust core over stable contracts (in-process traits or out-of-process MCP / JSON-RPC).
- **Guardrails live in code, not prompts.** Every tool declares a risk tier enforced deterministically by a policy engine before execution.
- **Event-driven, not polling-heavy.** Cheap local watchers run 24/7; LLMs wake only when needed.
- **Model-agnostic from day one.** Start with frontier models and existing coding agents; swap in local models (`llama.cpp`, `vLLM`, ONNX) without rewriting workflows.
- **Safe self-evolution.** The agent can build new plugins, synthesize skills, and open tested PRs against its own repo — never silently mutating its running binary or security kernel.

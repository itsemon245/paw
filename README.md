# paw

A local-first, Linux-native personal AI daemon (`pawd`) and CLI (`paw`) designed to evolve in two stages:

1. **Immediate Goal (`v0.1`):** A lightweight, 24/7 autonomous workflow agent that monitors your ecosystem, takes safe non-destructive actions in the background, runs isolated coding/testing tasks, and reports progress + asks for 1-tap approvals over remote chat.
2. **Ultimate Goal (`v1.0+`):** A real-time, low-latency second brain deeply integrated into your Linux desktop (Wayland/Hyprland, PipeWire, voice, webcam perception, and an AR overlay canvas) that continuously learns and eventually runs fully locally.

Once the core runtime and guardrails are live, `paw` itself will be used to help develop, test, and extend this repository through isolated worktrees and PR review.

## Current Status

| Phase / Milestone | Status | Summary |
| :--- | :--- | :--- |
| **Phase 0 — Bootstrap & Guardrails** | Done | Rust workspace (`edition = "2024"`), strict Clippy/shortcut bans, `AGENTS.md` + `.agents/rules/`, `paw-harness` drift checks, git hooks, and GitHub Actions CI. |
| **Milestone 1.1 — Core, Policy & Store** | Done | Domain contracts, canonical SHA-256 arg hashing, protected `paw-policy` security kernel, bundled SQLite WAL store with FTS5 memory & crash recovery. |
| **Milestone 1.2 — Brains, Runtime, Channels & IPC** | Done | `paw-llm` (`agy` + `claude` + OpenAI-compat router with fallback), `paw-runtime` (EventBus, Cron, FastPathRouter, policy-gated `JobRunner`), `paw-channels` (`ChannelHub` + Telegram Bot), and `0600` Unix socket IPC (`paw` ↔ `pawd`). |
| **Milestone 1.3 — Plugins & Reference Connectors** | Next | Native + out-of-process MCP `PluginHost`, plus `briefing`, `slack`, and `worktree-runner` plugins. |
| **Milestone 1.4 — 24/7 Ops & Soak Test** | Planned | `systemd` unit, atomic rollout/rollback script, and 7-day real-world soak. |

### Quick Verify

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

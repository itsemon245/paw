# paw Documentation

`paw` is a local-first, Linux-native 24/7 personal autonomous AI daemon (`pawd`), CLI (`paw`), and remote capability node (`paw-node`) built in Rust.

It pairs a small, hard-enforced security kernel (`paw-policy`) with pluggable chat surfaces (Telegram, Discord, Matrix, HTTP+WS Gateway), multi-backend brain routing (`agy`, `claude`, and OpenAI-compatible HTTP endpoints), durable SQLite + Markdown hybrid memory, and isolated native + polyglot MCP plugins.

## Start Here

- **[Setup & Onboarding](guides/SETUP_AND_ONBOARDING.md)** — Install `paw`, run guided `paw init` (including automatic Telegram `owner_chat_id` discovery), configure brains and surfaces, and set up `systemd --user`.
- **[Plugins & MCP Servers](guides/PLUGINS_AND_MCP.md)** — Enable `briefing`, `slack`, `worktree-runner`, and out-of-process Python/polyglot MCP servers (`homelab-health`, `github-monitor`).
- **[Memory & Workflows](guides/MEMORY_AND_WORKFLOWS.md)** — Background jobs, slash commands, cron schedules, hybrid FTS5 + vector memory search, and human-editable Markdown projections.
- **[Security & Approvals](guides/SECURITY_AND_APPROVALS.md)** — Risk Tiers 0–3, external taint propagation, single-use bound approvals, daily budgets, protected paths, and secret redaction.

## Architecture & Roadmap

- **[Vision](VISION.md)** — Long-term system direction from 24/7 autonomous daemon to desktop/voice/AR companion.
- **[v0.1 Immediate Goal](IMMEDIATE_GOAL.md)** — Scope, autonomy tiers, and Definition of Done.
- **[Technical Specification](SPEC.md)** — Microkernel crate boundaries, traits, and extension seams.
- **[Roadmap](ROADMAP.md)** — Phased execution milestones.
- **[Security Ledger](security/README.md)** — Security advisories and audit log.

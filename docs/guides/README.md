# `paw` Guides

Practical guides for installing, configuring, operating, and extending `paw` (`pawd`, `paw`, and `paw-node`).

## Guide Index

| Guide | What You Will Learn |
| :--- | :--- |
| [Setup & Onboarding](SETUP_AND_ONBOARDING.md) | Install `paw` via `install.sh` or `make install`, run guided `paw init` (including automatic Telegram `owner_chat_id` detection), manually configure Telegram/Discord/Matrix/Gateway/brains, and run 24/7 under `systemd --user` with `deploy/rollout.sh`. |
| [Plugins & MCP Servers](PLUGINS_AND_MCP.md) | Enable and configure built-in plugins (`briefing`, `slack`, `worktree-runner`) and out-of-process MCP servers (`homelab-health`, `github-monitor`), understand how CLI brains invoke tools via `paw-tool-call`, and add integrations after initial setup. |
| [Memory & Workflows](MEMORY_AND_WORKFLOWS.md) | Run and inspect background jobs via CLI and chat slash commands, schedule recurring tasks with cron, search and consolidate hybrid FTS5 + vector memory, and edit Markdown projections in `~/.local/share/paw/memory/`. |
| [Security & Approvals](SECURITY_AND_APPROVALS.md) | Understand Risk Tiers 0–3, external taint propagation, single-use bound approval tokens (Telegram inline buttons and CLI), daily spend/step budgets, protected paths, and secret redaction. |

## Recommended Path

1. Start with **[Setup & Onboarding](SETUP_AND_ONBOARDING.md)** to get `pawd` running and verified with `paw doctor`.
2. Read **[Security & Approvals](SECURITY_AND_APPROVALS.md)** before enabling external plugins or repositories so you know how Tier 2 approvals and protected paths work.
3. Enable integrations using **[Plugins & MCP Servers](PLUGINS_AND_MCP.md)**.
4. Tune daily workflows and personal memory with **[Memory & Workflows](MEMORY_AND_WORKFLOWS.md)**.

## Reference Documents

- [`config.example.toml`](../../config.example.toml) — Complete annotated configuration template.
- [`deploy/README.md`](../../deploy/README.md) — Production `systemd --user` unit and 7-day soak checklist.
- [`docs/SPEC.md`](../SPEC.md) — Microkernel architecture and extension contracts.
- [`docs/IMMEDIATE_GOAL.md`](../IMMEDIATE_GOAL.md) — `v0.1` scope and autonomy model.

# AGENTS.md

Routing map and non-negotiable engineering rules for anyone — human or AI agent — working in `paw`. Read this before changing any file.

`paw` is a local-first, Linux-native personal AI daemon (`pawd`) and CLI (`paw`). `v0.1` built the core with hard code-enforced guardrails, multi-surface remote control, and pluggable connectors. `v0.2`, the current priority, turns it into a work assistant; later phases extend the same core into a real-time Hyprland/Wayland desktop, voice, and AR companion.

## Canonical Docs

- [README.md](README.md) — Overview and document index
- [docs/VISION.md](docs/VISION.md) — Ultimate long-term system vision
- [docs/IMMEDIATE_GOAL.md](docs/IMMEDIATE_GOAL.md) — `v0.2` work assistant: scope, stages, frozen areas, and Definition of Done
- [docs/SPEC.md](docs/SPEC.md) — Microkernel architecture, contracts, and extension seams
- [docs/ROADMAP.md](docs/ROADMAP.md) — Phased execution plan (`Phase 0` through `v1.0`)
- [CHECKLIST.md](CHECKLIST.md) — Ordered implementation backlog
- [docs/security/README.md](docs/security/README.md) — Security advisories and audit ledger

## Locked Decisions

Do not silently reverse or bypass these without explicit owner approval:

- **Core language & toolchain:** Rust (`edition = "2024"`, `unsafe_code = "forbid"`, strict `clippy::pedantic` + shortcut bans in `Cargo.toml` and `clippy.toml`). Polyglot extensions attach out-of-process over MCP / JSON-RPC.
- **Interaction surfaces:** Surface-agnostic `ChannelHub` (`UiSurface`). **Telegram Bot** + local `paw` CLI first; Matrix/Discord/Slack DM, a dedicated Android app (via Gateway API), and a Wayland HUD plug into the same contract later.
- **Brains / executors:** Unified profile router (`fast`, `balanced`, `reasoning`, `coding`) with fallback. Initial `v0.1` backends are **Antigravity CLI (`agy`)** and **Claude (`claude` CLI / monthly credits)** alongside OpenAI-compatible HTTP endpoints (for APIs and future local `llama.cpp`/`vLLM`).
- **Host topology:** Host-agnostic single Linux binary + local SQLite DB (runs identically on main PC, homelab, or dedicated 24/7 server), with `paw-node` for future Core + Desktop split.
- **Work assistant first:** Follow the stages in [docs/IMMEDIATE_GOAL.md](docs/IMMEDIATE_GOAL.md) in order. Frozen areas get fixes only, no new features.
- **Memory files are the master copy:** Semantic facts are written to Markdown first; SQLite is a rebuildable index. This repository is public, so never commit real memory files or test cases.
- **Own the harness, rent the agent:** Invest in memory, permissions, approvals and evidence checks, not in `paw`'s own reasoning loop.
- **Single source of agent rules:** Edit only `AGENTS.md` and `.agents/`. `CLAUDE.md`, `GEMINI.md`, `.claude`, and `.gemini` are tracked symlinks checked by `make rules`.

## Workspace Map

### Core Crates (`crates/`)

| Crate | Role | Dependency Rule |
| :--- | :--- | :--- |
| `paw-core` | Domain types, config loader, secret redaction | Bottom of workspace DAG (no `paw-*` deps) |
| `paw-policy` | **[PROTECTED]** Risk tiers, taint rules, approval tokens, budgets | Depends only on `paw-core` |
| `paw-store` | Durable SQLite persistence (WAL, FTS5, migrations), memory files and recall | Core storage layer |
| `paw-llm` | `ModelProvider` + CLI executor (`agy`, `claude`) router | Core brain layer |
| `paw-plugins` | Native plugin registry + out-of-process MCP client host | Core plugin host |
| `paw-runtime` | Event bus, cron scheduler, fast-path router, job state machine | Orchestration core |
| `paw-channels` | `UiSurface` trait, `ChannelHub`, Telegram/Discord/Matrix adapters | Interaction surface layer |
| `paw-daemon` | `pawd` binary, redacted logging, Gateway API, `--self-check` | Never hard-depends on `plugins/*` |
| `paw-cli` | `paw` CLI control surface | Only crate permitted to print to stdout |
| `paw-node` | `paw-node` remote capability node client (24/7 Core + Desktop split) | Depends only on `paw-core` |
| `paw-harness` | **[PROTECTED]** Architectural fitness, suppression lockdown, drift checks | Test-only verification crate |

### Decoupled Reference Plugins (`plugins/`)

Every crate under `plugins/` may depend **only on `paw-core`** among workspace crates — never on `paw-runtime`, `paw-policy`, `paw-daemon`, or sibling plugins:

- `briefing` — Scheduled personalized briefings (RSS/news/feeds)
- `slack` — Slack Socket Mode listener, triage, and approval-gated replies
- `worktree-runner` — Isolated `git worktree` staging merges, test execution, and diff reports

## Verification Commands

Run `make verify` before finishing any change. Do not report work done if any gate fails.

| Command | What it enforces |
| :--- | :--- |
| `make verify` | Full gate: `fmt`, `clippy`, `rules`, `test`, `self-check` |
| `make fmt` | `cargo fmt --all -- --check` |
| `make clippy` | `cargo clippy --workspace --all-targets -- -D warnings` (pedantic + no `unwrap`/`expect`/`panic`/`todo`) |
| `make rules` | `cargo test -p paw-harness` (crate boundaries, suppression lockdown, comment hygiene, docs/agent drift) |
| `make test` | `cargo test --workspace` |
| `make self-check` | `pawd --config config.example.toml --self-check` |
| `make install-hooks` | Configures git to use tracked `.githooks/` (`pre-commit` + `commit-msg`) |

## Engineering Rules (`.agents/rules/`)

Read the relevant rule before editing code in its scope:

- [01-simplicity-and-maintainability.md](.agents/rules/01-simplicity-and-maintainability.md) — Keep changes small, clear, and shortcut-free; comment hygiene.
- [02-architecture-and-boundaries.md](.agents/rules/02-architecture-and-boundaries.md) — Microkernel crate boundaries, plugin isolation, and polyglot MCP rules.
- [03-rust-engineering-and-safety.md](.agents/rules/03-rust-engineering-and-safety.md) — Error handling, zero `unsafe`, banned shortcuts, suppression lockdown.
- [04-logging-and-secrets.md](.agents/rules/04-logging-and-secrets.md) — Structured `tracing` fields, secret redaction, never log tokens/payloads.
- [05-testing-and-verification.md](.agents/rules/05-testing-and-verification.md) — Deterministic tests, regression tests, strict assertions, no weakened tests.
- [06-security-and-self-evolution.md](.agents/rules/06-security-and-self-evolution.md) — Policy kernel invariants, protected paths, and security advisories.
- [07-tdd-red-green-refactor.md](.agents/rules/07-tdd-red-green-refactor.md) — Mandatory red-green-refactor TDD before implementing features, bug fixes, or regression fixes.

## Agent Skills (`.agents/skills/`)

- [review/SKILL.md](.agents/skills/review/SKILL.md) — `/review`: independent pre-PR audit (idioms, crate boundaries, policy/taint security, logging, tests) before pushing.
- [commit/SKILL.md](.agents/skills/commit/SKILL.md) — `/commit`: focused per-intent staging and Conventional Commits messages without attribution trailers.

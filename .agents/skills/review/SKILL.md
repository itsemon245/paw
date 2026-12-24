---
name: review
description: Run an independent pre-PR architectural, idiomatic Rust, anti-workaround, and security review gate on branch changes.
---

# /review

Run an independent pre-PR review gate on branch changes before committing, pushing, or opening a pull request.

## Instructions

1. Run `make verify` first (`fmt`, `clippy --all-targets -- -D warnings`, `rules`, `test`, `self-check`). Fix any failure before starting the review.
2. Inspect `git diff main` (covering committed branch changes and uncommitted work) and `git status` (including untracked files) to list every changed or added file on the branch.
3. Spawn a **fresh read-only reviewer subagent** (clean context, zero author bias) to audit EVERY changed or added source, test, config, script, and doc file. If the host agent cannot spawn subagents, execute the full checklist below systematically yourself. Audit against all rules in `.agents/rules/`:
   - **Idioms, simplicity & anti-workaround (`01`, `03`):**
     - Flag any local workaround papering over compiler/lint friction instead of fixing the root cause.
     - Flag stringly-typed errors or `anyhow::Error` leaking into library crate APIs (`thiserror::Error` belongs in libs; `anyhow` only at binary edges).
     - Flag silent error swallowing (`let _ = ...`) on fallible I/O, DB, policy, or cleanup paths.
     - Flag duplicated domain types, ceremonial single-line wrappers, or hand-rolled logic duplicating existing `paw-core` / `paw-policy` / `paw-store` primitives.
     - Confirm zero `unsafe`, zero `.unwrap()` / `.expect()` / `panic!()` in non-test code, and zero unallowlisted `#[allow(...)]` suppressions.
   - **Microkernel crate boundaries (`02`):**
     - Confirm `paw-core` depends on zero `paw-*` crates and contains no vendor DTOs (Telegram, Slack, OpenAI, CLI JSON).
     - Confirm `paw-policy` and every crate under `plugins/*` depend ONLY on `paw-core` among workspace crates.
     - Confirm `paw-daemon` never hard-depends on `plugins/*`.
     - Confirm new integrations attach cleanly via `paw-plugins` (native trait or MCP/JSON-RPC) without polluting `paw-runtime`.
   - **Policy kernel & security invariants (`06`):**
     - Confirm EVERY tool execution passes through `PolicyEngine::authorize`.
     - Confirm jobs tainted by `TrustLevel::ExternalUntrusted` can never auto-execute `Tier2ExternalEffect` or `Tier3Destructive` tools.
     - Confirm approval tokens bind to `(job_id, tool_name, canonical_args_hash, OwnerDirect)` and are consumed atomically once.
     - Confirm file/repo target paths are normalized against `..` traversal and protected paths (`crates/paw-policy`, `crates/paw-harness`, `deploy`, `.agents`, `.githooks`, `~/.ssh`, `.env*`, keys) stay guarded.
     - Confirm git/code operations run only inside isolated worktrees for `allowed_repos`.
   - **Logging & secret hygiene (`04`):**
     - Confirm structured `tracing` fields (`snake_case`, fixed message string) and zero `println!`/`eprintln!`/`dbg!` outside `paw-cli`.
     - Confirm `Redactor` scrubs tool args, outputs, events, memory, and outbound channel cards before persistence or transmission.
   - **Production-grade tests (`05`):**
     - Confirm every new behavior and bug fix has deterministic tests (no real network, no wall-clock sleeps, isolated in-memory DB or temp directories/repos).
     - Confirm refusal, taint, idempotency/replay, and failure/timeout paths are asserted (including asserting blocked tools **never** ran).
     - Confirm no existing test was weakened, deleted, or `#[ignore]`d to pass, and no `poc_*.rs` file is present.
   - **Docs & config parity:**
     - Confirm `AGENTS.md`, `config.example.toml`, `docs/SPEC.md`, and `CHECKLIST.md` reflect any new crates, config keys, or completed milestones.
4. Report findings strictly split into two sections with exact `file:line` references:
   - **Blocking** — must fix before committing/pushing: rule, security, policy/taint, boundary, logging, or test violations, plus anti-idiomatic workarounds (or `None`).
   - **Advisory** — optional readability, naming, or stylistic improvements worth considering (or `None`).
5. Fix every **Blocking** finding, re-run `make verify` until green, and only then proceed to commit/push.

---
description: Deterministic, isolated, production-grade testing standards and regression discipline
paths:
  - 'crates/**'
  - 'plugins/**'
  - 'tests/**'
---

# Testing and Verification

Tests are the safety net that lets both humans and `paw` itself refactor and extend this codebase with confidence.

## Every Change Brings Proof

- **Every new behavior** ships with focused unit or integration tests in the same change.
- **Every bug fix or security fix** ships with a regression test that fails before the fix and passes after.
- **Never delete, ignore (`#[ignore]`), or weaken an existing test** to make a build green. If a contract intentionally changed, update the docs/spec and explain why in the PR.
- Test behavior, boundaries, and failure modes — not trivial getters just to pad line counts.

## Determinism and Isolation

- **No real network in unit/integration tests.** Never hit Telegram, Slack, GitHub, RSS feeds, or live LLM APIs; inject fake/stub implementations of `UiSurface`, `ModelProvider`, `AgentExecutor`, and `EventSource`.
- **No real wall-clock sleeps or flaky timers.** Inject clocks/timestamps or use deterministic step drivers.
- **Isolated storage and git repos.** Any test touching SQLite or `git worktree` must use an in-memory DB or a fresh temporary directory that is cleaned up after the test — never `~/.local/share/paw` or the developer's active repo working tree.
- **Parallel-safe.** Tests must not rely on shared mutable globals or mutate process-wide environment variables (`std::env::set_var`); pass lookup closures or explicit config structs instead.

## Assert Outcomes and Non-Actions

For every policy, state-machine, or workflow test, cover:
1. Happy path (exact resulting state, not just `is_ok()`).
2. Invalid / malformed input.
3. Authorization refusal and external-taint enforcement (prove blocked tools **never** ran and state stayed unchanged).
4. Idempotency (replaying the same event or approval token twice applies at most once).
5. Failure/timeout handling (partial work does not mark a job `Completed` or leak worktrees).

## Security PoC Rule

- Temporary proof-of-concept tests proving an open vulnerability may be named `poc_*.rs` locally, but **must never be committed** while open (blocked by `.githooks/pre-commit` and `make rules`).
- When closing the hole, invert the assertions into a permanent regression test and drop the `poc_` prefix.

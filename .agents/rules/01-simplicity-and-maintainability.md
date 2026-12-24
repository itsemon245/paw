---
description: Keep code simple, maintainable, and free of shortcuts, workarounds, and comment noise
---

# Simplicity, Maintainability, and Anti-Shortcut Discipline

Write code that is straightforward to read, verify, and evolve over years — especially because autonomous agents will also maintain this repository.

## No Shortcuts or Quick Workarounds

- **Fix the root cause, never paper over symptoms.** Do not add sleep loops, broad catch-all fallbacks, hardcoded special cases, or duplicate copies of types to avoid refactoring a clean boundary.
- **Finish the slice cleanly.** Never leave `todo!()`, `unimplemented!()`, `TODO`, `FIXME`, `HACK`, or `WORKAROUND` markers in production code (mechanically blocked by `make clippy` and `make rules`). If work belongs to a later milestone, record it in `CHECKLIST.md` or `docs/ROADMAP.md` instead of hiding unfinished stubs in source files.
- **Earn every abstraction.** Keep functions small, cohesive, and named for what they actually do (`authorize_tool_call`, `create_isolated_worktree` — not `process`, `handle`, or `do_work`). Do not split one clear flow across five tiny files when one cohesive module is easier to follow.
- **Avoid premature generalization.** Build the exact modular seam documented in `docs/SPEC.md` (`EventSource`, `Tool`, `PolicyEngine`, `UiSurface`, `ModelProvider`, `PluginHost`), not speculative extra layers.

## Read Top to Bottom

- Prefer early returns (`?`, `let ... else`) over deep nesting.
- Name complex boolean conditions with descriptive local variables instead of adding translating comments.
- Keep state transitions, locks, transactions, and error handling visible at the call site.

## Comment Hygiene

Code, types, and tests carry the "what". Keep comments minimal and high-signal.

A comment is justified **only** for:
1. **Non-obvious security, concurrency, or taint invariants** (e.g., why approval tokens bind to `args_hash` or why secrets sort longest-first).
2. **External quirks or protocol traps** (e.g., Telegram edit-message rate limits, Slack Socket Mode reconnect semantics, Wayland protocol edge cases).
3. **Public crate/API rustdoc** (`//!` crate summary and `///` docs on exported domain types and traits).

### Mechanically Forbidden in Production `src/`

Enforced by `make rules` (`crates/paw-harness`):
- Mid-file ASCII divider banners (`// ----`, `// ====`, `// ####`, `/* **** */`).
- Leftover shortcut markers (`TODO`, `FIXME`, `HACK`, `XXX`, `WORKAROUND`).
- Session chatter ("as requested by user", "temporary workaround", "TODO later").

---
description: Rust safety, explicit error handling, banned shortcuts, and lint suppression lockdown
paths:
  - 'crates/**'
  - 'plugins/**'
---

# Rust Engineering and Safety Rules

Rust's compiler and Clippy are our primary anti-shortcut harness. Never fight them by silencing warnings.

## Hard Bans in Production Code (Enforced by `Cargo.toml` + `clippy.toml`)

- **`unsafe_code = "forbid"`** across the entire workspace.
- **No `.unwrap()`, `.expect()`, or `panic!()` in non-test production code** (`clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic` are denied; allowed only inside `#[cfg(test)]` via `clippy.toml`).
- **No `todo!()`, `unimplemented!()`, or `dbg!()`** anywhere (`clippy::todo`, `clippy::unimplemented`, `clippy::dbg_macro` are denied).
- **No `println!` / `eprintln!` in library crates or `pawd`** (`clippy::print_stdout`, `clippy::print_stderr` are denied; only `paw-cli` may print user-facing output to stdout).
- **Zero compiler or `clippy::pedantic` warnings** (`cargo clippy --workspace --all-targets -- -D warnings`).

## Suppression Lockdown (Mechanically Enforced by `make rules`)

Do **not** add `#[allow(...)]`, `#![allow(...)]`, or `#[expect(...)]` in production source files to bypass a lint.

- `crates/paw-harness` scans all production `src/**/*.rs` files and fails on any unallowlisted lint suppression.
- If a suppression is genuinely unavoidable (for example, an external macro or FFI quirk), fix the code first; only if impossible, add a narrow single-lint entry to the central allowlist in `crates/paw-harness` with a clear justification reviewed by a human.

## Error Handling & Boundaries

- **Libraries (`crates/paw-*`, `plugins/*`):** Return typed domain errors built with `thiserror::Error`. Never return stringly-typed errors or `anyhow::Error` across library APIs.
- **Binaries (`paw-daemon`, `paw-cli`):** Use `anyhow::Result` at the top-level entrypoint to format user/operator diagnostics cleanly.
- **Never swallow fallible operations silently.** Avoid `let _ = ...;` on I/O, database writes, policy checks, or cleanup paths where failure indicates corruption or security risk; log or propagate explicitly.
- **Validate at the edge.** Validate config, external webhook/Slack payloads, MCP tool inputs, and repo paths at ingress so inner modules operate on validated domain types.

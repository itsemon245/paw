---
description: Strict microkernel crate boundaries, plugin decoupling, and polyglot MCP extensibility rules
---

# Architecture and Crate Boundaries

`paw` is a **Microkernel + Plugins + Nodes** architecture. Preserving strict dependency direction is what keeps the core tiny and lets it scale from a 24/7 helper to a real-time desktop/AR system without rewrites.

## Dependency Direction (Mechanically Enforced by `make rules`)

1. **`paw-core` is the bottom of the workspace DAG.** It may not depend on any other `paw-*` crate, nor on vendor SDKs (Telegram, Slack, Git, Hyprland, Anthropic, OpenAI).
2. **`paw-policy` is a protected, auditable security kernel.** It may depend only on `paw-core` among workspace crates. Keep it deterministic, pure where possible, and free of network/UI/plugin dependencies.
3. **Reference plugins (`plugins/*`) are strictly decoupled.** Every crate under `plugins/` may depend **only on `paw-core`** among workspace crates — never on `paw-runtime`, `paw-policy`, `paw-store`, `paw-daemon`, or sibling plugins.
4. **`paw-daemon` never hard-depends on `plugins/*`.** Removing every reference plugin must leave the core daemon compiling and passing `pawd --self-check`.
5. **No vendor leakage across seams:**
   - Chat adapters live in `paw-channels` and translate vendor payloads into `UiSurface` events/cards.
   - Brain adapters live in `paw-llm` and hide CLI (`agy`, `claude`) vs. HTTP (`openai_compat`) details behind profiles.
   - New integrations should attach via `paw-plugins` (native trait or out-of-process MCP/JSON-RPC) without editing `paw-runtime` or `paw-policy`.

## Keeping `AGENTS.md` and Config Free of Drift

Whenever you add a crate under `crates/` or `plugins/`, add a `Makefile` verification target, or change `PawConfig`:
- Update `AGENTS.md` (Workspace Map / Verification Commands) in the same change.
- Update `config.example.toml` so it continues to parse and validate cleanly.
- Run `make rules` to confirm zero drift.

## Polyglot Out-of-Process Plugins (Go, Python, TypeScript, Rust)

- Out-of-process connectors communicate exclusively over MCP / JSON-RPC (stdio or Unix socket) declared in `config.toml`.
- Every external tool call passes through `paw-policy` with its declared `RiskTier` and `max_risk_tier` ceiling before invocation.
- Future high-bandwidth binary streams (PipeWire video/audio, webcam frames) must use a dedicated shared-memory/FD data plane — never serialize raw frames across the JSON event bus.

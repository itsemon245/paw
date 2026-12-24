---
description: Policy kernel invariants, protected self-evolution boundaries, and security fix documentation
---

# Security Invariants and Self-Evolution Guardrails

Because `paw` will run 24/7 with access to real workflows — and eventually work on its own repository — safety boundaries must be enforced in compiled code and verified mechanically.

## Core Security Invariants

1. **Every tool passes through `paw-policy`.** No executor, plugin, or runtime path may invoke a tool without an explicit `PolicyDecision::Allow` (or verified single-use approval token).
2. **Untrusted input taints the job.** Any job triggered by or ingesting `TrustLevel::ExternalUntrusted` data (Slack messages from others, RSS feeds, webhooks, web pages, PR comments) can **never** auto-execute `Tier2ExternalEffect` or `Tier3Destructive` tools.
3. **Approval tokens are bound and single-use.** An owner approval grants exactly one `(job_id, tool_name, args_hash)` execution before expiration; replaying it or changing arguments must fail.
4. **Workspace isolation.** Automated code/git operations run only inside managed temporary `git worktree`s for explicitly listed `allowed_repos`, never inside the owner's primary working directory.
5. **Protected kernel paths.** Changes touching `crates/paw-policy/`, `crates/paw-harness/`, `deploy/`, `.agents/`, `.githooks/`, or `~/.ssh` are always flagged high-risk (`Tier3Destructive`) and require explicit human review — never auto-merged or silently modified by `paw`.

## Security Fix Documentation

When closing a security vulnerability or guardrail bypass:
1. Land the **fix**.
2. Land a **regression test** proving the bypass is blocked while legitimate behavior still works.
3. Record a concise advisory in `docs/security/` using [docs/security/_template.md](../../docs/security/_template.md) and index it in [docs/security/README.md](../../docs/security/README.md). Never include live secrets, tokens, or working exploit payloads in advisories.

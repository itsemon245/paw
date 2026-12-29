# Security & Approvals Guide

In `paw`, guardrails live in compiled Rust code (`crates/paw-policy`), not in prompts. No native plugin tool, MCP server tool, or remote node tool can execute without passing through `PolicyEngine::authorize(...)`.

---

## 1. Risk Tiers (0–3)

Every tool declares a deterministic `RiskTier` (configured in Rust for native plugins, or capped via `max_risk_tier` / `tool_overrides` for MCP servers and remote nodes):

| Risk Tier | Config / Serde Name | Meaning | Examples | Default Policy |
| :--- | :--- | :--- | :--- | :--- |
| **Tier 0** | `tier0_readonly` | Observes state; no mutations. | `briefing.fetch_digest`, `slack.read_thread`, `homelab.system_summary`, `github.list_pull_requests` | **Auto-allow** |
| **Tier 1** | `tier1_isolated` | Writes only to agent-owned state or throwaway sandboxes. | `briefing.mark_seen`, `slack.draft_reply`, `worktree.stage_and_test`, `worktree.cleanup` | **Auto-allow** (logged) |
| **Tier 2** | `tier2_external` | Visible to other people or shared external systems. | `slack.post_message`, `slack.reply_thread`, `worktree.push_branch`, `github.create_issue_comment` | **Require single-use owner approval** |
| **Tier 3** | `tier3_destructive` | Irreversible, privileged, or mutates protected kernel paths. | Force-push, destructive deletes, writes to `crates/paw-policy` or `deploy` | **Deny by default** (requires explicit `--destructive` override) |

---

## 2. Trust Levels & External Taint Propagation

Every `Event` and `Job` carries a `TrustLevel`:

- `owner_direct` — Direct command or approval from the verified owner (local CLI, verified Telegram `owner_chat_id`, Discord `owner_user_id`, Matrix `owner_user_id`, or authenticated Gateway API).
- `system_internal` — Internal cron scheduler ticks and daemon lifecycle events.
- `external_untrusted` — Any third-party content (Slack messages from other people, RSS items, webhooks, PR comments).

**Hard taint rules enforced in code:**
1. Any job spawned from `external_untrusted` data has `tainted_by_external = true`.
2. Tainted jobs **can never** self-approve or bypass Tier 2/3 approval—even if an attacker embeds prompt-injection text inside a Slack message or feed item.
3. Approval requests originating from tainted jobs are explicitly labeled `[tainted by untrusted external input]` on your approval card.
4. Tainted jobs are **denied even Tier 0 reads** on `protected_paths`.

---

## 3. Single-Use Bound Approval Tokens

When a job proposes a Tier 2 tool call without an approval grant:

1. `PolicyEngine` returns `RequireApproval(ApprovalRequest)` and pauses the job in `waiting_approval`.
2. `pawd` persists the pending approval in SQLite with a **15-minute TTL** and broadcasts an **Approval Card** to all active surfaces.
3. Every approval token is cryptographically bound to:
   - Exact `job_id`
   - Exact `tool_name`
   - Exact canonical SHA-256 `args_hash` of the tool arguments (JSON key-order independent, tamper-proof—if arguments change after approval, execution is denied with `ApprovalArgsMismatch`)
   - Issuer trust level (`OwnerDirect` only)
   - Single-use consumption (`consumed_at` prevents replay)

### Approving or Rejecting

**Telegram (1-tap inline buttons):**
- Tap **Approve** or **Reject** directly on the approval card (or reply with `/approve <approval-uuid>` / `/reject <approval-uuid> [reason]`).
- Once resolved, `pawd` immediately resumes the paused job (or cancels it on rejection) and broadcasts the resolution across all connected surfaces.

**CLI (`paw`):**
```bash
paw approve <approval-uuid>                # Tier 2 approval
paw approve <approval-uuid> --destructive  # Tier 3 explicit destructive override
paw reject <approval-uuid> -r "wrong branch"
```

**Gateway API:**
- `POST /v1/approvals/<uuid>/approve` with `{"destructive_override": false}`
- `POST /v1/approvals/<uuid>/reject` with `{"reason": "..."}`

Note: Chat inline buttons and `/approve` never set `destructive_override`; Tier 3 overrides require an explicit flag via `paw approve --destructive` or the authenticated Gateway API.

---

## 4. Daily Budgets & Step Limits

Configured under `[policy]` in `~/.config/paw/config.toml` and checked before **every** tool invocation:

```toml
[policy]
daily_budget_usd = 10.0
max_job_steps = 40
```

- If `job_steps_taken >= max_job_steps`, `PolicyEngine` denies execution (`JobStepLimitExceeded`).
- If `daily_spend_usd >= daily_budget_usd`, `PolicyEngine` denies execution (`DailyBudgetExceeded`).

---

## 5. Protected Paths & Secret File Guards

`paw-policy` lexically normalizes all target paths (resolving `.` and `..` traversal segments) before checking two independent guards:

### Secret Files (Always Denied — Even for Tier 0 Reads)
- `~/.ssh` and any `/.ssh/` path
- `secrets/` directories
- `config.local.toml`
- `.env` and `.env.*` (except `.env.example`)
- Any `*.pem` or `*.key` file

### Protected Kernel Paths (`[policy].protected_paths`)
Default protected paths (enforced in `config.example.toml` and verified by `paw-harness`):

```toml
protected_paths = [
    "crates/paw-policy",
    "crates/paw-harness",
    "deploy",
    ".agents",
    ".githooks",
    "~/.ssh",
]
```

- Any write/mutating tool (`risk_tier > tier0_readonly`) targeting a protected path is **automatically elevated to `tier3_destructive`** and denied by default.
- Any `tainted_by_external` job attempting even a `tier0_readonly` read on a protected path is **denied**.
- For git operations, `[policy].allowed_repos` restricts which repositories `worktree-runner` may touch.

---

## 6. Secret Redaction & File Permissions

`Redactor` (`crates/paw-core/src/redact.rs`) scrubs secrets before anything is written to structured logs, SQLite, Markdown memory projections, job cards, or chat messages:

1. **Exact configured secrets:** Every active secret resolved from `config.toml` / `pawd.env` (channel tokens, API keys, plugin secrets, MCP env secrets, Gateway/Node tokens) is registered and scrubbed longest-first to prevent partial leaks.
2. **Known provider token prefixes:** Automatically scrubs `sk-ant-`, `sk-proj-`, `sk-`, `xoxb-`, `xoxp-`, `xapp-`, `ghp_`, `gho_`, `github_pat_`, `AIza`, `syt_`, and `Bearer <token>` values.
3. **Private permissions:** `paw init` writes `config.toml` and `pawd.env` as `0600` (refusing symlinks), `pawd` creates its Unix IPC socket as `0600`, and `deploy/pawd.service` sets `UMask=0077`.

For security advisories and audit history, see [`docs/security/README.md`](../security/README.md).

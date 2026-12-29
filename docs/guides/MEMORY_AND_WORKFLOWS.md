# Memory & Workflows Guide

`paw` runs durable background jobs, evaluates cron schedules on an internal event bus, and maintains a local hybrid memory store backed by SQLite and human-editable Markdown files.

---

## 1. Background Jobs & Lifecycle

Every non-trivial prompt or triggered workflow becomes a durable `Job` persisted in SQLite WAL (`~/.local/share/paw/paw.sqlite3`):

```text
queued ──▶ running ──▶ waiting_approval ──▶ running ──▶ completed
              │               │
              ├──▶ paused     └──(reject)──▶ cancelled
              └──▶ failed
```

- Every executed tool or brain step is appended to `job_steps` with latency, cost, and redacted output summary.
- Live status updates are pushed to all active surfaces (`ChannelHub`) as editable job cards (on Telegram, the same card message is updated in place via `editMessageText`).
- On daemon restart, interrupted jobs are recovered cleanly and pending approvals remain actionable until they expire.

---

## 2. CLI Commands (`paw`)

The `paw` CLI talks to `pawd` over its `0600` Unix socket (`~/.local/state/paw/pawd.sock`, or override with `--socket <path>` / `PAW_SOCKET`).

| Command | Description |
| :--- | :--- |
| `paw status` | Show node name, DB schema version, active surfaces, registered plugins, and brain profiles. |
| `paw run "<prompt>" [-p <profile>]` | Queue a new `OwnerDirect` background job (defaults to the `balanced` profile). |
| `paw jobs [-l <limit>]` | List active and recent jobs (default limit: `20`). |
| `paw logs <job-uuid>` | Print the job header and every recorded step (`step_index`, tool, latency, cost, summary). |
| `paw cancel <job-uuid>` | Cancel a running, queued, or waiting job. |
| `paw approve <approval-uuid> [--destructive]` | Approve a pending Tier 2 action (add `--destructive` for Tier 3 overrides). |
| `paw reject <approval-uuid> [-r "<reason>"]` | Reject a pending approval and cancel its bound job. |
| `paw memory search "<query>" [-l <limit>]` | Run hybrid FTS5 + vector search over semantic memory (default limit: `10`). |
| `paw memory consolidate` | Trigger an immediate memory consolidation ("sleep pass") and sync Markdown projections. |
| `paw doctor` | Single-command health check across config, brains, daemon IPC, Gateway, and storage. |

---

## 3. Remote Chat Slash Commands

Send commands from Telegram, Discord, or Matrix (on Telegram, `@botname` suffixes like `/jobs@my_paw_bot` are stripped automatically). Any message that does **not** start with `/` is queued as a freeform `OwnerDirect` prompt job.

| Chat Command | Description |
| :--- | :--- |
| `/status` | Show daemon status (node, schema, surfaces, plugins, profiles). |
| `/status <job-uuid>` | Show status, title, trust level, and step count for a specific job. |
| `/jobs` | List the 15 most recent jobs with their status and step counts. |
| `/logs <job-uuid>` | Display recorded step logs for a job. |
| `/steer <job-uuid> <message>` | Send a steering instruction to an active job. |
| `/cancel <job-uuid>` | Cancel a job. |
| `/brief` | Trigger an on-demand personalized briefing immediately. |
| `/approve <approval-uuid>` | Approve a pending Tier 2 action (or tap the inline **Approve** button on Telegram). |
| `/reject <approval-uuid> [reason]` | Reject a pending approval (or tap the inline **Reject** button on Telegram). |

---

## 4. Cron Scheduler

`pawd` runs a lightweight internal cron ticker every 30 seconds (`run_cron_loop`) that emits `SystemInternal` events onto the event bus without waking any LLM until a schedule is due:

- **Built-in nightly memory consolidation (`memory.nightly_sleep_pass`):** Runs daily at `0 3 * * *` (03:00 UTC), emitting `memory.consolidate` over the past 24 hours of completed jobs.
- **Plugin schedules:** Enabled plugins register their own cron expressions automatically (for example, `briefing` registers every cron string in `[plugins.settings.briefing].schedules`, defaulting to `0 8 * * *` and `0 20 * * *` UTC).

External untrusted events are never allowed to trigger `briefing.run` or `memory.consolidate`.

---

## 5. Hybrid FTS5 + Vector Memory

`paw-store` stores semantic facts in SQLite (`memory_facts`) and indexes them two ways:

1. **Full-Text Search (FTS5):** Fast lexical matching over fact scopes, keys, and content.
2. **Vector Similarity:** Computes a deterministic 128-dimension L2-normalized local embedding (`local-hash-trigram-v1`, 100% offline with zero external model dependencies) for every fact and scores queries by cosine similarity.
3. **Reciprocal Rank Fusion (RRF):** Combines FTS5 ranks and vector cosine ranks into a single relevance score.

Search memory anytime:

```bash
paw memory search "rust worktree staging" --limit 5
```

Or via the Gateway API:

```bash
curl -H "Authorization: Bearer $PAW_GATEWAY_TOKEN" \
  "http://127.0.0.1:8787/v1/memory/search?q=rust+staging&limit=5"
```

### Memory Consolidation ("Sleep Pass")

Consolidation runs automatically at `03:00 UTC` or manually via:

```bash
paw memory consolidate
```

Each consolidation pass:
1. Imports any manual edits you made to Markdown files under `~/.local/share/paw/memory/`.
2. Summarizes recent completed jobs into a persisted daily episodic summary and extracts structured facts.
3. Exports redacted semantic facts back to the Markdown projection files.

---

## 6. Human-Editable Markdown Projections

`paw` keeps human-readable Markdown projections under `~/.local/share/paw/memory/` (`0700` directory, `0600` files, symlinks refused):

- `profile.md` — scope `profile`
- `interests.md` — scope `interests` (also read by the `briefing` plugin to rank feed items)
- `people.md` — scope `people`
- `projects/<slug>.md` — scope `project:<slug>` (sanitized `[a-z0-9_-]`)

### File Format & Editing Rules

Facts use `- **key**: value` bullet lines. `paw` writes synced facts inside a managed block and preserves any freeform notes you write outside it:

```markdown
# Interests

My freeform notes outside the managed block are always preserved.

- **primary_focus**: Rust systems programming and Linux automation

<!-- paw:managed:start -->
- **editor**: Neovim
<!-- paw:managed:end -->
```

- **Owner edits win:** If you define or update `- **key**: value` outside the `<!-- paw:managed:start -->` / `<!-- paw:managed:end -->` markers, your value takes precedence on the next import (`paw memory consolidate` or nightly sleep pass).
- **Redaction enforced:** All exported and imported facts pass through `Redactor` so secrets are never written into SQLite or Markdown projections.

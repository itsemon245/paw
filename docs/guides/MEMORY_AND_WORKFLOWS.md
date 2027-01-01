# Memory & Workflows Guide

`paw` runs durable background jobs, evaluates cron schedules on an internal event bus, and keeps what it knows in Markdown files you can edit.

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
| `paw run "<prompt>" [-p <profile>] [-w <workspace>]` | Queue a new `OwnerDirect` background job (defaults to the `balanced` profile). `-w` picks whose project notes it may use. |
| `paw jobs [-l <limit>]` | List active and recent jobs (default limit: `20`). |
| `paw logs <job-uuid>` | Print the job header and every recorded step (`step_index`, tool, latency, cost, summary). |
| `paw cancel <job-uuid>` | Cancel a running, queued, or waiting job. |
| `paw approve <approval-uuid> [--destructive]` | Approve a pending Tier 2 action (add `--destructive` for Tier 3 overrides). |
| `paw reject <approval-uuid> [-r "<reason>"]` | Reject a pending approval and cancel its bound job. |
| `paw memory search "<query>" [-l <limit>]` | Search facts and job history (default limit: `10`). |
| `paw memory consolidate` | Trigger an immediate memory consolidation ("sleep pass") and sync Markdown projections. |
| `paw memory eval <cases.toml> [--memory-dir <dir>] [--min-pass <n>]` | Score which facts are recalled for a private set of real questions. Works without `pawd`. |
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

## 5. Memory Files

What `paw` knows lives in Markdown files you can read, edit and take elsewhere. They are the master copy; SQLite is only an index rebuilt from them. The folder is `~/.local/share/paw/memory/` by default. To keep it in a private git repository, set:

```toml
[memory]
dir = "~/Projects/paw-memory"
recall_limit = 5 # most facts added to one job's prompt; 0 turns recall off
```

If you use the `briefing` plugin, point its `interests_path` at the same folder.

| File | Scope |
| :--- | :--- |
| `profile.md` | `profile` |
| `people.md` | `people` |
| `interests.md` | `interests` (used by `briefing`, never added to jobs) |
| `projects/<slug>.md` | `project:<slug>` (letters, digits, `-`, `_`) |
| `workspaces.toml` | Which projects may share notes |

New folders are created with mode `0700` and files with `0600`. Symlinks are refused, and so are two files for the same project, such as `Shop.md` and `shop.md`.

### Writing Facts

One fact per line, with optional indented details:

```markdown
# Project: shop

My own notes are left alone.

- **base_branch**: Pull requests target production
  - source: https://example.com/docs/branching
  - verified: 2026-12-20
  - replaced 2026-12-01: Pull requests target main
```

- **Change a value** and the old one is kept as `replaced`. A `verified` date older than the change is dropped, because it described the old value.
- **Remove a line** and the fact is forgotten. Keep the folder in git if you want to get it back.
- **The nightly pass** moves facts into a block between `<!-- paw:managed:start -->` and `<!-- paw:managed:end -->`. You can edit facts there. Free text inside it is moved below the block.
- **Your line wins** if the same key is both inside and outside that block.
- **Secrets are redacted** in both the files and the index.

---

## 6. Recall, Search and Tests

### Workspaces

Workspaces keep one client's notes out of another's work. List them in `workspaces.toml` in the memory folder:

```toml
company = ["shop", "video"]
client = ["bank"]
```

A job only ever sees the project notes of one workspace:

| The job | Project notes it can use |
| :--- | :--- |
| `paw run -w company "..."` | `company` only, even if the prompt names another project |
| The prompt names `shop` | `company`, limited to facts about `shop` |
| The prompt names `shop` and `bank` | None, because they are in different workspaces |
| The prompt names no project | None |
| Started by Slack | The `workspace` in `[plugins.settings.slack]`, or none |

- A project that is not listed stands alone: its notes are used only when you name it.
- `profile.md` and `people.md` are shared by all your own jobs, so keep client details out of them.
- Project names made only of everyday words, such as `to-do`, are not recognized in prompts. Use `-w` for those.
- Mistakes, such as an unknown workspace, show up in the `memory.recall` step of `paw logs`.
- `paw memory search` is for you and covers every workspace.

### Recall Into Jobs

Before each job, `paw` reads the files and adds the few facts that fit the prompt. `paw logs <job-uuid>` shows which ones were used, in the `memory.recall` step.

- Naming a project in the prompt also limits project facts to that project and to facts that mention it.
- Jobs that start from outside text, such as a Slack message, get project facts only.
- Facts are hints. The prompt tells the model to check anything that can change.

### Testing Recall

Keep real questions and the facts they should find in a private file:

```toml
[[case]]
id = "base-branch"
prompt = "which branch should the shop PR target?"
expect = ["project:shop/base_branch"] # empty means nothing may be recalled
forbid = []                            # optional
workspace = "company"                  # optional, as with `paw run -w`
confirmed = true                       # you checked the expected facts
```

```bash
paw memory eval ~/Projects/paw-memory/evals/recall.toml --min-pass 18
```

### Search

`paw memory search "<query>"` covers facts and job history. It combines SQLite full-text search with a spelling-based similarity score (`local-hash-trigram-v1`), which runs offline but does not understand meaning. The Gateway API offers the same search:

```bash
curl -H "Authorization: Bearer $PAW_GATEWAY_TOKEN" \
  "http://127.0.0.1:8787/v1/memory/search?q=rust+staging&limit=5"
```

### Nightly Pass

Runs at `03:00 UTC`, or with `paw memory consolidate`. It reads your edits, summarizes the last 24 hours of jobs into the job history, and writes the files back in a tidy form.

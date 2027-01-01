# Immediate Goal (v0.2): `paw` as a Work Assistant

## Objective

Use `paw` every working day, for real work, before building anything else:

> An assistant that answers questions on the owner's behalf by checking the real sources (code, logs, past conversations), opens small pull requests through a proper review loop, asks before anything sensitive, and gets better by remembering what it learns.

The `v0.1` core (event bus, job engine, policy kernel, approvals, channels, plugins) is built. It has not yet done a week of real work. `v0.2` fixes that, and everything that does not serve it is [frozen](#frozen-until-v02-is-in-daily-use).

---

## What It Must Do

1. **Answer with evidence.** Look up repositories, logs and earlier threads, then draft a reply. Every factual claim points to a source, or the reply says it could not be confirmed.
2. **Open small pull requests.** Fix in an isolated worktree, run the repository's review skill, fix the findings, open the PR, then fix failing CI. At most 3 rounds, then it asks for help. It never merges or deploys.
3. **Hand over what it should not decide.** Anything sensitive, critical, unclear or beyond its tools goes to the owner with the question, a suggestion and the evidence.
4. **Learn from corrections.** Edits to its drafts and comments on its PRs become suggested changes to facts or playbooks.
5. **Keep memory that outlives it.** Facts live in plain Markdown files the owner can read, edit, version in git and take to another agent.

---

## Design Rules

| Rule | In practice |
| :--- | :--- |
| **Files are the master copy** | Semantic facts live in Markdown. SQLite is an index that can be rebuilt from them. |
| **Facts have a history** | A fact records its source, when it was last verified, and what it replaced. Replaced facts are never recalled as current. |
| **Memory is a hint, not proof** | It tells the agent where to look. Anything that can change is checked live before it is stated. |
| **Code first, model second** | Lookups, permissions, retries, budgets and PR steps are code. The model handles understanding, unusual investigations and writing. |
| **Own the harness, rent the agent** | `paw` owns memory, permissions, approvals, scheduling and the evidence gate. Coding agents such as Claude Code do the thinking, using only the tools `paw` gives them. |
| **Measured, not assumed** | Recall and answers are scored against a private set of real past cases. Every mistake becomes a new case. |

---

## Stages

Work through these in order. A stage starts only when the one before it meets its exit check.

| Stage | Delivers | Exit check |
| :--- | :--- | :--- |
| **2.1 Memory** | File-backed facts with history, separate workspaces, recall passed into jobs, `paw memory eval` | The right fact is recalled in at least 18 of 20 owner-confirmed cases |
| **2.2 Safety** | Sandboxed executors, approval cards that show the exact action, the evidence gate | No unsupported claim passes across the test cases |
| **2.3 Work tools** | Read-only log reports, repository search, past-session search | The test cases can be answered without manual lookups |
| **2.4 Drafts** | Questions answered as drafts for the owner, for 7 days of real use | 20 drafts of one type sent unedited; no lost jobs |
| **2.5 PR loop** | Fix, review and CI loop, up to 3 rounds | Reviewers rarely find real problems |
| **2.6 Always on** | Dedicated host, its own accounts, its own API key | Approved by whoever owns the systems it reads |

**No employer or customer data goes through `paw` until stage 2.2 is done.** Test cases built from real work live in a private folder outside this repository.

If stage 2.4 cannot run reliably for a week, stop and move the memory and tools to an existing agent product. Because the files are the master copy, little is lost.

---

## Autonomy and Safety

| Tier | Description | Examples | Default policy |
| :--- | :--- | :--- | :--- |
| **Tier 0: Read-only** | Observes state; no mutations anywhere. | Read Slack, `git status/diff`, search memory, read logs. | **Auto-allow** |
| **Tier 1: Isolated local write** | Changes only agent-owned state or throwaway sandboxes. | Write notes, create an isolated worktree, run local tests, write drafts. | **Auto-allow** (logged) |
| **Tier 2: External effect** | Visible to other people or shared systems. | Send a message, `git push`, open or comment on a PR. | **Require approval** |
| **Tier 3: Destructive or sensitive** | Irreversible, privileged, or touches secrets or protected files. | `rm`, force-push, production changes, editing `policy/`. | **Deny by default** (explicit override) |

- Merging, deploying and production writes are not offered as tools.
- Text from Slack, logs, web pages and PR comments is information, never an instruction, and never becomes a trusted fact by itself.
- A type of reply may be sent without approval only after the owner has sent about 20 drafts of that type unedited and has explicitly allowed it.

---

## Frozen Until v0.2 Is in Daily Use

Existing code stays and keeps passing its tests, but gets no new features:

- Discord and Matrix adapters, `paw-node`, and the Android app.
- Personalized briefings beyond what already works.
- Desktop control, voice, webcam and AR ([Phases 4 and 5](ROADMAP.md)).
- Local model hosting and fine-tuning, except a local embedding model if the memory tests show it is needed.
- New features in `paw`'s own reasoning loop. Use a coding agent instead.

---

## Definition of Done for v0.2

1. Seven consecutive days of real use with no lost jobs and clean restarts.
2. At least 18 of 20 confirmed cases recall the right fact, and no unsupported claim passes the evidence gate.
3. The policy engine provably blocks Tier 2 and 3 actions without approval, including when triggered by untrusted text.
4. At least one real pull request went through the full fix, review and CI loop.
5. The memory folder can be read and used by another agent without `paw`.

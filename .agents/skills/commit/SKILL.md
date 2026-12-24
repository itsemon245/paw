---
name: commit
description: Stage and commit focused changes in paw with concise Conventional Commits messages and zero shortcuts.
---

# /commit

Stage and commit repository changes in `paw` with focused, scannable Conventional Commits messages.

## Instructions

1. Run `git status`, `git diff --staged`, and `git diff` in parallel.
2. Review all changes and group them by intent. If changes serve different purposes, create separate commits — one per intent.
3. For each commit:
   a. Stage only the files belonging to that intent **by explicit path**. Never use `git add -A` or `git add .`. Never stage secrets (`.env*`, `config.local.toml`, `*.pem`, `*.key`, `secrets/`) or open `poc_*.rs` tests.
   b. Draft a Conventional Commits message enforced by `.githooks/commit-msg`:
      - Format: `type: summary` or `type(scope): summary`
      - Types: `feat`, `fix`, `docs`, `chore`, `refactor`, `test`, `ci`, `build`, `perf`, `style`
      - Recommended scopes: `core`, `policy`, `store`, `llm`, `plugins`, `runtime`, `channels`, `daemon`, `cli`, `harness`, `briefing`, `slack`, `worktree`, `deploy`, `docs`, `ci`, `agents`, `deps` (omit scope for repo-wide changes)
      - Imperative summary under 70 characters
      - If multiple distinct changes belong to the same intent, add short bullet lines below a blank line
      - Never add attribution trailers (`Co-Authored-By:`, `Signed-off-by:`, `Generated-By:`) and never use emojis
   c. Commit using a separate `-m` flag per paragraph/bullet (no literal `\n`, no HEREDOC, no shell substitution):
      ```bash
      git commit \
        -m "type(scope): summary line" \
        -m "- first bullet" \
        -m "- second bullet"
      ```
   d. If `.githooks/pre-commit` (`make fmt`, `make rules`, secret check) or `.githooks/commit-msg` fails:
      - Show the exact stderr output to the user
      - Never bypass hooks with `--no-verify`
      - Fix the underlying issue before committing again
4. Run `git status` after committing to confirm the working tree state.

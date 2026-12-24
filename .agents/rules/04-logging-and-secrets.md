---
description: Structured tracing logs, mandatory secret redaction, and safe observability rules
paths:
  - 'crates/**'
  - 'plugins/**'
---

# Logging and Secret Hygiene

Logs exist to debug background jobs and incidents quickly without ever leaking credentials, tokens, or private user content.

## Structured `tracing` Only

- Use `tracing::{error, warn, info, debug, trace}` everywhere in `pawd` and library crates. Never use `println!`, `eprintln!`, or `dbg!`.
- **Fixed message string + structured `snake_case` fields:**
  - Good: `info!(job_id = %job.id, tool = %tool.name, risk = ?tool.risk_tier, "tool authorized");`
  - Bad: `info!("authorized tool {} for job {} with args {:?}", tool.name, job.id, args);`
- **Log an error once, where it is handled.** Do not log an error and immediately return it up the stack to be logged again.

## Log Levels

| Level | Meaning | Examples |
| :--- | :--- | :--- |
| `error` | `pawd` failed to perform expected work; needs operator attention | SQLite write failure, crashed executor, unrecoverable channel error |
| `warn` | Unexpected but handled; watch if recurring | Backend quota fallback triggered, rejected approval token, slow external call |
| `info` | Key lifecycle and business facts | Daemon boot, job state transition, approval granted/rejected, rollout check |
| `debug` | Detailed diagnostics (disabled by default in production) | Individual filter decisions, redacted RPC metadata |

## Never Log or Persist Raw Secrets

- Never log bot tokens, API keys, Slack/OAuth tokens, cookies, `Authorization` headers, SSH keys, `.env` contents, or full raw external payloads.
- All `pawd` log output passes through `paw_core::Redactor` (`RedactingMakeWriter`), and every secret loaded by `PawConfig` must be returned by `PawConfig::collect_secrets()`.
- Apply `Redactor::redact()` before writing tool arguments, outputs, or transcripts into SQLite (`job_steps`, `events`, `memory_facts`) or outbound chat cards.
- Never commit `.env`, `config.local.toml`, `*.pem`, `*.key`, `*.age.key`, or `secrets/*` (blocked by `.gitignore` and `.githooks/pre-commit`).

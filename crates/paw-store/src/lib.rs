//! Durable local SQLite persistence for events, jobs, steps, approvals, memory (FTS5),
//! seen-item deduplication, and security audit logs.

mod memory;
#[cfg(test)]
mod memory_files_tests;
mod projections;
mod recall;
mod schema;
mod workspaces;

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use paw_core::{
    ApprovalDecision, ApprovalGrant, ApprovalRequest, ApprovalStatus, AuditRecord, Event, Job,
    JobStatus, JobStep, MemoryFact, Redactor, RiskTier, TrustLevel,
};
use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;
use uuid::Uuid;

pub use memory::{
    DailySummary, HybridMemoryHit, LOCAL_EMBED_DIMS, LOCAL_EMBED_MODEL, compute_local_embedding,
    cosine_similarity, decode_vector, encode_vector, sanitize_fts5_query,
};
pub use projections::{
    FactRecord, ImportedFact, ImportedProjectionBatch, ProjectionSyncReport, ReplacedValue,
    parse_markdown_facts, read_markdown_projections_from_disk, sanitize_project_slug,
    write_markdown_projections_to_disk,
};
pub use recall::{RecallAudience, RecallRequest};
pub use schema::LATEST_SCHEMA_VERSION;
pub use workspaces::{WORKSPACES_FILE, Workspaces};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("failed to prepare store directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid persisted value `{value}` for column `{column}`")]
    CorruptData { column: &'static str, value: String },
    #[error(
        "memory files `{}` and `{}` are for the same project; merge them into one file",
        first.display(),
        second.display()
    )]
    DuplicateProjectFiles { first: PathBuf, second: PathBuf },
    #[error("invalid workspaces.toml: {0}")]
    InvalidWorkspaces(String),
    #[error("approval `{0}` not found")]
    ApprovalNotFound(Uuid),
    #[error("approval `{0}` cannot transition from `{1:?}`")]
    InvalidApprovalState(Uuid, ApprovalStatus),
    #[error("approval `{0}` expired")]
    ApprovalExpired(Uuid),
}

/// Durable SQLite store enforcing WAL mode, foreign keys, migrations, and secret redaction.
pub struct Store {
    conn: Connection,
    redactor: Redactor,
    schema_version: i64,
}

impl Store {
    /// Open or create a file-backed SQLite database in WAL mode and apply migrations.
    pub fn open(path: impl AsRef<Path>, redactor: Redactor) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn, redactor, true)
    }

    /// Open an isolated in-memory SQLite database (for tests and `--self-check`).
    pub fn open_in_memory(redactor: Redactor) -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn, redactor, false)
    }

    fn init(
        mut conn: Connection,
        redactor: Redactor,
        enable_wal: bool,
    ) -> Result<Self, StoreError> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        if enable_wal {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        let schema_version = schema::apply_migrations(&mut conn)?;
        Ok(Self {
            conn,
            redactor,
            schema_version,
        })
    }

    pub fn schema_version(&self) -> i64 {
        self.schema_version
    }

    /// Persist a redacted event. Returns `Ok(false)` when `dedupe_key` was already recorded.
    pub fn record_event(&self, event: &Event) -> Result<bool, StoreError> {
        let raw_payload = serde_json::to_string(&event.payload).unwrap_or_else(|_| "{}".to_owned());
        let scrubbed_payload = self.redactor.redact(&raw_payload);
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO events
             (id, source, kind, trust, timestamp, payload_json, dedupe_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                event.id.to_string(),
                event.source,
                event.kind,
                event.trust.as_str(),
                event.timestamp.to_rfc3339(),
                scrubbed_payload,
                event.dedupe_key,
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn create_job(&self, job: &Job) -> Result<(), StoreError> {
        let title = self.redactor.redact(&job.title);
        self.conn.execute(
            "INSERT INTO jobs
             (id, title, status, trust, tainted_by_external, step_count, created_at, updated_at,
              workspace)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                job.id.to_string(),
                title,
                job.status.as_str(),
                job.trust.as_str(),
                i64::from(job.tainted_by_external),
                i64::from(job.step_count),
                job.created_at.to_rfc3339(),
                job.updated_at.to_rfc3339(),
                job.workspace
                    .as_deref()
                    .map(|name| self.redactor.redact(name)),
            ],
        )?;
        Ok(())
    }

    pub fn get_job(&self, id: Uuid) -> Result<Option<Job>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, title, status, trust, tainted_by_external, step_count, created_at, updated_at, workspace
                 FROM jobs WHERE id = ?1",
                params![id.to_string()],
                row_to_job,
            )
            .optional()?
            .transpose()
    }

    pub fn list_jobs(&self, limit: usize) -> Result<Vec<Job>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, status, trust, tainted_by_external, step_count, created_at, updated_at, workspace
             FROM jobs ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![i64::try_from(limit).unwrap_or(100)], row_to_job)?;
        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row??);
        }
        Ok(jobs)
    }

    pub fn update_job_status(
        &self,
        id: Uuid,
        status: JobStatus,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE jobs SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status.as_str(), now.to_rfc3339(), id.to_string()],
        )?;
        Ok(changed > 0)
    }

    /// Permanently mark a job as tainted by untrusted external data.
    pub fn mark_job_tainted(&self, id: Uuid, now: DateTime<Utc>) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE jobs SET tainted_by_external = 1, updated_at = ?1 WHERE id = ?2",
            params![now.to_rfc3339(), id.to_string()],
        )?;
        Ok(changed > 0)
    }

    /// Append a redacted step record and atomically increment `jobs.step_count`.
    pub fn append_job_step(&mut self, step: &JobStep) -> Result<(), StoreError> {
        let scrubbed_args = self.redactor.redact(&step.args_json);
        let scrubbed_summary = self.redactor.redact(&step.output_summary);
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO job_steps
             (id, job_id, step_index, tool_name, args_json, output_summary, cost_usd, latency_ms, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                step.id.to_string(),
                step.job_id.to_string(),
                i64::from(step.step_index),
                step.tool_name,
                scrubbed_args,
                scrubbed_summary,
                step.cost_usd,
                i64::try_from(step.latency_ms).unwrap_or(i64::MAX),
                step.created_at.to_rfc3339(),
            ],
        )?;
        tx.execute(
            "UPDATE jobs SET step_count = step_count + 1, updated_at = ?1 WHERE id = ?2",
            params![step.created_at.to_rfc3339(), step.job_id.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_job_steps(&self, job_id: Uuid) -> Result<Vec<JobStep>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, job_id, step_index, tool_name, args_json, output_summary, cost_usd, latency_ms, created_at
             FROM job_steps WHERE job_id = ?1 ORDER BY step_index ASC",
        )?;
        let rows = stmt.query_map(params![job_id.to_string()], row_to_job_step)?;
        let mut steps = Vec::new();
        for row in rows {
            steps.push(row??);
        }
        Ok(steps)
    }

    /// Sum recorded USD spend across all job steps created at or after `since`.
    pub fn spend_since(&self, since: DateTime<Utc>) -> Result<f64, StoreError> {
        let total: f64 = self.conn.query_row(
            "SELECT COALESCE(SUM(cost_usd), 0.0) FROM job_steps WHERE created_at >= ?1",
            params![since.to_rfc3339()],
            |row| row.get(0),
        )?;
        Ok(total)
    }

    /// Recover any jobs left in `running` state after an unexpected daemon restart by
    /// atomically transitioning them to `paused` and returning them for inspection/resume.
    pub fn recover_interrupted_jobs(&mut self, now: DateTime<Utc>) -> Result<Vec<Job>, StoreError> {
        let tx = self.conn.transaction()?;
        let interrupted = {
            let mut stmt = tx.prepare(
                "SELECT id, title, status, trust, tainted_by_external, step_count, created_at, updated_at, workspace
                 FROM jobs WHERE status = 'running' ORDER BY updated_at ASC",
            )?;
            let rows = stmt.query_map([], row_to_job)?;
            let mut out = Vec::new();
            for row in rows {
                let mut job = row??;
                job.status = JobStatus::Paused;
                job.updated_at = now;
                out.push(job);
            }
            out
        };
        tx.execute(
            "UPDATE jobs SET status = 'paused', updated_at = ?1 WHERE status = 'running'",
            params![now.to_rfc3339()],
        )?;
        tx.commit()?;
        Ok(interrupted)
    }

    /// Persist a new pending approval request bound to `(job_id, tool_name, args_hash)`.
    pub fn create_approval(
        &self,
        req: &ApprovalRequest,
        created_at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        self.insert_approval(req, None, created_at)
    }

    /// Persist a pending approval request alongside the redacted serialized pending tool call
    /// so owner approval can resume execution even across daemon restarts.
    pub fn create_approval_with_call(
        &self,
        req: &ApprovalRequest,
        call_json: &str,
        created_at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let scrubbed_call = self.redactor.redact(call_json);
        self.insert_approval(req, Some(&scrubbed_call), created_at)
    }

    fn insert_approval(
        &self,
        req: &ApprovalRequest,
        call_json: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let scrubbed_summary = self.redactor.redact(&req.summary);
        self.conn.execute(
            "INSERT INTO approvals
             (id, job_id, tool_name, args_hash, summary, risk_tier, status, created_at, expires_at, call_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8, ?9)",
            params![
                req.id.to_string(),
                req.job_id.to_string(),
                req.tool_name,
                req.args_hash,
                scrubbed_summary,
                req.risk_tier.as_str(),
                created_at.to_rfc3339(),
                req.expires_at.to_rfc3339(),
                call_json,
            ],
        )?;
        Ok(())
    }

    pub fn get_approval(&self, id: Uuid) -> Result<Option<ApprovalGrant>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, job_id, tool_name, args_hash, summary, risk_tier, status, issued_by,
                        explicit_destructive_override, created_at, expires_at, decided_at,
                        consumed_at, rejection_reason
                 FROM approvals WHERE id = ?1",
                params![id.to_string()],
                row_to_approval,
            )
            .optional()?
            .transpose()
    }

    pub fn get_approval_call_json(&self, id: Uuid) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT call_json FROM approvals WHERE id = ?1",
                params![id.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .map_or(Ok(None), Ok)
    }

    pub fn list_pending_approvals(&self) -> Result<Vec<ApprovalGrant>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, job_id, tool_name, args_hash, summary, risk_tier, status, issued_by,
                    explicit_destructive_override, created_at, expires_at, decided_at,
                    consumed_at, rejection_reason
             FROM approvals WHERE status = 'pending' ORDER BY expires_at ASC",
        )?;
        let rows = stmt.query_map([], row_to_approval)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// Record the owner's decision (`Approved` or `Rejected`) on a `pending`, non-expired approval.
    pub fn decide_approval(
        &mut self,
        id: Uuid,
        decision: &ApprovalDecision,
        issued_by: TrustLevel,
        explicit_destructive_override: bool,
        now: DateTime<Utc>,
    ) -> Result<ApprovalGrant, StoreError> {
        let tx = self.conn.transaction()?;
        let existing = tx
            .query_row(
                "SELECT id, job_id, tool_name, args_hash, summary, risk_tier, status, issued_by,
                        explicit_destructive_override, created_at, expires_at, decided_at,
                        consumed_at, rejection_reason
                 FROM approvals WHERE id = ?1",
                params![id.to_string()],
                row_to_approval,
            )
            .optional()?
            .transpose()?
            .ok_or(StoreError::ApprovalNotFound(id))?;

        if existing.status != ApprovalStatus::Pending {
            return Err(StoreError::InvalidApprovalState(id, existing.status));
        }

        if now > existing.expires_at {
            tx.execute(
                "UPDATE approvals SET status = 'expired', decided_at = ?1 WHERE id = ?2",
                params![now.to_rfc3339(), id.to_string()],
            )?;
            tx.commit()?;
            return Err(StoreError::ApprovalExpired(id));
        }

        match decision {
            ApprovalDecision::Approved => {
                tx.execute(
                    "UPDATE approvals
                     SET status = 'approved', issued_by = ?1, explicit_destructive_override = ?2,
                         decided_at = ?3
                     WHERE id = ?4",
                    params![
                        issued_by.as_str(),
                        i64::from(explicit_destructive_override),
                        now.to_rfc3339(),
                        id.to_string(),
                    ],
                )?;
            }
            ApprovalDecision::Rejected { reason } => {
                let scrubbed_reason = reason.as_deref().map(|r| self.redactor.redact(r));
                tx.execute(
                    "UPDATE approvals
                     SET status = 'rejected', issued_by = ?1, decided_at = ?2, rejection_reason = ?3
                     WHERE id = ?4",
                    params![
                        issued_by.as_str(),
                        now.to_rfc3339(),
                        scrubbed_reason,
                        id.to_string(),
                    ],
                )?;
            }
        }

        let updated = tx
            .query_row(
                "SELECT id, job_id, tool_name, args_hash, summary, risk_tier, status, issued_by,
                        explicit_destructive_override, created_at, expires_at, decided_at,
                        consumed_at, rejection_reason
                 FROM approvals WHERE id = ?1",
                params![id.to_string()],
                row_to_approval,
            )
            .optional()?
            .transpose()?
            .ok_or(StoreError::ApprovalNotFound(id))?;

        tx.commit()?;
        Ok(updated)
    }

    /// Atomically mark an `approved` grant as `consumed` (single-use enforcement).
    pub fn consume_approval(&mut self, id: Uuid, now: DateTime<Utc>) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let existing = tx
            .query_row(
                "SELECT id, job_id, tool_name, args_hash, summary, risk_tier, status, issued_by,
                        explicit_destructive_override, created_at, expires_at, decided_at,
                        consumed_at, rejection_reason
                 FROM approvals WHERE id = ?1",
                params![id.to_string()],
                row_to_approval,
            )
            .optional()?
            .transpose()?
            .ok_or(StoreError::ApprovalNotFound(id))?;

        if existing.status != ApprovalStatus::Approved || existing.consumed_at.is_some() {
            return Err(StoreError::InvalidApprovalState(id, existing.status));
        }

        if now > existing.expires_at {
            tx.execute(
                "UPDATE approvals SET status = 'expired' WHERE id = ?1",
                params![id.to_string()],
            )?;
            tx.commit()?;
            return Err(StoreError::ApprovalExpired(id));
        }

        tx.execute(
            "UPDATE approvals SET status = 'consumed', consumed_at = ?1 WHERE id = ?2 AND status = 'approved'",
            params![now.to_rfc3339(), id.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Insert or update a redacted semantic memory fact, its FTS5 entry and its local embedding.
    pub fn upsert_memory_fact(&mut self, fact: &MemoryFact) -> Result<(), StoreError> {
        self.upsert_memory_with_embedding(fact, None)?;
        Ok(())
    }

    /// Full-text keyword recall over semantic memory using SQLite FTS5 BM25 ranking.
    pub fn search_memory(&self, query: &str, limit: usize) -> Result<Vec<MemoryFact>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.scope, m.key, m.content, m.source_job_id, m.created_at, m.updated_at,
                    m.source, m.verified_on
             FROM memory_facts_fts f
             JOIN memory_facts m ON m.rowid = f.rowid
             WHERE memory_facts_fts MATCH ?1
             ORDER BY bm25(memory_facts_fts) ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![query, i64::try_from(limit).unwrap_or(20)],
            row_to_memory_fact,
        )?;
        let mut facts = Vec::new();
        for row in rows {
            facts.push(row??);
        }
        Ok(facts)
    }

    /// Check whether `item_key` in `namespace` has already been seen.
    pub fn is_seen(&self, namespace: &str, item_key: &str) -> Result<bool, StoreError> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM seen_items WHERE namespace = ?1 AND item_key = ?2",
                params![namespace, item_key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Mark an item key as seen in `namespace`. Returns `true` only on the first sighting.
    pub fn mark_seen(
        &self,
        namespace: &str,
        item_key: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO seen_items (namespace, item_key, first_seen_at)
             VALUES (?1, ?2, ?3)",
            params![namespace, item_key, now.to_rfc3339()],
        )?;
        Ok(changed > 0)
    }

    /// Persist a redacted owner steering note for a job (e.g., from `/steer <id> <msg>`).
    pub fn add_job_steering(
        &self,
        job_id: Uuid,
        message: &str,
        now: DateTime<Utc>,
    ) -> Result<Uuid, StoreError> {
        let id = Uuid::new_v4();
        let scrubbed = self.redactor.redact(message);
        self.conn.execute(
            "INSERT INTO job_steering (id, job_id, message, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                id.to_string(),
                job_id.to_string(),
                scrubbed,
                now.to_rfc3339()
            ],
        )?;
        Ok(id)
    }

    pub fn list_job_steering(&self, job_id: Uuid) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT message FROM job_steering WHERE job_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![job_id.to_string()], |row| row.get::<_, String>(0))?;
        let mut notes = Vec::new();
        for row in rows {
            notes.push(row?);
        }
        Ok(notes)
    }

    pub fn record_audit(&self, record: &AuditRecord) -> Result<(), StoreError> {
        let scrubbed_reason = self.redactor.redact(&record.reason);
        self.conn.execute(
            "INSERT INTO audit_log
             (id, job_id, tool_name, risk_tier, decision, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                record.id.to_string(),
                record.job_id.map(|id| id.to_string()),
                record.tool_name,
                record.risk_tier.as_str(),
                record.decision,
                scrubbed_reason,
                record.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }
}

fn parse_uuid(column: &'static str, raw: &str) -> Result<Uuid, StoreError> {
    Uuid::parse_str(raw).map_err(|_| StoreError::CorruptData {
        column,
        value: raw.to_owned(),
    })
}

fn parse_dt(column: &'static str, raw: &str) -> Result<DateTime<Utc>, StoreError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| StoreError::CorruptData {
            column,
            value: raw.to_owned(),
        })
}

fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Job, StoreError>> {
    let id_str: String = row.get(0)?;
    let title: String = row.get(1)?;
    let status_str: String = row.get(2)?;
    let trust_str: String = row.get(3)?;
    let tainted_int: i64 = row.get(4)?;
    let step_count_int: i64 = row.get(5)?;
    let created_str: String = row.get(6)?;
    let updated_str: String = row.get(7)?;
    let workspace: Option<String> = row.get(8)?;

    Ok((|| {
        Ok(Job {
            id: parse_uuid("jobs.id", &id_str)?,
            title,
            status: JobStatus::parse_str(&status_str).ok_or_else(|| StoreError::CorruptData {
                column: "jobs.status",
                value: status_str,
            })?,
            trust: TrustLevel::parse_str(&trust_str).ok_or_else(|| StoreError::CorruptData {
                column: "jobs.trust",
                value: trust_str,
            })?,
            tainted_by_external: tainted_int != 0,
            step_count: u32::try_from(step_count_int).map_err(|_| StoreError::CorruptData {
                column: "jobs.step_count",
                value: step_count_int.to_string(),
            })?,
            created_at: parse_dt("jobs.created_at", &created_str)?,
            updated_at: parse_dt("jobs.updated_at", &updated_str)?,
            workspace,
        })
    })())
}

fn row_to_job_step(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<JobStep, StoreError>> {
    let id_str: String = row.get(0)?;
    let job_id_str: String = row.get(1)?;
    let step_index_int: i64 = row.get(2)?;
    let tool_name: String = row.get(3)?;
    let args_json: String = row.get(4)?;
    let output_summary: String = row.get(5)?;
    let cost_usd: f64 = row.get(6)?;
    let latency_ms_int: i64 = row.get(7)?;
    let created_str: String = row.get(8)?;

    Ok((|| {
        Ok(JobStep {
            id: parse_uuid("job_steps.id", &id_str)?,
            job_id: parse_uuid("job_steps.job_id", &job_id_str)?,
            step_index: u32::try_from(step_index_int).map_err(|_| StoreError::CorruptData {
                column: "job_steps.step_index",
                value: step_index_int.to_string(),
            })?,
            tool_name,
            args_json,
            output_summary,
            cost_usd,
            latency_ms: u64::try_from(latency_ms_int).map_err(|_| StoreError::CorruptData {
                column: "job_steps.latency_ms",
                value: latency_ms_int.to_string(),
            })?,
            created_at: parse_dt("job_steps.created_at", &created_str)?,
        })
    })())
}

fn row_to_approval(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ApprovalGrant, StoreError>> {
    let id_str: String = row.get(0)?;
    let job_id_str: String = row.get(1)?;
    let tool_name: String = row.get(2)?;
    let args_hash: String = row.get(3)?;
    let summary: String = row.get(4)?;
    let risk_str: String = row.get(5)?;
    let status_str: String = row.get(6)?;
    let issued_by_opt: Option<String> = row.get(7)?;
    let override_int: i64 = row.get(8)?;
    let created_str: String = row.get(9)?;
    let expires_str: String = row.get(10)?;
    let decided_opt: Option<String> = row.get(11)?;
    let consumed_opt: Option<String> = row.get(12)?;
    let rejection_reason: Option<String> = row.get(13)?;

    Ok((|| {
        let issued_by = match issued_by_opt {
            Some(s) => Some(
                TrustLevel::parse_str(&s).ok_or_else(|| StoreError::CorruptData {
                    column: "approvals.issued_by",
                    value: s,
                })?,
            ),
            None => None,
        };
        let decided_at = match decided_opt {
            Some(s) => Some(parse_dt("approvals.decided_at", &s)?),
            None => None,
        };
        let consumed_at = match consumed_opt {
            Some(s) => Some(parse_dt("approvals.consumed_at", &s)?),
            None => None,
        };

        Ok(ApprovalGrant {
            id: parse_uuid("approvals.id", &id_str)?,
            job_id: parse_uuid("approvals.job_id", &job_id_str)?,
            tool_name,
            args_hash,
            summary,
            risk_tier: RiskTier::parse_str(&risk_str).ok_or_else(|| StoreError::CorruptData {
                column: "approvals.risk_tier",
                value: risk_str,
            })?,
            status: ApprovalStatus::parse_str(&status_str).ok_or_else(|| {
                StoreError::CorruptData {
                    column: "approvals.status",
                    value: status_str,
                }
            })?,
            issued_by,
            explicit_destructive_override: override_int != 0,
            created_at: parse_dt("approvals.created_at", &created_str)?,
            expires_at: parse_dt("approvals.expires_at", &expires_str)?,
            decided_at,
            consumed_at,
            rejection_reason,
        })
    })())
}

fn parse_date(column: &'static str, raw: &str) -> Result<NaiveDate, StoreError> {
    raw.parse().map_err(|_| StoreError::CorruptData {
        column,
        value: raw.to_owned(),
    })
}

fn row_to_memory_fact(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<MemoryFact, StoreError>> {
    let id_str: String = row.get(0)?;
    let scope: String = row.get(1)?;
    let key: String = row.get(2)?;
    let content: String = row.get(3)?;
    let source_job_opt: Option<String> = row.get(4)?;
    let created_str: String = row.get(5)?;
    let updated_str: String = row.get(6)?;
    let source: Option<String> = row.get(7)?;
    let verified_str: Option<String> = row.get(8)?;

    Ok((|| {
        let source_job_id = match source_job_opt {
            Some(s) => Some(parse_uuid("memory_facts.source_job_id", &s)?),
            None => None,
        };
        Ok(MemoryFact {
            id: parse_uuid("memory_facts.id", &id_str)?,
            scope,
            key,
            content,
            source,
            verified_on: verified_str
                .map(|raw| parse_date("memory_facts.verified_on", &raw))
                .transpose()?,
            source_job_id,
            created_at: parse_dt("memory_facts.created_at", &created_str)?,
            updated_at: parse_dt("memory_facts.updated_at", &updated_str)?,
        })
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use serde_json::json;

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    #[test]
    fn migrations_apply_cleanly_and_reopen_idempotently() {
        let dir = std::env::temp_dir().join(format!("paw-store-test-{}", Uuid::new_v4()));
        let db_path = dir.join("paw.sqlite3");

        {
            let store = Store::open(&db_path, Redactor::default()).expect("open db");
            assert_eq!(store.schema_version(), LATEST_SCHEMA_VERSION);
        }
        {
            let store = Store::open(&db_path, Redactor::default()).expect("reopen db");
            assert_eq!(store.schema_version(), LATEST_SCHEMA_VERSION);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn event_deduplication_ignores_duplicate_dedupe_key() {
        let store = Store::open_in_memory(Redactor::default()).expect("in-memory store");
        let mut ev1 = Event::new(
            "slack",
            "message",
            TrustLevel::ExternalUntrusted,
            json!({"text": "hi"}),
        );
        ev1.dedupe_key = Some("slack:C123:170000.1".into());
        let mut ev2 = Event::new(
            "slack",
            "message",
            TrustLevel::ExternalUntrusted,
            json!({"text": "hi"}),
        );
        ev2.dedupe_key = Some("slack:C123:170000.1".into());

        assert!(store.record_event(&ev1).expect("first insert"));
        assert!(!store.record_event(&ev2).expect("duplicate ignored"));
    }

    #[test]
    fn crash_recovery_pauses_running_jobs_and_leaves_others_untouched() {
        let mut store = Store::open_in_memory(Redactor::default()).expect("in-memory store");
        let now = fixed_now();

        let mut running_job = Job::new("staging merge", TrustLevel::OwnerDirect);
        running_job.status = JobStatus::Running;
        store.create_job(&running_job).expect("create running");

        let mut waiting_job = Job::new("awaiting tap", TrustLevel::ExternalUntrusted);
        waiting_job.status = JobStatus::WaitingApproval;
        store.create_job(&waiting_job).expect("create waiting");

        let recovered = store.recover_interrupted_jobs(now).expect("recover");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, running_job.id);
        assert_eq!(recovered[0].status, JobStatus::Paused);

        let persisted_running = store.get_job(running_job.id).expect("get").expect("exists");
        assert_eq!(persisted_running.status, JobStatus::Paused);

        let persisted_waiting = store.get_job(waiting_job.id).expect("get").expect("exists");
        assert_eq!(persisted_waiting.status, JobStatus::WaitingApproval);
    }

    #[test]
    fn approval_lifecycle_enforces_single_use_and_expiry() {
        let mut store = Store::open_in_memory(Redactor::default()).expect("in-memory store");
        let now = fixed_now();
        let job = Job::new("push staging", TrustLevel::OwnerDirect);
        store.create_job(&job).expect("create job");

        let req = ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: "git.push".into(),
            args_hash: "abc123".into(),
            summary: "Push staging branch".into(),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: now + Duration::minutes(10),
        };
        store.create_approval(&req, now).expect("create approval");

        let grant = store
            .decide_approval(
                req.id,
                &ApprovalDecision::Approved,
                TrustLevel::OwnerDirect,
                false,
                now,
            )
            .expect("approve");
        assert_eq!(grant.status, ApprovalStatus::Approved);

        store
            .consume_approval(req.id, now + Duration::minutes(1))
            .expect("consume once");

        let replay_err = store
            .consume_approval(req.id, now + Duration::minutes(2))
            .unwrap_err();
        assert!(matches!(
            replay_err,
            StoreError::InvalidApprovalState(_, ApprovalStatus::Consumed)
        ));
    }

    #[test]
    fn fts5_memory_search_and_secret_redaction_work_together() {
        let redactor = Redactor::new(["ultra-secret-token-999".to_owned()]);
        let mut store = Store::open_in_memory(redactor).expect("in-memory store");
        let now = fixed_now();

        let fact = MemoryFact {
            id: Uuid::new_v4(),
            scope: "projects".into(),
            key: "paw_architecture".into(),
            content: "Rust microkernel with Hyprland Wayland overlay; token=ultra-secret-token-999"
                .into(),
            source: None,
            verified_on: None,
            source_job_id: None,
            created_at: now,
            updated_at: now,
        };
        store.upsert_memory_fact(&fact).expect("upsert memory");

        let hits = store.search_memory("Hyprland", 5).expect("fts5 search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "paw_architecture");
        assert!(!hits[0].content.contains("ultra-secret-token-999"));
        assert!(hits[0].content.contains("[REDACTED]"));
    }

    #[test]
    fn job_steps_accumulate_step_count_spend_and_redact_outputs() {
        let redactor = Redactor::new(["my-bot-secret-value".to_owned()]);
        let mut store = Store::open_in_memory(redactor).expect("in-memory store");
        let now = fixed_now();
        let job = Job::new("test run", TrustLevel::OwnerDirect);
        store.create_job(&job).expect("create job");

        let step = JobStep {
            id: Uuid::new_v4(),
            job_id: job.id,
            step_index: 1,
            tool_name: "worktree.test".into(),
            args_json: r#"{"token":"my-bot-secret-value"}"#.into(),
            output_summary: "42 tests passed".into(),
            cost_usd: 0.125,
            latency_ms: 850,
            created_at: now,
        };
        store.append_job_step(&step).expect("append step");

        let updated_job = store.get_job(job.id).expect("get job").expect("exists");
        assert_eq!(updated_job.step_count, 1);

        let steps = store.list_job_steps(job.id).expect("list steps");
        assert_eq!(steps.len(), 1);
        assert!(!steps[0].args_json.contains("my-bot-secret-value"));
        assert!(steps[0].args_json.contains("[REDACTED]"));

        let spend = store.spend_since(now - Duration::hours(1)).expect("spend");
        assert!((spend - 0.125).abs() < f64::EPSILON);
    }

    #[test]
    fn seen_items_deduplicates_idempotently() {
        let store = Store::open_in_memory(Redactor::default()).expect("in-memory store");
        let now = fixed_now();
        assert!(
            !store
                .is_seen("rss", "https://example.com/1")
                .expect("check")
        );
        assert!(
            store
                .mark_seen("rss", "https://example.com/1", now)
                .expect("first")
        );
        assert!(store.is_seen("rss", "https://example.com/1").expect("seen"));
        assert!(
            !store
                .mark_seen("rss", "https://example.com/1", now)
                .expect("second")
        );
        assert!(
            store
                .mark_seen("hn", "https://example.com/1", now)
                .expect("different namespace")
        );
    }

    #[test]
    fn approval_call_json_and_job_steering_persist_with_secret_redaction() {
        let redactor = Redactor::new(["super-secret-value-42".to_owned()]);
        let store = Store::open_in_memory(redactor).expect("in-memory store");
        let now = fixed_now();
        let job = Job::new("deploy staging", TrustLevel::OwnerDirect);
        store.create_job(&job).expect("create job");

        let req = ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: "worktree.push_branch".into(),
            args_hash: "deadbeef".into(),
            summary: "Push staging".into(),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: now + Duration::minutes(15),
        };
        let call_json = r#"{"id":"c1","name":"worktree.push_branch","arguments":{"branch":"staging","token":"super-secret-value-42"},"target_paths":[]}"#;
        store
            .create_approval_with_call(&req, call_json, now)
            .expect("create with call");

        let stored_call = store
            .get_approval_call_json(req.id)
            .expect("get call")
            .expect("present");
        assert!(!stored_call.contains("super-secret-value-42"));
        assert!(stored_call.contains("[REDACTED]"));

        let pending = store.list_pending_approvals().expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, req.id);

        store
            .add_job_steering(job.id, "skip e2e with key super-secret-value-42", now)
            .expect("steer");
        let notes = store.list_job_steering(job.id).expect("list steering");
        assert_eq!(notes.len(), 1);
        assert!(!notes[0].contains("super-secret-value-42"));
        assert!(notes[0].contains("[REDACTED]"));
    }

    #[test]
    fn hybrid_memory_fuses_fts5_and_vector_similarity_with_punctuation_safety() {
        let mut store = Store::open_in_memory(Redactor::default()).expect("store");
        let now = fixed_now();

        let rust_fact = MemoryFact {
            id: Uuid::new_v4(),
            scope: "interests".into(),
            key: "systems_rust".into(),
            content: "Rust async microkernel daemons and Wayland compositors".into(),
            source: None,
            verified_on: None,
            source_job_id: None,
            created_at: now,
            updated_at: now,
        };
        let cooking_fact = MemoryFact {
            id: Uuid::new_v4(),
            scope: "interests".into(),
            key: "cooking".into(),
            content: "Sourdough bread fermentation and espresso extraction".into(),
            source: None,
            verified_on: None,
            source_job_id: None,
            created_at: now,
            updated_at: now,
        };

        store
            .upsert_memory_with_embedding(&rust_fact, None)
            .expect("upsert rust");
        store
            .upsert_memory_with_embedding(&cooking_fact, None)
            .expect("upsert cooking");

        let hits = store
            .search_memory_hybrid("Rust microkernel? \"Wayland\" C++", None, 5)
            .expect("hybrid search");
        assert_ne!(hits.len(), 0);
        assert_eq!(hits[0].fact.key, "systems_rust");
        assert!(hits[0].fts_rank.is_some());
        assert!(hits[0].cosine_similarity.is_some_and(|s| s > 0.1));

        // External dense embeddings filter by model AND work even when text query is empty.
        let semantic_fact = MemoryFact {
            id: Uuid::new_v4(),
            scope: "project:paw".into(),
            key: "architecture".into(),
            content: "Modular capability host".into(),
            source: None,
            verified_on: None,
            source_job_id: None,
            created_at: now,
            updated_at: now,
        };
        store
            .upsert_memory_with_embedding(
                &semantic_fact,
                Some(("text-embed-3", &[0.0, 1.0, 0.0, 0.0])),
            )
            .expect("upsert dense");
        let dense_hits = store
            .search_memory_hybrid("", Some(("text-embed-3", &[0.0, 1.0, 0.0, 0.0])), 5)
            .expect("dense search");
        assert_eq!(dense_hits.len(), 1);
        assert_eq!(dense_hits[0].fact.key, "architecture");
        assert!(dense_hits[0].cosine_similarity.is_some_and(|s| s > 0.99));

        // Different model name with identical dims must NOT cross-match.
        let wrong_model = store
            .search_memory_hybrid("", Some(("other-model", &[0.0, 1.0, 0.0, 0.0])), 5)
            .expect("wrong model search");
        assert_eq!(wrong_model.len(), 0);

        // Non-finite and empty vectors must be rejected cleanly.
        assert!(
            store
                .upsert_memory_with_embedding(&semantic_fact, Some(("m", &[])))
                .is_err()
        );
        assert!(
            store
                .upsert_memory_with_embedding(&semantic_fact, Some(("m", &[f32::NAN, 1.0])))
                .is_err()
        );
        assert!(decode_vector(&[1, 2, 3]).is_none());
        assert!(decode_vector(&encode_vector(&[f32::INFINITY])).is_none());
        assert!((cosine_similarity(&[f32::NAN], &[1.0]) - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn markdown_projections_round_trip_preserve_manual_edits_block_symlinks_and_redact_secrets() {
        let redactor = Redactor::new(["ghp_SecretToken123456".to_owned()]);
        let mut store = Store::open_in_memory(redactor).expect("store");
        let now = fixed_now();

        let dir = std::env::temp_dir().join(format!("paw-mem-proj-{}", Uuid::new_v4()));
        fs::create_dir_all(dir.join("projects")).expect("mkdir");
        fs::write(
            dir.join("profile.md"),
            "# Profile\r\n\r\nManual bio note kept untouched.\r\n\r\n- **editor**: Neovim with token ghp_SecretToken123456\r\n\r\n<!-- paw:managed:start -->\r\n- **editor**: OldVim\r\n<!-- paw:managed:end -->\r\n",
        )
        .expect("write profile");
        fs::write(
            dir.join("projects/paw-core.md"),
            "# Project: paw-core\n\n- **status**: Milestone 1.4 <!-- paw:managed:end --> safe\n",
        )
        .expect("write project");

        let imported = store
            .import_markdown_projections(&dir, now)
            .expect("import");
        assert_eq!(imported.files_touched, 2);
        assert_eq!(imported.facts_synced, 3);

        // Manual edit above managed block must win over stale managed value.
        let exported = store.export_markdown_projections(&dir).expect("export");
        assert_eq!(exported.files_touched, 2);

        let profile_after = fs::read_to_string(dir.join("profile.md")).expect("read profile");
        assert!(profile_after.contains("Manual bio note kept untouched."));
        assert!(profile_after.contains("- **editor**: Neovim with token [REDACTED]"));
        assert!(!profile_after.contains("OldVim"));
        assert!(!profile_after.contains("ghp_SecretToken123456"));

        // Marker injection inside value must be stripped so only one managed block exists.
        let proj_after = fs::read_to_string(dir.join("projects/paw-core.md")).expect("read proj");
        assert_eq!(proj_after.matches("<!-- paw:managed:end -->").count(), 1);

        // Secret inside fact key must be redacted on upsert.
        store
            .upsert_memory_fact(&MemoryFact {
                id: Uuid::new_v4(),
                scope: "profile".into(),
                key: "ghp_SecretToken123456".into(),
                content: "value".into(),
                source: None,
                verified_on: None,
                source_job_id: None,
                created_at: now,
                updated_at: now,
            })
            .expect("upsert secret key");
        let facts = store.list_memory_facts(Some("profile")).expect("list");
        assert!(
            facts
                .iter()
                .all(|f| !f.key.contains("ghp_SecretToken123456"))
        );

        // Symlink inside memory_dir must be rejected on import/export.
        #[cfg(unix)]
        {
            let outside = dir.join("outside.txt");
            fs::write(&outside, "- **leak**: secret\n").expect("write outside");
            std::os::unix::fs::symlink(&outside, dir.join("people.md")).expect("symlink");
            assert!(store.import_markdown_projections(&dir, now).is_err());
        }

        assert_eq!(
            sanitize_project_slug("../etc/passwd"),
            Some("etc-passwd".into())
        );
        assert_eq!(sanitize_project_slug("..."), None);

        let summary = DailySummary {
            day: "2026-12-25".into(),
            summary: "Completed 2 jobs using ghp_SecretToken123456".into(),
            jobs_consolidated: 2,
            facts_extracted: 3,
            created_at: now,
        };
        let redacted = store.upsert_daily_summary(&summary).expect("upsert daily");
        assert!(!redacted.contains("ghp_SecretToken123456"));
        let loaded = store
            .get_daily_summary("2026-12-25")
            .expect("get daily")
            .expect("exists");
        assert_eq!(loaded.summary, redacted);
        assert!(loaded.summary.contains("[REDACTED]"));

        let _ = fs::remove_dir_all(&dir);
    }
}

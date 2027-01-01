use rusqlite::Connection;

use crate::StoreError;

pub const LATEST_SCHEMA_VERSION: i64 = 4;

const MIGRATION_V1: &str = r"
CREATE TABLE IF NOT EXISTS events (
    id TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    trust TEXT NOT NULL,
    timestamp TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    dedupe_key TEXT UNIQUE
);
CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp DESC);

CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    trust TEXT NOT NULL,
    tainted_by_external INTEGER NOT NULL,
    step_count INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status, updated_at DESC);

CREATE TABLE IF NOT EXISTS job_steps (
    id TEXT PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    step_index INTEGER NOT NULL,
    tool_name TEXT NOT NULL,
    args_json TEXT NOT NULL,
    output_summary TEXT NOT NULL,
    cost_usd REAL NOT NULL DEFAULT 0.0,
    latency_ms INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_job_steps_job ON job_steps(job_id, step_index ASC);
CREATE INDEX IF NOT EXISTS idx_job_steps_created ON job_steps(created_at DESC);

CREATE TABLE IF NOT EXISTS approvals (
    id TEXT PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    tool_name TEXT NOT NULL,
    args_hash TEXT NOT NULL,
    summary TEXT NOT NULL,
    risk_tier TEXT NOT NULL,
    status TEXT NOT NULL,
    issued_by TEXT,
    explicit_destructive_override INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    decided_at TEXT,
    consumed_at TEXT,
    rejection_reason TEXT
);
CREATE INDEX IF NOT EXISTS idx_approvals_status ON approvals(status, expires_at ASC);

CREATE TABLE IF NOT EXISTS memory_facts (
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    key TEXT NOT NULL,
    content TEXT NOT NULL,
    source_job_id TEXT REFERENCES jobs(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(scope, key)
);

CREATE VIRTUAL TABLE IF NOT EXISTS memory_facts_fts USING fts5(
    scope,
    key,
    content,
    content='memory_facts',
    content_rowid='rowid'
);

CREATE TRIGGER IF NOT EXISTS memory_facts_ai AFTER INSERT ON memory_facts BEGIN
    INSERT INTO memory_facts_fts(rowid, scope, key, content)
    VALUES (new.rowid, new.scope, new.key, new.content);
END;

CREATE TRIGGER IF NOT EXISTS memory_facts_ad AFTER DELETE ON memory_facts BEGIN
    INSERT INTO memory_facts_fts(memory_facts_fts, rowid, scope, key, content)
    VALUES ('delete', old.rowid, old.scope, old.key, old.content);
END;

CREATE TRIGGER IF NOT EXISTS memory_facts_au AFTER UPDATE ON memory_facts BEGIN
    INSERT INTO memory_facts_fts(memory_facts_fts, rowid, scope, key, content)
    VALUES ('delete', old.rowid, old.scope, old.key, old.content);
    INSERT INTO memory_facts_fts(rowid, scope, key, content)
    VALUES (new.rowid, new.scope, new.key, new.content);
END;

CREATE TABLE IF NOT EXISTS seen_items (
    namespace TEXT NOT NULL,
    item_key TEXT NOT NULL,
    first_seen_at TEXT NOT NULL,
    PRIMARY KEY (namespace, item_key)
);

CREATE TABLE IF NOT EXISTS audit_log (
    id TEXT PRIMARY KEY,
    job_id TEXT,
    tool_name TEXT NOT NULL,
    risk_tier TEXT NOT NULL,
    decision TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_audit_log_created ON audit_log(created_at DESC);
";

const MIGRATION_V2: &str = r"
ALTER TABLE approvals ADD COLUMN call_json TEXT;

CREATE TABLE IF NOT EXISTS job_steering (
    id TEXT PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    message TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_job_steering_job ON job_steering(job_id, created_at ASC);
";

const MIGRATION_V3: &str = r"
CREATE TABLE IF NOT EXISTS memory_embeddings (
    fact_id TEXT PRIMARY KEY REFERENCES memory_facts(id) ON DELETE CASCADE,
    model TEXT NOT NULL,
    dims INTEGER NOT NULL,
    vector_blob BLOB NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_memory_embeddings_model_dims ON memory_embeddings(model, dims);

CREATE TABLE IF NOT EXISTS daily_summaries (
    day TEXT PRIMARY KEY,
    summary TEXT NOT NULL,
    jobs_consolidated INTEGER NOT NULL DEFAULT 0,
    facts_extracted INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
";

const MIGRATION_V4: &str = r"
ALTER TABLE memory_facts ADD COLUMN source TEXT;
ALTER TABLE memory_facts ADD COLUMN verified_on TEXT;
ALTER TABLE memory_facts ADD COLUMN in_file INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN workspace TEXT;

CREATE TABLE IF NOT EXISTS memory_fact_history (
    scope TEXT NOT NULL,
    key TEXT NOT NULL,
    content TEXT NOT NULL,
    replaced_on TEXT NOT NULL,
    in_file INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (scope, key, content)
);
";

pub fn apply_migrations(conn: &mut Connection) -> Result<i64, StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL
        );",
    )?;

    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;

    if current < 1 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_V1)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (1, datetime('now'))",
            [],
        )?;
        tx.commit()?;
    }

    if current < 2 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_V2)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (2, datetime('now'))",
            [],
        )?;
        tx.commit()?;
    }

    if current < 3 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_V3)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (3, datetime('now'))",
            [],
        )?;
        tx.commit()?;
    }

    if current < 4 {
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATION_V4)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (4, datetime('now'))",
            [],
        )?;
        tx.commit()?;
    }

    let final_version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;
    Ok(final_version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrading_from_v3_keeps_existing_facts() {
        let mut conn = Connection::open_in_memory().expect("conn");
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
             INSERT INTO schema_migrations VALUES (1, 'x'), (2, 'x'), (3, 'x');",
        )
        .expect("version table");
        for migration in [MIGRATION_V1, MIGRATION_V2, MIGRATION_V3] {
            conn.execute_batch(migration).expect("old schema");
        }
        conn.execute(
            "INSERT INTO memory_facts (id, scope, key, content, created_at, updated_at)
             VALUES ('a', 'profile', 'login', 'Connecting needs the VPN', 't', 't')",
            [],
        )
        .expect("old fact");

        assert_eq!(apply_migrations(&mut conn).expect("upgrade"), 4);
        assert_eq!(apply_migrations(&mut conn).expect("second run"), 4);

        let row: (String, Option<String>, Option<String>, i64) = conn
            .query_row(
                "SELECT content, source, verified_on, in_file FROM memory_facts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("fact kept");
        assert_eq!(row, ("Connecting needs the VPN".into(), None, None, 0));
    }
}

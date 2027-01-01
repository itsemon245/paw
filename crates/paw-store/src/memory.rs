use std::collections::HashMap;

use chrono::{DateTime, Utc};
use paw_core::MemoryFact;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::projections::is_file_backed_scope;
use crate::{Store, StoreError, parse_dt, parse_uuid, row_to_memory_fact};

/// Default vector dimension for the deterministic offline local embedder.
pub const LOCAL_EMBED_DIMS: usize = 128;
pub const LOCAL_EMBED_MODEL: &str = "local-hash-trigram-v1";
const RRF_K: f32 = 60.0;
const MAX_FTS_TOKENS: usize = 64;

/// One ranked match from hybrid FTS5 + vector cosine recall.
#[derive(Debug, Clone, PartialEq)]
pub struct HybridMemoryHit {
    pub fact: MemoryFact,
    pub rrf_score: f32,
    pub fts_rank: Option<usize>,
    pub cosine_similarity: Option<f32>,
}

/// Persisted nightly episodic consolidation summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailySummary {
    pub day: String,
    pub summary: String,
    pub jobs_consolidated: u64,
    pub facts_extracted: u64,
    pub created_at: DateTime<Utc>,
}

/// Compute a deterministic, L2-normalized local embedding over lowercased tokens and character trigrams.
///
/// Works 100% offline with zero external model dependencies and serves as the built-in fallback
/// when an external `embed` HTTP provider is not configured.
pub fn compute_local_embedding(text: &str) -> Vec<f32> {
    let mut vec = vec![0.0_f32; LOCAL_EMBED_DIMS];
    let normalized = text.to_lowercase();

    for token in normalized
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| t.len() >= 2)
    {
        add_hashed_feature(&mut vec, "tok:", token, 2.0);
        let chars: Vec<char> = token.chars().collect();
        if chars.len() >= 3 {
            for win in chars.windows(3) {
                let trigram: String = win.iter().collect();
                add_hashed_feature(&mut vec, "tri:", &trigram, 1.0);
            }
        }
    }

    let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm.is_finite() && norm > 0.0 {
        for v in &mut vec {
            *v /= norm;
        }
    }
    vec
}

fn add_hashed_feature(vec: &mut [f32], prefix: &str, feature: &str, weight: f32) {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    hasher.update(feature.as_bytes());
    let digest = hasher.finalize();
    let bucket = usize::from(u16::from_le_bytes([digest[0], digest[1]])) % vec.len();
    let sign = if digest[2] & 1 == 0 {
        1.0_f32
    } else {
        -1.0_f32
    };
    vec[bucket] += sign * weight;
}

pub fn encode_vector(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

pub fn decode_vector(bytes: &[u8]) -> Option<Vec<f32>> {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() || chunks.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let val = f32::from_le_bytes(*chunk);
        if !val.is_finite() {
            return None;
        }
        out.push(val);
    }
    Some(out)
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0_f32;
    let mut norm_a = 0.0_f32;
    let mut norm_b = 0.0_f32;
    for (x, y) in a.iter().zip(b.iter()) {
        if !x.is_finite() || !y.is_finite() {
            return 0.0;
        }
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if !denom.is_finite() || denom <= f32::EPSILON {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

/// Convert arbitrary user text into a bounded safe FTS5 OR-query that never fails on punctuation.
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .take(MAX_FTS_TOKENS)
        .map(|t| format!("\"{t}\""))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

fn validate_embedding_vector(vector: &[f32]) -> Result<(), StoreError> {
    if vector.is_empty() {
        return Err(StoreError::CorruptData {
            column: "memory_embeddings.vector_blob",
            value: "empty vector".into(),
        });
    }
    if vector.iter().any(|v| !v.is_finite()) {
        return Err(StoreError::CorruptData {
            column: "memory_embeddings.vector_blob",
            value: "non-finite float in vector".into(),
        });
    }
    Ok(())
}

impl Store {
    /// Atomically upsert a redacted memory fact AND persist its embedding vector.
    ///
    /// In file-backed scopes a changed value is kept as history, dated by `fact.updated_at`.
    pub fn upsert_memory_with_embedding(
        &mut self,
        fact: &MemoryFact,
        embedding: Option<(&str, &[f32])>,
    ) -> Result<Uuid, StoreError> {
        let scrubbed_scope = self.redactor.redact(&fact.scope);
        let scrubbed_key = self.redactor.redact(&fact.key);
        let scrubbed_content = self.redactor.redact(&fact.content);
        let scrubbed_source = fact.source.as_deref().map(|s| self.redactor.redact(s));

        let (model, vec_owned);
        let slice: &[f32] = if let Some((m, v)) = embedding {
            validate_embedding_vector(v)?;
            model = m;
            v
        } else {
            model = LOCAL_EMBED_MODEL;
            let text = format!("{scrubbed_scope} {scrubbed_key} {scrubbed_content}");
            vec_owned = compute_local_embedding(&text);
            &vec_owned
        };
        let blob = encode_vector(slice);
        let dims = i64::try_from(slice.len()).unwrap_or(0);

        let tx = self.conn.transaction()?;
        if is_file_backed_scope(&scrubbed_scope) {
            tx.execute(
                "INSERT INTO memory_fact_history (scope, key, content, replaced_on)
                 SELECT scope, key, content, ?4 FROM memory_facts
                 WHERE scope = ?1 AND key = ?2 AND content <> ?3
                 ON CONFLICT(scope, key, content) DO UPDATE SET
                   replaced_on = excluded.replaced_on,
                   in_file = 0",
                params![
                    scrubbed_scope,
                    scrubbed_key,
                    scrubbed_content,
                    fact.updated_at.date_naive().to_string(),
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO memory_facts
             (id, scope, key, content, source_job_id, created_at, updated_at, source, verified_on)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(scope, key) DO UPDATE SET
               content = excluded.content,
               source = excluded.source,
               verified_on = excluded.verified_on,
               source_job_id = excluded.source_job_id,
               updated_at = excluded.updated_at",
            params![
                fact.id.to_string(),
                scrubbed_scope,
                scrubbed_key,
                scrubbed_content,
                fact.source_job_id.map(|id| id.to_string()),
                fact.created_at.to_rfc3339(),
                fact.updated_at.to_rfc3339(),
                scrubbed_source,
                fact.verified_on.map(|d| d.to_string()),
            ],
        )?;
        let fact_id_str: String = tx.query_row(
            "SELECT id FROM memory_facts WHERE scope = ?1 AND key = ?2",
            params![scrubbed_scope, scrubbed_key],
            |row| row.get(0),
        )?;
        let fact_id = parse_uuid("memory_facts.id", &fact_id_str)?;
        tx.execute(
            "INSERT INTO memory_embeddings (fact_id, model, dims, vector_blob, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(fact_id) DO UPDATE SET
               model = excluded.model,
               dims = excluded.dims,
               vector_blob = excluded.vector_blob,
               updated_at = excluded.updated_at",
            params![
                fact_id.to_string(),
                model,
                dims,
                blob,
                fact.updated_at.to_rfc3339(),
            ],
        )?;
        tx.commit()?;
        Ok(fact_id)
    }

    /// Store or update a validated vector embedding for an existing memory fact.
    pub fn upsert_memory_embedding(
        &self,
        fact_id: Uuid,
        model: &str,
        vector: &[f32],
        updated_at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        validate_embedding_vector(vector)?;
        let blob = encode_vector(vector);
        let dims = i64::try_from(vector.len()).unwrap_or(0);
        self.conn.execute(
            "INSERT INTO memory_embeddings (fact_id, model, dims, vector_blob, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(fact_id) DO UPDATE SET
               model = excluded.model,
               dims = excluded.dims,
               vector_blob = excluded.vector_blob,
               updated_at = excluded.updated_at",
            params![
                fact_id.to_string(),
                model,
                dims,
                blob,
                updated_at.to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// List persisted memory facts, optionally filtered by exact `scope`.
    pub fn list_memory_facts(&self, scope: Option<&str>) -> Result<Vec<MemoryFact>, StoreError> {
        let mut facts = Vec::new();
        if let Some(s) = scope {
            let mut stmt = self.conn.prepare(
                "SELECT id, scope, key, content, source_job_id, created_at, updated_at,
                        source, verified_on
                 FROM memory_facts WHERE scope = ?1 ORDER BY key ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![s], row_to_memory_fact)?;
            for row in rows {
                facts.push(row??);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, scope, key, content, source_job_id, created_at, updated_at,
                        source, verified_on
                 FROM memory_facts ORDER BY scope ASC, key ASC, id ASC",
            )?;
            let rows = stmt.query_map([], row_to_memory_fact)?;
            for row in rows {
                facts.push(row??);
            }
        }
        Ok(facts)
    }

    /// Hybrid FTS5 BM25 + vector cosine similarity recall fused via Reciprocal Rank Fusion (RRF).
    ///
    /// When `query_embedding` is `None`, computes a deterministic local embedding (`LOCAL_EMBED_MODEL`).
    /// When `query_embedding` is `Some((model, vec))`, compares only against stored vectors from `model`
    /// with matching dimensions.
    pub fn search_memory_hybrid(
        &self,
        query: &str,
        query_embedding: Option<(&str, &[f32])>,
        limit: usize,
    ) -> Result<Vec<HybridMemoryHit>, StoreError> {
        if limit == 0 || (query.trim().is_empty() && query_embedding.is_none()) {
            return Ok(Vec::new());
        }

        let capped_limit = limit.min(100);
        let candidate_limit = capped_limit.saturating_mul(4).max(20);
        let mut fact_map: HashMap<Uuid, MemoryFact> = HashMap::new();
        let mut fts_ranks: HashMap<Uuid, usize> = HashMap::new();

        if let Some(fts_query) = sanitize_fts5_query(query) {
            let fts_hits = self.search_memory(&fts_query, candidate_limit)?;
            for (idx, fact) in fts_hits.into_iter().enumerate() {
                fts_ranks.insert(fact.id, idx + 1);
                fact_map.insert(fact.id, fact);
            }
        }

        let local_vec;
        let (target_model, query_vec): (&str, &[f32]) = if let Some((model, ext)) = query_embedding
        {
            validate_embedding_vector(ext)?;
            (model, ext)
        } else {
            local_vec = compute_local_embedding(query);
            (LOCAL_EMBED_MODEL, &local_vec)
        };

        let mut vec_scored: Vec<(Uuid, f32)> = Vec::new();
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.scope, m.key, m.content, m.source_job_id, m.created_at, m.updated_at,
                    m.source, m.verified_on, e.vector_blob
             FROM memory_facts m
             JOIN memory_embeddings e ON e.fact_id = m.id
             WHERE e.model = ?1 AND e.dims = ?2
             ORDER BY m.id ASC",
        )?;
        let expected_dims = i64::try_from(query_vec.len()).unwrap_or(0);
        let rows = stmt.query_map(params![target_model, expected_dims], |row| {
            let fact = row_to_memory_fact(row)?;
            let blob: Vec<u8> = row.get(9)?;
            Ok((fact, blob))
        })?;
        for row in rows {
            let (fact_res, blob) = row?;
            let fact = fact_res?;
            if let Some(stored) = decode_vector(&blob) {
                let sim = cosine_similarity(query_vec, &stored);
                if sim > 0.05 {
                    vec_scored.push((fact.id, sim));
                    fact_map.entry(fact.id).or_insert(fact);
                }
            }
        }
        vec_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut vec_ranks: HashMap<Uuid, (usize, f32)> = HashMap::new();
        for (idx, (id, sim)) in vec_scored.into_iter().take(candidate_limit).enumerate() {
            vec_ranks.insert(id, (idx + 1, sim));
        }

        let mut hits = Vec::with_capacity(fact_map.len());
        for (id, fact) in fact_map {
            let fts_rank = fts_ranks.get(&id).copied();
            let vec_entry = vec_ranks.get(&id).copied();
            let fts_rrf = fts_rank.map_or(0.0, |r| {
                1.0 / (RRF_K + f32::from(u16::try_from(r).unwrap_or(u16::MAX)))
            });
            let vec_rrf = vec_entry.map_or(0.0, |(r, _)| {
                1.0 / (RRF_K + f32::from(u16::try_from(r).unwrap_or(u16::MAX)))
            });
            let rrf_score = fts_rrf + vec_rrf;
            if rrf_score > 0.0 {
                hits.push(HybridMemoryHit {
                    fact,
                    rrf_score,
                    fts_rank,
                    cosine_similarity: vec_entry.map(|(_, sim)| sim),
                });
            }
        }

        hits.sort_by(|a, b| {
            b.rrf_score
                .total_cmp(&a.rrf_score)
                .then_with(|| a.fact.scope.cmp(&b.fact.scope))
                .then_with(|| a.fact.key.cmp(&b.fact.key))
                .then_with(|| a.fact.id.cmp(&b.fact.id))
        });
        hits.truncate(capped_limit);
        Ok(hits)
    }

    /// Persist or update a redacted nightly episodic summary for `day` (`YYYY-MM-DD`).
    /// Returns the redacted summary text actually stored.
    pub fn upsert_daily_summary(&self, summary: &DailySummary) -> Result<String, StoreError> {
        let scrubbed = self.redactor.redact(&summary.summary);
        self.conn.execute(
            "INSERT INTO daily_summaries (day, summary, jobs_consolidated, facts_extracted, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(day) DO UPDATE SET
               summary = excluded.summary,
               jobs_consolidated = excluded.jobs_consolidated,
               facts_extracted = excluded.facts_extracted,
               created_at = excluded.created_at",
            params![
                summary.day,
                scrubbed,
                i64::try_from(summary.jobs_consolidated).unwrap_or(i64::MAX),
                i64::try_from(summary.facts_extracted).unwrap_or(i64::MAX),
                summary.created_at.to_rfc3339(),
            ],
        )?;
        Ok(scrubbed)
    }

    pub fn get_daily_summary(&self, day: &str) -> Result<Option<DailySummary>, StoreError> {
        self.conn
            .query_row(
                "SELECT day, summary, jobs_consolidated, facts_extracted, created_at
                 FROM daily_summaries WHERE day = ?1",
                params![day],
                |row| {
                    let day_val: String = row.get(0)?;
                    let summary: String = row.get(1)?;
                    let jobs: i64 = row.get(2)?;
                    let facts: i64 = row.get(3)?;
                    let created_raw: String = row.get(4)?;
                    Ok((day_val, summary, jobs, facts, created_raw))
                },
            )
            .optional()?
            .map(|(day_val, summary, jobs, facts, created_raw)| {
                Ok(DailySummary {
                    day: day_val,
                    summary,
                    jobs_consolidated: u64::try_from(jobs).unwrap_or(0),
                    facts_extracted: u64::try_from(facts).unwrap_or(0),
                    created_at: parse_dt("daily_summaries.created_at", &created_raw)?,
                })
            })
            .transpose()
    }

    /// List jobs updated at or after `since` (used by nightly consolidation).
    pub fn list_jobs_since(&self, since: DateTime<Utc>) -> Result<Vec<paw_core::Job>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, status, trust, tainted_by_external, step_count, created_at, updated_at, workspace
             FROM jobs WHERE updated_at >= ?1 ORDER BY updated_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![since.to_rfc3339()], crate::row_to_job)?;
        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row??);
        }
        Ok(jobs)
    }
}

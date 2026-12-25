use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use paw_core::{MemoryFact, Redactor};
use uuid::Uuid;

use crate::{Store, StoreError};

const MANAGED_START: &str = "<!-- paw:managed:start -->";
const MANAGED_END: &str = "<!-- paw:managed:end -->";

/// Summary of a Markdown memory projection import/export cycle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectionSyncReport {
    pub files_touched: usize,
    pub facts_synced: usize,
}

/// Decoupled disk snapshot of Markdown facts read outside the SQLite lock.
#[derive(Debug, Clone, Default)]
pub struct ImportedProjectionBatch {
    pub files_touched: usize,
    pub facts: Vec<(String, String, String)>,
}

/// Sanitize a project slug into a safe single path component (`[a-z0-9_-]`).
pub fn sanitize_project_slug(raw: &str) -> Option<String> {
    let slug: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn sanitize_managed_token(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
        .replace(MANAGED_START, "")
        .replace(MANAGED_END, "")
        .trim()
        .to_owned()
}

fn find_managed_span(markdown: &str) -> Option<(usize, usize)> {
    let start = markdown.find(MANAGED_START)?;
    let search_from = start + MANAGED_START.len();
    let rel_end = markdown[search_from..].find(MANAGED_END)?;
    Some((start, search_from + rel_end + MANAGED_END.len()))
}

fn parse_fact_lines(section: &str) -> Vec<(String, String)> {
    let mut facts = Vec::new();
    for line in section.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("- **")
            .or_else(|| trimmed.strip_prefix("* **"))
        else {
            continue;
        };
        let Some((key, value)) = rest.split_once("**:") else {
            continue;
        };
        let key = sanitize_managed_token(key);
        let value = sanitize_managed_token(value);
        if !key.is_empty() && !value.is_empty() {
            facts.push((key, value));
        }
    }
    facts
}

/// Parse `- **key**: value` lines from a human-editable Markdown projection file.
///
/// Managed block facts are emitted first, followed by manual lines outside the managed block,
/// so owner edits outside the managed block always take precedence on upsert.
pub fn parse_markdown_facts(markdown: &str) -> Vec<(String, String)> {
    if let Some((start, end)) = find_managed_span(markdown) {
        let mut facts = parse_fact_lines(&markdown[start..end]);
        facts.extend(parse_fact_lines(&markdown[..start]));
        facts.extend(parse_fact_lines(&markdown[end..]));
        facts
    } else {
        parse_fact_lines(markdown)
    }
}

fn render_managed_section(facts: &[MemoryFact], newline: &str) -> String {
    let mut lines = Vec::with_capacity(facts.len() + 2);
    lines.push(MANAGED_START.to_owned());
    for fact in facts {
        let key = sanitize_managed_token(&fact.key);
        let content = sanitize_managed_token(&fact.content);
        if !key.is_empty() {
            lines.push(format!("- **{key}**: {content}"));
        }
    }
    lines.push(MANAGED_END.to_owned());
    lines.join(newline)
}

fn strip_managed_fact_lines(section: &str, keys: &BTreeSet<String>) -> String {
    let mut out = String::with_capacity(section.len());
    for line in section.split_inclusive('\n') {
        let trimmed = line.trim();
        let is_promoted = trimmed
            .strip_prefix("- **")
            .or_else(|| trimmed.strip_prefix("* **"))
            .and_then(|rest| rest.split_once("**:"))
            .is_some_and(|(k, _)| keys.contains(&sanitize_managed_token(k)));
        if !is_promoted {
            out.push_str(line);
        }
    }
    out
}

fn merge_with_existing_markdown(
    title: &str,
    existing: Option<&str>,
    facts: &[MemoryFact],
) -> String {
    let newline = existing.map_or("\n", |s| if s.contains("\r\n") { "\r\n" } else { "\n" });
    let managed = render_managed_section(facts, newline);
    let managed_keys: BTreeSet<String> = facts
        .iter()
        .map(|f| sanitize_managed_token(&f.key))
        .collect();

    if let Some(current) = existing {
        if let Some((start, end)) = find_managed_span(current) {
            let before = strip_managed_fact_lines(&current[..start], &managed_keys);
            let after = strip_managed_fact_lines(&current[end..], &managed_keys);
            let mut merged = format!("{before}{managed}{after}");
            if !merged.ends_with('\n') {
                merged.push_str(newline);
            }
            return merged;
        }
        let cleaned = strip_managed_fact_lines(current, &managed_keys);
        let trimmed = cleaned.trim_end();
        if !trimmed.is_empty() {
            return format!("{trimmed}{newline}{newline}{managed}{newline}");
        }
    }
    format!("# {title}{newline}{newline}{managed}{newline}")
}

fn reject_symlink(path: &Path) -> Result<(), StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(StoreError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to follow symlink at {}", path.display()),
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StoreError::Io(err)),
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    reject_symlink(dir)?;
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    reject_symlink(dir)?;
    Ok(())
}

fn read_existing_if_present(path: &Path) -> Result<Option<String>, StoreError> {
    reject_symlink(path)?;
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StoreError::Io(err)),
    }
}

fn atomic_write_private(path: &Path, content: &str) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    reject_symlink(path)?;
    let tmp = path.with_extension(format!("md.tmp.{}", Uuid::new_v4()));
    let write_res = (|| -> io::Result<()> {
        use std::io::Write;
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(StoreError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(StoreError::Io(err));
    }
    Ok(())
}

fn projection_files(memory_dir: &Path) -> Result<Vec<(String, PathBuf)>, StoreError> {
    reject_symlink(memory_dir)?;
    let mut targets = vec![
        ("profile".to_owned(), memory_dir.join("profile.md")),
        ("interests".to_owned(), memory_dir.join("interests.md")),
        ("people".to_owned(), memory_dir.join("people.md")),
    ];
    let projects_dir = memory_dir.join("projects");
    reject_symlink(&projects_dir)?;
    if projects_dir.is_dir() {
        let mut entries: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(&projects_dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_symlink() {
                return Err(StoreError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing to follow symlink at {}", path.display()),
                )));
            }
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            {
                entries.push(path);
            }
        }
        entries.sort();
        for path in entries {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && let Some(slug) = sanitize_project_slug(stem)
            {
                targets.push((format!("project:{slug}"), path));
            }
        }
    }
    Ok(targets)
}

/// Read human-editable Markdown projection files from disk without holding any SQLite lock.
pub fn read_markdown_projections_from_disk(
    memory_dir: &Path,
) -> Result<ImportedProjectionBatch, StoreError> {
    let mut batch = ImportedProjectionBatch::default();
    if !memory_dir.exists() {
        return Ok(batch);
    }

    for (scope, path) in projection_files(memory_dir)? {
        let Some(raw) = read_existing_if_present(&path)? else {
            continue;
        };
        let pairs = parse_markdown_facts(&raw);
        if !pairs.is_empty() {
            batch.files_touched += 1;
            for (key, content) in pairs {
                batch.facts.push((scope.clone(), key, content));
            }
        }
    }
    Ok(batch)
}

/// Write redacted Markdown projections to disk without holding any SQLite lock.
pub fn write_markdown_projections_to_disk(
    memory_dir: &Path,
    all_facts: Vec<MemoryFact>,
    redactor: &Redactor,
) -> Result<ProjectionSyncReport, StoreError> {
    ensure_private_dir(memory_dir)?;
    let mut by_scope: BTreeMap<String, Vec<MemoryFact>> = BTreeMap::new();
    for mut fact in all_facts {
        fact.scope = redactor.redact(&fact.scope);
        fact.key = redactor.redact(&fact.key);
        fact.content = redactor.redact(&fact.content);
        if let Some(raw_slug) = fact.scope.strip_prefix("project:")
            && let Some(slug) = sanitize_project_slug(raw_slug)
        {
            by_scope
                .entry(format!("project:{slug}"))
                .or_default()
                .push(fact);
        } else {
            by_scope.entry(fact.scope.clone()).or_default().push(fact);
        }
    }

    let mut report = ProjectionSyncReport::default();
    for (scope, filename, title) in [
        ("profile", "profile.md", "Profile"),
        ("interests", "interests.md", "Interests"),
        ("people", "people.md", "People"),
    ] {
        if let Some(facts) = by_scope.get(scope) {
            let path = memory_dir.join(filename);
            let existing = read_existing_if_present(&path)?;
            let rendered = merge_with_existing_markdown(title, existing.as_deref(), facts);
            atomic_write_private(&path, &redactor.redact(&rendered))?;
            report.files_touched += 1;
            report.facts_synced += facts.len();
        }
    }

    for (scope, facts) in &by_scope {
        if let Some(slug) = scope.strip_prefix("project:") {
            let path = memory_dir.join("projects").join(format!("{slug}.md"));
            let existing = read_existing_if_present(&path)?;
            let title = format!("Project: {slug}");
            let rendered = merge_with_existing_markdown(&title, existing.as_deref(), facts);
            atomic_write_private(&path, &redactor.redact(&rendered))?;
            report.files_touched += 1;
            report.facts_synced += facts.len();
        }
    }

    Ok(report)
}

impl Store {
    /// Apply a pre-read Markdown projection batch into SQLite (redacting secrets and updating embeddings).
    pub fn apply_imported_projections(
        &mut self,
        batch: &ImportedProjectionBatch,
        now: DateTime<Utc>,
    ) -> Result<ProjectionSyncReport, StoreError> {
        let mut facts_synced = 0;
        for (scope, key, content) in &batch.facts {
            let fact = MemoryFact {
                id: Uuid::new_v4(),
                scope: scope.clone(),
                key: key.clone(),
                content: content.clone(),
                source_job_id: None,
                created_at: now,
                updated_at: now,
            };
            self.upsert_memory_with_embedding(&fact, None)?;
            facts_synced += 1;
        }
        Ok(ProjectionSyncReport {
            files_touched: batch.files_touched,
            facts_synced,
        })
    }

    /// Import human-edited Markdown projections (`profile.md`, `interests.md`, `people.md`,
    /// `projects/*.md`) into `memory_facts` + embeddings (redacting secrets before persistence).
    pub fn import_markdown_projections(
        &mut self,
        memory_dir: &Path,
        now: DateTime<Utc>,
    ) -> Result<ProjectionSyncReport, StoreError> {
        let batch = read_markdown_projections_from_disk(memory_dir)?;
        self.apply_imported_projections(&batch, now)
    }

    /// Export redacted semantic facts into human-editable Markdown projections under `memory_dir`,
    /// preserving any manual notes outside the `<!-- paw:managed:start/end -->` block.
    pub fn export_markdown_projections(
        &self,
        memory_dir: &Path,
    ) -> Result<ProjectionSyncReport, StoreError> {
        let all_facts = self.list_memory_facts(None)?;
        write_markdown_projections_to_disk(memory_dir, all_facts, &self.redactor)
    }

    /// Clone the store's secret redactor for out-of-lock projection writes.
    pub fn redactor(&self) -> Redactor {
        self.redactor.clone()
    }
}

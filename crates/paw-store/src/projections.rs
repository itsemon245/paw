use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use paw_core::{MemoryFact, Redactor};
use rusqlite::params;
use uuid::Uuid;

use crate::{Store, StoreError, parse_date};

const MARK_FACT_IN_FILE: &str =
    "UPDATE memory_facts SET in_file = 1 WHERE scope = ?1 AND key = ?2 AND in_file = 0";
const MANAGED_START: &str = "<!-- paw:managed:start -->";
const MANAGED_END: &str = "<!-- paw:managed:end -->";

/// Summary of a Markdown memory projection import/export cycle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectionSyncReport {
    pub files_touched: usize,
    pub facts_synced: usize,
    /// Scopes left unwritten because their file changed after it was read.
    pub skipped_scopes: BTreeSet<String>,
}

/// An earlier value of a fact and the day it was replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacedValue {
    pub replaced_on: NaiveDate,
    pub content: String,
}

/// One `- **key**: value` line with its indented `source`, `verified` and `replaced` details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedFact {
    pub key: String,
    pub content: String,
    pub source: Option<String>,
    pub verified_on: Option<NaiveDate>,
    pub replaced: Vec<ReplacedValue>,
}

/// A current fact together with its earlier values, ready to be written to Markdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactRecord {
    pub fact: MemoryFact,
    pub replaced: Vec<ReplacedValue>,
}

/// Decoupled disk snapshot of Markdown facts read outside the `SQLite` lock.
#[derive(Debug, Clone, Default)]
pub struct ImportedProjectionBatch {
    /// False when the memory folder was absent, so missing facts must not be treated as removed.
    pub folder_found: bool,
    pub files_touched: usize,
    /// Scope and fact, in file order. A later entry for the same key overrides an earlier one.
    pub facts: Vec<(String, ImportedFact)>,
    /// Each scope's file as it was read, so a later write can tell whether the owner changed it.
    files: BTreeMap<String, (PathBuf, String)>,
}

/// Whether facts in `scope` have a Markdown file as their master copy.
pub(crate) fn is_file_backed_scope(scope: &str) -> bool {
    matches!(scope, "profile" | "interests" | "people") || project_scope(scope).is_some()
}

/// The canonical form of a `project:<name>` scope, or `None` if no file can be named after it.
fn project_scope(scope: &str) -> Option<String> {
    let slug = sanitize_project_slug(scope.strip_prefix("project:")?)?;
    Some(format!("project:{slug}"))
}

/// Sanitize a project slug into a safe single path component: letters, digits, `-` and `_`.
pub fn sanitize_project_slug(raw: &str) -> Option<String> {
    let slug: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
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

fn parse_fact_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    let (key, value) = trimmed
        .strip_prefix("- **")
        .or_else(|| trimmed.strip_prefix("* **"))?
        .split_once("**:")?;
    Some((sanitize_managed_token(key), sanitize_managed_token(value)))
}

enum FactDetail {
    Source(String),
    Verified(NaiveDate),
    Replaced(ReplacedValue),
}

fn parse_fact_detail(line: &str) -> Option<FactDetail> {
    if !line.starts_with([' ', '\t']) {
        return None;
    }
    let (label, value) = line.trim().strip_prefix("- ")?.split_once(':')?;
    let value = sanitize_managed_token(value);
    if value.is_empty() {
        return None;
    }
    match label.split_once(' ') {
        None if label == "source" => Some(FactDetail::Source(value)),
        None if label == "verified" => value.parse().ok().map(FactDetail::Verified),
        Some(("replaced", day)) => Some(FactDetail::Replaced(ReplacedValue {
            replaced_on: day.trim().parse().ok()?,
            content: value,
        })),
        _ => None,
    }
}

fn parse_fact_lines(section: &str) -> Vec<ImportedFact> {
    let mut facts: Vec<ImportedFact> = Vec::new();
    let mut inside_fact = false;
    for line in section.lines() {
        if let Some((key, content)) = parse_fact_line(line) {
            inside_fact = !key.is_empty() && !content.is_empty();
            if inside_fact {
                facts.push(ImportedFact {
                    key,
                    content,
                    source: None,
                    verified_on: None,
                    replaced: Vec::new(),
                });
            }
        } else if !line.starts_with([' ', '\t']) {
            inside_fact = false;
        } else if inside_fact
            && let Some(fact) = facts.last_mut()
            && let Some(detail) = parse_fact_detail(line)
        {
            match detail {
                FactDetail::Source(source) => fact.source = Some(source),
                FactDetail::Verified(day) => fact.verified_on = Some(day),
                FactDetail::Replaced(value) => fact.replaced.push(value),
            }
        }
    }
    facts
}

/// Parse facts from a human-editable Markdown memory file.
///
/// Managed block facts are emitted first, followed by manual lines outside the managed block,
/// so owner edits outside the managed block always take precedence on import.
pub fn parse_markdown_facts(markdown: &str) -> Vec<ImportedFact> {
    if let Some((start, end)) = find_managed_span(markdown) {
        let mut facts = parse_fact_lines(&markdown[start..end]);
        facts.extend(parse_fact_lines(&markdown[..start]));
        facts.extend(parse_fact_lines(&markdown[end..]));
        facts
    } else {
        parse_fact_lines(markdown)
    }
}

fn render_managed_section(records: &[FactRecord], newline: &str) -> String {
    let mut lines = vec![MANAGED_START.to_owned()];
    for FactRecord { fact, replaced } in records {
        let key = sanitize_managed_token(&fact.key);
        if key.is_empty() {
            continue;
        }
        let content = sanitize_managed_token(&fact.content);
        lines.push(format!("- **{key}**: {content}"));
        if let Some(source) = &fact.source {
            lines.push(format!("  - source: {}", sanitize_managed_token(source)));
        }
        if let Some(day) = fact.verified_on {
            lines.push(format!("  - verified: {day}"));
        }
        for value in replaced {
            let content = sanitize_managed_token(&value.content);
            lines.push(format!("  - replaced {}: {content}", value.replaced_on));
        }
    }
    lines.push(MANAGED_END.to_owned());
    lines.join(newline)
}

fn strip_managed_fact_lines(section: &str, keys: &BTreeSet<String>, redactor: &Redactor) -> String {
    let mut out = String::with_capacity(section.len());
    let mut inside_promoted = false;
    for line in section.split_inclusive('\n') {
        if let Some((key, value)) = parse_fact_line(line) {
            inside_promoted =
                !value.is_empty() && keys.contains(&sanitize_managed_token(&redactor.redact(&key)));
            if inside_promoted {
                continue;
            }
        } else if !line.starts_with([' ', '\t']) {
            inside_promoted = false;
        } else if inside_promoted && parse_fact_detail(line).is_some() {
            continue;
        }
        out.push_str(line);
    }
    out
}

/// Lines of a managed section that are neither facts nor their details, such as an owner's note.
fn unmanaged_lines(managed: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut inside_fact = false;
    for line in managed.lines() {
        if let Some((key, value)) = parse_fact_line(line) {
            inside_fact = !key.is_empty() && !value.is_empty();
            if inside_fact {
                continue;
            }
        } else if !line.starts_with([' ', '\t']) {
            inside_fact = false;
        } else if inside_fact && parse_fact_detail(line).is_some() {
            continue;
        }
        if !line.trim().is_empty() && !line.contains(MANAGED_START) && !line.contains(MANAGED_END) {
            lines.push(line);
        }
    }
    lines
}

fn merge_with_existing_markdown(
    title: &str,
    existing: Option<&str>,
    facts: &[FactRecord],
    redactor: &Redactor,
) -> String {
    let newline = existing.map_or("\n", |s| if s.contains("\r\n") { "\r\n" } else { "\n" });
    let managed = render_managed_section(facts, newline);
    let managed_keys: BTreeSet<String> = facts
        .iter()
        .map(|r| sanitize_managed_token(&r.fact.key))
        .collect();

    if let Some(current) = existing {
        if let Some((start, end)) = find_managed_span(current) {
            let before = strip_managed_fact_lines(&current[..start], &managed_keys, redactor);
            let after = strip_managed_fact_lines(&current[end..], &managed_keys, redactor);
            let mut merged = format!("{before}{managed}{after}");
            let misplaced = unmanaged_lines(&current[start..end]);
            if !misplaced.is_empty() {
                let notes = misplaced.join(newline);
                merged = format!("{}{newline}{newline}{notes}", merged.trim_end());
            }
            if !merged.ends_with('\n') {
                merged.push_str(newline);
            }
            return merged;
        }
        let cleaned = strip_managed_fact_lines(current, &managed_keys, redactor);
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

pub(crate) fn read_existing_if_present(path: &Path) -> Result<Option<String>, StoreError> {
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
        let mut by_scope: BTreeMap<String, PathBuf> = BTreeMap::new();
        for path in entries {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && let Some(slug) = sanitize_project_slug(stem)
                && let Some(first) = by_scope.insert(format!("project:{slug}"), path.clone())
            {
                return Err(StoreError::DuplicateProjectFiles {
                    first,
                    second: path,
                });
            }
        }
        targets.extend(by_scope);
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
    batch.folder_found = true;

    for (scope, path) in projection_files(memory_dir)? {
        let Some(raw) = read_existing_if_present(&path)? else {
            continue;
        };
        let facts = parse_markdown_facts(&raw);
        if !facts.is_empty() {
            batch.files_touched += 1;
            batch
                .facts
                .extend(facts.into_iter().map(|fact| (scope.clone(), fact)));
        }
        batch.files.insert(scope, (path, raw));
    }
    Ok(batch)
}

/// Write redacted Markdown projections to disk without holding any SQLite lock.
///
/// A file that differs from what `last_read` saw was edited meanwhile, so it is left alone and
/// reported in `skipped_scopes`. The next pass reads that edit first.
pub fn write_markdown_projections_to_disk(
    memory_dir: &Path,
    all_facts: &[FactRecord],
    last_read: &ImportedProjectionBatch,
    redactor: &Redactor,
) -> Result<ProjectionSyncReport, StoreError> {
    ensure_private_dir(memory_dir)?;
    let mut by_scope: BTreeMap<String, Vec<FactRecord>> = BTreeMap::new();
    for record in all_facts {
        let mut record = record.clone();
        let fact = &mut record.fact;
        fact.scope = redactor.redact(&fact.scope);
        fact.key = redactor.redact(&fact.key);
        fact.content = redactor.redact(&fact.content);
        if is_file_backed_scope(&fact.scope) {
            let scope = project_scope(&fact.scope).unwrap_or_else(|| fact.scope.clone());
            by_scope.entry(scope).or_default().push(record);
        }
    }

    let existing_paths: BTreeMap<String, PathBuf> =
        projection_files(memory_dir)?.into_iter().collect();
    let mut report = ProjectionSyncReport::default();
    for (scope, facts) in &by_scope {
        let (file_name, title) = match scope.strip_prefix("project:") {
            Some(slug) => (format!("projects/{slug}.md"), format!("Project: {slug}")),
            None => (format!("{scope}.md"), capitalized(scope)),
        };
        let path = existing_paths
            .get(scope)
            .cloned()
            .unwrap_or_else(|| memory_dir.join(file_name));
        let existing = read_existing_if_present(&path)?;
        let unchanged = match last_read.files.get(scope) {
            Some((read_path, text)) => *read_path == path && existing.as_ref() == Some(text),
            None => existing.is_none(),
        };
        if !unchanged {
            report.skipped_scopes.insert(scope.clone());
            continue;
        }
        let rendered = merge_with_existing_markdown(&title, existing.as_deref(), facts, redactor);
        atomic_write_private(&path, &redactor.redact(&rendered))?;
        report.files_touched += 1;
        report.facts_synced += facts.len();
    }

    Ok(report)
}

fn capitalized(word: &str) -> String {
    let mut letters = word.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

impl Store {
    /// Make the index match a pre-read snapshot of the Markdown files, redacting secrets.
    ///
    /// Facts that were in a file before and no longer are get removed from the index. Facts that
    /// never reached a file are kept, so the next export can write them.
    pub fn apply_imported_projections(
        &mut self,
        batch: &ImportedProjectionBatch,
        now: DateTime<Utc>,
    ) -> Result<ProjectionSyncReport, StoreError> {
        let report = ProjectionSyncReport {
            files_touched: batch.files_touched,
            facts_synced: batch.facts.len(),
            skipped_scopes: BTreeSet::new(),
        };
        if !batch.folder_found {
            return Ok(report);
        }

        let mut incoming: BTreeMap<(String, String), ImportedFact> = BTreeMap::new();
        let mut written_as: HashMap<(String, String), &str> = HashMap::new();
        for (scope, raw) in &batch.facts {
            let mut fact = self.redact_imported_fact(raw);
            let mut id = (self.redactor.redact(scope), fact.key.clone());
            // Different keys can look the same once their secrets are hidden; number the later ones.
            for number in 2.. {
                if written_as.get(&id).is_none_or(|key| *key == raw.key) {
                    break;
                }
                id.1 = format!("{}-{number}", fact.key);
            }
            written_as.insert(id.clone(), &raw.key);
            if let Some(overridden) = incoming.remove(&id) {
                fact.replaced.extend(overridden.replaced);
            }
            incoming.insert(id, fact);
        }
        let existing: HashMap<(String, String), MemoryFact> = self
            .list_memory_facts(None)?
            .into_iter()
            .map(|fact| ((fact.scope.clone(), fact.key.clone()), fact))
            .collect();
        let mut unwritten_history = self.load_fact_history(true)?;

        for ((scope, key), fact) in &incoming {
            let id = (scope.clone(), key.clone());
            let current = existing.get(&id);
            let content_changed = current.is_some_and(|c| c.content != fact.content);
            let last_replaced = unwritten_history
                .remove(&id)
                .unwrap_or_default()
                .iter()
                .chain(&fact.replaced)
                .map(|value| value.replaced_on)
                .chain(content_changed.then(|| now.date_naive()))
                .max();
            let verified_on = fact
                .verified_on
                .filter(|day| last_replaced.is_none_or(|replaced| *day >= replaced));
            let unchanged = current.is_some_and(|c| {
                !content_changed && c.source == fact.source && c.verified_on == verified_on
            });
            if !unchanged {
                self.upsert_memory_with_embedding(
                    &MemoryFact {
                        id: Uuid::new_v4(),
                        scope: scope.clone(),
                        key: key.clone(),
                        content: fact.content.clone(),
                        source: fact.source.clone(),
                        verified_on,
                        source_job_id: None,
                        created_at: now,
                        updated_at: now,
                    },
                    None,
                )?;
            }
        }
        self.mirror_file_membership(&incoming)?;
        Ok(report)
    }

    fn redact_imported_fact(&self, fact: &ImportedFact) -> ImportedFact {
        ImportedFact {
            key: self.redactor.redact(&fact.key),
            content: self.redactor.redact(&fact.content),
            source: fact.source.as_deref().map(|s| self.redactor.redact(s)),
            verified_on: fact.verified_on,
            replaced: fact
                .replaced
                .iter()
                .map(|value| ReplacedValue {
                    replaced_on: value.replaced_on,
                    content: self.redactor.redact(&value.content),
                })
                .collect(),
        }
    }

    /// Record what the files contain now and drop index rows whose line was removed from a file.
    fn mirror_file_membership(
        &mut self,
        incoming: &BTreeMap<(String, String), ImportedFact>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let previously_in_file = {
            let mut stmt = tx.prepare("SELECT scope, key FROM memory_facts WHERE in_file = 1")?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<(String, String)>, _>>()?
        };
        for id in previously_in_file {
            if !incoming.contains_key(&id) {
                tx.execute(
                    "DELETE FROM memory_facts WHERE scope = ?1 AND key = ?2",
                    params![id.0, id.1],
                )?;
            }
        }
        {
            let mut mark_fact = tx.prepare(MARK_FACT_IN_FILE)?;
            for (scope, key) in incoming.keys() {
                mark_fact.execute(params![scope, key])?;
            }
        }

        tx.execute(
            "UPDATE memory_fact_history SET in_file = 2 WHERE in_file = 1",
            [],
        )?;
        {
            let mut mark_history = tx.prepare(
                "INSERT INTO memory_fact_history (scope, key, content, replaced_on, in_file)
                 VALUES (?1, ?2, ?3, ?4, 1)
                 ON CONFLICT(scope, key, content) DO UPDATE SET
                   replaced_on = CASE WHEN in_file = 0
                     THEN MAX(replaced_on, excluded.replaced_on)
                     ELSE excluded.replaced_on END,
                   in_file = 1",
            )?;
            for ((scope, key), fact) in incoming {
                for value in &fact.replaced {
                    mark_history.execute(params![
                        scope,
                        key,
                        value.content,
                        value.replaced_on.to_string()
                    ])?;
                }
            }
        }
        tx.execute(
            "DELETE FROM memory_fact_history WHERE in_file = 2 OR NOT EXISTS (
                 SELECT 1 FROM memory_facts f
                 WHERE f.scope = memory_fact_history.scope AND f.key = memory_fact_history.key
             )",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record that `records` were written to files, so deleting their line later forgets them.
    ///
    /// Scopes the write skipped stay unmarked.
    pub fn mark_exported(
        &mut self,
        records: &[FactRecord],
        written: &ProjectionSyncReport,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        {
            let mut mark_fact = tx.prepare(MARK_FACT_IN_FILE)?;
            let mut mark_history = tx.prepare(
                "UPDATE memory_fact_history SET in_file = 1
                 WHERE scope = ?1 AND key = ?2 AND content = ?3 AND in_file = 0",
            )?;
            for FactRecord { fact, replaced } in records {
                let redacted = self.redactor.redact(&fact.scope);
                let scope = project_scope(&redacted).unwrap_or(redacted);
                if !is_file_backed_scope(&scope) || written.skipped_scopes.contains(&scope) {
                    continue;
                }
                mark_fact.execute(params![fact.scope, fact.key])?;
                for value in replaced {
                    mark_history.execute(params![fact.scope, fact.key, value.content])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn load_fact_history(
        &self,
        only_unwritten: bool,
    ) -> Result<HashMap<(String, String), Vec<ReplacedValue>>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT scope, key, content, replaced_on FROM memory_fact_history
             WHERE in_file = 0 OR NOT ?1
             ORDER BY replaced_on DESC, content ASC",
        )?;
        let rows = stmt.query_map([only_unwritten], |row| {
            Ok((
                (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut history: HashMap<(String, String), Vec<ReplacedValue>> = HashMap::new();
        for row in rows {
            let (id, content, day) = row?;
            history.entry(id).or_default().push(ReplacedValue {
                replaced_on: parse_date("memory_fact_history.replaced_on", &day)?,
                content,
            });
        }
        Ok(history)
    }

    /// Earlier values of one fact, newest first. They are never returned by recall or search.
    pub fn fact_history(&self, scope: &str, key: &str) -> Result<Vec<ReplacedValue>, StoreError> {
        Ok(self
            .load_fact_history(false)?
            .remove(&(scope.to_owned(), key.to_owned()))
            .unwrap_or_default())
    }

    /// Every current fact with its earlier values, for writing Markdown files outside the lock.
    pub fn list_fact_records(&self) -> Result<Vec<FactRecord>, StoreError> {
        let mut history = self.load_fact_history(false)?;
        Ok(self
            .list_memory_facts(None)?
            .into_iter()
            .map(|fact| FactRecord {
                replaced: history
                    .remove(&(fact.scope.clone(), fact.key.clone()))
                    .unwrap_or_default(),
                fact,
            })
            .collect())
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
        &mut self,
        memory_dir: &Path,
    ) -> Result<ProjectionSyncReport, StoreError> {
        let last_read = read_markdown_projections_from_disk(memory_dir)?;
        let all_facts = self.list_fact_records()?;
        let report =
            write_markdown_projections_to_disk(memory_dir, &all_facts, &last_read, &self.redactor)?;
        self.mark_exported(&all_facts, &report)?;
        Ok(report)
    }

    /// Clone the store's secret redactor for out-of-lock projection writes.
    pub fn redactor(&self) -> Redactor {
        self.redactor.clone()
    }
}

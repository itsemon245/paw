use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use paw_core::PawConfig;

const MAX_AGENTS_MD_BYTES: usize = 12_000;

/// Narrow central allowlist for unavoidable lint suppressions in production `src/` files.
/// Format: `(repo_relative_path, trimmed_attribute_substring, reason)`.
const SUPPRESSION_ALLOWLIST: &[(&str, &str, &str)] = &[];

const REQUIRED_SYMLINKS: &[(&str, &str)] = &[
    ("CLAUDE.md", "AGENTS.md"),
    ("GEMINI.md", "AGENTS.md"),
    (".claude", ".agents"),
    (".gemini", ".agents"),
];

const REQUIRED_PROTECTED_PATHS: &[&str] = &[
    "crates/paw-policy",
    "crates/paw-harness",
    "deploy",
    ".agents",
    ".githooks",
    "~/.ssh",
];

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn repo_root() -> Result<PathBuf, Box<dyn std::error::Error>> {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "paw-harness must live under crates/paw-harness".into())
}

fn collect_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) -> TestResult {
    if !dir.exists() {
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        entries.push(entry?);
    }
    entries.sort_by_key(fs::DirEntry::path);

    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "target" | "node_modules") {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_files(&path, ext, out)?;
        } else if file_type.is_file() && path.extension().and_then(|s| s.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    Ok(())
}

fn list_subdirs(dir: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn rel_unix(root: &Path, path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let rel = path.strip_prefix(root)?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

fn production_rust_files(root: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut files = Vec::new();
    for group in ["crates", "plugins"] {
        let group_dir = root.join(group);
        for name in list_subdirs(&group_dir)? {
            collect_files(&group_dir.join(name).join("src"), "rs", &mut files)?;
        }
    }
    Ok(files)
}

fn non_test_lines(source: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    for (idx, line) in source.lines().enumerate() {
        if line.trim() == "#[cfg(test)]" {
            break;
        }
        out.push((idx + 1, line));
    }
    out
}

fn extract_dep_names(manifest: &toml::Value, table_name: &str) -> BTreeSet<String> {
    manifest
        .get(table_name)
        .and_then(toml::Value::as_table)
        .map_or_default(|table| table.keys().cloned().collect())
}

fn read_manifest_deps(
    root: &Path,
    rel: &str,
) -> Result<(BTreeSet<String>, BTreeSet<String>), Box<dyn std::error::Error>> {
    let raw = fs::read_to_string(root.join(rel))?;
    let parsed: toml::Value = toml::from_str(&raw)?;
    Ok((
        extract_dep_names(&parsed, "dependencies"),
        extract_dep_names(&parsed, "dev-dependencies"),
    ))
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = end;
    }
    false
}

fn extract_markdown_links(text: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        while let Some(open) = rest.find("](") {
            let after = &rest[open + 2..];
            if let Some(close) = after.find(')') {
                let target = after[..close].trim();
                if !target.is_empty() {
                    links.push(target.to_owned());
                }
                rest = &after[close + 1..];
            } else {
                break;
            }
        }
    }
    links
}

#[test]
fn rule_01_no_unallowlisted_lint_suppressions_in_production_src() -> TestResult {
    let root = repo_root()?;
    let mut violations = Vec::new();

    for path in production_rust_files(&root)? {
        let rel = rel_unix(&root, &path)?;
        let source = fs::read_to_string(&path)?;

        for (line_no, line) in non_test_lines(&source) {
            let trimmed = line.trim();
            let is_suppression = trimmed.starts_with("#[allow(")
                || trimmed.starts_with("#![allow(")
                || trimmed.starts_with("#[expect(")
                || trimmed.starts_with("#![expect(")
                || (trimmed.starts_with("#[cfg_attr(") && trimmed.contains("allow("));

            if !is_suppression {
                continue;
            }

            let allowlisted =
                SUPPRESSION_ALLOWLIST
                    .iter()
                    .any(|(allowed_file, allowed_attr, _)| {
                        *allowed_file == rel && trimmed.contains(allowed_attr)
                    });
            if !allowlisted {
                violations.push(format!(
                    "{rel}:{line_no}: unallowlisted suppression `{trimmed}`"
                ));
            }
        }
    }

    // Only `paw-cli` may override workspace `print_stdout` lints in Cargo.toml.
    for group in ["crates", "plugins"] {
        let group_dir = root.join(group);
        for name in list_subdirs(&group_dir)? {
            let manifest_path = group_dir.join(&name).join("Cargo.toml");
            let rel = rel_unix(&root, &manifest_path)?;
            let raw = fs::read_to_string(&manifest_path)?;
            let parsed: toml::Value = toml::from_str(&raw)?;

            let uses_workspace_lints = parsed
                .get("lints")
                .and_then(|l| l.get("workspace"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);

            if !uses_workspace_lints && rel != "crates/paw-cli/Cargo.toml" {
                violations.push(format!(
                    "{rel}: crate must inherit `[lints] workspace = true` (only crates/paw-cli may override print_stdout)"
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Rule 01 (suppression lockdown) failed:\n{}",
        violations.join("\n")
    );
    Ok(())
}

#[test]
fn rule_02_strict_microkernel_crate_boundaries() -> TestResult {
    let root = repo_root()?;
    let mut violations = Vec::new();

    let workspace_raw = fs::read_to_string(root.join("Cargo.toml"))?;
    let workspace_toml: toml::Value = toml::from_str(&workspace_raw)?;
    let members: BTreeSet<String> = workspace_toml
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .ok_or("missing workspace.members")?
        .iter()
        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
        .collect();

    for group in ["crates", "plugins"] {
        for dir_name in list_subdirs(&root.join(group))? {
            let member = format!("{group}/{dir_name}");
            if !members.contains(&member) {
                violations.push(format!(
                    "{member}: missing from root Cargo.toml workspace.members"
                ));
            }
        }
    }

    let (core_deps, core_dev_deps) = read_manifest_deps(&root, "crates/paw-core/Cargo.toml")?;
    for dep in core_deps.union(&core_dev_deps) {
        if dep.starts_with("paw-") {
            violations.push(format!(
                "crates/paw-core/Cargo.toml: paw-core cannot depend on workspace crate `{dep}`"
            ));
        }
    }

    let (policy_deps, policy_dev_deps) = read_manifest_deps(&root, "crates/paw-policy/Cargo.toml")?;
    for dep in policy_deps.union(&policy_dev_deps) {
        if dep.starts_with("paw-") && dep != "paw-core" {
            violations.push(format!(
                "crates/paw-policy/Cargo.toml: protected security kernel may only depend on paw-core, found `{dep}`"
            ));
        }
    }

    let (daemon_deps, _) = read_manifest_deps(&root, "crates/paw-daemon/Cargo.toml")?;
    for dep in &daemon_deps {
        if dep.starts_with("paw-plugin-") {
            violations.push(format!(
                "crates/paw-daemon/Cargo.toml: core daemon must not hard-depend on plugin `{dep}`"
            ));
        }
    }

    for plugin in list_subdirs(&root.join("plugins"))? {
        let rel = format!("plugins/{plugin}/Cargo.toml");
        let (deps, dev_deps) = read_manifest_deps(&root, &rel)?;
        for dep in deps.union(&dev_deps) {
            if dep.starts_with("paw-") && dep != "paw-core" {
                violations.push(format!(
                    "{rel}: plugin may depend only on paw-core among workspace crates, found `{dep}`"
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Rule 02 (crate boundaries) failed:\n{}",
        violations.join("\n")
    );
    Ok(())
}

#[test]
fn rule_03_comment_shortcut_and_poc_hygiene() -> TestResult {
    let root = repo_root()?;
    let mut violations = Vec::new();
    let forbidden_markers = ["TODO", "FIXME", "HACK", "XXX", "WORKAROUND"];

    for path in production_rust_files(&root)? {
        let rel = rel_unix(&root, &path)?;
        let source = fs::read_to_string(&path)?;

        for (line_no, line) in non_test_lines(&source) {
            let trimmed = line.trim();

            if trimmed.starts_with("// ---")
                || trimmed.starts_with("// ===")
                || trimmed.starts_with("// ###")
                || trimmed.starts_with("/* ***")
            {
                violations.push(format!(
                    "{rel}:{line_no}: forbidden ASCII divider banner `{trimmed}`"
                ));
            }

            if let Some(comment_idx) = line.find("//") {
                let comment_body = &line[comment_idx + 2..];
                for marker in forbidden_markers {
                    if contains_word(comment_body, marker) {
                        violations.push(format!(
                            "{rel}:{line_no}: forbidden shortcut marker `{marker}` in production comment"
                        ));
                    }
                }
            }
        }
    }

    let mut all_rs = Vec::new();
    collect_files(&root, "rs", &mut all_rs)?;
    for path in all_rs {
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with("poc_")
        {
            violations.push(format!(
                "{}: open-hole PoC test file must not be committed (invert and rename once fixed)",
                rel_unix(&root, &path)?
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Rule 03 (comment/shortcut/PoC hygiene) failed:\n{}",
        violations.join("\n")
    );
    Ok(())
}

#[test]
fn rule_04a_agent_symlinks_and_workspace_parity() -> TestResult {
    let root = repo_root()?;
    let mut violations = Vec::new();

    let agents_bytes = fs::read(root.join("AGENTS.md"))?;
    if agents_bytes.len() > MAX_AGENTS_MD_BYTES {
        violations.push(format!(
            "AGENTS.md is {} bytes, exceeding cap of {MAX_AGENTS_MD_BYTES} bytes",
            agents_bytes.len()
        ));
    }
    let agents_md = String::from_utf8(agents_bytes)?;

    for (link_name, expected_target) in REQUIRED_SYMLINKS {
        let link_path = root.join(link_name);
        match fs::read_link(&link_path) {
            Ok(actual) => {
                if actual.to_string_lossy() != *expected_target {
                    violations.push(format!(
                        "{link_name}: symlink points to `{}` instead of `{expected_target}`",
                        actual.display()
                    ));
                }
            }
            Err(_) => {
                violations.push(format!(
                    "{link_name}: missing required symlink -> `{expected_target}`"
                ));
            }
        }
    }

    for group in ["crates", "plugins"] {
        for name in list_subdirs(&root.join(group))? {
            let token = format!("`{name}`");
            if !agents_md.contains(&token) {
                violations.push(format!(
                    "AGENTS.md: missing workspace entry {token} (for {group}/{name})"
                ));
            }
        }
    }

    let makefile = fs::read_to_string(root.join("Makefile"))?;
    for target in [
        "verify",
        "fmt",
        "clippy",
        "rules",
        "test",
        "self-check",
        "install-hooks",
    ] {
        let make_cmd = format!("`make {target}`");
        if !agents_md.contains(&make_cmd) {
            violations.push(format!("AGENTS.md: missing command {make_cmd}"));
        }
        let target_decl = format!("\n{target}:");
        let starts_with_target = makefile.starts_with(&format!("{target}:"));
        if !starts_with_target && !makefile.contains(&target_decl) {
            violations.push(format!("Makefile: missing target `{target}:`"));
        }
    }

    assert!(
        violations.is_empty(),
        "Rule 04a (agent symlinks & workspace parity) failed:\n{}",
        violations.join("\n")
    );
    Ok(())
}

fn has_frontmatter_key(text: &str, key: &str) -> bool {
    let prefix = format!("{key}:");
    text.strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .is_some_and(|(fm, _)| {
            fm.lines().any(|line| {
                line.trim_start()
                    .strip_prefix(&prefix)
                    .is_some_and(|v| !v.trim().is_empty())
            })
        })
}

#[test]
fn rule_04b_rules_frontmatter_markdown_links_and_example_config() -> TestResult {
    let root = repo_root()?;
    let mut violations = Vec::new();
    let agents_md = fs::read_to_string(root.join("AGENTS.md"))?;

    let mut rule_files = Vec::new();
    collect_files(&root.join(".agents/rules"), "md", &mut rule_files)?;
    assert!(
        !rule_files.is_empty(),
        ".agents/rules must contain rule markdown files"
    );

    for rule_path in &rule_files {
        let rel = rel_unix(&root, rule_path)?;
        let text = fs::read_to_string(rule_path)?;
        if !has_frontmatter_key(&text, "description") {
            violations.push(format!(
                "{rel}: missing YAML frontmatter with non-empty `description:`"
            ));
        }
        if let Some(filename) = rule_path.file_name().and_then(|n| n.to_str())
            && !agents_md.contains(filename)
        {
            violations.push(format!(
                "AGENTS.md: missing link to `.agents/rules/{filename}`"
            ));
        }
    }

    let mut skill_files = Vec::new();
    collect_files(&root.join(".agents/skills"), "md", &mut skill_files)?;
    assert!(
        !skill_files.is_empty(),
        ".agents/skills must contain skill markdown files"
    );
    for skill_path in &skill_files {
        let rel = rel_unix(&root, skill_path)?;
        let text = fs::read_to_string(skill_path)?;
        if !has_frontmatter_key(&text, "name") || !has_frontmatter_key(&text, "description") {
            violations.push(format!(
                "{rel}: missing YAML frontmatter with non-empty `name:` and `description:`"
            ));
        }
        if !agents_md.contains(&rel) {
            violations.push(format!("AGENTS.md: missing link to `{rel}`"));
        }
    }

    let mut md_files = vec![root.join("AGENTS.md"), root.join("README.md")];
    collect_files(&root.join("docs"), "md", &mut md_files)?;
    md_files.extend(rule_files);
    md_files.extend(skill_files);
    for md_path in md_files {
        let rel = rel_unix(&root, &md_path)?;
        let Some(parent) = md_path.parent() else {
            continue;
        };
        let text = fs::read_to_string(&md_path)?;
        for target in extract_markdown_links(&text) {
            if target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with('#')
                || target.starts_with("mailto:")
            {
                continue;
            }
            let file_part = target.split('#').next().unwrap_or("");
            if file_part.is_empty() {
                continue;
            }
            if !parent.join(file_part).exists() {
                violations.push(format!("{rel}: broken relative markdown link `{target}`"));
            }
        }
    }

    let example_raw = fs::read_to_string(root.join("config.example.toml"))?;
    if let Err(err) = PawConfig::parse_and_resolve(&example_raw, |_| None) {
        violations.push(format!("config.example.toml: failed validation: {err}"));
    }

    assert!(
        violations.is_empty(),
        "Rule 04b (rules frontmatter, markdown links & config example) failed:\n{}",
        violations.join("\n")
    );
    Ok(())
}

#[test]
fn rule_05_protected_paths_cover_security_kernel_and_harness() -> TestResult {
    let root = repo_root()?;
    let default_cfg = PawConfig::default();
    let example_raw = fs::read_to_string(root.join("config.example.toml"))?;
    let example_cfg = PawConfig::parse_and_resolve(&example_raw, |_| None)?;

    let mut violations = Vec::new();
    for required in REQUIRED_PROTECTED_PATHS {
        if !default_cfg
            .policy
            .protected_paths
            .iter()
            .any(|p| p == required)
        {
            violations.push(format!(
                "PawConfig::default().policy.protected_paths missing `{required}`"
            ));
        }
        if !example_cfg
            .policy
            .protected_paths
            .iter()
            .any(|p| p == required)
        {
            violations.push(format!(
                "config.example.toml policy.protected_paths missing `{required}`"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Rule 05 (protected path parity) failed:\n{}",
        violations.join("\n")
    );
    Ok(())
}

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use paw_core::Redactor;
use paw_store::{RecallAudience, RecallRequest, Store, WORKSPACES_FILE, Workspaces};
use serde::Deserialize;

/// A private file of real past questions and the facts that should be recalled for them.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    #[serde(rename = "case")]
    cases: Vec<RecallCase>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallCase {
    id: String,
    prompt: String,
    /// Facts that must be recalled, as `scope/key`. Empty means nothing may be recalled.
    expect: Vec<String>,
    /// Facts that must not be recalled.
    #[serde(default)]
    forbid: Vec<String>,
    /// Workspace the question is asked in, as with `paw run --workspace`.
    #[serde(default)]
    workspace: Option<String>,
    /// Set by the owner once the expected facts are checked.
    #[serde(default)]
    confirmed: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct CaseResult {
    id: String,
    confirmed: bool,
    recalled: Vec<String>,
    problems: Vec<String>,
}

fn check_case(case: &RecallCase, recalled: &[String], known: &BTreeSet<String>) -> Vec<String> {
    let mut problems = Vec::new();
    for expected in &case.expect {
        if !known.contains(expected) {
            problems.push(format!("unknown fact `{expected}`"));
        } else if !recalled.contains(expected) {
            problems.push(format!("missed `{expected}`"));
        }
    }
    for fact in recalled {
        if case.expect.is_empty() || case.forbid.contains(fact) {
            problems.push(format!("should not recall `{fact}`"));
        }
    }
    problems
}

fn evaluate(cases_path: &Path, memory_dir: &Path, limit: usize) -> Result<Vec<CaseResult>> {
    let raw = std::fs::read_to_string(cases_path)
        .with_context(|| format!("failed to read cases from {}", cases_path.display()))?;
    let file: CaseFile = toml::from_str(&raw)
        .with_context(|| format!("invalid case file {}", cases_path.display()))?;
    if file.cases.is_empty() {
        bail!("{} contains no cases", cases_path.display());
    }

    let mut store = Store::open_in_memory(Redactor::default())?;
    store.import_markdown_projections(memory_dir, Utc::now())?;
    let known: BTreeSet<String> = store
        .list_memory_facts(None)?
        .iter()
        .map(|fact| format!("{}/{}", fact.scope, fact.key))
        .collect();
    if known.is_empty() {
        bail!("no facts found in {}", memory_dir.display());
    }

    let workspaces = Workspaces::load(memory_dir)?;
    for case in &file.cases {
        if let Some(name) = case
            .workspace
            .as_deref()
            .filter(|name| !workspaces.contains(name))
        {
            bail!(
                "case `{}`: workspace `{name}` is not in {WORKSPACES_FILE}",
                case.id
            );
        }
    }

    file.cases
        .iter()
        .map(|case| {
            let recalled: Vec<String> = store
                .recall(&RecallRequest {
                    prompt: &case.prompt,
                    audience: RecallAudience::Owner,
                    workspace: case.workspace.as_deref(),
                    workspaces: &workspaces,
                    limit,
                })?
                .iter()
                .map(|fact| format!("{}/{}", fact.scope, fact.key))
                .collect();
            Ok(CaseResult {
                id: case.id.clone(),
                confirmed: case.confirmed,
                problems: check_case(case, &recalled, &known),
                recalled,
            })
        })
        .collect()
}

/// Score recall against `cases_path` using a throwaway index, and fail if fewer than `min_pass` pass.
pub fn run(
    cases_path: &Path,
    memory_dir: &Path,
    limit: usize,
    min_pass: Option<usize>,
) -> Result<()> {
    let results = evaluate(cases_path, memory_dir, limit)?;
    for result in &results {
        if result.problems.is_empty() {
            println!("PASS  {}", result.id);
        } else {
            println!("FAIL  {}: {}", result.id, result.problems.join("; "));
            println!("      recalled: {}", result.recalled.join(", "));
        }
    }
    let passed = results.iter().filter(|r| r.problems.is_empty()).count();
    let confirmed = results.iter().filter(|r| r.confirmed).count();
    println!(
        "{passed}/{} cases passed; {confirmed} confirmed by the owner",
        results.len()
    );
    let required = min_pass.unwrap_or(results.len());
    if passed < required {
        bail!("{passed} cases passed, {required} required");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn setup(cases: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("paw-memory-eval-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("projects")).expect("mkdir");
        std::fs::write(
            dir.join("projects/shop.md"),
            "- **staging**: Staging access needs the VPN\n- **invoices**: Invoices are sent monthly\n",
        )
        .expect("write facts");
        std::fs::write(dir.join("workspaces.toml"), "company = [\"shop\"]\n")
            .expect("write workspaces");
        let cases_path = dir.join("cases.toml");
        std::fs::write(&cases_path, cases).expect("write cases");
        (dir, cases_path)
    }

    #[test]
    fn reports_hits_misses_forbidden_and_unknown_facts() {
        let (dir, cases) = setup(
            r#"
[[case]]
id = "hit"
prompt = "how do I access shop staging?"
expect = ["project:shop/staging"]
forbid = ["project:shop/invoices"]
confirmed = true

[[case]]
id = "miss"
prompt = "how do I access shop staging?"
expect = ["project:shop/invoices"]

[[case]]
id = "forbidden"
prompt = "how do I access shop staging?"
expect = []

[[case]]
id = "forbidden-extra"
prompt = "shop staging access and invoices sent monthly"
expect = ["project:shop/staging"]
forbid = ["project:shop/invoices"]

[[case]]
id = "unknown"
prompt = "how do I access shop staging?"
expect = ["project:shop/typo"]

[[case]]
id = "workspace"
prompt = "how do I access staging?"
workspace = "company"
expect = ["project:shop/staging"]

[[case]]
id = "no-workspace"
prompt = "how do I access staging?"
expect = []

[[case]]
id = "nothing"
prompt = "book a dentist"
expect = []
"#,
        );
        let results = evaluate(&cases, &dir, 5).expect("evaluate");
        let problems: Vec<(&str, &[String])> = results
            .iter()
            .map(|r| (r.id.as_str(), r.problems.as_slice()))
            .collect();
        assert_eq!(
            problems,
            [
                ("hit", [].as_slice()),
                ("miss", &["missed `project:shop/invoices`".to_owned()]),
                (
                    "forbidden",
                    &["should not recall `project:shop/staging`".to_owned()]
                ),
                (
                    "forbidden-extra",
                    &["should not recall `project:shop/invoices`".to_owned()]
                ),
                ("unknown", &["unknown fact `project:shop/typo`".to_owned()]),
                ("workspace", &[]),
                ("no-workspace", &[]),
                ("nothing", &[]),
            ]
        );
        assert!(results[0].confirmed && !results[1].confirmed);

        assert!(run(&cases, &dir, 5, Some(4)).is_ok());
        assert!(run(&cases, &dir, 5, Some(5)).is_err());
        assert!(run(&cases, &dir, 5, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_empty_memory_and_malformed_cases() {
        let (dir, cases) = setup("[[case]]\nid = \"a\"\nprompt = \"staging\"\nexpect = []\n");
        assert!(evaluate(&cases, &dir.join("missing"), 5).is_err());
        std::fs::write(
            &cases,
            "[[case]]\nid = \"a\"\nprompt = \"x\"\nexpects = []\n",
        )
        .expect("write typo");
        assert!(evaluate(&cases, &dir, 5).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

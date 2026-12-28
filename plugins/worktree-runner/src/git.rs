use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use paw_core::{PluginError, Redactor, expand_tilde};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tracing::warn;

const MAX_CAPTURED_OUTPUT_BYTES: usize = 16_384;

/// Single verification command executed inside an isolated worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyCommandConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_cmd_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_cmd_timeout_secs() -> u64 {
    300
}

/// Captured output of a single verification command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCheckResult {
    pub command: String,
    pub passed: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub output_excerpt: String,
}

/// Validate that `requested_path` resolves canonically to one of the explicitly configured `allowed_repos`.
pub fn validate_allowed_repo(
    requested_path: &str,
    allowed_repos: &[String],
) -> Result<PathBuf, PluginError> {
    if requested_path.trim().is_empty() {
        return Err(PluginError::InvalidInput(
            "repository path cannot be empty".into(),
        ));
    }
    let expanded = PathBuf::from(expand_tilde(requested_path));
    let canonical_target = fs::canonicalize(&expanded).map_err(|err| {
        PluginError::NotAllowed(format!(
            "repository `{requested_path}` cannot be resolved: {err}"
        ))
    })?;

    for allowed in allowed_repos {
        let allowed_expanded = PathBuf::from(expand_tilde(allowed));
        if let Ok(canonical_allowed) = fs::canonicalize(&allowed_expanded)
            && canonical_target == canonical_allowed
        {
            return Ok(canonical_target);
        }
    }

    Err(PluginError::NotAllowed(format!(
        "repository `{}` is not listed in policy.allowed_repos",
        canonical_target.display()
    )))
}

/// Reject git option injection, revspec metacharacters, and `git-check-ref-format` violations.
pub fn validate_git_ref_name(name: &str, field: &str) -> Result<(), PluginError> {
    let trimmed = name.trim();
    let has_forbidden_char = trimmed.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, ':' | '~' | '^' | '?' | '*' | '[' | '+' | '\\')
    });
    let has_bad_segment = trimmed.split('/').any(|seg| {
        seg.is_empty()
            || seg.starts_with('.')
            || seg.ends_with('.')
            || Path::new(seg)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
    });

    if trimmed.is_empty()
        || trimmed != name
        || trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.contains("@{")
        || has_forbidden_char
        || has_bad_segment
    {
        return Err(PluginError::InvalidInput(format!(
            "unsafe git {field} `{name}`"
        )));
    }
    Ok(())
}

/// Validate a job ID string used as a single path segment under `<state_dir>/worktrees/<job_id>/`.
pub fn validate_job_segment(job_id: &str) -> Result<(), PluginError> {
    if job_id.is_empty()
        || job_id.len() > 64
        || !job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(PluginError::InvalidInput(format!(
            "invalid worktree job_id segment `{job_id}`"
        )));
    }
    Ok(())
}

/// Check whether `raw_path` touches any protected kernel path or secret file pattern.
pub fn is_protected_or_secret_path(raw_path: &str, protected_paths: &[String]) -> bool {
    let norm = normalize_rel_path(raw_path);
    if is_secret_path(&norm) {
        return true;
    }
    for protected in protected_paths {
        let norm_protected = normalize_rel_path(protected);
        if !norm_protected.is_empty() && matches_prefix(&norm, &norm_protected) {
            return true;
        }
    }
    false
}

fn normalize_rel_path(raw: &str) -> String {
    let unified = raw.trim().replace('\\', "/");
    let leading_tilde = unified.starts_with("~/") || unified == "~";
    let leading_slash = unified.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in unified.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(last) = stack.last()
                && *last != ".."
                && *last != "~"
            {
                stack.pop();
                continue;
            }
            if !leading_slash && !leading_tilde {
                stack.push("..");
            }
            continue;
        }
        stack.push(seg);
    }
    let joined = stack.join("/");
    if leading_slash {
        format!("/{joined}")
    } else {
        joined
    }
}

fn matches_prefix(path: &str, prefix: &str) -> bool {
    if path == prefix {
        return true;
    }
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn is_secret_path(norm: &str) -> bool {
    let file_name = norm.rsplit('/').next().unwrap_or(norm);
    if matches_prefix(norm, "~/.ssh")
        || matches_prefix(norm, ".ssh")
        || norm.contains("/.ssh/")
        || norm.ends_with("/.ssh")
    {
        return true;
    }
    if matches_prefix(norm, "secrets") || norm.contains("/secrets/") || norm.ends_with("/secrets") {
        return true;
    }
    if file_name == "config.local.toml" {
        return true;
    }
    if (file_name == ".env" || file_name.starts_with(".env.")) && file_name != ".env.example" {
        return true;
    }
    Path::new(file_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pem") || ext.eq_ignore_ascii_case("key"))
}

/// RAII safety guard that guarantees isolated worktree cleanup if a workflow returns early or fails.
pub struct WorktreeCleanupGuard {
    repo_path: PathBuf,
    worktree_path: PathBuf,
    temp_branch: String,
    armed: bool,
}

impl WorktreeCleanupGuard {
    pub fn new(repo_path: PathBuf, worktree_path: PathBuf, temp_branch: String) -> Self {
        Self {
            repo_path,
            worktree_path,
            temp_branch,
            armed: true,
        }
    }

    /// Disarm the drop guard when the worktree is intentionally retained for a pending Tier 2 push
    /// or has already been cleaned up asynchronously.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WorktreeCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        cleanup_worktree_blocking(&self.repo_path, &self.worktree_path, &self.temp_branch);
    }
}

/// Best-effort synchronous cleanup invoked by `WorktreeCleanupGuard::drop`.
pub fn cleanup_worktree_blocking(repo_path: &Path, worktree_path: &Path, temp_branch: &str) {
    let worktree_str = worktree_path.to_string_lossy().into_owned();
    match std::process::Command::new("git")
        .args(["worktree", "remove", "--force", &worktree_str])
        .current_dir(repo_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if !status.success() => {
            warn!(
                exit_code = ?status.code(),
                path = %worktree_path.display(),
                "git worktree remove exited non-zero during drop cleanup"
            );
        }
        Err(err) => {
            warn!(
                error = %err,
                path = %worktree_path.display(),
                "git worktree remove failed during drop cleanup"
            );
        }
        Ok(_) => {}
    }

    if worktree_path.exists()
        && let Err(err) = fs::remove_dir_all(worktree_path)
    {
        warn!(error = %err, path = %worktree_path.display(), "remove_dir_all failed during worktree cleanup");
    }

    match std::process::Command::new("git")
        .args(["worktree", "prune"])
        .current_dir(repo_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if !status.success() => {
            warn!(
                exit_code = ?status.code(),
                repo = %repo_path.display(),
                "git worktree prune exited non-zero during drop cleanup"
            );
        }
        Err(err) => {
            warn!(
                error = %err,
                repo = %repo_path.display(),
                "git worktree prune failed during drop cleanup"
            );
        }
        Ok(_) => {}
    }

    if !temp_branch.is_empty() {
        match std::process::Command::new("git")
            .args(["branch", "-D", temp_branch])
            .current_dir(repo_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if !status.success() => {
                warn!(
                    exit_code = ?status.code(),
                    branch = %temp_branch,
                    "git branch -D exited non-zero during drop cleanup"
                );
            }
            Err(err) => {
                warn!(
                    error = %err,
                    branch = %temp_branch,
                    "git branch -D failed during drop cleanup"
                );
            }
            Ok(_) => {}
        }
    }
}

/// Async cleanup removing the worktree directory, pruning git metadata, and deleting `temp_branch`.
pub async fn cleanup_worktree_async(
    repo_path: &Path,
    worktree_path: &Path,
    temp_branch: Option<&str>,
) -> Result<(), PluginError> {
    let worktree_str = worktree_path.to_string_lossy().into_owned();
    let timeout = Duration::from_secs(30);

    match run_git(
        repo_path,
        &["worktree", "remove", "--force", &worktree_str],
        timeout,
    )
    .await
    {
        Ok(out) if !out.success => {
            warn!(
                path = %worktree_path.display(),
                exit_code = ?out.exit_code,
                stderr = %out.stderr.trim(),
                "git worktree remove exited non-zero during async cleanup"
            );
        }
        Err(err) => {
            warn!(
                path = %worktree_path.display(),
                error = %err,
                "git worktree remove failed during async cleanup"
            );
        }
        Ok(_) => {}
    }

    if worktree_path.exists() {
        fs::remove_dir_all(worktree_path).map_err(|err| {
            PluginError::Execution(format!(
                "failed removing worktree directory `{}`: {err}",
                worktree_path.display()
            ))
        })?;
    }

    match run_git(repo_path, &["worktree", "prune"], timeout).await {
        Ok(out) if !out.success => {
            warn!(
                repo = %repo_path.display(),
                exit_code = ?out.exit_code,
                stderr = %out.stderr.trim(),
                "git worktree prune exited non-zero"
            );
        }
        Err(err) => {
            warn!(repo = %repo_path.display(), error = %err, "git worktree prune failed");
        }
        Ok(_) => {}
    }

    if let Some(branch) = temp_branch
        && !branch.is_empty()
    {
        match run_git(repo_path, &["branch", "-D", branch], timeout).await {
            Ok(out) if !out.success => {
                warn!(
                    branch = %branch,
                    exit_code = ?out.exit_code,
                    stderr = %out.stderr.trim(),
                    "git branch -D exited non-zero during cleanup"
                );
            }
            Err(err) => {
                warn!(branch = %branch, error = %err, "git branch -D failed during cleanup");
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

pub struct ProcessOutput {
    pub success: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

pub async fn run_git(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<ProcessOutput, PluginError> {
    let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    run_subprocess(cwd, "git", &owned_args, timeout).await
}

pub async fn run_verify_command(
    cwd: &Path,
    cfg: &VerifyCommandConfig,
    redactor: &Redactor,
) -> Result<CommandCheckResult, PluginError> {
    if cfg.command.trim().is_empty() {
        return Err(PluginError::Configuration(
            "verification command cannot be empty".into(),
        ));
    }
    let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
    let out = run_subprocess(cwd, &cfg.command, &cfg.args, timeout).await?;
    let combined = if out.stderr.trim().is_empty() {
        out.stdout
    } else if out.stdout.trim().is_empty() {
        out.stderr
    } else {
        format!("{}\n{}", out.stdout, out.stderr)
    };
    let excerpt = truncate_and_redact(&combined, MAX_CAPTURED_OUTPUT_BYTES, redactor);
    let label = if cfg.args.is_empty() {
        cfg.command.clone()
    } else {
        format!("{} {}", cfg.command, cfg.args.join(" "))
    };
    Ok(CommandCheckResult {
        command: label,
        passed: out.success && !out.timed_out,
        timed_out: out.timed_out,
        exit_code: out.exit_code,
        duration_ms: out.duration_ms,
        output_excerpt: excerpt,
    })
}

const SAFE_SUBPROCESS_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTC_WRAPPER",
    "SSH_AUTH_SOCK",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
];

async fn run_subprocess(
    cwd: &Path,
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<ProcessOutput, PluginError> {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for key in SAFE_SUBPROCESS_ENV {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let started = Instant::now();
    let child = cmd
        .spawn()
        .map_err(|err| PluginError::Execution(format!("failed to spawn `{program}`: {err}")))?;

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(ProcessOutput {
            success: output.status.success(),
            timed_out: false,
            exit_code: output.status.code(),
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
        Ok(Err(err)) => Err(PluginError::Execution(format!(
            "failed waiting for `{program}`: {err}"
        ))),
        Err(_) => Ok(ProcessOutput {
            success: false,
            timed_out: true,
            exit_code: None,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            stdout: String::new(),
            stderr: format!("command timed out after {}s", timeout.as_secs()),
        }),
    }
}

fn truncate_and_redact(raw: &str, max_bytes: usize, redactor: &Redactor) -> String {
    let scrubbed = redactor.redact(raw.trim());
    if scrubbed.len() <= max_bytes {
        return scrubbed;
    }
    let mut end = max_bytes;
    while !scrubbed.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}...(truncated)", &scrubbed[..end])
}

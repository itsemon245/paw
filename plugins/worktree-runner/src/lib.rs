//! Reference plugin: isolated `git worktree` staging merges, test execution, diff reports,
//! Tier 2 approval-gated push, and guaranteed cleanup.
//! Depends only on `paw-core` to keep plugins strictly decoupled from the runtime.

pub mod git;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{
    ConflictResolutionRequest, ConflictResolver, NativePlugin, NoopProgressSink, PluginDescriptor,
    PluginError, ProgressSink, Redactor, RiskTier, Tool, ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};
use uuid::Uuid;

pub use git::{
    CommandCheckResult, VerifyCommandConfig, WorktreeCleanupGuard, cleanup_worktree_async,
    is_protected_or_secret_path, validate_allowed_repo, validate_git_ref_name,
    validate_job_segment,
};

/// Per-repository staging & verification settings under `[plugins.settings.worktree-runner.repos.<name>]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoRunnerConfig {
    pub path: String,
    #[serde(default = "default_staging_branch")]
    pub staging_branch: String,
    #[serde(default = "default_remote")]
    pub remote: String,
    #[serde(default)]
    pub verify_commands: Vec<VerifyCommandConfig>,
    #[serde(default)]
    pub auto_resolve_conflicts: bool,
}

/// Typed configuration deserialized from `[plugins.settings.worktree-runner]`.
/// `allowed_repos` and `protected_paths` are always populated authoritatively from `[policy]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRunnerConfig {
    #[serde(skip)]
    pub allowed_repos: Vec<String>,
    #[serde(skip)]
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub repos: BTreeMap<String, RepoRunnerConfig>,
    #[serde(default = "default_staging_branch")]
    pub default_staging_branch: String,
    #[serde(default = "default_remote")]
    pub default_remote: String,
    #[serde(default = "default_git_timeout_secs")]
    pub git_timeout_secs: u64,
}

impl Default for WorktreeRunnerConfig {
    fn default() -> Self {
        Self {
            allowed_repos: Vec::new(),
            protected_paths: Vec::new(),
            repos: BTreeMap::new(),
            default_staging_branch: default_staging_branch(),
            default_remote: default_remote(),
            git_timeout_secs: default_git_timeout_secs(),
        }
    }
}

impl WorktreeRunnerConfig {
    /// Parse plugin settings while enforcing `[policy].allowed_repos` and `[policy].protected_paths`
    /// as the strict authoritative security ceiling (plugin settings cannot widen them).
    pub fn from_toml_value(
        value: Option<&toml::Value>,
        policy_allowed_repos: &[String],
        policy_protected_paths: &[String],
    ) -> Result<Self, PluginError> {
        let mut cfg: Self = match value {
            Some(val) => val.clone().try_into().map_err(|err| {
                PluginError::Configuration(format!("invalid worktree-runner config: {err}"))
            })?,
            None => Self::default(),
        };
        cfg.allowed_repos = policy_allowed_repos.to_vec();
        cfg.protected_paths = policy_protected_paths.to_vec();
        Ok(cfg)
    }
}

/// Structured input for `worktree.stage_and_test`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageAndTestRequest {
    pub repo: String,
    pub source_branch: String,
    #[serde(default)]
    pub staging_branch: Option<String>,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub retain_for_push: bool,
}

/// Structured report emitted by `worktree.stage_and_test`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageAndTestReport {
    pub job_id: String,
    pub repo_path: String,
    pub source_branch: String,
    pub staging_branch: String,
    pub temp_branch: String,
    pub worktree_path: String,
    pub merge_clean: bool,
    pub conflicted_files: Vec<String>,
    pub conflict_resolution_note: Option<String>,
    pub diff_stat: String,
    pub changed_files: Vec<String>,
    pub protected_files_touched: Vec<String>,
    pub checks: Vec<CommandCheckResult>,
    pub all_checks_passed: bool,
    pub retained_for_push: bool,
    pub summary: String,
}

/// Static plugin metadata for zero-config introspection.
pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: "worktree-runner".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Isolated git worktree merge-to-staging, verification runner, and Tier 2 push"
            .into(),
        tools: vec![
            stage_and_test_spec(),
            push_branch_spec(),
            cleanup_worktree_spec(),
        ],
    }
}

/// Decoupled isolated git worktree plugin.
#[derive(Clone)]
pub struct WorktreeRunnerPlugin {
    config: WorktreeRunnerConfig,
    state_dir: PathBuf,
    redactor: Redactor,
    conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    progress: Arc<dyn ProgressSink>,
}

impl WorktreeRunnerPlugin {
    pub fn new(config: WorktreeRunnerConfig, state_dir: PathBuf, redactor: Redactor) -> Self {
        Self {
            config,
            state_dir,
            redactor,
            conflict_resolver: None,
            progress: Arc::new(NoopProgressSink),
        }
    }

    #[must_use]
    pub fn with_conflict_resolver(mut self, resolver: Arc<dyn ConflictResolver>) -> Self {
        self.conflict_resolver = Some(resolver);
        self
    }

    #[must_use]
    pub fn with_progress_sink(mut self, sink: Arc<dyn ProgressSink>) -> Self {
        self.progress = sink;
        self
    }

    /// Execute the isolated staging merge and verification workflow under `<state_dir>/worktrees/<job_id>/`.
    pub async fn stage_and_test(
        &self,
        req: &StageAndTestRequest,
    ) -> Result<StageAndTestReport, PluginError> {
        let resolved = self.resolve_repo(&req.repo)?;
        let staging_branch = req
            .staging_branch
            .as_deref()
            .unwrap_or(&resolved.staging_branch);
        validate_git_ref_name(&req.source_branch, "source_branch")?;
        validate_git_ref_name(staging_branch, "staging_branch")?;
        validate_git_ref_name(&resolved.remote, "remote")?;

        let job_id = req
            .job_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        validate_job_segment(&job_id)?;

        let worktree_path = self.allocate_worktree_path(&job_id)?;
        let temp_branch = format!("paw/stage-{job_id}");
        let git_timeout = Duration::from_secs(self.config.git_timeout_secs.max(5));
        let base_ref = format!("{}/{staging_branch}", resolved.remote);
        let source_ref = format!("{}/{}", resolved.remote, req.source_branch);

        let mut guard = self
            .prepare_isolated_worktree(
                &resolved,
                &worktree_path,
                &temp_branch,
                &base_ref,
                git_timeout,
            )
            .await?;

        let (merge_clean, conflicted_files, conflict_resolution_note) = self
            .merge_into_worktree(
                &resolved,
                &worktree_path,
                &source_ref,
                &req.source_branch,
                staging_branch,
                git_timeout,
            )
            .await?;

        let (checks, all_checks_passed) = if merge_clean {
            self.run_verification_suite(&worktree_path, &resolved.verify_commands)
                .await?
        } else {
            (Vec::new(), false)
        };

        let (diff_stat, changed_files) = if merge_clean {
            collect_diff_summary(&worktree_path, &base_ref, git_timeout).await?
        } else {
            (String::new(), Vec::new())
        };
        let protected_files_touched = self.find_protected_files(&changed_files);

        let retain_now = req.retain_for_push && merge_clean && all_checks_passed;
        if retain_now {
            guard.disarm();
        } else {
            cleanup_worktree_async(&resolved.canonical_path, &worktree_path, Some(&temp_branch))
                .await?;
            guard.disarm();
        }

        let summary = build_report_summary(&ReportSummaryInput {
            repo: &resolved.display_name,
            source_branch: &req.source_branch,
            staging_branch,
            merge_clean,
            conflicted_files: &conflicted_files,
            protected_files_touched: &protected_files_touched,
            checks: &checks,
            all_checks_passed,
            retained_for_push: retain_now,
        });
        self.progress.report(&summary);
        info!(
            job_id = %job_id,
            repo = %resolved.display_name,
            merge_clean,
            all_checks_passed,
            protected_hits = protected_files_touched.len(),
            retained_for_push = retain_now,
            "completed isolated worktree stage_and_test"
        );

        Ok(StageAndTestReport {
            job_id,
            repo_path: resolved.canonical_path.to_string_lossy().into_owned(),
            source_branch: req.source_branch.clone(),
            staging_branch: staging_branch.to_owned(),
            temp_branch,
            worktree_path: worktree_path.to_string_lossy().into_owned(),
            merge_clean,
            conflicted_files,
            conflict_resolution_note,
            diff_stat,
            changed_files,
            protected_files_touched,
            checks,
            all_checks_passed,
            retained_for_push: retain_now,
            summary,
        })
    }

    fn find_protected_files(&self, paths: &[String]) -> Vec<String> {
        paths
            .iter()
            .filter(|p| is_protected_or_secret_path(p, &self.config.protected_paths))
            .cloned()
            .collect()
    }

    fn allocate_worktree_path(&self, job_id: &str) -> Result<PathBuf, PluginError> {
        let worktrees_root = self.state_dir.join("worktrees");
        fs::create_dir_all(&worktrees_root).map_err(|err| {
            PluginError::Execution(format!(
                "failed creating worktrees root `{}`: {err}",
                worktrees_root.display()
            ))
        })?;
        let worktree_path = worktrees_root.join(job_id);
        if worktree_path.exists() {
            return Err(PluginError::InvalidInput(format!(
                "worktree path `{}` already exists",
                worktree_path.display()
            )));
        }
        Ok(worktree_path)
    }

    async fn prepare_isolated_worktree(
        &self,
        resolved: &ResolvedRepo,
        worktree_path: &Path,
        temp_branch: &str,
        base_ref: &str,
        git_timeout: Duration,
    ) -> Result<WorktreeCleanupGuard, PluginError> {
        self.progress.report(&format!(
            "fetching {} for {}",
            resolved.remote, resolved.display_name
        ));
        let fetch = git::run_git(
            &resolved.canonical_path,
            &["fetch", &resolved.remote],
            git_timeout,
        )
        .await?;
        if !fetch.success {
            return Err(PluginError::Execution(format!(
                "git fetch {} failed: {}",
                resolved.remote,
                self.redactor.redact(fetch.stderr.trim())
            )));
        }

        let wt_str = worktree_path.to_string_lossy().into_owned();
        self.progress.report(&format!(
            "creating isolated worktree from {base_ref} at {}",
            worktree_path.display()
        ));
        let add = git::run_git(
            &resolved.canonical_path,
            &["worktree", "add", "-b", temp_branch, &wt_str, base_ref],
            git_timeout,
        )
        .await?;
        if !add.success {
            return Err(PluginError::Execution(format!(
                "git worktree add failed: {}",
                self.redactor.redact(add.stderr.trim())
            )));
        }

        // Guard guarantees removal of `<state_dir>/worktrees/<job_id>/` and temp branch on any exit path.
        Ok(WorktreeCleanupGuard::new(
            resolved.canonical_path.clone(),
            worktree_path.to_path_buf(),
            temp_branch.to_owned(),
        ))
    }

    async fn run_verification_suite(
        &self,
        worktree_path: &Path,
        commands: &[VerifyCommandConfig],
    ) -> Result<(Vec<CommandCheckResult>, bool), PluginError> {
        let mut checks = Vec::new();
        let mut all_passed = true;
        let total = commands.len();
        for (idx, cmd_cfg) in commands.iter().enumerate() {
            self.progress.report(&format!(
                "running verification {}/{total}: {}",
                idx + 1,
                cmd_cfg.command
            ));
            let check = git::run_verify_command(worktree_path, cmd_cfg, &self.redactor).await?;
            if !check.passed {
                all_passed = false;
            }
            checks.push(check);
            if !all_passed {
                break;
            }
        }
        Ok((checks, all_passed))
    }

    async fn merge_into_worktree(
        &self,
        resolved: &ResolvedRepo,
        worktree_path: &Path,
        source_ref: &str,
        source_branch: &str,
        staging_branch: &str,
        git_timeout: Duration,
    ) -> Result<(bool, Vec<String>, Option<String>), PluginError> {
        let remote_ref = format!("refs/remotes/{}/{source_branch}", resolved.remote);
        let verify_ref = git::run_git(
            worktree_path,
            &["rev-parse", "--verify", "--quiet", &remote_ref],
            git_timeout,
        )
        .await?;
        if verify_ref.timed_out {
            return Err(PluginError::Execution(format!(
                "git rev-parse timed out verifying remote branch '{source_ref}'"
            )));
        }
        if !verify_ref.success {
            return Err(PluginError::InvalidInput(format!(
                "remote branch '{source_ref}' not found"
            )));
        }

        self.progress.report(&format!(
            "merging {source_ref} into isolated {staging_branch}"
        ));
        let merge = git::run_git(
            worktree_path,
            &["merge", "--no-ff", "--no-edit", source_ref],
            git_timeout,
        )
        .await?;
        if merge.success {
            return Ok((true, Vec::new(), None));
        }

        let conflicted = list_unmerged_files(worktree_path, git_timeout).await?;
        if conflicted.is_empty() {
            let detail = if !merge.stderr.trim().is_empty() {
                self.redactor.redact(merge.stderr.trim())
            } else if !merge.stdout.trim().is_empty() {
                self.redactor.redact(merge.stdout.trim())
            } else {
                format!("exit code {:?}", merge.exit_code)
            };
            return Err(PluginError::Execution(format!(
                "git merge {source_ref} into {staging_branch} failed: {detail}"
            )));
        }

        self.handle_merge_conflict(
            resolved,
            worktree_path,
            source_branch,
            staging_branch,
            conflicted,
            git_timeout,
        )
        .await
    }

    async fn handle_merge_conflict(
        &self,
        resolved: &ResolvedRepo,
        worktree_path: &Path,
        source_branch: &str,
        staging_branch: &str,
        conflicted: Vec<String>,
        git_timeout: Duration,
    ) -> Result<(bool, Vec<String>, Option<String>), PluginError> {
        // Security invariant: never delegate protected kernel or secret file conflicts to an autonomous CLI resolver.
        let protected_conflicts = self.find_protected_files(&conflicted);
        if !protected_conflicts.is_empty() {
            abort_merge_logged(worktree_path, git_timeout).await;
            return Ok((
                false,
                conflicted,
                Some(format!(
                    "refused automatic conflict resolution for protected path(s): {}",
                    protected_conflicts.join(", ")
                )),
            ));
        }

        if resolved.auto_resolve_conflicts
            && let Some(resolver) = &self.conflict_resolver
            && !conflicted.is_empty()
        {
            self.progress.report(&format!(
                "invoking conflict resolver for {} conflicted file(s)",
                conflicted.len()
            ));
            let resolution_note = resolver
                .resolve_conflicts(&ConflictResolutionRequest {
                    repo_name: resolved.display_name.clone(),
                    worktree_path: worktree_path.to_path_buf(),
                    source_branch: source_branch.to_owned(),
                    target_branch: staging_branch.to_owned(),
                    conflicted_files: conflicted.clone(),
                })
                .await?;

            let remaining_files = list_unmerged_files(worktree_path, git_timeout).await?;

            if remaining_files.is_empty() {
                let commit =
                    git::run_git(worktree_path, &["commit", "--no-edit"], git_timeout).await?;
                if commit.success {
                    return Ok((true, Vec::new(), Some(resolution_note)));
                }
            }
            abort_merge_logged(worktree_path, git_timeout).await;
            return Ok((false, remaining_files, Some(resolution_note)));
        }

        abort_merge_logged(worktree_path, git_timeout).await;
        Ok((false, conflicted, None))
    }

    /// Push a staged isolated branch to the remote staging branch (Tier 2 approval-gated)
    /// and always clean up the worktree afterward.
    pub async fn push_staged_branch(
        &self,
        repo: &str,
        job_id: &str,
        staging_branch: Option<&str>,
    ) -> Result<String, PluginError> {
        let resolved = self.resolve_repo(repo)?;
        validate_job_segment(job_id)?;
        let target_branch = staging_branch.unwrap_or(&resolved.staging_branch);
        validate_git_ref_name(target_branch, "staging_branch")?;
        validate_git_ref_name(&resolved.remote, "remote")?;

        let worktree_path = self.state_dir.join("worktrees").join(job_id);
        let temp_branch = format!("paw/stage-{job_id}");
        if !worktree_path.exists() {
            return Err(PluginError::InvalidInput(format!(
                "staged worktree `{}` does not exist (already cleaned up?)",
                worktree_path.display()
            )));
        }

        let mut guard = WorktreeCleanupGuard::new(
            resolved.canonical_path.clone(),
            worktree_path.clone(),
            temp_branch.clone(),
        );
        let git_timeout = Duration::from_secs(self.config.git_timeout_secs.max(5));
        let base_ref = format!("{}/{target_branch}", resolved.remote);
        let (_, changed_files) =
            collect_diff_summary(&worktree_path, &base_ref, git_timeout).await?;
        let protected_hits = self.find_protected_files(&changed_files);
        if !protected_hits.is_empty() {
            cleanup_worktree_async(&resolved.canonical_path, &worktree_path, Some(&temp_branch))
                .await?;
            guard.disarm();
            return Err(PluginError::NotAllowed(format!(
                "refused Tier 2 staging push touching protected path(s): {}",
                protected_hits.join(", ")
            )));
        }

        // Explicitly anchor refspec to `refs/heads/*` and forbid force-push.
        let refspec = format!("refs/heads/{temp_branch}:refs/heads/{target_branch}");
        let push = git::run_git(
            &worktree_path,
            &["push", &resolved.remote, &refspec],
            git_timeout,
        )
        .await?;

        cleanup_worktree_async(&resolved.canonical_path, &worktree_path, Some(&temp_branch))
            .await?;
        guard.disarm();

        if !push.success {
            return Err(PluginError::Execution(format!(
                "git push {} {refspec} failed: {}",
                resolved.remote,
                self.redactor.redact(push.stderr.trim())
            )));
        }

        info!(
            job_id = %job_id,
            repo = %resolved.display_name,
            remote = %resolved.remote,
            target_branch = %target_branch,
            "pushed staged branch and cleaned up worktree"
        );
        Ok(format!(
            "Pushed {temp_branch} to {}/{target_branch} and cleaned up worktree.",
            resolved.remote
        ))
    }

    /// Clean up an isolated worktree and temporary branch after cancellation, rejection, or timeout.
    pub async fn cleanup_job_worktree(
        &self,
        repo: &str,
        job_id: &str,
    ) -> Result<String, PluginError> {
        let resolved = self.resolve_repo(repo)?;
        validate_job_segment(job_id)?;
        let worktree_path = self.state_dir.join("worktrees").join(job_id);
        let temp_branch = format!("paw/stage-{job_id}");
        cleanup_worktree_async(&resolved.canonical_path, &worktree_path, Some(&temp_branch))
            .await?;
        Ok(format!(
            "Cleaned up worktree `{}` for `{}`.",
            worktree_path.display(),
            resolved.display_name
        ))
    }

    fn resolve_repo(&self, repo: &str) -> Result<ResolvedRepo, PluginError> {
        if let Some(repo_cfg) = self.config.repos.get(repo) {
            let canonical_path = validate_allowed_repo(&repo_cfg.path, &self.config.allowed_repos)?;
            return Ok(ResolvedRepo {
                display_name: repo.to_owned(),
                canonical_path,
                staging_branch: repo_cfg.staging_branch.clone(),
                remote: repo_cfg.remote.clone(),
                verify_commands: repo_cfg.verify_commands.clone(),
                auto_resolve_conflicts: repo_cfg.auto_resolve_conflicts,
            });
        }

        let canonical_path = validate_allowed_repo(repo, &self.config.allowed_repos)?;
        for (name, repo_cfg) in &self.config.repos {
            if let Ok(cfg_canon) = validate_allowed_repo(&repo_cfg.path, &self.config.allowed_repos)
                && cfg_canon == canonical_path
            {
                return Ok(ResolvedRepo {
                    display_name: name.clone(),
                    canonical_path,
                    staging_branch: repo_cfg.staging_branch.clone(),
                    remote: repo_cfg.remote.clone(),
                    verify_commands: repo_cfg.verify_commands.clone(),
                    auto_resolve_conflicts: repo_cfg.auto_resolve_conflicts,
                });
            }
        }

        let display_name = canonical_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(repo)
            .to_owned();
        Ok(ResolvedRepo {
            display_name,
            canonical_path,
            staging_branch: self.config.default_staging_branch.clone(),
            remote: self.config.default_remote.clone(),
            verify_commands: Vec::new(),
            auto_resolve_conflicts: false,
        })
    }
}

struct ResolvedRepo {
    display_name: String,
    canonical_path: PathBuf,
    staging_branch: String,
    remote: String,
    verify_commands: Vec<VerifyCommandConfig>,
    auto_resolve_conflicts: bool,
}

impl NativePlugin for WorktreeRunnerPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let plugin = Arc::new(self.clone());
        vec![
            Arc::new(StageAndTestTool {
                plugin: Arc::clone(&plugin),
            }),
            Arc::new(PushBranchTool {
                plugin: Arc::clone(&plugin),
            }),
            Arc::new(CleanupWorktreeTool { plugin }),
        ]
    }
}

struct StageAndTestTool {
    plugin: Arc<WorktreeRunnerPlugin>,
}

#[async_trait]
impl Tool for StageAndTestTool {
    fn spec(&self) -> ToolSpec {
        stage_and_test_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let req: StageAndTestRequest = serde_json::from_value(args).map_err(|err| {
            PluginError::InvalidInput(format!("invalid stage_and_test arguments: {err}"))
        })?;
        let report = self.plugin.stage_and_test(&req).await?;
        serde_json::to_string(&report)
            .map_err(|err| PluginError::Execution(format!("failed serializing report: {err}")))
    }
}

struct PushBranchTool {
    plugin: Arc<WorktreeRunnerPlugin>,
}

#[derive(Debug, Deserialize)]
struct PushBranchArgs {
    repo: String,
    job_id: String,
    #[serde(default)]
    staging_branch: Option<String>,
}

#[async_trait]
impl Tool for PushBranchTool {
    fn spec(&self) -> ToolSpec {
        push_branch_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let parsed: PushBranchArgs = serde_json::from_value(args).map_err(|err| {
            PluginError::InvalidInput(format!("invalid push_branch arguments: {err}"))
        })?;
        self.plugin
            .push_staged_branch(
                &parsed.repo,
                &parsed.job_id,
                parsed.staging_branch.as_deref(),
            )
            .await
    }
}

struct CleanupWorktreeTool {
    plugin: Arc<WorktreeRunnerPlugin>,
}

#[derive(Debug, Deserialize)]
struct CleanupArgs {
    repo: String,
    job_id: String,
}

#[async_trait]
impl Tool for CleanupWorktreeTool {
    fn spec(&self) -> ToolSpec {
        cleanup_worktree_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let parsed: CleanupArgs = serde_json::from_value(args).map_err(|err| {
            PluginError::InvalidInput(format!("invalid cleanup arguments: {err}"))
        })?;
        self.plugin
            .cleanup_job_worktree(&parsed.repo, &parsed.job_id)
            .await
    }
}

async fn list_unmerged_files(
    worktree_path: &Path,
    timeout: Duration,
) -> Result<Vec<String>, PluginError> {
    let out = git::run_git(
        worktree_path,
        &["diff", "--name-only", "--diff-filter=U"],
        timeout,
    )
    .await?;
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

async fn abort_merge_logged(worktree_path: &Path, timeout: Duration) {
    match git::run_git(worktree_path, &["merge", "--abort"], timeout).await {
        Ok(out) if !out.success => {
            warn!(
                path = %worktree_path.display(),
                exit_code = ?out.exit_code,
                stderr = %out.stderr.trim(),
                "git merge --abort exited non-zero"
            );
        }
        Err(err) => {
            warn!(
                path = %worktree_path.display(),
                error = %err,
                "git merge --abort failed"
            );
        }
        Ok(_) => {}
    }
}

async fn collect_diff_summary(
    worktree_path: &Path,
    base_ref: &str,
    timeout: Duration,
) -> Result<(String, Vec<String>), PluginError> {
    let range = format!("{base_ref}..HEAD");
    let stat = git::run_git(worktree_path, &["diff", "--stat", &range], timeout).await?;
    let names = git::run_git(worktree_path, &["diff", "--name-only", &range], timeout).await?;
    let files = names
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    Ok((stat.stdout.trim().to_owned(), files))
}

struct ReportSummaryInput<'a> {
    repo: &'a str,
    source_branch: &'a str,
    staging_branch: &'a str,
    merge_clean: bool,
    conflicted_files: &'a [String],
    protected_files_touched: &'a [String],
    checks: &'a [CommandCheckResult],
    all_checks_passed: bool,
    retained_for_push: bool,
}

fn build_report_summary(input: &ReportSummaryInput<'_>) -> String {
    if !input.merge_clean {
        return format!(
            "{}: merge {} -> {} conflicted ({} files: {})",
            input.repo,
            input.source_branch,
            input.staging_branch,
            input.conflicted_files.len(),
            input.conflicted_files.join(", ")
        );
    }
    let passed_count = input.checks.iter().filter(|c| c.passed).count();
    let status = if !input.protected_files_touched.is_empty() {
        "HIGH RISK: TOUCHES PROTECTED PATHS"
    } else if input.all_checks_passed {
        if input.retained_for_push {
            "READY FOR TIER 2 PUSH APPROVAL"
        } else {
            "PASSED"
        }
    } else {
        "VERIFICATION FAILED"
    };
    format!(
        "{}: merged {} -> {}; checks {passed_count}/{} [{status}]",
        input.repo,
        input.source_branch,
        input.staging_branch,
        input.checks.len()
    )
}

fn stage_and_test_spec() -> ToolSpec {
    ToolSpec {
        name: "worktree.stage_and_test".into(),
        description: "Create an isolated git worktree under <state_dir>/worktrees/<job_id>/, merge source branch into staging, run verification commands, and report diff stats".into(),
        input_schema: json!({
            "type": "object",
            "required": ["repo", "source_branch"],
            "properties": {
                "repo": { "type": "string" },
                "source_branch": { "type": "string" },
                "staging_branch": { "type": "string" },
                "job_id": { "type": "string" },
                "retain_for_push": { "type": "boolean" }
            }
        }),
        risk_tier: RiskTier::Tier1IsolatedWrite,
        supports_dry_run: false,
        required_node: None,
    }
}

fn push_branch_spec() -> ToolSpec {
    ToolSpec {
        name: "worktree.push_branch".into(),
        description: "Push a verified staged worktree branch to remote staging and clean up the isolated worktree (Tier 2 approval required)".into(),
        input_schema: json!({
            "type": "object",
            "required": ["repo", "job_id"],
            "properties": {
                "repo": { "type": "string" },
                "job_id": { "type": "string" },
                "staging_branch": { "type": "string" }
            }
        }),
        risk_tier: RiskTier::Tier2ExternalEffect,
        supports_dry_run: false,
        required_node: None,
    }
}

fn cleanup_worktree_spec() -> ToolSpec {
    ToolSpec {
        name: "worktree.cleanup".into(),
        description: "Remove an isolated git worktree and temporary branch after rejection, cancellation, or timeout".into(),
        input_schema: json!({
            "type": "object",
            "required": ["repo", "job_id"],
            "properties": {
                "repo": { "type": "string" },
                "job_id": { "type": "string" }
            }
        }),
        risk_tier: RiskTier::Tier1IsolatedWrite,
        supports_dry_run: false,
        required_node: None,
    }
}

fn default_staging_branch() -> String {
    "staging".into()
}

fn default_remote() -> String {
    "origin".into()
}

fn default_git_timeout_secs() -> u64 {
    60
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run_git_sync(cwd: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed in {}: {}",
            args,
            cwd.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct TempGitFixture {
        root: PathBuf,
        origin_bare: PathBuf,
        local_repo: PathBuf,
        state_dir: PathBuf,
    }

    impl TempGitFixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("paw-wt-test-{}", Uuid::new_v4()));
            let origin_bare = root.join("origin.git");
            let local_repo = root.join("repo");
            let state_dir = root.join("state");
            fs::create_dir_all(&origin_bare).expect("mkdir bare");
            fs::create_dir_all(&state_dir).expect("mkdir state");

            run_git_sync(
                &origin_bare,
                &["init", "--bare", "--initial-branch=staging"],
            );
            run_git_sync(
                &root,
                &[
                    "clone",
                    origin_bare.to_str().expect("utf8"),
                    local_repo.to_str().expect("utf8"),
                ],
            );
            run_git_sync(&local_repo, &["config", "user.email", "paw@example.test"]);
            run_git_sync(&local_repo, &["config", "user.name", "Paw Test"]);

            fs::write(local_repo.join("app.txt"), "base line\n").expect("write base");
            fs::create_dir_all(local_repo.join("crates/paw-policy/src")).expect("mkdir policy");
            fs::write(
                local_repo.join("crates/paw-policy/src/lib.rs"),
                "pub const KERNEL: u8 = 1;\n",
            )
            .expect("write policy");
            run_git_sync(&local_repo, &["add", "."]);
            run_git_sync(&local_repo, &["commit", "-m", "initial staging"]);
            run_git_sync(&local_repo, &["branch", "-M", "staging"]);
            run_git_sync(&local_repo, &["push", "-u", "origin", "staging"]);

            // Clean feature branch.
            run_git_sync(&local_repo, &["checkout", "-b", "feat/clean"]);
            fs::write(local_repo.join("feature.txt"), "new feature\n").expect("write feature");
            run_git_sync(&local_repo, &["add", "feature.txt"]);
            run_git_sync(&local_repo, &["commit", "-m", "add feature"]);
            run_git_sync(&local_repo, &["push", "-u", "origin", "feat/clean"]);

            // Branch touching protected kernel path cleanly.
            run_git_sync(&local_repo, &["checkout", "staging"]);
            run_git_sync(&local_repo, &["checkout", "-b", "feat/protected-edit"]);
            fs::write(
                local_repo.join("crates/paw-policy/src/lib.rs"),
                "pub const KERNEL: u8 = 2;\n",
            )
            .expect("write protected edit");
            run_git_sync(&local_repo, &["add", "crates/paw-policy/src/lib.rs"]);
            run_git_sync(&local_repo, &["commit", "-m", "edit policy kernel"]);
            run_git_sync(
                &local_repo,
                &["push", "-u", "origin", "feat/protected-edit"],
            );

            // Conflicting branch vs updated staging.
            run_git_sync(&local_repo, &["checkout", "staging"]);
            run_git_sync(&local_repo, &["checkout", "-b", "feat/conflict"]);
            fs::write(local_repo.join("app.txt"), "conflict branch line\n")
                .expect("write conflict");
            run_git_sync(&local_repo, &["add", "app.txt"]);
            run_git_sync(&local_repo, &["commit", "-m", "conflict change"]);
            run_git_sync(&local_repo, &["push", "-u", "origin", "feat/conflict"]);

            // Conflicting branch on protected path.
            run_git_sync(&local_repo, &["checkout", "staging"]);
            run_git_sync(&local_repo, &["checkout", "-b", "feat/protected-conflict"]);
            fs::write(
                local_repo.join("crates/paw-policy/src/lib.rs"),
                "pub const KERNEL: u8 = 99;\n",
            )
            .expect("write protected conflict");
            run_git_sync(&local_repo, &["add", "crates/paw-policy/src/lib.rs"]);
            run_git_sync(&local_repo, &["commit", "-m", "protected conflict"]);
            run_git_sync(
                &local_repo,
                &["push", "-u", "origin", "feat/protected-conflict"],
            );

            run_git_sync(&local_repo, &["checkout", "staging"]);
            fs::write(local_repo.join("app.txt"), "staging updated line\n").expect("write staging");
            run_git_sync(&local_repo, &["add", "app.txt"]);
            run_git_sync(&local_repo, &["commit", "-m", "staging diverge"]);
            run_git_sync(&local_repo, &["push", "origin", "staging"]);

            // Leave dirty uncommitted edits in the primary working tree to prove isolation.
            fs::write(local_repo.join("dirty.txt"), "do not touch me\n").expect("write dirty");

            Self {
                root,
                origin_bare,
                local_repo,
                state_dir,
            }
        }
    }

    impl Drop for TempGitFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Default)]
    struct RecordingProgress {
        lines: Mutex<Vec<String>>,
    }

    impl ProgressSink for RecordingProgress {
        fn report(&self, message: &str) {
            self.lines.lock().expect("lock").push(message.to_owned());
        }
    }

    #[tokio::test]
    async fn rejects_unregistered_repo_plugin_widening_and_unsafe_git_refs() {
        let fixture = TempGitFixture::new();
        let repo_str = fixture.local_repo.to_string_lossy().into_owned();

        // Plugin settings attempting to set `allowed_repos` cannot bypass empty `policy.allowed_repos`.
        let plugin_toml: toml::Value = toml::from_str(&format!(
            "allowed_repos = [\"{}\"]\n",
            repo_str.replace('\\', "/")
        ))
        .expect("toml");
        let cfg = WorktreeRunnerConfig::from_toml_value(Some(&plugin_toml), &[], &[])
            .expect("config parses");
        assert_eq!(cfg.allowed_repos, Vec::<String>::new());

        let plugin = WorktreeRunnerPlugin::new(cfg, fixture.state_dir.clone(), Redactor::default());
        let denied = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: repo_str,
                source_branch: "feat/clean".into(),
                staging_branch: None,
                job_id: Some("job-denied".into()),
                retain_for_push: false,
            })
            .await
            .unwrap_err();
        assert!(matches!(denied, PluginError::NotAllowed(_)));

        for bad in [
            "--force",
            "staging~5",
            "staging^1",
            "foo:bar",
            "refs/heads/*",
            "feat/a?b",
            "feat/[0]",
            "+staging",
            "feat/.hidden",
            "feat/branch.lock",
        ] {
            let err = validate_git_ref_name(bad, "source_branch").unwrap_err();
            assert!(
                matches!(err, PluginError::InvalidInput(_)),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn isolated_merge_tests_and_tier2_push_preserve_primary_tree_and_clean_up() {
        let fixture = TempGitFixture::new();
        let repo_str = fixture.local_repo.to_string_lossy().into_owned();
        let mut repos = BTreeMap::new();
        repos.insert(
            "demo".into(),
            RepoRunnerConfig {
                path: repo_str.clone(),
                staging_branch: "staging".into(),
                remote: "origin".into(),
                verify_commands: vec![VerifyCommandConfig {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), "test -f feature.txt && echo ok".into()],
                    timeout_secs: 10,
                }],
                auto_resolve_conflicts: false,
            },
        );
        let cfg = WorktreeRunnerConfig {
            allowed_repos: vec![repo_str],
            protected_paths: vec!["crates/paw-policy".into()],
            repos,
            ..WorktreeRunnerConfig::default()
        };

        let progress = Arc::new(RecordingProgress::default());
        let plugin = WorktreeRunnerPlugin::new(cfg, fixture.state_dir.clone(), Redactor::default())
            .with_progress_sink(progress.clone());

        let tools = plugin.tools();
        let push_spec = tools
            .iter()
            .find(|t| t.spec().name == "worktree.push_branch")
            .expect("push tool")
            .spec();
        assert_eq!(push_spec.risk_tier, RiskTier::Tier2ExternalEffect);

        let report = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/clean".into(),
                staging_branch: None,
                job_id: Some("job-clean-1".into()),
                retain_for_push: true,
            })
            .await
            .expect("stage_and_test");

        assert!(report.merge_clean);
        assert!(report.all_checks_passed);
        assert!(report.retained_for_push);
        assert_eq!(report.protected_files_touched, Vec::<String>::new());
        assert!(report.changed_files.contains(&"feature.txt".to_owned()));
        assert!(Path::new(&report.worktree_path).exists());
        assert!(!progress.lines.lock().expect("lock").is_empty());

        // Primary working tree must still have its untouched dirty file and not feature.txt.
        assert!(fixture.local_repo.join("dirty.txt").exists());
        assert!(!fixture.local_repo.join("feature.txt").exists());

        // Tier 2 push sends merge to origin/staging and removes isolated worktree cleanly.
        let push_msg = plugin
            .push_staged_branch("demo", "job-clean-1", None)
            .await
            .expect("push");
        assert!(push_msg.contains("origin/staging"));
        assert!(!Path::new(&report.worktree_path).exists());

        let verify_out = StdCommand::new("git")
            .args(["ls-tree", "-r", "--name-only", "staging"])
            .current_dir(&fixture.origin_bare)
            .output()
            .expect("ls-tree");
        assert!(String::from_utf8_lossy(&verify_out.stdout).contains("feature.txt"));
    }

    fn sh_repo_cfg(path: &str, script: &str, timeout_secs: u64) -> RepoRunnerConfig {
        RepoRunnerConfig {
            path: path.to_owned(),
            staging_branch: "staging".into(),
            remote: "origin".into(),
            verify_commands: vec![VerifyCommandConfig {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.to_owned()],
                timeout_secs,
            }],
            auto_resolve_conflicts: false,
        }
    }

    #[tokio::test]
    async fn conflict_failed_verification_timeout_and_cleanup_tool_never_leak_worktrees() {
        let fixture = TempGitFixture::new();
        let repo_str = fixture.local_repo.to_string_lossy().into_owned();
        let mut repos = BTreeMap::new();
        repos.insert(
            "demo".into(),
            sh_repo_cfg(&repo_str, "echo test failure >&2; exit 1", 10),
        );
        repos.insert("slow".into(), sh_repo_cfg(&repo_str, "sleep 5", 1));
        repos.insert("ok".into(), sh_repo_cfg(&repo_str, "true", 10));
        let cfg = WorktreeRunnerConfig {
            allowed_repos: vec![repo_str],
            protected_paths: vec!["crates/paw-policy".into()],
            repos,
            ..WorktreeRunnerConfig::default()
        };
        let plugin = WorktreeRunnerPlugin::new(cfg, fixture.state_dir.clone(), Redactor::default());

        let conflict_report = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/conflict".into(),
                staging_branch: None,
                job_id: Some("job-conflict".into()),
                retain_for_push: true,
            })
            .await
            .expect("conflict handled");
        assert!(!conflict_report.merge_clean);
        assert_eq!(conflict_report.conflicted_files, vec!["app.txt"]);
        assert!(!Path::new(&conflict_report.worktree_path).exists());

        let failed_test_report = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/clean".into(),
                staging_branch: None,
                job_id: Some("job-fail-test".into()),
                retain_for_push: true,
            })
            .await
            .expect("failed test handled");
        assert!(failed_test_report.merge_clean);
        assert!(!failed_test_report.all_checks_passed);
        assert!(!Path::new(&failed_test_report.worktree_path).exists());

        // Verification timeout must mark `timed_out == true` and remove worktree.
        let timeout_report = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "slow".into(),
                source_branch: "feat/clean".into(),
                staging_branch: None,
                job_id: Some("job-timeout".into()),
                retain_for_push: true,
            })
            .await
            .expect("timeout handled");
        assert!(!timeout_report.all_checks_passed);
        assert!(timeout_report.checks[0].timed_out);
        assert!(!Path::new(&timeout_report.worktree_path).exists());

        // Retain a worktree and prove `worktree.cleanup` tool removes it cleanly.
        let retained = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "ok".into(),
                source_branch: "feat/clean".into(),
                staging_branch: None,
                job_id: Some("job-cleanup-tool".into()),
                retain_for_push: true,
            })
            .await
            .expect("retained");
        assert!(Path::new(&retained.worktree_path).exists());

        let cleanup_tool = plugin
            .tools()
            .into_iter()
            .find(|t| t.spec().name == "worktree.cleanup")
            .expect("cleanup tool");
        let msg = cleanup_tool
            .execute(json!({"repo": "ok", "job_id": "job-cleanup-tool"}))
            .await
            .expect("cleanup executes");
        assert!(msg.contains("Cleaned up worktree"));
        assert!(!Path::new(&retained.worktree_path).exists());
    }

    struct StubConflictResolver {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ConflictResolver for StubConflictResolver {
        async fn resolve_conflicts(
            &self,
            request: &ConflictResolutionRequest,
        ) -> Result<String, PluginError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            fs::write(request.worktree_path.join("app.txt"), "resolved cleanly\n")
                .map_err(|e| PluginError::Execution(e.to_string()))?;
            let out = StdCommand::new("git")
                .args(["add", "app.txt"])
                .current_dir(&request.worktree_path)
                .output()
                .map_err(|e| PluginError::Execution(e.to_string()))?;
            if !out.status.success() {
                return Err(PluginError::Execution("git add failed".into()));
            }
            Ok("resolved app.txt".into())
        }
    }

    #[tokio::test]
    async fn protected_paths_block_auto_conflict_resolver_and_tier2_push() {
        let fixture = TempGitFixture::new();
        let repo_str = fixture.local_repo.to_string_lossy().into_owned();
        let mut repos = BTreeMap::new();
        repos.insert(
            "demo".into(),
            RepoRunnerConfig {
                path: repo_str.clone(),
                staging_branch: "staging".into(),
                remote: "origin".into(),
                verify_commands: vec![VerifyCommandConfig {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), "true".into()],
                    timeout_secs: 10,
                }],
                auto_resolve_conflicts: true,
            },
        );
        let cfg = WorktreeRunnerConfig {
            allowed_repos: vec![repo_str],
            protected_paths: vec!["crates/paw-policy".into()],
            repos,
            ..WorktreeRunnerConfig::default()
        };

        let resolver_calls = Arc::new(AtomicUsize::new(0));
        let plugin = WorktreeRunnerPlugin::new(cfg, fixture.state_dir.clone(), Redactor::default())
            .with_conflict_resolver(Arc::new(StubConflictResolver {
                calls: Arc::clone(&resolver_calls),
            }));

        // 1) Normal non-protected conflict succeeds via resolver.
        let resolved = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/conflict".into(),
                staging_branch: None,
                job_id: Some("job-resolve-ok".into()),
                retain_for_push: false,
            })
            .await
            .expect("normal conflict resolved");
        assert!(resolved.merge_clean);
        assert_eq!(resolver_calls.load(Ordering::SeqCst), 1);

        // 2) Clean branch touching protected kernel path is flagged HIGH RISK and refused by Tier 2 push.
        let protected_stage = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/protected-edit".into(),
                staging_branch: None,
                job_id: Some("job-protected-push".into()),
                retain_for_push: true,
            })
            .await
            .expect("stage protected");
        assert_eq!(
            protected_stage.protected_files_touched,
            vec!["crates/paw-policy/src/lib.rs"]
        );
        assert!(protected_stage.summary.contains("HIGH RISK"));

        let push_denied = plugin
            .push_staged_branch("demo", "job-protected-push", None)
            .await
            .unwrap_err();
        assert!(matches!(push_denied, PluginError::NotAllowed(_)));
        assert!(!Path::new(&protected_stage.worktree_path).exists());

        // 3) Advance staging on `crates/paw-policy/src/lib.rs` to force a protected conflict,
        //    proving ConflictResolver is NEVER called for protected files.
        run_git_sync(&fixture.local_repo, &["checkout", "staging"]);
        fs::write(
            fixture.local_repo.join("crates/paw-policy/src/lib.rs"),
            "pub const KERNEL: u8 = 77;\n",
        )
        .expect("diverge policy");
        run_git_sync(
            &fixture.local_repo,
            &["add", "crates/paw-policy/src/lib.rs"],
        );
        run_git_sync(
            &fixture.local_repo,
            &["commit", "-m", "staging policy update"],
        );
        run_git_sync(&fixture.local_repo, &["push", "origin", "staging"]);

        let protected_conflict = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/protected-conflict".into(),
                staging_branch: None,
                job_id: Some("job-protected-conflict".into()),
                retain_for_push: false,
            })
            .await
            .expect("protected conflict refused");
        assert!(!protected_conflict.merge_clean);
        assert_eq!(resolver_calls.load(Ordering::SeqCst), 1);
        assert!(!Path::new(&protected_conflict.worktree_path).exists());
    }

    #[tokio::test]
    async fn missing_remote_branch_returns_not_found_error_and_cleans_up_worktree() {
        let fixture = TempGitFixture::new();
        let repo_str = fixture.local_repo.to_string_lossy().into_owned();

        // Create a local-only branch that is never pushed to `origin`.
        run_git_sync(&fixture.local_repo, &["checkout", "-b", "feat/missing"]);
        fs::write(fixture.local_repo.join("local_only.txt"), "unpushed\n").expect("write local");
        run_git_sync(&fixture.local_repo, &["add", "local_only.txt"]);
        run_git_sync(&fixture.local_repo, &["commit", "-m", "unpushed commit"]);
        run_git_sync(&fixture.local_repo, &["checkout", "staging"]);

        let mut repos = BTreeMap::new();
        repos.insert("demo".into(), sh_repo_cfg(&repo_str, "true", 10));
        let cfg = WorktreeRunnerConfig {
            allowed_repos: vec![repo_str],
            protected_paths: vec!["crates/paw-policy".into()],
            repos,
            ..WorktreeRunnerConfig::default()
        };
        let plugin = WorktreeRunnerPlugin::new(cfg, fixture.state_dir.clone(), Redactor::default());

        let job_id = "job-missing-remote";
        let err = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/missing".into(),
                staging_branch: None,
                job_id: Some(job_id.into()),
                retain_for_push: true,
            })
            .await
            .unwrap_err();

        match err {
            PluginError::InvalidInput(msg) => {
                assert!(
                    msg.contains("origin/feat/missing") && msg.contains("not found"),
                    "unexpected error message: {msg}"
                );
            }
            other => panic!("expected PluginError::InvalidInput, got {other:?}"),
        }

        // WorktreeCleanupGuard must have removed both the worktree directory and temp branch.
        let worktree_path = fixture.state_dir.join("worktrees").join(job_id);
        assert!(!worktree_path.exists());
        let branch_check = StdCommand::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/paw/stage-{job_id}"),
            ])
            .current_dir(&fixture.local_repo)
            .status()
            .expect("git rev-parse");
        assert!(!branch_check.success());
    }

    #[tokio::test]
    async fn non_conflict_merge_failure_returns_execution_error_and_cleans_up_worktree() {
        let fixture = TempGitFixture::new();
        let repo_str = fixture.local_repo.to_string_lossy().into_owned();

        // Push an orphan branch with unrelated history so `origin/feat/unrelated` exists
        // but `git merge` fails with zero unmerged files.
        run_git_sync(
            &fixture.local_repo,
            &["checkout", "--orphan", "feat/unrelated"],
        );
        run_git_sync(&fixture.local_repo, &["rm", "-rf", "."]);
        fs::write(fixture.local_repo.join("orphan.txt"), "unrelated\n").expect("write orphan");
        run_git_sync(&fixture.local_repo, &["add", "orphan.txt"]);
        run_git_sync(&fixture.local_repo, &["commit", "-m", "orphan root"]);
        run_git_sync(
            &fixture.local_repo,
            &["push", "-u", "origin", "feat/unrelated"],
        );
        run_git_sync(&fixture.local_repo, &["checkout", "staging"]);

        let mut repos = BTreeMap::new();
        repos.insert("demo".into(), sh_repo_cfg(&repo_str, "true", 10));
        let cfg = WorktreeRunnerConfig {
            allowed_repos: vec![repo_str],
            protected_paths: vec!["crates/paw-policy".into()],
            repos,
            ..WorktreeRunnerConfig::default()
        };
        let plugin = WorktreeRunnerPlugin::new(cfg, fixture.state_dir.clone(), Redactor::default());

        let job_id = "job-unrelated-history";
        let err = plugin
            .stage_and_test(&StageAndTestRequest {
                repo: "demo".into(),
                source_branch: "feat/unrelated".into(),
                staging_branch: None,
                job_id: Some(job_id.into()),
                retain_for_push: true,
            })
            .await
            .unwrap_err();

        match err {
            PluginError::Execution(msg) => {
                assert!(
                    msg.contains("git merge origin/feat/unrelated into staging failed"),
                    "unexpected error message: {msg}"
                );
            }
            other => panic!("expected PluginError::Execution, got {other:?}"),
        }

        let worktree_path = fixture.state_dir.join("worktrees").join(job_id);
        assert!(!worktree_path.exists());
        let branch_check = StdCommand::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/paw/stage-{job_id}"),
            ])
            .current_dir(&fixture.local_repo)
            .status()
            .expect("git rev-parse");
        assert!(!branch_check.success());
    }
}

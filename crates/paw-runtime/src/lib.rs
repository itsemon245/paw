//! Event bus, cron scheduler, deterministic fast-path router, and durable job runner.

pub mod bus;
pub mod consolidation;
pub mod cron;
pub mod router;
pub mod runner;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use paw_core::{
    ConflictResolutionRequest, ConflictResolver, PawConfig, PluginError, ProgressSink, Redactor,
    SeenItemStore,
};
use paw_llm::{BrainRequest, BrainRouter, ChatMessage};
use paw_plugins::{
    BuiltinHandles, BuiltinPluginContext, PluginHostError, PluginRegistry,
    register_enabled_builtins,
};
use paw_policy::PolicyEngine;
use paw_store::{Store, StoreError};
use tokio::sync::Mutex;
use tracing::warn;

pub use bus::EventBus;
pub use consolidation::{
    ConsolidationReport, MEMORY_CONSOLIDATE_EVENT, nightly_consolidation_cron_spec,
    run_memory_consolidation,
};
pub use cron::{CronError, CronJobSpec, CronSchedule, CronScheduler};
pub use paw_llm::{ProposedToolCall, StreamCallback};
pub use router::{FastPathRouter, FastPathRule, FastRouteDecision};
pub use runner::{JobRunOutcome, JobRunner, JobRunnerError, MemoryRecall};

/// SQLite-backed `SeenItemStore` adapter injected into decoupled plugins (e.g. `briefing`).
pub struct StoreSeenAdapter {
    store: Arc<Mutex<Store>>,
}

impl StoreSeenAdapter {
    pub fn new(store: Arc<Mutex<Store>>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl SeenItemStore for StoreSeenAdapter {
    async fn is_seen(&self, namespace: &str, item_key: &str) -> Result<bool, PluginError> {
        let store = self.store.lock().await;
        store
            .is_seen(namespace, item_key)
            .map_err(|err| PluginError::Execution(err.to_string()))
    }

    async fn mark_seen(
        &self,
        namespace: &str,
        item_key: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, PluginError> {
        let store = self.store.lock().await;
        store
            .mark_seen(namespace, item_key, now)
            .map_err(|err| PluginError::Execution(err.to_string()))
    }
}

/// `ConflictResolver` adapter delegating isolated merge-conflict resolution to the `coding` brain profile.
pub struct BrainConflictResolver {
    brain: Arc<BrainRouter>,
    profile: String,
}

impl BrainConflictResolver {
    pub fn new(brain: Arc<BrainRouter>, profile: impl Into<String>) -> Self {
        Self {
            brain,
            profile: profile.into(),
        }
    }
}

#[async_trait]
impl ConflictResolver for BrainConflictResolver {
    async fn resolve_conflicts(
        &self,
        request: &ConflictResolutionRequest,
    ) -> Result<String, PluginError> {
        let prompt = format!(
            "Resolve git merge conflicts in repository `{}` while merging `{}` into `{}`. \
             Conflicted files: {}. Edit only the conflicted files inside the current isolated worktree \
             and stage resolved files with `git add`. Do not push.",
            request.repo_name,
            request.source_branch,
            request.target_branch,
            request.conflicted_files.join(", ")
        );
        let resp = self
            .brain
            .complete(&BrainRequest {
                profile: self.profile.clone(),
                system_prompt: None,
                messages: vec![ChatMessage::user(prompt)],
                tools: Vec::new(),
                working_dir: Some(request.worktree_path.clone()),
                timeout_override: None,
            })
            .await
            .map_err(|err| PluginError::Execution(err.to_string()))?;
        Ok(resp.text)
    }
}

/// Bootstrapped runtime handle assembled by `pawd`.
pub struct Runtime {
    pub config: PawConfig,
    pub policy: Arc<PolicyEngine>,
    pub store: Arc<Mutex<Store>>,
    pub brain: Arc<BrainRouter>,
    pub bus: EventBus,
    pub cron: Arc<Mutex<CronScheduler>>,
    pub plugins: PluginRegistry,
    memory: Option<MemoryRecall>,
}

impl Runtime {
    /// Initialize a runtime backed by an isolated in-memory store (for `--self-check` and tests).
    /// It never reads the owner's memory files.
    pub fn new_in_memory(config: PawConfig, redactor: Redactor) -> Result<Self, StoreError> {
        let store = Store::open_in_memory(redactor)?;
        Ok(Self::from_store(config, store))
    }

    /// Initialize a runtime backed by a file-persisted WAL SQLite database.
    pub fn open(
        config: PawConfig,
        db_path: impl AsRef<Path>,
        redactor: Redactor,
    ) -> Result<Self, StoreError> {
        let store = Store::open(db_path, redactor)?;
        let memory = MemoryRecall {
            dir: config.memory_dir(),
            limit: config.memory.recall_limit,
        };
        let mut runtime = Self::from_store(config, store);
        runtime.memory = Some(memory);
        Ok(runtime)
    }

    fn from_store(config: PawConfig, store: Store) -> Self {
        let policy = Arc::new(PolicyEngine::new(config.policy.clone()));
        let brain = Arc::new(BrainRouter::from_config(&config.brains));
        let store = Arc::new(Mutex::new(store));
        let bus = EventBus::new(Arc::clone(&store), 256);
        let mut scheduler = CronScheduler::new();
        if let Ok(spec) = nightly_consolidation_cron_spec() {
            scheduler.register(spec);
        }
        let cron = Arc::new(Mutex::new(scheduler));
        Self {
            config,
            policy,
            store,
            brain,
            bus,
            cron,
            plugins: PluginRegistry::new(),
            memory: None,
        }
    }

    /// Attach enabled native built-in plugins and configured out-of-process MCP plugins,
    /// then register any plugin-declared cron schedules into `self.cron`.
    pub async fn attach_plugins(
        &mut self,
        state_dir: PathBuf,
        redactor: Redactor,
        progress_sink: Arc<dyn ProgressSink>,
    ) -> Result<BuiltinHandles, PluginHostError> {
        let ctx = BuiltinPluginContext {
            state_dir,
            redactor,
            seen_store: Arc::new(StoreSeenAdapter::new(Arc::clone(&self.store))),
            conflict_resolver: Some(Arc::new(BrainConflictResolver::new(
                Arc::clone(&self.brain),
                "coding",
            ))),
            progress_sink,
        };
        let handles = register_enabled_builtins(&mut self.plugins, &self.config, &ctx)?;

        let mcp_configs = self.config.plugins.mcp.clone();
        for mcp_cfg in &mcp_configs {
            self.plugins.attach_mcp(mcp_cfg).await?;
        }

        let mut cron = self.cron.lock().await;
        for spec in self.plugins.cron_specs() {
            match CronSchedule::parse(&spec.expression) {
                Ok(schedule) => cron.register(CronJobSpec {
                    name: spec.name.clone(),
                    event_kind: spec.event_kind.clone(),
                    schedule,
                    payload: spec.payload.clone(),
                }),
                Err(err) => {
                    warn!(
                        cron_name = %spec.name,
                        expression = %spec.expression,
                        error = %err,
                        "skipping invalid plugin cron expression"
                    );
                }
            }
        }
        drop(cron);

        Ok(handles)
    }

    /// Build a policy-gated `JobRunner` preloaded with all registered native and MCP plugin tools.
    pub fn job_runner(&self) -> JobRunner {
        let mut runner = JobRunner::new(
            Arc::clone(&self.store),
            Arc::clone(&self.policy),
            Arc::clone(&self.brain),
        );
        runner.register_tools(self.plugins.tools());
        if let Some(memory) = &self.memory {
            runner.enable_memory(memory.clone());
        }
        runner
    }
}

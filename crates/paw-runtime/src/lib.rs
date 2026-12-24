//! Event bus, cron scheduler, deterministic fast-path router, and durable job runner.

pub mod bus;
pub mod cron;
pub mod router;
pub mod runner;

use std::path::Path;
use std::sync::Arc;

use paw_core::{PawConfig, Redactor};
use paw_llm::BrainRouter;
use paw_plugins::PluginRegistry;
use paw_policy::PolicyEngine;
use paw_store::{Store, StoreError};
use tokio::sync::Mutex;

pub use bus::EventBus;
pub use cron::{CronError, CronJobSpec, CronSchedule, CronScheduler};
pub use router::{FastPathRouter, FastPathRule, FastRouteDecision};
pub use runner::{JobRunOutcome, JobRunner, JobRunnerError, ToolHandler};

/// Bootstrapped runtime handle assembled by `pawd`.
pub struct Runtime {
    pub config: PawConfig,
    pub policy: Arc<PolicyEngine>,
    pub store: Arc<Mutex<Store>>,
    pub brain: Arc<BrainRouter>,
    pub bus: EventBus,
    pub plugins: PluginRegistry,
}

impl Runtime {
    /// Initialize a runtime backed by an isolated in-memory store (for `--self-check` and tests).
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
        Ok(Self::from_store(config, store))
    }

    fn from_store(config: PawConfig, store: Store) -> Self {
        let policy = Arc::new(PolicyEngine::new(config.policy.clone()));
        let brain = Arc::new(BrainRouter::from_config(&config.brains));
        let store = Arc::new(Mutex::new(store));
        let bus = EventBus::new(Arc::clone(&store), 256);
        Self {
            config,
            policy,
            store,
            brain,
            bus,
            plugins: PluginRegistry::new(),
        }
    }

    pub fn job_runner(&self) -> JobRunner {
        JobRunner::new(
            Arc::clone(&self.store),
            Arc::clone(&self.policy),
            Arc::clone(&self.brain),
        )
    }
}

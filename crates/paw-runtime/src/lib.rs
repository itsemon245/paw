//! Event bus, cron scheduler, deterministic fast-path router, and durable job runner.
//! Expanded in Milestone 1.2.

use paw_core::{PawConfig, Redactor};
use paw_plugins::PluginRegistry;
use paw_policy::PolicyEngine;
use paw_store::{Store, StoreError};

/// Bootstrapped runtime handle assembled by `pawd`.
pub struct Runtime {
    pub config: PawConfig,
    pub policy: PolicyEngine,
    pub store: Store,
    pub plugins: PluginRegistry,
}

impl Runtime {
    /// Initialize a runtime backed by an isolated in-memory store (for `--self-check` and tests).
    pub fn new_in_memory(config: PawConfig, redactor: Redactor) -> Result<Self, StoreError> {
        let policy = PolicyEngine::new(config.policy.clone());
        let store = Store::open_in_memory(redactor)?;
        Ok(Self {
            config,
            policy,
            store,
            plugins: PluginRegistry::new(),
        })
    }
}

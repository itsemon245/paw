//! Event bus, cron scheduler, deterministic fast-path router, and durable job runner.
//! Implemented in Milestone 1.2.

use paw_core::PawConfig;
use paw_plugins::PluginRegistry;
use paw_policy::PolicyEngine;

/// Bootstrapped runtime handle assembled by `pawd`.
#[derive(Debug)]
pub struct Runtime {
    pub config: PawConfig,
    pub policy: PolicyEngine,
    pub plugins: PluginRegistry,
}

impl Runtime {
    pub fn new(config: PawConfig) -> Self {
        Self {
            config,
            policy: PolicyEngine::new(),
            plugins: PluginRegistry::new(),
        }
    }
}

//! Reference plugin: isolated git worktree staging merges, test execution, and diff reports.
//! Depends only on `paw-core` to keep plugins strictly decoupled from the runtime.

use paw_core::PluginDescriptor;

pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: "worktree-runner".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Isolated git worktree merge-to-staging and verification runner".into(),
        tools: Vec::new(),
    }
}

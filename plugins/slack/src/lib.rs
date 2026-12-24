//! Reference plugin: Slack Socket Mode listener, triage, and approval-gated replies.
//! Depends only on `paw-core` to keep plugins strictly decoupled from the runtime.

use paw_core::PluginDescriptor;

pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: "slack".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Slack event triage and background orchestration".into(),
        tools: Vec::new(),
    }
}

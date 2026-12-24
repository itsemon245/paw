//! Reference plugin: scheduled personalized briefings (RSS/news/feeds).
//! Depends only on `paw-core` to keep plugins strictly decoupled from the runtime.

use paw_core::PluginDescriptor;

pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: "briefing".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Scheduled personalized intelligence briefings from configured feeds".into(),
        tools: Vec::new(),
    }
}

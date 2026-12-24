//! Native plugin registry and out-of-process MCP client host.
//! Implemented in Milestone 1.3.

use paw_core::PluginDescriptor;

/// Registry of attached native and MCP plugins.
#[derive(Debug, Default)]
pub struct PluginRegistry {
    descriptors: Vec<PluginDescriptor>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, descriptor: PluginDescriptor) {
        self.descriptors.push(descriptor);
    }

    pub fn list(&self) -> &[PluginDescriptor] {
        &self.descriptors
    }
}

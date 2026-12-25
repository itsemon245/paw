use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::types::{PluginDescriptor, ToolSpec};

/// Typed error returned by native and out-of-process MCP plugin tools and hosts.
#[derive(Debug, Error)]
pub enum PluginError {
    #[error("invalid plugin input: {0}")]
    InvalidInput(String),
    #[error("invalid plugin configuration: {0}")]
    Configuration(String),
    #[error("plugin operation denied: {0}")]
    NotAllowed(String),
    #[error("plugin transport error: {0}")]
    Transport(String),
    #[error("plugin operation `{operation}` timed out after {timeout_secs}s")]
    Timeout {
        operation: String,
        timeout_secs: u64,
    },
    #[error("plugin execution error: {0}")]
    Execution(String),
}

/// Canonical executable tool contract implemented by native plugins and MCP adapters.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn execute(&self, args: Value) -> Result<String, PluginError>;
}

/// Declarative recurring schedule exported by a native plugin without depending on `paw-runtime`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCronSpec {
    pub name: String,
    pub event_kind: String,
    pub expression: String,
    pub payload: Value,
}

/// Contract implemented by decoupled in-process Rust plugins under `plugins/*`.
pub trait NativePlugin: Send + Sync {
    fn descriptor(&self) -> PluginDescriptor;
    fn tools(&self) -> Vec<Arc<dyn Tool>>;

    fn cron_specs(&self) -> Vec<PluginCronSpec> {
        Vec::new()
    }
}

/// Minimal deduplication store seam so plugins can use SQLite `seen_items` without depending on `paw-store`.
#[async_trait]
pub trait SeenItemStore: Send + Sync {
    /// Check whether `item_key` has already been seen in `namespace`.
    async fn is_seen(&self, namespace: &str, item_key: &str) -> Result<bool, PluginError>;

    /// Mark `item_key` in `namespace` as seen. Returns `true` only on the first sighting.
    async fn mark_seen(
        &self,
        namespace: &str,
        item_key: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, PluginError>;
}

/// Request passed to an optional coding executor to propose merge conflict resolution in an isolated worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictResolutionRequest {
    pub repo_name: String,
    pub worktree_path: PathBuf,
    pub source_branch: String,
    pub target_branch: String,
    pub conflicted_files: Vec<String>,
}

/// Optional external CLI executor seam for conflict resolution inside isolated worktrees.
#[async_trait]
pub trait ConflictResolver: Send + Sync {
    async fn resolve_conflicts(
        &self,
        request: &ConflictResolutionRequest,
    ) -> Result<String, PluginError>;
}

/// Lightweight progress callback seam for streaming long-running plugin step updates to chat surfaces.
pub trait ProgressSink: Send + Sync {
    fn report(&self, message: &str);
}

/// No-op progress sink used when no live UI surface is attached.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopProgressSink;

impl ProgressSink for NoopProgressSink {
    fn report(&self, _message: &str) {}
}

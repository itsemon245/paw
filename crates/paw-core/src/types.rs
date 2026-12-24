use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Provenance of an event or job context, used by `paw-policy` for taint enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// Direct command or approval from the verified owner.
    OwnerDirect,
    /// Internal scheduler tick, daemon lifecycle event, or local OS signal.
    SystemInternal,
    /// Untrusted third-party content (Slack messages from others, RSS, webhooks, web pages).
    ExternalUntrusted,
}

/// Deterministic capability risk tier enforced by `paw-policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier {
    #[serde(rename = "tier0_readonly")]
    Tier0ReadOnly,
    #[serde(rename = "tier1_isolated")]
    Tier1IsolatedWrite,
    #[serde(rename = "tier2_external")]
    Tier2ExternalEffect,
    #[serde(rename = "tier3_destructive")]
    Tier3Destructive,
}

/// Typed event envelope moving across the `pawd` event bus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: Uuid,
    pub source: String,
    pub kind: String,
    pub trust: TrustLevel,
    pub timestamp: DateTime<Utc>,
    pub payload: serde_json::Value,
    pub dedupe_key: Option<String>,
}

impl Event {
    pub fn new(
        source: impl Into<String>,
        kind: impl Into<String>,
        trust: TrustLevel,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            source: source.into(),
            kind: kind.into(),
            trust,
            timestamp: Utc::now(),
            payload,
            dedupe_key: None,
        }
    }
}

/// Lifecycle state of a durable background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    WaitingApproval,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

/// Durable unit of agent work tracked by `pawd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    pub title: String,
    pub status: JobStatus,
    pub trust: TrustLevel,
    pub tainted_by_external: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Job {
    pub fn new(title: impl Into<String>, trust: TrustLevel) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            title: title.into(),
            status: JobStatus::Queued,
            trust,
            tainted_by_external: trust == TrustLevel::ExternalUntrusted,
            created_at: now,
            updated_at: now,
        }
    }
}

/// Declarative metadata for any native, MCP, or remote-node tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub risk_tier: RiskTier,
    pub supports_dry_run: bool,
    pub required_node: Option<String>,
}

/// Pending human-in-the-loop approval request bound to one exact tool invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: Uuid,
    pub job_id: Uuid,
    pub tool_name: String,
    pub args_hash: String,
    pub summary: String,
    pub risk_tier: RiskTier,
    pub expires_at: DateTime<Utc>,
}

/// Owner response to an `ApprovalRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approved,
    Rejected { reason: Option<String> },
}

/// Metadata exposed by every decoupled plugin crate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDescriptor {
    pub name: String,
    pub version: String,
    pub description: String,
    pub tools: Vec<ToolSpec>,
}

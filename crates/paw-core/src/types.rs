use chrono::{DateTime, NaiveDate, Utc};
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

impl TrustLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerDirect => "owner_direct",
            Self::SystemInternal => "system_internal",
            Self::ExternalUntrusted => "external_untrusted",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value {
            "owner_direct" => Some(Self::OwnerDirect),
            "system_internal" => Some(Self::SystemInternal),
            "external_untrusted" => Some(Self::ExternalUntrusted),
            _ => None,
        }
    }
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

impl RiskTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tier0ReadOnly => "tier0_readonly",
            Self::Tier1IsolatedWrite => "tier1_isolated",
            Self::Tier2ExternalEffect => "tier2_external",
            Self::Tier3Destructive => "tier3_destructive",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value {
            "tier0_readonly" => Some(Self::Tier0ReadOnly),
            "tier1_isolated" => Some(Self::Tier1IsolatedWrite),
            "tier2_external" => Some(Self::Tier2ExternalEffect),
            "tier3_destructive" => Some(Self::Tier3Destructive),
            _ => None,
        }
    }
}

/// Typed event envelope moving across the `pawd` event bus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "waiting_approval" => Some(Self::WaitingApproval),
            "paused" => Some(Self::Paused),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Durable unit of agent work tracked by `pawd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    pub title: String,
    pub status: JobStatus,
    pub trust: TrustLevel,
    pub tainted_by_external: bool,
    pub step_count: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Workspace whose project notes the job may use. Jobs without one rely on the projects named
    /// in the owner's prompt.
    #[serde(default)]
    pub workspace: Option<String>,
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
            step_count: 0,
            created_at: now,
            updated_at: now,
            workspace: None,
        }
    }
}

/// Append-only audit record of a single executed step within a `Job`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStep {
    pub id: Uuid,
    pub job_id: Uuid,
    pub step_index: u32,
    pub tool_name: String,
    pub args_json: String,
    pub output_summary: String,
    pub cost_usd: f64,
    pub latency_ms: u64,
    pub created_at: DateTime<Utc>,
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

/// Lifecycle state of an approval record in `paw-store`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Consumed,
    Expired,
}

impl ApprovalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Consumed => "consumed",
            Self::Expired => "expired",
        }
    }

    pub fn parse_str(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            "consumed" => Some(Self::Consumed),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

/// Pending human-in-the-loop approval request bound to one exact tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: Uuid,
    pub job_id: Uuid,
    pub tool_name: String,
    pub args_hash: String,
    pub summary: String,
    pub risk_tier: RiskTier,
    pub expires_at: DateTime<Utc>,
}

/// Persisted, single-use owner approval grant validated by `paw-policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalGrant {
    pub id: Uuid,
    pub job_id: Uuid,
    pub tool_name: String,
    pub args_hash: String,
    pub summary: String,
    pub risk_tier: RiskTier,
    pub status: ApprovalStatus,
    pub issued_by: Option<TrustLevel>,
    pub explicit_destructive_override: bool,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub consumed_at: Option<DateTime<Utc>>,
    pub rejection_reason: Option<String>,
}

/// Owner response to an `ApprovalRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approved,
    Rejected { reason: Option<String> },
}

/// Semantic memory entry. For file-backed scopes the Markdown line is the master copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFact {
    pub id: Uuid,
    pub scope: String,
    pub key: String,
    pub content: String,
    /// Where the fact came from, such as a URL, a note path or a commit.
    #[serde(default)]
    pub source: Option<String>,
    /// Last day the fact was checked against its source.
    #[serde(default)]
    pub verified_on: Option<NaiveDate>,
    pub source_job_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Security and policy decision audit log entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub id: Uuid,
    pub job_id: Option<Uuid>,
    pub tool_name: String,
    pub risk_tier: RiskTier,
    pub decision: String,
    pub reason: String,
    pub created_at: DateTime<Utc>,
}

/// Metadata exposed by every decoupled plugin crate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDescriptor {
    pub name: String,
    pub version: String,
    pub description: String,
    pub tools: Vec<ToolSpec>,
}

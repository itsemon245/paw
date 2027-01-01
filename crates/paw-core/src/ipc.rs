use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::{Job, JobStep};

/// Local Unix-socket control request sent by `paw` CLI to `pawd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    ListJobs {
        limit: usize,
    },
    JobLogs {
        job_id: Uuid,
    },
    Approve {
        id: Uuid,
        destructive_override: bool,
    },
    Reject {
        id: Uuid,
        reason: Option<String>,
    },
    CancelJob {
        job_id: Uuid,
    },
    RunPrompt {
        prompt: String,
        profile: Option<String>,
        #[serde(default)]
        workspace: Option<String>,
    },
    MemorySearch {
        query: String,
        limit: usize,
    },
    ConsolidateMemory,
}

/// Snapshot returned by `IpcRequest::Status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub node_name: String,
    pub schema_version: i64,
    pub active_surfaces: Vec<String>,
    pub registered_plugins: Vec<String>,
    pub configured_profiles: Vec<String>,
}

/// Summary of one hybrid memory recall match returned over IPC/Gateway.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryHitSummary {
    pub scope: String,
    pub key: String,
    pub content: String,
    pub score: f32,
}

/// Local Unix-socket response returned by `pawd` to `paw` CLI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Status(DaemonStatus),
    Jobs { jobs: Vec<Job> },
    JobLogs { job: Job, steps: Vec<JobStep> },
    MemoryHits { hits: Vec<MemoryHitSummary> },
    Ack { message: String },
    JobSubmitted { job: Job },
    Error { message: String },
}

/// Expand a leading `~/` against `$HOME` if present.
pub fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return format!("{home}/{rest}");
    }
    path.to_owned()
}

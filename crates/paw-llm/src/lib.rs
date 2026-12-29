//! Unified brain router supporting CLI executors (`agy`, `claude`) and HTTP
//! model providers (frontier APIs and local OpenAI-compatible servers).

mod cli;
mod openai;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{BrainBackendConfig, BrainsConfig, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tracing::warn;

pub use cli::{CliAgyBackend, CliClaudeBackend};
pub use openai::OpenAiCompatBackend;

#[derive(Debug, Error)]
pub enum BrainError {
    #[error("no backend configured for profile `{0}`")]
    UnknownProfile(String),
    #[error("backend `{backend}` rate limited: {detail}")]
    RateLimited { backend: String, detail: String },
    #[error("backend `{backend}` quota exhausted: {detail}")]
    QuotaExceeded { backend: String, detail: String },
    #[error("backend `{backend}` timed out after {timeout_secs}s")]
    Timeout { backend: String, timeout_secs: u64 },
    #[error("backend `{backend}` unavailable: {detail}")]
    Unavailable { backend: String, detail: String },
    #[error("invalid request for backend `{backend}`: {detail}")]
    InvalidRequest { backend: String, detail: String },
    #[error("all backends for profile `{profile}` failed: {detail}")]
    AllBackendsFailed { profile: String, detail: String },
}

impl BrainError {
    /// Only transient/quota/availability failures trigger profile fallback.
    pub fn should_fallback(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::QuotaExceeded { .. }
                | Self::Timeout { .. }
                | Self::Unavailable { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub content: String,
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: content.into(),
            tool_call_id: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: content.into(),
            tool_call_id: None,
        }
    }

    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Tool,
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// Structured tool invocation proposed by a model or executor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default)]
    pub target_paths: Vec<String>,
}

/// Normalized input request sent to any `BrainBackend` through `BrainRouter`.
#[derive(Debug, Clone)]
pub struct BrainRequest {
    pub profile: String,
    pub system_prompt: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub working_dir: Option<PathBuf>,
    pub timeout_override: Option<Duration>,
}

/// Token accounting reported by a backend when available.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageStats {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Normalized output returned by any CLI executor or HTTP model provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainResponse {
    pub backend_used: String,
    pub text: String,
    pub tool_calls: Vec<ProposedToolCall>,
    pub usage: UsageStats,
    pub cost_usd: f64,
    pub latency_ms: u64,
}

/// Callback invoked incrementally as a streaming brain backend produces text chunks.
pub type StreamCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Uniform interface implemented by CLI executors (`agy`, `claude`) and HTTP providers.
#[async_trait]
pub trait BrainBackend: Send + Sync {
    fn name(&self) -> &str;
    async fn complete(&self, request: &BrainRequest) -> Result<BrainResponse, BrainError>;
    async fn complete_streaming(
        &self,
        request: &BrainRequest,
        _on_chunk: Option<StreamCallback>,
    ) -> Result<BrainResponse, BrainError> {
        self.complete(request).await
    }
}

/// Profile-based brain router with ordered fallback across heterogeneous backends.
pub struct BrainRouter {
    profiles: BTreeMap<String, Vec<String>>,
    backends: BTreeMap<String, Arc<dyn BrainBackend>>,
}

impl BrainRouter {
    pub fn from_config(config: &BrainsConfig) -> Self {
        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        for (name, backend_cfg) in &config.backends {
            let instance: Arc<dyn BrainBackend> = match backend_cfg {
                BrainBackendConfig::CliAgy {
                    command,
                    timeout_secs,
                } => Arc::new(CliAgyBackend::new(
                    name.clone(),
                    command.clone(),
                    Duration::from_secs(*timeout_secs),
                )),
                BrainBackendConfig::CliClaude {
                    command,
                    timeout_secs,
                } => Arc::new(CliClaudeBackend::new(
                    name.clone(),
                    command.clone(),
                    Duration::from_secs(*timeout_secs),
                )),
                BrainBackendConfig::OpenaiCompat {
                    base_url,
                    model,
                    api_key,
                    timeout_secs,
                } => Arc::new(OpenAiCompatBackend::new(
                    name.clone(),
                    base_url,
                    model.clone(),
                    api_key.clone(),
                    Duration::from_secs(*timeout_secs),
                )),
            };
            backends.insert(name.clone(), instance);
        }
        Self {
            profiles: config.profiles.clone(),
            backends,
        }
    }

    pub fn from_parts(
        profiles: BTreeMap<String, Vec<String>>,
        backends: BTreeMap<String, Arc<dyn BrainBackend>>,
    ) -> Self {
        Self { profiles, backends }
    }

    pub fn profile_names(&self) -> Vec<String> {
        self.profiles.keys().cloned().collect()
    }

    /// Execute `request` against the configured profile fallback chain.
    pub async fn complete(&self, request: &BrainRequest) -> Result<BrainResponse, BrainError> {
        self.complete_streaming(request, None).await
    }

    /// Execute `request` against the configured profile fallback chain, forwarding incremental text chunks.
    pub async fn complete_streaming(
        &self,
        request: &BrainRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<BrainResponse, BrainError> {
        let chain = self
            .profiles
            .get(&request.profile)
            .ok_or_else(|| BrainError::UnknownProfile(request.profile.clone()))?;

        let mut failures = Vec::new();
        for backend_name in chain {
            let Some(backend) = self.backends.get(backend_name) else {
                failures.push(format!("{backend_name}: not registered"));
                continue;
            };

            match backend.complete_streaming(request, on_chunk.clone()).await {
                Ok(response) => return Ok(response),
                Err(err) if err.should_fallback() => {
                    warn!(
                        profile = %request.profile,
                        backend = %backend_name,
                        error = %err,
                        "brain backend failed; trying next fallback"
                    );
                    failures.push(err.to_string());
                }
                Err(err) => return Err(err),
            }
        }

        Err(BrainError::AllBackendsFailed {
            profile: request.profile.clone(),
            detail: failures.join(" | "),
        })
    }
}

pub(crate) fn extract_target_paths(args: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(obj) = args.as_object() {
        for key in ["path", "file", "file_path", "repo_path", "target_path"] {
            if let Some(val) = obj.get(key).and_then(Value::as_str) {
                paths.push(val.to_owned());
            }
        }
        if let Some(arr) = obj.get("paths").and_then(Value::as_array) {
            for item in arr {
                if let Some(val) = item.as_str() {
                    paths.push(val.to_owned());
                }
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubBackend {
        name: String,
        behavior: StubBehavior,
        calls: Arc<AtomicUsize>,
    }

    enum StubBehavior {
        Ok(String),
        RateLimited,
        InvalidRequest,
    }

    #[async_trait]
    impl BrainBackend for StubBackend {
        fn name(&self) -> &str {
            &self.name
        }

        async fn complete(&self, _request: &BrainRequest) -> Result<BrainResponse, BrainError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.behavior {
                StubBehavior::Ok(text) => Ok(BrainResponse {
                    backend_used: self.name.clone(),
                    text: text.clone(),
                    tool_calls: Vec::new(),
                    usage: UsageStats::default(),
                    cost_usd: 0.0,
                    latency_ms: 5,
                }),
                StubBehavior::RateLimited => Err(BrainError::RateLimited {
                    backend: self.name.clone(),
                    detail: "429 too many requests".into(),
                }),
                StubBehavior::InvalidRequest => Err(BrainError::InvalidRequest {
                    backend: self.name.clone(),
                    detail: "malformed schema".into(),
                }),
            }
        }
    }

    fn sample_request(profile: &str) -> BrainRequest {
        BrainRequest {
            profile: profile.into(),
            system_prompt: None,
            messages: vec![ChatMessage::user("ping")],
            tools: Vec::new(),
            working_dir: None,
            timeout_override: None,
        }
    }

    #[tokio::test]
    async fn falls_back_to_secondary_backend_on_rate_limit() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "agy".into(),
            Arc::new(StubBackend {
                name: "agy".into(),
                behavior: StubBehavior::RateLimited,
                calls: Arc::clone(&primary_calls),
            }),
        );
        backends.insert(
            "claude".into(),
            Arc::new(StubBackend {
                name: "claude".into(),
                behavior: StubBehavior::Ok("handled by claude".into()),
                calls: Arc::clone(&fallback_calls),
            }),
        );

        let mut profiles = BTreeMap::new();
        profiles.insert("fast".into(), vec!["agy".into(), "claude".into()]);
        let router = BrainRouter::from_parts(profiles, backends);

        let resp = router
            .complete(&sample_request("fast"))
            .await
            .expect("fallback should succeed");
        assert_eq!(resp.backend_used, "claude");
        assert_eq!(resp.text, "handled by claude");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn does_not_fallback_on_invalid_request() {
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert(
            "agy".into(),
            Arc::new(StubBackend {
                name: "agy".into(),
                behavior: StubBehavior::InvalidRequest,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        );
        backends.insert(
            "claude".into(),
            Arc::new(StubBackend {
                name: "claude".into(),
                behavior: StubBehavior::Ok("unused".into()),
                calls: Arc::clone(&fallback_calls),
            }),
        );

        let mut profiles = BTreeMap::new();
        profiles.insert("fast".into(), vec!["agy".into(), "claude".into()]);
        let router = BrainRouter::from_parts(profiles, backends);

        let err = router.complete(&sample_request("fast")).await.unwrap_err();
        assert!(matches!(err, BrainError::InvalidRequest { .. }));
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
    }
}

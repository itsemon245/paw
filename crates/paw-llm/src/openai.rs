use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    BrainBackend, BrainError, BrainRequest, BrainResponse, MessageRole, ProposedToolCall,
    UsageStats,
};

const MAX_OPENAI_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn build_openai_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

async fn read_bounded_openai_body(
    backend: &str,
    mut resp: reqwest::Response,
) -> Result<(StatusCode, String), BrainError> {
    let status = resp.status();
    if let Some(len) = resp.content_length()
        && len > MAX_OPENAI_RESPONSE_BYTES as u64
    {
        return Err(BrainError::Unavailable {
            backend: backend.to_owned(),
            detail: format!(
                "response Content-Length ({len} bytes) exceeded {MAX_OPENAI_RESPONSE_BYTES}-byte limit"
            ),
        });
    }
    let mut raw = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| BrainError::Unavailable {
        backend: backend.to_owned(),
        detail: err.to_string(),
    })? {
        if raw.len().saturating_add(chunk.len()) > MAX_OPENAI_RESPONSE_BYTES {
            return Err(BrainError::Unavailable {
                backend: backend.to_owned(),
                detail: format!("response exceeded {MAX_OPENAI_RESPONSE_BYTES}-byte limit"),
            });
        }
        raw.extend_from_slice(&chunk);
    }
    Ok((status, String::from_utf8_lossy(&raw).into_owned()))
}

fn truncate_error_snippet(raw: &str) -> String {
    if raw.chars().count() <= 512 {
        return raw.to_owned();
    }
    let mut out: String = raw.chars().take(509).collect();
    out.push_str("...");
    out
}

/// OpenAI-compatible HTTP provider supporting frontier APIs and local `llama.cpp`/`vLLM`/Ollama.
pub struct OpenAiCompatBackend {
    name: String,
    base_url: String,
    model: String,
    api_key: Option<String>,
    timeout: Duration,
    client: reqwest::Client,
}

impl OpenAiCompatBackend {
    pub fn new(
        name: String,
        base_url: &str,
        model: String,
        api_key: Option<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            name,
            base_url: base_url.trim_end_matches('/').to_owned(),
            model,
            api_key,
            timeout,
            client: build_openai_client(),
        }
    }
}

#[derive(Debug, Serialize)]
struct OpenAiRequest {
    model: String,
    messages: Vec<OpenAiMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OpenAiTool>,
}

#[derive(Debug, Serialize)]
struct OpenAiMessage {
    role: &'static str,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct OpenAiTool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: OpenAiFunction,
}

#[derive(Debug, Serialize)]
struct OpenAiFunction {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, Deserialize)]
struct OpenAiResponse {
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    message: OpenAiChoiceMessage,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoiceMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OpenAiToolCall>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCall {
    id: String,
    function: OpenAiToolCallFn,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCallFn {
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[async_trait]
impl BrainBackend for OpenAiCompatBackend {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, request: &BrainRequest) -> Result<BrainResponse, BrainError> {
        let mut messages = Vec::new();
        if let Some(system) = &request.system_prompt {
            messages.push(OpenAiMessage {
                role: "system",
                content: system.clone(),
                tool_call_id: None,
            });
        }
        for msg in &request.messages {
            let role = match msg.role {
                MessageRole::System => "system",
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::Tool => "tool",
            };
            messages.push(OpenAiMessage {
                role,
                content: msg.content.clone(),
                tool_call_id: msg.tool_call_id.clone(),
            });
        }

        let tools = request
            .tools
            .iter()
            .map(|spec| OpenAiTool {
                kind: "function",
                function: OpenAiFunction {
                    name: spec.name.clone(),
                    description: spec.description.clone(),
                    parameters: spec.input_schema.clone(),
                },
            })
            .collect();

        let body = OpenAiRequest {
            model: self.model.clone(),
            messages,
            tools,
        };

        let url = format!("{}/chat/completions", self.base_url);
        let timeout = request.timeout_override.unwrap_or(self.timeout);
        let started = Instant::now();

        let mut req_builder = self.client.post(&url).timeout(timeout).json(&body);
        if let Some(key) = &self.api_key {
            req_builder = req_builder.bearer_auth(key);
        }

        let resp = req_builder.send().await.map_err(|err| {
            if err.is_timeout() {
                BrainError::Timeout {
                    backend: self.name.clone(),
                    timeout_secs: timeout.as_secs(),
                }
            } else {
                BrainError::Unavailable {
                    backend: self.name.clone(),
                    detail: err.to_string(),
                }
            }
        })?;

        let (status, raw_text) = read_bounded_openai_body(&self.name, resp).await?;

        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(BrainError::RateLimited {
                backend: self.name.clone(),
                detail: truncate_error_snippet(&raw_text),
            });
        }
        if status == StatusCode::PAYMENT_REQUIRED {
            return Err(BrainError::QuotaExceeded {
                backend: self.name.clone(),
                detail: truncate_error_snippet(&raw_text),
            });
        }
        if status.is_client_error() {
            return Err(BrainError::InvalidRequest {
                backend: self.name.clone(),
                detail: format!("HTTP {status}: {}", truncate_error_snippet(&raw_text)),
            });
        }
        if !status.is_success() {
            return Err(BrainError::Unavailable {
                backend: self.name.clone(),
                detail: format!("HTTP {status}: {}", truncate_error_snippet(&raw_text)),
            });
        }

        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        parse_openai_response(&self.name, &raw_text, latency_ms)
    }
}

fn parse_openai_response(
    backend_name: &str,
    raw: &str,
    latency_ms: u64,
) -> Result<BrainResponse, BrainError> {
    let parsed: OpenAiResponse =
        serde_json::from_str(raw).map_err(|err| BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: format!("invalid OpenAI-compat response JSON: {err}"),
        })?;

    let first = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: "response contained zero choices".into(),
        })?;

    let mut tool_calls = Vec::new();
    for call in first.message.tool_calls {
        let arguments: Value =
            serde_json::from_str(&call.function.arguments).unwrap_or(Value::Null);
        let target_paths = extract_target_paths(&arguments);
        tool_calls.push(ProposedToolCall {
            id: call.id,
            name: call.function.name,
            arguments,
            target_paths,
        });
    }

    let usage = parsed.usage.map_or_default(|u| UsageStats {
        input_tokens: u.prompt_tokens,
        output_tokens: u.completion_tokens,
    });

    Ok(BrainResponse {
        backend_used: backend_name.to_owned(),
        text: first.message.content.unwrap_or_default(),
        tool_calls,
        usage,
        cost_usd: 0.0,
        latency_ms,
    })
}

fn extract_target_paths(args: &Value) -> Vec<String> {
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

#[derive(Debug, Serialize)]
struct OpenAiEmbedRequest<'a> {
    model: &'a str,
    input: &'a str,
}

#[derive(Debug, Deserialize)]
struct OpenAiEmbedResponse {
    data: Vec<OpenAiEmbedDatum>,
}

#[derive(Debug, Deserialize)]
struct OpenAiEmbedDatum {
    embedding: Vec<f32>,
}

impl OpenAiCompatBackend {
    /// Fetch a dense embedding vector from an OpenAI-compatible `/v1/embeddings` endpoint.
    pub async fn embed(&self, input: &str) -> Result<Vec<f32>, BrainError> {
        let url = format!("{}/embeddings", self.base_url);
        let body = OpenAiEmbedRequest {
            model: &self.model,
            input,
        };
        let mut req = self.client.post(&url).timeout(self.timeout).json(&body);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(|err| {
            if err.is_timeout() {
                BrainError::Timeout {
                    backend: self.name.clone(),
                    timeout_secs: self.timeout.as_secs(),
                }
            } else {
                BrainError::Unavailable {
                    backend: self.name.clone(),
                    detail: format!("HTTP embedding transport error: {err}"),
                }
            }
        })?;
        let (status, raw_text) = read_bounded_openai_body(&self.name, resp).await?;
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(BrainError::RateLimited {
                backend: self.name.clone(),
                detail: "HTTP 429 rate limited".into(),
            });
        }
        if status == StatusCode::PAYMENT_REQUIRED {
            return Err(BrainError::QuotaExceeded {
                backend: self.name.clone(),
                detail: "HTTP 402 quota exceeded".into(),
            });
        }
        if status.is_client_error() {
            return Err(BrainError::InvalidRequest {
                backend: self.name.clone(),
                detail: format!("HTTP {status}"),
            });
        }
        if !status.is_success() {
            return Err(BrainError::Unavailable {
                backend: self.name.clone(),
                detail: format!("HTTP {status}"),
            });
        }
        parse_embeddings_response(&self.name, &raw_text)
    }
}

fn parse_embeddings_response(backend_name: &str, raw: &str) -> Result<Vec<f32>, BrainError> {
    let parsed: OpenAiEmbedResponse =
        serde_json::from_str(raw).map_err(|err| BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: format!("invalid OpenAI-compat embeddings JSON: {err}"),
        })?;
    let first = parsed
        .data
        .into_iter()
        .next()
        .ok_or_else(|| BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: "embeddings response contained zero items".into(),
        })?;
    if first.embedding.is_empty() {
        return Err(BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: "embeddings vector was empty".into(),
        });
    }
    Ok(first.embedding)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_tool_calls_and_extracts_target_paths() {
        let raw = r#"{
            "choices": [{
                "message": {
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "function": {
                            "name": "fs.write",
                            "arguments": "{\"path\":\"crates/paw-policy/src/lib.rs\"}"
                        }
                    }]
                }
            }],
            "usage": {"prompt_tokens": 120, "completion_tokens": 45}
        }"#;
        let resp = parse_openai_response("local", raw, 42).expect("parse response");
        assert_eq!(resp.usage.input_tokens, 120);
        assert_eq!(resp.usage.output_tokens, 45);
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "fs.write");
        assert_eq!(
            resp.tool_calls[0].target_paths,
            vec!["crates/paw-policy/src/lib.rs"]
        );
    }

    #[test]
    fn parses_openai_embeddings_response() {
        let raw = r#"{"data":[{"embedding":[0.25,-0.5,0.75]}]}"#;
        let vec = parse_embeddings_response("embed-local", raw).expect("parse embed");
        assert_eq!(vec, vec![0.25_f32, -0.5_f32, 0.75_f32]);
    }
}

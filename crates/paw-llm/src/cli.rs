use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;
use tokio::process::Command;

use crate::{BrainBackend, BrainError, BrainRequest, BrainResponse, MessageRole, UsageStats};

/// Executor backed by the local Antigravity CLI (`agy`).
pub struct CliAgyBackend {
    name: String,
    command: String,
    timeout: Duration,
}

impl CliAgyBackend {
    pub fn new(name: String, command: String, timeout: Duration) -> Self {
        Self {
            name,
            command,
            timeout,
        }
    }
}

#[async_trait]
impl BrainBackend for CliAgyBackend {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, request: &BrainRequest) -> Result<BrainResponse, BrainError> {
        let prompt = render_cli_prompt(request);
        let timeout = request.timeout_override.unwrap_or(self.timeout);
        let args = vec!["--prompt".to_owned(), prompt];
        let output = run_cli_subprocess(
            &self.name,
            &self.command,
            &args,
            request.working_dir.as_deref(),
            timeout,
        )
        .await?;

        Ok(BrainResponse {
            backend_used: self.name.clone(),
            text: output.stdout.trim().to_owned(),
            tool_calls: Vec::new(),
            usage: UsageStats::default(),
            cost_usd: 0.0,
            latency_ms: output.latency_ms,
        })
    }
}

/// Executor backed by the local Claude Code CLI (`claude`, using monthly Claude credits).
pub struct CliClaudeBackend {
    name: String,
    command: String,
    timeout: Duration,
}

impl CliClaudeBackend {
    pub fn new(name: String, command: String, timeout: Duration) -> Self {
        Self {
            name,
            command,
            timeout,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ClaudeJsonOutput {
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    total_cost_usd: Option<f64>,
}

#[async_trait]
impl BrainBackend for CliClaudeBackend {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, request: &BrainRequest) -> Result<BrainResponse, BrainError> {
        let prompt = render_cli_prompt(request);
        let timeout = request.timeout_override.unwrap_or(self.timeout);
        let args = vec![
            "--print".to_owned(),
            "--output-format".to_owned(),
            "json".to_owned(),
            prompt,
        ];
        let output = run_cli_subprocess(
            &self.name,
            &self.command,
            &args,
            request.working_dir.as_deref(),
            timeout,
        )
        .await?;

        let (text, cost_usd) = parse_claude_output(&output.stdout);
        Ok(BrainResponse {
            backend_used: self.name.clone(),
            text,
            tool_calls: Vec::new(),
            usage: UsageStats::default(),
            cost_usd,
            latency_ms: output.latency_ms,
        })
    }
}

struct CliOutput {
    stdout: String,
    latency_ms: u64,
}

fn parse_claude_output(raw: &str) -> (String, f64) {
    if let Ok(parsed) = serde_json::from_str::<ClaudeJsonOutput>(raw.trim())
        && let Some(result) = parsed.result
    {
        return (
            result.trim().to_owned(),
            parsed.total_cost_usd.unwrap_or(0.0),
        );
    }
    (raw.trim().to_owned(), 0.0)
}

fn render_cli_prompt(request: &BrainRequest) -> String {
    let mut parts = Vec::new();
    if let Some(system) = &request.system_prompt {
        parts.push(format!("[system]\n{system}"));
    }
    for msg in &request.messages {
        let role = match msg.role {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        };
        parts.push(format!("[{role}]\n{}", msg.content));
    }
    parts.join("\n\n")
}

async fn run_cli_subprocess(
    backend_name: &str,
    command: &str,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
) -> Result<CliOutput, BrainError> {
    let mut cmd = Command::new(command);
    for (key, _) in std::env::vars() {
        if key.starts_with("PAW_") {
            cmd.env_remove(key);
        }
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }

    let started = Instant::now();
    let child = cmd.spawn().map_err(|err| BrainError::Unavailable {
        backend: backend_name.to_owned(),
        detail: format!("failed to spawn `{command}`: {err}"),
    })?;

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| BrainError::Timeout {
            backend: backend_name.to_owned(),
            timeout_secs: timeout.as_secs(),
        })?
        .map_err(|err| BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: format!("failed waiting for `{command}`: {err}"),
        })?;

    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        let combined = format!("{stderr} {stdout}").to_ascii_lowercase();
        if combined.contains("rate limit") || combined.contains("429") {
            return Err(BrainError::RateLimited {
                backend: backend_name.to_owned(),
                detail: stderr.trim().to_owned(),
            });
        }
        if combined.contains("quota")
            || combined.contains("credit")
            || combined.contains("limit reached")
        {
            return Err(BrainError::QuotaExceeded {
                backend: backend_name.to_owned(),
                detail: stderr.trim().to_owned(),
            });
        }
        return Err(BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: format!("exit status {:?}: {}", output.status.code(), stderr.trim()),
        });
    }

    Ok(CliOutput { stdout, latency_ms })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_json_envelope_and_falls_back_to_plain_text() {
        let (text, cost) = parse_claude_output(r#"{"result":"done","total_cost_usd":0.04}"#);
        assert_eq!(text, "done");
        assert!((cost - 0.04).abs() < f64::EPSILON);

        let (plain, plain_cost) = parse_claude_output("plain answer\n");
        assert_eq!(plain, "plain answer");
        assert!(plain_cost.abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn cli_subprocess_classifies_quota_error_for_fallback() {
        let err = run_cli_subprocess(
            "claude",
            "/bin/sh",
            &[
                "-c".to_owned(),
                "echo 'monthly quota exceeded' >&2; exit 1".to_owned(),
            ],
            None,
            Duration::from_secs(5),
        )
        .await
        .err()
        .expect("should fail");
        assert!(matches!(err, BrainError::QuotaExceeded { .. }));
        assert!(err.should_fallback());
    }
}

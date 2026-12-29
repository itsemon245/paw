use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use paw_core::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::{
    BrainBackend, BrainError, BrainRequest, BrainResponse, MessageRole, ProposedToolCall,
    StreamCallback, UsageStats,
};

const TOOL_CALL_FENCE_OPEN: &str = "```paw-tool-call";
const TOOL_CALL_FENCE_CLOSE: &str = "```";
const MAX_CLI_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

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
        self.complete_streaming(request, None).await
    }

    async fn complete_streaming(
        &self,
        request: &BrainRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<BrainResponse, BrainError> {
        let prompt = render_cli_prompt(request);
        let timeout = request.timeout_override.unwrap_or(self.timeout);
        let args = vec!["--prompt".to_owned(), prompt];
        let output = run_cli_subprocess_streaming(
            &self.name,
            &self.command,
            &args,
            request.working_dir.as_deref(),
            timeout,
            on_chunk,
        )
        .await?;

        let (text, tool_calls) = parse_cli_tool_calls(&output.stdout, &request.tools);
        Ok(BrainResponse {
            backend_used: self.name.clone(),
            text,
            tool_calls,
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

        let (raw_text, cost_usd) = parse_claude_output(&output.stdout);
        let (text, tool_calls) = parse_cli_tool_calls(&raw_text, &request.tools);
        Ok(BrainResponse {
            backend_used: self.name.clone(),
            text,
            tool_calls,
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
    if !request.tools.is_empty() {
        parts.push(render_tool_catalog(&request.tools));
    }
    parts.join("\n\n")
}

fn render_tool_catalog(tools: &[ToolSpec]) -> String {
    let mut lines = vec![
        "[tools]".to_owned(),
        "To invoke a tool, output a fenced `paw-tool-call` block containing a JSON object \
         (or a JSON array of objects for multiple calls):"
            .to_owned(),
        TOOL_CALL_FENCE_OPEN.to_owned(),
        r#"{"name": "<tool_name>", "arguments": { ... }}"#.to_owned(),
        TOOL_CALL_FENCE_CLOSE.to_owned(),
        "Available tools:".to_owned(),
    ];
    for tool in tools {
        let schema = serde_json::to_string(&tool.input_schema).unwrap_or_else(|_| "{}".to_owned());
        lines.push(format!(
            "- {}: {} | input_schema: {}",
            tool.name, tool.description, schema
        ));
    }
    lines.join("\n")
}

pub(crate) fn parse_cli_tool_calls(
    raw_text: &str,
    allowed_tools: &[ToolSpec],
) -> (String, Vec<ProposedToolCall>) {
    if allowed_tools.is_empty() {
        return (raw_text.trim().to_owned(), Vec::new());
    }

    let allowed_names: HashSet<&str> = allowed_tools.iter().map(|t| t.name.as_str()).collect();
    let mut kept_lines: Vec<&str> = Vec::new();
    let mut tool_calls: Vec<ProposedToolCall> = Vec::new();
    let mut next_call_index: usize = 0;

    let mut in_block = false;
    let mut block_raw_lines: Vec<&str> = Vec::new();
    let mut block_body_lines: Vec<&str> = Vec::new();
    let mut skip_leading_blank_after_strip = false;

    for line in raw_text.lines() {
        if in_block {
            block_raw_lines.push(line);
            if line.trim() == TOOL_CALL_FENCE_CLOSE {
                let body = block_body_lines.join("\n");
                let extracted =
                    extract_calls_from_block(&body, &allowed_names, &mut next_call_index);
                if extracted.is_empty() {
                    kept_lines.append(&mut block_raw_lines);
                } else {
                    tool_calls.extend(extracted);
                    block_raw_lines.clear();
                    skip_leading_blank_after_strip = true;
                }
                block_body_lines.clear();
                in_block = false;
            } else {
                block_body_lines.push(line);
            }
            continue;
        }

        if line.trim() == TOOL_CALL_FENCE_OPEN {
            in_block = true;
            block_raw_lines.clear();
            block_body_lines.clear();
            block_raw_lines.push(line);
            continue;
        }

        if skip_leading_blank_after_strip {
            if line.trim().is_empty()
                && kept_lines.last().is_some_and(|prev| prev.trim().is_empty())
            {
                continue;
            }
            skip_leading_blank_after_strip = false;
        }

        kept_lines.push(line);
    }

    if in_block {
        kept_lines.extend(block_raw_lines);
    }

    if tool_calls.is_empty() {
        return (raw_text.trim().to_owned(), Vec::new());
    }

    (kept_lines.join("\n").trim().to_owned(), tool_calls)
}

fn extract_calls_from_block(
    block_body: &str,
    allowed_names: &HashSet<&str>,
    next_call_index: &mut usize,
) -> Vec<ProposedToolCall> {
    let Ok(value) = serde_json::from_str::<Value>(block_body.trim()) else {
        return Vec::new();
    };
    let items: &[Value] = match &value {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(_) => std::slice::from_ref(&value),
        _ => return Vec::new(),
    };

    let mut calls = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !allowed_names.contains(name) {
            continue;
        }
        let Some(arguments) = obj.get("arguments") else {
            continue;
        };
        if !arguments.is_object() {
            continue;
        }
        *next_call_index += 1;
        let target_paths = crate::extract_target_paths(arguments);
        calls.push(ProposedToolCall {
            id: format!("cli-call-{next_call_index}"),
            name: name.to_owned(),
            arguments: arguments.clone(),
            target_paths,
        });
    }
    calls
}

async fn run_cli_subprocess(
    backend_name: &str,
    command: &str,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
) -> Result<CliOutput, BrainError> {
    run_cli_subprocess_streaming(backend_name, command, args, working_dir, timeout, None).await
}

async fn read_bounded_stream<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining > 0 {
            out.extend_from_slice(&chunk[..n.min(remaining)]);
        }
    }
    Ok(out)
}

async fn run_cli_subprocess_streaming(
    backend_name: &str,
    command: &str,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
    on_chunk: Option<StreamCallback>,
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
    let mut child = cmd.spawn().map_err(|err| BrainError::Unavailable {
        backend: backend_name.to_owned(),
        detail: format!("failed to spawn `{command}`: {err}"),
    })?;

    let stdout_pipe = child.stdout.take().ok_or_else(|| BrainError::Unavailable {
        backend: backend_name.to_owned(),
        detail: format!("missing stdout pipe for `{command}`"),
    })?;
    let stderr_pipe = child.stderr.take().ok_or_else(|| BrainError::Unavailable {
        backend: backend_name.to_owned(),
        detail: format!("missing stderr pipe for `{command}`"),
    })?;

    let (status, stdout, stderr) = tokio::time::timeout(timeout, async {
        let stderr_task = tokio::spawn(read_bounded_stream(stderr_pipe, MAX_CLI_OUTPUT_BYTES));
        let mut reader = BufReader::new(stdout_pipe);
        let mut stdout_bytes = Vec::new();
        let mut line_buf = Vec::new();
        let mut suppress_stream = false;

        loop {
            line_buf.clear();
            let n = reader
                .read_until(b'\n', &mut line_buf)
                .await
                .map_err(|err| BrainError::Unavailable {
                    backend: backend_name.to_owned(),
                    detail: format!("failed reading stdout from `{command}`: {err}"),
                })?;
            if n == 0 {
                break;
            }
            let remaining = MAX_CLI_OUTPUT_BYTES.saturating_sub(stdout_bytes.len());
            if remaining > 0 {
                stdout_bytes.extend_from_slice(&line_buf[..n.min(remaining)]);
            }
            if !suppress_stream {
                let text_chunk = String::from_utf8_lossy(&line_buf);
                if text_chunk.trim() == TOOL_CALL_FENCE_OPEN {
                    suppress_stream = true;
                } else if let Some(cb) = &on_chunk {
                    cb(&text_chunk);
                }
            }
        }

        let status = child.wait().await.map_err(|err| BrainError::Unavailable {
            backend: backend_name.to_owned(),
            detail: format!("failed waiting for `{command}`: {err}"),
        })?;
        let stderr_bytes = stderr_task
            .await
            .map_err(|err| BrainError::Unavailable {
                backend: backend_name.to_owned(),
                detail: format!("stderr reader task failed for `{command}`: {err}"),
            })?
            .map_err(|err| BrainError::Unavailable {
                backend: backend_name.to_owned(),
                detail: format!("failed reading stderr from `{command}`: {err}"),
            })?;

        Ok::<_, BrainError>((
            status,
            String::from_utf8_lossy(&stdout_bytes).into_owned(),
            String::from_utf8_lossy(&stderr_bytes).into_owned(),
        ))
    })
    .await
    .map_err(|_| BrainError::Timeout {
        backend: backend_name.to_owned(),
        timeout_secs: timeout.as_secs(),
    })??;

    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    if !status.success() {
        return Err(classify_cli_failure(
            backend_name,
            status.code(),
            &stdout,
            &stderr,
        ));
    }

    Ok(CliOutput { stdout, latency_ms })
}

fn classify_cli_failure(
    backend_name: &str,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> BrainError {
    let combined = format!("{stderr} {stdout}").to_ascii_lowercase();
    if combined.contains("rate limit") || combined.contains("429") {
        return BrainError::RateLimited {
            backend: backend_name.to_owned(),
            detail: stderr.trim().to_owned(),
        };
    }
    if combined.contains("quota")
        || combined.contains("credit")
        || combined.contains("limit reached")
    {
        return BrainError::QuotaExceeded {
            backend: backend_name.to_owned(),
            detail: stderr.trim().to_owned(),
        };
    }
    BrainError::Unavailable {
        backend: backend_name.to_owned(),
        detail: format!("exit status {exit_code:?}: {}", stderr.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChatMessage;
    use paw_core::RiskTier;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SCRIPT_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempStubScript {
        dir: PathBuf,
        script: PathBuf,
    }

    impl TempStubScript {
        fn new(body: &str) -> Self {
            let seq = TEMP_SCRIPT_COUNTER.fetch_add(1, Ordering::SeqCst);
            let dir =
                std::env::temp_dir().join(format!("paw-llm-cli-test-{}-{seq}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let script = dir.join("stub-cli.sh");
            std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("write stub script");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub script");
            Self { dir, script }
        }

        fn command(&self) -> String {
            self.script.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempStubScript {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn sample_tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "worktree.stage".into(),
                description: "Stage a branch in an isolated git worktree".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "repo_path": { "type": "string" },
                        "branch": { "type": "string" }
                    },
                    "required": ["repo_path", "branch"]
                }),
                risk_tier: RiskTier::Tier1IsolatedWrite,
                supports_dry_run: true,
                required_node: None,
            },
            ToolSpec {
                name: "slack.reply".into(),
                description: "Reply to a Slack thread".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "channel": { "type": "string" },
                        "text": { "type": "string" }
                    }
                }),
                risk_tier: RiskTier::Tier2ExternalEffect,
                supports_dry_run: false,
                required_node: None,
            },
        ]
    }

    #[test]
    fn parses_claude_json_envelope_and_falls_back_to_plain_text() {
        let (text, cost) = parse_claude_output(r#"{"result":"done","total_cost_usd":0.04}"#);
        assert_eq!(text, "done");
        assert!((cost - 0.04).abs() < f64::EPSILON);

        let (plain, plain_cost) = parse_claude_output("plain answer\n");
        assert_eq!(plain, "plain answer");
        assert!(plain_cost.abs() < f64::EPSILON);
    }

    #[test]
    fn render_cli_prompt_omits_tool_catalog_when_empty_and_appends_when_present() {
        let base_req = BrainRequest {
            profile: "balanced".into(),
            system_prompt: Some("You are paw.".into()),
            messages: vec![ChatMessage::user("Status check")],
            tools: Vec::new(),
            working_dir: None,
            timeout_override: None,
        };
        let without_tools = render_cli_prompt(&base_req);
        assert_eq!(
            without_tools,
            "[system]\nYou are paw.\n\n[user]\nStatus check"
        );
        assert!(!without_tools.contains("[tools]"));
        assert!(!without_tools.contains("paw-tool-call"));

        let mut with_tools_req = base_req;
        with_tools_req.tools = sample_tools();
        let with_tools = render_cli_prompt(&with_tools_req);
        assert!(with_tools.contains("[tools]"));
        assert!(with_tools.contains("```paw-tool-call"));
        assert!(with_tools.contains("worktree.stage"));
        assert!(with_tools.contains("Stage a branch in an isolated git worktree"));
        assert!(with_tools.contains("\"repo_path\""));
        assert!(with_tools.contains("slack.reply"));
    }

    #[test]
    fn parse_cli_tool_calls_extracts_single_block_and_preserves_prose() {
        let tools = sample_tools();
        let raw = "I will stage the branch now.\n\n\
                   ```paw-tool-call\n\
                   {\"name\": \"worktree.stage\", \"arguments\": {\"repo_path\": \"/repos/paw\", \"branch\": \"feat/x\"}}\n\
                   ```\n\n\
                   Waiting for the tool result.";

        let (text, calls) = parse_cli_tool_calls(raw, &tools);
        assert_eq!(
            text,
            "I will stage the branch now.\n\nWaiting for the tool result."
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "cli-call-1");
        assert_eq!(calls[0].name, "worktree.stage");
        assert_eq!(
            calls[0].arguments,
            json!({"repo_path": "/repos/paw", "branch": "feat/x"})
        );
        assert_eq!(calls[0].target_paths, vec!["/repos/paw"]);
    }

    #[test]
    fn parse_cli_tool_calls_extracts_multiple_blocks_and_arrays() {
        let tools = sample_tools();
        let raw = "Running two steps:\n\n\
                   ```paw-tool-call\n\
                   [\n\
                     {\"name\": \"worktree.stage\", \"arguments\": {\"repo_path\": \"/repos/a\", \"branch\": \"main\"}},\n\
                     {\"name\": \"slack.reply\", \"arguments\": {\"channel\": \"C123\", \"text\": \"staged\"}}\n\
                   ]\n\
                   ```\n\n\
                   ```json\n\
                   {\"keep\": true}\n\
                   ```\n\n\
                   ```paw-tool-call\n\
                   {\"name\": \"slack.reply\", \"arguments\": {\"channel\": \"C123\", \"text\": \"done\"}}\n\
                   ```\n\
                   All queued.";

        let (text, calls) = parse_cli_tool_calls(raw, &tools);
        assert_eq!(
            text,
            "Running two steps:\n\n```json\n{\"keep\": true}\n```\n\nAll queued."
        );
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].id, "cli-call-1");
        assert_eq!(calls[0].name, "worktree.stage");
        assert_eq!(calls[1].id, "cli-call-2");
        assert_eq!(calls[1].name, "slack.reply");
        assert_eq!(calls[2].id, "cli-call-3");
        assert_eq!(calls[2].name, "slack.reply");
        assert_eq!(
            calls[2].arguments,
            json!({"channel": "C123", "text": "done"})
        );
    }

    #[test]
    fn parse_cli_tool_calls_ignores_unknown_tools_malformed_json_and_non_object_args() {
        let tools = sample_tools();

        let unknown = "Before.\n```paw-tool-call\n{\"name\": \"shell.exec\", \"arguments\": {\"cmd\": \"ls\"}}\n```\nAfter.";
        let (text, calls) = parse_cli_tool_calls(unknown, &tools);
        assert_eq!(text, unknown);
        assert_eq!(calls, Vec::new());

        let malformed = "```paw-tool-call\n{not valid json\n```";
        let (text, calls) = parse_cli_tool_calls(malformed, &tools);
        assert_eq!(text, malformed);
        assert_eq!(calls, Vec::new());

        let non_object_args =
            "```paw-tool-call\n{\"name\": \"worktree.stage\", \"arguments\": [\"a\", \"b\"]}\n```";
        let (text, calls) = parse_cli_tool_calls(non_object_args, &tools);
        assert_eq!(text, non_object_args);
        assert_eq!(calls, Vec::new());

        let unclosed =
            "```paw-tool-call\n{\"name\": \"worktree.stage\", \"arguments\": {\"branch\": \"x\"}}";
        let (text, calls) = parse_cli_tool_calls(unclosed, &tools);
        assert_eq!(text, unclosed);
        assert_eq!(calls, Vec::new());
    }

    #[test]
    fn parse_cli_tool_calls_returns_plain_text_when_no_blocks_present() {
        let tools = sample_tools();
        let raw = "  Everything looks healthy. No tools needed.  \n";
        let (text, calls) = parse_cli_tool_calls(raw, &tools);
        assert_eq!(text, "Everything looks healthy. No tools needed.");
        assert_eq!(calls, Vec::new());
    }

    #[tokio::test]
    async fn cli_agy_and_claude_backends_wire_tool_call_extraction() {
        let agy_stub = TempStubScript::new(
            r#"printf '%s\n' 'Checking now.' '```paw-tool-call' '{"name":"worktree.stage","arguments":{"repo_path":"/repo","branch":"feat/e2e"}}' '```'"#,
        );
        let agy = CliAgyBackend::new("agy".into(), agy_stub.command(), Duration::from_secs(5));
        let req = BrainRequest {
            profile: "balanced".into(),
            system_prompt: None,
            messages: vec![ChatMessage::user("Stage feat/e2e")],
            tools: sample_tools(),
            working_dir: None,
            timeout_override: None,
        };
        let agy_resp = agy.complete(&req).await.expect("agy complete");
        assert_eq!(agy_resp.text, "Checking now.");
        assert_eq!(agy_resp.tool_calls.len(), 1);
        assert_eq!(agy_resp.tool_calls[0].id, "cli-call-1");
        assert_eq!(agy_resp.tool_calls[0].name, "worktree.stage");
        assert_eq!(agy_resp.tool_calls[0].target_paths, vec!["/repo"]);

        let claude_stub = TempStubScript::new(
            r#"printf '%s' '{"result":"Replying now.\n```paw-tool-call\n{\"name\":\"slack.reply\",\"arguments\":{\"channel\":\"C1\",\"text\":\"hi\"}}\n```","total_cost_usd":0.02}'"#,
        );
        let claude = CliClaudeBackend::new(
            "claude".into(),
            claude_stub.command(),
            Duration::from_secs(5),
        );
        let claude_resp = claude.complete(&req).await.expect("claude complete");
        assert_eq!(claude_resp.text, "Replying now.");
        assert!((claude_resp.cost_usd - 0.02).abs() < f64::EPSILON);
        assert_eq!(claude_resp.tool_calls.len(), 1);
        assert_eq!(claude_resp.tool_calls[0].id, "cli-call-1");
        assert_eq!(claude_resp.tool_calls[0].name, "slack.reply");
        assert_eq!(
            claude_resp.tool_calls[0].arguments,
            json!({"channel": "C1", "text": "hi"})
        );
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

    #[tokio::test]
    async fn cli_agy_complete_streaming_emits_chunks_and_suppresses_tool_fence() {
        let stub = TempStubScript::new(
            r#"printf '%s\n' 'First streamed line.' 'Second streamed line.' '```paw-tool-call' '{"name":"worktree.stage","arguments":{"repo_path":"/repo","branch":"feat/stream"}}' '```'"#,
        );
        let agy = CliAgyBackend::new("agy".into(), stub.command(), Duration::from_secs(5));
        let req = BrainRequest {
            profile: "balanced".into(),
            system_prompt: None,
            messages: vec![ChatMessage::user("Stream output")],
            tools: sample_tools(),
            working_dir: None,
            timeout_override: None,
        };

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = std::sync::Arc::clone(&seen);
        let callback: crate::StreamCallback = std::sync::Arc::new(move |chunk: &str| {
            seen_clone.lock().expect("lock").push(chunk.to_owned());
        });

        let resp = agy
            .complete_streaming(&req, Some(callback))
            .await
            .expect("agy streaming complete");

        let chunks = seen.lock().expect("lock").clone();
        assert_eq!(chunks.len(), 2, "expected 2 prose chunks, got {chunks:?}");
        assert_eq!(chunks[0], "First streamed line.\n");
        assert_eq!(chunks[1], "Second streamed line.\n");
        assert!(
            !chunks
                .iter()
                .any(|c| c.contains("paw-tool-call") || c.contains("worktree.stage")),
            "tool call JSON must not be streamed to user: {chunks:?}"
        );
        assert_eq!(resp.text, "First streamed line.\nSecond streamed line.");
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].name, "worktree.stage");
    }
}

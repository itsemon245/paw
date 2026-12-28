use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{
    McpPluginConfig, PluginDescriptor, PluginError, RiskTier, Tool, ToolSpec, expand_tilde,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{debug, info};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

trait AsyncLineReader: AsyncBufRead + Unpin + Send {}
impl<T: AsyncBufRead + Unpin + Send> AsyncLineReader for T {}

trait AsyncLineWriter: AsyncWrite + Unpin + Send {}
impl<T: AsyncWrite + Unpin + Send> AsyncLineWriter for T {}

struct McpConnection {
    reader: Box<dyn AsyncLineReader>,
    writer: Box<dyn AsyncLineWriter>,
    _child: Option<Child>,
}

/// Out-of-process MCP JSON-RPC 2.0 client supporting stdio subprocesses and Unix sockets.
pub struct McpClient {
    plugin_name: String,
    timeout: Duration,
    next_id: AtomicU64,
    conn: Mutex<McpConnection>,
}

impl McpClient {
    /// Connect to an MCP server declared in `config`, perform the MCP `initialize` handshake,
    /// and return a ready client.
    pub async fn connect(config: &McpPluginConfig) -> Result<Self, PluginError> {
        let timeout = Duration::from_secs(config.timeout_secs.max(1));
        let conn = match config.transport.as_str() {
            "stdio" => connect_stdio(config)?,
            "unix" => connect_unix(config, timeout).await?,
            other => {
                return Err(PluginError::Configuration(format!(
                    "unsupported MCP transport `{other}` for plugin `{}`",
                    config.name
                )));
            }
        };

        let client = Self {
            plugin_name: config.name.clone(),
            timeout,
            next_id: AtomicU64::new(1),
            conn: Mutex::new(conn),
        };
        client.initialize().await?;
        Ok(client)
    }

    async fn initialize(&self) -> Result<(), PluginError> {
        let _ = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "pawd",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await?;

        self.notify("notifications/initialized", json!({})).await?;
        info!(plugin = %self.plugin_name, "initialized MCP server connection");
        Ok(())
    }

    /// Discover all tools exposed by this MCP server via `tools/list`.
    pub async fn list_tools(&self) -> Result<Vec<McpRemoteTool>, PluginError> {
        let result = self.request("tools/list", json!({})).await?;
        let parsed: ToolsListResult = serde_json::from_value(result).map_err(|err| {
            PluginError::Transport(format!(
                "invalid MCP tools/list response from `{}`: {err}",
                self.plugin_name
            ))
        })?;
        Ok(parsed.tools)
    }

    /// Invoke a single MCP tool by its server-side `raw_name`.
    pub async fn call_tool(&self, raw_name: &str, arguments: Value) -> Result<String, PluginError> {
        let result = self
            .request(
                "tools/call",
                json!({
                    "name": raw_name,
                    "arguments": arguments,
                }),
            )
            .await?;

        let parsed: ToolCallResult = serde_json::from_value(result.clone()).map_err(|err| {
            PluginError::Transport(format!(
                "invalid MCP tools/call response from `{}`: {err}",
                self.plugin_name
            ))
        })?;

        let text = render_tool_call_content(&parsed.content, &result);
        if parsed.is_error {
            return Err(PluginError::Execution(text));
        }
        Ok(text)
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), PluginError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let encoded = serde_json::to_string(&payload).map_err(|err| {
            PluginError::Transport(format!("failed serializing MCP notify: {err}"))
        })?;

        let mut guard = self.conn.lock().await;
        tokio::time::timeout(self.timeout, async {
            guard.writer.write_all(encoded.as_bytes()).await?;
            guard.writer.write_all(b"\n").await?;
            guard.writer.flush().await
        })
        .await
        .map_err(|_| PluginError::Timeout {
            operation: format!("mcp:{}:{method}", self.plugin_name),
            timeout_secs: self.timeout.as_secs(),
        })?
        .map_err(|err| {
            PluginError::Transport(format!(
                "failed writing MCP notification to `{}`: {err}",
                self.plugin_name
            ))
        })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let encoded = serde_json::to_string(&payload).map_err(|err| {
            PluginError::Transport(format!("failed serializing MCP request: {err}"))
        })?;

        let mut guard = self.conn.lock().await;
        let line = tokio::time::timeout(self.timeout, async {
            guard.writer.write_all(encoded.as_bytes()).await?;
            guard.writer.write_all(b"\n").await?;
            guard.writer.flush().await?;
            read_mcp_response_line(&self.plugin_name, &mut guard.reader, id).await
        })
        .await
        .map_err(|_| PluginError::Timeout {
            operation: format!("mcp:{}:{method}", self.plugin_name),
            timeout_secs: self.timeout.as_secs(),
        })?
        .map_err(|err| {
            PluginError::Transport(format!(
                "MCP I/O error for `{}` ({method}): {err}",
                self.plugin_name
            ))
        })?;

        let resp: JsonRpcResponse = serde_json::from_str(&line).map_err(|err| {
            PluginError::Transport(format!(
                "invalid JSON-RPC response from `{}`: {err}",
                self.plugin_name
            ))
        })?;

        if resp.id != Some(json!(id)) {
            return Err(PluginError::Transport(format!(
                "mismatched JSON-RPC response id from `{}`: expected {id}, got {:?}",
                self.plugin_name, resp.id
            )));
        }

        if let Some(err) = resp.error {
            return Err(PluginError::Execution(format!(
                "MCP error {} from `{}`: {}",
                err.code, self.plugin_name, err.message
            )));
        }

        Ok(resp.result.unwrap_or(Value::Null))
    }
}

async fn read_mcp_response_line(
    plugin_name: &str,
    reader: &mut Box<dyn AsyncLineReader>,
    expected_id: u64,
) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt as _;

    const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;
    const MAX_STALE_SKIPS: usize = 16;

    let mut raw = Vec::new();
    let mut stale_skipped = 0_usize;
    loop {
        raw.clear();
        let bytes = (&mut *reader)
            .take((MAX_MCP_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut raw)
            .await?;
        if bytes == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "MCP server closed stream before responding",
            ));
        }
        if bytes > MAX_MCP_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("MCP server response exceeded {MAX_MCP_LINE_BYTES}-byte cap"),
            ));
        }
        let text = String::from_utf8_lossy(&raw);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Skip unsolicited notifications and stale responses from earlier timed-out requests.
        if let Ok(peek) = serde_json::from_str::<Value>(trimmed) {
            if peek.get("id").is_none() {
                let notif_method = peek
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                debug!(
                    plugin = %plugin_name,
                    method = notif_method,
                    "ignored unsolicited MCP notification"
                );
                continue;
            }
            if let Some(resp_id) = peek.get("id").and_then(Value::as_u64)
                && resp_id < expected_id
                && stale_skipped < MAX_STALE_SKIPS
            {
                stale_skipped += 1;
                debug!(
                    plugin = %plugin_name,
                    stale_id = resp_id,
                    expected_id,
                    "skipped stale MCP response from earlier timed-out call"
                );
                continue;
            }
        }
        return Ok(trimmed.to_owned());
    }
}

fn connect_stdio(config: &McpPluginConfig) -> Result<McpConnection, PluginError> {
    let command = config
        .command
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| {
            PluginError::Configuration(format!(
                "MCP plugin `{}` requires `command` for stdio transport",
                config.name
            ))
        })?;

    let mut cmd = Command::new(command);
    // Clear inherited daemon secrets; forward only minimal POSIX runtime vars plus explicit `config.env`.
    cmd.env_clear();
    for key in ["PATH", "HOME", "USER", "LANG", "LC_ALL", "TMPDIR"] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.args(&config.args)
        .envs(&config.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|err| {
        PluginError::Transport(format!(
            "failed spawning MCP stdio server `{}` (`{command}`): {err}",
            config.name
        ))
    })?;

    let stdin = child.stdin.take().ok_or_else(|| {
        PluginError::Transport(format!("missing stdin handle for MCP `{}`", config.name))
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        PluginError::Transport(format!("missing stdout handle for MCP `{}`", config.name))
    })?;

    Ok(McpConnection {
        reader: Box::new(BufReader::new(stdout)),
        writer: Box::new(stdin),
        _child: Some(child),
    })
}

async fn connect_unix(
    config: &McpPluginConfig,
    timeout: Duration,
) -> Result<McpConnection, PluginError> {
    let raw_socket = config
        .socket_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| {
            PluginError::Configuration(format!(
                "MCP plugin `{}` requires `socket_path` for unix transport",
                config.name
            ))
        })?;
    let socket_path = expand_tilde(raw_socket);

    let stream = tokio::time::timeout(timeout, UnixStream::connect(&socket_path))
        .await
        .map_err(|_| PluginError::Timeout {
            operation: format!("mcp:{}:connect", config.name),
            timeout_secs: timeout.as_secs(),
        })?
        .map_err(|err| {
            PluginError::Transport(format!(
                "failed connecting to MCP unix socket `{socket_path}` for `{}`: {err}",
                config.name
            ))
        })?;

    let (read_half, write_half) = stream.into_split();
    Ok(McpConnection {
        reader: Box::new(BufReader::new(read_half)),
        writer: Box::new(write_half),
        _child: None,
    })
}

/// Discovered MCP tool metadata returned by `tools/list`.
#[derive(Debug, Clone, Deserialize)]
pub struct McpRemoteTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_input_schema", rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Option<McpToolAnnotations>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpToolAnnotations {
    #[serde(default, rename = "readOnlyHint")]
    pub read_only_hint: Option<bool>,
    #[serde(default, rename = "destructiveHint")]
    pub destructive_hint: Option<bool>,
}

fn default_input_schema() -> Value {
    json!({"type": "object"})
}

#[derive(Debug, Deserialize)]
struct ToolsListResult {
    #[serde(default)]
    tools: Vec<McpRemoteTool>,
}

#[derive(Debug, Deserialize)]
struct ToolCallResult {
    #[serde(default)]
    content: Vec<ToolContentBlock>,
    #[serde(default, rename = "isError")]
    is_error: bool,
}

#[derive(Debug, Deserialize)]
struct ToolContentBlock {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

fn render_tool_call_content(blocks: &[ToolContentBlock], raw: &Value) -> String {
    let texts: Vec<&str> = blocks.iter().filter_map(|b| b.text.as_deref()).collect();
    if !texts.is_empty() {
        return texts.join("\n");
    }
    raw.to_string()
}

/// Resolve the effective `RiskTier` and whether execution is permitted under `max_risk_tier`.
///
/// Explicit entries in `config.tool_overrides` always win (allowing operators to elevate specific
/// tools to `Tier3Destructive` even when `max_risk_tier` is `Tier2ExternalEffect`). Un-overridden
/// tools whose inferred tier exceeds `max_risk_tier` are marked blocked at execution time as
/// defense in depth on top of `paw-policy`.
pub(crate) fn resolve_mcp_tool_risk(
    config: &McpPluginConfig,
    namespaced_name: &str,
    raw_name: &str,
    annotations: Option<&McpToolAnnotations>,
) -> (RiskTier, bool) {
    if let Some(&override_tier) = config
        .tool_overrides
        .get(namespaced_name)
        .or_else(|| config.tool_overrides.get(raw_name))
    {
        return (override_tier, false);
    }

    let inferred = match annotations {
        Some(ann) if ann.destructive_hint == Some(true) => RiskTier::Tier3Destructive,
        Some(ann) if ann.read_only_hint == Some(true) => RiskTier::Tier0ReadOnly,
        // Conservative security invariant: unannotated MCP tools are assumed to have external effects
        // so tightening `max_risk_tier` below Tier 2 blocks them unless explicitly overridden.
        _ => RiskTier::Tier2ExternalEffect,
    };

    let blocked_by_ceiling = inferred > config.max_risk_tier;
    (inferred, blocked_by_ceiling)
}

/// Namespaced executable `Tool` adapter backed by an out-of-process `McpClient`.
pub struct McpToolAdapter {
    client: Arc<McpClient>,
    raw_name: String,
    spec: ToolSpec,
    blocked_by_ceiling: bool,
    max_risk_tier: RiskTier,
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        if self.blocked_by_ceiling {
            return Err(PluginError::NotAllowed(format!(
                "MCP tool `{}` inferred risk tier `{}` exceeds plugin max_risk_tier `{}`",
                self.spec.name,
                self.spec.risk_tier.as_str(),
                self.max_risk_tier.as_str()
            )));
        }
        self.client.call_tool(&self.raw_name, args).await
    }
}

/// Connect to an MCP plugin server and build its `PluginDescriptor` and wrapped `Tool` adapters.
pub async fn load_mcp_plugin(
    config: &McpPluginConfig,
) -> Result<(PluginDescriptor, Vec<Arc<dyn Tool>>), PluginError> {
    let client = Arc::new(McpClient::connect(config).await?);
    let remote_tools = client.list_tools().await?;

    let prefix = format!("{}.", config.name);
    let mut specs = Vec::with_capacity(remote_tools.len());
    let mut adapters: Vec<Arc<dyn Tool>> = Vec::with_capacity(remote_tools.len());

    for remote in remote_tools {
        let namespaced_name = if remote.name.starts_with(&prefix) {
            remote.name.clone()
        } else {
            format!("{prefix}{}", remote.name)
        };
        let (risk_tier, blocked_by_ceiling) = resolve_mcp_tool_risk(
            config,
            &namespaced_name,
            &remote.name,
            remote.annotations.as_ref(),
        );

        let spec = ToolSpec {
            name: namespaced_name,
            description: remote.description,
            input_schema: remote.input_schema,
            risk_tier,
            supports_dry_run: false,
            required_node: None,
        };
        specs.push(spec.clone());
        adapters.push(Arc::new(McpToolAdapter {
            client: Arc::clone(&client),
            raw_name: remote.name,
            spec,
            blocked_by_ceiling,
            max_risk_tier: config.max_risk_tier,
        }));
    }

    let descriptor = PluginDescriptor {
        name: config.name.clone(),
        version: "mcp".into(),
        description: format!("Out-of-process MCP plugin ({})", config.transport),
        tools: specs,
    };

    Ok((descriptor, adapters))
}

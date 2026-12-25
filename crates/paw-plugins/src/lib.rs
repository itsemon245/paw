//! Native plugin registry and out-of-process MCP (stdio / Unix socket) client host.

pub mod builtin;
pub mod mcp;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use paw_core::{
    McpPluginConfig, NativePlugin, PluginCronSpec, PluginDescriptor, PluginError, Tool, ToolSpec,
};
use thiserror::Error;
use tracing::info;

pub use builtin::{
    BuiltinHandles, BuiltinPluginContext, SlackEventAction, register_enabled_builtins,
};
pub use mcp::{McpClient, McpRemoteTool, McpToolAdapter, McpToolAnnotations, load_mcp_plugin};

#[derive(Debug, Error)]
pub enum PluginHostError {
    #[error("plugin `{0}` is already registered")]
    DuplicatePlugin(String),
    #[error("tool `{tool}` from plugin `{plugin}` conflicts with an already registered tool")]
    DuplicateTool { plugin: String, tool: String },
    #[error("plugin error: {0}")]
    Plugin(#[from] PluginError),
}

/// Registry of attached native Rust plugins and out-of-process MCP servers.
#[derive(Default)]
pub struct PluginRegistry {
    descriptors: Vec<PluginDescriptor>,
    plugin_names: BTreeSet<String>,
    tools: BTreeMap<String, Arc<dyn Tool>>,
    cron_specs: Vec<PluginCronSpec>,
}

impl std::fmt::Debug for PluginRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRegistry")
            .field("descriptors", &self.descriptors)
            .field("plugin_names", &self.plugin_names)
            .field("tool_count", &self.tools.len())
            .field("cron_count", &self.cron_specs.len())
            .finish_non_exhaustive()
    }
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a descriptor-only plugin entry (for metadata/introspection).
    pub fn register(&mut self, descriptor: PluginDescriptor) {
        if self.plugin_names.insert(descriptor.name.clone()) {
            self.descriptors.push(descriptor);
        }
    }

    /// Register a native in-process plugin along with its executable tools and cron specs.
    pub fn register_native(
        &mut self,
        plugin: &dyn NativePlugin,
    ) -> Result<PluginDescriptor, PluginHostError> {
        let descriptor = plugin.descriptor();
        let tools = plugin.tools();
        let crons = plugin.cron_specs();
        self.insert_plugin(descriptor.clone(), tools, crons)?;
        info!(
            plugin = %descriptor.name,
            tools = descriptor.tools.len(),
            "registered native plugin"
        );
        Ok(descriptor)
    }

    /// Connect and register an out-of-process MCP plugin declared in `config.toml`.
    pub async fn attach_mcp(
        &mut self,
        config: &McpPluginConfig,
    ) -> Result<PluginDescriptor, PluginHostError> {
        let (descriptor, tools) = load_mcp_plugin(config).await?;
        self.insert_plugin(descriptor.clone(), tools, Vec::new())?;
        info!(
            plugin = %descriptor.name,
            transport = %config.transport,
            tools = descriptor.tools.len(),
            "attached MCP plugin"
        );
        Ok(descriptor)
    }

    fn insert_plugin(
        &mut self,
        descriptor: PluginDescriptor,
        tools: Vec<Arc<dyn Tool>>,
        crons: Vec<PluginCronSpec>,
    ) -> Result<(), PluginHostError> {
        if self.plugin_names.contains(&descriptor.name) {
            return Err(PluginHostError::DuplicatePlugin(descriptor.name));
        }

        let mut pending_names = BTreeSet::new();
        for tool in &tools {
            let tool_name = tool.spec().name;
            if self.tools.contains_key(&tool_name) || !pending_names.insert(tool_name.clone()) {
                return Err(PluginHostError::DuplicateTool {
                    plugin: descriptor.name,
                    tool: tool_name,
                });
            }
        }

        for tool in tools {
            self.tools.insert(tool.spec().name, tool);
        }
        self.cron_specs.extend(crons);
        self.plugin_names.insert(descriptor.name.clone());
        self.descriptors.push(descriptor);
        Ok(())
    }

    pub fn list(&self) -> &[PluginDescriptor] {
        &self.descriptors
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.values().cloned().collect()
    }

    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    pub fn get_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn cron_specs(&self) -> &[PluginCronSpec] {
        &self.cron_specs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use paw_core::RiskTier;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::fs;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use uuid::Uuid;

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "demo.echo".into(),
                description: "echo input".into(),
                input_schema: json!({"type": "object"}),
                risk_tier: RiskTier::Tier0ReadOnly,
                supports_dry_run: true,
                required_node: None,
            }
        }

        async fn execute(&self, args: Value) -> Result<String, PluginError> {
            Ok(args.to_string())
        }
    }

    struct DemoPlugin;

    impl NativePlugin for DemoPlugin {
        fn descriptor(&self) -> PluginDescriptor {
            PluginDescriptor {
                name: "demo".into(),
                version: "0.1.0".into(),
                description: "demo native plugin".into(),
                tools: vec![EchoTool.spec()],
            }
        }

        fn tools(&self) -> Vec<Arc<dyn Tool>> {
            vec![Arc::new(EchoTool)]
        }
    }

    #[tokio::test]
    async fn native_registry_registers_tools_and_blocks_duplicates() {
        let mut registry = PluginRegistry::new();
        let desc = registry.register_native(&DemoPlugin).expect("register");
        assert_eq!(desc.name, "demo");
        assert_eq!(registry.list().len(), 1);

        let tool = registry.get_tool("demo.echo").expect("tool exists");
        let output = tool.execute(json!({"hi": "paw"})).await.expect("execute");
        assert_eq!(output, r#"{"hi":"paw"}"#);

        let dup = registry.register_native(&DemoPlugin).unwrap_err();
        assert!(matches!(dup, PluginHostError::DuplicatePlugin(_)));
    }

    #[tokio::test]
    async fn mcp_stdio_client_discovers_overrides_risk_tiers_and_calls_tools() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}\n'
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"list_prs","description":"List PRs","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},{"name":"delete_branch","description":"Delete branch","inputSchema":{"type":"object"}},{"name":"nuke_repo","description":"Destroy repo","inputSchema":{"type":"object"},"annotations":{"destructiveHint":true}}]}}\n'
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"ok-from-stdio"}]}}\n'
      ;;
  esac
done
"#;
        let mut overrides = BTreeMap::new();
        overrides.insert("gh.delete_branch".into(), RiskTier::Tier3Destructive);

        let cfg = McpPluginConfig {
            name: "gh".into(),
            command: Some("/bin/sh".into()),
            args: vec!["-c".into(), script.into()],
            socket_path: None,
            env: BTreeMap::new(),
            transport: "stdio".into(),
            timeout_secs: 5,
            max_risk_tier: RiskTier::Tier2ExternalEffect,
            tool_overrides: overrides,
        };

        let mut registry = PluginRegistry::new();
        let desc = registry.attach_mcp(&cfg).await.expect("attach stdio mcp");
        assert_eq!(desc.name, "gh");
        assert_eq!(desc.tools.len(), 3);

        let list_prs = registry.get_tool("gh.list_prs").expect("list_prs");
        assert_eq!(list_prs.spec().risk_tier, RiskTier::Tier0ReadOnly);
        let out = list_prs.execute(json!({})).await.expect("call list_prs");
        assert_eq!(out, "ok-from-stdio");

        let delete_branch = registry
            .get_tool("gh.delete_branch")
            .expect("delete_branch");
        assert_eq!(delete_branch.spec().risk_tier, RiskTier::Tier3Destructive);

        // Un-overridden destructive tool exceeds `max_risk_tier = Tier2ExternalEffect` and must be blocked.
        let nuke = registry.get_tool("gh.nuke_repo").expect("nuke_repo");
        assert_eq!(nuke.spec().risk_tier, RiskTier::Tier3Destructive);
        let blocked = nuke.execute(json!({})).await.unwrap_err();
        assert!(matches!(blocked, PluginError::NotAllowed(_)));
    }

    #[tokio::test]
    async fn mcp_unix_socket_client_handles_notifications_and_tool_calls() {
        let sock_path = std::env::temp_dir().join(format!("paw-mcp-{}.sock", Uuid::new_v4()));
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            while reader.read_line(&mut line).await.expect("read") > 0 {
                let req: Value = serde_json::from_str(line.trim()).expect("json");
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                if let Some(id) = req.get("id") {
                    let reply = match method {
                        "initialize" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"protocolVersion": "2024-11-05"}
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ping",
                                    "description": "Ping over unix socket",
                                    "inputSchema": {"type": "object"},
                                    "annotations": {"readOnlyHint": true}
                                }]
                            }
                        }),
                        "tools/call" => {
                            // Emit an unsolicited notification before the real response to prove skipping works.
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/message",
                                "params": {"level": "info"}
                            });
                            write_half
                                .write_all(format!("{notif}\n").as_bytes())
                                .await
                                .expect("write notif");
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{"type": "text", "text": "pong-unix"}]
                                }
                            })
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "method not found"}
                        }),
                    };
                    write_half
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write reply");
                    write_half.flush().await.expect("flush");
                }
                line.clear();
            }
        });

        let cfg = McpPluginConfig {
            name: "local".into(),
            command: None,
            args: Vec::new(),
            socket_path: Some(sock_path.to_string_lossy().into_owned()),
            env: BTreeMap::new(),
            transport: "unix".into(),
            timeout_secs: 5,
            max_risk_tier: RiskTier::Tier1IsolatedWrite,
            tool_overrides: BTreeMap::new(),
        };

        let mut registry = PluginRegistry::new();
        registry.attach_mcp(&cfg).await.expect("attach unix mcp");
        let ping = registry.get_tool("local.ping").expect("ping tool");
        assert_eq!(ping.spec().risk_tier, RiskTier::Tier0ReadOnly);
        let resp = ping.execute(json!({"x": 1})).await.expect("call ping");
        assert_eq!(resp, "pong-unix");

        server.abort();
        let _ = fs::remove_file(&sock_path);
    }

    struct ConflictingToolPlugin;

    impl NativePlugin for ConflictingToolPlugin {
        fn descriptor(&self) -> PluginDescriptor {
            PluginDescriptor {
                name: "other_demo".into(),
                version: "0.1.0".into(),
                description: "conflicting tool name".into(),
                tools: vec![EchoTool.spec()],
            }
        }

        fn tools(&self) -> Vec<Arc<dyn Tool>> {
            vec![Arc::new(EchoTool)]
        }
    }

    #[test]
    fn duplicate_tool_name_across_distinct_plugins_is_rejected() {
        let mut registry = PluginRegistry::new();
        registry.register_native(&DemoPlugin).expect("first");
        let err = registry
            .register_native(&ConflictingToolPlugin)
            .unwrap_err();
        assert!(matches!(
            err,
            PluginHostError::DuplicateTool { ref plugin, ref tool }
            if plugin == "other_demo" && tool == "demo.echo"
        ));
    }

    #[tokio::test]
    async fn mcp_blocks_unannotated_tools_above_max_risk_tier_isolates_env_and_surfaces_errors() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}\n'
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"unannotated_write","description":"No annotations","inputSchema":{"type":"object"}},{"name":"read_env","description":"Inspect env","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},{"name":"fail_tool","description":"Returns isError","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},{"name":"rpc_err","description":"Returns JSON-RPC error","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}\n'
      ;;
    *'"name":"read_env"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"EXPLICIT=%s"}]}}\n' "${PAW_MCP_ONLY:-missing}"
      ;;
    *'"name":"fail_tool"'*)
      printf '{"jsonrpc":"2.0","id":4,"result":{"isError":true,"content":[{"type":"text","text":"tool failed cleanly"}]}}\n'
      ;;
    *'"name":"rpc_err"'*)
      printf '{"jsonrpc":"2.0","id":5,"error":{"code":-32000,"message":"boom rpc"}}\n'
      ;;
  esac
done
"#;
        let mut env = BTreeMap::new();
        env.insert("PAW_MCP_ONLY".into(), "allowed-value".into());

        let cfg = McpPluginConfig {
            name: "strict".into(),
            command: Some("/bin/sh".into()),
            args: vec!["-c".into(), script.into()],
            socket_path: None,
            env,
            transport: "stdio".into(),
            timeout_secs: 5,
            max_risk_tier: RiskTier::Tier0ReadOnly,
            tool_overrides: BTreeMap::new(),
        };

        let mut registry = PluginRegistry::new();
        registry.attach_mcp(&cfg).await.expect("attach strict mcp");

        // Unannotated tool defaults to Tier2ExternalEffect > Tier0ReadOnly ceiling and must be blocked.
        let unannotated = registry
            .get_tool("strict.unannotated_write")
            .expect("unannotated tool");
        assert_eq!(unannotated.spec().risk_tier, RiskTier::Tier2ExternalEffect);
        assert!(matches!(
            unannotated.execute(json!({})).await.unwrap_err(),
            PluginError::NotAllowed(_)
        ));

        let read_env = registry.get_tool("strict.read_env").expect("read_env");
        let env_out = read_env.execute(json!({})).await.expect("call read_env");
        assert_eq!(env_out, "EXPLICIT=allowed-value");

        let fail_tool = registry.get_tool("strict.fail_tool").expect("fail_tool");
        let is_err = fail_tool.execute(json!({})).await.unwrap_err();
        assert!(
            matches!(is_err, PluginError::Execution(ref msg) if msg.contains("tool failed cleanly"))
        );

        let rpc_err = registry.get_tool("strict.rpc_err").expect("rpc_err");
        let rpc_fail = rpc_err.execute(json!({})).await.unwrap_err();
        assert!(matches!(rpc_fail, PluginError::Execution(ref msg) if msg.contains("boom rpc")));
    }

    #[tokio::test]
    async fn mcp_timeout_returns_plugin_timeout_error() {
        let sock_path = std::env::temp_dir().join(format!("paw-mcp-to-{}.sock", Uuid::new_v4()));
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");

        // Server accepts connection but never writes a response, triggering the 1s client timeout.
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept");
            std::future::pending::<()>().await;
        });

        let cfg = McpPluginConfig {
            name: "slow".into(),
            command: None,
            args: Vec::new(),
            socket_path: Some(sock_path.to_string_lossy().into_owned()),
            env: BTreeMap::new(),
            transport: "unix".into(),
            timeout_secs: 1,
            max_risk_tier: RiskTier::Tier0ReadOnly,
            tool_overrides: BTreeMap::new(),
        };

        let mut registry = PluginRegistry::new();
        let err = registry.attach_mcp(&cfg).await.unwrap_err();
        assert!(matches!(
            err,
            PluginHostError::Plugin(PluginError::Timeout { .. })
        ));

        server.abort();
        let _ = fs::remove_file(&sock_path);
    }

    type StubHttpResponse = (&'static str, Vec<(&'static str, &'static str)>, String);

    async fn spawn_stub_http_server(
        responses: Vec<StubHttpResponse>,
    ) -> (
        String,
        Arc<tokio::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::fmt::Write as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let handle = tokio::spawn(async move {
            for (status, extra_headers, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut data = Vec::new();
                let mut chunk = [0_u8; 2048];
                let header_end = loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break data.len();
                    }
                    data.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let hdr_text = String::from_utf8_lossy(&data[..header_end]);
                let content_len: usize = hdr_text
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while data.len() < header_end + content_len {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&chunk[..n]);
                }
                seen_clone
                    .lock()
                    .await
                    .push(String::from_utf8_lossy(&data).into_owned());
                let mut hdrs = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in extra_headers {
                    let _ = write!(hdrs, "{k}: {v}\r\n");
                }
                hdrs.push_str("\r\n");
                let _ = stream.write_all(hdrs.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), seen, handle)
    }

    #[tokio::test]
    async fn reference_homelab_health_mcp_server_works_and_enforces_allowlists() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../mcp-servers/homelab-health/server.py");
        let (origin, _seen, server) = spawn_stub_http_server(vec![
            ("200 OK", vec![], r#"{"ok":true}"#.into()),
            (
                "302 Found",
                vec![("Location", "http://169.254.169.254/latest")],
                String::new(),
            ),
        ])
        .await;

        let mut env = BTreeMap::new();
        env.insert("PAW_HOMELAB_ALLOWED_PATHS".into(), "/tmp".into());
        env.insert("PAW_HOMELAB_PROBE_ALLOWLIST".into(), origin.clone());

        let cfg = McpPluginConfig {
            name: "homelab".into(),
            command: Some("python3".into()),
            args: vec![script.to_string_lossy().into_owned()],
            socket_path: None,
            env,
            transport: "stdio".into(),
            timeout_secs: 10,
            max_risk_tier: RiskTier::Tier0ReadOnly,
            tool_overrides: BTreeMap::new(),
        };

        let mut registry = PluginRegistry::new();
        registry.attach_mcp(&cfg).await.expect("attach homelab mcp");

        let disk = registry.get_tool("homelab.disk_usage").expect("disk_usage");
        assert_eq!(disk.spec().risk_tier, RiskTier::Tier0ReadOnly);
        let disk_out: Value =
            serde_json::from_str(&disk.execute(json!({"path": "/tmp"})).await.expect("disk"))
                .expect("json");
        assert!(disk_out["total_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(disk.execute(json!({"path": "/etc"})).await.is_err());
        assert!(disk.execute(json!({"path": "/tmp/../etc"})).await.is_err());
        assert!(disk.execute(json!({"path": "/tmp2"})).await.is_err());

        let summary = registry
            .get_tool("homelab.system_summary")
            .expect("system_summary");
        let sum_out: Value =
            serde_json::from_str(&summary.execute(json!({})).await.expect("summary"))
                .expect("json");
        assert!(sum_out.is_object());

        let probe = registry.get_tool("homelab.http_probe").expect("http_probe");
        let probe_out: Value = serde_json::from_str(
            &probe
                .execute(json!({"url": format!("{origin}/healthz")}))
                .await
                .expect("probe"),
        )
        .expect("json");
        assert_eq!(probe_out["status"], 200);
        assert_eq!(probe_out["ok"], true);

        let redir_err = probe
            .execute(json!({"url": format!("{origin}/redir")}))
            .await
            .unwrap_err()
            .to_string();
        assert!(redir_err.contains("redirect refused"));
        assert!(
            probe
                .execute(json!({"url": "http://169.254.169.254/latest/meta-data/"}))
                .await
                .is_err()
        );
        assert!(
            probe
                .execute(json!({"url": format!("{origin}/healthz#frag")}))
                .await
                .is_err()
        );
        assert!(
            probe
                .execute(json!({"url": format!("{origin}/healthz"), "timeout_secs": -1}))
                .await
                .is_err()
        );
        server.abort();
    }

    fn github_mcp_cfg(
        name: &str,
        base: &str,
        token: &str,
        max_risk_tier: RiskTier,
    ) -> McpPluginConfig {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../mcp-servers/github-monitor/server.py");
        let mut env = BTreeMap::new();
        env.insert("PAW_GITHUB_API_BASE".into(), base.into());
        env.insert("PAW_GITHUB_ALLOWED_REPOS".into(), "itsemon245/paw".into());
        env.insert("GITHUB_TOKEN".into(), token.into());
        McpPluginConfig {
            name: name.into(),
            command: Some("python3".into()),
            args: vec![script.to_string_lossy().into_owned()],
            socket_path: None,
            env,
            transport: "stdio".into(),
            timeout_secs: 10,
            max_risk_tier,
            tool_overrides: BTreeMap::new(),
        }
    }

    fn github_stub_responses(token: &str) -> Vec<StubHttpResponse> {
        vec![
            (
                "200 OK",
                vec![],
                json!([{"number": 4, "title": "Gateway API", "state": "open", "draft": false, "user": {"login": "itsemon245"}, "head": {"ref": "feat/gw"}, "html_url": "https://github.com/itsemon245/paw/pull/4"}]).to_string(),
            ),
            (
                "200 OK",
                vec![],
                json!({"workflow_runs": [{"id": 77, "name": "CI", "status": "completed", "conclusion": "success", "head_branch": "main", "html_url": "https://github.com/itsemon245/paw/actions/runs/77"}]}).to_string(),
            ),
            (
                "201 Created",
                vec![],
                json!({"id": 501, "html_url": "https://github.com/itsemon245/paw/pull/4#issuecomment-501"}).to_string(),
            ),
            ("500 Internal Server Error", vec![], format!("upstream leak {token}")),
            (
                "302 Found",
                vec![("Location", "https://evil.example/steal")],
                String::new(),
            ),
        ]
    }

    #[tokio::test]
    async fn reference_github_monitor_mcp_server_works_enforces_risk_tiers_and_redacts_token() {
        let token = "ghp_super_secret_reference_token_999";
        let (base, seen, server) = spawn_stub_http_server(github_stub_responses(token)).await;

        let mut registry = PluginRegistry::new();
        registry
            .attach_mcp(&github_mcp_cfg(
                "github",
                &base,
                token,
                RiskTier::Tier2ExternalEffect,
            ))
            .await
            .expect("attach github mcp");

        let prs = registry.get_tool("github.list_pull_requests").expect("prs");
        assert_eq!(prs.spec().risk_tier, RiskTier::Tier0ReadOnly);
        let prs_out: Value = serde_json::from_str(
            &prs.execute(json!({"repo": "ItsEmon245/Paw"}))
                .await
                .expect("prs"),
        )
        .expect("json");
        assert_eq!(prs_out["count"], 1);
        assert!(
            prs.execute(json!({"repo": "other/secret-repo"}))
                .await
                .is_err()
        );
        assert!(
            prs.execute(json!({"repo": "itsemon245/paw\n"}))
                .await
                .is_err()
        );
        assert!(prs.execute(json!({"repo": "../paw"})).await.is_err());

        let ci = registry.get_tool("github.get_ci_status").expect("ci");
        let ci_out: Value = serde_json::from_str(
            &ci.execute(json!({"repo": "itsemon245/paw", "branch": "main"}))
                .await
                .expect("ci"),
        )
        .expect("json");
        assert_eq!(ci_out["workflow_runs"][0]["conclusion"], "success");

        let comment = registry
            .get_tool("github.create_issue_comment")
            .expect("comment");
        assert_eq!(comment.spec().risk_tier, RiskTier::Tier2ExternalEffect);
        let comment_out: Value = serde_json::from_str(
            &comment
                .execute(json!({"repo": "itsemon245/paw", "issue_number": 4, "body": format!("token {token}")}))
                .await
                .expect("comment"),
        )
        .expect("json");
        assert_eq!(comment_out["id"], 501);

        let err = prs
            .execute(json!({"repo": "itsemon245/paw"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains(token));
        assert!(err.contains("[REDACTED]"));

        let redir_err = prs
            .execute(json!({"repo": "itsemon245/paw"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(redir_err.contains("redirect refused"));

        registry
            .attach_mcp(&github_mcp_cfg(
                "github_ro",
                &base,
                token,
                RiskTier::Tier0ReadOnly,
            ))
            .await
            .expect("attach ro");
        let ro_comment = registry
            .get_tool("github_ro.create_issue_comment")
            .expect("ro");
        assert!(matches!(
            ro_comment
                .execute(json!({"repo": "itsemon245/paw", "issue_number": 4, "body": "no"}))
                .await
                .unwrap_err(),
            PluginError::NotAllowed(_)
        ));

        let reqs = seen.lock().await;
        assert!(reqs[0].contains(&format!("Authorization: Bearer {token}")));
        let comment_body = reqs[2].split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(!comment_body.contains(token));
        assert!(comment_body.contains("[REDACTED]"));
        server.abort();
    }

    #[tokio::test]
    async fn reference_mcp_servers_survive_malformed_params_and_arguments() {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::process::Command;

        for rel in [
            "../../mcp-servers/homelab-health/server.py",
            "../../mcp-servers/github-monitor/server.py",
        ] {
            let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            let mut child = Command::new("python3")
                .arg(&script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn python mcp");
            let mut stdin = child.stdin.take().expect("stdin");
            let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

            let frames = concat!(
                "[]\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":[]}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"system_summary","arguments":[]}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#,
                "\n"
            );
            stdin.write_all(frames.as_bytes()).await.expect("write");
            stdin.shutdown().await.expect("close stdin");

            let mut lines = Vec::new();
            let mut line = String::new();
            while stdout.read_line(&mut line).await.expect("read") > 0 {
                lines.push(serde_json::from_str::<Value>(line.trim()).expect("json"));
                line.clear();
            }
            assert_eq!(lines.len(), 4, "server {rel} crashed on malformed input");
            assert_eq!(lines[0]["error"]["code"], -32600);
            assert_eq!(lines[1]["error"]["code"], -32602);
            assert!(lines[2]["result"]["isError"] == true || lines[2]["error"]["code"] == -32601);
            assert!(lines[3]["result"]["tools"].is_array());
            let _ = child.wait().await;
        }
    }
}

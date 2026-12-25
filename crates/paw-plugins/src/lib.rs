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
}

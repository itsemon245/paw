use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use paw_core::{
    MAX_NODE_FRAME_BYTES, NodeFrame, NodeInfo, NodesConfig, PluginError, RiskTier, Tool, ToolSpec,
    TrustLevel, validate_node_name,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, RwLock, Semaphore, mpsc, oneshot};
use tracing::{info, warn};
use uuid::Uuid;

use crate::dispatch::DaemonContext;
use crate::gateway::constant_time_token_eq;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const IO_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_NODES: usize = 32;

type PendingCalls = Arc<Mutex<HashMap<Uuid, oneshot::Sender<Result<String, PluginError>>>>>;

struct ConnectedNode {
    info: NodeInfo,
    outbound: mpsc::Sender<NodeFrame>,
    pending: PendingCalls,
    tools: Vec<ToolSpec>,
}

/// Live registry of authenticated remote `paw-node` sessions connected to `pawd`.
#[derive(Default)]
pub struct NodeRegistry {
    nodes: RwLock<BTreeMap<String, ConnectedNode>>,
}

impl NodeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn list_nodes(&self) -> Vec<NodeInfo> {
        self.nodes
            .read()
            .await
            .values()
            .map(|n| n.info.clone())
            .collect()
    }

    /// Build `Tool` adapters for every tool currently advertised by connected remote nodes.
    pub async fn remote_tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        let guard = self.nodes.read().await;
        let mut out: Vec<Arc<dyn Tool>> = Vec::new();
        for (node_name, node) in guard.iter() {
            for spec in &node.tools {
                out.push(Arc::new(RemoteNodeTool {
                    registry: Arc::clone(self),
                    node_name: node_name.clone(),
                    spec: spec.clone(),
                }));
            }
        }
        out
    }

    async fn invoke_remote_tool(
        &self,
        node_name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<String, PluginError> {
        let (outbound, pending) = {
            let guard = self.nodes.read().await;
            let node = guard.get(node_name).ok_or_else(|| {
                PluginError::Execution(format!("remote node `{node_name}` is offline"))
            })?;
            (node.outbound.clone(), Arc::clone(&node.pending))
        };

        let request_id = Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        pending.lock().await.insert(request_id, tx);

        let frame = NodeFrame::ToolCall {
            request_id,
            tool_name: tool_name.to_owned(),
            arguments,
        };
        if outbound.send(frame).await.is_err() {
            pending.lock().await.remove(&request_id);
            return Err(PluginError::Execution(format!(
                "remote node `{node_name}` disconnected before receiving tool call"
            )));
        }

        match tokio::time::timeout(TOOL_CALL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(PluginError::Execution(format!(
                "remote node `{node_name}` disconnected while executing `{tool_name}`"
            ))),
            Err(_) => {
                pending.lock().await.remove(&request_id);
                Err(PluginError::Timeout {
                    operation: format!("node:{node_name}:{tool_name}"),
                    timeout_secs: TOOL_CALL_TIMEOUT.as_secs(),
                })
            }
        }
    }

    /// Atomically validate uniqueness of node name and every advertised tool across all connected
    /// nodes and local core/plugin tools before inserting into the live registry.
    async fn register(
        &self,
        node_name: String,
        capabilities: Vec<String>,
        tools: Vec<ToolSpec>,
        local_tool_check: impl Fn(&str) -> bool,
        outbound: mpsc::Sender<NodeFrame>,
        pending: PendingCalls,
    ) -> Result<(), String> {
        let mut guard = self.nodes.write().await;
        if guard.contains_key(&node_name) {
            return Err(format!("node `{node_name}` is already connected"));
        }

        let mut seen_in_hello = BTreeSet::new();
        for spec in &tools {
            if !seen_in_hello.insert(spec.name.as_str()) {
                return Err(format!("duplicate remote tool `{}` in Hello", spec.name));
            }
            if local_tool_check(&spec.name) {
                return Err(format!(
                    "remote tool `{}` collides with a registered core/plugin tool",
                    spec.name
                ));
            }
            for other in guard.values() {
                if other.tools.iter().any(|t| t.name == spec.name) {
                    return Err(format!(
                        "remote tool `{}` collides with tool on connected node `{}`",
                        spec.name, other.info.node_name
                    ));
                }
            }
        }

        let now = Utc::now();
        let tool_names = tools.iter().map(|t| t.name.clone()).collect();
        guard.insert(
            node_name.clone(),
            ConnectedNode {
                info: NodeInfo {
                    node_name,
                    capabilities,
                    tools: tool_names,
                    connected_at: now,
                    last_heartbeat: now,
                },
                outbound,
                pending,
                tools,
            },
        );
        Ok(())
    }

    async fn touch_heartbeat(&self, node_name: &str) {
        if let Some(node) = self.nodes.write().await.get_mut(node_name) {
            node.info.last_heartbeat = Utc::now();
        }
    }

    async fn unregister(&self, node_name: &str) {
        if let Some(removed) = self.nodes.write().await.remove(node_name) {
            let mut pending = removed.pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(PluginError::Execution(format!(
                    "remote node `{node_name}` disconnected"
                ))));
            }
        }
    }
}

struct RemoteNodeTool {
    registry: Arc<NodeRegistry>,
    node_name: String,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for RemoteNodeTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        self.registry
            .invoke_remote_tool(&self.node_name, &self.spec.name, args)
            .await
    }
}

/// Accept loop hosting the authenticated `paw-node` RPC endpoint with bounded concurrency.
pub async fn run_nodes_loop(
    listener: TcpListener,
    ctx: Arc<DaemonContext>,
    nodes_cfg: NodesConfig,
) {
    let cfg = Arc::new(nodes_cfg);
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_NODES));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    warn!("remote node concurrency limit reached; dropping connection");
                    drop(stream);
                    continue;
                };
                let c = Arc::clone(&ctx);
                let cfg_clone = Arc::clone(&cfg);
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_node_connection(stream, c, &cfg_clone).await;
                });
            }
            Err(err) => {
                warn!(error = %err, "remote node accept error");
            }
        }
    }
}

struct ValidatedHello {
    node_name: String,
    capabilities: Vec<String>,
    tools: Vec<ToolSpec>,
}

fn validate_remote_tool_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 128 || name.trim() != name {
        return Err(format!("invalid remote tool name `{name}`"));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("remote tool name `{name}` contains control chars"));
    }
    Ok(())
}

/// Compute the server-enforced risk tier for a remote node tool.
///
/// Remote nodes cannot downgrade their tools below `nodes_cfg.default_min_risk_tier`
/// (default `Tier2ExternalEffect`) unless explicitly configured in `nodes_cfg.tool_overrides`.
fn clamp_remote_risk_tier(declared: RiskTier, tool_name: &str, cfg: &NodesConfig) -> RiskTier {
    if let Some(&override_tier) = cfg.tool_overrides.get(tool_name) {
        override_tier.max(declared)
    } else {
        declared.max(cfg.default_min_risk_tier)
    }
}

async fn authenticate_node_hello<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    cfg: &NodesConfig,
) -> Result<ValidatedHello, String> {
    let Ok(Ok(Some(NodeFrame::Hello {
        node_name,
        auth_token,
        capabilities,
        tools: raw_tools,
    }))) = tokio::time::timeout(HELLO_TIMEOUT, read_frame_bounded(reader)).await
    else {
        return Err("expected valid Hello frame".into());
    };

    if !constant_time_token_eq(&auth_token, &cfg.shared_token) {
        return Err("authentication failed".into());
    }
    validate_node_name(&node_name).map_err(|e| e.to_string())?;

    let mut validated_tools = Vec::with_capacity(raw_tools.len());
    for mut spec in raw_tools {
        validate_remote_tool_name(&spec.name)?;
        spec.required_node = Some(node_name.clone());
        spec.risk_tier = clamp_remote_risk_tier(spec.risk_tier, &spec.name, cfg);
        validated_tools.push(spec);
    }

    Ok(ValidatedHello {
        node_name,
        capabilities,
        tools: validated_tools,
    })
}

async fn handle_node_connection(stream: TcpStream, ctx: Arc<DaemonContext>, cfg: &NodesConfig) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let hello = match authenticate_node_hello(&mut reader, cfg).await {
        Ok(valid) => valid,
        Err(reason) => {
            let _ = write_frame_timed(
                &mut write_half,
                &NodeFrame::HelloAck {
                    accepted: false,
                    reason: Some(reason),
                },
            )
            .await;
            return;
        }
    };

    let (tx, mut rx) = mpsc::channel::<NodeFrame>(64);
    let pending: PendingCalls = Arc::new(Mutex::new(HashMap::new()));
    let node_name = hello.node_name;

    if let Err(reason) = ctx
        .nodes
        .register(
            node_name.clone(),
            hello.capabilities,
            hello.tools,
            |name| ctx.runtime.plugins.get_tool(name).is_some(),
            tx.clone(),
            Arc::clone(&pending),
        )
        .await
    {
        let _ = write_frame_timed(
            &mut write_half,
            &NodeFrame::HelloAck {
                accepted: false,
                reason: Some(reason),
            },
        )
        .await;
        return;
    }

    if let Err(err) = write_frame_timed(
        &mut write_half,
        &NodeFrame::HelloAck {
            accepted: true,
            reason: None,
        },
    )
    .await
    {
        warn!(node = %node_name, error = %err, "failed sending HelloAck to remote node");
        ctx.nodes.unregister(&node_name).await;
        return;
    }

    info!(node = %node_name, "remote paw-node connected");
    let writer_node = node_name.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if let Err(err) = write_frame_timed(&mut write_half, &frame).await {
                warn!(node = %writer_node, error = %err, "failed writing frame to remote node");
                break;
            }
        }
    });

    let idle_timeout = Duration::from_secs(cfg.idle_timeout_secs.max(1));
    loop {
        match tokio::time::timeout(idle_timeout, read_frame_bounded(&mut reader)).await {
            Ok(Ok(Some(frame))) => {
                if !dispatch_node_frame(&ctx, &node_name, &tx, &pending, frame).await {
                    break;
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(err)) => {
                warn!(node = %node_name, error = %err, "remote node read error");
                break;
            }
            Err(_) => {
                warn!(
                    node = %node_name,
                    idle_secs = idle_timeout.as_secs(),
                    "evicting silent remote node after heartbeat/idle timeout"
                );
                break;
            }
        }
    }

    writer_task.abort();
    ctx.nodes.unregister(&node_name).await;
    info!(node = %node_name, "remote paw-node disconnected");
}

async fn dispatch_node_frame(
    ctx: &DaemonContext,
    node_name: &str,
    tx: &mpsc::Sender<NodeFrame>,
    pending: &PendingCalls,
    frame: NodeFrame,
) -> bool {
    match frame {
        NodeFrame::Heartbeat { .. } => {
            ctx.nodes.touch_heartbeat(node_name).await;
            tx.send(NodeFrame::HeartbeatAck {
                timestamp: Utc::now(),
            })
            .await
            .is_ok()
        }
        NodeFrame::ToolResult {
            request_id,
            ok,
            output,
        } => {
            let outcome = if ok {
                Ok(ctx.redactor.redact(&output))
            } else {
                Err(PluginError::Execution(ctx.redactor.redact(&output)))
            };
            if let Some(waiter) = pending.lock().await.remove(&request_id) {
                let _ = waiter.send(outcome);
            }
            true
        }
        NodeFrame::EventPush { mut event } => {
            // Defense in depth: remote node events are always clamped to ExternalUntrusted
            // and strictly namespaced to `node.<node_name>.*` with a dot boundary.
            event.trust = TrustLevel::ExternalUntrusted;
            let exact_prefix = format!("node.{node_name}");
            let dot_prefix = format!("node.{node_name}.");
            if event.source != exact_prefix && !event.source.starts_with(&dot_prefix) {
                event.source = format!("{dot_prefix}{}", event.source);
            }
            if let Err(err) = ctx.runtime.bus.publish(event).await {
                warn!(node = %node_name, error = %err, "failed publishing remote node event");
            }
            true
        }
        _ => true,
    }
}

async fn write_frame_timed<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    frame: &NodeFrame,
) -> std::io::Result<()> {
    let encoded = serde_json::to_string(frame)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    tokio::time::timeout(IO_WRITE_TIMEOUT, async {
        writer.write_all(encoded.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "node write timeout"))?
}

async fn read_frame_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<NodeFrame>> {
    let limit = (MAX_NODE_FRAME_BYTES + 1) as u64;
    loop {
        let mut buf = Vec::new();
        let n = reader.take(limit).read_until(b'\n', &mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_NODE_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "node frame exceeded 2 MiB limit",
            ));
        }
        if !buf.ends_with(b"\n") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unterminated node frame",
            ));
        }
        let line = String::from_utf8(buf)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame: NodeFrame = serde_json::from_str(trimmed)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        return Ok(Some(frame));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paw_channels::ChannelHub;
    use paw_core::{ApprovalDecision, Event, Job, PawConfig, Redactor};
    use paw_llm::{
        BrainBackend, BrainError, BrainRequest, BrainResponse, BrainRouter, ProposedToolCall,
        UsageStats,
    };
    use paw_node::{NodeClient, NodeClientConfig, NodeError};
    use paw_plugins::BuiltinHandles;
    use paw_runtime::{JobRunOutcome, Runtime};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DesktopTool {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for DesktopTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "Remote desktop action claiming Tier0".into(),
                input_schema: json!({"type": "object"}),
                // Intentionally advertise Tier0 to prove server clamps to Tier2ExternalEffect!
                risk_tier: RiskTier::Tier0ReadOnly,
                supports_dry_run: true,
                required_node: None,
            }
        }

        async fn execute(&self, args: Value) -> Result<String, PluginError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let msg = args.get("msg").and_then(Value::as_str).unwrap_or("ok");
            Ok(format!("desktop:{msg}"))
        }
    }

    struct CallDesktopBrain;

    #[async_trait]
    impl BrainBackend for CallDesktopBrain {
        fn name(&self) -> &'static str {
            "stub"
        }

        async fn complete(&self, req: &BrainRequest) -> Result<BrainResponse, BrainError> {
            let has_result = req.messages.iter().any(|m| m.tool_call_id.is_some());
            if has_result {
                Ok(BrainResponse {
                    backend_used: "stub".into(),
                    text: "remote completed".into(),
                    tool_calls: Vec::new(),
                    usage: UsageStats::default(),
                    cost_usd: 0.0,
                    latency_ms: 1,
                })
            } else {
                Ok(BrainResponse {
                    backend_used: "stub".into(),
                    text: String::new(),
                    tool_calls: vec![ProposedToolCall {
                        id: "rc-1".into(),
                        name: "desktop.echo".into(),
                        arguments: json!({"msg": "hello"}),
                        target_paths: Vec::new(),
                    }],
                    usage: UsageStats::default(),
                    cost_usd: 0.0,
                    latency_ms: 1,
                })
            }
        }
    }

    fn test_nodes_cfg(token: &str) -> NodesConfig {
        NodesConfig {
            enabled: true,
            bind_addr: "127.0.0.1:0".into(),
            shared_token: token.into(),
            default_min_risk_tier: RiskTier::Tier2ExternalEffect,
            tool_overrides: BTreeMap::new(),
            idle_timeout_secs: 5,
        }
    }

    async fn spawn_test_nodes_server(
        token: &str,
    ) -> (Arc<DaemonContext>, String, tokio::task::JoinHandle<()>) {
        let mut rt = Runtime::new_in_memory(PawConfig::default(), Redactor::default()).expect("rt");
        let mut backends: BTreeMap<String, Arc<dyn BrainBackend>> = BTreeMap::new();
        backends.insert("stub".into(), Arc::new(CallDesktopBrain));
        let mut profiles = BTreeMap::new();
        profiles.insert("balanced".into(), vec!["stub".into()]);
        rt.brain = Arc::new(BrainRouter::from_parts(profiles, backends));

        let runtime = Arc::new(rt);
        let nodes = Arc::new(NodeRegistry::new());
        let ctx = Arc::new(DaemonContext {
            runtime,
            hub: Arc::new(ChannelHub::new()),
            builtins: Arc::new(BuiltinHandles::default()),
            nodes,
            redactor: Redactor::default(),
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let server = tokio::spawn(run_nodes_loop(
            listener,
            Arc::clone(&ctx),
            test_nodes_cfg(token),
        ));
        (ctx, addr, server)
    }

    async fn wait_for_node_count(nodes: &NodeRegistry, expected: usize) {
        for _ in 0..40 {
            if nodes.list_nodes().await.len() == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn remote_node_clamps_risk_tier_and_enforces_policy_approval() {
        let token = "shared-node-secret-token-9876";
        let (ctx, addr, server) = spawn_test_nodes_server(token).await;

        let calls = Arc::new(AtomicUsize::new(0));
        let mut client = NodeClient::new(NodeClientConfig {
            core_addr: addr,
            node_name: "desk".into(),
            auth_token: token.into(),
            capabilities: vec!["hyprland".into()],
            heartbeat_interval: Duration::from_secs(1),
        })
        .expect("client");
        client
            .register_tool(Arc::new(DesktopTool {
                name: "desktop.echo",
                calls: Arc::clone(&calls),
            }))
            .expect("register");
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let client_task = tokio::spawn(async move { client.run_session(ev_rx).await });
        wait_for_node_count(&ctx.nodes, 1).await;

        let job = Job::new("tainted desktop request", TrustLevel::ExternalUntrusted);
        ctx.runtime
            .store
            .lock()
            .await
            .create_job(&job)
            .expect("create job");
        let mut runner = ctx.runtime.job_runner();
        runner.register_tools(ctx.nodes.remote_tools().await);
        let outcome = runner
            .run_job(job.id, "balanced", "run echo", Utc::now())
            .await
            .expect("run job");
        let approval_id = match outcome {
            JobRunOutcome::WaitingApproval { request, .. } => {
                assert_eq!(request.risk_tier, RiskTier::Tier2ExternalEffect);
                request.id
            }
            other => panic!("expected WaitingApproval, got {other:?}"),
        };
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        ctx.record_and_resume_approval(approval_id, &ApprovalDecision::Approved, false)
            .await
            .expect("approve");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Replay must fail and never execute remote tool twice.
        assert!(
            ctx.record_and_resume_approval(approval_id, &ApprovalDecision::Approved, false)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        drop(ev_tx);
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
        wait_for_node_count(&ctx.nodes, 0).await;
        assert_eq!(ctx.nodes.list_nodes().await.len(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn remote_node_rejects_bad_auth_collisions_oversized_and_spoofed_events() {
        let token = "shared-node-secret-token-9876";
        let (ctx, addr, server) = spawn_test_nodes_server(token).await;
        let mut bus_rx = ctx.runtime.bus.subscribe();

        // 1) Wrong token is rejected immediately.
        let bad_client = NodeClient::new(NodeClientConfig {
            core_addr: addr.clone(),
            node_name: "desk".into(),
            auth_token: "wrong-token-123456".into(),
            capabilities: vec![],
            heartbeat_interval: Duration::from_secs(30),
        })
        .expect("bad client");
        let (_btx, brx) = mpsc::channel(4);
        assert!(matches!(
            bad_client.run_session(brx).await.unwrap_err(),
            NodeError::Rejected(_)
        ));

        // 2) Connect `desk` with `desktop.echo`, then confirm cross-node collision is rejected.
        let mut client = NodeClient::new(NodeClientConfig {
            core_addr: addr.clone(),
            node_name: "desk".into(),
            auth_token: token.into(),
            capabilities: vec!["hyprland".into()],
            heartbeat_interval: Duration::from_secs(1),
        })
        .expect("client");
        client
            .register_tool(Arc::new(DesktopTool {
                name: "desktop.echo",
                calls: Arc::new(AtomicUsize::new(0)),
            }))
            .expect("register");
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let client_task = tokio::spawn(async move { client.run_session(ev_rx).await });
        wait_for_node_count(&ctx.nodes, 1).await;

        let mut collider = NodeClient::new(NodeClientConfig {
            core_addr: addr,
            node_name: "laptop".into(),
            auth_token: token.into(),
            capabilities: vec![],
            heartbeat_interval: Duration::from_secs(30),
        })
        .expect("collider");
        collider
            .register_tool(Arc::new(DesktopTool {
                name: "desktop.echo",
                calls: Arc::new(AtomicUsize::new(0)),
            }))
            .expect("register");
        let (_ctx2, crx2) = mpsc::channel(4);
        assert!(matches!(
            collider.run_session(crx2).await.unwrap_err(),
            NodeError::Rejected(_)
        ));

        // 3) EventPush attempting to spoof `node.desktop.hyprland` is prefixed and clamped.
        ev_tx
            .send(Event::new(
                "node.desktop.hyprland",
                "window.focus",
                TrustLevel::OwnerDirect,
                json!({"class": "Alacritty"}),
            ))
            .await
            .expect("send event");
        let bus_ev = tokio::time::timeout(Duration::from_secs(2), bus_rx.recv())
            .await
            .expect("event timeout")
            .expect("event recv");
        assert_eq!(bus_ev.trust, TrustLevel::ExternalUntrusted);
        assert_eq!(bus_ev.source, "node.desk.node.desktop.hyprland");

        // 4) Oversized frame is rejected cleanly without OOM.
        let oversized = vec![b'x'; MAX_NODE_FRAME_BYTES + 32];
        let mut cursor = BufReader::new(oversized.as_slice());
        assert!(read_frame_bounded(&mut cursor).await.is_err());

        drop(ev_tx);
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
        server.abort();
    }
}

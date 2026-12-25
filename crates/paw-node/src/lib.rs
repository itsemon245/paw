//! Remote capability node client (`paw-node`) connecting to `pawd` over authenticated RPC
//! (loopback, Tailscale, or `WireGuard`) so desktop-local tools and sensors attach cleanly to a 24/7 core.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use paw_core::{
    Event, MAX_NODE_FRAME_BYTES, NodeFrame, NodeNameError, Tool, ToolSpec, validate_node_name,
};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const IO_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum NodeError {
    #[error("invalid node name: {0}")]
    InvalidNodeName(#[from] NodeNameError),
    #[error("invalid node configuration: {0}")]
    InvalidConfig(String),
    #[error("failed connecting to pawd at {addr}: {source}")]
    Connect {
        addr: String,
        #[source]
        source: std::io::Error,
    },
    #[error("node protocol I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("node protocol serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("registration rejected by pawd: {0}")]
    Rejected(String),
    #[error("connection closed by pawd before HelloAck")]
    UnexpectedEof,
    #[error("core heartbeat ack timed out after {0}s")]
    HeartbeatTimeout(u64),
}

/// Configuration for a `paw-node` client session.
#[derive(Clone)]
pub struct NodeClientConfig {
    pub core_addr: String,
    pub node_name: String,
    pub auth_token: String,
    pub capabilities: Vec<String>,
    pub heartbeat_interval: Duration,
}

impl fmt::Debug for NodeClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeClientConfig")
            .field("core_addr", &self.core_addr)
            .field("node_name", &self.node_name)
            .field("auth_token", &"[REDACTED]")
            .field("capabilities", &self.capabilities)
            .field("heartbeat_interval", &self.heartbeat_interval)
            .finish()
    }
}

/// Local tool host connected to a remote `pawd` core daemon.
pub struct NodeClient {
    config: NodeClientConfig,
    tools: Arc<BTreeMap<String, Arc<dyn Tool>>>,
}

impl NodeClient {
    pub fn new(config: NodeClientConfig) -> Result<Self, NodeError> {
        validate_node_name(&config.node_name)?;
        if config.auth_token.trim().is_empty() {
            return Err(NodeError::InvalidConfig(
                "auth_token must not be empty".into(),
            ));
        }
        if config.core_addr.trim().is_empty() {
            return Err(NodeError::InvalidConfig(
                "core_addr must not be empty".into(),
            ));
        }
        Ok(Self {
            config,
            tools: Arc::new(BTreeMap::new()),
        })
    }

    /// Register a local tool to advertise to `pawd` (tagged with `required_node = Some(node_name)`).
    pub fn register_tool(&mut self, tool: Arc<dyn Tool>) -> Result<(), NodeError> {
        let name = tool.spec().name;
        if name.trim().is_empty() || name.trim() != name {
            return Err(NodeError::InvalidConfig(
                "tool name cannot be empty or have surrounding whitespace".into(),
            ));
        }
        let tools_map = Arc::make_mut(&mut self.tools);
        if tools_map.contains_key(&name) {
            return Err(NodeError::InvalidConfig(format!(
                "duplicate node tool `{name}`"
            )));
        }
        tools_map.insert(name, tool);
        Ok(())
    }

    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .map(|tool| {
                let mut spec = tool.spec();
                spec.required_node = Some(self.config.node_name.clone());
                spec
            })
            .collect()
    }

    async fn perform_hello(
        &self,
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
        write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    ) -> Result<(), NodeError> {
        let hello = NodeFrame::Hello {
            node_name: self.config.node_name.clone(),
            auth_token: self.config.auth_token.clone(),
            capabilities: self.config.capabilities.clone(),
            tools: self.tool_specs(),
        };
        write_frame_timed(write_half, &hello).await?;

        let ack = tokio::time::timeout(IO_WRITE_TIMEOUT, read_frame_bounded(reader))
            .await
            .map_err(|_| {
                NodeError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for HelloAck",
                ))
            })??
            .ok_or(NodeError::UnexpectedEof)?;
        match ack {
            NodeFrame::HelloAck { accepted: true, .. } => {
                info!(
                    node = %self.config.node_name,
                    tools = self.tools.len(),
                    "registered remote node with pawd"
                );
                Ok(())
            }
            NodeFrame::HelloAck {
                accepted: false,
                reason,
            } => Err(NodeError::Rejected(
                reason.unwrap_or_else(|| "rejected by core".into()),
            )),
            other => Err(NodeError::Rejected(format!(
                "expected HelloAck, received `{}`",
                other.kind_name()
            ))),
        }
    }

    /// Connect to `pawd`, perform `Hello` / `HelloAck`, and serve incoming `ToolCall` requests
    /// plus outbound `EventPush` messages until `pawd` disconnects or `event_rx` closes.
    ///
    /// Uses dedicated cancel-safe reader and writer tasks and spawns tool calls asynchronously
    /// so long-running tools never stall heartbeats or desynchronize TCP framing.
    pub async fn run_session(&self, mut event_rx: mpsc::Receiver<Event>) -> Result<(), NodeError> {
        let stream = TcpStream::connect(&self.config.core_addr)
            .await
            .map_err(|source| NodeError::Connect {
                addr: self.config.core_addr.clone(),
                source,
            })?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        self.perform_hello(&mut reader, &mut write_half).await?;

        let hb_dur = self.config.heartbeat_interval.max(Duration::from_secs(1));
        let read_deadline = hb_dur.saturating_mul(3).max(Duration::from_secs(10));

        let (out_tx, mut out_rx) = mpsc::channel::<NodeFrame>(64);
        let (in_tx, mut in_rx) = mpsc::channel::<Result<Option<NodeFrame>, NodeError>>(64);

        let writer_task = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if write_frame_timed(&mut write_half, &frame).await.is_err() {
                    break;
                }
            }
        });

        let reader_task = tokio::spawn(async move {
            loop {
                match tokio::time::timeout(read_deadline, read_frame_bounded(&mut reader)).await {
                    Ok(Ok(Some(frame))) => {
                        if in_tx.send(Ok(Some(frame))).await.is_err() {
                            break;
                        }
                    }
                    Ok(Ok(None)) => {
                        let _ = in_tx.send(Ok(None)).await;
                        break;
                    }
                    Ok(Err(err)) => {
                        let _ = in_tx.send(Err(err)).await;
                        break;
                    }
                    Err(_) => {
                        let _ = in_tx
                            .send(Err(NodeError::HeartbeatTimeout(read_deadline.as_secs())))
                            .await;
                        break;
                    }
                }
            }
        });

        let mut heartbeat = tokio::time::interval(hb_dur);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let result = loop {
            tokio::select! {
                incoming = in_rx.recv() => {
                    match incoming {
                        Some(Ok(Some(NodeFrame::ToolCall { request_id, tool_name, arguments }))) => {
                            let tools = Arc::clone(&self.tools);
                            let node_name = self.config.node_name.clone();
                            let tx = out_tx.clone();
                            tokio::spawn(async move {
                                let res_frame = execute_tool_call(&tools, &node_name, request_id, &tool_name, arguments).await;
                                let _ = tx.send(res_frame).await;
                            });
                        }
                        Some(Ok(Some(NodeFrame::HeartbeatAck { .. }))) => {
                            debug!(node = %self.config.node_name, "received heartbeat ack");
                        }
                        Some(Ok(Some(other))) => {
                            warn!(
                                node = %self.config.node_name,
                                frame_kind = other.kind_name(),
                                "ignoring unexpected core frame"
                            );
                        }
                        Some(Ok(None)) | None => {
                            info!(node = %self.config.node_name, "pawd closed node session");
                            break Ok(());
                        }
                        Some(Err(err)) => break Err(err),
                    }
                }
                maybe_event = event_rx.recv() => {
                    if let Some(event) = maybe_event {
                        if out_tx.send(NodeFrame::EventPush { event }).await.is_err() {
                            break Ok(());
                        }
                    } else {
                        info!(node = %self.config.node_name, "event channel closed; stopping node session");
                        break Ok(());
                    }
                }
                _ = heartbeat.tick() => {
                    if out_tx.send(NodeFrame::Heartbeat { timestamp: Utc::now() }).await.is_err() {
                        break Ok(());
                    }
                }
            }
        };

        reader_task.abort();
        writer_task.abort();
        result
    }
}

async fn execute_tool_call(
    tools: &BTreeMap<String, Arc<dyn Tool>>,
    node_name: &str,
    request_id: uuid::Uuid,
    tool_name: &str,
    arguments: serde_json::Value,
) -> NodeFrame {
    let Some(tool) = tools.get(tool_name) else {
        return NodeFrame::ToolResult {
            request_id,
            ok: false,
            output: format!("unknown tool `{tool_name}` on node `{node_name}`"),
        };
    };
    match tool.execute(arguments).await {
        Ok(output) => NodeFrame::ToolResult {
            request_id,
            ok: true,
            output,
        },
        Err(err) => NodeFrame::ToolResult {
            request_id,
            ok: false,
            output: err.to_string(),
        },
    }
}

async fn write_frame_timed<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    frame: &NodeFrame,
) -> Result<(), NodeError> {
    let encoded = serde_json::to_string(frame)?;
    tokio::time::timeout(IO_WRITE_TIMEOUT, async {
        writer.write_all(encoded.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await
    })
    .await
    .map_err(|_| {
        NodeError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "node frame write timed out",
        ))
    })??;
    Ok(())
}

/// Read a single newline-delimited JSON `NodeFrame` bounded strictly to `MAX_NODE_FRAME_BYTES`.
pub async fn read_frame_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<Option<NodeFrame>, NodeError> {
    let limit = (MAX_NODE_FRAME_BYTES + 1) as u64;
    loop {
        let mut buf = Vec::new();
        let n = reader.take(limit).read_until(b'\n', &mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_NODE_FRAME_BYTES {
            return Err(NodeError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "node frame exceeded 2 MiB limit",
            )));
        }
        if !buf.ends_with(b"\n") {
            return Err(NodeError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unterminated node frame",
            )));
        }
        let line = String::from_utf8(buf).map_err(|err| {
            NodeError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            ))
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame: NodeFrame = serde_json::from_str(trimmed)?;
        return Ok(Some(frame));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use paw_core::{PluginError, RiskTier};
    use serde_json::json;
    use tokio::net::TcpListener;

    struct PingTool;

    #[async_trait]
    impl Tool for PingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "desktop.ping".into(),
                description: "Return pong".into(),
                input_schema: json!({"type": "object"}),
                risk_tier: RiskTier::Tier0ReadOnly,
                supports_dry_run: true,
                required_node: None,
            }
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<String, PluginError> {
            Ok("pong".into())
        }
    }

    #[test]
    fn node_client_tags_tools_redacts_debug_and_validates_config() {
        let cfg = NodeClientConfig {
            core_addr: "127.0.0.1:8788".into(),
            node_name: "desktop".into(),
            auth_token: "secret-node-token-123456".into(),
            capabilities: vec!["hyprland".into()],
            heartbeat_interval: Duration::from_secs(15),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("secret-node-token-123456"));
        assert!(dbg.contains("[REDACTED]"));

        let mut client = NodeClient::new(cfg).expect("new node client");
        client.register_tool(Arc::new(PingTool)).expect("register");
        assert!(client.register_tool(Arc::new(PingTool)).is_err());

        let specs = client.tool_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].required_node.as_deref(), Some("desktop"));

        assert!(
            NodeClient::new(NodeClientConfig {
                core_addr: "127.0.0.1:8788".into(),
                node_name: "core".into(),
                auth_token: "secret-node-token-123456".into(),
                capabilities: vec![],
                heartbeat_interval: Duration::from_secs(15),
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn bounded_frame_reader_rejects_oversized_frame_and_event_rx_close_exits_cleanly() {
        let oversized = vec![b'a'; MAX_NODE_FRAME_BYTES + 16];
        let mut cursor = BufReader::new(oversized.as_slice());
        assert!(read_frame_bounded(&mut cursor).await.is_err());

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            let _ = read_frame_bounded(&mut reader).await;
            let _ = write_frame_timed(
                &mut w,
                &NodeFrame::HelloAck {
                    accepted: true,
                    reason: None,
                },
            )
            .await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = NodeClient::new(NodeClientConfig {
            core_addr: addr,
            node_name: "desktop".into(),
            auth_token: "secret-node-token-123456".into(),
            capabilities: vec![],
            heartbeat_interval: Duration::from_secs(30),
        })
        .expect("client");
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let res = tokio::time::timeout(Duration::from_secs(2), client.run_session(rx))
            .await
            .expect("must exit cleanly without spinning on closed event_rx");
        assert!(res.is_ok());
        server.abort();
    }
}

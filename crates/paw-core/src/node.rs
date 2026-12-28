use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::types::{Event, ToolSpec};

/// Maximum allowed size of a single newline-delimited JSON node RPC frame (2 MiB).
pub const MAX_NODE_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// Validation error returned by `validate_node_name`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NodeNameError {
    #[error("node name must be 1..=32 characters")]
    InvalidLength,
    #[error("node name `core` is reserved for pawd")]
    ReservedCore,
    #[error("node name must start with a lowercase ASCII letter or digit")]
    InvalidLeadingChar,
    #[error("node name may contain only lowercase ASCII letters, digits, `-`, or `_`")]
    InvalidChar,
}

/// Wire frame exchanged over newline-delimited JSON between `pawd` (core) and a remote `paw-node`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeFrame {
    /// First frame sent by `paw-node` to authenticate and advertise its local tools.
    Hello {
        node_name: String,
        auth_token: String,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default)]
        tools: Vec<ToolSpec>,
    },
    /// Core daemon response accepting or rejecting node registration.
    HelloAck {
        accepted: bool,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Periodic liveness heartbeat sent by `paw-node`.
    Heartbeat { timestamp: DateTime<Utc> },
    /// Heartbeat acknowledgement from `pawd`.
    HeartbeatAck { timestamp: DateTime<Utc> },
    /// Policy-authorized tool invocation dispatched from `pawd` to `paw-node`.
    ToolCall {
        request_id: Uuid,
        tool_name: String,
        arguments: Value,
    },
    /// Result of a remote tool execution sent back to `pawd`.
    ToolResult {
        request_id: Uuid,
        ok: bool,
        output: String,
    },
    /// Event observed on the remote node (e.g. Hyprland focus, audio/sensor trigger).
    EventPush { event: Event },
}

impl NodeFrame {
    /// Short variant label safe to include in structured logs without leaking payload/token fields.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::HelloAck { .. } => "hello_ack",
            Self::Heartbeat { .. } => "heartbeat",
            Self::HeartbeatAck { .. } => "heartbeat_ack",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::EventPush { .. } => "event_push",
        }
    }
}

impl fmt::Debug for NodeFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hello {
                node_name,
                capabilities,
                tools,
                ..
            } => f
                .debug_struct("Hello")
                .field("node_name", node_name)
                .field("auth_token", &"[REDACTED]")
                .field("capabilities", capabilities)
                .field("tools_count", &tools.len())
                .finish(),
            Self::HelloAck { accepted, reason } => f
                .debug_struct("HelloAck")
                .field("accepted", accepted)
                .field("reason", reason)
                .finish(),
            Self::Heartbeat { timestamp } => f
                .debug_struct("Heartbeat")
                .field("timestamp", timestamp)
                .finish(),
            Self::HeartbeatAck { timestamp } => f
                .debug_struct("HeartbeatAck")
                .field("timestamp", timestamp)
                .finish(),
            Self::ToolCall {
                request_id,
                tool_name,
                ..
            } => f
                .debug_struct("ToolCall")
                .field("request_id", request_id)
                .field("tool_name", tool_name)
                .finish_non_exhaustive(),
            Self::ToolResult { request_id, ok, .. } => f
                .debug_struct("ToolResult")
                .field("request_id", request_id)
                .field("ok", ok)
                .finish_non_exhaustive(),
            Self::EventPush { event } => f
                .debug_struct("EventPush")
                .field("source", &event.source)
                .field("kind", &event.kind)
                .finish_non_exhaustive(),
        }
    }
}

/// Summary of a currently connected remote node exposed over Status/Gateway APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub node_name: String,
    pub capabilities: Vec<String>,
    pub tools: Vec<String>,
    pub connected_at: DateTime<Utc>,
    pub last_heartbeat: DateTime<Utc>,
}

/// Validate a remote node identifier (`[a-z0-9][a-z0-9_-]{0,31}`, not `"core"`).
pub fn validate_node_name(raw: &str) -> Result<(), NodeNameError> {
    if raw.is_empty() || raw.len() > 32 {
        return Err(NodeNameError::InvalidLength);
    }
    if raw.eq_ignore_ascii_case("core") {
        return Err(NodeNameError::ReservedCore);
    }
    let bytes = raw.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(NodeNameError::InvalidLeadingChar);
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(NodeNameError::InvalidChar);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_node_names_strictly_and_redacts_hello_debug() {
        assert!(validate_node_name("desktop").is_ok());
        assert!(validate_node_name("hyprland-pc_1").is_ok());
        assert_eq!(validate_node_name("core"), Err(NodeNameError::ReservedCore));
        assert_eq!(validate_node_name(""), Err(NodeNameError::InvalidLength));
        assert_eq!(
            validate_node_name("-bad"),
            Err(NodeNameError::InvalidLeadingChar)
        );
        assert_eq!(
            validate_node_name("bad/name"),
            Err(NodeNameError::InvalidChar)
        );
        assert_eq!(
            validate_node_name("BadCase"),
            Err(NodeNameError::InvalidLeadingChar)
        );

        let hello = NodeFrame::Hello {
            node_name: "desktop".into(),
            auth_token: "super-secret-node-token".into(),
            capabilities: vec![],
            tools: vec![],
        };
        let dbg = format!("{hello:?}");
        assert!(!dbg.contains("super-secret-node-token"));
        assert!(dbg.contains("[REDACTED]"));
    }
}

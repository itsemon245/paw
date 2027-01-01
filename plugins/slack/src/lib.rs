//! Reference plugin: Slack Socket Mode listener, deterministic pre-filter, urgency triage,
//! and approval-gated messaging tools.
//! Depends only on `paw-core` to keep plugins strictly decoupled from the runtime.

pub mod socket_mode;
pub mod triage;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{NativePlugin, PluginDescriptor, PluginError, Redactor, RiskTier, Tool, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use socket_mode::{
    Rfc6455SocketConnection, SocketModeConnection, SocketModeEnvelope, SocketModeListener,
    SocketModeStep,
};
pub use triage::{
    PreFilterDecision, SlackMessage, SlackUrgency, TriageResult, pre_filter, triage_message,
};

/// Typed configuration deserialized from `[plugins.settings.slack]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlackConfig {
    #[serde(default)]
    pub app_token: String,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub owner_user_id: String,
    #[serde(default)]
    pub watched_channels: Vec<String>,
    #[serde(default)]
    pub muted_channels: Vec<String>,
    #[serde(default)]
    pub watched_keywords: Vec<String>,
    #[serde(default = "default_urgent_keywords")]
    pub urgent_keywords: Vec<String>,
    #[serde(default = "default_actionable_keywords")]
    pub actionable_keywords: Vec<String>,
    /// Workspace whose project notes jobs started by this Slack may use. None means no notes.
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default = "default_api_base")]
    pub api_base: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for SlackConfig {
    fn default() -> Self {
        Self {
            app_token: String::new(),
            bot_token: String::new(),
            owner_user_id: String::new(),
            watched_channels: Vec::new(),
            muted_channels: Vec::new(),
            watched_keywords: Vec::new(),
            urgent_keywords: default_urgent_keywords(),
            actionable_keywords: default_actionable_keywords(),
            workspace: None,
            api_base: default_api_base(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

impl SlackConfig {
    pub fn from_toml_value(value: Option<&toml::Value>) -> Result<Self, PluginError> {
        match value {
            Some(val) => val
                .clone()
                .try_into()
                .map_err(|err| PluginError::Configuration(format!("invalid slack config: {err}"))),
            None => Ok(Self::default()),
        }
    }
}

/// Pluggable Slack Web API transport seam (stubbed in deterministic tests).
#[async_trait]
pub trait SlackApiClient: Send + Sync {
    async fn read_thread(&self, channel: &str, thread_ts: &str) -> Result<Value, PluginError>;
    async fn search_messages(&self, query: &str, count: usize) -> Result<Value, PluginError>;
    async fn post_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<Value, PluginError>;
}

/// Production Slack Web API HTTP client backed by `reqwest`.
pub struct HttpSlackApiClient {
    api_base: String,
    bot_token: String,
    redactor: Redactor,
    client: reqwest::Client,
}

const MAX_SLACK_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

impl HttpSlackApiClient {
    pub fn new(config: &SlackConfig, redactor: Redactor) -> Result<Self, PluginError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| PluginError::Transport(format!("failed building HTTP client: {err}")))?;
        Ok(Self {
            api_base: config.api_base.trim_end_matches('/').to_owned(),
            bot_token: config.bot_token.clone(),
            redactor,
            client,
        })
    }

    fn require_token(&self) -> Result<&str, PluginError> {
        if self.bot_token.trim().is_empty() {
            return Err(PluginError::Configuration(
                "slack bot_token (`xoxb-...`) is required for Slack Web API calls".into(),
            ));
        }
        Ok(&self.bot_token)
    }

    async fn parse_slack_response(
        &self,
        mut resp: reqwest::Response,
    ) -> Result<Value, PluginError> {
        if let Some(len) = resp.content_length()
            && len > MAX_SLACK_RESPONSE_BYTES as u64
        {
            return Err(PluginError::Transport(format!(
                "Slack response Content-Length ({len} bytes) exceeded {MAX_SLACK_RESPONSE_BYTES}-byte limit"
            )));
        }
        let mut raw = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            PluginError::Transport(self.redactor.redact(&format!("Slack read failed: {err}")))
        })? {
            if raw.len().saturating_add(chunk.len()) > MAX_SLACK_RESPONSE_BYTES {
                return Err(PluginError::Transport(format!(
                    "Slack response exceeded {MAX_SLACK_RESPONSE_BYTES}-byte limit"
                )));
            }
            raw.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&raw).map_err(|err| {
            PluginError::Transport(self.redactor.redact(&format!("invalid Slack JSON: {err}")))
        })?;
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            let code = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            return Err(PluginError::Execution(format!("Slack API error: {code}")));
        }
        Ok(body)
    }
}

#[async_trait]
impl SlackApiClient for HttpSlackApiClient {
    async fn read_thread(&self, channel: &str, thread_ts: &str) -> Result<Value, PluginError> {
        let token = self.require_token()?;
        let url = format!("{}/conversations.replies", self.api_base);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(token)
            .query(&[("channel", channel), ("ts", thread_ts)])
            .send()
            .await
            .map_err(|err| {
                PluginError::Transport(self.redactor.redact(&format!("read_thread failed: {err}")))
            })?;
        self.parse_slack_response(resp).await
    }

    async fn search_messages(&self, query: &str, count: usize) -> Result<Value, PluginError> {
        let token = self.require_token()?;
        let url = format!("{}/search.messages", self.api_base);
        let count_str = count.to_string();
        let resp = self
            .client
            .get(&url)
            .bearer_auth(token)
            .query(&[("query", query), ("count", count_str.as_str())])
            .send()
            .await
            .map_err(|err| {
                PluginError::Transport(
                    self.redactor
                        .redact(&format!("search_messages failed: {err}")),
                )
            })?;
        self.parse_slack_response(resp).await
    }

    async fn post_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<Value, PluginError> {
        let token = self.require_token()?;
        let url = format!("{}/chat.postMessage", self.api_base);
        let scrubbed_text = self.redactor.redact(text);
        let mut payload = json!({
            "channel": channel,
            "text": scrubbed_text,
        });
        if let Some(ts) = thread_ts {
            payload["thread_ts"] = json!(ts);
        }
        let resp = self
            .client
            .post(&url)
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
            .map_err(|err| {
                PluginError::Transport(self.redactor.redact(&format!("post_message failed: {err}")))
            })?;
        self.parse_slack_response(resp).await
    }
}

/// Static plugin metadata for zero-config introspection.
pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: "slack".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Slack Socket Mode listener, deterministic triage, and approval-gated tools"
            .into(),
        tools: vec![
            read_thread_spec(),
            search_messages_spec(),
            draft_reply_spec(),
            post_message_spec(),
            reply_thread_spec(),
        ],
    }
}

/// Decoupled Slack reference plugin exposing Tier 0/1 read/draft and Tier 2 messaging tools.
pub struct SlackPlugin {
    config: SlackConfig,
    api: Arc<dyn SlackApiClient>,
    redactor: Redactor,
}

impl SlackPlugin {
    pub fn new(config: SlackConfig, redactor: Redactor) -> Result<Self, PluginError> {
        let api = Arc::new(HttpSlackApiClient::new(&config, redactor.clone())?);
        Ok(Self::with_api(config, api, redactor))
    }

    pub fn with_api(config: SlackConfig, api: Arc<dyn SlackApiClient>, redactor: Redactor) -> Self {
        Self {
            config,
            api,
            redactor,
        }
    }

    pub fn config(&self) -> &SlackConfig {
        &self.config
    }

    pub async fn connect_socket_mode(&self) -> Result<SocketModeListener, PluginError> {
        SocketModeListener::connect(&self.config, &self.redactor).await
    }
}

impl NativePlugin for SlackPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(ReadThreadTool {
                api: Arc::clone(&self.api),
            }),
            Arc::new(SearchMessagesTool {
                api: Arc::clone(&self.api),
            }),
            Arc::new(DraftReplyTool {
                redactor: self.redactor.clone(),
            }),
            Arc::new(PostMessageTool {
                api: Arc::clone(&self.api),
            }),
            Arc::new(ReplyThreadTool {
                api: Arc::clone(&self.api),
            }),
        ]
    }
}

struct ReadThreadTool {
    api: Arc<dyn SlackApiClient>,
}

#[async_trait]
impl Tool for ReadThreadTool {
    fn spec(&self) -> ToolSpec {
        read_thread_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let channel = required_str(&args, "channel")?;
        let thread_ts = required_str(&args, "thread_ts")?;
        let resp = self.api.read_thread(channel, thread_ts).await?;
        Ok(resp.to_string())
    }
}

struct SearchMessagesTool {
    api: Arc<dyn SlackApiClient>,
}

#[async_trait]
impl Tool for SearchMessagesTool {
    fn spec(&self) -> ToolSpec {
        search_messages_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let query = required_str(&args, "query")?;
        let count = args
            .get("count")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(10)
            .clamp(1, 50);
        let resp = self.api.search_messages(query, count).await?;
        Ok(resp.to_string())
    }
}

struct DraftReplyTool {
    redactor: Redactor,
}

#[async_trait]
impl Tool for DraftReplyTool {
    fn spec(&self) -> ToolSpec {
        draft_reply_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let channel = required_str(&args, "channel")?;
        let text = required_str(&args, "text")?;
        let thread_ts = args.get("thread_ts").and_then(Value::as_str);
        let scrubbed = self.redactor.redact(text);
        Ok(json!({
            "status": "draft_ready",
            "channel": channel,
            "thread_ts": thread_ts,
            "text": scrubbed,
            "requires_approval_to_send": true,
        })
        .to_string())
    }
}

struct PostMessageTool {
    api: Arc<dyn SlackApiClient>,
}

#[async_trait]
impl Tool for PostMessageTool {
    fn spec(&self) -> ToolSpec {
        post_message_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let channel = required_str(&args, "channel")?;
        let text = required_str(&args, "text")?;
        let thread_ts = args.get("thread_ts").and_then(Value::as_str);
        let resp = self.api.post_message(channel, text, thread_ts).await?;
        Ok(resp.to_string())
    }
}

struct ReplyThreadTool {
    api: Arc<dyn SlackApiClient>,
}

#[async_trait]
impl Tool for ReplyThreadTool {
    fn spec(&self) -> ToolSpec {
        reply_thread_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let channel = required_str(&args, "channel")?;
        let thread_ts = required_str(&args, "thread_ts")?;
        let text = required_str(&args, "text")?;
        let resp = self
            .api
            .post_message(channel, text, Some(thread_ts))
            .await?;
        Ok(resp.to_string())
    }
}

fn required_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, PluginError> {
    args.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            PluginError::InvalidInput(format!("missing required string field `{field}`"))
        })
}

fn read_thread_spec() -> ToolSpec {
    ToolSpec {
        name: "slack.read_thread".into(),
        description: "Read messages in a Slack thread".into(),
        input_schema: json!({
            "type": "object",
            "required": ["channel", "thread_ts"],
            "properties": {
                "channel": { "type": "string" },
                "thread_ts": { "type": "string" }
            }
        }),
        risk_tier: RiskTier::Tier0ReadOnly,
        supports_dry_run: true,
        required_node: None,
    }
}

fn search_messages_spec() -> ToolSpec {
    ToolSpec {
        name: "slack.search_messages".into(),
        description: "Search Slack workspace messages matching a query".into(),
        input_schema: json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": { "type": "string" },
                "count": { "type": "integer", "minimum": 1, "maximum": 50 }
            }
        }),
        risk_tier: RiskTier::Tier0ReadOnly,
        supports_dry_run: true,
        required_node: None,
    }
}

fn draft_reply_spec() -> ToolSpec {
    ToolSpec {
        name: "slack.draft_reply".into(),
        description: "Draft a redacted Slack message or thread reply without sending it".into(),
        input_schema: json!({
            "type": "object",
            "required": ["channel", "text"],
            "properties": {
                "channel": { "type": "string" },
                "text": { "type": "string" },
                "thread_ts": { "type": "string" }
            }
        }),
        risk_tier: RiskTier::Tier1IsolatedWrite,
        supports_dry_run: true,
        required_node: None,
    }
}

fn post_message_spec() -> ToolSpec {
    ToolSpec {
        name: "slack.post_message".into(),
        description: "Post a message to a Slack channel (Tier 2 external side effect)".into(),
        input_schema: json!({
            "type": "object",
            "required": ["channel", "text"],
            "properties": {
                "channel": { "type": "string" },
                "text": { "type": "string" },
                "thread_ts": { "type": "string" }
            }
        }),
        risk_tier: RiskTier::Tier2ExternalEffect,
        supports_dry_run: false,
        required_node: None,
    }
}

fn reply_thread_spec() -> ToolSpec {
    ToolSpec {
        name: "slack.reply_thread".into(),
        description: "Reply inside a Slack thread (Tier 2 external side effect)".into(),
        input_schema: json!({
            "type": "object",
            "required": ["channel", "thread_ts", "text"],
            "properties": {
                "channel": { "type": "string" },
                "thread_ts": { "type": "string" },
                "text": { "type": "string" }
            }
        }),
        risk_tier: RiskTier::Tier2ExternalEffect,
        supports_dry_run: false,
        required_node: None,
    }
}

fn default_urgent_keywords() -> Vec<String> {
    vec![
        "urgent".into(),
        "outage".into(),
        "sev1".into(),
        "incident".into(),
        "down".into(),
        "prod".into(),
        "p0".into(),
    ]
}

fn default_actionable_keywords() -> Vec<String> {
    vec![
        "staging".into(),
        "deploy".into(),
        "merge".into(),
        "bug".into(),
        "error".into(),
        "failing".into(),
        "investigate".into(),
    ]
}

fn default_api_base() -> String {
    "https://slack.com/api".into()
}

fn default_timeout_secs() -> u64 {
    20
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket_mode::compute_ws_accept;
    use paw_core::TrustLevel;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    struct StubConnection {
        envelopes: VecDeque<SocketModeEnvelope>,
        acked: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl SocketModeConnection for StubConnection {
        async fn next_envelope(&mut self) -> Result<Option<SocketModeEnvelope>, PluginError> {
            Ok(self.envelopes.pop_front())
        }

        async fn ack(&mut self, envelope_id: &str) -> Result<(), PluginError> {
            self.acked
                .lock()
                .expect("lock")
                .push(envelope_id.to_owned());
            Ok(())
        }
    }

    type RecordedPost = (String, String, Option<String>);

    struct StubSlackApi {
        posts: Arc<Mutex<Vec<RecordedPost>>>,
    }

    #[async_trait]
    impl SlackApiClient for StubSlackApi {
        async fn read_thread(&self, channel: &str, thread_ts: &str) -> Result<Value, PluginError> {
            Ok(json!({"ok": true, "channel": channel, "thread_ts": thread_ts, "messages": []}))
        }

        async fn search_messages(&self, query: &str, count: usize) -> Result<Value, PluginError> {
            Ok(json!({"ok": true, "query": query, "count": count, "matches": []}))
        }

        async fn post_message(
            &self,
            channel: &str,
            text: &str,
            thread_ts: Option<&str>,
        ) -> Result<Value, PluginError> {
            self.posts.lock().expect("lock").push((
                channel.to_owned(),
                text.to_owned(),
                thread_ts.map(ToOwned::to_owned),
            ));
            Ok(json!({"ok": true, "ts": "1700000001.000100"}))
        }
    }

    #[tokio::test]
    async fn socket_mode_listener_acks_and_emits_external_untrusted_events() {
        let acked = Arc::new(Mutex::new(Vec::new()));
        let mut envelopes = VecDeque::new();
        envelopes.push_back(SocketModeEnvelope {
            envelope_id: Some("env-1".into()),
            envelope_type: "events_api".into(),
            payload: json!({
                "team_id": "T1",
                "event": {
                    "type": "message",
                    "channel": "C_ENG",
                    "user": "U_ALICE",
                    "text": "<@U_OWNER> staging tests are failing",
                    "ts": "1700000000.000200"
                }
            }),
        });
        envelopes.push_back(SocketModeEnvelope {
            envelope_id: None,
            envelope_type: "disconnect".into(),
            payload: json!({}),
        });

        let mut listener = SocketModeListener::from_connection(Box::new(StubConnection {
            envelopes,
            acked: Arc::clone(&acked),
        }));

        let step = listener.next_step().await.expect("first step");
        let event = match step {
            SocketModeStep::Event(ev) => ev,
            other => panic!("expected Event, got {other:?}"),
        };
        assert_eq!(event.trust, TrustLevel::ExternalUntrusted);
        assert_eq!(
            event.dedupe_key.as_deref(),
            Some("slack:C_ENG:1700000000.000200")
        );
        assert_eq!(*acked.lock().expect("lock"), vec!["env-1"]);

        let next = listener.next_step().await.expect("disconnect step");
        assert_eq!(next, SocketModeStep::ReconnectRequested);
    }

    #[test]
    fn pre_filter_and_triage_drop_bots_and_muted_and_classify_urgency() {
        let cfg = SlackConfig {
            owner_user_id: "U_OWNER".into(),
            watched_channels: vec!["C_ENG".into()],
            muted_channels: vec!["C_NOISE".into()],
            watched_keywords: vec!["paw".into()],
            ..SlackConfig::default()
        };

        let bot_msg = SlackMessage {
            channel: "C_ENG".into(),
            user: "B_CI".into(),
            text: "build failed".into(),
            ts: "1.1".into(),
            thread_ts: None,
            channel_type: None,
            team: None,
            is_bot: true,
            subtype: None,
        };
        assert!(matches!(
            pre_filter(&bot_msg, &cfg),
            PreFilterDecision::Drop { .. }
        ));

        let muted_msg = SlackMessage {
            channel: "C_NOISE".into(),
            user: "U_ALICE".into(),
            text: "<@U_OWNER> prod outage".into(),
            ts: "1.2".into(),
            thread_ts: None,
            channel_type: None,
            team: None,
            is_bot: false,
            subtype: None,
        };
        assert_eq!(
            triage_message(&muted_msg, &cfg).urgency,
            SlackUrgency::Ignore
        );

        let urgent_msg = SlackMessage {
            channel: "C_ENG".into(),
            user: "U_ALICE".into(),
            text: "SEV1 outage in prod payments".into(),
            ts: "1.3".into(),
            thread_ts: None,
            channel_type: None,
            team: None,
            is_bot: false,
            subtype: None,
        };
        let urgent = triage_message(&urgent_msg, &cfg);
        assert_eq!(urgent.urgency, SlackUrgency::UrgentNotify);
        assert!(urgent.investigation_prompt.is_some());

        let actionable_msg = SlackMessage {
            channel: "C_RANDOM".into(),
            user: "U_BOB".into(),
            text: "<@U_OWNER> can you merge feat/auth into staging?".into(),
            ts: "1.4".into(),
            thread_ts: None,
            channel_type: None,
            team: None,
            is_bot: false,
            subtype: None,
        };
        let actionable = triage_message(&actionable_msg, &cfg);
        assert_eq!(actionable.urgency, SlackUrgency::ActionableWork);
        assert!(actionable.deep_link.contains("C_RANDOM/p14"));
    }

    #[tokio::test]
    async fn slack_tools_declare_tier2_for_external_posts_and_redact_drafts() {
        let posts = Arc::new(Mutex::new(Vec::new()));
        let api = Arc::new(StubSlackApi {
            posts: Arc::clone(&posts),
        });
        let plugin = SlackPlugin::with_api(
            SlackConfig::default(),
            api,
            Redactor::new(["xoxb-secret-token-value".to_owned()]),
        );

        let tools = plugin.tools();
        let find = |name: &str| {
            tools
                .iter()
                .find(|t| t.spec().name == name)
                .expect("tool exists")
                .clone()
        };

        assert_eq!(
            find("slack.read_thread").spec().risk_tier,
            RiskTier::Tier0ReadOnly
        );
        assert_eq!(
            find("slack.search_messages").spec().risk_tier,
            RiskTier::Tier0ReadOnly
        );
        assert_eq!(
            find("slack.draft_reply").spec().risk_tier,
            RiskTier::Tier1IsolatedWrite
        );
        assert_eq!(
            find("slack.post_message").spec().risk_tier,
            RiskTier::Tier2ExternalEffect
        );
        assert_eq!(
            find("slack.reply_thread").spec().risk_tier,
            RiskTier::Tier2ExternalEffect
        );

        let draft_out = find("slack.draft_reply")
            .execute(json!({"channel": "C1", "text": "leak xoxb-secret-token-value"}))
            .await
            .expect("draft");
        assert!(!draft_out.contains("xoxb-secret-token-value"));
        assert!(draft_out.contains("[REDACTED]"));
        assert_eq!(posts.lock().expect("lock").len(), 0);

        let _ = find("slack.reply_thread")
            .execute(json!({"channel": "C1", "thread_ts": "123.45", "text": "approved reply"}))
            .await
            .expect("reply");
        assert_eq!(posts.lock().expect("lock").len(), 1);
    }

    fn encode_server_ws_frame(first_byte: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![first_byte];
        if payload.len() < 126 {
            frame.push(u8::try_from(payload.len()).expect("len"));
        } else {
            frame.push(126);
            frame.extend_from_slice(&u16::try_from(payload.len()).expect("len16").to_be_bytes());
        }
        frame.extend_from_slice(payload);
        frame
    }

    #[tokio::test]
    async fn rfc6455_websocket_connects_to_local_loopback_server_and_acks_envelope() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let received_ack = Arc::new(Mutex::new(String::new()));
        let ack_clone = Arc::clone(&received_ack);

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(stream);
            let mut ws_key = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read header");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("sec-websocket-key")
                {
                    ws_key = v.trim().to_owned();
                }
            }
            let accept = compute_ws_accept(&ws_key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader
                .get_mut()
                .write_all(resp.as_bytes())
                .await
                .expect("write 101");

            let env_payload = json!({
                "envelope_id": "ws-env-42",
                "type": "events_api",
                "payload": {
                    "event": {
                        "type": "app_mention",
                        "channel": "C_WS",
                        "user": "U_DEV",
                        "text": "<@U_OWNER> check staging",
                        "ts": "1700000099.000100"
                    }
                }
            })
            .to_string();
            let bytes = env_payload.as_bytes();
            let split = bytes.len() / 2;
            let frame1 = encode_server_ws_frame(0x01, &bytes[..split]);
            let frame2 = encode_server_ws_frame(0x80, &bytes[split..]);

            reader
                .get_mut()
                .write_all(&frame1)
                .await
                .expect("write frame1");
            reader
                .get_mut()
                .write_all(&frame2)
                .await
                .expect("write frame2");
            reader.get_mut().flush().await.expect("flush");

            // Read client masked ACK frame.
            let mut head = [0_u8; 2];
            reader.read_exact(&mut head).await.expect("read ack head");
            let len = usize::from(head[1] & 0x7f);
            let mut mask = [0_u8; 4];
            reader.read_exact(&mut mask).await.expect("read mask");
            let mut payload = vec![0_u8; len];
            reader.read_exact(&mut payload).await.expect("read ack");
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            *ack_clone.lock().expect("lock") = String::from_utf8(payload).expect("utf8");
        });

        let conn = Rfc6455SocketConnection::connect(
            &format!("ws://127.0.0.1:{port}/link"),
            Duration::from_secs(5),
        )
        .await
        .expect("connect");
        let mut sm = SocketModeListener::from_connection(Box::new(conn));
        let step = sm.next_step().await.expect("next step");
        match step {
            SocketModeStep::Event(ev) => {
                assert_eq!(ev.kind, "slack.app_mention");
                assert_eq!(ev.trust, TrustLevel::ExternalUntrusted);
            }
            other => panic!("expected Event, got {other:?}"),
        }

        server.await.expect("server join");
        assert!(received_ack.lock().expect("lock").contains("ws-env-42"));
    }
}

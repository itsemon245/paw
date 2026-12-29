use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{ApprovalRequest, Job, Redactor};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::commands::{OwnerCommand, parse_owner_command};
use crate::{
    BoundedCardMap, ChannelError, MAX_HTTP_RESPONSE_BYTES, UiSurface, build_no_redirect_client,
    read_bounded_body, truncate_chars,
};

const MAX_MATRIX_CONTENT_CHARS: usize = 16_000;
const MAX_TRACKED_SENT_IDS: usize = 256;
const HTTP_TIMEOUT: Duration = Duration::from_secs(45);

/// Matrix Client-Server remote control surface restricted strictly to one verified
/// `owner_user_id` and `room_id`.
pub struct MatrixSurface {
    homeserver_url: String,
    access_token: String,
    owner_user_id: String,
    room_id: String,
    redactor: Redactor,
    client: reqwest::Client,
    job_event_ids: Arc<Mutex<BoundedCardMap>>,
    sent_event_ids: Arc<Mutex<VecDeque<String>>>,
}

impl fmt::Debug for MatrixSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MatrixSurface")
            .field("homeserver_url", &self.homeserver_url)
            .field("access_token", &"[REDACTED]")
            .field("owner_user_id", &self.owner_user_id)
            .field("room_id", &self.room_id)
            .finish_non_exhaustive()
    }
}

impl MatrixSurface {
    pub fn new(
        homeserver_url: impl Into<String>,
        access_token: impl Into<String>,
        owner_user_id: impl Into<String>,
        room_id: impl Into<String>,
        redactor: Redactor,
    ) -> Self {
        Self {
            homeserver_url: homeserver_url.into().trim_end_matches('/').to_owned(),
            access_token: access_token.into(),
            owner_user_id: owner_user_id.into(),
            room_id: room_id.into(),
            redactor,
            client: build_no_redirect_client(HTTP_TIMEOUT),
            job_event_ids: Arc::new(Mutex::new(BoundedCardMap::default())),
            sent_event_ids: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn owner_user_id(&self) -> &str {
        &self.owner_user_id
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    /// Filter an incoming Matrix room event strictly against `room_id`, `owner_user_id`,
    /// `m.room.message`, and `m.text` (rejecting bot `m.notice` and `m.replace` edits).
    pub fn extract_owner_command(
        &self,
        room_id: &str,
        event: &MatrixRoomEvent,
    ) -> Option<OwnerCommand> {
        if room_id != self.room_id {
            warn!(room_id, "ignoring Matrix event from unauthorized room");
            return None;
        }
        if event.event_type != "m.room.message" {
            return None;
        }
        if event.sender != self.owner_user_id {
            warn!(
                sender = %event.sender,
                "ignoring Matrix message from unauthorized sender"
            );
            return None;
        }
        if event.content.msgtype.as_deref() != Some("m.text") {
            return None;
        }
        if event
            .content
            .relates_to
            .as_ref()
            .and_then(|r| r.rel_type.as_deref())
            == Some("m.replace")
        {
            return None;
        }
        let body = event.content.body.as_deref()?;
        match parse_owner_command(body) {
            Ok(cmd) => Some(cmd),
            Err(err) => {
                debug!(error = %err, "ignoring unparseable Matrix command");
                None
            }
        }
    }

    /// Check whether `event_id` was recently sent by this surface (defense-in-depth echo guard).
    pub async fn was_sent_by_self(&self, event_id: &str) -> bool {
        self.sent_event_ids
            .lock()
            .await
            .iter()
            .any(|id| id == event_id)
    }

    async fn record_sent_id(&self, id: String) {
        if id.is_empty() {
            return;
        }
        let mut guard = self.sent_event_ids.lock().await;
        if guard.len() >= MAX_TRACKED_SENT_IDS {
            let _ = guard.pop_front();
        }
        guard.push_back(id);
    }

    /// Perform an initial `timeout=0` sync to obtain a non-empty `next_batch` token without
    /// replaying historical timeline events on daemon startup.
    pub async fn sync_initial_token(&self) -> Result<String, ChannelError> {
        let filter_json = json!({
            "presence": { "types": [] },
            "account_data": { "types": [] },
            "room": {
                "rooms": [&self.room_id],
                "ephemeral": { "types": [] },
                "state": { "types": [] },
                "timeline": { "limit": 0 }
            }
        })
        .to_string();
        let filter = percent_encode(&filter_json);
        let url = format!(
            "{}/_matrix/client/v3/sync?timeout=0&filter={filter}",
            self.homeserver_url
        );
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.access_token)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let parsed: MatrixSyncResponse = self.parse_json_response(resp).await?;
        if parsed.next_batch.trim().is_empty() {
            return Err(ChannelError::Transport(
                "matrix initial sync response missing next_batch token".into(),
            ));
        }
        Ok(parsed.next_batch)
    }

    /// Long-poll incremental Matrix `/sync` starting after `since`, scoped strictly to `room_id`.
    pub async fn sync(
        &self,
        since: &str,
        timeout_ms: u64,
    ) -> Result<MatrixSyncBatch, ChannelError> {
        if since.trim().is_empty() {
            return Err(ChannelError::Transport(
                "matrix incremental sync requires a non-empty `since` token".into(),
            ));
        }
        let filter_json = json!({
            "presence": { "types": [] },
            "account_data": { "types": [] },
            "room": {
                "rooms": [&self.room_id],
                "ephemeral": { "types": [] },
                "state": { "types": [] },
                "timeline": { "types": ["m.room.message"], "limit": 50 }
            }
        })
        .to_string();
        let encoded_since = percent_encode(since);
        let encoded_filter = percent_encode(&filter_json);
        let url = format!(
            "{}/_matrix/client/v3/sync?timeout={timeout_ms}&since={encoded_since}&filter={encoded_filter}",
            self.homeserver_url
        );
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.access_token)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let parsed: MatrixSyncResponse = self.parse_json_response(resp).await?;
        if parsed.next_batch.trim().is_empty() {
            return Err(ChannelError::Transport(
                "matrix sync response missing next_batch token".into(),
            ));
        }
        let events = parsed
            .rooms
            .join
            .get(&self.room_id)
            .map_or_default(|joined| joined.timeline.events.clone());
        Ok(MatrixSyncBatch {
            next_batch: parsed.next_batch,
            events,
        })
    }

    async fn send_message(
        &self,
        text: &str,
        replace_event_id: Option<&str>,
    ) -> Result<String, ChannelError> {
        let encoded_room = percent_encode(&self.room_id);
        let txn_id = Uuid::new_v4();
        let url = format!(
            "{}/_matrix/client/v3/rooms/{encoded_room}/send/m.room.message/{txn_id}",
            self.homeserver_url
        );
        let scrubbed = truncate_chars(&self.redactor.redact(text), MAX_MATRIX_CONTENT_CHARS);
        // Use `m.notice` per the Matrix spec for bot output so single-account setups cannot
        // race `/sync` and self-trigger `m.text` command loops.
        let payload = if let Some(orig_id) = replace_event_id {
            json!({
                "msgtype": "m.notice",
                "body": format!("* {scrubbed}"),
                "m.new_content": {
                    "msgtype": "m.notice",
                    "body": scrubbed,
                },
                "m.relates_to": {
                    "rel_type": "m.replace",
                    "event_id": orig_id,
                }
            })
        } else {
            json!({
                "msgtype": "m.notice",
                "body": scrubbed,
            })
        };

        let resp = self
            .client
            .put(&url)
            .bearer_auth(&self.access_token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let sent: MatrixSendResponse = self.parse_json_response(resp).await?;
        self.record_sent_id(sent.event_id.clone()).await;
        Ok(sent.event_id)
    }

    async fn parse_json_response<T: for<'de> Deserialize<'de>>(
        &self,
        resp: reqwest::Response,
    ) -> Result<T, ChannelError> {
        let (status, body) =
            read_bounded_body(resp, MAX_HTTP_RESPONSE_BYTES, &self.redactor).await?;
        if !status.is_success() {
            let snippet = truncate_chars(&self.redactor.redact(&body), 256);
            return Err(ChannelError::Transport(format!(
                "matrix HTTP {}: {snippet}",
                status.as_u16()
            )));
        }
        serde_json::from_str(&body)
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[async_trait]
impl UiSurface for MatrixSurface {
    fn name(&self) -> &'static str {
        "matrix"
    }

    async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError> {
        let trimmed_title = title.trim();
        let text = if trimmed_title.is_empty() {
            body.to_owned()
        } else {
            format!("[{trimmed_title}]\n{body}")
        };
        let _ = self.send_message(&text, None).await?;
        Ok(())
    }

    async fn upsert_job_card(&self, job: &Job, detail: &str) -> Result<(), ChannelError> {
        let text = format!(
            "Job: {}\nID: {}\nStatus: {}\nSteps: {}\n{}",
            job.title,
            job.id,
            job.status.as_str(),
            job.step_count,
            detail
        );
        let existing_id = self.job_event_ids.lock().await.get(&job.id);
        if let Some(event_id) = existing_id {
            match self.send_message(&text, Some(&event_id)).await {
                Ok(_) => return Ok(()),
                Err(err) => {
                    debug!(job_id = %job.id, error = %err, "Matrix card edit failed; posting new card");
                }
            }
        }
        let new_id = self.send_message(&text, None).await?;
        self.job_event_ids.lock().await.insert(job.id, new_id);
        Ok(())
    }

    async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError> {
        let text = format!(
            "Approval Required ({})\nTool: {}\nJob: {}\nSummary: {}\nExpires: {}\nReply with /approve {} or /reject {} <reason>",
            req.risk_tier.as_str(),
            req.tool_name,
            req.job_id,
            req.summary,
            req.expires_at.to_rfc3339(),
            req.id,
            req.id
        );
        let _ = self.send_message(&text, None).await?;
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
struct MatrixSendResponse {
    #[serde(default)]
    event_id: String,
}

#[derive(Debug, Default, Deserialize)]
struct MatrixSyncResponse {
    #[serde(default)]
    next_batch: String,
    #[serde(default)]
    rooms: MatrixSyncRooms,
}

#[derive(Debug, Default, Deserialize)]
struct MatrixSyncRooms {
    #[serde(default)]
    join: HashMap<String, MatrixJoinedRoom>,
}

#[derive(Debug, Default, Deserialize)]
struct MatrixJoinedRoom {
    #[serde(default)]
    timeline: MatrixTimeline,
}

#[derive(Debug, Default, Deserialize)]
struct MatrixTimeline {
    #[serde(default)]
    events: Vec<MatrixRoomEvent>,
}

#[derive(Debug, Clone)]
pub struct MatrixSyncBatch {
    pub next_batch: String,
    pub events: Vec<MatrixRoomEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixRoomEvent {
    #[serde(default)]
    pub event_id: String,
    #[serde(rename = "type", default)]
    pub event_type: String,
    #[serde(default)]
    pub sender: String,
    #[serde(default)]
    pub content: MatrixEventContent,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixEventContent {
    #[serde(default)]
    pub msgtype: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(rename = "m.relates_to", default)]
    pub relates_to: Option<MatrixRelatesTo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixRelatesTo {
    #[serde(default)]
    pub rel_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_full_http_request;
    use chrono::Utc;
    use paw_core::{RiskTier, TrustLevel};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    type MockHttpResponse = (&'static str, Vec<(&'static str, &'static str)>, String);

    async fn spawn_mock_matrix(
        responses: Vec<MockHttpResponse>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        let handle = tokio::spawn(async move {
            for (status, extra_headers, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req_str = read_full_http_request(&mut stream).await;
                rec_clone.lock().await.push(req_str);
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
        (format!("http://{addr}"), recorded, handle)
    }

    #[test]
    fn matrix_drops_unauthorized_senders_rooms_non_text_and_edits() {
        let mx = MatrixSurface::new(
            "https://matrix.example.org",
            "syt_secret_token",
            "@owner:example.org",
            "!room:example.org",
            Redactor::new(["syt_secret_token".to_owned()]),
        );
        assert!(!format!("{mx:?}").contains("syt_secret_token"));

        let base_ev = MatrixRoomEvent {
            event_id: "$e1".into(),
            event_type: "m.room.message".into(),
            sender: "@owner:example.org".into(),
            content: MatrixEventContent {
                msgtype: Some("m.text".into()),
                body: Some("/jobs".into()),
                relates_to: None,
            },
        };
        assert_eq!(
            mx.extract_owner_command("!room:example.org", &base_ev),
            Some(OwnerCommand::Jobs)
        );
        assert_eq!(
            mx.extract_owner_command("!other:example.org", &base_ev),
            None
        );

        let mut stranger = base_ev.clone();
        stranger.sender = "@attacker:example.org".into();
        assert_eq!(
            mx.extract_owner_command("!room:example.org", &stranger),
            None
        );

        let mut notice = base_ev.clone();
        notice.content.msgtype = Some("m.notice".into());
        assert_eq!(mx.extract_owner_command("!room:example.org", &notice), None);

        let mut edit = base_ev;
        edit.content.relates_to = Some(MatrixRelatesTo {
            rel_type: Some("m.replace".into()),
        });
        assert_eq!(mx.extract_owner_command("!room:example.org", &edit), None);
    }

    #[tokio::test]
    async fn matrix_http_sends_m_notice_filters_sync_edits_cards_and_redacts() {
        let secret = "syt_ultra_secret_matrix_tok";
        let sync_body = json!({
            "next_batch": "s2",
            "rooms": {
                "join": {
                    "!paw:example.org": {
                        "timeline": {
                            "events": [
                                {
                                    "event_id": "$ev_owner",
                                    "type": "m.room.message",
                                    "sender": "@owner:example.org",
                                    "content": { "msgtype": "m.text", "body": "/brief" }
                                }
                            ]
                        }
                    }
                }
            }
        })
        .to_string();

        let (base, recorded, server) = spawn_mock_matrix(vec![
            ("200 OK", vec![], r#"{"event_id":"$card1"}"#.into()),
            ("200 OK", vec![], r#"{"event_id":"$card1_edit"}"#.into()),
            ("200 OK", vec![], r#"{"event_id":"$approve1"}"#.into()),
            ("200 OK", vec![], r#"{"next_batch":"s1/abc"}"#.into()),
            ("200 OK", vec![], sync_body),
            ("403 Forbidden", vec![], format!("denied {secret}")),
        ])
        .await;

        let mx = MatrixSurface::new(
            base,
            secret,
            "@owner:example.org",
            "!paw:example.org",
            Redactor::new([secret.to_owned()]),
        );

        let job = Job::new(format!("check {secret}"), TrustLevel::OwnerDirect);
        mx.upsert_job_card(&job, "started")
            .await
            .expect("first card");
        mx.upsert_job_card(&job, "done").await.expect("edit card");
        assert!(mx.was_sent_by_self("$card1").await);

        let approval = ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: "slack.post_message".into(),
            args_hash: "h".into(),
            summary: format!("post {secret}"),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: Utc::now(),
        };
        mx.send_approval_card(&approval).await.expect("approval");

        let token = mx.sync_initial_token().await.expect("initial sync");
        assert_eq!(token, "s1/abc");

        let batch = mx.sync(&token, 1000).await.expect("incremental sync");
        assert_eq!(batch.next_batch, "s2");
        assert_eq!(batch.events.len(), 1);
        assert_eq!(
            mx.extract_owner_command(mx.room_id(), &batch.events[0]),
            Some(OwnerCommand::Brief)
        );

        let err = mx
            .send_notification("t", "b")
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains(secret));
        assert!(err.contains("[REDACTED]"));

        let reqs = recorded.lock().await;
        assert!(
            reqs[0].starts_with(
                "PUT /_matrix/client/v3/rooms/%21paw%3Aexample.org/send/m.room.message/"
            )
        );
        let put_body = reqs[0].split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(!put_body.contains(secret));
        assert!(put_body.contains("[REDACTED]"));
        assert!(put_body.contains("\"msgtype\":\"m.notice\""));
        assert!(reqs[1].contains("\"m.replace\""));
        assert!(reqs[1].contains("\"msgtype\":\"m.notice\""));
        assert!(
            reqs[4].starts_with("GET /_matrix/client/v3/sync?timeout=1000&since=s1%2Fabc&filter=")
        );
        server.abort();
    }

    #[tokio::test]
    async fn matrix_rejects_empty_next_batch_redirects_and_oversized_responses() {
        let oversized = "x".repeat(MAX_HTTP_RESPONSE_BYTES + 128);
        let (base, _recorded, server) = spawn_mock_matrix(vec![
            ("200 OK", vec![], r#"{"next_batch":""}"#.into()),
            (
                "200 OK",
                vec![],
                r#"{"next_batch":"   ","rooms":{}}"#.into(),
            ),
            (
                "302 Found",
                vec![("Location", "http://169.254.169.254/latest")],
                String::new(),
            ),
            ("200 OK", vec![], oversized),
        ])
        .await;
        let mx = MatrixSurface::new(
            base,
            "syt_tok",
            "@owner:example.org",
            "!paw:example.org",
            Redactor::default(),
        );

        assert!(mx.sync_initial_token().await.is_err());
        assert!(mx.sync("", 1000).await.is_err());
        assert!(mx.sync("s1", 1000).await.is_err());
        assert!(mx.send_notification("t", "b").await.is_err());
        assert!(mx.sync("s1", 1000).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn matrix_send_notification_omits_empty_title_prefix() {
        let (base, recorded, server) =
            spawn_mock_matrix(vec![("200 OK", vec![], r#"{"event_id":"$ev10"}"#.into())]).await;
        let mx = MatrixSurface::new(
            base,
            "syt_tok",
            "@owner:example.org",
            "!paw:example.org",
            Redactor::default(),
        );

        mx.send_notification("   ", "Full reply body")
            .await
            .expect("send notification");

        let reqs = recorded.lock().await;
        let put_body = reqs[0].split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: serde_json::Value = serde_json::from_str(put_body).expect("json body");
        assert_eq!(parsed["body"], "Full reply body");
        server.abort();
    }
}

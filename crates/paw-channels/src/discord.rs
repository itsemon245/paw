use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{ApprovalRequest, Job, Redactor};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::commands::{OwnerCommand, parse_owner_command};
use crate::{
    BoundedCardMap, ChannelError, MAX_HTTP_RESPONSE_BYTES, UiSurface, build_no_redirect_client,
    read_bounded_body, truncate_chars,
};

const MAX_DISCORD_CONTENT_CHARS: usize = 1900;
const MAX_TRACKED_SENT_IDS: usize = 256;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Validate that a Discord snowflake ID consists of 1–22 ASCII digits.
pub fn is_valid_snowflake(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 22 && raw.bytes().all(|b| b.is_ascii_digit())
}

/// Discord Bot remote control surface restricted strictly to one verified
/// `owner_user_id` and `channel_id`.
pub struct DiscordSurface {
    api_base: String,
    bot_token: String,
    owner_user_id: String,
    channel_id: String,
    redactor: Redactor,
    client: reqwest::Client,
    job_message_ids: Arc<Mutex<BoundedCardMap>>,
    sent_message_ids: Arc<Mutex<VecDeque<String>>>,
}

impl fmt::Debug for DiscordSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordSurface")
            .field("api_base", &self.api_base)
            .field("bot_token", &"[REDACTED]")
            .field("owner_user_id", &self.owner_user_id)
            .field("channel_id", &self.channel_id)
            .finish_non_exhaustive()
    }
}

impl DiscordSurface {
    pub fn new(
        bot_token: impl Into<String>,
        owner_user_id: impl Into<String>,
        channel_id: impl Into<String>,
        api_base: impl Into<String>,
        redactor: Redactor,
    ) -> Self {
        Self {
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            bot_token: bot_token.into(),
            owner_user_id: owner_user_id.into(),
            channel_id: channel_id.into(),
            redactor,
            client: build_no_redirect_client(HTTP_TIMEOUT),
            job_message_ids: Arc::new(Mutex::new(BoundedCardMap::default())),
            sent_message_ids: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn owner_user_id(&self) -> &str {
        &self.owner_user_id
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// Filter an incoming Discord message against `channel_id`, `owner_user_id`, bot, and webhook flags.
    pub fn extract_owner_command(&self, msg: &DiscordMessage) -> Option<OwnerCommand> {
        if msg.author.bot || msg.webhook_id.is_some() {
            return None;
        }
        if msg.channel_id != self.channel_id {
            warn!(
                channel_id = %msg.channel_id,
                "ignoring Discord message from unauthorized channel"
            );
            return None;
        }
        if msg.author.id != self.owner_user_id {
            warn!(
                author_id = %msg.author.id,
                "ignoring Discord message from unauthorized user"
            );
            return None;
        }
        match parse_owner_command(&msg.content) {
            Ok(cmd) => Some(cmd),
            Err(err) => {
                debug!(error = %err, "ignoring unparseable Discord command");
                None
            }
        }
    }

    /// Check whether `message_id` was recently sent by this surface (prevents self-echo loops).
    pub async fn was_sent_by_self(&self, message_id: &str) -> bool {
        self.sent_message_ids
            .lock()
            .await
            .iter()
            .any(|id| id == message_id)
    }

    async fn record_sent_id(&self, id: String) {
        if !is_valid_snowflake(&id) {
            return;
        }
        let mut guard = self.sent_message_ids.lock().await;
        if guard.len() >= MAX_TRACKED_SENT_IDS {
            let _ = guard.pop_front();
        }
        guard.push_back(id);
    }

    /// Fetch the latest valid snowflake message ID so startup polling does not replay history.
    pub async fn seed_cursor(&self) -> Result<Option<String>, ChannelError> {
        let url = format!(
            "{}/channels/{}/messages?limit=1",
            self.api_base, self.channel_id
        );
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bot {}", self.bot_token))
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let messages: Vec<DiscordMessage> = self.parse_json_response(resp).await?;
        let Some(latest) = messages.into_iter().next() else {
            return Ok(None);
        };
        if !is_valid_snowflake(&latest.id) {
            return Err(ChannelError::Transport(
                "discord returned invalid snowflake message id during cursor seed".into(),
            ));
        }
        Ok(Some(latest.id))
    }

    /// Poll new Discord messages in chronological order after `after_message_id`.
    pub async fn poll_messages(
        &self,
        after_message_id: Option<&str>,
    ) -> Result<Vec<DiscordMessage>, ChannelError> {
        let mut url = format!(
            "{}/channels/{}/messages?limit=25",
            self.api_base, self.channel_id
        );
        if let Some(after) = after_message_id {
            if !is_valid_snowflake(after) {
                return Err(ChannelError::Transport(
                    "invalid Discord snowflake cursor passed to poll_messages".into(),
                ));
            }
            url.push_str("&after=");
            url.push_str(after);
        }
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bot {}", self.bot_token))
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let mut messages: Vec<DiscordMessage> = self.parse_json_response(resp).await?;
        // Discord returns newest-first; reverse so cursor advancement and dispatch are chronological.
        messages.reverse();
        Ok(messages)
    }

    async fn send_message(&self, text: &str) -> Result<String, ChannelError> {
        let url = format!("{}/channels/{}/messages", self.api_base, self.channel_id);
        let content = truncate_chars(&self.redactor.redact(text), MAX_DISCORD_CONTENT_CHARS);
        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bot {}", self.bot_token))
            .json(&json!({ "content": content }))
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let sent: DiscordSentMessage = self.parse_json_response(resp).await?;
        if !is_valid_snowflake(&sent.id) {
            return Err(ChannelError::Transport(
                "discord send_message response contained invalid snowflake id".into(),
            ));
        }
        self.record_sent_id(sent.id.clone()).await;
        Ok(sent.id)
    }

    async fn edit_message(&self, message_id: &str, text: &str) -> Result<(), ChannelError> {
        if !is_valid_snowflake(message_id) {
            return Err(ChannelError::Transport(
                "invalid Discord snowflake id for edit_message".into(),
            ));
        }
        let url = format!(
            "{}/channels/{}/messages/{message_id}",
            self.api_base, self.channel_id
        );
        let content = truncate_chars(&self.redactor.redact(text), MAX_DISCORD_CONTENT_CHARS);
        let resp = self
            .client
            .patch(&url)
            .header("Authorization", format!("Bot {}", self.bot_token))
            .json(&json!({ "content": content }))
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let _: DiscordSentMessage = self.parse_json_response(resp).await?;
        Ok(())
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
                "discord HTTP {}: {snippet}",
                status.as_u16()
            )));
        }
        serde_json::from_str(&body)
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))
    }
}

#[async_trait]
impl UiSurface for DiscordSurface {
    fn name(&self) -> &'static str {
        "discord"
    }

    async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError> {
        let trimmed_title = title.trim();
        let text = if trimmed_title.is_empty() {
            body.to_owned()
        } else {
            format!("**[{trimmed_title}]**\n{body}")
        };
        let _ = self.send_message(&text).await?;
        Ok(())
    }

    async fn upsert_job_card(&self, job: &Job, detail: &str) -> Result<(), ChannelError> {
        let text = format!(
            "Job: {}\nID: `{}`\nStatus: `{}`\nSteps: {}\n{}",
            job.title,
            job.id,
            job.status.as_str(),
            job.step_count,
            detail
        );
        let existing_id = self.job_message_ids.lock().await.get(&job.id);
        if let Some(msg_id) = existing_id {
            match self.edit_message(&msg_id, &text).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    debug!(job_id = %job.id, error = %err, "Discord card edit failed; posting new card");
                }
            }
        }
        let new_id = self.send_message(&text).await?;
        self.job_message_ids.lock().await.insert(job.id, new_id);
        Ok(())
    }

    async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError> {
        let text = format!(
            "**Approval Required ({})**\nTool: `{}`\nJob: `{}`\nSummary: {}\nExpires: {}\nReply with `/approve {}` or `/reject {} <reason>`",
            req.risk_tier.as_str(),
            req.tool_name,
            req.job_id,
            req.summary,
            req.expires_at.to_rfc3339(),
            req.id,
            req.id
        );
        let _ = self.send_message(&text).await?;
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
struct DiscordSentMessage {
    #[serde(default)]
    id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordMessage {
    pub id: String,
    pub channel_id: String,
    pub author: DiscordAuthor,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub webhook_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordAuthor {
    pub id: String,
    #[serde(default)]
    pub bot: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_full_http_request;
    use chrono::Utc;
    use paw_core::{RiskTier, TrustLevel};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use uuid::Uuid;

    type MockHttpResponse = (&'static str, Vec<(&'static str, &'static str)>, String);

    async fn spawn_mock_discord(
        responses: Vec<MockHttpResponse>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use std::fmt::Write as _;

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
        (format!("http://{addr}/api/v10"), recorded, handle)
    }

    #[test]
    fn discord_drops_bots_webhooks_strangers_and_wrong_channels() {
        let surface = DiscordSurface::new(
            "secret-bot-token",
            "111222333",
            "999888777",
            "https://discord.com/api/v10",
            Redactor::new(["secret-bot-token".to_owned()]),
        );
        assert!(!format!("{surface:?}").contains("secret-bot-token"));

        let base = DiscordMessage {
            id: "1001".into(),
            channel_id: "999888777".into(),
            author: DiscordAuthor {
                id: "111222333".into(),
                bot: false,
            },
            content: "/brief".into(),
            webhook_id: None,
        };
        assert_eq!(
            surface.extract_owner_command(&base),
            Some(OwnerCommand::Brief)
        );

        let mut bot_msg = base.clone();
        bot_msg.author.bot = true;
        assert_eq!(surface.extract_owner_command(&bot_msg), None);

        let mut webhook_msg = base.clone();
        webhook_msg.webhook_id = Some("77777".into());
        assert_eq!(surface.extract_owner_command(&webhook_msg), None);

        let mut wrong_user = base.clone();
        wrong_user.author.id = "555555555".into();
        assert_eq!(surface.extract_owner_command(&wrong_user), None);

        let mut wrong_channel = base;
        wrong_channel.channel_id = "444444444".into();
        assert_eq!(surface.extract_owner_command(&wrong_channel), None);
    }

    #[tokio::test]
    async fn discord_http_sends_edits_polls_chronologically_and_redacts() {
        let secret = "discord-super-secret-token";
        let poll_json = json!([
            {
                "id": "200",
                "channel_id": "999",
                "author": { "id": "111", "bot": false },
                "content": "/brief"
            },
            {
                "id": "199",
                "channel_id": "999",
                "author": { "id": "111", "bot": false },
                "content": "/jobs"
            }
        ])
        .to_string();
        let (base, recorded, server) = spawn_mock_discord(vec![
            ("200 OK", vec![], r#"{"id":"1001"}"#.into()),
            ("200 OK", vec![], r#"{"id":"1001"}"#.into()),
            ("200 OK", vec![], r#"{"id":"1002"}"#.into()),
            (
                "200 OK",
                vec![],
                r#"[{"id":"150","channel_id":"999","author":{"id":"111","bot":false},"content":"old"}]"#.into(),
            ),
            ("200 OK", vec![], poll_json),
            ("500 Internal Server Error", vec![], format!("leaked {secret}")),
        ])
        .await;

        let surface = DiscordSurface::new(
            secret,
            "111",
            "999",
            base,
            Redactor::new([secret.to_owned()]),
        );

        let job = Job::new(format!("deploy {secret}"), TrustLevel::OwnerDirect);
        surface.upsert_job_card(&job, "step 1").await.expect("post");
        surface
            .upsert_job_card(&job, "step 2")
            .await
            .expect("patch");
        assert!(surface.was_sent_by_self("1001").await);

        let approval = ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: "git.push".into(),
            args_hash: "abc".into(),
            summary: format!("push with {secret}"),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: Utc::now(),
        };
        surface
            .send_approval_card(&approval)
            .await
            .expect("approval");

        let cursor = surface.seed_cursor().await.expect("seed");
        assert_eq!(cursor.as_deref(), Some("150"));
        let polled = surface
            .poll_messages(cursor.as_deref())
            .await
            .expect("poll");
        assert_eq!(polled.len(), 2);
        assert_eq!(polled[0].id, "199");
        assert_eq!(polled[1].id, "200");

        let err = surface
            .send_notification("err", "body")
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains(secret));
        assert!(err.contains("[REDACTED]"));

        let reqs = recorded.lock().await;
        assert!(reqs[0].starts_with("POST /api/v10/channels/999/messages HTTP/1.1"));
        let post_body = reqs[0].split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(!post_body.contains(secret));
        assert!(post_body.contains("[REDACTED]"));
        assert!(reqs[1].starts_with("PATCH /api/v10/channels/999/messages/1001 HTTP/1.1"));
        assert!(
            reqs[4].starts_with("GET /api/v10/channels/999/messages?limit=25&after=150 HTTP/1.1")
        );
        server.abort();
    }

    #[tokio::test]
    async fn discord_rejects_redirects_oversized_responses_and_invalid_snowflakes() {
        let oversized = "x".repeat(MAX_HTTP_RESPONSE_BYTES + 128);
        let (base, _recorded, server) = spawn_mock_discord(vec![
            (
                "302 Found",
                vec![("Location", "http://169.254.169.254/latest")],
                String::new(),
            ),
            ("200 OK", vec![], oversized),
            ("200 OK", vec![], r#"{"id":"../evil"}"#.into()),
        ])
        .await;
        let surface = DiscordSurface::new("tok", "111", "999", base, Redactor::default());

        assert!(surface.poll_messages(Some("../inject")).await.is_err());
        assert!(surface.send_notification("t", "b").await.is_err());
        assert!(surface.seed_cursor().await.is_err());
        assert!(surface.send_notification("t", "b").await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn discord_send_notification_omits_empty_title_prefix() {
        let (base, recorded, server) =
            spawn_mock_discord(vec![("200 OK", vec![], r#"{"id":"1010"}"#.into())]).await;
        let surface = DiscordSurface::new("tok", "111", "999", base, Redactor::default());

        surface
            .send_notification("   ", "Full reply body")
            .await
            .expect("send notification");

        let reqs = recorded.lock().await;
        let post_body = reqs[0].split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: serde_json::Value = serde_json::from_str(post_body).expect("json body");
        assert_eq!(parsed["content"], "Full reply body");
        server.abort();
    }
}

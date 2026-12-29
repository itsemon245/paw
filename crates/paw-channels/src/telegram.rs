use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paw_core::{ApprovalRequest, Job, Redactor};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::commands::{OwnerCommand, parse_callback_action, parse_owner_command};
use crate::{
    BoundedCardMap, ChannelError, MAX_HTTP_RESPONSE_BYTES, UiSurface, build_no_redirect_client,
    read_bounded_body, truncate_chars,
};

const MAX_TELEGRAM_TEXT_CHARS: usize = 4000;
const TELEGRAM_HTTP_TIMEOUT: Duration = Duration::from_secs(45);

/// Telegram Bot remote control surface restricted strictly to one verified `owner_chat_id`.
pub struct TelegramSurface {
    api_base: String,
    owner_chat_id: i64,
    redactor: Redactor,
    client: reqwest::Client,
    job_message_ids: Arc<Mutex<BoundedCardMap>>,
    approval_message_ids: Arc<Mutex<BoundedCardMap>>,
}

impl fmt::Debug for TelegramSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramSurface")
            .field("api_base", &"[REDACTED]")
            .field("owner_chat_id", &self.owner_chat_id)
            .finish_non_exhaustive()
    }
}

impl TelegramSurface {
    pub fn new(bot_token: &str, owner_chat_id: i64, redactor: Redactor) -> Self {
        Self::from_api_base(
            format!("https://api.telegram.org/bot{bot_token}"),
            owner_chat_id,
            redactor,
        )
    }

    fn from_api_base(api_base: String, owner_chat_id: i64, redactor: Redactor) -> Self {
        Self {
            api_base,
            owner_chat_id,
            redactor,
            client: build_no_redirect_client(TELEGRAM_HTTP_TIMEOUT),
            job_message_ids: Arc::new(Mutex::new(BoundedCardMap::default())),
            approval_message_ids: Arc::new(Mutex::new(BoundedCardMap::default())),
        }
    }

    pub fn owner_chat_id(&self) -> i64 {
        self.owner_chat_id
    }

    /// Filter an incoming Telegram update against `owner_chat_id` before parsing any command.
    pub fn extract_owner_command(&self, update: &TelegramUpdate) -> Option<OwnerCommand> {
        self.extract_owner_action(update).map(|(cmd, _)| cmd)
    }

    /// Filter an incoming Telegram update against `owner_chat_id` and return `(command, callback_query_id)`.
    pub fn extract_owner_action(
        &self,
        update: &TelegramUpdate,
    ) -> Option<(OwnerCommand, Option<String>)> {
        if let Some(cb) = &update.callback_query {
            let chat_id = cb.message.as_ref().map(|m| m.chat.id)?;
            if chat_id != self.owner_chat_id {
                warn!(
                    chat_id,
                    "ignoring Telegram callback from unauthorized chat_id"
                );
                return None;
            }
            let data = cb.data.as_deref()?;
            return match parse_callback_action(data) {
                Ok(cmd) => Some((cmd, Some(cb.id.clone()))),
                Err(err) => {
                    debug!(error = %err, "ignoring unrecognized Telegram callback");
                    None
                }
            };
        }

        if let Some(msg) = &update.message {
            if msg.chat.id != self.owner_chat_id {
                warn!(
                    chat_id = msg.chat.id,
                    "ignoring Telegram message from unauthorized chat_id"
                );
                return None;
            }
            let text = msg.text.as_deref()?;
            return match parse_owner_command(text) {
                Ok(cmd) => Some((cmd, None)),
                Err(err) => {
                    debug!(error = %err, "ignoring unparseable Telegram command");
                    None
                }
            };
        }

        None
    }

    async fn parse_telegram_response<T: for<'de> Deserialize<'de> + Default>(
        &self,
        resp: reqwest::Response,
        fallback_err: &str,
    ) -> Result<Option<T>, ChannelError> {
        let (status, body) =
            read_bounded_body(resp, MAX_HTTP_RESPONSE_BYTES, &self.redactor).await?;
        let parsed: TelegramApiResponse<T> = serde_json::from_str(&body).map_err(|err| {
            if status.is_success() {
                ChannelError::Transport(self.redactor.redact(&err.to_string()))
            } else {
                let snippet = truncate_chars(&self.redactor.redact(&body), 256);
                ChannelError::Transport(format!("telegram HTTP {}: {snippet}", status.as_u16()))
            }
        })?;
        if !parsed.ok || !status.is_success() {
            return Err(ChannelError::Transport(
                self.redactor
                    .redact(parsed.description.as_deref().unwrap_or(fallback_err)),
            ));
        }
        Ok(parsed.result)
    }

    /// Register the bot's owner slash commands with Telegram (`setMyCommands`) for client autocomplete.
    pub async fn register_commands(&self) -> Result<(), ChannelError> {
        let url = format!("{}/setMyCommands", self.api_base);
        let payload = json!({
            "commands": [
                { "command": "status", "description": "Show daemon or job status" },
                { "command": "jobs", "description": "List recent jobs" },
                { "command": "logs", "description": "Show steps for a job" },
                { "command": "cancel", "description": "Cancel a running or queued job" },
                { "command": "steer", "description": "Add a steering note to a job" },
                { "command": "brief", "description": "Run a personalized briefing now" },
                { "command": "approve", "description": "Approve a pending action" },
                { "command": "reject", "description": "Reject a pending action" }
            ]
        });
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let _: Option<serde_json::Value> = self
            .parse_telegram_response(resp, "setMyCommands failed")
            .await?;
        Ok(())
    }

    /// Acknowledge an inline keyboard callback press so Telegram clears the button spinner.
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
    ) -> Result<(), ChannelError> {
        let url = format!("{}/answerCallbackQuery", self.api_base);
        let mut payload = json!({
            "callback_query_id": callback_query_id,
        });
        if let Some(note) = text {
            let scrubbed = self.redactor.redact(note);
            payload["text"] = json!(truncate_chars(&scrubbed, 180));
        }
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let _: Option<serde_json::Value> = self
            .parse_telegram_response(resp, "answerCallbackQuery failed")
            .await?;
        Ok(())
    }

    /// Fetch pending Telegram updates via long polling (`getUpdates`).
    pub async fn poll_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
    ) -> Result<Vec<TelegramUpdate>, ChannelError> {
        let url = format!("{}/getUpdates", self.api_base);
        let body = json!({
            "offset": offset,
            "timeout": timeout_secs,
            "allowed_updates": ["message", "callback_query"],
        });
        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let updates: Option<Vec<TelegramUpdate>> =
            self.parse_telegram_response(resp, "telegram error").await?;
        Ok(updates.unwrap_or_default())
    }

    async fn send_message(
        &self,
        text: &str,
        reply_markup: Option<serde_json::Value>,
    ) -> Result<i64, ChannelError> {
        let url = format!("{}/sendMessage", self.api_base);
        let scrubbed = truncate_chars(&self.redactor.redact(text), MAX_TELEGRAM_TEXT_CHARS);
        let mut payload = json!({
            "chat_id": self.owner_chat_id,
            "text": scrubbed,
        });
        if let Some(markup) = reply_markup {
            payload["reply_markup"] = markup;
        }
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let sent: Option<TelegramSentMessage> = self
            .parse_telegram_response(resp, "sendMessage failed")
            .await?;
        Ok(sent.map_or(0, |m| m.message_id))
    }

    async fn edit_message(&self, message_id: i64, text: &str) -> Result<(), ChannelError> {
        self.edit_message_inner(message_id, text, None).await
    }

    async fn edit_message_inner(
        &self,
        message_id: i64,
        text: &str,
        reply_markup: Option<serde_json::Value>,
    ) -> Result<(), ChannelError> {
        let url = format!("{}/editMessageText", self.api_base);
        let scrubbed = truncate_chars(&self.redactor.redact(text), MAX_TELEGRAM_TEXT_CHARS);
        let mut payload = json!({
            "chat_id": self.owner_chat_id,
            "message_id": message_id,
            "text": scrubbed,
        });
        if let Some(markup) = reply_markup {
            payload["reply_markup"] = markup;
        }
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let _: Option<serde_json::Value> = self
            .parse_telegram_response(resp, "editMessageText failed")
            .await?;
        Ok(())
    }

    async fn clear_reply_markup(&self, message_id: i64) -> Result<(), ChannelError> {
        let url = format!("{}/editMessageReplyMarkup", self.api_base);
        let payload = json!({
            "chat_id": self.owner_chat_id,
            "message_id": message_id,
            "reply_markup": { "inline_keyboard": [] },
        });
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let _: Option<serde_json::Value> = self
            .parse_telegram_response(resp, "editMessageReplyMarkup failed")
            .await?;
        Ok(())
    }
}

fn split_telegram_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut remaining = text;
    while !remaining.is_empty() {
        if remaining.chars().count() <= max_chars {
            chunks.push(remaining.to_owned());
            break;
        }
        let hard_split = remaining
            .char_indices()
            .nth(max_chars)
            .map_or(remaining.len(), |(idx, _)| idx);
        let window = &remaining[..hard_split];
        let min_preferred = hard_split / 2;
        let split_at = window
            .rfind('\n')
            .filter(|&pos| pos > 0 && pos >= min_preferred)
            .or_else(|| {
                window
                    .rfind(char::is_whitespace)
                    .filter(|&pos| pos > 0 && pos >= min_preferred)
            })
            .unwrap_or(hard_split);
        let (head, tail) = remaining.split_at(split_at);
        let trimmed_head = head.trim_end_matches(['\r', '\n', ' ', '\t']);
        if !trimmed_head.is_empty() {
            chunks.push(trimmed_head.to_owned());
        }
        remaining = tail.trim_start_matches(['\r', '\n', ' ', '\t']);
    }
    chunks
}

#[async_trait]
impl UiSurface for TelegramSurface {
    fn name(&self) -> &'static str {
        "telegram"
    }

    async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError> {
        let text = if title.trim().is_empty() {
            body.to_owned()
        } else {
            format!("[{title}]\n{body}")
        };
        let scrubbed = self.redactor.redact(&text);
        for chunk in split_telegram_chunks(&scrubbed, MAX_TELEGRAM_TEXT_CHARS) {
            let _ = self.send_message(&chunk, None).await?;
        }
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
        let existing_id = self
            .job_message_ids
            .lock()
            .await
            .get(&job.id)
            .and_then(|s| s.parse::<i64>().ok());
        if let Some(msg_id) = existing_id
            && self.edit_message(msg_id, &text).await.is_ok()
        {
            return Ok(());
        }
        let new_id = self.send_message(&text, None).await?;
        self.job_message_ids
            .lock()
            .await
            .insert(job.id, new_id.to_string());
        Ok(())
    }

    async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError> {
        let text = format!(
            "Approval Required ({})\nTool: {}\nJob: {}\nSummary: {}\nExpires: {}",
            req.risk_tier.as_str(),
            req.tool_name,
            req.job_id,
            req.summary,
            req.expires_at.to_rfc3339()
        );
        let markup = json!({
            "inline_keyboard": [[
                { "text": "Approve", "callback_data": format!("approve:{}", req.id) },
                { "text": "Reject", "callback_data": format!("reject:{}", req.id) }
            ]]
        });
        let msg_id = self.send_message(&text, Some(markup)).await?;
        if msg_id != 0 {
            self.approval_message_ids
                .lock()
                .await
                .insert(req.id, format!("{msg_id}\n{text}"));
        }
        Ok(())
    }

    async fn resolve_approval_card(
        &self,
        approval_id: uuid::Uuid,
        decision_label: &str,
    ) -> Result<(), ChannelError> {
        let Some(entry) = self.approval_message_ids.lock().await.remove(&approval_id) else {
            return Ok(());
        };
        let Some((id_str, original_text)) = entry.split_once('\n') else {
            return Ok(());
        };
        let Ok(msg_id) = id_str.parse::<i64>() else {
            return Ok(());
        };
        let updated = format!("{original_text}\nDecision: {decision_label}");
        let empty_markup = json!({ "inline_keyboard": [] });
        if self
            .edit_message_inner(msg_id, &updated, Some(empty_markup))
            .await
            .is_err()
        {
            self.clear_reply_markup(msg_id).await?;
        }
        Ok(())
    }

    async fn send_typing(&self) -> Result<(), ChannelError> {
        let url = format!("{}/sendChatAction", self.api_base);
        let payload = json!({
            "chat_id": self.owner_chat_id,
            "action": "typing",
        });
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let _: Option<serde_json::Value> = self
            .parse_telegram_response(resp, "sendChatAction failed")
            .await?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct TelegramApiResponse<T> {
    ok: bool,
    #[serde(default)]
    result: Option<T>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TelegramSentMessage {
    message_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub callback_query: Option<TelegramCallbackQuery>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramMessage {
    pub message_id: i64,
    pub chat: TelegramChat,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramChat {
    pub id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramCallbackQuery {
    pub id: String,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub data: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn unauthorized_chat_id_messages_and_callbacks_are_dropped() {
        let tg = TelegramSurface::new("dummy-token-value", 424_242, Redactor::default());
        assert!(!format!("{tg:?}").contains("dummy-token-value"));
        let id = Uuid::new_v4();

        let stranger_msg = TelegramUpdate {
            update_id: 1,
            message: Some(TelegramMessage {
                message_id: 10,
                chat: TelegramChat { id: 999_999 },
                text: Some("/jobs".into()),
            }),
            callback_query: None,
        };
        assert_eq!(tg.extract_owner_command(&stranger_msg), None);

        let stranger_cb = TelegramUpdate {
            update_id: 2,
            message: None,
            callback_query: Some(TelegramCallbackQuery {
                id: "cb1".into(),
                message: Some(TelegramMessage {
                    message_id: 11,
                    chat: TelegramChat { id: 999_999 },
                    text: None,
                }),
                data: Some(format!("approve:{id}")),
            }),
        };
        assert_eq!(tg.extract_owner_command(&stranger_cb), None);

        let owner_cb = TelegramUpdate {
            update_id: 3,
            message: None,
            callback_query: Some(TelegramCallbackQuery {
                id: "cb2".into(),
                message: Some(TelegramMessage {
                    message_id: 12,
                    chat: TelegramChat { id: 424_242 },
                    text: None,
                }),
                data: Some(format!("approve:{id}")),
            }),
        };
        assert_eq!(
            tg.extract_owner_command(&owner_cb),
            Some(OwnerCommand::Approve { approval_id: id })
        );
        assert_eq!(
            tg.extract_owner_action(&owner_cb),
            Some((
                OwnerCommand::Approve { approval_id: id },
                Some("cb2".into())
            ))
        );

        let owner_msg = TelegramUpdate {
            update_id: 4,
            message: Some(TelegramMessage {
                message_id: 13,
                chat: TelegramChat { id: 424_242 },
                text: Some("/brief".into()),
            }),
            callback_query: None,
        };
        assert_eq!(
            tg.extract_owner_action(&owner_msg),
            Some((OwnerCommand::Brief, None))
        );
    }

    async fn spawn_mock_telegram(
        responses: Vec<String>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);

        let handle = tokio::spawn(async move {
            for body in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req = crate::read_full_http_request(&mut stream).await;
                rec_clone.lock().await.push(req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}/bot-test"), recorded, handle)
    }

    #[test]
    fn split_telegram_chunks_preserves_full_text_across_boundaries() {
        assert_eq!(split_telegram_chunks("", 4000), Vec::<String>::new());
        assert_eq!(split_telegram_chunks("short", 4000), vec!["short"]);

        let para1 = "a".repeat(2500);
        let para2 = "b".repeat(2500);
        let combined = format!("{para1}\n{para2}");
        let chunks = split_telegram_chunks(&combined, MAX_TELEGRAM_TEXT_CHARS);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], para1);
        assert_eq!(chunks[1], para2);

        let unicode = "🦀".repeat(4005);
        let u_chunks = split_telegram_chunks(&unicode, MAX_TELEGRAM_TEXT_CHARS);
        assert_eq!(u_chunks.len(), 2);
        assert_eq!(u_chunks[0].chars().count(), 4000);
        assert_eq!(u_chunks[1].chars().count(), 5);
    }

    #[tokio::test]
    async fn telegram_approval_card_clears_inline_keyboard_on_resolution() {
        use chrono::Utc;
        use paw_core::RiskTier;

        let (base, recorded, server) = spawn_mock_telegram(vec![
            r#"{"ok":true,"result":{"message_id":777}}"#.into(),
            r#"{"ok":true,"result":true}"#.into(),
            r#"{"ok":true,"result":{"message_id":888}}"#.into(),
            r#"{"ok":false,"description":"Bad Request: message is not modified"}"#.into(),
            r#"{"ok":true,"result":true}"#.into(),
        ])
        .await;

        let tg = TelegramSurface::from_api_base(base, 424_242, Redactor::default());
        let req1 = ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: Uuid::new_v4(),
            tool_name: "slack.post_message".into(),
            args_hash: "h1".into(),
            summary: "post update".into(),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: Utc::now(),
        };
        tg.send_approval_card(&req1).await.expect("send card 1");
        tg.resolve_approval_card(req1.id, "Approved")
            .await
            .expect("resolve card 1");

        let req2 = ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: Uuid::new_v4(),
            tool_name: "worktree.push_branch".into(),
            args_hash: "h2".into(),
            summary: "push branch".into(),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: Utc::now(),
        };
        tg.send_approval_card(&req2).await.expect("send card 2");
        tg.resolve_approval_card(req2.id, "Rejected")
            .await
            .expect("resolve card 2 via fallback");

        let captured = recorded.lock().await;
        assert_eq!(captured.len(), 5);
        assert!(captured[0].starts_with("POST /bot-test/sendMessage HTTP/1.1"));
        assert!(captured[1].starts_with("POST /bot-test/editMessageText HTTP/1.1"));
        let edit_body: serde_json::Value =
            serde_json::from_str(captured[1].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
        assert_eq!(edit_body["message_id"], 777);
        assert!(
            edit_body["text"]
                .as_str()
                .unwrap_or("")
                .contains("Decision: Approved")
        );
        assert_eq!(edit_body["reply_markup"]["inline_keyboard"], json!([]));

        assert!(captured[3].starts_with("POST /bot-test/editMessageText HTTP/1.1"));
        assert!(captured[4].starts_with("POST /bot-test/editMessageReplyMarkup HTTP/1.1"));
        let fallback_body: serde_json::Value =
            serde_json::from_str(captured[4].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
        assert_eq!(fallback_body["message_id"], 888);
        assert_eq!(fallback_body["reply_markup"]["inline_keyboard"], json!([]));
        server.abort();
    }

    #[tokio::test]
    async fn telegram_send_notification_chunks_long_replies_without_empty_title_prefix() {
        let (base, recorded, server) = spawn_mock_telegram(vec![
            r#"{"ok":true,"result":{"message_id":101}}"#.into(),
            r#"{"ok":true,"result":{"message_id":102}}"#.into(),
        ])
        .await;

        let tg = TelegramSurface::from_api_base(base, 424_242, Redactor::default());
        let part_a = "A".repeat(2500);
        let part_b = "B".repeat(2500);
        let full = format!("{part_a}\n{part_b}");
        tg.send_notification("", &full)
            .await
            .expect("send chunked notification");

        let reqs = recorded.lock().await;
        assert_eq!(reqs.len(), 2);
        let body1: serde_json::Value =
            serde_json::from_str(reqs[0].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json1");
        let body2: serde_json::Value =
            serde_json::from_str(reqs[1].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json2");
        assert_eq!(body1["text"], part_a);
        assert_eq!(body2["text"], part_b);
        server.abort();
    }

    #[tokio::test]
    async fn telegram_register_commands_posts_owner_commands_and_redacts_token_on_error() {
        let (base, recorded, server) =
            spawn_mock_telegram(vec![r#"{"ok":true,"result":true}"#.into()]).await;

        let tg = TelegramSurface::from_api_base(base, 424_242, Redactor::default());
        tg.register_commands().await.expect("register commands");

        let reqs = recorded.lock().await;
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].starts_with("POST /bot-test/setMyCommands HTTP/1.1"));
        let body: serde_json::Value =
            serde_json::from_str(reqs[0].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
        let commands = body["commands"].as_array().expect("commands array");
        let names: Vec<&str> = commands
            .iter()
            .filter_map(|c| c["command"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "status", "jobs", "logs", "cancel", "steer", "brief", "approve", "reject"
            ]
        );
        for cmd in commands {
            let desc = cmd["description"].as_str().unwrap_or("");
            assert!(
                !desc.trim().is_empty(),
                "command description must not be empty: {cmd}"
            );
        }
        server.abort();

        // Bind then drop a local listener so the port refuses connections immediately without real network.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let closed_addr = closed_listener.local_addr().expect("addr");
        drop(closed_listener);

        let secret_token = "999888777:AAFakeBotSecretTokenForRedactionTest";
        let redactor = Redactor::new([secret_token.to_owned()]);
        let broken_tg = TelegramSurface::from_api_base(
            format!("http://{closed_addr}/bot{secret_token}"),
            424_242,
            redactor,
        );
        let err = broken_tg
            .register_commands()
            .await
            .expect_err("expected transport error on closed port");
        let msg = err.to_string();
        assert!(
            !msg.contains(secret_token),
            "bot token leaked in error: {msg}"
        );
        assert!(
            msg.contains("[REDACTED]"),
            "expected redacted marker in transport error: {msg}"
        );
    }

    #[tokio::test]
    async fn telegram_send_typing_posts_send_chat_action_with_typing() {
        let (base, recorded, server) =
            spawn_mock_telegram(vec![r#"{"ok":true,"result":true}"#.into()]).await;

        let tg = TelegramSurface::from_api_base(base, 424_242, Redactor::default());
        tg.send_typing().await.expect("send typing");

        let reqs = recorded.lock().await;
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].starts_with("POST /bot-test/sendChatAction HTTP/1.1"));
        let body: serde_json::Value =
            serde_json::from_str(reqs[0].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
        assert_eq!(body["chat_id"], 424_242);
        assert_eq!(body["action"], "typing");
        server.abort();
    }
}

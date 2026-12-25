use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use paw_core::{ApprovalRequest, Job, Redactor};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::commands::{OwnerCommand, parse_callback_action, parse_owner_command};
use crate::{ChannelError, UiSurface};

/// Telegram Bot remote control surface restricted strictly to one verified `owner_chat_id`.
pub struct TelegramSurface {
    api_base: String,
    owner_chat_id: i64,
    redactor: Redactor,
    client: reqwest::Client,
    job_message_ids: Arc<Mutex<HashMap<Uuid, i64>>>,
}

impl TelegramSurface {
    pub fn new(bot_token: &str, owner_chat_id: i64, redactor: Redactor) -> Self {
        Self {
            api_base: format!("https://api.telegram.org/bot{bot_token}"),
            owner_chat_id,
            redactor,
            client: reqwest::Client::new(),
            job_message_ids: Arc::new(Mutex::new(HashMap::new())),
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
            payload["text"] = json!(scrubbed.chars().take(180).collect::<String>());
        }
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let parsed: TelegramApiResponse<serde_json::Value> = resp
            .json()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        if !parsed.ok {
            return Err(ChannelError::Transport(
                self.redactor.redact(
                    parsed
                        .description
                        .as_deref()
                        .unwrap_or("answerCallbackQuery failed"),
                ),
            ));
        }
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

        let parsed: TelegramApiResponse<Vec<TelegramUpdate>> = resp
            .json()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        if !parsed.ok {
            return Err(ChannelError::Transport(
                self.redactor
                    .redact(parsed.description.as_deref().unwrap_or("telegram error")),
            ));
        }
        Ok(parsed.result.unwrap_or_default())
    }

    async fn send_message(
        &self,
        text: &str,
        reply_markup: Option<serde_json::Value>,
    ) -> Result<i64, ChannelError> {
        let url = format!("{}/sendMessage", self.api_base);
        let scrubbed = self.redactor.redact(text);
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
        let parsed: TelegramApiResponse<TelegramSentMessage> = resp
            .json()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        if !parsed.ok {
            return Err(ChannelError::Transport(
                self.redactor.redact(
                    parsed
                        .description
                        .as_deref()
                        .unwrap_or("sendMessage failed"),
                ),
            ));
        }
        Ok(parsed.result.map_or(0, |m| m.message_id))
    }

    async fn edit_message(&self, message_id: i64, text: &str) -> Result<(), ChannelError> {
        let url = format!("{}/editMessageText", self.api_base);
        let scrubbed = self.redactor.redact(text);
        let payload = json!({
            "chat_id": self.owner_chat_id,
            "message_id": message_id,
            "text": scrubbed,
        });
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        let parsed: TelegramApiResponse<serde_json::Value> = resp
            .json()
            .await
            .map_err(|e| ChannelError::Transport(self.redactor.redact(&e.to_string())))?;
        if !parsed.ok {
            return Err(ChannelError::Transport(
                self.redactor.redact(
                    parsed
                        .description
                        .as_deref()
                        .unwrap_or("editMessageText failed"),
                ),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl UiSurface for TelegramSurface {
    fn name(&self) -> &'static str {
        "telegram"
    }

    async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError> {
        let text = format!("[{title}]\n{body}");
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
        let existing_id = self.job_message_ids.lock().await.get(&job.id).copied();
        if let Some(msg_id) = existing_id
            && self.edit_message(msg_id, &text).await.is_ok()
        {
            return Ok(());
        }
        let new_id = self.send_message(&text, None).await?;
        self.job_message_ids.lock().await.insert(job.id, new_id);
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
        let _ = self.send_message(&text, Some(markup)).await?;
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

    #[test]
    fn unauthorized_chat_id_messages_and_callbacks_are_dropped() {
        let tg = TelegramSurface::new("dummy-token-value", 424_242, Redactor::default());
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
}

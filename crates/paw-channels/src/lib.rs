//! Surface-agnostic `UiSurface` contract, multi-surface `ChannelHub`, command parser,
//! and Telegram, Discord, and Matrix channel adapters.

pub mod commands;
pub mod discord;
pub mod matrix;
pub mod telegram;

use std::sync::Arc;

use async_trait::async_trait;
use paw_core::{ApprovalRequest, Job, Redactor};
use thiserror::Error;
use tracing::warn;

pub use commands::{OwnerCommand, parse_callback_action, parse_owner_command};
pub use discord::{DiscordAuthor, DiscordMessage, DiscordSurface};
pub use matrix::{MatrixRoomEvent, MatrixSurface, MatrixSyncBatch};
pub use telegram::{TelegramSurface, TelegramUpdate};

#[derive(Debug, Error)]
pub enum ChannelError {
    #[error("channel `{0}` is not enabled")]
    Disabled(String),
    #[error("channel transport error: {0}")]
    Transport(String),
}

/// Canonical interface implemented by every interaction surface (Telegram, Matrix, Discord,
/// local CLI, future Android companion app, and Wayland overlay HUD).
#[async_trait]
pub trait UiSurface: Send + Sync {
    fn name(&self) -> &'static str;
    async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError>;
    async fn upsert_job_card(&self, job: &Job, detail: &str) -> Result<(), ChannelError>;
    async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError>;
    async fn resolve_approval_card(
        &self,
        _approval_id: uuid::Uuid,
        _decision_label: &str,
    ) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send_typing(&self) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// Multi-surface fan-out hub coordinating redacted notifications, live job cards, and approvals.
#[derive(Default)]
pub struct ChannelHub {
    surfaces: Vec<Arc<dyn UiSurface>>,
    redactor: Redactor,
}

impl ChannelHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_redactor(redactor: Redactor) -> Self {
        Self {
            surfaces: Vec::new(),
            redactor,
        }
    }

    pub fn register(&mut self, surface: Arc<dyn UiSurface>) {
        self.surfaces.push(surface);
    }

    pub fn active_surface_names(&self) -> Vec<String> {
        self.surfaces.iter().map(|s| s.name().to_owned()).collect()
    }

    pub async fn notify_all(&self, title: &str, body: &str) {
        let scrubbed_title = self.redactor.redact(title);
        let scrubbed_body = self.redactor.redact(body);
        for surface in &self.surfaces {
            if let Err(err) = surface
                .send_notification(&scrubbed_title, &scrubbed_body)
                .await
            {
                warn!(surface = surface.name(), error = %err, "notification delivery failed");
            }
        }
    }

    pub async fn broadcast_job_card(&self, job: &Job, detail: &str) {
        let mut scrubbed_job = job.clone();
        scrubbed_job.title = self.redactor.redact(&job.title);
        let scrubbed_detail = self.redactor.redact(detail);
        for surface in &self.surfaces {
            if let Err(err) = surface
                .upsert_job_card(&scrubbed_job, &scrubbed_detail)
                .await
            {
                warn!(surface = surface.name(), job_id = %job.id, error = %err, "job card update failed");
            }
        }
    }

    pub async fn broadcast_approval_card(&self, req: &ApprovalRequest) {
        let mut scrubbed_req = req.clone();
        scrubbed_req.summary = self.redactor.redact(&req.summary);
        for surface in &self.surfaces {
            if let Err(err) = surface.send_approval_card(&scrubbed_req).await {
                warn!(surface = surface.name(), approval_id = %req.id, error = %err, "approval card delivery failed");
            }
        }
    }

    pub async fn broadcast_approval_resolved(&self, approval_id: uuid::Uuid, decision_label: &str) {
        let scrubbed_decision = self.redactor.redact(decision_label);
        for surface in &self.surfaces {
            if let Err(err) = surface
                .resolve_approval_card(approval_id, &scrubbed_decision)
                .await
            {
                warn!(
                    surface = surface.name(),
                    approval_id = %approval_id,
                    error = %err,
                    "approval card resolution update failed"
                );
            }
        }
    }

    pub async fn broadcast_typing(&self) {
        for surface in &self.surfaces {
            if let Err(err) = surface.send_typing().await {
                warn!(surface = surface.name(), error = %err, "typing indicator delivery failed");
            }
        }
    }
}

pub(crate) const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TRACKED_CARDS: usize = 512;

#[derive(Default)]
pub(crate) struct BoundedCardMap {
    map: std::collections::HashMap<uuid::Uuid, String>,
    order: std::collections::VecDeque<uuid::Uuid>,
}

impl BoundedCardMap {
    pub(crate) fn get(&self, key: &uuid::Uuid) -> Option<String> {
        self.map.get(key).cloned()
    }

    pub(crate) fn insert(&mut self, key: uuid::Uuid, value: String) {
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = value;
            return;
        }
        if self.map.len() >= MAX_TRACKED_CARDS
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key);
        self.map.insert(key, value);
    }

    pub(crate) fn remove(&mut self, key: &uuid::Uuid) -> Option<String> {
        let removed = self.map.remove(key);
        if removed.is_some() {
            self.order.retain(|existing| existing != key);
        }
        removed
    }
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

pub(crate) fn build_no_redirect_client(timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub(crate) async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    redactor: &Redactor,
) -> Result<(reqwest::StatusCode, String), ChannelError> {
    let status = resp.status();
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(ChannelError::Transport(format!(
            "upstream response Content-Length ({len} bytes) exceeded {max_bytes}-byte cap"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ChannelError::Transport(redactor.redact(&e.to_string())))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ChannelError::Transport(format!(
                "upstream response exceeded {max_bytes}-byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((status, String::from_utf8_lossy(&buf).into_owned()))
}

#[cfg(test)]
pub(crate) async fn read_full_http_request(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;

    let mut data = Vec::new();
    let mut chunk = [0_u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return String::from_utf8_lossy(&data).into_owned();
        }
        data.extend_from_slice(&chunk[..n]);
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers_str = String::from_utf8_lossy(&data[..header_end]);
    let content_len: usize = headers_str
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
    String::from_utf8_lossy(&data).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use paw_core::{RiskTier, TrustLevel};
    use tokio::sync::Mutex;
    use uuid::Uuid;

    struct FakeSurface {
        label: &'static str,
        seen: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl UiSurface for FakeSurface {
        fn name(&self) -> &'static str {
            self.label
        }

        async fn send_notification(&self, title: &str, body: &str) -> Result<(), ChannelError> {
            self.seen
                .lock()
                .await
                .push(format!("{}:notify:{title}:{body}", self.label));
            Ok(())
        }

        async fn upsert_job_card(&self, job: &Job, detail: &str) -> Result<(), ChannelError> {
            self.seen
                .lock()
                .await
                .push(format!("{}:job:{}:{detail}", self.label, job.title));
            Ok(())
        }

        async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError> {
            self.seen.lock().await.push(format!(
                "{}:approve:{}:{}",
                self.label, req.tool_name, req.summary
            ));
            Ok(())
        }
    }

    #[tokio::test]
    async fn channel_hub_fans_out_to_all_registered_surfaces_with_redaction() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let redactor = Redactor::new(["ultra-secret-bot-key".to_owned()]);
        let mut hub = ChannelHub::with_redactor(redactor);
        hub.register(Arc::new(FakeSurface {
            label: "telegram",
            seen: Arc::clone(&log),
        }));
        hub.register(Arc::new(FakeSurface {
            label: "android",
            seen: Arc::clone(&log),
        }));

        let job = Job::new(
            "morning brief ultra-secret-bot-key",
            TrustLevel::SystemInternal,
        );
        hub.notify_all("alert", "token=ultra-secret-bot-key").await;
        hub.broadcast_job_card(&job, "running with ultra-secret-bot-key")
            .await;
        hub.broadcast_approval_card(&ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: "git.push".into(),
            args_hash: "h".into(),
            summary: "push ultra-secret-bot-key".into(),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: Utc::now(),
        })
        .await;

        let entries = log.lock().await;
        assert_eq!(entries.len(), 6);
        for entry in entries.iter() {
            assert!(!entry.contains("ultra-secret-bot-key"));
            assert!(entry.contains("[REDACTED]"));
        }
    }
}

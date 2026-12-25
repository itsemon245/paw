//! Surface-agnostic `UiSurface` contract, multi-surface `ChannelHub`, command parser,
//! and Telegram Bot adapter.

pub mod commands;
pub mod telegram;

use std::sync::Arc;

use async_trait::async_trait;
use paw_core::{ApprovalRequest, Job, Redactor};
use thiserror::Error;
use tracing::warn;

pub use commands::{OwnerCommand, parse_callback_action, parse_owner_command};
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

//! Surface-agnostic `UiSurface` contract, multi-surface `ChannelHub`, command parser,
//! and Telegram Bot adapter.

pub mod commands;
pub mod telegram;

use std::sync::Arc;

use async_trait::async_trait;
use paw_core::{ApprovalRequest, Job};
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

/// Multi-surface fan-out hub coordinating notifications, live job cards, and approvals.
#[derive(Default)]
pub struct ChannelHub {
    surfaces: Vec<Arc<dyn UiSurface>>,
}

impl ChannelHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, surface: Arc<dyn UiSurface>) {
        self.surfaces.push(surface);
    }

    pub fn active_surface_names(&self) -> Vec<String> {
        self.surfaces.iter().map(|s| s.name().to_owned()).collect()
    }

    pub async fn notify_all(&self, title: &str, body: &str) {
        for surface in &self.surfaces {
            if let Err(err) = surface.send_notification(title, body).await {
                warn!(surface = surface.name(), error = %err, "notification delivery failed");
            }
        }
    }

    pub async fn broadcast_job_card(&self, job: &Job, detail: &str) {
        for surface in &self.surfaces {
            if let Err(err) = surface.upsert_job_card(job, detail).await {
                warn!(surface = surface.name(), job_id = %job.id, error = %err, "job card update failed");
            }
        }
    }

    pub async fn broadcast_approval_card(&self, req: &ApprovalRequest) {
        for surface in &self.surfaces {
            if let Err(err) = surface.send_approval_card(req).await {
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

        async fn send_notification(&self, title: &str, _body: &str) -> Result<(), ChannelError> {
            self.seen
                .lock()
                .await
                .push(format!("{}:notify:{title}", self.label));
            Ok(())
        }

        async fn upsert_job_card(&self, job: &Job, _detail: &str) -> Result<(), ChannelError> {
            self.seen
                .lock()
                .await
                .push(format!("{}:job:{}", self.label, job.title));
            Ok(())
        }

        async fn send_approval_card(&self, req: &ApprovalRequest) -> Result<(), ChannelError> {
            self.seen
                .lock()
                .await
                .push(format!("{}:approve:{}", self.label, req.tool_name));
            Ok(())
        }
    }

    #[tokio::test]
    async fn channel_hub_fans_out_to_all_registered_surfaces() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut hub = ChannelHub::new();
        hub.register(Arc::new(FakeSurface {
            label: "telegram",
            seen: Arc::clone(&log),
        }));
        hub.register(Arc::new(FakeSurface {
            label: "android",
            seen: Arc::clone(&log),
        }));

        let job = Job::new("morning brief", TrustLevel::SystemInternal);
        hub.broadcast_job_card(&job, "running").await;
        hub.broadcast_approval_card(&ApprovalRequest {
            id: Uuid::new_v4(),
            job_id: job.id,
            tool_name: "git.push".into(),
            args_hash: "h".into(),
            summary: "push".into(),
            risk_tier: RiskTier::Tier2ExternalEffect,
            expires_at: Utc::now(),
        })
        .await;

        let entries = log.lock().await;
        assert_eq!(entries.len(), 4);
        assert!(entries.contains(&"telegram:job:morning brief".to_owned()));
        assert!(entries.contains(&"android:job:morning brief".to_owned()));
        assert!(entries.contains(&"telegram:approve:git.push".to_owned()));
        assert!(entries.contains(&"android:approve:git.push".to_owned()));
    }
}

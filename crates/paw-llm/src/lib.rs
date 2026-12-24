//! Unified brain router supporting CLI executors (`agy`, `claude`) and HTTP
//! model providers (frontier APIs and local OpenAI-compatible servers).
//! Implemented in Milestone 1.2.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum BrainError {
    #[error("no backend configured for profile `{0}`")]
    UnknownProfile(String),
}

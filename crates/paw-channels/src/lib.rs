//! Surface-agnostic `UiSurface` contract and multi-surface `ChannelHub`.
//! Telegram Bot and additional surfaces are implemented in Milestone 1.2.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ChannelError {
    #[error("channel `{0}` is not enabled")]
    Disabled(String),
}

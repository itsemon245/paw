//! Durable local SQLite persistence for events, jobs, approvals, and memory.
//! Implemented in Milestone 1.1.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store not yet initialized")]
    Uninitialized,
}

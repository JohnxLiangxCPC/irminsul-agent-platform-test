//! Shared identifiers, events, error codes and wire types.
pub use uuid::Uuid;
pub mod catalog;
pub mod compatibility;
pub mod pr;

/// Authorized task projection. Only a committed completion carries content.
#[derive(Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Submitted,
    Working,
    CancelRequested,
    Completed(String),
    /// Terminal private workflow hold. No result or automatic resume.
    ReviewRequired,
    Failed,
    Cancelled,
    Unknown,
}
pub mod rollout;

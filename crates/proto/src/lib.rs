//! Shared contracts for Oops: validated IDs, event/command messages, and error categories.

mod command;
mod error;
mod event;
mod id;

pub use command::{ApprovalDecision, Command};
pub use error::ProtoError;
pub use event::{ApprovalRequest, Event, ToolKind};
pub use id::{SessionId, ToolCallId, TurnId};

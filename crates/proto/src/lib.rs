//! Shared contracts for Oops: validated IDs, configuration, event/command messages, journal entries, and error categories.

mod command;
mod config;
mod error;
mod event;
mod id;
mod journal;

pub use command::{ApprovalDecision, Command};
pub use config::{
    Config, ConfigLayer, DEFAULT_ANTHROPIC_BASE_URL, DEFAULT_ANTHROPIC_MODEL,
    DEFAULT_BASH_MAX_OUTPUT_BYTES, DEFAULT_BASH_TIMEOUT_SECS, DEFAULT_MAX_RESPONSE_BYTES,
    DEFAULT_MAX_RETRIES, DEFAULT_OPENAI_BASE_URL, DEFAULT_OPENAI_MODEL, DEFAULT_SYSTEM_PROMPT,
    DEFAULT_TIMEOUT_SECS, MAX_ALLOWED_RETRIES, MAX_INSTRUCTIONS_BYTES, ProviderKind,
    ProviderProfileLayer, ReasoningEffort, ResolvedProviderProfile, SecretString,
};
pub use error::ProtoError;
pub use event::{ApprovalRequest, Event, HistoryItem, TokenUsage, ToolKind};
pub use id::{EntryId, SessionId, ToolCallId, TurnId};
pub use journal::{JournalEntry, JournalPayload, RecordedToolCall};

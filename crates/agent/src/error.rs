use std::path::PathBuf;

use oops_proto::{ProtoError, SessionId};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("invalid workspace root: {path}")]
    InvalidWorkspaceRoot { path: PathBuf },

    #[error("failed to read config file `{path}`")]
    ConfigRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Raw TOML source input is stripped from `source` so secrets are never exposed.
    #[error("failed to parse config file `{path}`")]
    ConfigParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error(transparent)]
    ConfigValidation(#[from] ProtoError),

    /// Sanitized; omits local machine paths.
    #[error("invalid instructions file `{label}`: {reason}")]
    InvalidInstructions { label: &'static str, reason: String },

    #[error("session `{session_id}` not found")]
    SessionNotFound { session_id: SessionId },

    #[error("corrupted session journal for `{session_id}` at line {line}: {message}")]
    CorruptedJournal {
        session_id: SessionId,
        /// 1-based line number.
        line: usize,
        message: String,
    },

    #[error("session journal IO error at `{path}`")]
    JournalIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("unable to resolve sessions directory: neither XDG_DATA_HOME nor HOME is set")]
    SessionsDirUnavailable,

    /// Sanitized; omits API keys and secrets.
    #[error("provider error: {message}")]
    Provider { message: String },

    #[error("session has closed and can no longer accept commands")]
    SessionClosed,

    #[error("session task terminated unexpectedly")]
    SessionPanicked,
}

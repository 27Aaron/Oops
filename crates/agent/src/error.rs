use std::path::PathBuf;

use oops_proto::{ProtoError, SessionId};
use thiserror::Error;

/// Typed errors returned across the `oops-agent` public seam.
#[derive(Debug, Error)]
pub enum AgentError {
    /// Configured workspace root does not exist or is not a directory.
    #[error("invalid workspace root: {path}")]
    InvalidWorkspaceRoot {
        /// Path that failed validation.
        path: PathBuf,
    },

    /// Failed to read a configuration file from disk.
    #[error("failed to read config file `{path}`")]
    ConfigRead {
        /// Path of the unreadable configuration file.
        path: PathBuf,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },

    /// Failed to parse a TOML configuration file.
    #[error("failed to parse config file `{path}`")]
    ConfigParse {
        /// Path of the malformed configuration file.
        path: PathBuf,
        /// Underlying TOML parser error.
        #[source]
        source: toml::de::Error,
    },

    /// Configuration failed protocol/domain validation.
    #[error(transparent)]
    ConfigValidation(#[from] ProtoError),

    /// An `AGENTS.md` instruction file violated workspace safety, UTF-8, or file-type constraints.
    #[error("invalid instructions file `{label}`: {reason}")]
    InvalidInstructions {
        /// Stable non-sensitive label identifying the instruction layer.
        label: &'static str,
        /// Sanitized explanation without local machine paths.
        reason: String,
    },

    /// Requested session journal does not exist.
    #[error("session `{session_id}` not found")]
    SessionNotFound {
        /// Missing session identifier.
        session_id: SessionId,
    },

    /// Existing session journal could not be parsed or failed integrity checks.
    #[error("corrupted session journal for `{session_id}` at line {line}: {message}")]
    CorruptedJournal {
        /// Session identifier whose journal failed validation.
        session_id: SessionId,
        /// 1-based line number where corruption was detected.
        line: usize,
        /// Sanitized explanation of the integrity violation.
        message: String,
    },

    /// Filesystem IO error while creating, reading, or flushing a session journal.
    #[error("session journal IO error at `{path}`")]
    JournalIo {
        /// Journal file or directory path.
        path: PathBuf,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },

    /// Unable to resolve a default sessions directory from environment variables.
    #[error("unable to resolve sessions directory: neither XDG_DATA_HOME nor HOME is set")]
    SessionsDirUnavailable,

    /// Provider request, stream framing, timeout, or size limit failed.
    ///
    /// Messages are sanitized and must never include API keys or secrets.
    #[error("provider error: {message}")]
    Provider {
        /// Sanitized error description.
        message: String,
    },

    /// Attempted to send a command after the session actor has stopped.
    #[error("session has closed and can no longer accept commands")]
    SessionClosed,

    /// Background session actor panicked before terminating cleanly.
    #[error("session task terminated unexpectedly")]
    SessionPanicked,
}

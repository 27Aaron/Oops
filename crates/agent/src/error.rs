use std::path::PathBuf;

use oops_proto::{ProtoError, ProviderKind};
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

    /// Selected provider protocol is not implemented yet.
    #[error("provider `{provider:?}` is not supported yet")]
    UnsupportedProvider {
        /// Unimplemented provider variant.
        provider: ProviderKind,
    },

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

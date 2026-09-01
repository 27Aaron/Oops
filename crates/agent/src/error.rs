use std::io;

use thiserror::Error;

/// Typed errors returned across the `oops-agent` public seam.
#[derive(Debug, Error)]
pub enum AgentError {
    /// Configured workspace root does not exist, cannot be resolved, or is not a directory.
    #[error("invalid workspace root")]
    InvalidWorkspaceRoot {
        /// Underlying filesystem validation error.
        #[source]
        source: io::Error,
    },

    /// Attempted to start a session without an active Tokio runtime context.
    #[error("no active Tokio runtime available to start session")]
    RuntimeUnavailable,

    /// Attempted to send a command after the session actor has stopped.
    #[error("session has closed and can no longer accept commands")]
    SessionClosed,

    /// Background session actor panicked before terminating cleanly.
    #[error("session task terminated unexpectedly")]
    SessionPanicked,
}

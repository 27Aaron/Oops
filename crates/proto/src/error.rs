use thiserror::Error;

/// Errors produced when validating protocol primitives.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    /// An identifier was empty, a relative path segment, or contained forbidden characters.
    #[error(
        "invalid {kind} identifier: must be non-empty, not '.' or '..', and contain no whitespace, control characters, or path separators"
    )]
    InvalidId {
        /// Human-readable identifier kind (e.g. `session`, `turn`, `tool_call`).
        kind: &'static str,
    },
}

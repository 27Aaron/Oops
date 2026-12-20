use thiserror::Error;

/// Errors produced when validating protocol primitives or configuration.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    /// An identifier was empty, `.`/`..`, or contained whitespace, control characters, or path separators.
    #[error(
        "invalid {kind} identifier: must be non-empty, not `.` or `..`, and contain no whitespace, control characters, or path separators"
    )]
    InvalidId {
        /// Human-readable identifier kind (e.g. `session`, `turn`, `tool_call`).
        kind: &'static str,
    },

    /// A configuration field failed domain validation.
    #[error("invalid configuration for `{field}`: {reason}")]
    InvalidConfig {
        /// Name of the invalid configuration field.
        field: &'static str,
        /// Sanitized explanation of why validation failed.
        reason: &'static str,
    },
}

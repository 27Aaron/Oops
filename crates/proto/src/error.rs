use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error(
        "invalid {kind} identifier: must be non-empty, not `.` or `..`, and contain no whitespace, control characters, or path separators"
    )]
    InvalidId { kind: &'static str },

    #[error("invalid configuration for `{field}`: {reason}")]
    InvalidConfig {
        field: &'static str,
        reason: &'static str,
    },
}

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Config,
    Auth,
    RateLimited,
    Network,
    Protocol,
    Tool,
    PermissionDenied,
    Cancelled,
    Io,
    Internal,
}

#[derive(Debug, Error)]
pub enum OopsError {
    #[error("config error: {0}")]
    Config(String),
    #[error("authentication error: {0}")]
    Auth(String),
    #[error("rate limited: {0}")]
    RateLimited(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("tool error: {0}")]
    Tool(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl OopsError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Config(_) => ErrorCode::Config,
            Self::Auth(_) => ErrorCode::Auth,
            Self::RateLimited(_) => ErrorCode::RateLimited,
            Self::Network(_) => ErrorCode::Network,
            Self::Protocol(_) => ErrorCode::Protocol,
            Self::Tool(_) => ErrorCode::Tool,
            Self::PermissionDenied(_) => ErrorCode::PermissionDenied,
            Self::Cancelled => ErrorCode::Cancelled,
            Self::Io(_) => ErrorCode::Io,
            Self::Internal(_) => ErrorCode::Internal,
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::RateLimited(_) | Self::Network(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_code_and_retryability_mapping() {
        let cases = [
            (OopsError::Config("c".into()), ErrorCode::Config, false),
            (OopsError::Auth("a".into()), ErrorCode::Auth, false),
            (
                OopsError::RateLimited("r".into()),
                ErrorCode::RateLimited,
                true,
            ),
            (OopsError::Network("n".into()), ErrorCode::Network, true),
            (OopsError::Protocol("p".into()), ErrorCode::Protocol, false),
            (OopsError::Tool("t".into()), ErrorCode::Tool, false),
            (
                OopsError::PermissionDenied("d".into()),
                ErrorCode::PermissionDenied,
                false,
            ),
            (OopsError::Cancelled, ErrorCode::Cancelled, false),
            (OopsError::Io("i".into()), ErrorCode::Io, false),
            (OopsError::Internal("x".into()), ErrorCode::Internal, false),
        ];

        for (err, expected_code, expected_retryable) in cases {
            assert_eq!(err.code(), expected_code);
            assert_eq!(err.is_retryable(), expected_retryable);
            assert!(!err.to_string().is_empty());

            let json = serde_json::to_string(&expected_code).unwrap();
            assert_eq!(
                serde_json::from_str::<ErrorCode>(&json).unwrap(),
                expected_code
            );
        }

        assert_eq!(
            serde_json::to_string(&ErrorCode::PermissionDenied).unwrap(),
            "\"permission_denied\""
        );
        assert_eq!(OopsError::Cancelled.to_string(), "cancelled");
    }
}

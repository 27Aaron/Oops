use std::time::Duration;

use oops_proto::{Event, OopsError, SecretString};
use reqwest::StatusCode;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::redact_secret;

pub(crate) const DEFAULT_RETRY_BASE_MS: u64 = 500;
const MAX_RETRY_DELAY_MS: u64 = 16_000;

pub(crate) struct AttemptError {
    pub error: OopsError,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
}

impl AttemptError {
    pub fn fatal(error: OopsError) -> Self {
        Self {
            error,
            retryable: false,
            retry_after_ms: None,
        }
    }

    pub fn retryable(error: OopsError, retry_after_ms: Option<u64>) -> Self {
        Self {
            error,
            retryable: true,
            retry_after_ms,
        }
    }
}

pub(crate) fn build_http_client() -> Result<reqwest::Client, OopsError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| OopsError::Network(format!("failed to build HTTP client: {err}")))
}

pub(crate) fn endpoint_with_v1(base_url: &str, suffix: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/{suffix}")
    } else {
        format!("{trimmed}/v1/{suffix}")
    }
}

pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|secs| secs.saturating_mul(1000).min(MAX_RETRY_DELAY_MS))
}

pub(crate) fn classify_http_error(
    status: StatusCode,
    body: &str,
    api_key: &SecretString,
    retry_after_ms: Option<u64>,
) -> AttemptError {
    let safe_body = redact_secret(body.trim(), api_key);
    let detail = if safe_body.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {safe_body}")
    };
    match status.as_u16() {
        401 | 403 => AttemptError::fatal(OopsError::Auth(detail)),
        429 | 529 => AttemptError::retryable(OopsError::RateLimited(detail), retry_after_ms),
        500..=599 => AttemptError::retryable(OopsError::Network(detail), retry_after_ms),
        _ => AttemptError::fatal(OopsError::Protocol(detail)),
    }
}

pub(crate) async fn run_with_retries<T, F, Fut>(
    max_retries: usize,
    retry_base_ms: u64,
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
    mut attempt_fn: F,
) -> Result<T, OopsError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, AttemptError>>,
{
    let mut attempt = 0usize;
    loop {
        match attempt_fn().await {
            Ok(resp) => return Ok(resp),
            Err(err) if err.retryable && attempt < max_retries => {
                attempt += 1;
                let shift = attempt.saturating_sub(1).min(10) as u32;
                let delay_ms = err.retry_after_ms.unwrap_or_else(|| {
                    retry_base_ms
                        .saturating_mul(1u64 << shift)
                        .min(MAX_RETRY_DELAY_MS)
                });
                let _ = events
                    .send(Event::RetryScheduled {
                        attempt,
                        max_attempts: max_retries,
                        delay_ms,
                        reason: err.error.to_string(),
                    })
                    .await;
                tokio::select! {
                    _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                }
            }
            Err(err) => return Err(err.error),
        }
    }
}

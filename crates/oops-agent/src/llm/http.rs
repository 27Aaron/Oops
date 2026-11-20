use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use oops_proto::{Event, OopsError, SecretString};
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::redact_secret;

pub(crate) const DEFAULT_RETRY_BASE_MS: u64 = 500;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const CONNECT_TIMEOUT_SECS: u64 = 30;
const READ_TIMEOUT_SECS: u64 = 120;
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
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .read_timeout(Duration::from_secs(READ_TIMEOUT_SECS))
        .build()
        .map_err(|err| OopsError::Network(format!("failed to build HTTP client: {err}")))
}

pub(crate) fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes <= 3 {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - 3;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&text[..end]);
    out.push_str("...");
    out
}

/// 响应体读取带取消监听、字节上限与密钥脱敏，避免异常大错误页阻塞或泄密。
pub(crate) async fn read_error_body(
    response: reqwest::Response,
    cancel: &CancellationToken,
    api_key: &SecretString,
    max_bytes: usize,
) -> Result<String, OopsError> {
    let mut stream = response.bytes_stream();
    // 预留少量余量，防止跨截断边界的多字节 UTF-8 或密钥片段被撕裂。
    let raw_limit = max_bytes.saturating_add(api_key.expose().len().clamp(4, 256));
    let mut buf = Vec::with_capacity(max_bytes.min(1024));

    loop {
        let next_chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(OopsError::Cancelled),
            chunk = stream.next() => chunk,
        };
        match next_chunk {
            Some(Ok(bytes)) => {
                let remaining = raw_limit.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = bytes.len().min(remaining);
                buf.extend_from_slice(&bytes[..take]);
                if buf.len() >= raw_limit {
                    break;
                }
            }
            Some(Err(_)) | None => break,
        }
    }

    let raw_text = String::from_utf8_lossy(&buf);
    let safe = redact_secret(raw_text.trim(), api_key);
    Ok(truncate_utf8(&safe, max_bytes))
}

pub(crate) fn endpoint_with_v1(base_url: &str, suffix: &str) -> String {
    let suffix = suffix.trim_start_matches('/');
    let (base_without_query, query) = match base_url.split_once('?') {
        Some((path, q)) => (path, Some(q)),
        None => (base_url, None),
    };
    let trimmed = base_without_query.trim_end_matches('/');
    let path_part = match trimmed.find("://") {
        Some(scheme_end) => {
            let rest = &trimmed[scheme_end + 3..];
            match rest.find('/') {
                Some(slash) => &rest[slash..],
                None => "",
            }
        }
        None => trimmed,
    };

    let has_version_prefix = path_part
        .split('/')
        .filter(|seg| !seg.is_empty())
        .rev()
        .take(2)
        .any(is_api_version_segment);

    let joined = if has_version_prefix {
        format!("{trimmed}/{suffix}")
    } else {
        format!("{trimmed}/v1/{suffix}")
    };

    match query {
        Some(q) if !q.is_empty() => format!("{joined}?{q}"),
        _ => joined,
    }
}

fn is_api_version_segment(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix('v') else {
        return false;
    };
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return false;
    }
    let tail = &rest[digits_len..];
    tail.is_empty()
        || tail
            .strip_prefix("beta")
            .or_else(|| tail.strip_prefix("alpha"))
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    parse_retry_after_at(headers, SystemTime::now())
}

fn parse_retry_after_at(headers: &reqwest::header::HeaderMap, now: SystemTime) -> Option<u64> {
    if let Some(raw) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        if let Ok(ms) = raw.parse::<u64>() {
            return Some(ms.min(MAX_RETRY_DELAY_MS));
        }
        if let Ok(ms_f) = raw.parse::<f64>()
            && ms_f.is_finite()
            && ms_f >= 0.0
        {
            return Some((ms_f.ceil() as u64).min(MAX_RETRY_DELAY_MS));
        }
    }

    let raw = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)?;
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs.saturating_mul(1000).min(MAX_RETRY_DELAY_MS));
    }
    let target = parse_http_date(raw)?;
    let ms = target
        .duration_since(now)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    Some(ms.min(MAX_RETRY_DELAY_MS))
}

fn parse_http_date(raw: &str) -> Option<SystemTime> {
    // 兼容 RFC 7231 IMF-fixdate / RFC 850 / ANSI C asctime 三种 HTTP-date 格式。
    let trimmed = raw.trim();
    if let Some((_, rest)) = trimmed.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        match parts.as_slice() {
            // IMF-fixdate: "06 Nov 1994 08:49:37 GMT"
            [day_s, mon_s, year_s, hms, "GMT"] => {
                let day: u32 = day_s.parse().ok()?;
                let month = parse_month(mon_s)?;
                let year: i64 = year_s.parse().ok()?;
                let (h, m, s) = parse_hms(hms)?;
                return to_system_time(year, month, day, h, m, s);
            }
            // RFC 850: "06-Nov-94 08:49:37 GMT"
            [date_s, hms, "GMT"] => {
                let mut segs = date_s.split('-');
                let day: u32 = segs.next()?.parse().ok()?;
                let month = parse_month(segs.next()?)?;
                let yy: i64 = segs.next()?.parse().ok()?;
                if segs.next().is_some() || !(0..=99).contains(&yy) {
                    return None;
                }
                let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
                let (h, m, s) = parse_hms(hms)?;
                return to_system_time(year, month, day, h, m, s);
            }
            _ => return None,
        }
    }

    // asctime: "Sun Nov  6 08:49:37 1994"
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if let [_dow, mon_s, day_s, hms, year_s] = parts.as_slice() {
        let month = parse_month(mon_s)?;
        let day: u32 = day_s.parse().ok()?;
        let (h, m, s) = parse_hms(hms)?;
        let year: i64 = year_s.parse().ok()?;
        return to_system_time(year, month, day, h, m, s);
    }
    None
}

fn parse_month(raw: &str) -> Option<u32> {
    match raw {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let s: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || h > 23 || m > 59 || s > 60 {
        return None;
    }
    Some((h, m, s.min(59)))
}

fn to_system_time(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<SystemTime> {
    if year < 1970 || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3600 + u64::from(minute) * 60 + u64::from(second))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

pub(crate) fn classify_send_error(err: &reqwest::Error, api_key: &SecretString) -> AttemptError {
    let msg = redact_secret(&err.to_string(), api_key);
    if err.is_builder() {
        AttemptError::fatal(OopsError::Config(format!("invalid HTTP request: {msg}")))
    } else {
        AttemptError::retryable(OopsError::Network(msg), None)
    }
}

pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn classify_error_code(
    code: Option<&str>,
    kind: Option<&str>,
    message: &str,
) -> OopsError {
    let tag = code.or(kind).unwrap_or("");
    let tag_lower = tag.to_ascii_lowercase();
    let detail = if tag.is_empty() {
        message.to_owned()
    } else if message.is_empty() {
        tag.to_owned()
    } else {
        format!("{tag}: {message}")
    };
    match tag_lower.as_str() {
        "authentication_error"
        | "permission_error"
        | "invalid_api_key"
        | "unauthorized"
        | "forbidden" => OopsError::Auth(detail),
        "rate_limit_error"
        | "rate_limit_exceeded"
        | "overloaded_error"
        | "insufficient_quota"
        | "too_many_requests" => OopsError::RateLimited(detail),
        "server_error" | "internal_error" | "api_error" | "timeout" | "service_unavailable" => {
            OopsError::Network(detail)
        }
        _ => OopsError::Protocol(detail),
    }
}

pub(crate) async fn validate_sse_response(
    response: reqwest::Response,
    cancel: &CancellationToken,
    api_key: &SecretString,
) -> Result<reqwest::Response, AttemptError> {
    let raw_ct = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let media_type = raw_ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media_type == "text/event-stream" {
        return Ok(response);
    }

    let ct_display = if raw_ct.is_empty() {
        "<missing>".to_owned()
    } else {
        raw_ct.to_owned()
    };
    let body = read_error_body(response, cancel, api_key, MAX_ERROR_BODY_BYTES)
        .await
        .map_err(AttemptError::fatal)?;

    if let Some(err) = parse_json_error_body(&body, api_key) {
        return Err(AttemptError::fatal(err));
    }

    let detail = if body.is_empty() {
        format!("unexpected Content-Type `{ct_display}` (expected text/event-stream)")
    } else {
        format!("unexpected Content-Type `{ct_display}` (expected text/event-stream): {body}")
    };
    Err(AttemptError::fatal(OopsError::Protocol(detail)))
}

pub(crate) fn parse_json_error_body(body: &str, api_key: &SecretString) -> Option<OopsError> {
    let val: Value = serde_json::from_str(body).ok()?;
    let err_val = val.get("error")?;
    match err_val {
        Value::Object(map) => {
            let kind = map.get("type").and_then(Value::as_str);
            let code_owned = map.get("code").and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
            let raw_msg = map.get("message").and_then(Value::as_str).unwrap_or(body);
            let safe_msg = truncate_utf8(&redact_secret(raw_msg, api_key), MAX_ERROR_BODY_BYTES);
            Some(classify_error_code(code_owned.as_deref(), kind, &safe_msg))
        }
        Value::String(msg) => {
            let safe_msg = truncate_utf8(&redact_secret(msg, api_key), MAX_ERROR_BODY_BYTES);
            Some(OopsError::Protocol(safe_msg))
        }
        _ => None,
    }
}

/// 校验工具入参必须是合法 JSON Object，避免截断或 `null` 污染会话历史。
pub(crate) fn validate_tool_input_json(raw: &str) -> Result<String, OopsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok("{}".to_owned());
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|err| OopsError::Protocol(format!("invalid tool_use input JSON: {err}")))?;
    if !val.is_object() {
        return Err(OopsError::Protocol(
            "tool_use input JSON must be a JSON object".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn classify_http_error(
    status: StatusCode,
    body: &str,
    api_key: &SecretString,
    retry_after_ms: Option<u64>,
) -> AttemptError {
    let safe_body = truncate_utf8(&redact_secret(body.trim(), api_key), MAX_ERROR_BODY_BYTES);
    let detail = if safe_body.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {safe_body}")
    };
    match status.as_u16() {
        401 | 403 => AttemptError::fatal(OopsError::Auth(detail)),
        408 => AttemptError::retryable(OopsError::Network(detail), retry_after_ms),
        429 | 529 => AttemptError::retryable(OopsError::RateLimited(detail), retry_after_ms),
        500..=599 => AttemptError::retryable(OopsError::Network(detail), retry_after_ms),
        _ => AttemptError::fatal(OopsError::Protocol(detail)),
    }
}

fn compute_backoff_ms(retry_base_ms: u64, attempt: usize, jitter_seed: u64) -> u64 {
    if retry_base_ms == 0 {
        return 0;
    }
    let shift = attempt.saturating_sub(1).min(10) as u32;
    let base = retry_base_ms
        .saturating_mul(1u64 << shift)
        .min(MAX_RETRY_DELAY_MS);
    let spread = (base / 7).max(1);
    let span = spread.saturating_mul(2).saturating_add(1);
    let offset = jitter_seed % span;
    base.saturating_sub(spread)
        .saturating_add(offset)
        .clamp(1, MAX_RETRY_DELAY_MS)
}

fn jitter_seed(attempt: usize) -> u64 {
    let time_mix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()) ^ d.as_secs().wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .unwrap_or(0);
    time_mix ^ (attempt as u64).wrapping_mul(0x517c_c1b7_2722_0a95)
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
                let delay_ms = err.retry_after_ms.unwrap_or_else(|| {
                    compute_backoff_ms(retry_base_ms, attempt, jitter_seed(attempt))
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

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn endpoint_with_v1_handles_versioned_paths_and_queries() {
        assert_eq!(
            endpoint_with_v1("https://api.openai.com", "chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint_with_v1("https://api.openai.com/", "responses"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            endpoint_with_v1("https://api.anthropic.com/v1/", "messages"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            endpoint_with_v1(
                "https://ark.cn-beijing.volces.com/api/v3",
                "chat/completions"
            ),
            "https://ark.cn-beijing.volces.com/api/v3/chat/completions"
        );
        assert_eq!(
            endpoint_with_v1("https://open.bigmodel.cn/api/paas/v4/", "chat/completions"),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        assert_eq!(
            endpoint_with_v1(
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "chat/completions"
            ),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(
            endpoint_with_v1(
                "https://proxy.example.com/openai?api-version=2024-06-01",
                "responses"
            ),
            "https://proxy.example.com/openai/v1/responses?api-version=2024-06-01"
        );
        assert_eq!(
            endpoint_with_v1(
                "https://proxy.example.com/api/v3?tenant=dev",
                "chat/completions"
            ),
            "https://proxy.example.com/api/v3/chat/completions?tenant=dev"
        );
    }

    #[test]
    fn parse_retry_after_supports_ms_seconds_and_http_dates() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after-ms", HeaderValue::from_static("1250"));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("9"));
        assert_eq!(parse_retry_after_at(&headers, UNIX_EPOCH), Some(1250));

        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("3"));
        assert_eq!(parse_retry_after_at(&headers, UNIX_EPOCH), Some(3000));

        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("999"));
        assert_eq!(
            parse_retry_after_at(&headers, UNIX_EPOCH),
            Some(MAX_RETRY_DELAY_MS)
        );

        // RFC 7231 example: Sun, 06 Nov 1994 08:49:37 GMT == unix 784_111_777
        let target = UNIX_EPOCH + Duration::from_secs(784_111_777);
        let now = target - Duration::from_secs(4);
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
        );
        assert_eq!(parse_retry_after_at(&headers, now), Some(4000));

        // Past date clamps to 0.
        assert_eq!(
            parse_retry_after_at(&headers, target + Duration::from_secs(10)),
            Some(0)
        );

        // RFC 850 and asctime formats.
        let mut rfc850 = HeaderMap::new();
        rfc850.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sunday, 06-Nov-94 08:49:37 GMT"),
        );
        assert_eq!(parse_retry_after_at(&rfc850, now), Some(4000));

        let mut asctime = HeaderMap::new();
        asctime.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun Nov  6 08:49:37 1994"),
        );
        assert_eq!(parse_retry_after_at(&asctime, now), Some(4000));
    }

    #[test]
    fn classify_http_error_maps_status_and_redacts() {
        let key = SecretString::new("sk-secret-999");

        let e401 = classify_http_error(StatusCode::UNAUTHORIZED, "bad sk-secret-999", &key, None);
        assert!(!e401.retryable);
        assert!(matches!(e401.error, OopsError::Auth(_)));
        assert!(!e401.error.to_string().contains("sk-secret-999"));

        let e408 = classify_http_error(StatusCode::REQUEST_TIMEOUT, "timeout", &key, Some(200));
        assert!(e408.retryable);
        assert_eq!(e408.retry_after_ms, Some(200));
        assert!(matches!(e408.error, OopsError::Network(_)));

        let e429 = classify_http_error(StatusCode::TOO_MANY_REQUESTS, "slow", &key, Some(1000));
        assert!(e429.retryable);
        assert!(matches!(e429.error, OopsError::RateLimited(_)));

        let e529 =
            classify_http_error(StatusCode::from_u16(529).unwrap(), "overloaded", &key, None);
        assert!(e529.retryable);
        assert!(matches!(e529.error, OopsError::RateLimited(_)));

        let e503 = classify_http_error(StatusCode::SERVICE_UNAVAILABLE, "down", &key, None);
        assert!(e503.retryable);
        assert!(matches!(e503.error, OopsError::Network(_)));

        let e400 = classify_http_error(StatusCode::BAD_REQUEST, "invalid", &key, None);
        assert!(!e400.retryable);
        assert!(matches!(e400.error, OopsError::Protocol(_)));
    }

    #[tokio::test]
    async fn classify_send_error_marks_builder_error_fatal() {
        let client = build_http_client().unwrap();
        let err = client.post("://not-a-valid-url").send().await.unwrap_err();
        assert!(err.is_builder());

        let attempt = classify_send_error(&err, &SecretString::new("sk-test"));
        assert!(!attempt.retryable);
        assert!(matches!(attempt.error, OopsError::Config(_)));
    }

    #[test]
    fn compute_backoff_ms_applies_bounded_jitter() {
        let low = compute_backoff_ms(500, 1, 0);
        let high = compute_backoff_ms(500, 1, u64::MAX);
        assert!((429..=571).contains(&low));
        assert!((429..=571).contains(&high));
        assert!(compute_backoff_ms(16_000, 5, 100) <= MAX_RETRY_DELAY_MS);
    }

    #[test]
    fn truncate_utf8_preserves_char_boundaries() {
        let text = "你好世界测试";
        let truncated = truncate_utf8(text, 10);
        assert!(truncated.len() <= 10);
        assert!(truncated.ends_with("..."));
        assert_eq!(truncated, "你好...");
    }

    #[tokio::test]
    async fn read_error_body_bounds_redacts_and_truncates_utf8() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = format!("错误 sk-secret-abc {}", "中".repeat(5000));
        let payload_len = payload.len();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\ncontent-length: {payload_len}\r\nconnection: close\r\n\r\n{payload}"
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let client = build_http_client().unwrap();
        let resp = client.get(format!("http://{addr}")).send().await.unwrap();
        let body = read_error_body(
            resp,
            &CancellationToken::new(),
            &SecretString::new("sk-secret-abc"),
            128,
        )
        .await
        .unwrap();

        assert!(body.len() <= 128);
        assert!(body.contains("[REDACTED]"));
        assert!(!body.contains("sk-secret-abc"));
        assert!(body.ends_with("..."));
    }

    #[tokio::test]
    async fn read_error_body_respects_cancellation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let header = "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 1000\r\nconnection: close\r\n\r\npart";
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = hold_rx.await;
        });

        let client = build_http_client().unwrap();
        let resp = client.get(format!("http://{addr}")).send().await.unwrap();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            trigger.cancel();
        });

        let err = read_error_body(resp, &cancel, &SecretString::new("sk-test"), 1024)
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Cancelled));
        let _ = hold_tx.send(());
    }

    #[test]
    fn validate_tool_input_json_accepts_objects_and_rejects_invalid() {
        assert_eq!(validate_tool_input_json("").unwrap(), "{}");
        assert_eq!(validate_tool_input_json("  ").unwrap(), "{}");
        assert_eq!(
            validate_tool_input_json(r#"{"path":"a.rs"}"#).unwrap(),
            r#"{"path":"a.rs"}"#
        );
        assert!(matches!(
            validate_tool_input_json("null"),
            Err(OopsError::Protocol(_))
        ));
        assert!(matches!(
            validate_tool_input_json("[1,2]"),
            Err(OopsError::Protocol(_))
        ));
        assert!(matches!(
            validate_tool_input_json(r#"{"path":"a.rs""#),
            Err(OopsError::Protocol(_))
        ));
    }
}

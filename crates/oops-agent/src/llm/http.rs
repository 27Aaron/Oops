use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use oops_proto::{Event, OopsError, SecretString};
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::ResolvedProviderConfig;
use crate::llm::redact_secret;
use crate::llm::sse::{SseFrame, SseParser};

const DEFAULT_RETRY_BASE_MS: u64 = 500;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const CONNECT_TIMEOUT_SECS: u64 = 30;
const READ_TIMEOUT_SECS: u64 = 120;
const MAX_RETRY_DELAY_MS: u64 = 16_000;

#[derive(Clone, Copy)]
pub(crate) enum TransportAuth {
    Bearer,
    Header {
        name: &'static str,
        extra_headers: &'static [(&'static str, &'static str)],
    },
}

pub(crate) trait SseFrameHandler: Send {
    type Output;

    fn handle_frame(
        &mut self,
        frame: SseFrame,
        api_key: &SecretString,
        events: &mpsc::Sender<Event>,
    ) -> impl Future<Output = Result<(), OopsError>> + Send;

    fn finalize(
        self,
        events: &mpsc::Sender<Event>,
    ) -> impl Future<Output = Result<Self::Output, OopsError>> + Send;
}

/// 统一处理 LLM 流式请求的 HTTP 发送、重试退避、取消、错误脱敏与 SSE 帧泵。
pub(crate) struct SseTransport {
    http: reqwest::Client,
    endpoint: String,
    api_key: SecretString,
    auth: TransportAuth,
    max_retries: usize,
    retry_base_ms: u64,
}

impl SseTransport {
    pub(crate) fn new(
        config: &ResolvedProviderConfig,
        endpoint_suffix: &str,
        auth: TransportAuth,
    ) -> Result<Self, OopsError> {
        Ok(Self {
            http: build_http_client()?,
            endpoint: endpoint_with_v1(&config.base_url, endpoint_suffix),
            api_key: config.api_key.clone(),
            auth,
            max_retries: config.max_retries,
            retry_base_ms: DEFAULT_RETRY_BASE_MS,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_retry_base_ms(mut self, retry_base_ms: u64) -> Self {
        self.retry_base_ms = retry_base_ms;
        self
    }

    pub(crate) async fn stream_sse<B, H, F>(
        &self,
        body: &B,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
        mut make_handler: F,
    ) -> Result<H::Output, OopsError>
    where
        B: Serialize + Sync,
        H: SseFrameHandler,
        F: FnMut() -> H,
    {
        run_with_retries(self.max_retries, self.retry_base_ms, events, cancel, || {
            let handler = make_handler();
            self.stream_once(body, events, cancel, handler)
        })
        .await
    }

    async fn stream_once<B, H>(
        &self,
        body: &B,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
        handler: H,
    ) -> Result<H::Output, AttemptError>
    where
        B: Serialize + Sync,
        H: SseFrameHandler,
    {
        let mut req = self.http.post(&self.endpoint);
        req = match self.auth {
            TransportAuth::Bearer => req.bearer_auth(self.api_key.expose()),
            TransportAuth::Header {
                name,
                extra_headers,
            } => {
                let mut r = req.header(name, self.api_key.expose());
                for &(k, v) in extra_headers {
                    r = r.header(k, v);
                }
                r
            }
        };

        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(AttemptError::fatal(OopsError::Cancelled)),
            res = req
                .header("accept", "text/event-stream")
                .json(body)
                .send() => {
                    res.map_err(|err| classify_send_error(&err, &self.api_key))?
                }
        };

        let status = response.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(response.headers());
            let body_text = read_error_body(response, cancel, &self.api_key, MAX_ERROR_BODY_BYTES)
                .await
                .map_err(AttemptError::fatal)?;
            return Err(classify_http_error(
                status,
                &body_text,
                &self.api_key,
                retry_after,
            ));
        }

        let response = validate_sse_response(response, cancel, &self.api_key).await?;

        // 发出流式帧后禁止重试，防止增量文本重复输出。
        self.consume_sse_stream(response, events, cancel, handler)
            .await
            .map_err(AttemptError::fatal)
    }

    async fn consume_sse_stream<H: SseFrameHandler>(
        &self,
        response: reqwest::Response,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
        mut handler: H,
    ) -> Result<H::Output, OopsError> {
        let mut byte_stream = response.bytes_stream();
        let mut parser = SseParser::default();

        loop {
            let next_chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                chunk = byte_stream.next() => chunk,
            };

            match next_chunk {
                Some(Ok(bytes)) => {
                    for frame in parser.push(&bytes)? {
                        handler.handle_frame(frame, &self.api_key, events).await?;
                    }
                }
                Some(Err(err)) => {
                    let msg = redact_secret(&err.to_string(), &self.api_key);
                    return Err(OopsError::Network(format!("stream read error: {msg}")));
                }
                None => {
                    for frame in parser.finish()? {
                        handler.handle_frame(frame, &self.api_key, events).await?;
                    }
                    break;
                }
            }
        }

        handler.finalize(events).await
    }
}

struct AttemptError {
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

fn build_http_client() -> Result<reqwest::Client, OopsError> {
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

/// 在取消监听与字节上限下读取错误响应体，并脱敏其中的密钥。
async fn read_error_body(
    response: reqwest::Response,
    cancel: &CancellationToken,
    api_key: &SecretString,
    max_bytes: usize,
) -> Result<String, OopsError> {
    let mut stream = response.bytes_stream();
    // 预留余量，防止截断边界撕裂多字节 UTF-8 或密钥片段。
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

fn endpoint_with_v1(base_url: &str, suffix: &str) -> String {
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

    // 仅检查末尾两段，避免给 /api/v3、/v1beta/openai 等端点重复拼接 /v1。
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

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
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
    // 兼容 RFC 7231（IMF-fixdate）、RFC 850 与 ANSI C asctime 三种 HTTP-date 格式。
    let trimmed = raw.trim();
    if let Some((_, rest)) = trimmed.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        match parts.as_slice() {
            // IMF-fixdate 格式，例如 "06 Nov 1994 08:49:37 GMT"
            [day_s, mon_s, year_s, hms, "GMT"] => {
                let day: u32 = day_s.parse().ok()?;
                let month = parse_month(mon_s)?;
                let year: i64 = year_s.parse().ok()?;
                let (h, m, s) = parse_hms(hms)?;
                return to_system_time(year, month, day, h, m, s);
            }
            // RFC 850 格式，例如 "06-Nov-94 08:49:37 GMT"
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

    // asctime 格式，例如 "Sun Nov  6 08:49:37 1994"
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
    // 允许 60 秒并钳位到 59，以兼容 HTTP-date 的闰秒表示。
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

/// Howard Hinnant 公历转 Unix 天数算法：把 1、2 月视为上一年末尾以简化闰日计算。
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

fn classify_send_error(err: &reqwest::Error, api_key: &SecretString) -> AttemptError {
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

async fn validate_sse_response(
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

/// 校验工具入参为合法 JSON Object，防止截断内容或 `null` 污染会话历史。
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

fn classify_http_error(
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
    // 按 ±base/7（约 ±14%）加入抖动，避免多客户端同时重试。
    let spread = (base / 7).max(1);
    let span = spread.saturating_mul(2).saturating_add(1);
    let offset = jitter_seed % span;
    base.saturating_sub(spread)
        .saturating_add(offset)
        .clamp(1, MAX_RETRY_DELAY_MS)
}

/// 用时间戳与重试次数做轻量哈希扰动，避免为退避抖动引入随机库依赖。
fn jitter_seed(attempt: usize) -> u64 {
    let time_mix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()) ^ d.as_secs().wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .unwrap_or(0);
    time_mix ^ (attempt as u64).wrapping_mul(0x517c_c1b7_2722_0a95)
}

async fn run_with_retries<T, F, Fut>(
    max_retries: usize,
    retry_base_ms: u64,
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
    mut attempt_fn: F,
) -> Result<T, OopsError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, AttemptError>>,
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
pub(crate) mod test_support {
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(crate) async fn spawn_mock_server<F, Fut>(handler: F) -> String
    where
        F: Fn(String, usize) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = String> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let counter = Arc::new(AtomicUsize::new(0));

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                let idx = counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let resp = handler(req, idx).await;
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        format!("http://{addr}")
    }

    pub(crate) async fn serve_single_http(raw_response: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(raw_response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    pub(crate) fn sse_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use oops_proto::ProviderKind;
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::test_support::{serve_single_http, spawn_mock_server, sse_response};
    use super::*;

    #[derive(Default)]
    struct CollectFrames {
        frames: Vec<SseFrame>,
        fail_on_frame: Option<String>,
    }

    impl SseFrameHandler for CollectFrames {
        type Output = Vec<SseFrame>;

        async fn handle_frame(
            &mut self,
            frame: SseFrame,
            _api_key: &SecretString,
            _events: &mpsc::Sender<Event>,
        ) -> Result<(), OopsError> {
            if let Some(msg) = self.fail_on_frame.take() {
                return Err(OopsError::Network(msg));
            }
            self.frames.push(frame);
            Ok(())
        }

        async fn finalize(self, _events: &mpsc::Sender<Event>) -> Result<Self::Output, OopsError> {
            Ok(self.frames)
        }
    }

    fn transport_config(
        base_url: String,
        api_key: &str,
        max_retries: usize,
    ) -> ResolvedProviderConfig {
        ResolvedProviderConfig {
            profile_name: None,
            provider: ProviderKind::OpenAiChat,
            base_url,
            model: "test-model".into(),
            max_tokens: 1024,
            context_window: 200_000,
            thinking: None,
            api_key: SecretString::new(api_key),
            credential_env_vars: Vec::new(),
            max_turns: 50,
            max_retries,
        }
    }

    #[tokio::test]
    async fn transport_sends_auth_headers_and_flushes_final_frame_on_eof() {
        let seen_reqs = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_reqs);
        let url = spawn_mock_server(move |req, _| {
            let seen = Arc::clone(&seen_clone);
            async move {
                seen.lock().await.push(req);
                // 省略结尾空行，验证 EOF 会触发 SseParser::finish()
                sse_response("event: delta\ndata: part1\n\nevent: done\ndata: tail")
            }
        })
        .await;

        let bearer = SseTransport::new(
            &transport_config(url.clone(), "sk-bearer", 0),
            "chat/completions",
            TransportAuth::Bearer,
        )
        .unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let frames = bearer
            .stream_sse(
                &serde_json::json!({"ok": true}),
                &tx,
                &CancellationToken::new(),
                CollectFrames::default,
            )
            .await
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].event.as_deref(), Some("delta"));
        assert_eq!(frames[0].data, "part1");
        assert_eq!(frames[1].event.as_deref(), Some("done"));
        assert_eq!(frames[1].data, "tail");

        let custom = SseTransport::new(
            &transport_config(url, "sk-header", 0),
            "messages",
            TransportAuth::Header {
                name: "x-api-key",
                extra_headers: &[("anthropic-version", "2023-06-01")],
            },
        )
        .unwrap();
        let _ = custom
            .stream_sse(
                &serde_json::json!({"ok": true}),
                &tx,
                &CancellationToken::new(),
                CollectFrames::default,
            )
            .await
            .unwrap();

        let reqs = seen_reqs.lock().await;
        assert!(reqs[0].starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-bearer")
        );
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("accept: text/event-stream")
        );

        assert!(reqs[1].starts_with("POST /v1/messages HTTP/1.1"));
        assert!(
            reqs[1]
                .to_ascii_lowercase()
                .contains("x-api-key: sk-header")
        );
        assert!(
            reqs[1]
                .to_ascii_lowercase()
                .contains("anthropic-version: 2023-06-01")
        );
    }

    #[tokio::test]
    async fn transport_retries_429_500_529_respects_retry_after_and_succeeds() {
        let url = spawn_mock_server(move |_, attempt| {
            let resp = match attempt {
                0 => "HTTP/1.1 429 Too Many Requests\r\nretry-after-ms: 5\r\ncontent-length: 4\r\nconnection: close\r\n\r\nslow".to_owned(),
                1 => "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom".to_owned(),
                2 => "HTTP/1.1 529 Overloaded\r\ncontent-length: 4\r\nconnection: close\r\n\r\nbusy".to_owned(),
                _ => sse_response("data: ok\n\n"),
            };
            async move { resp }
        })
        .await;

        let transport = SseTransport::new(
            &transport_config(url, "sk-test", 3),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap()
        .with_retry_base_ms(1);
        let (tx, mut rx) = mpsc::channel(16);

        let frames = transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &CancellationToken::new(),
                CollectFrames::default,
            )
            .await
            .unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "ok");

        let mut scheduled = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } = ev
            {
                scheduled.push((attempt, max_attempts, delay_ms));
            }
        }
        assert_eq!(scheduled.len(), 3);
        assert_eq!(scheduled[0], (1, 3, 5));
        assert_eq!(scheduled[1].0, 2);
        assert_eq!(scheduled[2].0, 3);
    }

    #[tokio::test]
    async fn transport_fails_after_exhausting_max_retries() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let url = spawn_mock_server(move |_, _| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            async move {
                "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 4\r\nconnection: close\r\n\r\ndown".to_owned()
            }
        })
        .await;

        let transport = SseTransport::new(
            &transport_config(url, "sk-test", 2),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap()
        .with_retry_base_ms(1);
        let (tx, _rx) = mpsc::channel(16);

        let err = transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &CancellationToken::new(),
                CollectFrames::default,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Network(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn transport_does_not_retry_auth_errors_and_redacts_secret() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let url = spawn_mock_server(move |_, _| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            let body = "invalid key sk-leaked-123";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            async move { resp }
        })
        .await;

        let transport = SseTransport::new(
            &transport_config(url, "sk-leaked-123", 3),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap()
        .with_retry_base_ms(1);
        let (tx, _rx) = mpsc::channel(8);

        let err = transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &CancellationToken::new(),
                CollectFrames::default,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Auth(_)));
        assert!(!err.to_string().contains("sk-leaked-123"));
        assert!(err.to_string().contains("[REDACTED]"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn transport_cancels_during_backoff_send_and_stream_read() {
        // 退避期取消
        let retry_url = spawn_mock_server(move |_, _| async move {
            "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 4\r\nconnection: close\r\n\r\nslow"
                .to_owned()
        })
        .await;
        let retry_transport = SseTransport::new(
            &transport_config(retry_url, "sk-test", 3),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap()
        .with_retry_base_ms(5_000);
        let (tx, mut rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            if let Some(Event::RetryScheduled { .. }) = rx.recv().await {
                trigger.cancel();
            }
        });
        let err = retry_transport
            .stream_sse(&serde_json::json!({}), &tx, &cancel, CollectFrames::default)
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Cancelled));

        // 发送阶段取消（响应头未到达）
        let send_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let send_addr = send_listener.local_addr().unwrap();
        let (hold_send_tx, hold_send_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = send_listener.accept().await {
                let mut buf = vec![0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = hold_send_rx.await;
            }
        });
        let send_transport = SseTransport::new(
            &transport_config(format!("http://{send_addr}"), "sk-test", 0),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap();
        let send_cancel = CancellationToken::new();
        let send_trigger = send_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            send_trigger.cancel();
        });
        let send_err = send_transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &send_cancel,
                CollectFrames::default,
            )
            .await
            .unwrap_err();
        assert!(matches!(send_err, OopsError::Cancelled));
        let _ = hold_send_tx.send(());

        // 流读取阶段取消
        let stream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream_addr = stream_listener.local_addr().unwrap();
        let (hold_stream_tx, hold_stream_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = stream_listener.accept().await {
                let mut buf = vec![0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = hold_stream_rx.await;
            }
        });
        let stream_transport = SseTransport::new(
            &transport_config(format!("http://{stream_addr}"), "sk-test", 0),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap();
        let stream_cancel = CancellationToken::new();
        let stream_trigger = stream_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stream_trigger.cancel();
        });
        let stream_err = stream_transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &stream_cancel,
                CollectFrames::default,
            )
            .await
            .unwrap_err();
        assert!(matches!(stream_err, OopsError::Cancelled));
        let _ = hold_stream_tx.send(());
    }

    #[tokio::test]
    async fn transport_rejects_non_sse_json_and_html_and_never_retries_after_stream_starts() {
        let json_body = r#"{"error":{"type":"rate_limit_error","message":"slow down sk-secret"}}"#;
        let json_resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            json_body.len(),
            json_body
        );
        let json_transport = SseTransport::new(
            &transport_config(serve_single_http(json_resp).await, "sk-secret", 2),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap()
        .with_retry_base_ms(1);
        let (tx, _rx) = mpsc::channel(8);
        let err = json_transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &CancellationToken::new(),
                CollectFrames::default,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::RateLimited(_)));
        assert!(!err.to_string().contains("sk-secret"));
        assert!(err.to_string().contains("[REDACTED]"));

        let html = "<html>bad gateway</html>";
        let html_resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            html.len(),
            html
        );
        let html_transport = SseTransport::new(
            &transport_config(serve_single_http(html_resp).await, "sk-test", 0),
            "chat/completions",
            TransportAuth::Bearer,
        )
        .unwrap();
        let html_err = html_transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &CancellationToken::new(),
                CollectFrames::default,
            )
            .await
            .unwrap_err();
        assert!(matches!(html_err, OopsError::Protocol(_)));
        assert!(html_err.to_string().contains("text/html"));

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let url = spawn_mock_server(move |_, _| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            async move { sse_response("data: first\n\n") }
        })
        .await;
        let stream_fail_transport = SseTransport::new(
            &transport_config(url, "sk-test", 3),
            "messages",
            TransportAuth::Bearer,
        )
        .unwrap()
        .with_retry_base_ms(1);
        let err = stream_fail_transport
            .stream_sse(
                &serde_json::json!({}),
                &tx,
                &CancellationToken::new(),
                || CollectFrames {
                    frames: Vec::new(),
                    fail_on_frame: Some("mid-stream boom".into()),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Network(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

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

        // RFC 7231 示例时间对应 Unix 时间戳 784_111_777
        let target = UNIX_EPOCH + Duration::from_secs(784_111_777);
        let now = target - Duration::from_secs(4);
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
        );
        assert_eq!(parse_retry_after_at(&headers, now), Some(4000));

        assert_eq!(
            parse_retry_after_at(&headers, target + Duration::from_secs(10)),
            Some(0)
        );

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

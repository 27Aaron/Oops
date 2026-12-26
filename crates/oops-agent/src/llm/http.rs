use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use oops_proto::{Event, OopsError, SecretString, ToolCallId};
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::ResolvedProviderConfig;
use crate::llm::redact_secret;
use crate::llm::retry_after::{MAX_RETRY_DELAY_MS, extract_retry_after_ms};
use crate::llm::sse::{SseFrame, SseParser};

const DEFAULT_RETRY_BASE_MS: u64 = 500;
const MIN_CLOCK_SKEW_RETRY_MS: u64 = 250;
const DEFAULT_MAX_RETRY_ELAPSED: Duration = Duration::from_secs(120);
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
pub(crate) const MAX_STREAM_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_ACCUMULATED_TEXT_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_TOOL_INPUT_JSON_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_STREAM_BLOCKS: usize = 256;
const CONNECT_TIMEOUT_SECS: u64 = 30;
const TCP_KEEPALIVE_SECS: u64 = 30;
const READ_TIMEOUT_SECS: u64 = 120;
const USER_AGENT: &str = concat!("Oops/", env!("CARGO_PKG_VERSION"));

static SYNTHETIC_CALL_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_synthetic_tool_call_id(index: usize) -> ToolCallId {
    let seq = SYNTHETIC_CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    ToolCallId::parse(format!("call_{seq}_{index}"))
        .unwrap_or_else(|_| ToolCallId::from_index(index))
}

pub(crate) fn push_bounded_text(
    target: &mut String,
    delta: &str,
    limit: usize,
    label: &str,
) -> Result<(), OopsError> {
    if target.len().saturating_add(delta.len()) > limit {
        return Err(OopsError::Protocol(format!(
            "streamed {label} exceeds limit of {limit} bytes"
        )));
    }
    target.push_str(delta);
    Ok(())
}

pub(crate) fn parse_sse_json<T: for<'de> Deserialize<'de>>(
    data: &str,
    kind: &str,
    api_key: &SecretString,
) -> Result<T, OopsError> {
    serde_json::from_str(data).map_err(|err| {
        let safe = redact_secret(&err.to_string(), api_key);
        OopsError::Protocol(format!("invalid `{kind}` SSE payload: {safe}"))
    })
}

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

pub(crate) struct SseTransport {
    http: reqwest::Client,
    endpoint: String,
    api_key: SecretString,
    auth: TransportAuth,
    max_retries: usize,
    retry_base_ms: u64,
    max_retry_elapsed: Duration,
    max_stream_bytes: usize,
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
            max_retry_elapsed: DEFAULT_MAX_RETRY_ELAPSED,
            max_stream_bytes: MAX_STREAM_TOTAL_BYTES,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_retry_base_ms(mut self, retry_base_ms: u64) -> Self {
        self.retry_base_ms = retry_base_ms;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_max_stream_bytes(mut self, max_stream_bytes: usize) -> Self {
        self.max_stream_bytes = max_stream_bytes;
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
        run_with_retries(
            self.max_retries,
            self.retry_base_ms,
            self.max_retry_elapsed,
            events,
            cancel,
            || {
                let handler = make_handler();
                self.stream_once(body, events, cancel, handler)
            },
        )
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
            let headers = response.headers().clone();
            let body_text = read_error_body(response, cancel, &self.api_key, MAX_ERROR_BODY_BYTES)
                .await
                .map_err(AttemptError::fatal)?;
            let retry_after = extract_retry_after_ms(status, &headers, &body_text);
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
        let mut total_bytes = 0usize;

        loop {
            let next_chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                chunk = byte_stream.next() => chunk,
            };

            match next_chunk {
                Some(Ok(bytes)) => {
                    total_bytes = total_bytes.saturating_add(bytes.len());
                    if total_bytes > self.max_stream_bytes {
                        return Err(OopsError::Protocol(format!(
                            "SSE stream exceeds limit of {} bytes",
                            self.max_stream_bytes
                        )));
                    }
                    for frame in parser.push(&bytes)? {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                            res = handler.handle_frame(frame, &self.api_key, events) => res?,
                        }
                    }
                }
                Some(Err(err)) => {
                    let msg = redact_secret(&err.to_string(), &self.api_key);
                    return Err(OopsError::Network(format!("stream read error: {msg}")));
                }
                None => {
                    for frame in parser.finish()? {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                            res = handler.handle_frame(frame, &self.api_key, events) => res?,
                        }
                    }
                    break;
                }
            }
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(OopsError::Cancelled),
            res = handler.finalize(events) => res,
        }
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
    // 显式禁止自动重定向，防止 3xx 响应在跨主机跳转时透传自定义认证头（如 x-api-key）。
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .tcp_keepalive(Duration::from_secs(TCP_KEEPALIVE_SECS))
        .read_timeout(Duration::from_secs(READ_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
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

/// 在取消监听与字节上限下读取错误响应体，并脱敏其中的密钥与 URL 凭据。
async fn read_error_body(
    response: reqwest::Response,
    cancel: &CancellationToken,
    api_key: &SecretString,
    max_bytes: usize,
) -> Result<String, OopsError> {
    let mut stream = response.bytes_stream();
    // 预留充足余量，防止截断边界撕裂多字节 UTF-8、长 JWT 密钥或内嵌凭据 URL。
    let raw_limit = max_bytes.saturating_add(api_key.expose().len().clamp(64, 4096));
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
        | "forbidden"
        | "insufficient_quota"
        | "billing_hard_limit_reached" => OopsError::Auth(detail),
        "rate_limit_error" | "rate_limit_exceeded" | "overloaded_error" | "too_many_requests" => {
            OopsError::RateLimited(detail)
        }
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
    let headers = response.headers().clone();
    let body = read_error_body(response, cancel, api_key, MAX_ERROR_BODY_BYTES)
        .await
        .map_err(AttemptError::fatal)?;

    if let Some(err) = parse_json_error_body(&body, api_key) {
        return Err(if err.is_retryable() {
            let retry_after =
                extract_retry_after_ms(StatusCode::TOO_MANY_REQUESTS, &headers, &body);
            AttemptError::retryable(err, retry_after)
        } else {
            AttemptError::fatal(err)
        });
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
    if trimmed.len() > MAX_TOOL_INPUT_JSON_BYTES {
        return Err(OopsError::Protocol(format!(
            "tool_use input JSON exceeds limit of {MAX_TOOL_INPUT_JSON_BYTES} bytes"
        )));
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
    if status.is_redirection() {
        return AttemptError::fatal(OopsError::Protocol(format!(
            "HTTP {status}: redirects are disabled for LLM endpoints"
        )));
    }
    if matches!(status.as_u16(), 429 | 529)
        && let Some(parsed) = parse_json_error_body(body, api_key)
        && !parsed.is_retryable()
    {
        return AttemptError::fatal(parsed);
    }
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
    max_retry_elapsed: Duration,
    events: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
    mut attempt_fn: F,
) -> Result<T, OopsError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, AttemptError>>,
{
    let started = Instant::now();
    let mut attempt = 0usize;
    loop {
        match attempt_fn().await {
            Ok(resp) => return Ok(resp),
            Err(err) if err.retryable && attempt < max_retries => {
                let next_attempt = attempt + 1;
                let delay_ms = match err.retry_after_ms {
                    Some(0) if retry_base_ms > 0 => retry_base_ms.min(MIN_CLOCK_SKEW_RETRY_MS),
                    Some(ms) => ms,
                    None => {
                        compute_backoff_ms(retry_base_ms, next_attempt, jitter_seed(next_attempt))
                    }
                };
                let remaining = max_retry_elapsed.saturating_sub(started.elapsed());
                if Duration::from_millis(delay_ms) > remaining {
                    return Err(err.error);
                }
                attempt = next_attempt;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                    _ = events.send(Event::RetryScheduled {
                        attempt,
                        max_attempts: max_retries,
                        delay_ms,
                        reason: err.error.to_string(),
                    }) => {}
                }
                tokio::select! {
                    biased;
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
#[path = "http_tests.rs"]
mod tests;

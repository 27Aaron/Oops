use std::borrow::Cow;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use oops_proto::{Config, SecretString, ToolCallId};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::{CompletionRequest, ProviderEvent, ToolCallRequest};
use crate::tools::{self, ToolDefinition};

const MAX_ERROR_BODY_BYTES: usize = 4096;
const BASE_RETRY_DELAY_MS: u64 = 500;
const MAX_BACKOFF_SECS: u64 = 30;
const MAX_TIMER_DURATION: Duration = Duration::from_secs(365 * 24 * 60 * 60);

fn bounded_timeout(timeout: Duration) -> Duration {
    timeout.min(MAX_TIMER_DURATION)
}

fn bounded_deadline(timeout: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    now.checked_add(bounded_timeout(timeout))
        .or_else(|| now.checked_add(Duration::from_secs(60)))
        .unwrap_or(now)
}

#[derive(Clone, Copy)]
pub(crate) enum AuthMode {
    Bearer,
    AnthropicKey { api_version: &'static str },
}

/// Shared HTTP/SSE transport for streaming LLM protocol adapters.
///
/// Centralizes client construction, auth headers, vision-model preflight validation,
/// JSON serialization, HTTP-400 unsupported-reasoning downgrade retries, pre-stream
/// backoff retries, response byte caps, timeouts, secret redaction, and cancellation.
pub(crate) struct SseTransport {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<SecretString>,
    auth: AuthMode,
    timeout: Duration,
    max_retries: u32,
    max_response_bytes: usize,
    eof_message: &'static str,
}

impl SseTransport {
    pub(crate) fn from_config(
        config: &Config,
        path_suffix: &str,
        auth: AuthMode,
        eof_message: &'static str,
    ) -> Result<Self, AgentError> {
        Self::with_options(
            format!("{}{path_suffix}", config.base_url),
            config.api_key.clone(),
            auth,
            Duration::from_secs(config.timeout_secs),
            config.max_retries,
            config.max_response_bytes,
            eof_message,
        )
    }

    pub(crate) fn with_options(
        endpoint: String,
        api_key: Option<SecretString>,
        auth: AuthMode,
        timeout: Duration,
        max_retries: u32,
        max_response_bytes: usize,
        eof_message: &'static str,
    ) -> Result<Self, AgentError> {
        let client = build_http_client(timeout)?;
        Ok(Self {
            client,
            endpoint,
            api_key,
            auth,
            timeout,
            max_retries,
            max_response_bytes,
            eof_message,
        })
    }

    pub(crate) async fn stream_completion<E, DF, D>(
        &self,
        mut request: CompletionRequest,
        tx: &mpsc::Sender<ProviderEvent>,
        cancel: &CancellationToken,
        encode_payload: E,
        make_decoder: DF,
    ) -> Result<(), AgentError>
    where
        E: Fn(&CompletionRequest) -> Result<Vec<u8>, AgentError>,
        DF: Fn() -> D,
        D: SseDecoder,
    {
        validate_vision_support(&request)?;
        let had_reasoning = request.reasoning_effort.is_some();
        match self
            .stream_once(&request, tx, cancel, &encode_payload, &make_decoder)
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if had_reasoning && is_unsupported_reasoning_error(&err) => {
                request.reasoning_effort = None;
                self.stream_once(&request, tx, cancel, &encode_payload, &make_decoder)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn stream_once<E, DF, D>(
        &self,
        request: &CompletionRequest,
        tx: &mpsc::Sender<ProviderEvent>,
        cancel: &CancellationToken,
        encode_payload: &E,
        make_decoder: &DF,
    ) -> Result<(), AgentError>
    where
        E: Fn(&CompletionRequest) -> Result<Vec<u8>, AgentError>,
        DF: Fn() -> D,
        D: SseDecoder,
    {
        let body_bytes = encode_payload(request)?;
        let decoder = make_decoder();
        send_and_stream_sse(
            || {
                let mut req = self
                    .client
                    .post(&self.endpoint)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body_bytes.clone());
                match self.auth {
                    AuthMode::Bearer => {
                        if let Some(key) = &self.api_key {
                            req = req.bearer_auth(key.expose());
                        }
                    }
                    AuthMode::AnthropicKey { api_version } => {
                        req = req.header("anthropic-version", api_version);
                        if let Some(key) = &self.api_key {
                            req = req.header("x-api-key", key.expose());
                        }
                    }
                }
                req
            },
            SseRequestOptions {
                timeout: self.timeout,
                max_retries: self.max_retries,
                max_response_bytes: self.max_response_bytes,
                api_key: self.api_key.as_ref(),
                eof_message: self.eof_message,
            },
            tx,
            cancel,
            decoder,
        )
        .await
    }
}

pub(crate) fn encode_wire_json<T: Serialize>(payload: &T) -> Result<Vec<u8>, AgentError> {
    serde_json::to_vec(payload).map_err(|err| AgentError::Provider {
        message: format!("failed to serialize request payload: {err}"),
    })
}

pub(crate) fn validate_vision_support(request: &CompletionRequest) -> Result<(), AgentError> {
    if crate::media::request_contains_images(&request.messages)
        && !crate::media::model_supports_vision(&request.model)
    {
        return Err(AgentError::Provider {
            message: format!(
                "model `{}` does not support vision/image inputs; switch to a vision-capable model (e.g. via `/model`) or remove image attachments",
                request.model
            ),
        });
    }
    Ok(())
}

pub(crate) struct ResolvedToolSpec<'a> {
    pub(crate) name: &'a str,
    pub(crate) description: &'a str,
    pub(crate) parameters: Cow<'static, serde_json::Value>,
}

/// Assembles static built-in tools followed by dynamic MCP tools in deterministic order.
pub(crate) fn resolve_request_tools<'a>(
    request: &'a CompletionRequest,
) -> Result<Vec<ResolvedToolSpec<'a>>, AgentError> {
    let mut specs: Vec<ResolvedToolSpec<'a>> = cached_tool_schemas(request.tools)?
        .into_iter()
        .map(|(def, parameters)| ResolvedToolSpec {
            name: def.name,
            description: def.description,
            parameters,
        })
        .collect();
    for extra in &request.extra_tools {
        let parameters: serde_json::Value = serde_json::from_str(&extra.parameters_schema)
            .unwrap_or_else(|_| serde_json::json!({"type": "object", "properties": {}}));
        specs.push(ResolvedToolSpec {
            name: extra.name.as_str(),
            description: extra.description.as_str(),
            parameters: Cow::Owned(parameters),
        });
    }
    Ok(specs)
}

/// Validates, normalizes, and emits a completed tool call onto the provider event channel.
pub(crate) async fn emit_tool_call(
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
    raw_id: String,
    name: String,
    arguments_json: String,
    empty_name_message: &'static str,
    invalid_id_message: &'static str,
) -> Result<(), AgentError> {
    if name.trim().is_empty() {
        return Err(AgentError::Provider {
            message: empty_name_message.to_string(),
        });
    }
    let id = if raw_id.is_empty() {
        ToolCallId::generate()
    } else {
        ToolCallId::parse(raw_id).map_err(|_| AgentError::Provider {
            message: invalid_id_message.to_string(),
        })?
    };
    let call = ToolCallRequest {
        id,
        name,
        arguments_json: if arguments_json.is_empty() {
            "{}".to_string()
        } else {
            arguments_json
        },
    };
    send_event(tx, cancel, ProviderEvent::ToolCall(call)).await
}

#[derive(Clone, Copy)]
pub(crate) struct SseRequestOptions<'a> {
    pub(crate) timeout: Duration,
    pub(crate) max_retries: u32,
    pub(crate) max_response_bytes: usize,
    pub(crate) api_key: Option<&'a SecretString>,
    pub(crate) eof_message: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SseEvent<'a> {
    pub(crate) event: Option<&'a str>,
    pub(crate) data: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseLineOutcome {
    Continue,
    Done,
}

pub(crate) trait SseDecoder {
    fn on_event<'a>(
        &'a mut self,
        event: SseEvent<'a>,
    ) -> impl Future<Output = Result<SseLineOutcome, AgentError>> + Send + 'a;

    fn finish(self) -> impl Future<Output = Result<(), AgentError>> + Send;
}

pub(crate) fn build_http_client(timeout: Duration) -> Result<reqwest::Client, AgentError> {
    reqwest::Client::builder()
        .connect_timeout(bounded_timeout(timeout))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| AgentError::Provider {
            message: format!("failed to construct HTTP client: {err}"),
        })
}

pub(crate) fn redact_secret(text: String, api_key: Option<&SecretString>) -> String {
    let Some(secret) = api_key else {
        return text;
    };
    let raw = secret.expose();
    if raw.is_empty() || !text.contains(raw) {
        return text;
    }
    text.replace(raw, "[REDACTED]")
}

fn parse_tool_schema(def: &ToolDefinition) -> Result<serde_json::Value, String> {
    serde_json::from_str(def.parameters_schema)
        .map_err(|err| format!("invalid static schema for tool `{}`: {err}", def.name))
}

fn cached_tool_schemas_for(
    tool_defs: &'static [ToolDefinition],
    catalog: &'static [ToolDefinition],
    cache: &'static OnceLock<Result<Vec<serde_json::Value>, String>>,
) -> Result<Vec<(&'static ToolDefinition, Cow<'static, serde_json::Value>)>, AgentError> {
    if std::ptr::eq(tool_defs.as_ptr(), catalog.as_ptr()) && tool_defs.len() == catalog.len() {
        let cached = cache.get_or_init(|| catalog.iter().map(parse_tool_schema).collect());
        return match cached {
            Ok(schemas) => Ok(tool_defs
                .iter()
                .zip(schemas.iter())
                .map(|(def, schema)| (def, Cow::Borrowed(schema)))
                .collect()),
            Err(message) => Err(AgentError::Provider {
                message: message.clone(),
            }),
        };
    }

    let mut out = Vec::with_capacity(tool_defs.len());
    for def in tool_defs {
        let parsed = parse_tool_schema(def).map_err(|message| AgentError::Provider { message })?;
        out.push((def, Cow::Owned(parsed)));
    }
    Ok(out)
}

pub(crate) fn cached_tool_schemas(
    tool_defs: &'static [ToolDefinition],
) -> Result<Vec<(&'static ToolDefinition, Cow<'static, serde_json::Value>)>, AgentError> {
    static CATALOG_SCHEMAS: OnceLock<Result<Vec<serde_json::Value>, String>> = OnceLock::new();
    cached_tool_schemas_for(tool_defs, tools::catalog(), &CATALOG_SCHEMAS)
}

pub(crate) async fn send_event(
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
    event: ProviderEvent,
) -> Result<(), AgentError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(AgentError::Provider {
            message: "stream cancelled".to_string(),
        }),
        res = tx.send(event) => res.map_err(|_| AgentError::Provider {
            message: "stream cancelled".to_string(),
        }),
    }
}

fn redact_provider_error(err: AgentError, api_key: Option<&SecretString>) -> AgentError {
    match err {
        AgentError::Provider { message } => AgentError::Provider {
            message: redact_secret(message, api_key),
        },
        other => other,
    }
}

pub(crate) async fn send_and_stream_sse<F, D>(
    build_request: F,
    options: SseRequestOptions<'_>,
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
    decoder: D,
) -> Result<(), AgentError>
where
    F: Fn() -> reqwest::RequestBuilder,
    D: SseDecoder,
{
    let response = send_with_pre_stream_retry(&build_request, options, tx, cancel).await?;
    stream_sse_body(response, options, cancel, decoder)
        .await
        .map_err(|err| redact_provider_error(err, options.api_key))
}

#[derive(Default)]
struct SseEventBuffer {
    event_type: Option<String>,
    data_buf: String,
    has_data: bool,
}

impl SseEventBuffer {
    async fn on_line<D: SseDecoder>(
        &mut self,
        raw_line: &[u8],
        decoder: &mut D,
    ) -> Result<SseLineOutcome, AgentError> {
        if raw_line.is_empty() {
            return self.flush(decoder).await;
        }
        if raw_line[0] == b':' {
            return Ok(SseLineOutcome::Continue);
        }

        let line = std::str::from_utf8(raw_line).map_err(|_| AgentError::Provider {
            message: "received invalid UTF-8 in SSE stream".to_string(),
        })?;

        let (field, value) = match line.split_once(':') {
            Some((name, rest)) => (name, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line, ""),
        };

        match field {
            "event" => {
                self.event_type = Some(value.trim().to_string());
            }
            "data" => {
                if self.has_data {
                    self.data_buf.push('\n');
                }
                self.data_buf.push_str(value);
                self.has_data = true;
            }
            _ => {}
        }

        Ok(SseLineOutcome::Continue)
    }

    async fn flush<D: SseDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<SseLineOutcome, AgentError> {
        let event_type = self.event_type.take();
        if !self.has_data {
            return Ok(SseLineOutcome::Continue);
        }
        self.has_data = false;
        let data = std::mem::take(&mut self.data_buf);
        if data.trim().is_empty() {
            return Ok(SseLineOutcome::Continue);
        }
        decoder
            .on_event(SseEvent {
                event: event_type.as_deref(),
                data: data.trim_end(),
            })
            .await
    }
}

async fn stream_sse_body<D: SseDecoder>(
    response: reqwest::Response,
    options: SseRequestOptions<'_>,
    cancel: &CancellationToken,
    mut decoder: D,
) -> Result<(), AgentError> {
    let mut stream = response.bytes_stream();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut events = SseEventBuffer::default();
    let mut bom_checked = false;
    let mut pending_cr = false;
    let mut total_bytes: usize = 0;

    loop {
        let next_chunk = tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "stream cancelled".to_string(),
                });
            }
            () = tokio::time::sleep(bounded_timeout(options.timeout)) => {
                return Err(AgentError::Provider {
                    message: format!("request timed out after {}ms", options.timeout.as_millis()),
                });
            }
            chunk = stream.next() => chunk,
        };

        let Some(chunk_res) = next_chunk else {
            if !bom_checked && line_buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
                line_buf.drain(..3);
            }
            if !line_buf.is_empty()
                && events.on_line(&line_buf, &mut decoder).await? == SseLineOutcome::Done
            {
                return decoder.finish().await;
            }
            if events.flush(&mut decoder).await? == SseLineOutcome::Done {
                return decoder.finish().await;
            }
            return Err(AgentError::Provider {
                message: options.eof_message.to_string(),
            });
        };

        let chunk = chunk_res.map_err(|err| AgentError::Provider {
            message: format!("stream read failed: {err}"),
        })?;

        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > options.max_response_bytes {
            return Err(AgentError::Provider {
                message: format!(
                    "response exceeded maximum size limit ({} bytes)",
                    options.max_response_bytes
                ),
            });
        }

        line_buf.extend_from_slice(&chunk);

        if !bom_checked {
            if line_buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
                line_buf.drain(..3);
                bom_checked = true;
            } else if line_buf.len() >= 3
                || (!line_buf.is_empty() && line_buf[0] != 0xEF)
                || (line_buf.len() == 2 && line_buf[1] != 0xBB)
            {
                bom_checked = true;
            } else {
                continue;
            }
        }

        let mut start = 0usize;
        if pending_cr && start < line_buf.len() {
            pending_cr = false;
            if line_buf[start] == b'\n' {
                start += 1;
            }
        }

        while let Some(rel_pos) = line_buf[start..]
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
        {
            let pos = start + rel_pos;
            let next_start = if line_buf[pos] == b'\r' {
                if pos + 1 < line_buf.len() {
                    if line_buf[pos + 1] == b'\n' {
                        pos + 2
                    } else {
                        pos + 1
                    }
                } else {
                    pending_cr = true;
                    pos + 1
                }
            } else {
                pos + 1
            };

            let action = events.on_line(&line_buf[start..pos], &mut decoder).await?;
            start = next_start;
            if action == SseLineOutcome::Done {
                return decoder.finish().await;
            }
        }
        if start > 0 {
            line_buf.drain(..start);
        }
    }
}

async fn send_with_pre_stream_retry<F>(
    build_request: &F,
    options: SseRequestOptions<'_>,
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, AgentError>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut attempt: u32 = 0;

    loop {
        let send_outcome = tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "request cancelled".to_string(),
                });
            }
            () = tokio::time::sleep(bounded_timeout(options.timeout)) => {
                Err((
                    true,
                    None,
                    format!("request timed out after {}ms", options.timeout.as_millis()),
                ))
            }
            res = build_request().send() => {
                match res {
                    Ok(response) => Ok(response),
                    Err(err) => {
                        let retryable = is_retryable_transport(&err);
                        let msg = redact_secret(format!("HTTP request failed: {err}"), options.api_key);
                        Err((retryable, None, msg))
                    }
                }
            }
        };

        let (retryable, retry_after, reason) = match send_outcome {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return Ok(response);
                }
                let retry_after = parse_retry_after(response.headers());
                let detail = read_sanitized_error_body(
                    response,
                    status,
                    options.timeout,
                    options.api_key,
                    cancel,
                )
                .await?;
                (is_retryable_status(status), retry_after, detail)
            }
            Err(failure) => failure,
        };

        if !retryable || attempt >= options.max_retries {
            return Err(AgentError::Provider { message: reason });
        }

        attempt += 1;
        let delay = compute_retry_delay(attempt, retry_after, options.timeout);
        let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        send_event(
            tx,
            cancel,
            ProviderEvent::RetryScheduled {
                attempt,
                max_attempts: options.max_retries,
                delay_ms,
                reason,
            },
        )
        .await?;

        tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "request cancelled".to_string(),
                });
            }
            () = tokio::time::sleep(bounded_timeout(delay)) => {}
        }
    }
}

pub(crate) fn is_unsupported_reasoning_error(err: &AgentError) -> bool {
    let AgentError::Provider { message } = err else {
        return false;
    };
    let lower = message.to_ascii_lowercase();
    if !(lower.contains("http 400") || lower.contains("400 bad request")) {
        return false;
    }
    let mentions_reasoning_param = lower.contains("reasoning_effort")
        || lower.contains("reasoning")
        || lower.contains("thinking")
        || lower.contains("budget_tokens");
    let mentions_unsupported = lower.contains("unsupported")
        || lower.contains("not support")
        || lower.contains("unknown parameter")
        || lower.contains("unrecognized")
        || lower.contains("not allowed")
        || lower.contains("invalid")
        || lower.contains("extra inputs are not permitted");
    mentions_reasoning_param && mentions_unsupported
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

fn is_retryable_transport(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.is_request()
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs = raw.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(secs))
}

fn compute_retry_delay(attempt: u32, retry_after: Option<Duration>, timeout: Duration) -> Duration {
    if let Some(ra) = retry_after {
        return ra.min(timeout);
    }
    let shift = attempt.saturating_sub(1).min(6);
    let base_ms = BASE_RETRY_DELAY_MS.saturating_mul(1u64 << shift);
    let max_jitter = (base_ms / 4).max(1);
    let jitter_seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    let jitter_ms = jitter_seed % max_jitter;
    let total = Duration::from_millis(base_ms.saturating_add(jitter_ms));
    total.min(timeout.min(Duration::from_secs(MAX_BACKOFF_SECS)))
}

async fn read_sanitized_error_body(
    response: reqwest::Response,
    status: StatusCode,
    timeout: Duration,
    api_key: Option<&SecretString>,
    cancel: &CancellationToken,
) -> Result<String, AgentError> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    let deadline = bounded_deadline(timeout);

    let mut timed_out = false;
    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "request cancelled".to_string(),
                });
            }
            () = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                break;
            }
            chunk = stream.next() => chunk,
        };

        let Some(Ok(chunk)) = next else {
            break;
        };
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        body.extend_from_slice(&chunk[..take]);
        if body.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }

    let raw_message = if let Ok(parsed) = serde_json::from_slice::<WireErrorEnvelope>(&body) {
        format!("HTTP {status}: {}", parsed.error.message)
    } else {
        let text = String::from_utf8_lossy(&body);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {trimmed}")
        }
    };

    let sanitized = redact_secret(raw_message, api_key);
    if timed_out {
        return Ok(format!(
            "{sanitized} (timed out reading error body after {}ms)",
            timeout.as_millis()
        ));
    }
    Ok(sanitized)
}

#[derive(Deserialize)]
struct WireErrorEnvelope {
    error: WireErrorDetail,
}

#[derive(Deserialize)]
struct WireErrorDetail {
    message: String,
}

#[cfg(test)]
pub(crate) mod test_server {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    pub(crate) async fn spawn_single_response_server(
        path: &str,
        chunks: Vec<Vec<u8>>,
        stall_after_chunks: bool,
        hold_open: Option<Arc<Notify>>,
    ) -> (String, Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock server");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured);

        let task = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };

            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_length: usize = 0;
            let mut header_end: Option<usize> = None;

            while let Ok(n) = socket.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && req_buf.len() >= end + content_length
                {
                    break;
                }
            }

            *captured_clone.lock().expect("lock captured") =
                String::from_utf8_lossy(&req_buf).into_owned();

            for chunk in chunks {
                if socket.write_all(&chunk).await.is_err() {
                    return;
                }
                let _ = socket.flush().await;
            }

            if stall_after_chunks && let Some(notify) = hold_open {
                notify.notified().await;
            }
        });

        (format!("http://{addr}{path}"), captured, task)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_transport;

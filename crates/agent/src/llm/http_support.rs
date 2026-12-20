use std::borrow::Cow;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use oops_proto::SecretString;
use reqwest::StatusCode;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::ProviderEvent;
use crate::tools::{self, ToolDefinition};

const MAX_ERROR_BODY_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseLineOutcome {
    Continue,
    Done,
}

pub(crate) trait SseDecoder {
    fn on_line<'a>(
        &'a mut self,
        raw_line: &'a [u8],
    ) -> impl Future<Output = Result<SseLineOutcome, AgentError>> + Send + 'a;

    fn finish(self) -> impl Future<Output = Result<(), AgentError>> + Send;
}

pub(crate) fn build_http_client(timeout: Duration) -> Result<reqwest::Client, AgentError> {
    reqwest::Client::builder()
        .connect_timeout(timeout)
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

pub(crate) fn cached_tool_schemas(
    tool_defs: &'static [ToolDefinition],
) -> Result<Vec<(&'static ToolDefinition, Cow<'static, serde_json::Value>)>, AgentError> {
    static CATALOG_SCHEMAS: OnceLock<Vec<serde_json::Value>> = OnceLock::new();

    let catalog = tools::catalog();
    if std::ptr::eq(tool_defs.as_ptr(), catalog.as_ptr()) && tool_defs.len() == catalog.len() {
        let cached = CATALOG_SCHEMAS.get_or_init(|| {
            catalog
                .iter()
                .map(|def| {
                    serde_json::from_str(def.parameters_schema)
                        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()))
                })
                .collect()
        });
        return Ok(tool_defs
            .iter()
            .zip(cached.iter())
            .map(|(def, schema)| (def, Cow::Borrowed(schema)))
            .collect());
    }

    let mut out = Vec::with_capacity(tool_defs.len());
    for def in tool_defs {
        let parsed: serde_json::Value =
            serde_json::from_str(def.parameters_schema).map_err(|err| AgentError::Provider {
                message: format!("invalid static schema for tool `{}`: {err}", def.name),
            })?;
        out.push((def, Cow::Owned(parsed)));
    }
    Ok(out)
}

pub(crate) async fn send_event(
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
    event: ProviderEvent,
) -> Result<bool, AgentError> {
    tokio::select! {
        () = cancel.cancelled() => Err(AgentError::Provider {
            message: "stream cancelled".to_string(),
        }),
        res = tx.send(event) => Ok(res.is_ok()),
    }
}

pub(crate) async fn send_and_stream_sse<D: SseDecoder>(
    req: reqwest::RequestBuilder,
    timeout: Duration,
    max_response_bytes: usize,
    api_key: Option<&SecretString>,
    cancel: &CancellationToken,
    eof_message: &'static str,
    mut decoder: D,
) -> Result<(), AgentError> {
    let response = tokio::select! {
        () = cancel.cancelled() => {
            return Err(AgentError::Provider {
                message: "request cancelled".to_string(),
            });
        }
        () = tokio::time::sleep(timeout) => {
            return Err(AgentError::Provider {
                message: format!("request timed out after {}ms", timeout.as_millis()),
            });
        }
        res = req.send() => {
            res.map_err(|err| AgentError::Provider {
                message: redact_secret(format!("HTTP request failed: {err}"), api_key),
            })?
        }
    };

    let status = response.status();
    if !status.is_success() {
        let detail = read_sanitized_error_body(response, status, timeout, api_key, cancel).await?;
        return Err(AgentError::Provider { message: detail });
    }

    let mut stream = response.bytes_stream();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut total_bytes: usize = 0;

    loop {
        let next_chunk = tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "stream cancelled".to_string(),
                });
            }
            () = tokio::time::sleep(timeout) => {
                return Err(AgentError::Provider {
                    message: format!("request timed out after {}ms", timeout.as_millis()),
                });
            }
            chunk = stream.next() => chunk,
        };

        let Some(chunk_res) = next_chunk else {
            if !line_buf.is_empty() {
                if line_buf.last() == Some(&b'\r') {
                    line_buf.pop();
                }
                if decoder.on_line(&line_buf).await? == SseLineOutcome::Done {
                    return decoder.finish().await;
                }
            }
            return Err(AgentError::Provider {
                message: eof_message.to_string(),
            });
        };

        let chunk = chunk_res.map_err(|err| AgentError::Provider {
            message: redact_secret(format!("stream read failed: {err}"), api_key),
        })?;

        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > max_response_bytes {
            return Err(AgentError::Provider {
                message: format!(
                    "response exceeded maximum size limit ({max_response_bytes} bytes)"
                ),
            });
        }

        line_buf.extend_from_slice(&chunk);

        let mut start = 0usize;
        while let Some(rel_pos) = line_buf[start..].iter().position(|&b| b == b'\n') {
            let nl = start + rel_pos;
            let mut end = nl;
            if end > start && line_buf[end - 1] == b'\r' {
                end -= 1;
            }
            let action = decoder.on_line(&line_buf[start..end]).await?;
            start = nl + 1;
            if action == SseLineOutcome::Done {
                return decoder.finish().await;
            }
        }
        if start > 0 {
            line_buf.drain(..start);
        }
    }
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
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "request cancelled".to_string(),
                });
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(AgentError::Provider {
                    message: format!("request timed out after {}ms", timeout.as_millis()),
                });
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

    Ok(redact_secret(raw_message, api_key))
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
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use oops_proto::SecretString;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct NoopDecoder;
    impl SseDecoder for NoopDecoder {
        async fn on_line(&mut self, _raw_line: &[u8]) -> Result<SseLineOutcome, AgentError> {
            Ok(SseLineOutcome::Continue)
        }

        async fn finish(self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn error_body_read_redacts_echoed_secret_and_honors_cancellation() {
        // 1. Echoed API key in HTTP error body must be redacted.
        let secret = SecretString::new("sk-echoed-secret-xyz").expect("secret");
        let echoed = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"error\":{{\"message\":\"rejected key {}\"}}}}",
            secret.expose()
        )
        .into_bytes();
        let (url, _, srv) =
            test_server::spawn_single_response_server("/v1/test", vec![echoed], false, None).await;
        let client = build_http_client(Duration::from_secs(5)).expect("client");
        let err = send_and_stream_sse(
            client.post(&url),
            Duration::from_secs(5),
            64 * 1024,
            Some(&secret),
            &CancellationToken::new(),
            "eof",
            NoopDecoder,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("401"));
        assert!(msg.contains("[REDACTED]"));
        assert!(!msg.contains(secret.expose()));
        srv.await.expect("join");

        // 2. Stalled HTTP 502 error body must abort immediately on cancellation (not wait 10s).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let sent = Arc::new(Notify::new());
        let sent_clone = Arc::clone(&sent);
        let release = Arc::new(Notify::new());
        let release_clone = Arc::clone(&release);
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: 1024\r\n\r\npartial",
                )
                .await;
            let _ = socket.flush().await;
            sent_clone.notify_one();
            release_clone.notified().await;
        });

        let client = build_http_client(Duration::from_secs(10)).expect("client");
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let url = format!("http://{addr}/v1/test");

        let task = tokio::spawn(async move {
            send_and_stream_sse(
                client.post(&url),
                Duration::from_secs(10),
                64 * 1024,
                None,
                &cancel_clone,
                "eof",
                NoopDecoder,
            )
            .await
        });

        sent.notified().await;
        cancel.cancel();

        let err = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancellation must not wait for 10s error body timeout")
            .expect("join")
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        release.notify_one();
        srv.await.expect("join");
    }
}

use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use oops_proto::{Config, SecretString, ToolCallId};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};

const MAX_ERROR_BODY_BYTES: usize = 4096;

/// OpenAI Chat Completions-compatible streaming provider.
pub struct OpenAiChatProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<SecretString>,
    timeout: Duration,
    max_response_bytes: usize,
}

impl OpenAiChatProvider {
    /// Creates a provider configured from validated [`Config`].
    pub fn new(config: &Config) -> Result<Self, AgentError> {
        Self::with_timeout(
            format!("{}/chat/completions", config.base_url),
            config.api_key.clone(),
            Duration::from_secs(config.timeout_secs),
            config.max_response_bytes,
        )
    }

    fn with_timeout(
        endpoint: String,
        api_key: Option<SecretString>,
        timeout: Duration,
        max_response_bytes: usize,
    ) -> Result<Self, AgentError> {
        let client = reqwest::Client::builder()
            .connect_timeout(timeout)
            .build()
            .map_err(|err| AgentError::Provider {
                message: format!("failed to construct HTTP client: {err}"),
            })?;

        Ok(Self {
            client,
            endpoint,
            api_key,
            timeout,
            max_response_bytes,
        })
    }

    async fn run_stream(
        &self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> Result<(), AgentError> {
        let payload = build_wire_request(&request)?;
        let mut req = self.client.post(&self.endpoint).json(&payload);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key.expose());
        }

        let response = tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "request cancelled".to_string(),
                });
            }
            res = req.send() => {
                res.map_err(|err| AgentError::Provider {
                    message: format!("HTTP request failed: {err}"),
                })?
            }
        };

        let status = response.status();
        if !status.is_success() {
            let detail = read_sanitized_error_body(response, status).await;
            return Err(AgentError::Provider { message: detail });
        }

        let mut stream = response.bytes_stream();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut partial_calls: BTreeMap<usize, PartialToolCall> = BTreeMap::new();

        loop {
            let next_chunk = tokio::select! {
                () = cancel.cancelled() => {
                    return Err(AgentError::Provider {
                        message: "stream cancelled".to_string(),
                    });
                }
                chunk = stream.next() => chunk,
            };

            let Some(chunk_res) = next_chunk else {
                // Flush any trailing unterminated line before checking EOF.
                if !line_buf.is_empty() {
                    let line = std::mem::take(&mut line_buf);
                    if handle_sse_line(&line, &tx, &cancel, &mut partial_calls).await?
                        == StreamAction::Done
                    {
                        flush_tool_calls(partial_calls, &tx, &cancel).await?;
                        return Ok(());
                    }
                }
                return Err(AgentError::Provider {
                    message: "unexpected EOF before stream completion marker".to_string(),
                });
            };

            let chunk = chunk_res.map_err(|err| AgentError::Provider {
                message: format!("stream read failed: {err}"),
            })?;

            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > self.max_response_bytes {
                return Err(AgentError::Provider {
                    message: format!(
                        "response exceeded maximum size limit ({} bytes)",
                        self.max_response_bytes
                    ),
                });
            }

            line_buf.extend_from_slice(&chunk);

            while let Some(newline_pos) = line_buf.iter().position(|&b| b == b'\n') {
                let mut raw_line: Vec<u8> = line_buf.drain(..=newline_pos).collect();
                raw_line.pop(); // remove '\n'
                if raw_line.last() == Some(&b'\r') {
                    raw_line.pop();
                }

                if handle_sse_line(&raw_line, &tx, &cancel, &mut partial_calls).await?
                    == StreamAction::Done
                {
                    flush_tool_calls(partial_calls, &tx, &cancel).await?;
                    return Ok(());
                }
            }
        }
    }
}

impl Provider for OpenAiChatProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let timeout = self.timeout;
        Box::pin(async move {
            match tokio::time::timeout(timeout, self.run_stream(request, tx, cancel)).await {
                Ok(result) => result,
                Err(_) => Err(AgentError::Provider {
                    message: format!("request timed out after {}ms", timeout.as_millis()),
                }),
            }
        })
    }
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments_json: String,
}

#[derive(Debug, PartialEq, Eq)]
enum StreamAction {
    Continue,
    Done,
}

async fn flush_tool_calls(
    partial_calls: BTreeMap<usize, PartialToolCall>,
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
) -> Result<(), AgentError> {
    for (_, partial) in partial_calls {
        if partial.name.trim().is_empty() {
            return Err(AgentError::Provider {
                message: "received tool call without a function name".to_string(),
            });
        }
        let id = if partial.id.is_empty() {
            ToolCallId::generate()
        } else {
            ToolCallId::parse(partial.id).map_err(|_| AgentError::Provider {
                message: "received invalid tool_call id from provider".to_string(),
            })?
        };
        let call = ToolCallRequest {
            id,
            name: partial.name,
            arguments_json: if partial.arguments_json.is_empty() {
                "{}".to_string()
            } else {
                partial.arguments_json
            },
        };
        tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "stream cancelled".to_string(),
                });
            }
            res = tx.send(ProviderEvent::ToolCall(call)) => {
                if res.is_err() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

async fn handle_sse_line(
    raw_line: &[u8],
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
    partial_calls: &mut BTreeMap<usize, PartialToolCall>,
) -> Result<StreamAction, AgentError> {
    if raw_line.is_empty() || raw_line[0] == b':' {
        return Ok(StreamAction::Continue);
    }

    let line = std::str::from_utf8(raw_line).map_err(|_| AgentError::Provider {
        message: "received invalid UTF-8 in SSE stream".to_string(),
    })?;

    let Some(rest) = line.strip_prefix("data:") else {
        return Ok(StreamAction::Continue);
    };
    let data = rest.strip_prefix(' ').unwrap_or(rest).trim_end();

    if data == "[DONE]" {
        return Ok(StreamAction::Done);
    }

    let chunk: WireChunk = serde_json::from_str(data).map_err(|err| AgentError::Provider {
        message: format!("malformed SSE JSON payload: {err}"),
    })?;

    if let Some(err) = chunk.error {
        return Err(AgentError::Provider {
            message: err.message,
        });
    }

    for choice in chunk.choices {
        if let Some(content) = choice.delta.content
            && !content.is_empty()
        {
            tokio::select! {
                () = cancel.cancelled() => {
                    return Err(AgentError::Provider {
                        message: "stream cancelled".to_string(),
                    });
                }
                res = tx.send(ProviderEvent::TextDelta(content)) => {
                    if res.is_err() {
                        return Ok(StreamAction::Done);
                    }
                }
            }
        }

        for tc in choice.delta.tool_calls {
            let entry = partial_calls.entry(tc.index).or_default();
            if let Some(id) = tc.id {
                entry.id.push_str(&id);
            }
            if let Some(func) = tc.function {
                if let Some(name) = func.name {
                    entry.name.push_str(&name);
                }
                if let Some(args) = func.arguments {
                    entry.arguments_json.push_str(&args);
                }
            }
        }
    }

    Ok(StreamAction::Continue)
}

async fn read_sanitized_error_body(response: reqwest::Response, status: StatusCode) -> String {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        body.extend_from_slice(&chunk[..take]);
    }

    if let Ok(parsed) = serde_json::from_slice::<WireErrorEnvelope>(&body) {
        return format!("HTTP {status}: {}", parsed.error.message);
    }

    let text = String::from_utf8_lossy(&body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {trimmed}")
    }
}

fn build_wire_request(request: &CompletionRequest) -> Result<WireChatRequest<'_>, AgentError> {
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if !request.system_prompt.is_empty() {
        messages.push(WireMessage {
            role: "system",
            content: Some(&request.system_prompt),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    for msg in &request.messages {
        match msg {
            Message::User { content } => messages.push(WireMessage {
                role: "user",
                content: Some(content),
                tool_calls: Vec::new(),
                tool_call_id: None,
            }),
            Message::Assistant {
                content,
                tool_calls,
            } => {
                let wire_calls = tool_calls
                    .iter()
                    .map(|tc| WireOutgoingToolCall {
                        id: tc.id.as_str(),
                        kind: "function",
                        function: WireOutgoingFunction {
                            name: &tc.name,
                            arguments: &tc.arguments_json,
                        },
                    })
                    .collect();
                let content_opt = if content.is_empty() && !tool_calls.is_empty() {
                    None
                } else {
                    Some(content.as_str())
                };
                messages.push(WireMessage {
                    role: "assistant",
                    content: content_opt,
                    tool_calls: wire_calls,
                    tool_call_id: None,
                });
            }
            Message::Tool {
                tool_call_id,
                content,
            } => messages.push(WireMessage {
                role: "tool",
                content: Some(content),
                tool_calls: Vec::new(),
                tool_call_id: Some(tool_call_id.as_str()),
            }),
        }
    }

    let mut tools = Vec::with_capacity(request.tools.len());
    for def in request.tools {
        let parameters: serde_json::Value =
            serde_json::from_str(def.parameters_schema).map_err(|err| AgentError::Provider {
                message: format!("invalid static schema for tool `{}`: {err}", def.name),
            })?;
        tools.push(WireTool {
            kind: "function",
            function: WireToolFunction {
                name: def.name,
                description: def.description,
                parameters,
            },
        });
    }

    Ok(WireChatRequest {
        model: &request.model,
        stream: true,
        messages,
        tools,
    })
}

#[derive(Serialize)]
struct WireChatRequest<'a> {
    model: &'a str,
    stream: bool,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
}

#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<WireOutgoingToolCall<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
}

#[derive(Serialize)]
struct WireOutgoingToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireOutgoingFunction<'a>,
}

#[derive(Serialize)]
struct WireOutgoingFunction<'a> {
    name: &'a str,
    arguments: &'a str,
}

#[derive(Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireToolFunction<'a>,
}

#[derive(Serialize)]
struct WireToolFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: serde_json::Value,
}

#[derive(Deserialize)]
struct WireChunk {
    #[serde(default)]
    choices: Vec<WireChoice>,
    error: Option<WireErrorDetail>,
}

#[derive(Deserialize)]
struct WireChoice {
    #[serde(default)]
    delta: WireDelta,
}

#[derive(Default, Deserialize)]
struct WireDelta {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<WireToolCallDelta>,
}

#[derive(Deserialize)]
struct WireToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<WireFunctionDelta>,
}

#[derive(Deserialize)]
struct WireFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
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
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    use super::*;
    use crate::tools;

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            model: "test-model".to_string(),
            system_prompt: "system prefix".to_string(),
            tools: tools::catalog(),
            messages: vec![Message::User {
                content: "hello".to_string(),
            }],
        }
    }

    async fn spawn_single_response_server(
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

        (format!("http://{addr}/v1/chat/completions"), captured, task)
    }

    #[tokio::test]
    async fn streams_fragmented_multibyte_utf8_sse_and_sends_stable_prefix_and_tools() {
        let sse_event =
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好Oops\"}}]}\n\ndata: [DONE]\n\n";
        let raw_bytes = sse_event.as_bytes();
        // Deliberately split mid-UTF-8 character ("你" is 3 bytes) across TCP chunks.
        let split_point = sse_event.find('你').expect("find CJK") + 1;
        let header =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                .to_vec();
        let part1 = raw_bytes[..split_point].to_vec();
        let part2 = raw_bytes[split_point..].to_vec();

        let (endpoint, captured, server) =
            spawn_single_response_server(vec![header, part1, part2], false, None).await;

        let provider = OpenAiChatProvider::with_timeout(
            endpoint,
            Some(SecretString::new("sk-test-token").expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build provider");

        let (tx, mut rx) = mpsc::channel(16);
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream should succeed");

        let mut text = String::new();
        while let Some(ProviderEvent::TextDelta(delta)) = rx.recv().await {
            text.push_str(&delta);
        }
        assert_eq!(text, "你好Oops");

        server.await.expect("server join");
        let raw_req = captured.lock().expect("lock").clone();
        assert!(
            raw_req.contains("authorization: Bearer sk-test-token")
                || raw_req.contains("Authorization: Bearer sk-test-token")
        );
        assert!(raw_req.contains("\"stream\":true"));
        assert!(raw_req.contains("\"role\":\"system\",\"content\":\"system prefix\""));

        // Verify static tool ordering: read -> write -> edit -> bash.
        let read_pos = raw_req.find("\"name\":\"read\"").expect("read tool");
        let write_pos = raw_req.find("\"name\":\"write\"").expect("write tool");
        let edit_pos = raw_req.find("\"name\":\"edit\"").expect("edit tool");
        let bash_pos = raw_req.find("\"name\":\"bash\"").expect("bash tool");
        assert!(read_pos < write_pos && write_pos < edit_pos && edit_pos < bash_pos);
    }

    #[tokio::test]
    async fn reassembles_fragmented_streamed_tool_calls_in_index_order() {
        let body = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Cargo.toml\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec();

        let (endpoint, _, server) = spawn_single_response_server(vec![body], false, None).await;
        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build provider");

        let (tx, mut rx) = mpsc::channel(8);
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream tool call");

        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_a").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
            }))
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn rejects_http_error_without_leaking_api_key() {
        let raw_key = "sk-never-leak-this-secret-key";
        let resp = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"invalid auth\"}}".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider = OpenAiChatProvider::with_timeout(
            endpoint,
            Some(SecretString::new(raw_key).expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build provider");

        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("401"));
        assert!(msg.contains("invalid auth"));
        assert!(!msg.contains(raw_key));
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn fails_on_malformed_sse_json_payload() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {bad-json\n\n".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build provider");

        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("malformed SSE JSON"));
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn fails_on_unexpected_eof_before_done_marker() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"cut\"}}]}\n\n".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build provider");

        let (tx, mut rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected EOF"));
        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::TextDelta("cut".to_string()))
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn enforces_max_response_bytes_limit() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"12345678901234567890\"}}]}\n\ndata: [DONE]\n\n".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider = OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 32)
            .expect("build provider");

        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("maximum size limit"));
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn enforces_timeout_and_mid_stream_cancellation() {
        // 1. Timeout contract on a stalled stream
        let release_timeout = Arc::new(Notify::new());
        let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".to_vec();
        let (endpoint, _, server_timeout) = spawn_single_response_server(
            vec![header.clone()],
            true,
            Some(Arc::clone(&release_timeout)),
        )
        .await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_millis(80), 64 * 1024)
                .expect("build provider");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        release_timeout.notify_one();
        server_timeout.await.expect("server join");

        // 2. Cancellation token aborts stalled stream immediately
        let release_cancel = Arc::new(Notify::new());
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_vec();
        let (endpoint, _, server_cancel) = spawn_single_response_server(
            vec![header, first],
            true,
            Some(Arc::clone(&release_cancel)),
        )
        .await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(10), 64 * 1024)
                .expect("build provider");
        let (tx, mut rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let stream_task = tokio::spawn(async move {
            provider
                .stream_completion(sample_request(), tx, cancel_clone)
                .await
        });

        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::TextDelta("hi".to_string()))
        );
        cancel.cancel();

        let err = stream_task.await.expect("join").unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        release_cancel.notify_one();
        server_cancel.await.expect("server join");
    }
}

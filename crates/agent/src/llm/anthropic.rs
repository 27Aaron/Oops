use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use oops_proto::{Config, SecretString, ToolCallId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::http_support::{build_http_client, read_sanitized_error_body};
use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Anthropic Messages API streaming provider.
pub struct AnthropicProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<SecretString>,
    timeout: Duration,
    max_response_bytes: usize,
}

impl AnthropicProvider {
    /// Creates a provider configured from validated [`Config`].
    pub fn new(config: &Config) -> Result<Self, AgentError> {
        Self::with_timeout(
            format!("{}/messages", config.base_url),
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
        let client = build_http_client(timeout)?;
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
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .json(&payload);
        if let Some(key) = &self.api_key {
            req = req.header("x-api-key", key.expose());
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
        let mut current_event: Option<String> = None;
        let mut partial_calls: BTreeMap<usize, PartialToolUse> = BTreeMap::new();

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
                if !line_buf.is_empty() {
                    let line = std::mem::take(&mut line_buf);
                    if handle_sse_line(&line, &tx, &cancel, &mut current_event, &mut partial_calls)
                        .await?
                        == StreamAction::Done
                    {
                        flush_tool_calls(partial_calls, &tx, &cancel).await?;
                        return Ok(());
                    }
                }
                return Err(AgentError::Provider {
                    message: "unexpected EOF before message_stop".to_string(),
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
                raw_line.pop();
                if raw_line.last() == Some(&b'\r') {
                    raw_line.pop();
                }

                if handle_sse_line(
                    &raw_line,
                    &tx,
                    &cancel,
                    &mut current_event,
                    &mut partial_calls,
                )
                .await?
                    == StreamAction::Done
                {
                    flush_tool_calls(partial_calls, &tx, &cancel).await?;
                    return Ok(());
                }
            }
        }
    }
}

impl Provider for AnthropicProvider {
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
struct PartialToolUse {
    id: String,
    name: String,
    arguments_json: String,
    initial_input_json: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum StreamAction {
    Continue,
    Done,
}

async fn flush_tool_calls(
    partial_calls: BTreeMap<usize, PartialToolUse>,
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
) -> Result<(), AgentError> {
    for (_, partial) in partial_calls {
        if partial.name.trim().is_empty() {
            return Err(AgentError::Provider {
                message: "received tool_use block without a tool name".to_string(),
            });
        }
        let id = if partial.id.is_empty() {
            ToolCallId::generate()
        } else {
            ToolCallId::parse(partial.id).map_err(|_| AgentError::Provider {
                message: "received invalid tool_use id from provider".to_string(),
            })?
        };
        let arguments_json = if !partial.arguments_json.is_empty() {
            partial.arguments_json
        } else if let Some(initial) = partial.initial_input_json {
            initial
        } else {
            "{}".to_string()
        };
        let call = ToolCallRequest {
            id,
            name: partial.name,
            arguments_json,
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
    current_event: &mut Option<String>,
    partial_calls: &mut BTreeMap<usize, PartialToolUse>,
) -> Result<StreamAction, AgentError> {
    if raw_line.is_empty() {
        *current_event = None;
        return Ok(StreamAction::Continue);
    }
    if raw_line[0] == b':' {
        return Ok(StreamAction::Continue);
    }

    let line = std::str::from_utf8(raw_line).map_err(|_| AgentError::Provider {
        message: "received invalid UTF-8 in SSE stream".to_string(),
    })?;

    if let Some(ev_name) = line.strip_prefix("event:") {
        *current_event = Some(ev_name.trim().to_string());
        return Ok(StreamAction::Continue);
    }

    let Some(rest) = line.strip_prefix("data:") else {
        return Ok(StreamAction::Continue);
    };
    let data = rest.strip_prefix(' ').unwrap_or(rest).trim_end();
    if data == "[DONE]" {
        return Ok(StreamAction::Done);
    }

    let event: WireStreamEvent =
        serde_json::from_str(data).map_err(|err| AgentError::Provider {
            message: format!("malformed SSE JSON payload: {err}"),
        })?;

    let kind = event
        .kind
        .as_deref()
        .or(current_event.as_deref())
        .unwrap_or("");

    match kind {
        "content_block_start" => {
            if let Some(block) = event.content_block
                && block.kind == "tool_use"
            {
                let idx = event.index.unwrap_or(partial_calls.len());
                let entry = partial_calls.entry(idx).or_default();
                if let Some(id) = block.id {
                    entry.id = id;
                }
                if let Some(name) = block.name {
                    entry.name = name;
                }
                if let Some(input) = block.input
                    && input.as_object().is_some_and(|map| !map.is_empty())
                    && let Ok(serialized) = serde_json::to_string(&input)
                {
                    entry.initial_input_json = Some(serialized);
                }
            }
        }
        "content_block_delta" => {
            if let Some(delta) = event.delta {
                match delta.kind.as_deref() {
                    Some("text_delta") => {
                        if let Some(text) = delta.text
                            && !text.is_empty()
                        {
                            tokio::select! {
                                () = cancel.cancelled() => {
                                    return Err(AgentError::Provider {
                                        message: "stream cancelled".to_string(),
                                    });
                                }
                                res = tx.send(ProviderEvent::TextDelta(text)) => {
                                    if res.is_err() {
                                        return Ok(StreamAction::Done);
                                    }
                                }
                            }
                        }
                    }
                    Some("input_json_delta") => {
                        if let (Some(idx), Some(partial_json)) = (event.index, delta.partial_json) {
                            partial_calls
                                .entry(idx)
                                .or_default()
                                .arguments_json
                                .push_str(&partial_json);
                        }
                    }
                    _ => {}
                }
            }
        }
        "message_stop" => return Ok(StreamAction::Done),
        "error" => {
            let message = event
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "provider stream error".to_string());
            return Err(AgentError::Provider { message });
        }
        _ => {}
    }

    Ok(StreamAction::Continue)
}

fn build_wire_request(request: &CompletionRequest) -> Result<WireMessagesRequest<'_>, AgentError> {
    let mut wire_messages: Vec<WireMessage> = Vec::with_capacity(request.messages.len());

    for msg in &request.messages {
        match msg {
            Message::User { content } => {
                push_block(
                    &mut wire_messages,
                    "user",
                    WireContentBlock::Text {
                        text: content.clone(),
                    },
                );
            }
            Message::Assistant {
                content,
                tool_calls,
            } => {
                let mut blocks = Vec::new();
                if !content.is_empty() || tool_calls.is_empty() {
                    blocks.push(WireContentBlock::Text {
                        text: content.clone(),
                    });
                }
                for tc in tool_calls {
                    let input: serde_json::Value = serde_json::from_str(&tc.arguments_json)
                        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
                    blocks.push(WireContentBlock::ToolUse {
                        id: tc.id.as_str().to_string(),
                        name: tc.name.clone(),
                        input,
                    });
                }
                wire_messages.push(WireMessage {
                    role: "assistant",
                    content: blocks,
                });
            }
            Message::Tool {
                tool_call_id,
                content,
            } => {
                // Consecutive tool results must be grouped into a single `user` message.
                push_block(
                    &mut wire_messages,
                    "user",
                    WireContentBlock::ToolResult {
                        tool_use_id: tool_call_id.as_str().to_string(),
                        content: content.clone(),
                    },
                );
            }
        }
    }

    let mut tools = Vec::with_capacity(request.tools.len());
    for def in request.tools {
        let input_schema: serde_json::Value =
            serde_json::from_str(def.parameters_schema).map_err(|err| AgentError::Provider {
                message: format!("invalid static schema for tool `{}`: {err}", def.name),
            })?;
        tools.push(WireTool {
            name: def.name,
            description: def.description,
            input_schema,
        });
    }

    let system = if request.system_prompt.is_empty() {
        None
    } else {
        Some(request.system_prompt.as_str())
    };

    Ok(WireMessagesRequest {
        model: &request.model,
        max_tokens: DEFAULT_MAX_TOKENS,
        stream: true,
        system,
        tools,
        messages: wire_messages,
    })
}

fn push_block(messages: &mut Vec<WireMessage>, role: &'static str, block: WireContentBlock) {
    if let Some(last) = messages.last_mut()
        && last.role == role
    {
        last.content.push(block);
        return;
    }
    messages.push(WireMessage {
        role,
        content: vec![block],
    });
}

#[derive(Serialize)]
struct WireMessagesRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    messages: Vec<WireMessage>,
}

#[derive(Serialize)]
struct WireMessage {
    role: &'static str,
    content: Vec<WireContentBlock>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
    },
}

#[derive(Serialize)]
struct WireTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: serde_json::Value,
}

#[derive(Deserialize)]
struct WireStreamEvent {
    #[serde(rename = "type")]
    kind: Option<String>,
    index: Option<usize>,
    content_block: Option<WireContentBlockStart>,
    delta: Option<WireDelta>,
    error: Option<WireErrorDetail>,
}

#[derive(Deserialize)]
struct WireContentBlockStart {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    name: Option<String>,
    input: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct WireDelta {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
    partial_json: Option<String>,
}

#[derive(Deserialize)]
struct WireErrorDetail {
    message: String,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Notify;

    use super::*;
    use crate::llm::http_support::test_server::spawn_single_response_server;
    use crate::tools;

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            model: "anthropic-sonnet".to_string(),
            system_prompt: "stable system prefix".to_string(),
            tools: tools::catalog(),
            messages: vec![
                Message::User {
                    content: "inspect".to_string(),
                },
                Message::Assistant {
                    content: String::new(),
                    tool_calls: vec![
                        ToolCallRequest {
                            id: ToolCallId::parse("toolu_1").expect("id"),
                            name: "read".to_string(),
                            arguments_json: r#"{"path":"a.rs"}"#.to_string(),
                        },
                        ToolCallRequest {
                            id: ToolCallId::parse("toolu_2").expect("id"),
                            name: "read".to_string(),
                            arguments_json: r#"{"path":"b.rs"}"#.to_string(),
                        },
                    ],
                },
                Message::Tool {
                    tool_call_id: ToolCallId::parse("toolu_1").expect("id"),
                    content: "1| a\n".to_string(),
                },
                Message::Tool {
                    tool_call_id: ToolCallId::parse("toolu_2").expect("id"),
                    content: "1| b\n".to_string(),
                },
            ],
        }
    }

    #[tokio::test]
    async fn sends_anthropic_headers_grouped_tool_results_stable_tools_and_streams_utf8() {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\"}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"你好Anthropic\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":15}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let raw = sse.as_bytes();
        let split = sse.find('你').expect("CJK") + 1;
        let header =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                .to_vec();

        let (endpoint, captured, server) = spawn_single_response_server(
            "/v1/messages",
            vec![header, raw[..split].to_vec(), raw[split..].to_vec()],
            false,
            None,
        )
        .await;

        let provider = AnthropicProvider::with_timeout(
            endpoint,
            Some(SecretString::new("sk-ant-test-token").expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build provider");

        let (tx, mut rx) = mpsc::channel(8);
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream anthropic");

        let mut text = String::new();
        while let Some(ProviderEvent::TextDelta(delta)) = rx.recv().await {
            text.push_str(&delta);
        }
        assert_eq!(text, "你好Anthropic");

        server.await.expect("server join");
        let raw_req = captured.lock().expect("lock").clone();
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("x-api-key: sk-ant-test-token")
        );
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("anthropic-version: 2023-06-01")
        );
        assert!(raw_req.contains("\"system\":\"stable system prefix\""));
        assert!(raw_req.contains("\"input_schema\""));

        // Verify static tool ordering: read -> write -> edit -> bash.
        let read_pos = raw_req.find("\"name\":\"read\"").expect("read");
        let write_pos = raw_req.find("\"name\":\"write\"").expect("write");
        let edit_pos = raw_req.find("\"name\":\"edit\"").expect("edit");
        let bash_pos = raw_req.find("\"name\":\"bash\"").expect("bash");
        assert!(read_pos < write_pos && write_pos < edit_pos && edit_pos < bash_pos);

        // Consecutive Tool messages must be grouped into a single user message.
        let body = raw_req.split_once("\r\n\r\n").expect("http body").1;
        let parsed: serde_json::Value = serde_json::from_str(body).expect("json body");
        let messages = parsed["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"].as_array().expect("blocks").len(), 2);
    }

    #[tokio::test]
    async fn reassembles_fragmented_tool_use_input_json_deltas_in_block_index_order() {
        let body = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_b\",\"name\":\"bash\",\"input\":{}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_a\",\"name\":\"read\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"Cargo.toml\\\"}\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"pwd\\\"}\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        )
        .as_bytes()
        .to_vec();

        let (endpoint, _, server) =
            spawn_single_response_server("/v1/messages", vec![body], false, None).await;
        let provider =
            AnthropicProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build");

        let (tx, mut rx) = mpsc::channel(8);
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream tool use");

        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("toolu_a").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
            }))
        );
        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("toolu_b").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"command":"pwd"}"#.to_string(),
            }))
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn handles_stream_error_http_error_eof_size_cap_timeout_and_cancel() {
        // 1. SSE error event
        let sse_err = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}\n\n"
        )
        .as_bytes()
        .to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/messages", vec![sse_err], false, None).await;
        let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("overloaded"));
        srv.await.expect("join");

        // 2. HTTP 401 never leaks API key
        let secret = "sk-ant-never-leak-key";
        let unauth = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"invalid x-api-key\"}}".to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/messages", vec![unauth], false, None).await;
        let provider = AnthropicProvider::with_timeout(
            ep,
            Some(SecretString::new(secret).expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401") && !err.to_string().contains(secret));
        srv.await.expect("join");

        // 3. Unexpected EOF before message_stop
        let eof = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cut\"}}\n\n".to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/messages", vec![eof], false, None).await;
        let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected EOF"));
        srv.await.expect("join");

        // 4. Max response bytes cap
        let big = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"12345678901234567890\"}}\n\n".to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/messages", vec![big], false, None).await;
        let provider =
            AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 32).expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("maximum size limit"));
        srv.await.expect("join");

        // 5. Timeout and mid-stream cancel
        let release_timeout = Arc::new(Notify::new());
        let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".to_vec();
        let (ep, _, srv) = spawn_single_response_server(
            "/v1/messages",
            vec![header.clone()],
            true,
            Some(Arc::clone(&release_timeout)),
        )
        .await;
        let provider =
            AnthropicProvider::with_timeout(ep, None, Duration::from_millis(80), 64 * 1024)
                .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        release_timeout.notify_one();
        srv.await.expect("join");

        let release_cancel = Arc::new(Notify::new());
        let first = b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".to_vec();
        let (ep, _, srv) = spawn_single_response_server(
            "/v1/messages",
            vec![header, first],
            true,
            Some(Arc::clone(&release_cancel)),
        )
        .await;
        let provider =
            AnthropicProvider::with_timeout(ep, None, Duration::from_secs(10), 64 * 1024)
                .expect("build");
        let (tx, mut rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let task = tokio::spawn(async move {
            provider
                .stream_completion(sample_request(), tx, cancel_clone)
                .await
        });
        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::TextDelta("hi".to_string()))
        );
        cancel.cancel();
        let err = task.await.expect("join").unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        release_cancel.notify_one();
        srv.await.expect("join");
    }
}

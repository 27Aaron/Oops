use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use oops_proto::{Config, SecretString, ToolCallId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::http_support::{
    SseDecoder, SseLineOutcome, build_http_client, cached_tool_schemas, send_and_stream_sse,
    send_event,
};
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

        let decoder = AnthropicSseDecoder {
            tx,
            cancel: cancel.clone(),
            current_event: None,
            stop_reason: None,
            partial_calls: BTreeMap::new(),
        };

        send_and_stream_sse(
            req,
            self.timeout,
            self.max_response_bytes,
            self.api_key.as_ref(),
            &cancel,
            "unexpected EOF before message_stop",
            decoder,
        )
        .await
    }
}

impl Provider for AnthropicProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        Box::pin(async move { self.run_stream(request, tx, cancel).await })
    }
}

#[derive(Default)]
struct PartialToolUse {
    id: String,
    name: String,
    arguments_json: String,
    initial_input_json: Option<String>,
}

struct AnthropicSseDecoder {
    tx: mpsc::Sender<ProviderEvent>,
    cancel: CancellationToken,
    current_event: Option<String>,
    stop_reason: Option<String>,
    partial_calls: BTreeMap<usize, PartialToolUse>,
}

impl SseDecoder for AnthropicSseDecoder {
    async fn on_line(&mut self, raw_line: &[u8]) -> Result<SseLineOutcome, AgentError> {
        if raw_line.is_empty() {
            self.current_event = None;
            return Ok(SseLineOutcome::Continue);
        }
        if raw_line[0] == b':' {
            return Ok(SseLineOutcome::Continue);
        }

        let line = std::str::from_utf8(raw_line).map_err(|_| AgentError::Provider {
            message: "received invalid UTF-8 in SSE stream".to_string(),
        })?;

        if let Some(ev_name) = line.strip_prefix("event:") {
            self.current_event = Some(ev_name.trim().to_string());
            return Ok(SseLineOutcome::Continue);
        }

        let Some(rest) = line.strip_prefix("data:") else {
            return Ok(SseLineOutcome::Continue);
        };
        let data = rest.strip_prefix(' ').unwrap_or(rest).trim_end();
        if data == "[DONE]" {
            return Ok(SseLineOutcome::Done);
        }

        let event: WireStreamEvent =
            serde_json::from_str(data).map_err(|err| AgentError::Provider {
                message: format!("malformed SSE JSON payload: {err}"),
            })?;

        let kind = event
            .kind
            .as_deref()
            .or(self.current_event.as_deref())
            .unwrap_or("");

        match kind {
            "content_block_start" => {
                if let Some(block) = event.content_block
                    && block.kind == "tool_use"
                {
                    let idx = event.index.unwrap_or(self.partial_calls.len());
                    let entry = self.partial_calls.entry(idx).or_default();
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
                                && !send_event(
                                    &self.tx,
                                    &self.cancel,
                                    ProviderEvent::TextDelta(text),
                                )
                                .await?
                            {
                                return Ok(SseLineOutcome::Done);
                            }
                        }
                        Some("input_json_delta") => {
                            if let (Some(idx), Some(partial_json)) =
                                (event.index, delta.partial_json)
                            {
                                self.partial_calls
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
            "message_delta" => {
                if let Some(reason) = event.delta.and_then(|d| d.stop_reason) {
                    self.stop_reason = Some(reason);
                }
            }
            "message_stop" => return Ok(SseLineOutcome::Done),
            "error" => {
                let message = event
                    .error
                    .map(|e| e.message)
                    .unwrap_or_else(|| "provider stream error".to_string());
                return Err(AgentError::Provider { message });
            }
            _ => {}
        }

        Ok(SseLineOutcome::Continue)
    }

    async fn finish(self) -> Result<(), AgentError> {
        if let Some(reason) = self.stop_reason.as_deref()
            && matches!(reason, "max_tokens" | "refusal")
        {
            return Err(AgentError::Provider {
                message: format!("response incomplete: stop_reason={reason}"),
            });
        }

        for (_, partial) in self.partial_calls {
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
            if !send_event(&self.tx, &self.cancel, ProviderEvent::ToolCall(call)).await? {
                return Ok(());
            }
        }
        Ok(())
    }
}

fn build_wire_request(request: &CompletionRequest) -> Result<WireMessagesRequest<'_>, AgentError> {
    let mut wire_messages: Vec<WireMessage> = Vec::with_capacity(request.messages.len());

    for msg in &request.messages {
        match msg {
            Message::User { content } => {
                let text = if content.trim().is_empty() {
                    "(empty message)".to_string()
                } else {
                    content.clone()
                };
                push_block(
                    &mut wire_messages,
                    "user",
                    WireContentBlock::Text {
                        text,
                        cache_control: None,
                    },
                );
            }
            Message::Assistant {
                content,
                tool_calls,
            } => {
                let mut blocks = Vec::new();
                if !content.trim().is_empty() {
                    blocks.push(WireContentBlock::Text {
                        text: content.clone(),
                        cache_control: None,
                    });
                }
                for tc in tool_calls {
                    let input = match serde_json::from_str::<serde_json::Value>(&tc.arguments_json)
                    {
                        Ok(val) if val.is_object() => val,
                        _ => serde_json::Value::Object(serde_json::Map::new()),
                    };
                    blocks.push(WireContentBlock::ToolUse {
                        id: tc.id.as_str().to_string(),
                        name: tc.name.clone(),
                        input,
                        cache_control: None,
                    });
                }
                if blocks.is_empty() {
                    blocks.push(WireContentBlock::Text {
                        text: "(empty response)".to_string(),
                        cache_control: None,
                    });
                }
                wire_messages.push(WireMessage {
                    role: "assistant",
                    content: blocks,
                });
            }
            Message::Tool {
                tool_call_id,
                ok,
                content,
            } => {
                // Consecutive tool results must be grouped into a single `user` message.
                push_block(
                    &mut wire_messages,
                    "user",
                    WireContentBlock::ToolResult {
                        tool_use_id: tool_call_id.as_str().to_string(),
                        content: content.clone(),
                        is_error: !ok,
                        cache_control: None,
                    },
                );
            }
        }
    }

    // Place an incremental cache breakpoint on the latest user/tool block so
    // growing multi-turn history reuses Anthropic's prompt cache.
    if let Some(last_msg) = wire_messages.last_mut()
        && let Some(last_block) = last_msg.content.last_mut()
    {
        last_block.set_cache_control(CacheControl::ephemeral());
    }

    let mut tools: Vec<WireTool<'_>> = cached_tool_schemas(request.tools)?
        .into_iter()
        .map(|(def, input_schema)| WireTool {
            name: def.name,
            description: def.description,
            input_schema,
            cache_control: None,
        })
        .collect();
    if let Some(last_tool) = tools.last_mut() {
        last_tool.cache_control = Some(CacheControl::ephemeral());
    }

    let system = if request.system_prompt.trim().is_empty() {
        Vec::new()
    } else {
        vec![WireSystemBlock {
            kind: "text",
            text: request.system_prompt.as_str(),
            cache_control: Some(CacheControl::ephemeral()),
        }]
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
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl CacheControl {
    const fn ephemeral() -> Self {
        Self { kind: "ephemeral" }
    }
}

#[derive(Serialize)]
struct WireSystemBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct WireMessagesRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<WireSystemBlock<'a>>,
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
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

impl WireContentBlock {
    fn set_cache_control(&mut self, control: CacheControl) {
        match self {
            Self::Text { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. } => *cache_control = Some(control),
        }
    }
}

#[derive(Serialize)]
struct WireTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: Cow<'static, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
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
    stop_reason: Option<String>,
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
                    ok: true,
                    content: "1| a\n".to_string(),
                },
                Message::Tool {
                    tool_call_id: ToolCallId::parse("toolu_2").expect("id"),
                    ok: false,
                    content: "file not found".to_string(),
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
        assert!(raw_req.contains("\"input_schema\""));

        // Verify static tool ordering: read -> write -> edit -> bash.
        let read_pos = raw_req.find("\"name\":\"read\"").expect("read");
        let write_pos = raw_req.find("\"name\":\"write\"").expect("write");
        let edit_pos = raw_req.find("\"name\":\"edit\"").expect("edit");
        let bash_pos = raw_req.find("\"name\":\"bash\"").expect("bash");
        assert!(read_pos < write_pos && write_pos < edit_pos && edit_pos < bash_pos);

        // Verify structured system prompt caching, last-tool caching, grouped tool results,
        // and `is_error` forwarding.
        let body = raw_req.split_once("\r\n\r\n").expect("http body").1;
        let parsed: serde_json::Value = serde_json::from_str(body).expect("json body");
        assert_eq!(parsed["system"][0]["text"], "stable system prefix");
        assert_eq!(parsed["system"][0]["cache_control"]["type"], "ephemeral");

        let tools_arr = parsed["tools"].as_array().expect("tools array");
        assert_eq!(
            tools_arr.last().expect("last tool")["cache_control"]["type"],
            "ephemeral"
        );

        let messages = parsed["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["role"], "user");
        let tool_blocks = messages[2]["content"].as_array().expect("blocks");
        assert_eq!(tool_blocks.len(), 2);
        assert!(tool_blocks[0].get("is_error").is_none());
        assert_eq!(tool_blocks[1]["is_error"], serde_json::Value::Bool(true));
        assert_eq!(tool_blocks[1]["cache_control"]["type"], "ephemeral");
    }

    #[tokio::test]
    async fn coerces_non_object_tool_input_avoids_empty_text_and_errors_on_max_tokens() {
        let req = CompletionRequest {
            model: "anthropic-sonnet".to_string(),
            system_prompt: String::new(),
            tools: tools::catalog(),
            messages: vec![
                Message::User {
                    content: "hi".to_string(),
                },
                Message::Assistant {
                    content: String::new(),
                    tool_calls: Vec::new(),
                },
                Message::User {
                    content: "retry".to_string(),
                },
                Message::Assistant {
                    content: String::new(),
                    tool_calls: vec![ToolCallRequest {
                        id: ToolCallId::parse("toolu_bad").expect("id"),
                        name: "read".to_string(),
                        arguments_json: "null".to_string(),
                    }],
                },
                Message::Tool {
                    tool_call_id: ToolCallId::parse("toolu_bad").expect("id"),
                    ok: false,
                    content: "invalid arguments".to_string(),
                },
            ],
        };

        let wire = build_wire_request(&req).expect("build wire request");
        let json: serde_json::Value = serde_json::to_value(&wire).expect("serialize wire request");
        // Empty assistant turn must never emit an empty text block.
        let asst_text = json["messages"][1]["content"][0]["text"]
            .as_str()
            .expect("assistant text");
        assert!(!asst_text.trim().is_empty());
        // Non-object JSON arguments ("null") must coerce to `{}` object for Anthropic.
        assert!(json["messages"][3]["content"][0]["input"].is_object());

        // `message_delta` with `stop_reason: "max_tokens"` must surface as an error.
        let sse = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cut\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        )
        .as_bytes()
        .to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/messages", vec![sse], false, None).await;
        let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("max_tokens"));
        srv.await.expect("join");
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

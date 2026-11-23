use std::collections::BTreeMap;

use futures_util::StreamExt;
use oops_proto::{
    ContentBlock, Event, Message, OopsError, ResolvedProviderConfig, Role, SecretString,
    StopReason, TokenUsage, ToolCallId, ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::http::{
    AttemptError, DEFAULT_RETRY_BASE_MS, MAX_ERROR_BODY_BYTES, build_http_client,
    classify_error_code, classify_http_error, classify_send_error, deserialize_null_default,
    endpoint_with_v1, parse_json_error_body, parse_retry_after, read_error_body, run_with_retries,
    truncate_utf8, validate_sse_response, validate_tool_input_json,
};
use crate::llm::sse::SseParser;
use crate::llm::{
    BoxFuture, CompletionRequest, CompletionResponse, LlmProvider, format_tool_result_content,
    redact_secret,
};

pub struct OpenAiChatClient {
    http: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: SecretString,
    max_retries: usize,
    retry_base_ms: u64,
}

impl OpenAiChatClient {
    pub fn from_config(config: &ResolvedProviderConfig) -> Result<Self, OopsError> {
        Ok(Self {
            http: build_http_client()?,
            endpoint: endpoint_with_v1(&config.base_url, "chat/completions"),
            model: config.model.clone(),
            api_key: config.api_key.clone(),
            max_retries: config.max_retries,
            retry_base_ms: DEFAULT_RETRY_BASE_MS,
        })
    }

    async fn stream_once(
        &self,
        body: &WireChatRequest<'_>,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<CompletionResponse, AttemptError> {
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(AttemptError::fatal(OopsError::Cancelled)),
            res = self.http
                .post(&self.endpoint)
                .bearer_auth(self.api_key.expose())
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

        // 流式帧发出后不再重试，避免重复输出增量文本。
        self.consume_stream(response, events, cancel)
            .await
            .map_err(AttemptError::fatal)
    }

    async fn consume_stream(
        &self,
        response: reqwest::Response,
        events: &mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<CompletionResponse, OopsError> {
        let mut byte_stream = response.bytes_stream();
        let mut parser = SseParser::default();
        let mut acc = ChatAccumulator::default();

        loop {
            let next_chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                chunk = byte_stream.next() => chunk,
            };

            match next_chunk {
                Some(Ok(bytes)) => {
                    for frame in parser.push(&bytes)? {
                        acc.handle_frame(
                            frame.event.as_deref(),
                            &frame.data,
                            &self.api_key,
                            events,
                        )
                        .await?;
                    }
                }
                Some(Err(err)) => {
                    let msg = redact_secret(&err.to_string(), &self.api_key);
                    return Err(OopsError::Network(format!("stream read error: {msg}")));
                }
                None => {
                    for frame in parser.finish()? {
                        acc.handle_frame(
                            frame.event.as_deref(),
                            &frame.data,
                            &self.api_key,
                            events,
                        )
                        .await?;
                    }
                    break;
                }
            }
        }

        acc.finalize(events).await
    }
}

impl LlmProvider for OpenAiChatClient {
    fn stream_completion<'a>(
        &'a self,
        request: &'a CompletionRequest,
        events: &'a mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
        Box::pin(async move {
            let body = build_wire_request(&self.model, request)?;
            run_with_retries(
                self.max_retries,
                self.retry_base_ms,
                events,
                &cancel,
                || self.stream_once(&body, events, &cancel),
            )
            .await
        })
    }
}

#[derive(Serialize)]
struct WireChatRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    stream: bool,
    stream_options: WireStreamOptions,
    messages: Vec<WireChatMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireChatTool>,
}

#[derive(Serialize)]
struct WireStreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct WireChatTool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireChatFunction,
}

#[derive(Serialize)]
struct WireChatFunction {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Serialize)]
struct WireChatMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<WireOutToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Serialize)]
struct WireOutToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireOutFunctionCall,
}

#[derive(Serialize)]
struct WireOutFunctionCall {
    name: String,
    arguments: String,
}

fn uses_max_completion_tokens(model: &str) -> bool {
    let base = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    ["o1", "o3", "o4", "gpt-5"].iter().any(|prefix| {
        base == *prefix
            || base
                .strip_prefix(prefix)
                .is_some_and(|rest| matches!(rest.as_bytes().first(), Some(b'-' | b'_' | b'.')))
    })
}

fn build_wire_request<'a>(
    model: &'a str,
    request: &'a CompletionRequest,
) -> Result<WireChatRequest<'a>, OopsError> {
    let mut messages = Vec::new();
    if !request.system_prompt.trim().is_empty() {
        messages.push(WireChatMessage {
            role: "system",
            content: Some(request.system_prompt.clone()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        });
    }

    for msg in &request.messages {
        match msg.role {
            Role::User => {
                let mut text_parts = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        } => {
                            messages.push(WireChatMessage {
                                role: "tool",
                                content: Some(format_tool_result_content(content, *is_error)),
                                reasoning_content: None,
                                tool_calls: None,
                                tool_call_id: Some(tool_use_id.as_str().to_owned()),
                            });
                        }
                        ContentBlock::Text { text } if !text.is_empty() => {
                            text_parts.push(text.as_str());
                        }
                        _ => {}
                    }
                }
                if !text_parts.is_empty() {
                    messages.push(WireChatMessage {
                        role: "user",
                        content: Some(text_parts.join("\n")),
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                    });
                }
            }
            Role::Assistant => {
                let mut text_parts = Vec::new();
                let mut thinking_parts = Vec::new();
                let mut tool_calls = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } if !text.is_empty() => {
                            text_parts.push(text.as_str());
                        }
                        ContentBlock::Thinking { text, .. } if !text.is_empty() => {
                            thinking_parts.push(text.as_str());
                        }
                        ContentBlock::ToolUse {
                            id,
                            name,
                            input_json,
                        } => {
                            tool_calls.push(WireOutToolCall {
                                id: id.as_str().to_owned(),
                                kind: "function",
                                function: WireOutFunctionCall {
                                    name: name.clone(),
                                    arguments: if input_json.trim().is_empty() {
                                        "{}".to_owned()
                                    } else {
                                        input_json.clone()
                                    },
                                },
                            });
                        }
                        _ => {}
                    }
                }
                // 避免产出既无 content 又无 tool_calls 的空 assistant 消息触发 400。
                if text_parts.is_empty() && tool_calls.is_empty() {
                    continue;
                }
                let reasoning_content = if !tool_calls.is_empty() && !thinking_parts.is_empty() {
                    Some(thinking_parts.join("\n"))
                } else {
                    None
                };
                messages.push(WireChatMessage {
                    role: "assistant",
                    content: if text_parts.is_empty() {
                        None
                    } else {
                        Some(text_parts.join(""))
                    },
                    reasoning_content,
                    tool_calls: if tool_calls.is_empty() {
                        None
                    } else {
                        Some(tool_calls)
                    },
                    tool_call_id: None,
                });
            }
        }
    }

    let mut tools = Vec::with_capacity(request.tools.len());
    for ToolSpec {
        name,
        description,
        input_schema_json,
    } in &request.tools
    {
        let parameters: Value = serde_json::from_str(input_schema_json).map_err(|err| {
            OopsError::Protocol(format!("invalid tool schema JSON for `{name}`: {err}"))
        })?;
        tools.push(WireChatTool {
            kind: "function",
            function: WireChatFunction {
                name: name.clone(),
                description: description.clone(),
                parameters,
            },
        });
    }

    let (max_tokens, max_completion_tokens) = if uses_max_completion_tokens(model) {
        (None, Some(request.max_tokens))
    } else {
        (Some(request.max_tokens), None)
    };

    Ok(WireChatRequest {
        model,
        max_tokens,
        max_completion_tokens,
        stream: true,
        stream_options: WireStreamOptions {
            include_usage: true,
        },
        messages,
        tools,
    })
}

#[derive(Deserialize)]
struct WireChatChunk {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    choices: Vec<WireChatChoice>,
    #[serde(default)]
    usage: Option<WireChatUsage>,
    #[serde(default)]
    error: Option<WireChatError>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireChatError {
    Object {
        #[serde(default)]
        message: Option<String>,
        #[serde(rename = "type", default)]
        kind: Option<String>,
        #[serde(default)]
        code: Option<Value>,
    },
    Text(String),
}

#[derive(Deserialize)]
struct WireChatChoice {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    delta: WireChatDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct WireChatDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tool_calls: Vec<WireDeltaToolCall>,
}

#[derive(Deserialize)]
struct WireDeltaToolCall {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<WireDeltaFunction>,
}

#[derive(Deserialize)]
struct WireDeltaFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct WireChatUsage {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    prompt_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<WirePromptDetails>,
}

#[derive(Deserialize)]
struct WirePromptDetails {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    cached_tokens: u64,
}

struct PartialToolCall {
    id: ToolCallId,
    name: String,
    arguments: String,
    started: bool,
    pending_deltas: Vec<String>,
}

#[derive(Default)]
struct ChatAccumulator {
    text: String,
    thinking: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    stop_reason: Option<StopReason>,
    usage: TokenUsage,
    done_received: bool,
}

impl ChatAccumulator {
    async fn handle_frame(
        &mut self,
        event: Option<&str>,
        data: &str,
        api_key: &SecretString,
        events: &mpsc::Sender<Event>,
    ) -> Result<(), OopsError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if event == Some("error") {
            if let Some(err) = parse_json_error_body(trimmed, api_key) {
                return Err(err);
            }
            let safe = truncate_utf8(&redact_secret(trimmed, api_key), MAX_ERROR_BODY_BYTES);
            return Err(OopsError::Protocol(format!("OpenAI chat error: {safe}")));
        }
        if trimmed == "[DONE]" {
            self.done_received = true;
            return Ok(());
        }
        let chunk: WireChatChunk = serde_json::from_str(trimmed)
            .map_err(|err| OopsError::Protocol(format!("invalid OpenAI chat chunk: {err}")))?;

        if let Some(err) = chunk.error {
            return Err(classify_wire_chat_error(err, trimmed, api_key));
        }

        if let Some(usage) = chunk.usage {
            self.usage = TokenUsage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
                cache_read_input_tokens: usage
                    .prompt_tokens_details
                    .map(|d| d.cached_tokens)
                    .unwrap_or(0),
                cache_creation_input_tokens: 0,
            };
            let _ = events.send(Event::UsageUpdated { usage: self.usage }).await;
        }

        for choice in chunk.choices {
            if let Some(reasoning) = choice.delta.reasoning_content
                && !reasoning.is_empty()
            {
                self.thinking.push_str(&reasoning);
                let _ = events.send(Event::ThinkingDelta { text: reasoning }).await;
            }
            if let Some(text) = choice.delta.content
                && !text.is_empty()
            {
                self.text.push_str(&text);
                let _ = events.send(Event::TextDelta { text }).await;
            }
            for tc in choice.delta.tool_calls {
                let entry = self
                    .tool_calls
                    .entry(tc.index)
                    .or_insert_with(|| PartialToolCall {
                        id: ToolCallId::new(format!("call_{}", tc.index)),
                        name: String::new(),
                        arguments: String::new(),
                        started: false,
                        pending_deltas: Vec::new(),
                    });
                if let Some(id) = tc.id
                    && !id.is_empty()
                {
                    entry.id = ToolCallId::new(id);
                }
                if let Some(func) = tc.function {
                    if let Some(name) = func.name
                        && !name.is_empty()
                    {
                        entry.name.push_str(&name);
                    }
                    // 延迟到参数开始到达或流结束再发 ToolCallStarted，避免分片 name 或晚到 id 失配。
                    if let Some(args) = func.arguments
                        && !args.is_empty()
                    {
                        entry.arguments.push_str(&args);
                        if !entry.started {
                            if !entry.name.is_empty() {
                                entry.started = true;
                                let _ = events
                                    .send(Event::ToolCallStarted {
                                        id: entry.id.clone(),
                                        name: entry.name.clone(),
                                    })
                                    .await;
                                for buffered in entry.pending_deltas.drain(..) {
                                    let _ = events
                                        .send(Event::ToolCallDelta {
                                            id: entry.id.clone(),
                                            input_json_delta: buffered,
                                        })
                                        .await;
                                }
                                let _ = events
                                    .send(Event::ToolCallDelta {
                                        id: entry.id.clone(),
                                        input_json_delta: args,
                                    })
                                    .await;
                            } else {
                                entry.pending_deltas.push(args);
                            }
                        } else {
                            let _ = events
                                .send(Event::ToolCallDelta {
                                    id: entry.id.clone(),
                                    input_json_delta: args,
                                })
                                .await;
                        }
                    }
                }
            }
            if let Some(reason) = choice.finish_reason {
                self.stop_reason = Some(match reason.as_str() {
                    "stop" => StopReason::EndTurn,
                    "tool_calls" => StopReason::ToolUse,
                    "length" => StopReason::MaxTokens,
                    other => StopReason::Unknown(other.to_owned()),
                });
            }
        }
        Ok(())
    }

    async fn finalize(self, events: &mpsc::Sender<Event>) -> Result<CompletionResponse, OopsError> {
        if !self.done_received && self.stop_reason.is_none() {
            return Err(OopsError::Network(
                "incomplete OpenAI chat stream: missing finish_reason or [DONE]".to_owned(),
            ));
        }
        let mut content = Vec::new();
        if !self.thinking.is_empty() {
            content.push(ContentBlock::Thinking {
                text: self.thinking,
                signature: None,
            });
        }
        if !self.text.is_empty() {
            content.push(ContentBlock::Text { text: self.text });
        }
        for (_, tc) in self.tool_calls {
            if tc.name.trim().is_empty() {
                return Err(OopsError::Protocol(
                    "incomplete tool call: missing function name".to_owned(),
                ));
            }
            let input_json = validate_tool_input_json(&tc.arguments)?;
            if !tc.started {
                let _ = events
                    .send(Event::ToolCallStarted {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                    })
                    .await;
                for buffered in tc.pending_deltas {
                    let _ = events
                        .send(Event::ToolCallDelta {
                            id: tc.id.clone(),
                            input_json_delta: buffered,
                        })
                        .await;
                }
            }
            let _ = events
                .send(Event::ToolCallCompleted {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    input_json: input_json.clone(),
                })
                .await;
            content.push(ContentBlock::ToolUse {
                id: tc.id,
                name: tc.name,
                input_json,
            });
        }
        let has_tools = content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
        let stop_reason = self.stop_reason.unwrap_or(if has_tools {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        });
        Ok(CompletionResponse {
            message: Message::assistant(content),
            stop_reason,
            usage: self.usage,
        })
    }
}

fn classify_wire_chat_error(
    err: WireChatError,
    fallback: &str,
    api_key: &SecretString,
) -> OopsError {
    match err {
        WireChatError::Object {
            message,
            kind,
            code,
        } => {
            let code_str = code.and_then(|v| match v {
                Value::String(s) => Some(s),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
            let raw_msg = message.as_deref().unwrap_or(fallback);
            let safe_msg = truncate_utf8(&redact_secret(raw_msg, api_key), MAX_ERROR_BODY_BYTES);
            classify_error_code(code_str.as_deref(), kind.as_deref(), &safe_msg)
        }
        WireChatError::Text(msg) => {
            let safe_msg = truncate_utf8(&redact_secret(&msg, api_key), MAX_ERROR_BODY_BYTES);
            OopsError::Protocol(safe_msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use oops_proto::ProviderKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn streams_text_tool_calls_and_usage() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":9,\"prompt_tokens_details\":{\"cached_tokens\":10}}}\n\n",
            "data: [DONE]\n\n",
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let cfg = ResolvedProviderConfig {
            profile_name: None,
            provider: ProviderKind::OpenAiChat,
            base_url: format!("http://{addr}"),
            model: "gpt-test".into(),
            max_tokens: 1024,
            context_window: 200_000,
            thinking: None,
            api_key: SecretString::new("sk-test"),
            max_turns: 50,
            max_retries: 0,
        };
        let client = OpenAiChatClient::from_config(&cfg).unwrap();
        let (tx, _rx) = mpsc::channel(32);
        let resp = client
            .stream_completion(
                &CompletionRequest {
                    system_prompt: "sys".into(),
                    messages: vec![Message::user_text("hi")],
                    tools: Vec::new(),
                    max_tokens: 128,
                    thinking: None,
                },
                &tx,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(resp.usage.input_tokens, 20);
        assert_eq!(resp.usage.cache_read_input_tokens, 10);
        assert_eq!(resp.message.content.len(), 3);
    }

    async fn serve_single_http(raw_response: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(raw_response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        format!("http://{addr}")
    }

    fn test_client(base_url: String) -> OpenAiChatClient {
        let cfg = ResolvedProviderConfig {
            profile_name: None,
            provider: ProviderKind::OpenAiChat,
            base_url,
            model: "gpt-test".into(),
            max_tokens: 1024,
            context_window: 200_000,
            thinking: None,
            api_key: SecretString::new("sk-test"),
            max_turns: 50,
            max_retries: 0,
        };
        OpenAiChatClient::from_config(&cfg).unwrap()
    }

    fn simple_req() -> CompletionRequest {
        CompletionRequest {
            system_prompt: "sys".into(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 128,
            thinking: None,
        }
    }

    #[tokio::test]
    async fn rejects_non_sse_html_response() {
        let html = "<html>bad gateway</html>";
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            html.len(),
            html
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, _rx) = mpsc::channel(8);
        let err = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Protocol(_)));
        assert!(err.to_string().contains("text/html"));
    }

    #[tokio::test]
    async fn rejects_incomplete_stream_without_finish_or_done() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, _rx) = mpsc::channel(8);
        let err = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Network(_)));
    }

    #[tokio::test]
    async fn rejects_truncated_tool_arguments_json() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, _rx) = mpsc::channel(16);
        let err = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Protocol(_)));
    }

    #[tokio::test]
    async fn handles_mid_stream_error_payload_and_event() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"quota exceeded sk-test\"}}\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, _rx) = mpsc::channel(16);
        let err = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::RateLimited(_)));
        assert!(!err.to_string().contains("sk-test"));
        assert!(err.to_string().contains("[REDACTED]"));

        let sse_event = "event: error\ndata: {\"error\":{\"code\":\"server_error\",\"message\":\"upstream fail\"}}\n\n";
        let resp_event = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_event.len(),
            sse_event
        );
        let client2 = test_client(serve_single_http(resp_event).await);
        let err2 = client2
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err2, OopsError::Network(_)));
    }

    #[tokio::test]
    async fn accepts_explicit_null_fields_in_chat_chunks() {
        let sse = concat!(
            "data: {\"choices\":null,\"usage\":null}\n\n",
            "data: {\"choices\":[{\"delta\":null,\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\",\"reasoning_content\":null,\"tool_calls\":null},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":null,\"completion_tokens\":5,\"prompt_tokens_details\":{\"cached_tokens\":null}}}\n\n",
            "data: [DONE]\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, _rx) = mpsc::channel(16);
        let out = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::EndTurn);
        assert_eq!(out.usage.input_tokens, 0);
        assert_eq!(out.usage.output_tokens, 5);
        assert_eq!(out.usage.cache_read_input_tokens, 0);
        assert_eq!(
            out.message.content,
            vec![ContentBlock::Text {
                text: "hello".into()
            }]
        );
    }

    #[test]
    fn build_wire_request_handles_reasoning_models_empty_assistant_and_tool_error() {
        let req = CompletionRequest {
            system_prompt: "sys".into(),
            messages: vec![
                Message::user_text("hi"),
                Message::assistant(vec![ContentBlock::Thinking {
                    text: "only thought".into(),
                    signature: None,
                }]),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "need file".into(),
                        signature: None,
                    },
                    ContentBlock::ToolUse {
                        id: ToolCallId::new("call_1"),
                        name: "read".into(),
                        input_json: r#"{"path":"a.rs"}"#.into(),
                    },
                ]),
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: ToolCallId::new("call_1"),
                        content: "permission denied".into(),
                        is_error: true,
                    }],
                },
            ],
            tools: Vec::new(),
            max_tokens: 512,
            thinking: None,
        };

        let wire_o3 = build_wire_request("o3-mini", &req).unwrap();
        let json_o3 = serde_json::to_value(&wire_o3).unwrap();
        assert!(json_o3.get("max_tokens").is_none());
        assert_eq!(json_o3["max_completion_tokens"], 512);

        let wire_gpt5 = build_wire_request("openai/gpt-5", &req).unwrap();
        let json_gpt5 = serde_json::to_value(&wire_gpt5).unwrap();
        assert!(json_gpt5.get("max_tokens").is_none());
        assert_eq!(json_gpt5["max_completion_tokens"], 512);

        let wire_4o = build_wire_request("gpt-4o", &req).unwrap();
        let json_4o = serde_json::to_value(&wire_4o).unwrap();
        assert_eq!(json_4o["max_tokens"], 512);
        assert!(json_4o.get("max_completion_tokens").is_none());

        // system + user + assistant(tool_call + reasoning_content) + tool(error prefix)
        let msgs = json_4o["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["reasoning_content"], "need file");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["content"], "[tool_error]\npermission denied");
    }

    #[tokio::test]
    async fn handles_missing_index_split_name_and_late_id_consistently() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"name\":\"re\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_real\",\"function\":{\"name\":\"ad\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, mut rx) = mpsc::channel(32);
        let out = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            out.message.content,
            vec![ContentBlock::ToolUse {
                id: ToolCallId::new("call_real"),
                name: "read".into(),
                input_json: r#"{"path":"a.rs"}"#.into(),
            }]
        );

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(
            events,
            vec![
                Event::ToolCallStarted {
                    id: ToolCallId::new("call_real"),
                    name: "read".into(),
                },
                Event::ToolCallDelta {
                    id: ToolCallId::new("call_real"),
                    input_json_delta: r#"{"path":"a.rs"}"#.into(),
                },
                Event::ToolCallCompleted {
                    id: ToolCallId::new("call_real"),
                    name: "read".into(),
                    input_json: r#"{"path":"a.rs"}"#.into(),
                },
            ]
        );
    }
}

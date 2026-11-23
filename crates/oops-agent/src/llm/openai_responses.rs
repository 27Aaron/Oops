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
    endpoint_with_v1, parse_retry_after, read_error_body, run_with_retries, truncate_utf8,
    validate_sse_response, validate_tool_input_json,
};
use crate::llm::sse::SseParser;
use crate::llm::{
    BoxFuture, CompletionRequest, CompletionResponse, LlmProvider, format_tool_result_content,
    redact_secret,
};

pub struct OpenAiResponsesClient {
    http: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: SecretString,
    max_retries: usize,
    retry_base_ms: u64,
}

impl OpenAiResponsesClient {
    pub fn from_config(config: &ResolvedProviderConfig) -> Result<Self, OopsError> {
        Ok(Self {
            http: build_http_client()?,
            endpoint: endpoint_with_v1(&config.base_url, "responses"),
            model: config.model.clone(),
            api_key: config.api_key.clone(),
            max_retries: config.max_retries,
            retry_base_ms: DEFAULT_RETRY_BASE_MS,
        })
    }

    async fn stream_once(
        &self,
        body: &WireResponsesRequest<'_>,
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
        let mut acc = ResponsesAccumulator::default();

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

impl LlmProvider for OpenAiResponsesClient {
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
struct WireResponsesRequest<'a> {
    model: &'a str,
    max_output_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    input: Vec<WireInputItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireResponsesTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<WireReasoning>,
}

#[derive(Serialize)]
struct WireReasoning {
    effort: &'static str,
}

#[derive(Serialize)]
struct WireResponsesTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireInputItem {
    Message {
        role: &'static str,
        content: String,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: String,
    },
}

fn build_wire_request<'a>(
    model: &'a str,
    request: &'a CompletionRequest,
) -> Result<WireResponsesRequest<'a>, OopsError> {
    let mut input = Vec::new();
    for msg in &request.messages {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let mut text_parts = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => text_parts.push(text.as_str()),
                ContentBlock::Text { .. } => {}
                ContentBlock::ToolUse {
                    id,
                    name,
                    input_json,
                } => {
                    if !text_parts.is_empty() {
                        input.push(WireInputItem::Message {
                            role,
                            content: text_parts.join("\n"),
                        });
                        text_parts.clear();
                    }
                    input.push(WireInputItem::FunctionCall {
                        call_id: id.as_str().to_owned(),
                        name: name.clone(),
                        arguments: if input_json.trim().is_empty() {
                            "{}".to_owned()
                        } else {
                            input_json.clone()
                        },
                    });
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    input.push(WireInputItem::FunctionCallOutput {
                        call_id: tool_use_id.as_str().to_owned(),
                        output: format_tool_result_content(content, *is_error),
                    });
                }
                ContentBlock::Thinking { .. } => {}
            }
        }
        if !text_parts.is_empty() {
            input.push(WireInputItem::Message {
                role,
                content: text_parts.join("\n"),
            });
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
        tools.push(WireResponsesTool {
            kind: "function",
            name: name.clone(),
            description: description.clone(),
            parameters,
        });
    }

    let instructions = if request.system_prompt.trim().is_empty() {
        None
    } else {
        Some(request.system_prompt.as_str())
    };

    let reasoning = request.thinking.map(|cfg| WireReasoning {
        effort: if cfg.budget_tokens <= 4096 {
            "low"
        } else if cfg.budget_tokens <= 16_384 {
            "medium"
        } else {
            "high"
        },
    });

    Ok(WireResponsesRequest {
        model,
        max_output_tokens: request.max_tokens,
        stream: true,
        instructions,
        input,
        tools,
        reasoning,
    })
}

#[derive(Deserialize)]
struct WireTextDelta {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    delta: String,
}

#[derive(Deserialize)]
struct WireItemEvent {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    output_index: usize,
    item: WireOutputItem,
}

#[derive(Deserialize)]
struct WireOutputItem {
    #[serde(
        rename = "type",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    kind: String,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct WireArgDelta {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    output_index: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    delta: String,
}

#[derive(Deserialize)]
struct WireArgDone {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    output_index: usize,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    arguments: String,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct WireCompletedEvent {
    #[serde(default)]
    response: Option<WireCompletedBody>,
}

#[derive(Deserialize)]
struct WireCompletedBody {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    usage: Option<WireResponsesUsage>,
    #[serde(default)]
    incomplete_details: Option<WireIncompleteDetails>,
}

#[derive(Deserialize)]
struct WireIncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct WireResponsesErrorEvent {
    #[serde(default)]
    code: Option<Value>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<WireResponsesErrorObj>,
    #[serde(default)]
    response: Option<WireFailedResponseBody>,
}

#[derive(Deserialize)]
struct WireFailedResponseBody {
    #[serde(default)]
    error: Option<WireResponsesErrorObj>,
}

#[derive(Deserialize)]
struct WireResponsesErrorObj {
    #[serde(default)]
    code: Option<Value>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct WireResponsesUsage {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<WireInputDetails>,
}

#[derive(Deserialize)]
struct WireInputDetails {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    cached_tokens: u64,
}

struct PartialFnCall {
    id: ToolCallId,
    name: String,
    arguments: String,
    started: bool,
    args_done: bool,
    completed: bool,
}

#[derive(Default)]
struct ResponsesAccumulator {
    text: String,
    thinking: String,
    calls: BTreeMap<usize, PartialFnCall>,
    stop_reason: Option<StopReason>,
    usage: TokenUsage,
    completed_received: bool,
}

impl ResponsesAccumulator {
    async fn handle_frame(
        &mut self,
        event: Option<&str>,
        data: &str,
        api_key: &SecretString,
        events: &mpsc::Sender<Event>,
    ) -> Result<(), OopsError> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }
        let kind = match event {
            Some(e) => e.to_owned(),
            None => serde_json::from_str::<Value>(trimmed)
                .ok()
                .and_then(|v| v.get("type")?.as_str().map(ToOwned::to_owned))
                .unwrap_or_default(),
        };

        match kind.as_str() {
            "response.output_text.delta" => {
                let parsed: WireTextDelta = parse_json(trimmed, &kind)?;
                if !parsed.delta.is_empty() {
                    self.text.push_str(&parsed.delta);
                    let _ = events.send(Event::TextDelta { text: parsed.delta }).await;
                }
            }
            "response.reasoning_summary_text.delta" => {
                let parsed: WireTextDelta = parse_json(trimmed, &kind)?;
                if !parsed.delta.is_empty() {
                    self.thinking.push_str(&parsed.delta);
                    let _ = events
                        .send(Event::ThinkingDelta { text: parsed.delta })
                        .await;
                }
            }
            "response.output_item.added" => {
                let parsed: WireItemEvent = parse_json(trimmed, &kind)?;
                if parsed.item.kind == "function_call" {
                    let id = ToolCallId::new(
                        parsed
                            .item
                            .call_id
                            .unwrap_or_else(|| format!("call_{}", parsed.output_index)),
                    );
                    let name = parsed.item.name.unwrap_or_default();
                    let _ = events
                        .send(Event::ToolCallStarted {
                            id: id.clone(),
                            name: name.clone(),
                        })
                        .await;
                    self.calls.insert(
                        parsed.output_index,
                        PartialFnCall {
                            id,
                            name,
                            arguments: parsed.item.arguments.unwrap_or_default(),
                            started: true,
                            args_done: false,
                            completed: false,
                        },
                    );
                }
            }
            "response.function_call_arguments.delta" => {
                let parsed: WireArgDelta = parse_json(trimmed, &kind)?;
                if let Some(call) = self.calls.get_mut(&parsed.output_index)
                    && !parsed.delta.is_empty()
                {
                    call.arguments.push_str(&parsed.delta);
                    let _ = events
                        .send(Event::ToolCallDelta {
                            id: call.id.clone(),
                            input_json_delta: parsed.delta,
                        })
                        .await;
                }
            }
            "response.function_call_arguments.done" => {
                let parsed: WireArgDone = parse_json(trimmed, &kind)?;
                let call = self
                    .calls
                    .entry(parsed.output_index)
                    .or_insert_with(|| PartialFnCall {
                        id: ToolCallId::new(
                            parsed
                                .call_id
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| format!("call_{}", parsed.output_index)),
                        ),
                        name: parsed.name.clone().unwrap_or_default(),
                        arguments: String::new(),
                        started: false,
                        args_done: false,
                        completed: false,
                    });
                if !call.started
                    && let Some(cid) = parsed.call_id
                    && !cid.is_empty()
                {
                    call.id = ToolCallId::new(cid);
                }
                if call.name.is_empty()
                    && let Some(name) = parsed.name
                    && !name.is_empty()
                {
                    call.name = name;
                }
                if !parsed.arguments.is_empty() {
                    call.arguments = parsed.arguments;
                }
                call.args_done = true;
            }
            "response.output_item.done" => {
                let parsed: WireItemEvent = parse_json(trimmed, &kind)?;
                if parsed.item.kind == "function_call" {
                    let call =
                        self.calls
                            .entry(parsed.output_index)
                            .or_insert_with(|| PartialFnCall {
                                id: ToolCallId::new(
                                    parsed
                                        .item
                                        .call_id
                                        .clone()
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| format!("call_{}", parsed.output_index)),
                                ),
                                name: parsed.item.name.clone().unwrap_or_default(),
                                arguments: String::new(),
                                started: false,
                                args_done: false,
                                completed: false,
                            });
                    if !call.started
                        && let Some(cid) = parsed.item.call_id
                        && !cid.is_empty()
                    {
                        call.id = ToolCallId::new(cid);
                    }
                    if call.name.is_empty()
                        && let Some(name) = parsed.item.name
                        && !name.is_empty()
                    {
                        call.name = name;
                    }
                    if let Some(args) = parsed.item.arguments
                        && !args.is_empty()
                    {
                        call.arguments = args;
                    }
                    if call.name.trim().is_empty() {
                        return Err(OopsError::Protocol(
                            "incomplete function call: missing name".to_owned(),
                        ));
                    }
                    call.arguments = validate_tool_input_json(&call.arguments)?;
                    if !call.started {
                        call.started = true;
                        let _ = events
                            .send(Event::ToolCallStarted {
                                id: call.id.clone(),
                                name: call.name.clone(),
                            })
                            .await;
                    }
                    if !call.completed {
                        call.completed = true;
                        let _ = events
                            .send(Event::ToolCallCompleted {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                input_json: call.arguments.clone(),
                            })
                            .await;
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                self.completed_received = true;
                let parsed: WireCompletedEvent = parse_json(trimmed, &kind)?;
                let is_incomplete_event = kind == "response.incomplete";
                if let Some(resp) = parsed.response {
                    if let Some(usage) = resp.usage {
                        self.usage = TokenUsage {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            cache_read_input_tokens: usage
                                .input_tokens_details
                                .map(|d| d.cached_tokens)
                                .unwrap_or(0),
                            cache_creation_input_tokens: 0,
                        };
                        let _ = events.send(Event::UsageUpdated { usage: self.usage }).await;
                    }
                    if is_incomplete_event || resp.status.as_deref() == Some("incomplete") {
                        let reason = resp.incomplete_details.and_then(|d| d.reason);
                        self.stop_reason = Some(match reason.as_deref() {
                            Some("max_output_tokens") | None => StopReason::MaxTokens,
                            Some(other) => StopReason::Unknown(other.to_owned()),
                        });
                    }
                } else if is_incomplete_event {
                    self.stop_reason = Some(StopReason::MaxTokens);
                }
            }
            "error" | "response.failed" => {
                return Err(classify_responses_error(trimmed, api_key));
            }
            _ => {}
        }
        Ok(())
    }

    async fn finalize(self, events: &mpsc::Sender<Event>) -> Result<CompletionResponse, OopsError> {
        if !self.completed_received {
            return Err(OopsError::Network(
                "incomplete OpenAI responses stream: missing response.completed".to_owned(),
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
        for (_, call) in self.calls {
            if !call.completed && !call.args_done {
                return Err(OopsError::Network(
                    "incomplete OpenAI responses stream: unclosed function call".to_owned(),
                ));
            }
            if call.name.trim().is_empty() {
                return Err(OopsError::Protocol(
                    "incomplete function call: missing name".to_owned(),
                ));
            }
            let input_json = validate_tool_input_json(&call.arguments)?;
            if !call.started {
                let _ = events
                    .send(Event::ToolCallStarted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                    })
                    .await;
            }
            if !call.completed {
                let _ = events
                    .send(Event::ToolCallCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        input_json: input_json.clone(),
                    })
                    .await;
            }
            content.push(ContentBlock::ToolUse {
                id: call.id,
                name: call.name,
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

fn parse_json<T: for<'de> Deserialize<'de>>(data: &str, kind: &str) -> Result<T, OopsError> {
    serde_json::from_str(data)
        .map_err(|err| OopsError::Protocol(format!("invalid `{kind}` payload: {err}")))
}

fn value_to_code(val: Option<Value>) -> Option<String> {
    val.and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

fn classify_responses_error(raw: &str, api_key: &SecretString) -> OopsError {
    if let Ok(parsed) = serde_json::from_str::<WireResponsesErrorEvent>(raw) {
        let nested = parsed
            .error
            .or_else(|| parsed.response.and_then(|r| r.error));
        if let Some(err_obj) = nested {
            let code = value_to_code(err_obj.code);
            let msg = err_obj.message.as_deref().unwrap_or(raw);
            let safe_msg = truncate_utf8(&redact_secret(msg, api_key), MAX_ERROR_BODY_BYTES);
            return classify_error_code(code.as_deref(), err_obj.kind.as_deref(), &safe_msg);
        }
        if parsed.code.is_some() || parsed.message.is_some() {
            let code = value_to_code(parsed.code);
            let kind = parsed
                .kind
                .as_deref()
                .filter(|k| !matches!(*k, "error" | "response.failed"));
            let msg = parsed.message.as_deref().unwrap_or(raw);
            let safe_msg = truncate_utf8(&redact_secret(msg, api_key), MAX_ERROR_BODY_BYTES);
            return classify_error_code(code.as_deref(), kind, &safe_msg);
        }
    }
    let safe = truncate_utf8(&redact_secret(raw, api_key), MAX_ERROR_BODY_BYTES);
    OopsError::Protocol(format!("OpenAI responses error: {safe}"))
}

#[cfg(test)]
mod tests {
    use oops_proto::ProviderKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn streams_output_text_function_call_and_usage() {
        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Checking\"}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"glob\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":30,\"output_tokens\":12,\"input_tokens_details\":{\"cached_tokens\":16}}}}\n\n",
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
            provider: ProviderKind::OpenAiResponses,
            base_url: format!("http://{addr}"),
            model: "gpt-5".into(),
            max_tokens: 1024,
            context_window: 200_000,
            thinking: None,
            api_key: SecretString::new("sk-test"),
            max_turns: 50,
            max_retries: 0,
        };
        let client = OpenAiResponsesClient::from_config(&cfg).unwrap();
        let (tx, _rx) = mpsc::channel(32);
        let resp = client
            .stream_completion(
                &CompletionRequest {
                    system_prompt: "sys".into(),
                    messages: vec![Message::user_text("find rs")],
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
        assert_eq!(resp.usage.input_tokens, 30);
        assert_eq!(resp.usage.cache_read_input_tokens, 16);
        assert_eq!(
            resp.message.content,
            vec![
                ContentBlock::Text {
                    text: "Checking".into()
                },
                ContentBlock::ToolUse {
                    id: ToolCallId::new("fc_1"),
                    name: "glob".into(),
                    input_json: r#"{"pattern":"*.rs"}"#.into(),
                }
            ]
        );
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

    fn test_client(base_url: String) -> OpenAiResponsesClient {
        let cfg = ResolvedProviderConfig {
            profile_name: None,
            provider: ProviderKind::OpenAiResponses,
            base_url,
            model: "gpt-5".into(),
            max_tokens: 1024,
            context_window: 200_000,
            thinking: None,
            api_key: SecretString::new("sk-test"),
            max_turns: 50,
            max_retries: 0,
        };
        OpenAiResponsesClient::from_config(&cfg).unwrap()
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
    async fn rejects_non_sse_json_error_response() {
        let body = r#"{"error":{"code":"invalid_api_key","message":"bad key"}}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, _rx) = mpsc::channel(8);
        let err = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Auth(_)));
    }

    #[tokio::test]
    async fn rejects_unclosed_function_call_in_responses_stream() {
        let sse = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"read\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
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
        assert!(matches!(err, OopsError::Network(_)));
    }

    #[tokio::test]
    async fn rejects_missing_response_completed_event() {
        let sse = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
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
    async fn accepts_explicit_null_fields_in_responses_events() {
        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":null}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":null,\"output_tokens\":7,\"input_tokens_details\":{\"cached_tokens\":null}}}}\n\n",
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
        assert_eq!(out.usage.input_tokens, 0);
        assert_eq!(out.usage.output_tokens, 7);
        assert_eq!(out.usage.cache_read_input_tokens, 0);
        assert_eq!(
            out.message.content,
            vec![ContentBlock::Text { text: "ok".into() }]
        );
    }

    #[tokio::test]
    async fn handles_response_incomplete_reasons_and_preserves_usage() {
        let sse_max = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"cut\"}\n\n",
            "event: response.incomplete\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":40,\"output_tokens\":128}}}\n\n",
        );
        let resp_max = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_max.len(),
            sse_max
        );
        let client = test_client(serve_single_http(resp_max).await);
        let (tx, _rx) = mpsc::channel(16);
        let out = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out.stop_reason, StopReason::MaxTokens);
        assert_eq!(out.usage.input_tokens, 40);
        assert_eq!(out.usage.output_tokens, 128);

        let sse_filter = concat!(
            "event: response.incomplete\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"},\"usage\":{\"input_tokens\":15,\"output_tokens\":2}}}\n\n",
        );
        let resp_filter = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_filter.len(),
            sse_filter
        );
        let client2 = test_client(serve_single_http(resp_filter).await);
        let out2 = client2
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            out2.stop_reason,
            StopReason::Unknown("content_filter".into())
        );
        assert_eq!(out2.usage.input_tokens, 15);
        assert_eq!(out2.usage.output_tokens, 2);
    }

    #[tokio::test]
    async fn classifies_and_truncates_failed_and_error_events() {
        let huge = "x".repeat(MAX_ERROR_BODY_BYTES + 2048);
        let sse_failed = format!(
            "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"rate_limit_exceeded\",\"message\":\"sk-test {huge}\"}}}}}}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_failed.len(),
            sse_failed
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, _rx) = mpsc::channel(8);
        let err = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::RateLimited(_)));
        let msg = err.to_string();
        assert!(!msg.contains("sk-test"));
        assert!(msg.contains("[REDACTED]"));
        assert!(msg.len() <= MAX_ERROR_BODY_BYTES + 128);

        let sse_err = "event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"backend crashed\"}\n\n";
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_err.len(),
            sse_err
        );
        let client2 = test_client(serve_single_http(resp2).await);
        let err2 = client2
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err2, OopsError::Network(_)));
    }

    #[test]
    fn build_wire_request_maps_thinking_and_preserves_tool_error() {
        let req = CompletionRequest {
            system_prompt: "sys".into(),
            messages: vec![
                Message::user_text("run"),
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: ToolCallId::new("fc_1"),
                        content: "command failed".into(),
                        is_error: true,
                    }],
                },
            ],
            tools: Vec::new(),
            max_tokens: 1024,
            thinking: Some(oops_proto::ThinkingConfig {
                budget_tokens: 8192,
            }),
        };

        let wire = build_wire_request("gpt-5", &req).unwrap();
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(json["reasoning"]["effort"], "medium");
        assert_eq!(json["input"][1]["output"], "[tool_error]\ncommand failed");

        let low_req = CompletionRequest {
            thinking: Some(oops_proto::ThinkingConfig {
                budget_tokens: 2048,
            }),
            ..req.clone()
        };
        let low = build_wire_request("gpt-5", &low_req).unwrap();
        assert_eq!(
            serde_json::to_value(&low).unwrap()["reasoning"]["effort"],
            "low"
        );

        let high_req = CompletionRequest {
            thinking: Some(oops_proto::ThinkingConfig {
                budget_tokens: 32_768,
            }),
            ..req
        };
        let high = build_wire_request("gpt-5", &high_req).unwrap();
        assert_eq!(
            serde_json::to_value(&high).unwrap()["reasoning"]["effort"],
            "high"
        );
    }

    #[tokio::test]
    async fn backfills_function_call_on_output_item_done_without_added() {
        let sse = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_direct\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"lib.rs\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let client = test_client(serve_single_http(resp).await);
        let (tx, mut rx) = mpsc::channel(16);
        let out = client
            .stream_completion(&simple_req(), &tx, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            out.message.content,
            vec![ContentBlock::ToolUse {
                id: ToolCallId::new("fc_direct"),
                name: "read".into(),
                input_json: r#"{"path":"lib.rs"}"#.into(),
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
                    id: ToolCallId::new("fc_direct"),
                    name: "read".into(),
                },
                Event::ToolCallCompleted {
                    id: ToolCallId::new("fc_direct"),
                    name: "read".into(),
                    input_json: r#"{"path":"lib.rs"}"#.into(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn supports_function_call_arguments_done_with_or_without_item_done() {
        // 仅有 arguments.done 无 output_item.done
        let sse_only_arg_done = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_2\",\"name\":\"glob\"}}\n\n",
            "event: response.function_call_arguments.done\n",
            "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"arguments\":\"{\\\"pattern\\\":\\\"*.toml\\\"}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        );
        let resp1 = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_only_arg_done.len(),
            sse_only_arg_done
        );
        let client1 = test_client(serve_single_http(resp1).await);
        let (tx1, mut rx1) = mpsc::channel(16);
        let out1 = client1
            .stream_completion(&simple_req(), &tx1, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            out1.message.content,
            vec![ContentBlock::ToolUse {
                id: ToolCallId::new("fc_2"),
                name: "glob".into(),
                input_json: r#"{"pattern":"*.toml"}"#.into(),
            }]
        );
        let mut events1 = Vec::new();
        while let Ok(ev) = rx1.try_recv() {
            events1.push(ev);
        }
        assert_eq!(
            events1,
            vec![
                Event::ToolCallStarted {
                    id: ToolCallId::new("fc_2"),
                    name: "glob".into(),
                },
                Event::ToolCallCompleted {
                    id: ToolCallId::new("fc_2"),
                    name: "glob".into(),
                    input_json: r#"{"pattern":"*.toml"}"#.into(),
                },
            ]
        );

        // 同时出现 arguments.done 与 output_item.done 时不得重复发射 ToolCallCompleted。
        let sse_both = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_3\",\"name\":\"glob\"}}\n\n",
            "event: response.function_call_arguments.done\n",
            "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"arguments\":\"{\\\"pattern\\\":\\\"*.md\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_3\",\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*.md\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        );
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            sse_both.len(),
            sse_both
        );
        let client2 = test_client(serve_single_http(resp2).await);
        let (tx2, mut rx2) = mpsc::channel(16);
        let _ = client2
            .stream_completion(&simple_req(), &tx2, CancellationToken::new())
            .await
            .unwrap();
        let mut completed_count = 0usize;
        while let Ok(ev) = rx2.try_recv() {
            if matches!(ev, Event::ToolCallCompleted { .. }) {
                completed_count += 1;
            }
        }
        assert_eq!(completed_count, 1);
    }
}

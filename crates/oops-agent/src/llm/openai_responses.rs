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
    AttemptError, DEFAULT_RETRY_BASE_MS, build_http_client, classify_http_error, endpoint_with_v1,
    parse_retry_after, run_with_retries,
};
use crate::llm::sse::SseParser;
use crate::llm::{BoxFuture, CompletionRequest, CompletionResponse, LlmProvider, redact_secret};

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
                    res.map_err(|err| {
                        AttemptError::retryable(
                            OopsError::Network(redact_secret(&err.to_string(), &self.api_key)),
                            None,
                        )
                    })?
                }
        };

        let status = response.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(response.headers());
            let body_text = response.text().await.unwrap_or_default();
            return Err(classify_http_error(
                status,
                &body_text,
                &self.api_key,
                retry_after,
            ));
        }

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
                    for frame in parser.push(&bytes) {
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
                    for frame in parser.finish() {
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

        Ok(acc.finalize())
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
                ContentBlock::Text { text } => text_parts.push(text.as_str()),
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
                    ..
                } => {
                    input.push(WireInputItem::FunctionCallOutput {
                        call_id: tool_use_id.as_str().to_owned(),
                        output: content.clone(),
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

    Ok(WireResponsesRequest {
        model,
        max_output_tokens: request.max_tokens,
        stream: true,
        instructions,
        input,
        tools,
    })
}

#[derive(Deserialize)]
struct WireTextDelta {
    #[serde(default)]
    delta: String,
}

#[derive(Deserialize)]
struct WireItemEvent {
    #[serde(default)]
    output_index: usize,
    item: WireOutputItem,
}

#[derive(Deserialize)]
struct WireOutputItem {
    #[serde(rename = "type", default)]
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
    #[serde(default)]
    output_index: usize,
    #[serde(default)]
    delta: String,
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
}

#[derive(Deserialize)]
struct WireResponsesUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<WireInputDetails>,
}

#[derive(Deserialize)]
struct WireInputDetails {
    #[serde(default)]
    cached_tokens: u64,
}

struct PartialFnCall {
    id: ToolCallId,
    name: String,
    arguments: String,
    completed: bool,
}

#[derive(Default)]
struct ResponsesAccumulator {
    text: String,
    thinking: String,
    calls: BTreeMap<usize, PartialFnCall>,
    stop_reason: Option<StopReason>,
    usage: TokenUsage,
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
                            completed: false,
                        },
                    );
                }
            }
            "response.function_call_arguments.delta" => {
                let parsed: WireArgDelta = parse_json(trimmed, &kind)?;
                if let Some(call) = self.calls.get_mut(&parsed.output_index) {
                    call.arguments.push_str(&parsed.delta);
                    let _ = events
                        .send(Event::ToolCallDelta {
                            id: call.id.clone(),
                            input_json_delta: parsed.delta,
                        })
                        .await;
                }
            }
            "response.output_item.done" => {
                let parsed: WireItemEvent = parse_json(trimmed, &kind)?;
                if parsed.item.kind == "function_call"
                    && let Some(call) = self.calls.get_mut(&parsed.output_index)
                {
                    if let Some(args) = parsed.item.arguments
                        && !args.is_empty()
                    {
                        call.arguments = args;
                    }
                    if call.arguments.trim().is_empty() {
                        call.arguments = "{}".to_owned();
                    }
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
            "response.completed" => {
                let parsed: WireCompletedEvent = parse_json(trimmed, &kind)?;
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
                    if resp.status.as_deref() == Some("incomplete") {
                        self.stop_reason = Some(StopReason::MaxTokens);
                    }
                }
            }
            "error" | "response.failed" => {
                let msg = redact_secret(trimmed, api_key);
                return Err(OopsError::Protocol(format!(
                    "OpenAI responses error: {msg}"
                )));
            }
            _ => {}
        }
        Ok(())
    }

    fn finalize(self) -> CompletionResponse {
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
            let input_json = if call.arguments.trim().is_empty() {
                "{}".to_owned()
            } else {
                call.arguments
            };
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
        CompletionResponse {
            message: Message::assistant(content),
            stop_reason,
            usage: self.usage,
        }
    }
}

fn parse_json<T: for<'de> Deserialize<'de>>(data: &str, kind: &str) -> Result<T, OopsError> {
    serde_json::from_str(data)
        .map_err(|err| OopsError::Protocol(format!("invalid `{kind}` payload: {err}")))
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
}

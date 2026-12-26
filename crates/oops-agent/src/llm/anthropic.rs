use std::collections::BTreeMap;

use oops_proto::{
    ContentBlock, Event, Message, OopsError, Role, SecretString, StopReason, TokenUsage,
    ToolCallId, ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::ResolvedProviderConfig;

use crate::llm::http::{
    MAX_ACCUMULATED_TEXT_BYTES, MAX_ERROR_BODY_BYTES, MAX_STREAM_BLOCKS, MAX_TOOL_INPUT_JSON_BYTES,
    SseFrameHandler, SseTransport, TransportAuth, classify_error_code, parse_sse_json,
    push_bounded_text, truncate_utf8, validate_tool_input_json,
};
use crate::llm::sse::SseFrame;
use crate::llm::{BoxFuture, CompletionRequest, CompletionResponse, LlmProvider, redact_secret};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_EXTRA_HEADERS: &[(&str, &str)] = &[("anthropic-version", ANTHROPIC_VERSION)];

pub(crate) struct AnthropicClient {
    transport: SseTransport,
    model: String,
}

impl AnthropicClient {
    pub(crate) fn from_config(config: &ResolvedProviderConfig) -> Result<Self, OopsError> {
        Ok(Self {
            transport: SseTransport::new(
                config,
                "messages",
                TransportAuth::Header {
                    name: "x-api-key",
                    extra_headers: ANTHROPIC_EXTRA_HEADERS,
                },
            )?,
            model: config.model.clone(),
        })
    }
}

impl LlmProvider for AnthropicClient {
    fn stream_completion<'a>(
        &'a self,
        request: &'a CompletionRequest,
        events: &'a mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
        Box::pin(async move {
            let wire_request = build_wire_request(&self.model, request)?;
            self.transport
                .stream_sse(&wire_request, events, &cancel, StreamAccumulator::default)
                .await
        })
    }
}

impl SseFrameHandler for StreamAccumulator {
    type Output = CompletionResponse;

    async fn handle_frame(
        &mut self,
        frame: SseFrame,
        api_key: &SecretString,
        events: &mpsc::Sender<Event>,
    ) -> Result<(), OopsError> {
        StreamAccumulator::handle_frame(self, frame.event.as_deref(), &frame.data, api_key, events)
            .await
    }

    async fn finalize(self, _events: &mpsc::Sender<Event>) -> Result<Self::Output, OopsError> {
        self.into_response()
    }
}

#[derive(Serialize)]
struct WireCacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl WireCacheControl {
    const EPHEMERAL: Self = Self { kind: "ephemeral" };
}

#[derive(Serialize)]
struct WireSystemBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<WireCacheControl>,
}

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<WireSystemBlock<'a>>>,
    messages: Vec<WireMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<WireThinking>,
}

#[derive(Serialize)]
struct WireThinking {
    #[serde(rename = "type")]
    kind: &'static str,
    budget_tokens: u32,
}

#[derive(Serialize)]
struct WireTool {
    name: String,
    description: String,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<WireCacheControl>,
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
        cache_control: Option<WireCacheControl>,
    },
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<WireCacheControl>,
    },
}

impl WireContentBlock {
    fn is_cacheable(&self) -> bool {
        !matches!(self, Self::Thinking { .. })
    }

    fn set_cache_control(&mut self) {
        match self {
            Self::Text { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. } => {
                *cache_control = Some(WireCacheControl::EPHEMERAL);
            }
            Self::Thinking { .. } => {}
        }
    }
}

fn build_wire_request<'a>(
    model: &'a str,
    request: &'a CompletionRequest,
) -> Result<WireRequest<'a>, OopsError> {
    let mut messages = Vec::with_capacity(request.messages.len());
    for msg in &request.messages {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let mut content = Vec::with_capacity(msg.content.len());
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    if !text.is_empty() {
                        content.push(WireContentBlock::Text {
                            text: text.clone(),
                            cache_control: None,
                        });
                    }
                }
                ContentBlock::Thinking { text, signature } => {
                    // Anthropic 要求历史 thinking 块带非空 signature，不能原样回传无签名块。
                    if let Some(sig) = signature.as_deref()
                        && !sig.is_empty()
                    {
                        content.push(WireContentBlock::Thinking {
                            thinking: text.clone(),
                            signature: Some(sig.to_owned()),
                        });
                    }
                }
                ContentBlock::ToolUse {
                    id,
                    name,
                    input_json,
                } => {
                    let input: Value = if input_json.trim().is_empty() {
                        Value::Object(Default::default())
                    } else {
                        let parsed: Value = serde_json::from_str(input_json).map_err(|err| {
                            OopsError::Protocol(format!("invalid tool_use input JSON: {err}"))
                        })?;
                        if !parsed.is_object() {
                            return Err(OopsError::Protocol(
                                "tool_use input JSON must be a JSON object".to_owned(),
                            ));
                        }
                        parsed
                    };
                    content.push(WireContentBlock::ToolUse {
                        id: id.as_str().to_owned(),
                        name: name.clone(),
                        input,
                        cache_control: None,
                    });
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content: body,
                    is_error,
                } => {
                    content.push(WireContentBlock::ToolResult {
                        tool_use_id: tool_use_id.as_str().to_owned(),
                        content: body.clone(),
                        is_error: *is_error,
                        cache_control: None,
                    });
                }
            }
        }
        if content.is_empty() {
            continue;
        }
        if role == "user"
            && messages
                .last()
                .is_some_and(|m: &WireMessage| m.role == "user")
        {
            // 中间仅含无签名 Thinking 的 assistant 被过滤时，补齐占位回复以维持严格交替。
            messages.push(WireMessage {
                role: "assistant",
                content: vec![WireContentBlock::Text {
                    text: "...".to_owned(),
                    cache_control: None,
                }],
            });
        }
        messages.push(WireMessage { role, content });
    }

    // 仅给最近至多 2 条 user 消息末尾的可缓存块打点，与 system/tools 合计不超过 4 个断点。
    let mut message_breakpoints = 0usize;
    for msg in messages.iter_mut().rev() {
        if msg.role != "user" {
            continue;
        }
        if let Some(block) = msg.content.iter_mut().rev().find(|b| b.is_cacheable()) {
            block.set_cache_control();
            message_breakpoints += 1;
            if message_breakpoints == 2 {
                break;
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
        let input_schema: Value = serde_json::from_str(input_schema_json).map_err(|err| {
            OopsError::Protocol(format!("invalid tool schema JSON for `{name}`: {err}"))
        })?;
        tools.push(WireTool {
            name: name.clone(),
            description: description.clone(),
            input_schema,
            cache_control: None,
        });
    }
    if let Some(last_tool) = tools.last_mut() {
        last_tool.cache_control = Some(WireCacheControl::EPHEMERAL);
    }

    let system = if request.system_prompt.trim().is_empty() {
        None
    } else {
        Some(vec![WireSystemBlock {
            kind: "text",
            text: request.system_prompt.as_str(),
            cache_control: Some(WireCacheControl::EPHEMERAL),
        }])
    };

    let thinking = request.thinking.map(|cfg| WireThinking {
        kind: "enabled",
        budget_tokens: cfg.budget_tokens,
    });

    Ok(WireRequest {
        model,
        max_tokens: request.max_tokens,
        stream: true,
        system,
        messages,
        tools,
        thinking,
    })
}

#[derive(Deserialize)]
struct WireMessageStart {
    message: WireMessageMeta,
}

#[derive(Deserialize)]
struct WireMessageMeta {
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireContentBlockStart {
    index: usize,
    content_block: WireStartBlock,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireStartBlock {
    Text {
        #[serde(default)]
        text: String,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        #[serde(default)]
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Option<Value>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct WireContentBlockDelta {
    index: usize,
    delta: WireDelta,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct WireContentBlockStop {
    index: usize,
}

#[derive(Deserialize)]
struct WireMessageDelta {
    #[serde(default)]
    delta: WireMessageDeltaBody,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Default, Deserialize)]
struct WireMessageDeltaBody {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct WireErrorEvent {
    error: WireErrorBody,
}

#[derive(Deserialize)]
struct WireErrorBody {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    message: String,
}

enum ActiveBlock {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolUse {
        id: ToolCallId,
        name: String,
        input_json: String,
        initial_input: Option<Value>,
    },
}

#[derive(Default)]
struct StreamAccumulator {
    active: BTreeMap<usize, ActiveBlock>,
    finished: BTreeMap<usize, ContentBlock>,
    stop_reason: Option<StopReason>,
    raw_input_tokens: u64,
    raw_output_tokens: u64,
    raw_cache_read_input_tokens: u64,
    raw_cache_creation_input_tokens: u64,
    usage: TokenUsage,
    message_stop_received: bool,
}

impl StreamAccumulator {
    async fn handle_frame(
        &mut self,
        event: Option<&str>,
        data: &str,
        api_key: &SecretString,
        events: &mpsc::Sender<Event>,
    ) -> Result<(), OopsError> {
        let event_name = match event {
            Some(name) => name.to_owned(),
            None => serde_json::from_str::<Value>(data)
                .ok()
                .and_then(|v| v.get("type")?.as_str().map(ToOwned::to_owned))
                .unwrap_or_default(),
        };

        match event_name.as_str() {
            "ping" | "" => Ok(()),
            "message_stop" => {
                self.message_stop_received = true;
                Ok(())
            }
            "message_start" => {
                let parsed: WireMessageStart = parse_sse_json(data, "message_start", api_key)?;
                if let Some(usage) = parsed.message.usage {
                    self.apply_usage(usage);
                    let _ = events.send(Event::UsageUpdated { usage: self.usage }).await;
                }
                Ok(())
            }
            "content_block_start" => {
                if self.active.len().saturating_add(self.finished.len()) >= MAX_STREAM_BLOCKS {
                    return Err(OopsError::Protocol(format!(
                        "Anthropic stream exceeds limit of {MAX_STREAM_BLOCKS} content blocks"
                    )));
                }
                let parsed: WireContentBlockStart =
                    parse_sse_json(data, "content_block_start", api_key)?;
                match parsed.content_block {
                    WireStartBlock::Text { text } => {
                        if text.len() > MAX_ACCUMULATED_TEXT_BYTES {
                            return Err(OopsError::Protocol(format!(
                                "streamed text exceeds limit of {MAX_ACCUMULATED_TEXT_BYTES} bytes"
                            )));
                        }
                        if !text.is_empty() {
                            let _ = events.send(Event::TextDelta { text: text.clone() }).await;
                        }
                        self.active.insert(parsed.index, ActiveBlock::Text(text));
                    }
                    WireStartBlock::Thinking {
                        thinking,
                        signature,
                    } => {
                        if thinking.len() > MAX_ACCUMULATED_TEXT_BYTES {
                            return Err(OopsError::Protocol(format!(
                                "streamed thinking exceeds limit of {MAX_ACCUMULATED_TEXT_BYTES} bytes"
                            )));
                        }
                        if !thinking.is_empty() {
                            let _ = events
                                .send(Event::ThinkingDelta {
                                    text: thinking.clone(),
                                })
                                .await;
                        }
                        self.active.insert(
                            parsed.index,
                            ActiveBlock::Thinking {
                                text: thinking,
                                signature,
                            },
                        );
                    }
                    WireStartBlock::ToolUse { id, name, input } => {
                        let call_id = ToolCallId::parse(id).map_err(|err| {
                            OopsError::Protocol(format!("invalid tool_use id in stream: {err}"))
                        })?;
                        let _ = events
                            .send(Event::ToolCallStarted {
                                id: call_id.clone(),
                                name: name.clone(),
                            })
                            .await;
                        self.active.insert(
                            parsed.index,
                            ActiveBlock::ToolUse {
                                id: call_id,
                                name,
                                input_json: String::new(),
                                initial_input: input,
                            },
                        );
                    }
                    WireStartBlock::Other => {}
                }
                Ok(())
            }
            "content_block_delta" => {
                let parsed: WireContentBlockDelta =
                    parse_sse_json(data, "content_block_delta", api_key)?;
                match (self.active.get_mut(&parsed.index), parsed.delta) {
                    (Some(ActiveBlock::Text(buf)), WireDelta::TextDelta { text }) => {
                        push_bounded_text(buf, &text, MAX_ACCUMULATED_TEXT_BYTES, "text")?;
                        let _ = events.send(Event::TextDelta { text }).await;
                    }
                    (
                        Some(ActiveBlock::Thinking { text: buf, .. }),
                        WireDelta::ThinkingDelta { thinking },
                    ) => {
                        push_bounded_text(buf, &thinking, MAX_ACCUMULATED_TEXT_BYTES, "thinking")?;
                        let _ = events.send(Event::ThinkingDelta { text: thinking }).await;
                    }
                    (
                        Some(ActiveBlock::Thinking { signature, .. }),
                        WireDelta::SignatureDelta { signature: sig },
                    ) => {
                        let dst = signature.get_or_insert_with(String::new);
                        push_bounded_text(dst, &sig, MAX_ACCUMULATED_TEXT_BYTES, "signature")?;
                    }
                    (
                        Some(ActiveBlock::ToolUse { id, input_json, .. }),
                        WireDelta::InputJsonDelta { partial_json },
                    ) => {
                        push_bounded_text(
                            input_json,
                            &partial_json,
                            MAX_TOOL_INPUT_JSON_BYTES,
                            "tool input JSON",
                        )?;
                        let _ = events
                            .send(Event::ToolCallDelta {
                                id: id.clone(),
                                input_json_delta: partial_json,
                            })
                            .await;
                    }
                    _ => {}
                }
                Ok(())
            }
            "content_block_stop" => {
                let parsed: WireContentBlockStop =
                    parse_sse_json(data, "content_block_stop", api_key)?;
                if let Some(block) = self.active.remove(&parsed.index) {
                    let finalized = finalize_block(block)?;
                    if let ContentBlock::ToolUse {
                        id,
                        name,
                        input_json,
                    } = &finalized
                    {
                        let _ = events
                            .send(Event::ToolCallCompleted {
                                id: id.clone(),
                                name: name.clone(),
                                input_json: input_json.clone(),
                            })
                            .await;
                    }
                    self.finished.insert(parsed.index, finalized);
                }
                Ok(())
            }
            "message_delta" => {
                let parsed: WireMessageDelta = parse_sse_json(data, "message_delta", api_key)?;
                if let Some(reason) = parsed.delta.stop_reason {
                    self.stop_reason = Some(parse_stop_reason(&reason));
                }
                if let Some(usage) = parsed.usage {
                    self.apply_usage(usage);
                    let _ = events.send(Event::UsageUpdated { usage: self.usage }).await;
                }
                Ok(())
            }
            "error" => {
                let parsed: WireErrorEvent = parse_sse_json(data, "error", api_key)?;
                let msg = truncate_utf8(
                    &redact_secret(&parsed.error.message, api_key),
                    MAX_ERROR_BODY_BYTES,
                );
                Err(classify_error_code(None, Some(&parsed.error.kind), &msg))
            }
            _ => Ok(()),
        }
    }

    fn apply_usage(&mut self, wire: WireUsage) {
        if let Some(v) = wire.input_tokens {
            self.raw_input_tokens = v;
        }
        if let Some(v) = wire.output_tokens {
            self.raw_output_tokens = v;
        }
        if let Some(v) = wire.cache_read_input_tokens {
            self.raw_cache_read_input_tokens = v;
        }
        if let Some(v) = wire.cache_creation_input_tokens {
            self.raw_cache_creation_input_tokens = v;
        }
        // 将 input_tokens 归一化为总输入（未命中 + 缓存读取 + 缓存写入），与 OpenAI 口径一致。
        self.usage = TokenUsage {
            input_tokens: self
                .raw_input_tokens
                .saturating_add(self.raw_cache_read_input_tokens)
                .saturating_add(self.raw_cache_creation_input_tokens),
            output_tokens: self.raw_output_tokens,
            cache_read_input_tokens: self.raw_cache_read_input_tokens,
            cache_creation_input_tokens: self.raw_cache_creation_input_tokens,
        };
    }

    fn into_response(self) -> Result<CompletionResponse, OopsError> {
        if !self.message_stop_received {
            return Err(OopsError::Network(
                "incomplete Anthropic stream: missing message_stop".to_owned(),
            ));
        }
        if !self.active.is_empty() {
            return Err(OopsError::Network(
                "incomplete Anthropic stream: unclosed content block".to_owned(),
            ));
        }
        let content: Vec<ContentBlock> = self.finished.into_values().collect();
        let stop_reason = self.stop_reason.unwrap_or_else(|| {
            if content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
            {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            }
        });
        Ok(CompletionResponse {
            message: Message::assistant(content),
            stop_reason,
            usage: self.usage,
        })
    }
}

fn finalize_block(block: ActiveBlock) -> Result<ContentBlock, OopsError> {
    match block {
        ActiveBlock::Text(text) => Ok(ContentBlock::Text { text }),
        ActiveBlock::Thinking { text, signature } => Ok(ContentBlock::Thinking { text, signature }),
        ActiveBlock::ToolUse {
            id,
            name,
            input_json,
            initial_input,
        } => {
            let final_json = if !input_json.trim().is_empty() {
                validate_tool_input_json(&input_json)?
            } else if let Some(val) = initial_input {
                if !val.is_object() {
                    return Err(OopsError::Protocol(
                        "tool_use input JSON must be a JSON object".to_owned(),
                    ));
                }
                let serialized = val.to_string();
                validate_tool_input_json(&serialized)?
            } else {
                "{}".to_owned()
            };
            Ok(ContentBlock::ToolUse {
                id,
                name,
                input_json: final_json,
            })
        }
    }
}

fn parse_stop_reason(raw: &str) -> StopReason {
    match raw {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        other => StopReason::Unknown(other.to_owned()),
    }
}

#[cfg(test)]
#[path = "anthropic_tests.rs"]
mod tests;

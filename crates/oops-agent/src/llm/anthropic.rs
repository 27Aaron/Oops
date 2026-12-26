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
mod tests {
    use oops_proto::ProviderKind;

    use crate::llm::http::test_support::{serve_single_http, spawn_mock_server, sse_response};

    use super::*;

    fn test_config(base_url: String, api_key: &str, max_retries: usize) -> ResolvedProviderConfig {
        ResolvedProviderConfig {
            profile_name: None,
            provider: ProviderKind::Anthropic,
            base_url,
            model: "test-model".into(),
            max_tokens: 1024,
            context_window: 200_000,
            thinking: None,
            api_key: SecretString::new(api_key),
            credential_env_vars: Vec::new(),
            max_turns: 50,
            max_retries,
        }
    }

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            system_prompt: "You are helpful.".into(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 1024,
            thinking: None,
        }
    }

    #[tokio::test]
    async fn streams_thinking_text_tool_use_and_usage() {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":3}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"step 1\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig123\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"world\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.rs\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        let url = spawn_mock_server(move |req, _| {
            assert!(req.starts_with("POST /v1/messages HTTP/1.1"));
            assert!(req.to_ascii_lowercase().contains("x-api-key: secret-key"));
            assert!(
                req.to_ascii_lowercase()
                    .contains("anthropic-version: 2023-06-01")
            );
            let body = sse_response(sse);
            async move { body }
        })
        .await;

        let client = AnthropicClient::from_config(&test_config(url, "secret-key", 0)).unwrap();
        let (tx, mut rx) = mpsc::channel(64);

        let resp = client
            .stream_completion(&sample_request(), &tx, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(resp.stop_reason, StopReason::ToolUse);
        assert_eq!(
            resp.usage,
            TokenUsage {
                input_tokens: 20,
                output_tokens: 20,
                cache_read_input_tokens: 5,
                cache_creation_input_tokens: 3,
            }
        );
        assert_eq!(
            resp.message.content,
            vec![
                ContentBlock::Thinking {
                    text: "step 1".into(),
                    signature: Some("sig123".into()),
                },
                ContentBlock::Text {
                    text: "Hello world".into(),
                },
                ContentBlock::ToolUse {
                    id: ToolCallId::parse("toolu_1").unwrap(),
                    name: "read".into(),
                    input_json: r#"{"path":"a.rs"}"#.into(),
                },
            ]
        );

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events.contains(&Event::TextDelta {
            text: "Hello ".into()
        }));
        assert!(events.contains(&Event::ToolCallCompleted {
            id: ToolCallId::parse("toolu_1").unwrap(),
            name: "read".into(),
            input_json: r#"{"path":"a.rs"}"#.into(),
        }));
    }

    #[tokio::test]
    async fn rejects_empty_or_whitespace_tool_use_id_in_stream() {
        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"   \",\"name\":\"read\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let url = serve_single_http(sse_response(sse)).await;
        let client = AnthropicClient::from_config(&test_config(url, "sk-test", 0)).unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let err = client
            .stream_completion(&sample_request(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Protocol(_)));
    }

    #[tokio::test]
    async fn rejects_truncated_stream_missing_message_stop() {
        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hi\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        let url = serve_single_http(sse_response(sse)).await;

        let client = AnthropicClient::from_config(&test_config(url, "sk-test", 0)).unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let err = client
            .stream_completion(&sample_request(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Network(_)));
    }

    #[tokio::test]
    async fn rejects_invalid_or_null_tool_input_json() {
        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"null\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let url = serve_single_http(sse_response(sse)).await;

        let client = AnthropicClient::from_config(&test_config(url, "sk-test", 0)).unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let err = client
            .stream_completion(&sample_request(), &tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, OopsError::Protocol(_)));
    }

    #[test]
    fn build_wire_request_filters_unsigned_thinking_and_empty_blocks() {
        let req = CompletionRequest {
            system_prompt: "sys".into(),
            messages: vec![
                Message::user_text("hi"),
                // 仅含无签名思考和空文本的 assistant 消息会被整体跳过。
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "unsigned".into(),
                        signature: None,
                    },
                    ContentBlock::Thinking {
                        text: "empty-sig".into(),
                        signature: Some(String::new()),
                    },
                    ContentBlock::Text {
                        text: String::new(),
                    },
                ]),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "signed".into(),
                        signature: Some("sig_ok".into()),
                    },
                    ContentBlock::Text {
                        text: String::new(),
                    },
                    ContentBlock::Text {
                        text: "answer".into(),
                    },
                ]),
            ],
            tools: Vec::new(),
            max_tokens: 256,
            thinking: None,
        };

        let wire = build_wire_request("claude-test", &req).unwrap();
        let json = serde_json::to_value(&wire).unwrap();
        let msgs = json["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        let assistant_blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 2);
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(assistant_blocks[0]["signature"], "sig_ok");
        assert_eq!(assistant_blocks[1]["type"], "text");
        assert_eq!(assistant_blocks[1]["text"], "answer");

        // 若无签名思考块夹在两轮 user 之间，过滤后仍必须补齐占位 assistant 以维持 user/assistant 交替。
        let resumed_req = CompletionRequest {
            system_prompt: "sys".into(),
            messages: vec![
                Message::user_text("u1"),
                Message::assistant(vec![ContentBlock::Thinking {
                    text: "from-openai".into(),
                    signature: None,
                }]),
                Message::user_text("u2"),
            ],
            tools: Vec::new(),
            max_tokens: 256,
            thinking: None,
        };
        let resumed_json =
            serde_json::to_value(build_wire_request("claude-test", &resumed_req).unwrap()).unwrap();
        let resumed_msgs = resumed_json["messages"].as_array().unwrap();
        assert_eq!(resumed_msgs.len(), 3);
        assert_eq!(resumed_msgs[0]["role"], "user");
        assert_eq!(resumed_msgs[1]["role"], "assistant");
        assert_eq!(resumed_msgs[2]["role"], "user");
    }

    #[test]
    fn build_wire_request_adds_bounded_cache_control_breakpoints() {
        let req = CompletionRequest {
            system_prompt: "You are oops.".into(),
            messages: vec![
                Message::user_text("turn 1"),
                Message::assistant(vec![ContentBlock::Text {
                    text: "reply 1".into(),
                }]),
                Message::user_text("turn 2"),
                Message::assistant(vec![ContentBlock::Text {
                    text: "reply 2".into(),
                }]),
                Message::user_text("turn 3"),
            ],
            tools: vec![
                ToolSpec {
                    name: "read".into(),
                    description: "read file".into(),
                    input_schema_json: r#"{"type":"object"}"#.into(),
                },
                ToolSpec {
                    name: "write".into(),
                    description: "write file".into(),
                    input_schema_json: r#"{"type":"object"}"#.into(),
                },
            ],
            max_tokens: 512,
            thinking: None,
        };

        let wire = build_wire_request("claude-sonnet", &req).unwrap();
        let json = serde_json::to_value(&wire).unwrap();

        assert_eq!(json["system"][0]["type"], "text");
        assert_eq!(json["system"][0]["cache_control"]["type"], "ephemeral");

        assert!(json["tools"][0].get("cache_control").is_none());
        assert_eq!(json["tools"][1]["cache_control"]["type"], "ephemeral");

        assert!(
            json["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            json["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            json["messages"][4]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        fn count_cache_controls(val: &Value) -> usize {
            match val {
                Value::Object(map) => {
                    let here = usize::from(map.contains_key("cache_control"));
                    here + map.values().map(count_cache_controls).sum::<usize>()
                }
                Value::Array(arr) => arr.iter().map(count_cache_controls).sum(),
                _ => 0,
            }
        }
        assert_eq!(count_cache_controls(&json), 4);
    }

    #[test]
    fn apply_usage_normalizes_total_input_without_double_counting() {
        let mut acc = StreamAccumulator::default();
        acc.apply_usage(WireUsage {
            input_tokens: Some(100),
            output_tokens: Some(5),
            cache_read_input_tokens: Some(400),
            cache_creation_input_tokens: Some(50),
        });
        assert_eq!(acc.usage.input_tokens, 550);
        assert_eq!(acc.usage.cache_read_input_tokens, 400);
        assert_eq!(acc.usage.cache_creation_input_tokens, 50);

        // message_delta 仅更新 output_tokens 时不得重复叠加缓存 token。
        acc.apply_usage(WireUsage {
            input_tokens: None,
            output_tokens: Some(80),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        });
        assert_eq!(acc.usage.input_tokens, 550);
        assert_eq!(acc.usage.output_tokens, 80);

        // message_delta 若更新原始 input_tokens，应基于原始字段重新求和。
        acc.apply_usage(WireUsage {
            input_tokens: Some(120),
            output_tokens: Some(90),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        });
        assert_eq!(acc.usage.input_tokens, 570);
        assert_eq!(acc.usage.output_tokens, 90);
    }
}

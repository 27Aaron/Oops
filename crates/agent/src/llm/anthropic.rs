use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use oops_proto::{Config, ReasoningEffort, SecretString, ThinkingBlock, TokenUsage, ToolCallId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::http_support::{
    SseDecoder, SseEvent, SseLineOutcome, SseRequestOptions, build_http_client,
    cached_tool_schemas, is_unsupported_reasoning_error, send_and_stream_sse, send_event,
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
    max_retries: u32,
    max_response_bytes: usize,
}

impl AnthropicProvider {
    pub fn new(config: &Config) -> Result<Self, AgentError> {
        Self::with_options(
            format!("{}/messages", config.base_url),
            config.api_key.clone(),
            Duration::from_secs(config.timeout_secs),
            config.max_retries,
            config.max_response_bytes,
        )
    }

    #[cfg(test)]
    fn with_timeout(
        endpoint: String,
        api_key: Option<SecretString>,
        timeout: Duration,
        max_response_bytes: usize,
    ) -> Result<Self, AgentError> {
        Self::with_options(endpoint, api_key, timeout, 0, max_response_bytes)
    }

    fn with_options(
        endpoint: String,
        api_key: Option<SecretString>,
        timeout: Duration,
        max_retries: u32,
        max_response_bytes: usize,
    ) -> Result<Self, AgentError> {
        let client = build_http_client(timeout)?;
        Ok(Self {
            client,
            endpoint,
            api_key,
            timeout,
            max_retries,
            max_response_bytes,
        })
    }

    async fn run_stream(
        &self,
        mut request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> Result<(), AgentError> {
        let had_reasoning = request.reasoning_effort.is_some();
        match self.run_stream_once(&request, &tx, &cancel).await {
            Ok(()) => Ok(()),
            Err(err) if had_reasoning && is_unsupported_reasoning_error(&err) => {
                request.reasoning_effort = None;
                self.run_stream_once(&request, &tx, &cancel).await
            }
            Err(err) => Err(err),
        }
    }

    async fn run_stream_once(
        &self,
        request: &CompletionRequest,
        tx: &mpsc::Sender<ProviderEvent>,
        cancel: &CancellationToken,
    ) -> Result<(), AgentError> {
        let payload = build_wire_request(request)?;
        let body_bytes = serde_json::to_vec(&payload).map_err(|err| AgentError::Provider {
            message: format!("failed to serialize request payload: {err}"),
        })?;

        let decoder = AnthropicSseDecoder {
            tx: tx.clone(),
            cancel: cancel.clone(),
            stop_reason: None,
            partial_thinking: BTreeMap::new(),
            last_thinking_index: None,
            partial_calls: BTreeMap::new(),
            uncached_input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            saw_usage: false,
        };

        send_and_stream_sse(
            || {
                let mut req = self
                    .client
                    .post(&self.endpoint)
                    .header("anthropic-version", ANTHROPIC_API_VERSION)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body_bytes.clone());
                if let Some(key) = &self.api_key {
                    req = req.header("x-api-key", key.expose());
                }
                req
            },
            SseRequestOptions {
                timeout: self.timeout,
                max_retries: self.max_retries,
                max_response_bytes: self.max_response_bytes,
                api_key: self.api_key.as_ref(),
                eof_message: "unexpected EOF before message_stop",
            },
            tx,
            cancel,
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

enum PartialThinkingBlock {
    Thinking { text: String, signature: String },
    Redacted { data: String },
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
    stop_reason: Option<String>,
    partial_thinking: BTreeMap<usize, PartialThinkingBlock>,
    last_thinking_index: Option<usize>,
    partial_calls: BTreeMap<usize, PartialToolUse>,
    uncached_input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    saw_usage: bool,
}

impl AnthropicSseDecoder {
    fn next_thinking_index(&self) -> usize {
        self.partial_thinking
            .keys()
            .next_back()
            .map_or(0, |last| last.saturating_add(1))
    }

    fn record_usage(&mut self, usage: &WireAnthropicUsage) {
        if let Some(v) = usage.input_tokens {
            self.uncached_input_tokens = v;
            self.saw_usage = true;
        }
        if let Some(v) = usage.cache_read_input_tokens {
            self.cache_read_tokens = v;
            self.saw_usage = true;
        }
        if let Some(v) = usage.cache_creation_input_tokens {
            self.cache_write_tokens = v;
            self.saw_usage = true;
        }
        if let Some(v) = usage.output_tokens {
            self.output_tokens = v;
            self.saw_usage = true;
        }
    }

    async fn emit_usage(&self) -> Result<(), AgentError> {
        if self.saw_usage {
            let total_input = self
                .uncached_input_tokens
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens);
            let usage = TokenUsage {
                input_tokens: total_input,
                output_tokens: self.output_tokens,
                cache_read_tokens: self.cache_read_tokens,
                cache_write_tokens: self.cache_write_tokens,
            };
            if !usage.is_empty() {
                send_event(&self.tx, &self.cancel, ProviderEvent::Usage(usage)).await?;
            }
        }
        Ok(())
    }
}

impl SseDecoder for AnthropicSseDecoder {
    async fn on_event(&mut self, sse: SseEvent<'_>) -> Result<SseLineOutcome, AgentError> {
        if sse.data == "[DONE]" {
            return Ok(SseLineOutcome::Done);
        }

        let event: WireStreamEvent =
            serde_json::from_str(sse.data).map_err(|err| AgentError::Provider {
                message: format!("malformed SSE JSON payload: {err}"),
            })?;

        let kind = event.kind.as_deref().or(sse.event).unwrap_or("");

        match kind {
            "message_start" => {
                if let Some(usage) = event.message.and_then(|m| m.usage) {
                    self.record_usage(&usage);
                }
            }
            "content_block_start" => {
                if let Some(block) = event.content_block {
                    match block.kind.as_str() {
                        "tool_use" => {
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
                        "thinking" => {
                            let idx = event.index.unwrap_or_else(|| self.next_thinking_index());
                            self.last_thinking_index = Some(idx);
                            let initial_text = block.thinking.unwrap_or_default();
                            let initial_sig = block.signature.unwrap_or_default();
                            if !initial_text.is_empty() {
                                send_event(
                                    &self.tx,
                                    &self.cancel,
                                    ProviderEvent::ThinkingDelta(initial_text.clone()),
                                )
                                .await?;
                            }
                            self.partial_thinking.insert(
                                idx,
                                PartialThinkingBlock::Thinking {
                                    text: initial_text,
                                    signature: initial_sig,
                                },
                            );
                        }
                        "redacted_thinking" => {
                            if let Some(data) = block.data
                                && !data.is_empty()
                            {
                                let idx = event.index.unwrap_or_else(|| self.next_thinking_index());
                                self.partial_thinking
                                    .insert(idx, PartialThinkingBlock::Redacted { data });
                            }
                        }
                        _ => {}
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
                                send_event(&self.tx, &self.cancel, ProviderEvent::TextDelta(text))
                                    .await?;
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(thinking) = delta.thinking
                                && !thinking.is_empty()
                            {
                                let idx = event
                                    .index
                                    .unwrap_or_else(|| self.last_thinking_index.unwrap_or(0));
                                self.last_thinking_index = Some(idx);
                                match self.partial_thinking.entry(idx).or_insert_with(|| {
                                    PartialThinkingBlock::Thinking {
                                        text: String::new(),
                                        signature: String::new(),
                                    }
                                }) {
                                    PartialThinkingBlock::Thinking { text, .. } => {
                                        text.push_str(&thinking);
                                    }
                                    PartialThinkingBlock::Redacted { .. } => {}
                                }
                                send_event(
                                    &self.tx,
                                    &self.cancel,
                                    ProviderEvent::ThinkingDelta(thinking),
                                )
                                .await?;
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(sig) = delta.signature
                                && !sig.is_empty()
                            {
                                let idx = event
                                    .index
                                    .unwrap_or_else(|| self.last_thinking_index.unwrap_or(0));
                                self.last_thinking_index = Some(idx);
                                match self.partial_thinking.entry(idx).or_insert_with(|| {
                                    PartialThinkingBlock::Thinking {
                                        text: String::new(),
                                        signature: String::new(),
                                    }
                                }) {
                                    PartialThinkingBlock::Thinking { signature, .. } => {
                                        signature.push_str(&sig);
                                    }
                                    PartialThinkingBlock::Redacted { .. } => {}
                                }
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
                if let Some(usage) = event.usage {
                    self.record_usage(&usage);
                }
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

    async fn finish(mut self) -> Result<(), AgentError> {
        if let Some(reason) = self.stop_reason.as_deref()
            && matches!(
                reason,
                "max_tokens" | "refusal" | "model_context_window_exceeded"
            )
        {
            self.emit_usage().await?;
            return Err(AgentError::Provider {
                message: format!("response incomplete: stop_reason={reason}"),
            });
        }

        for (_, partial) in std::mem::take(&mut self.partial_thinking) {
            let block = match partial {
                PartialThinkingBlock::Thinking { text, signature } => {
                    if text.is_empty() && signature.is_empty() {
                        continue;
                    }
                    ThinkingBlock::Thinking {
                        text,
                        signature: (!signature.is_empty()).then_some(signature),
                    }
                }
                PartialThinkingBlock::Redacted { data } => {
                    if data.is_empty() {
                        continue;
                    }
                    ThinkingBlock::Redacted { data }
                }
            };
            send_event(&self.tx, &self.cancel, ProviderEvent::ThinkingBlock(block)).await?;
        }

        for (_, partial) in std::mem::take(&mut self.partial_calls) {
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
            send_event(&self.tx, &self.cancel, ProviderEvent::ToolCall(call)).await?;
        }
        self.emit_usage().await?;
        Ok(())
    }
}

fn build_wire_request(request: &CompletionRequest) -> Result<WireMessagesRequest<'_>, AgentError> {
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

    let read_tool_ids = crate::media::image_capable_tool_calls(&request.messages);
    let mut wire_messages: Vec<WireMessage> = Vec::with_capacity(request.messages.len());

    for msg in &request.messages {
        match msg {
            Message::User { content } => {
                let (text_part, images) = crate::media::split_text_and_images(content);
                if !text_part.trim().is_empty() || images.is_empty() {
                    let text = if text_part.trim().is_empty() {
                        "(empty message)".to_string()
                    } else {
                        text_part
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
                for img in images {
                    push_block(
                        &mut wire_messages,
                        "user",
                        WireContentBlock::Image {
                            source: WireImageSource {
                                kind: "base64",
                                media_type: img.media_type,
                                data: img.data_base64,
                            },
                            cache_control: None,
                        },
                    );
                }
            }
            Message::Assistant {
                content,
                thinking_blocks,
                tool_calls,
            } => {
                let mut blocks = Vec::new();
                // Anthropic requires thinking blocks to carry a valid signature and keep exact
                // original block order on replay; omit unsigned thinking blocks.
                for block in thinking_blocks {
                    match block {
                        ThinkingBlock::Thinking { text, signature } => {
                            if let Some(sig) = signature
                                && !sig.is_empty()
                            {
                                blocks.push(WireContentBlock::Thinking {
                                    thinking: text.clone(),
                                    signature: sig.clone(),
                                });
                            }
                        }
                        ThinkingBlock::Redacted { data } => {
                            if !data.is_empty() {
                                blocks.push(WireContentBlock::RedactedThinking {
                                    data: data.clone(),
                                });
                            }
                        }
                    }
                }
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
                let (text_part, images) = crate::media::split_tool_text_and_images(
                    content,
                    read_tool_ids.contains(tool_call_id),
                );
                let tool_content = if images.is_empty() {
                    WireToolResultContent::Text(content.clone())
                } else {
                    let mut parts = Vec::with_capacity(images.len() + 1);
                    if !text_part.trim().is_empty() {
                        parts.push(WireToolResultBlock::Text { text: text_part });
                    }
                    for img in images {
                        parts.push(WireToolResultBlock::Image {
                            source: WireImageSource {
                                kind: "base64",
                                media_type: img.media_type,
                                data: img.data_base64,
                            },
                        });
                    }
                    WireToolResultContent::Blocks(parts)
                };
                // Consecutive tool results must be grouped into a single `user` message.
                push_block(
                    &mut wire_messages,
                    "user",
                    WireContentBlock::ToolResult {
                        tool_use_id: tool_call_id.as_str().to_string(),
                        content: tool_content,
                        is_error: !ok,
                        cache_control: None,
                    },
                );
            }
        }
    }

    // Incremental cache breakpoint on the latest message block for multi-turn cache reuse.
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
    for extra in &request.extra_tools {
        let input_schema: serde_json::Value = serde_json::from_str(&extra.parameters_schema)
            .unwrap_or_else(|_| serde_json::json!({"type": "object", "properties": {}}));
        tools.push(WireTool {
            name: extra.name.as_str(),
            description: extra.description.as_str(),
            input_schema: Cow::Owned(input_schema),
            cache_control: None,
        });
    }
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

    let thinking = request.reasoning_effort.map(|effort| {
        let budget_tokens = match effort {
            ReasoningEffort::Low => 2048,
            ReasoningEffort::Medium => 4096,
            ReasoningEffort::High => 8192,
        };
        WireThinkingConfig {
            kind: "enabled",
            budget_tokens,
        }
    });
    let max_tokens = match &thinking {
        Some(cfg) => DEFAULT_MAX_TOKENS.max(cfg.budget_tokens.saturating_add(DEFAULT_MAX_TOKENS)),
        None => DEFAULT_MAX_TOKENS,
    };

    Ok(WireMessagesRequest {
        model: &request.model,
        max_tokens,
        stream: true,
        thinking,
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
struct WireThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
    budget_tokens: u32,
}

#[derive(Serialize)]
struct WireMessagesRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<WireThinkingConfig>,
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
struct WireImageSource {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: String,
    data: String,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireToolResultBlock {
    Text { text: String },
    Image { source: WireImageSource },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireToolResultContent {
    Text(String),
    Blocks(Vec<WireToolResultBlock>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireContentBlock {
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: WireImageSource,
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
        content: WireToolResultContent,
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
            | Self::Image { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. } => *cache_control = Some(control),
            Self::Thinking { .. } | Self::RedactedThinking { .. } => {}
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
    message: Option<WireMessageStart>,
    content_block: Option<WireContentBlockStart>,
    delta: Option<WireDelta>,
    usage: Option<WireAnthropicUsage>,
    error: Option<WireErrorDetail>,
}

#[derive(Deserialize)]
struct WireMessageStart {
    usage: Option<WireAnthropicUsage>,
}

#[derive(Deserialize)]
struct WireAnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct WireContentBlockStart {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    name: Option<String>,
    input: Option<serde_json::Value>,
    thinking: Option<String>,
    signature: Option<String>,
    data: Option<String>,
}

#[derive(Deserialize)]
struct WireDelta {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
    thinking: Option<String>,
    signature: Option<String>,
    partial_json: Option<String>,
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireErrorDetail {
    message: String,
}

#[cfg(test)]
mod tests;

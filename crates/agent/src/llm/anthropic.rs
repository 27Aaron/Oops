use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use oops_proto::{Config, ReasoningEffort, SecretString, TokenUsage, ToolCallId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::http_support::{
    SseDecoder, SseLineOutcome, SseRequestOptions, build_http_client, cached_tool_schemas,
    send_and_stream_sse, send_event,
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
    /// Creates a provider configured from validated [`Config`].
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
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> Result<(), AgentError> {
        let payload = build_wire_request(&request)?;
        let body_bytes = serde_json::to_vec(&payload).map_err(|err| AgentError::Provider {
            message: format!("failed to serialize request payload: {err}"),
        })?;

        let decoder = AnthropicSseDecoder {
            tx: tx.clone(),
            cancel: cancel.clone(),
            current_event: None,
            stop_reason: None,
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
            &tx,
            &cancel,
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
    uncached_input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    saw_usage: bool,
}

impl AnthropicSseDecoder {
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
                        "redacted_thinking" => {
                            if let Some(data) = block.data
                                && !data.is_empty()
                                && !send_event(
                                    &self.tx,
                                    &self.cancel,
                                    ProviderEvent::RedactedThinking(data),
                                )
                                .await?
                            {
                                return Ok(SseLineOutcome::Done);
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
                        Some("thinking_delta") => {
                            if let Some(thinking) = delta.thinking
                                && !thinking.is_empty()
                                && !send_event(
                                    &self.tx,
                                    &self.cancel,
                                    ProviderEvent::ThinkingDelta(thinking),
                                )
                                .await?
                            {
                                return Ok(SseLineOutcome::Done);
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(sig) = delta.signature
                                && !sig.is_empty()
                                && !send_event(
                                    &self.tx,
                                    &self.cancel,
                                    ProviderEvent::ThinkingSignature(sig),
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
                let _ = send_event(&self.tx, &self.cancel, ProviderEvent::Usage(usage)).await?;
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
                thinking,
                thinking_signature,
                redacted_thinking,
                tool_calls,
            } => {
                let mut blocks = Vec::new();
                // Replay signed thinking blocks verbatim for Anthropic multi-step tool turns.
                // Unsigned thinking blocks (e.g. imported from another provider) are safely omitted.
                if let (Some(thought), Some(sig)) = (thinking, thinking_signature)
                    && !thought.is_empty()
                    && !sig.is_empty()
                {
                    blocks.push(WireContentBlock::Thinking {
                        thinking: thought.clone(),
                        signature: sig.clone(),
                    });
                }
                for data in redacted_thinking {
                    if !data.is_empty() {
                        blocks.push(WireContentBlock::RedactedThinking { data: data.clone() });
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

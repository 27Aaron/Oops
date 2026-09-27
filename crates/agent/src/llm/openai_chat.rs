use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use oops_proto::{Config, SecretString, TokenUsage, ToolCallId};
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

/// OpenAI Chat Completions streaming provider.
pub struct OpenAiChatProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<SecretString>,
    timeout: Duration,
    max_retries: u32,
    max_response_bytes: usize,
}

impl OpenAiChatProvider {
    pub fn new(config: &Config) -> Result<Self, AgentError> {
        Self::with_options(
            format!("{}/chat/completions", config.base_url),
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

        let decoder = ChatSseDecoder {
            tx: tx.clone(),
            cancel: cancel.clone(),
            partial_calls: BTreeMap::new(),
            last_unindexed_index: None,
            finish_reason: None,
            refusal: String::new(),
            usage: None,
        };

        send_and_stream_sse(
            || {
                let mut req = self
                    .client
                    .post(&self.endpoint)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body_bytes.clone());
                if let Some(key) = &self.api_key {
                    req = req.bearer_auth(key.expose());
                }
                req
            },
            SseRequestOptions {
                timeout: self.timeout,
                max_retries: self.max_retries,
                max_response_bytes: self.max_response_bytes,
                api_key: self.api_key.as_ref(),
                eof_message: "unexpected EOF before stream completion marker",
            },
            tx,
            cancel,
            decoder,
        )
        .await
    }
}

impl Provider for OpenAiChatProvider {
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
struct PartialToolCall {
    id: String,
    name: String,
    arguments_json: String,
}

struct ChatSseDecoder {
    tx: mpsc::Sender<ProviderEvent>,
    cancel: CancellationToken,
    partial_calls: BTreeMap<usize, PartialToolCall>,
    last_unindexed_index: Option<usize>,
    finish_reason: Option<String>,
    refusal: String,
    usage: Option<TokenUsage>,
}

impl ChatSseDecoder {
    fn resolve_tool_call_index(
        &mut self,
        explicit_index: Option<usize>,
        id: Option<&str>,
        array_pos: usize,
        batch_len: usize,
    ) -> usize {
        if let Some(idx) = explicit_index {
            return idx;
        }
        if let Some(call_id) = id.filter(|s| !s.is_empty()) {
            if let Some((&existing_idx, _)) = self
                .partial_calls
                .iter()
                .find(|(_, entry)| entry.id == call_id)
            {
                self.last_unindexed_index = Some(existing_idx);
                return existing_idx;
            }
            let next_idx = self
                .partial_calls
                .keys()
                .next_back()
                .map_or(0, |last| last.saturating_add(1));
            self.last_unindexed_index = Some(next_idx);
            return next_idx;
        }
        if batch_len > 1 {
            return array_pos;
        }
        let idx = self.last_unindexed_index.unwrap_or(0);
        self.last_unindexed_index = Some(idx);
        idx
    }
}

impl SseDecoder for ChatSseDecoder {
    async fn on_event(&mut self, sse: SseEvent<'_>) -> Result<SseLineOutcome, AgentError> {
        if sse.data == "[DONE]" {
            return Ok(SseLineOutcome::Done);
        }

        let chunk: WireChunk =
            serde_json::from_str(sse.data).map_err(|err| AgentError::Provider {
                message: format!("malformed SSE JSON payload: {err}"),
            })?;

        if let Some(err) = chunk.error {
            return Err(AgentError::Provider {
                message: err.message,
            });
        }

        if let Some(wire_usage) = chunk.usage {
            let usage = TokenUsage {
                input_tokens: wire_usage.prompt_tokens.unwrap_or(0),
                output_tokens: wire_usage.completion_tokens.unwrap_or(0),
                cache_read_tokens: wire_usage
                    .prompt_tokens_details
                    .and_then(|d| d.cached_tokens)
                    .unwrap_or(0),
                cache_write_tokens: 0,
            };
            if !usage.is_empty() {
                self.usage = Some(usage);
            }
        }

        for choice in chunk.choices {
            if let Some(reason) = choice.finish_reason.filter(|r| !r.is_empty()) {
                self.finish_reason = Some(reason);
            }
            if let Some(refusal) = choice.delta.refusal.filter(|r| !r.is_empty()) {
                self.refusal.push_str(&refusal);
            }
            if let Some(reasoning) = choice
                .delta
                .reasoning_content
                .filter(|r| !r.is_empty())
                .or_else(|| choice.delta.reasoning.filter(|r| !r.is_empty()))
            {
                send_event(
                    &self.tx,
                    &self.cancel,
                    ProviderEvent::ThinkingDelta(reasoning),
                )
                .await?;
            }
            if let Some(content) = choice.delta.content
                && !content.is_empty()
            {
                send_event(&self.tx, &self.cancel, ProviderEvent::TextDelta(content)).await?;
            }

            let batch_len = choice.delta.tool_calls.len();
            for (array_pos, tc) in choice.delta.tool_calls.into_iter().enumerate() {
                let idx =
                    self.resolve_tool_call_index(tc.index, tc.id.as_deref(), array_pos, batch_len);
                let entry = self.partial_calls.entry(idx).or_default();
                if let Some(id) = tc.id
                    && !id.is_empty()
                {
                    entry.id = id;
                }
                if let Some(func) = tc.function {
                    if let Some(name) = func.name
                        && !name.is_empty()
                    {
                        entry.name = name;
                    }
                    if let Some(args) = func.arguments {
                        entry.arguments_json.push_str(&args);
                    }
                }
            }
        }

        Ok(SseLineOutcome::Continue)
    }

    async fn finish(self) -> Result<(), AgentError> {
        if !self.refusal.trim().is_empty() {
            if let Some(usage) = self.usage {
                send_event(&self.tx, &self.cancel, ProviderEvent::Usage(usage)).await?;
            }
            return Err(AgentError::Provider {
                message: format!("model refused request: {}", self.refusal.trim()),
            });
        }
        if let Some(reason) = self.finish_reason.as_deref()
            && matches!(reason, "length" | "content_filter")
        {
            if let Some(usage) = self.usage {
                send_event(&self.tx, &self.cancel, ProviderEvent::Usage(usage)).await?;
            }
            return Err(AgentError::Provider {
                message: format!("response incomplete: finish_reason={reason}"),
            });
        }

        for (_, partial) in self.partial_calls {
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
            send_event(&self.tx, &self.cancel, ProviderEvent::ToolCall(call)).await?;
        }
        if let Some(usage) = self.usage {
            send_event(&self.tx, &self.cancel, ProviderEvent::Usage(usage)).await?;
        }
        Ok(())
    }
}

fn build_wire_request(request: &CompletionRequest) -> Result<WireChatRequest<'_>, AgentError> {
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

    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if !request.system_prompt.is_empty() {
        messages.push(WireMessage {
            role: "system",
            content: Some(WireMessageContent::Text(&request.system_prompt)),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    let read_tool_ids = crate::media::image_capable_tool_calls(&request.messages);
    let mut deferred_tool_images: Vec<WireContentPart> = Vec::new();
    let flush_tool_images = |out: &mut Vec<WireMessage<'_>>, pending: &mut Vec<WireContentPart>| {
        if !pending.is_empty() {
            out.push(WireMessage {
                role: "user",
                content: Some(WireMessageContent::Parts(std::mem::take(pending))),
                tool_calls: Vec::new(),
                tool_call_id: None,
            });
        }
    };

    for msg in &request.messages {
        match msg {
            Message::User { content } => {
                flush_tool_images(&mut messages, &mut deferred_tool_images);
                let (text_part, images) = crate::media::split_text_and_images(content);
                if images.is_empty() {
                    messages.push(WireMessage {
                        role: "user",
                        content: Some(WireMessageContent::Text(content)),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                    });
                } else {
                    let mut parts = Vec::with_capacity(images.len() + 1);
                    if !text_part.trim().is_empty() {
                        parts.push(WireContentPart::Text { text: text_part });
                    }
                    for img in images {
                        parts.push(WireContentPart::ImageUrl {
                            image_url: WireImageUrl {
                                url: img.data_url(),
                            },
                        });
                    }
                    messages.push(WireMessage {
                        role: "user",
                        content: Some(WireMessageContent::Parts(parts)),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                    });
                }
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                flush_tool_images(&mut messages, &mut deferred_tool_images);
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
                    Some(WireMessageContent::Text(content.as_str()))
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
                ..
            } => {
                let (text_part, images) = crate::media::split_tool_text_and_images(
                    content,
                    read_tool_ids.contains(tool_call_id),
                );
                if images.is_empty() {
                    messages.push(WireMessage {
                        role: "tool",
                        content: Some(WireMessageContent::Text(content)),
                        tool_calls: Vec::new(),
                        tool_call_id: Some(tool_call_id.as_str()),
                    });
                } else {
                    messages.push(WireMessage {
                        role: "tool",
                        content: Some(WireMessageContent::OwnedText(if text_part.is_empty() {
                            "image attached".to_string()
                        } else {
                            text_part
                        })),
                        tool_calls: Vec::new(),
                        tool_call_id: Some(tool_call_id.as_str()),
                    });
                    for img in images {
                        deferred_tool_images.push(WireContentPart::ImageUrl {
                            image_url: WireImageUrl {
                                url: img.data_url(),
                            },
                        });
                    }
                }
            }
        }
    }
    flush_tool_images(&mut messages, &mut deferred_tool_images);

    let mut tools: Vec<WireTool<'_>> = cached_tool_schemas(request.tools)?
        .into_iter()
        .map(|(def, parameters)| WireTool {
            kind: "function",
            function: WireToolFunction {
                name: def.name,
                description: def.description,
                parameters,
            },
        })
        .collect();
    for extra in &request.extra_tools {
        let parameters: serde_json::Value = serde_json::from_str(&extra.parameters_schema)
            .unwrap_or_else(|_| serde_json::json!({"type": "object", "properties": {}}));
        tools.push(WireTool {
            kind: "function",
            function: WireToolFunction {
                name: extra.name.as_str(),
                description: extra.description.as_str(),
                parameters: Cow::Owned(parameters),
            },
        });
    }

    Ok(WireChatRequest {
        model: &request.model,
        stream: true,
        stream_options: WireStreamOptions {
            include_usage: true,
        },
        reasoning_effort: request.reasoning_effort.map(|e| e.as_str()),
        messages,
        tools,
    })
}

#[derive(Serialize)]
struct WireStreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct WireChatRequest<'a> {
    model: &'a str,
    stream: bool,
    stream_options: WireStreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
}

#[derive(Serialize)]
struct WireImageUrl {
    url: String,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireContentPart {
    Text { text: String },
    ImageUrl { image_url: WireImageUrl },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireMessageContent<'a> {
    Text(&'a str),
    OwnedText(String),
    Parts(Vec<WireContentPart>),
}

#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<WireMessageContent<'a>>,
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
    parameters: Cow<'static, serde_json::Value>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct WireChunk {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    choices: Vec<WireChoice>,
    usage: Option<WireUsage>,
    error: Option<WireErrorDetail>,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<WirePromptTokensDetails>,
}

#[derive(Deserialize)]
struct WirePromptTokensDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct WireChoice {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    delta: WireDelta,
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct WireDelta {
    content: Option<String>,
    refusal: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tool_calls: Vec<WireToolCallDelta>,
}

#[derive(Deserialize)]
struct WireToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    id: Option<String>,
    function: Option<WireFunctionDelta>,
}

#[derive(Deserialize)]
struct WireFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct WireErrorDetail {
    message: String,
}

#[cfg(test)]
mod tests;

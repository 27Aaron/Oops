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

/// OpenAI Responses API streaming provider (`store = false`).
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<SecretString>,
    timeout: Duration,
    max_retries: u32,
    max_response_bytes: usize,
}

impl OpenAiResponsesProvider {
    pub fn new(config: &Config) -> Result<Self, AgentError> {
        Self::with_options(
            format!("{}/responses", config.base_url),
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

        let decoder = ResponsesSseDecoder {
            tx: tx.clone(),
            cancel: cancel.clone(),
            partial_calls: BTreeMap::new(),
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
                eof_message: "unexpected EOF before response completion",
            },
            tx,
            cancel,
            decoder,
        )
        .await
    }
}

impl Provider for OpenAiResponsesProvider {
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
struct PartialFunctionCall {
    call_id: String,
    name: String,
    arguments_json: String,
}

struct ResponsesSseDecoder {
    tx: mpsc::Sender<ProviderEvent>,
    cancel: CancellationToken,
    partial_calls: BTreeMap<usize, PartialFunctionCall>,
    refusal: String,
    usage: Option<TokenUsage>,
}

impl ResponsesSseDecoder {
    fn record_usage(&mut self, wire_usage: &WireResponseUsage) {
        let usage = TokenUsage {
            input_tokens: wire_usage.input_tokens.unwrap_or(0),
            output_tokens: wire_usage.output_tokens.unwrap_or(0),
            cache_read_tokens: wire_usage
                .input_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0),
            cache_write_tokens: 0,
        };
        if !usage.is_empty() {
            self.usage = Some(usage);
        }
    }

    async fn emit_usage(&self) -> Result<(), AgentError> {
        if let Some(usage) = self.usage {
            send_event(&self.tx, &self.cancel, ProviderEvent::Usage(usage)).await?;
        }
        Ok(())
    }
}

impl SseDecoder for ResponsesSseDecoder {
    async fn on_event(&mut self, sse: SseEvent<'_>) -> Result<SseLineOutcome, AgentError> {
        if sse.data == "[DONE]" {
            return Ok(SseLineOutcome::Done);
        }

        let event: WireStreamEvent =
            serde_json::from_str(sse.data).map_err(|err| AgentError::Provider {
                message: format!("malformed SSE JSON payload: {err}"),
            })?;

        match event.kind.as_str() {
            "response.output_text.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                {
                    send_event(&self.tx, &self.cancel, ProviderEvent::TextDelta(delta)).await?;
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                {
                    send_event(&self.tx, &self.cancel, ProviderEvent::ThinkingDelta(delta)).await?;
                }
            }
            "response.refusal.delta" => {
                if let Some(delta) = event.delta {
                    self.refusal.push_str(&delta);
                }
            }
            "response.refusal.done" => {
                if let Some(refusal) = event.refusal
                    && !refusal.is_empty()
                {
                    self.refusal = refusal;
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = event.item
                    && item.kind == "function_call"
                {
                    let idx = event.output_index.unwrap_or(self.partial_calls.len());
                    let entry = self.partial_calls.entry(idx).or_default();
                    if let Some(call_id) = item.call_id
                        && !call_id.is_empty()
                    {
                        entry.call_id = call_id;
                    }
                    if let Some(name) = item.name
                        && !name.is_empty()
                    {
                        entry.name = name;
                    }
                    if let Some(args) = item.arguments
                        && !args.is_empty()
                    {
                        entry.arguments_json = args;
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let (Some(idx), Some(delta)) = (event.output_index, event.delta) {
                    self.partial_calls
                        .entry(idx)
                        .or_default()
                        .arguments_json
                        .push_str(&delta);
                }
            }
            "response.function_call_arguments.done" => {
                if let (Some(idx), Some(arguments)) = (event.output_index, event.arguments) {
                    self.partial_calls.entry(idx).or_default().arguments_json = arguments;
                }
            }
            "response.completed" => {
                if let Some(wire_usage) = event.response.as_ref().and_then(|r| r.usage.as_ref()) {
                    self.record_usage(wire_usage);
                }
                return Ok(SseLineOutcome::Done);
            }
            "response.failed" => {
                let detail = event
                    .response
                    .and_then(|r| r.error)
                    .map(|e| e.message)
                    .unwrap_or_else(|| "response failed".to_string());
                return Err(AgentError::Provider { message: detail });
            }
            "response.incomplete" => {
                if let Some(wire_usage) = event.response.as_ref().and_then(|r| r.usage.as_ref()) {
                    self.record_usage(wire_usage);
                }
                self.emit_usage().await?;
                let reason = event
                    .response
                    .and_then(|r| r.incomplete_details)
                    .and_then(|d| d.reason)
                    .unwrap_or_else(|| "unknown reason".to_string());
                return Err(AgentError::Provider {
                    message: format!("response incomplete: {reason}"),
                });
            }
            "error" => {
                let message = event
                    .error
                    .map(|e| e.message)
                    .or(event.message)
                    .unwrap_or_else(|| "provider stream error".to_string());
                return Err(AgentError::Provider { message });
            }
            _ => {}
        }

        Ok(SseLineOutcome::Continue)
    }

    async fn finish(mut self) -> Result<(), AgentError> {
        if !self.refusal.trim().is_empty() {
            self.emit_usage().await?;
            return Err(AgentError::Provider {
                message: format!("model refused request: {}", self.refusal.trim()),
            });
        }

        for (_, partial) in std::mem::take(&mut self.partial_calls) {
            if partial.name.trim().is_empty() {
                return Err(AgentError::Provider {
                    message: "received function_call item without a tool name".to_string(),
                });
            }
            let id = if partial.call_id.is_empty() {
                ToolCallId::generate()
            } else {
                ToolCallId::parse(partial.call_id).map_err(|_| AgentError::Provider {
                    message: "received invalid call_id from provider".to_string(),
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
        self.emit_usage().await?;
        Ok(())
    }
}

fn build_wire_request(request: &CompletionRequest) -> Result<WireResponsesRequest<'_>, AgentError> {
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
    let mut input = Vec::with_capacity(request.messages.len());
    let mut deferred_tool_images: Vec<WireInputPart> = Vec::new();
    let flush_tool_images = |out: &mut Vec<WireInputItem<'_>>, pending: &mut Vec<WireInputPart>| {
        if !pending.is_empty() {
            out.push(WireInputItem::Message {
                role: "user",
                content: WireInputContent::Parts(std::mem::take(pending)),
            });
        }
    };

    for msg in &request.messages {
        match msg {
            Message::User { content } => {
                flush_tool_images(&mut input, &mut deferred_tool_images);
                let (text_part, images) = crate::media::split_text_and_images(content);
                if images.is_empty() {
                    input.push(WireInputItem::Message {
                        role: "user",
                        content: WireInputContent::Text(content.as_str()),
                    });
                } else {
                    let mut parts = Vec::with_capacity(images.len() + 1);
                    if !text_part.trim().is_empty() {
                        parts.push(WireInputPart::InputText { text: text_part });
                    }
                    for img in images {
                        parts.push(WireInputPart::InputImage {
                            image_url: img.data_url(),
                        });
                    }
                    input.push(WireInputItem::Message {
                        role: "user",
                        content: WireInputContent::Parts(parts),
                    });
                }
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                flush_tool_images(&mut input, &mut deferred_tool_images);
                if !content.is_empty() || tool_calls.is_empty() {
                    input.push(WireInputItem::Message {
                        role: "assistant",
                        content: WireInputContent::Text(content.as_str()),
                    });
                }
                for tc in tool_calls {
                    input.push(WireInputItem::FunctionCall {
                        call_id: tc.id.as_str(),
                        name: tc.name.as_str(),
                        arguments: tc.arguments_json.as_str(),
                    });
                }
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
                    input.push(WireInputItem::FunctionCallOutput {
                        call_id: tool_call_id.as_str(),
                        output: WireToolOutput::Text(content.as_str()),
                    });
                } else {
                    input.push(WireInputItem::FunctionCallOutput {
                        call_id: tool_call_id.as_str(),
                        output: WireToolOutput::OwnedText(if text_part.is_empty() {
                            "image attached".to_string()
                        } else {
                            text_part
                        }),
                    });
                    for img in images {
                        deferred_tool_images.push(WireInputPart::InputImage {
                            image_url: img.data_url(),
                        });
                    }
                }
            }
        }
    }
    flush_tool_images(&mut input, &mut deferred_tool_images);

    let mut tools: Vec<WireTool<'_>> = cached_tool_schemas(request.tools)?
        .into_iter()
        .map(|(def, parameters)| WireTool {
            kind: "function",
            name: def.name,
            description: def.description,
            parameters,
            // Responses API defaults `strict` to `true`, which rejects optional
            // tool parameters omitted from `required` and keywords like `minimum`.
            strict: false,
        })
        .collect();
    for extra in &request.extra_tools {
        let parameters: serde_json::Value = serde_json::from_str(&extra.parameters_schema)
            .unwrap_or_else(|_| serde_json::json!({"type": "object", "properties": {}}));
        tools.push(WireTool {
            kind: "function",
            name: extra.name.as_str(),
            description: extra.description.as_str(),
            parameters: Cow::Owned(parameters),
            strict: false,
        });
    }

    let instructions = if request.system_prompt.is_empty() {
        None
    } else {
        Some(request.system_prompt.as_str())
    };

    let reasoning = request.reasoning_effort.map(|effort| WireReasoningConfig {
        effort: effort.as_str(),
        summary: "auto",
    });

    Ok(WireResponsesRequest {
        model: &request.model,
        stream: true,
        store: false,
        reasoning,
        instructions,
        tools,
        input,
    })
}

#[derive(Serialize)]
struct WireReasoningConfig {
    effort: &'static str,
    summary: &'static str,
}

#[derive(Serialize)]
struct WireResponsesRequest<'a> {
    model: &'a str,
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<WireReasoningConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    input: Vec<WireInputItem<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireInputPart {
    InputText { text: String },
    InputImage { image_url: String },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireInputContent<'a> {
    Text(&'a str),
    Parts(Vec<WireInputPart>),
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireToolOutput<'a> {
    Text(&'a str),
    OwnedText(String),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireInputItem<'a> {
    Message {
        role: &'static str,
        content: WireInputContent<'a>,
    },
    FunctionCall {
        call_id: &'a str,
        name: &'a str,
        arguments: &'a str,
    },
    FunctionCallOutput {
        call_id: &'a str,
        output: WireToolOutput<'a>,
    },
}

#[derive(Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    description: &'a str,
    parameters: Cow<'static, serde_json::Value>,
    strict: bool,
}

#[derive(Deserialize)]
struct WireStreamEvent {
    #[serde(rename = "type")]
    kind: String,
    delta: Option<String>,
    refusal: Option<String>,
    arguments: Option<String>,
    output_index: Option<usize>,
    item: Option<WireOutputItem>,
    response: Option<WireResponseStatus>,
    error: Option<WireErrorDetail>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct WireOutputItem {
    #[serde(rename = "type")]
    kind: String,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct WireResponseStatus {
    usage: Option<WireResponseUsage>,
    error: Option<WireErrorDetail>,
    incomplete_details: Option<WireIncompleteDetails>,
}

#[derive(Deserialize)]
struct WireResponseUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    input_tokens_details: Option<WireInputTokensDetails>,
}

#[derive(Deserialize)]
struct WireInputTokensDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct WireIncompleteDetails {
    reason: Option<String>,
}

#[derive(Deserialize)]
struct WireErrorDetail {
    message: String,
}

#[cfg(test)]
mod tests;

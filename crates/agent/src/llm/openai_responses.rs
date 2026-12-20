use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use oops_proto::{Config, SecretString, TokenUsage, ToolCallId};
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
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> Result<(), AgentError> {
        let payload = build_wire_request(&request)?;
        let body_bytes = serde_json::to_vec(&payload).map_err(|err| AgentError::Provider {
            message: format!("failed to serialize request payload: {err}"),
        })?;

        let decoder = ResponsesSseDecoder {
            tx: tx.clone(),
            cancel: cancel.clone(),
            partial_calls: BTreeMap::new(),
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
            &tx,
            &cancel,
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
    usage: Option<TokenUsage>,
}

impl SseDecoder for ResponsesSseDecoder {
    async fn on_line(&mut self, raw_line: &[u8]) -> Result<SseLineOutcome, AgentError> {
        if raw_line.is_empty() || raw_line[0] == b':' {
            return Ok(SseLineOutcome::Continue);
        }

        let line = std::str::from_utf8(raw_line).map_err(|_| AgentError::Provider {
            message: "received invalid UTF-8 in SSE stream".to_string(),
        })?;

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

        match event.kind.as_str() {
            "response.output_text.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                    && !send_event(&self.tx, &self.cancel, ProviderEvent::TextDelta(delta)).await?
                {
                    return Ok(SseLineOutcome::Done);
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = event.delta
                    && !delta.is_empty()
                    && !send_event(&self.tx, &self.cancel, ProviderEvent::ThinkingDelta(delta))
                        .await?
                {
                    return Ok(SseLineOutcome::Done);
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
                if let Some(wire_usage) = event.response.and_then(|r| r.usage) {
                    let usage = TokenUsage {
                        input_tokens: wire_usage.input_tokens.unwrap_or(0),
                        output_tokens: wire_usage.output_tokens.unwrap_or(0),
                        cache_read_tokens: wire_usage
                            .input_tokens_details
                            .and_then(|d| d.cached_tokens)
                            .unwrap_or(0),
                        cache_write_tokens: 0,
                    };
                    if !usage.is_empty() {
                        self.usage = Some(usage);
                    }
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

    async fn finish(self) -> Result<(), AgentError> {
        for (_, partial) in self.partial_calls {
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
            if !send_event(&self.tx, &self.cancel, ProviderEvent::ToolCall(call)).await? {
                return Ok(());
            }
        }
        if let Some(usage) = self.usage {
            let _ = send_event(&self.tx, &self.cancel, ProviderEvent::Usage(usage)).await?;
        }
        Ok(())
    }
}

fn build_wire_request(request: &CompletionRequest) -> Result<WireResponsesRequest<'_>, AgentError> {
    let mut input = Vec::with_capacity(request.messages.len());
    for msg in &request.messages {
        match msg {
            Message::User { content } => {
                input.push(WireInputItem::Message {
                    role: "user",
                    content: content.as_str(),
                });
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                if !content.is_empty() || tool_calls.is_empty() {
                    input.push(WireInputItem::Message {
                        role: "assistant",
                        content: content.as_str(),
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
                input.push(WireInputItem::FunctionCallOutput {
                    call_id: tool_call_id.as_str(),
                    output: content.as_str(),
                });
            }
        }
    }

    let tools = cached_tool_schemas(request.tools)?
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
enum WireInputItem<'a> {
    Message {
        role: &'static str,
        content: &'a str,
    },
    FunctionCall {
        call_id: &'a str,
        name: &'a str,
        arguments: &'a str,
    },
    FunctionCallOutput {
        call_id: &'a str,
        output: &'a str,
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
mod tests {
    use std::sync::Arc;

    use tokio::sync::Notify;

    use super::*;
    use crate::llm::http_support::test_server::spawn_single_response_server;
    use crate::tools;

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            model: "gpt-4.1".to_string(),
            system_prompt: "stable instructions".to_string(),
            tools: tools::catalog(),
            reasoning_effort: None,
            messages: vec![
                Message::User {
                    content: "inspect".to_string(),
                },
                Message::Assistant {
                    content: String::new(),
                    thinking: None,
                    thinking_signature: None,
                    redacted_thinking: Vec::new(),
                    tool_calls: vec![ToolCallRequest {
                        id: ToolCallId::parse("call_1").expect("id"),
                        name: "read".to_string(),
                        arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
                    }],
                },
                Message::Tool {
                    tool_call_id: ToolCallId::parse("call_1").expect("id"),
                    ok: true,
                    content: "1| [workspace]\n".to_string(),
                },
            ],
        }
    }

    #[tokio::test]
    async fn enforces_store_false_stable_tools_and_streams_multibyte_text() {
        let sse = concat!(
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"reasoning summary\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好Responses\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":2400,\"output_tokens\":120,\"input_tokens_details\":{\"cached_tokens\":1800}}}}\n\n"
        );
        let raw = sse.as_bytes();
        let split = sse.find('你').expect("CJK") + 1;
        let header =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                .to_vec();

        let (endpoint, captured, server) = spawn_single_response_server(
            "/v1/responses",
            vec![header, raw[..split].to_vec(), raw[split..].to_vec()],
            false,
            None,
        )
        .await;

        let provider = OpenAiResponsesProvider::with_timeout(
            endpoint,
            Some(SecretString::new("sk-resp-token").expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build provider");

        let (tx, mut rx) = mpsc::channel(8);
        let mut req = sample_request();
        req.reasoning_effort = Some(oops_proto::ReasoningEffort::Low);
        provider
            .stream_completion(req, tx, CancellationToken::new())
            .await
            .expect("stream responses");

        let mut text = String::new();
        let mut thinking = String::new();
        let mut usage = None;
        while let Some(ev) = rx.recv().await {
            match ev {
                ProviderEvent::TextDelta(delta) => text.push_str(&delta),
                ProviderEvent::ThinkingDelta(delta) => thinking.push_str(&delta),
                ProviderEvent::Usage(u) => usage = Some(u),
                _ => {}
            }
        }
        assert_eq!(thinking, "reasoning summary");
        assert_eq!(text, "你好Responses");
        assert_eq!(
            usage,
            Some(TokenUsage {
                input_tokens: 2400,
                output_tokens: 120,
                cache_read_tokens: 1800,
                cache_write_tokens: 0,
            })
        );

        server.await.expect("server join");
        let raw_req = captured.lock().expect("lock").clone();
        assert!(raw_req.contains("\"store\":false"));
        assert!(raw_req.contains("\"stream\":true"));
        assert!(raw_req.contains("\"reasoning\":{\"effort\":\"low\",\"summary\":\"auto\"}"));
        assert!(raw_req.contains("\"instructions\":\"stable instructions\""));
        assert!(!raw_req.contains("previous_response_id"));
        assert!(raw_req.contains("\"type\":\"function_call\""));
        assert!(raw_req.contains("\"type\":\"function_call_output\""));

        let body = raw_req.split_once("\r\n\r\n").expect("http body").1;
        let parsed: serde_json::Value = serde_json::from_str(body).expect("json body");
        let tools_arr = parsed["tools"].as_array().expect("tools array");
        assert_eq!(tools_arr.len(), 7);
        for tool in tools_arr {
            assert_eq!(tool["strict"], serde_json::Value::Bool(false));
        }

        let read_pos = raw_req.find("\"name\":\"read\"").expect("read");
        let ls_pos = raw_req.find("\"name\":\"ls\"").expect("ls");
        let glob_pos = raw_req.find("\"name\":\"glob\"").expect("glob");
        let grep_pos = raw_req.find("\"name\":\"grep\"").expect("grep");
        let write_pos = raw_req.find("\"name\":\"write\"").expect("write");
        let edit_pos = raw_req.find("\"name\":\"edit\"").expect("edit");
        let bash_pos = raw_req.find("\"name\":\"bash\"").expect("bash");
        assert!(
            read_pos < ls_pos
                && ls_pos < glob_pos
                && glob_pos < grep_pos
                && grep_pos < write_pos
                && write_pos < edit_pos
                && edit_pos < bash_pos
        );
    }

    #[tokio::test]
    async fn decodes_streamed_function_calls_in_output_index_order() {
        let body = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_2\",\"name\":\"bash\",\"arguments\":\"\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"path\\\":\"}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"\\\"README.md\\\"}\"}\n\n",
            "event: response.function_call_arguments.done\n",
            "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":1,\"arguments\":\"{\\\"command\\\":\\\"pwd\\\"}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\"}\n\n"
        )
        .as_bytes()
        .to_vec();

        let (endpoint, _, server) =
            spawn_single_response_server("/v1/responses", vec![body], false, None).await;
        let provider = OpenAiResponsesProvider::with_timeout(
            endpoint,
            None,
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build");

        let (tx, mut rx) = mpsc::channel(8);
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream function calls");

        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_1").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"README.md"}"#.to_string(),
            }))
        );
        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_2").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"command":"pwd"}"#.to_string(),
            }))
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn handles_response_failed_http_error_eof_size_cap_timeout_and_cancel() {
        let failed = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"rate limited\"}}}\n\n"
        )
        .as_bytes()
        .to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/responses", vec![failed], false, None).await;
        let provider =
            OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
                .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("rate limited"));
        srv.await.expect("join");

        let secret = "sk-responses-never-leak";
        let unauth = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"bad key\"}}".to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/responses", vec![unauth], false, None).await;
        let provider = OpenAiResponsesProvider::with_timeout(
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

        let eof = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"half\"}\n\n".to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/responses", vec![eof], false, None).await;
        let provider =
            OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
                .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected EOF"));
        srv.await.expect("join");

        let big = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"12345678901234567890\"}\n\n".to_vec();
        let (ep, _, srv) =
            spawn_single_response_server("/v1/responses", vec![big], false, None).await;
        let provider = OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 32)
            .expect("build");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("maximum size limit"));
        srv.await.expect("join");

        let release_timeout = Arc::new(Notify::new());
        let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".to_vec();
        let (ep, _, srv) = spawn_single_response_server(
            "/v1/responses",
            vec![header.clone()],
            true,
            Some(Arc::clone(&release_timeout)),
        )
        .await;
        let provider =
            OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_millis(80), 64 * 1024)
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
        let first =
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n".to_vec();
        let (ep, _, srv) = spawn_single_response_server(
            "/v1/responses",
            vec![header, first],
            true,
            Some(Arc::clone(&release_cancel)),
        )
        .await;
        let provider =
            OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(10), 64 * 1024)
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

    #[tokio::test]
    async fn redacts_api_key_echoed_in_in_band_sse_errors() {
        let raw_key = "sk-resp-sse-secret-do-not-leak";
        for sse in [
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                 data: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"message\":\"failed for {raw_key}\"}}}}}}\n\n"
            ),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                 data: {{\"type\":\"error\",\"error\":{{\"message\":\"stream error {raw_key}\"}}}}\n\n"
            ),
        ] {
            let (ep, _, srv) =
                spawn_single_response_server("/v1/responses", vec![sse.into_bytes()], false, None)
                    .await;
            let provider = OpenAiResponsesProvider::with_timeout(
                ep,
                Some(SecretString::new(raw_key).expect("secret")),
                Duration::from_secs(5),
                64 * 1024,
            )
            .expect("build");

            let (tx, _rx) = mpsc::channel(4);
            let err = provider
                .stream_completion(sample_request(), tx, CancellationToken::new())
                .await
                .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("[REDACTED]"));
            assert!(!msg.contains(raw_key));
            srv.await.expect("join");
        }
    }
}

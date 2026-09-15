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
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> Result<(), AgentError> {
        let payload = build_wire_request(&request)?;
        let body_bytes = serde_json::to_vec(&payload).map_err(|err| AgentError::Provider {
            message: format!("failed to serialize request payload: {err}"),
        })?;

        let decoder = ChatSseDecoder {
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
                eof_message: "unexpected EOF before stream completion marker",
            },
            &tx,
            &cancel,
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
    usage: Option<TokenUsage>,
}

impl SseDecoder for ChatSseDecoder {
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

        let chunk: WireChunk = serde_json::from_str(data).map_err(|err| AgentError::Provider {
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
            if let Some(reasoning) = choice
                .delta
                .reasoning_content
                .or(choice.delta.reasoning)
                .filter(|r| !r.is_empty())
                && !send_event(
                    &self.tx,
                    &self.cancel,
                    ProviderEvent::ThinkingDelta(reasoning),
                )
                .await?
            {
                return Ok(SseLineOutcome::Done);
            }
            if let Some(content) = choice.delta.content
                && !content.is_empty()
                && !send_event(&self.tx, &self.cancel, ProviderEvent::TextDelta(content)).await?
            {
                return Ok(SseLineOutcome::Done);
            }

            for tc in choice.delta.tool_calls {
                let entry = self.partial_calls.entry(tc.index).or_default();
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

fn build_wire_request(request: &CompletionRequest) -> Result<WireChatRequest<'_>, AgentError> {
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if !request.system_prompt.is_empty() {
        messages.push(WireMessage {
            role: "system",
            content: Some(&request.system_prompt),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    for msg in &request.messages {
        match msg {
            Message::User { content } => messages.push(WireMessage {
                role: "user",
                content: Some(content),
                tool_calls: Vec::new(),
                tool_call_id: None,
            }),
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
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
                    Some(content.as_str())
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
            } => messages.push(WireMessage {
                role: "tool",
                content: Some(content),
                tool_calls: Vec::new(),
                tool_call_id: Some(tool_call_id.as_str()),
            }),
        }
    }

    let tools = cached_tool_schemas(request.tools)?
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
struct WireMessage<'a> {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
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
}

#[derive(Default, Deserialize)]
struct WireDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tool_calls: Vec<WireToolCallDelta>,
}

#[derive(Deserialize)]
struct WireToolCallDelta {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    index: usize,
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
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::sync::Notify;

    use super::*;
    use crate::llm::http_support::test_server;
    use crate::tools;

    fn sample_request() -> CompletionRequest {
        CompletionRequest {
            model: "test-model".to_string(),
            system_prompt: "system prefix".to_string(),
            tools: tools::catalog(),
            reasoning_effort: None,
            messages: vec![Message::User {
                content: "hello".to_string(),
            }],
        }
    }

    async fn spawn_single_response_server(
        chunks: Vec<Vec<u8>>,
        stall_after_chunks: bool,
        hold_open: Option<Arc<Notify>>,
    ) -> (String, Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
        test_server::spawn_single_response_server(
            "/v1/chat/completions",
            chunks,
            stall_after_chunks,
            hold_open,
        )
        .await
    }

    #[tokio::test]
    async fn streams_fragmented_multibyte_utf8_sse_and_sends_stable_prefix_and_tools() {
        let sse_event = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think...\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好Oops\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":45,\"prompt_tokens_details\":{\"cached_tokens\":900}}}\n\n",
            "data: [DONE]\n\n"
        );
        let raw_bytes = sse_event.as_bytes();
        let split_point = sse_event.find('你').expect("find CJK") + 1;
        let header =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                .to_vec();
        let part1 = raw_bytes[..split_point].to_vec();
        let part2 = raw_bytes[split_point..].to_vec();

        let (endpoint, captured, server) =
            spawn_single_response_server(vec![header, part1, part2], false, None).await;

        let provider = OpenAiChatProvider::with_timeout(
            endpoint,
            Some(SecretString::new("sk-test-token").expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build provider");

        let (tx, mut rx) = mpsc::channel(16);
        let mut req = sample_request();
        req.reasoning_effort = Some(oops_proto::ReasoningEffort::High);
        provider
            .stream_completion(req, tx, CancellationToken::new())
            .await
            .expect("stream should succeed");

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
        assert_eq!(thinking, "think...");
        assert_eq!(text, "你好Oops");
        assert_eq!(
            usage,
            Some(TokenUsage {
                input_tokens: 1200,
                output_tokens: 45,
                cache_read_tokens: 900,
                cache_write_tokens: 0,
            })
        );

        server.await.expect("server join");
        let raw_req = captured.lock().expect("lock").clone();
        assert!(
            raw_req.contains("authorization: Bearer sk-test-token")
                || raw_req.contains("Authorization: Bearer sk-test-token")
        );
        assert!(raw_req.contains("\"stream\":true"));
        assert!(raw_req.contains("\"include_usage\":true"));
        assert!(raw_req.contains("\"reasoning_effort\":\"high\""));
        assert!(raw_req.contains("\"role\":\"system\",\"content\":\"system prefix\""));

        let read_pos = raw_req.find("\"name\":\"read\"").expect("read tool");
        let ls_pos = raw_req.find("\"name\":\"ls\"").expect("ls tool");
        let glob_pos = raw_req.find("\"name\":\"glob\"").expect("glob tool");
        let grep_pos = raw_req.find("\"name\":\"grep\"").expect("grep tool");
        let write_pos = raw_req.find("\"name\":\"write\"").expect("write tool");
        let edit_pos = raw_req.find("\"name\":\"edit\"").expect("edit tool");
        let bash_pos = raw_req.find("\"name\":\"bash\"").expect("bash tool");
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
    async fn reassembles_fragmented_streamed_tool_calls_in_index_order() {
        let body = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Cargo.toml\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec();

        let (endpoint, _, server) = spawn_single_response_server(vec![body], false, None).await;
        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build provider");

        let (tx, mut rx) = mpsc::channel(8);
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream tool call");

        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_a").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
            }))
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn handles_explicit_null_fields_omitted_index_and_repeated_tool_metadata() {
        let body = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\",\"tool_calls\":null}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_rep\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_rep\",\"function\":{\"name\":\"read\",\"arguments\":\"\\\"README.md\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":null,\"usage\":{\"total_tokens\":12}}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec();

        let (endpoint, _, server) = spawn_single_response_server(vec![body], false, None).await;
        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build provider");

        let (tx, mut rx) = mpsc::channel(8);
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream with null fields and repeated metadata");

        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::TextDelta("hi".to_string()))
        );
        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_rep").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"README.md"}"#.to_string(),
            }))
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn rejects_http_error_without_leaking_api_key() {
        let raw_key = "sk-never-leak-this-secret-key";
        let resp = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"invalid auth\"}}".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider = OpenAiChatProvider::with_timeout(
            endpoint,
            Some(SecretString::new(raw_key).expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build provider");

        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("401"));
        assert!(msg.contains("invalid auth"));
        assert!(!msg.contains(raw_key));
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn fails_on_malformed_sse_json_payload() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {bad-json\n\n".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build provider");

        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("malformed SSE JSON"));
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn fails_on_unexpected_eof_before_done_marker() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"cut\"}}]}\n\n".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
                .expect("build provider");

        let (tx, mut rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unexpected EOF"));
        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::TextDelta("cut".to_string()))
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn enforces_max_response_bytes_limit() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"12345678901234567890\"}}]}\n\ndata: [DONE]\n\n".to_vec();
        let (endpoint, _, server) = spawn_single_response_server(vec![resp], false, None).await;

        let provider = OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 32)
            .expect("build provider");

        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("maximum size limit"));
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn enforces_timeout_and_mid_stream_cancellation() {
        let release_timeout = Arc::new(Notify::new());
        let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".to_vec();
        let (endpoint, _, server_timeout) = spawn_single_response_server(
            vec![header.clone()],
            true,
            Some(Arc::clone(&release_timeout)),
        )
        .await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_millis(80), 64 * 1024)
                .expect("build provider");
        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        release_timeout.notify_one();
        server_timeout.await.expect("server join");

        let release_cancel = Arc::new(Notify::new());
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_vec();
        let (endpoint, _, server_cancel) = spawn_single_response_server(
            vec![header, first],
            true,
            Some(Arc::clone(&release_cancel)),
        )
        .await;

        let provider =
            OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(10), 64 * 1024)
                .expect("build provider");
        let (tx, mut rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let stream_task = tokio::spawn(async move {
            provider
                .stream_completion(sample_request(), tx, cancel_clone)
                .await
        });

        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::TextDelta("hi".to_string()))
        );
        cancel.cancel();

        let err = stream_task.await.expect("join").unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        release_cancel.notify_one();
        server_cancel.await.expect("server join");
    }

    #[tokio::test]
    async fn redacts_api_key_echoed_in_in_band_sse_error() {
        let raw_key = "sk-chat-sse-secret-do-not-leak";
        let sse = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
             data: {{\"error\":{{\"message\":\"rejected token {raw_key}\"}}}}\n\n"
        )
        .into_bytes();

        let (endpoint, _, server) = spawn_single_response_server(vec![sse], false, None).await;
        let provider = OpenAiChatProvider::with_timeout(
            endpoint,
            Some(SecretString::new(raw_key).expect("secret")),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("build provider");

        let (tx, _rx) = mpsc::channel(4);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("[REDACTED]"));
        assert!(!msg.contains(raw_key));
        server.await.expect("server join");
    }
}

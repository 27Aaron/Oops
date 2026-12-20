use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use oops_proto::{Config, SecretString, ToolCallId};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::llm::http_support::{build_http_client, read_sanitized_error_body};
use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};

/// OpenAI Responses API streaming provider (`store = false` by default).
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<SecretString>,
    timeout: Duration,
    max_response_bytes: usize,
}

impl OpenAiResponsesProvider {
    /// Creates a provider configured from validated [`Config`].
    pub fn new(config: &Config) -> Result<Self, AgentError> {
        Self::with_timeout(
            format!("{}/responses", config.base_url),
            config.api_key.clone(),
            Duration::from_secs(config.timeout_secs),
            config.max_response_bytes,
        )
    }

    fn with_timeout(
        endpoint: String,
        api_key: Option<SecretString>,
        timeout: Duration,
        max_response_bytes: usize,
    ) -> Result<Self, AgentError> {
        let client = build_http_client(timeout)?;
        Ok(Self {
            client,
            endpoint,
            api_key,
            timeout,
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
        let mut req = self.client.post(&self.endpoint).json(&payload);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key.expose());
        }

        let response = tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "request cancelled".to_string(),
                });
            }
            res = req.send() => {
                res.map_err(|err| AgentError::Provider {
                    message: format!("HTTP request failed: {err}"),
                })?
            }
        };

        let status = response.status();
        if !status.is_success() {
            let detail = read_sanitized_error_body(response, status).await;
            return Err(AgentError::Provider { message: detail });
        }

        let mut stream = response.bytes_stream();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut partial_calls: BTreeMap<usize, PartialFunctionCall> = BTreeMap::new();

        loop {
            let next_chunk = tokio::select! {
                () = cancel.cancelled() => {
                    return Err(AgentError::Provider {
                        message: "stream cancelled".to_string(),
                    });
                }
                chunk = stream.next() => chunk,
            };

            let Some(chunk_res) = next_chunk else {
                if !line_buf.is_empty() {
                    let line = std::mem::take(&mut line_buf);
                    if handle_sse_line(&line, &tx, &cancel, &mut partial_calls).await?
                        == StreamAction::Done
                    {
                        flush_tool_calls(partial_calls, &tx, &cancel).await?;
                        return Ok(());
                    }
                }
                return Err(AgentError::Provider {
                    message: "unexpected EOF before response completion".to_string(),
                });
            };

            let chunk = chunk_res.map_err(|err| AgentError::Provider {
                message: format!("stream read failed: {err}"),
            })?;

            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > self.max_response_bytes {
                return Err(AgentError::Provider {
                    message: format!(
                        "response exceeded maximum size limit ({} bytes)",
                        self.max_response_bytes
                    ),
                });
            }

            line_buf.extend_from_slice(&chunk);

            while let Some(newline_pos) = line_buf.iter().position(|&b| b == b'\n') {
                let mut raw_line: Vec<u8> = line_buf.drain(..=newline_pos).collect();
                raw_line.pop();
                if raw_line.last() == Some(&b'\r') {
                    raw_line.pop();
                }

                if handle_sse_line(&raw_line, &tx, &cancel, &mut partial_calls).await?
                    == StreamAction::Done
                {
                    flush_tool_calls(partial_calls, &tx, &cancel).await?;
                    return Ok(());
                }
            }
        }
    }
}

impl Provider for OpenAiResponsesProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let timeout = self.timeout;
        Box::pin(async move {
            match tokio::time::timeout(timeout, self.run_stream(request, tx, cancel)).await {
                Ok(result) => result,
                Err(_) => Err(AgentError::Provider {
                    message: format!("request timed out after {}ms", timeout.as_millis()),
                }),
            }
        })
    }
}

#[derive(Default)]
struct PartialFunctionCall {
    call_id: String,
    name: String,
    arguments_json: String,
}

#[derive(Debug, PartialEq, Eq)]
enum StreamAction {
    Continue,
    Done,
}

async fn flush_tool_calls(
    partial_calls: BTreeMap<usize, PartialFunctionCall>,
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
) -> Result<(), AgentError> {
    for (_, partial) in partial_calls {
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
        tokio::select! {
            () = cancel.cancelled() => {
                return Err(AgentError::Provider {
                    message: "stream cancelled".to_string(),
                });
            }
            res = tx.send(ProviderEvent::ToolCall(call)) => {
                if res.is_err() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

async fn handle_sse_line(
    raw_line: &[u8],
    tx: &mpsc::Sender<ProviderEvent>,
    cancel: &CancellationToken,
    partial_calls: &mut BTreeMap<usize, PartialFunctionCall>,
) -> Result<StreamAction, AgentError> {
    if raw_line.is_empty() || raw_line[0] == b':' {
        return Ok(StreamAction::Continue);
    }

    let line = std::str::from_utf8(raw_line).map_err(|_| AgentError::Provider {
        message: "received invalid UTF-8 in SSE stream".to_string(),
    })?;

    let Some(rest) = line.strip_prefix("data:") else {
        return Ok(StreamAction::Continue);
    };
    let data = rest.strip_prefix(' ').unwrap_or(rest).trim_end();

    if data == "[DONE]" {
        return Ok(StreamAction::Done);
    }

    let event: WireStreamEvent =
        serde_json::from_str(data).map_err(|err| AgentError::Provider {
            message: format!("malformed SSE JSON payload: {err}"),
        })?;

    match event.kind.as_str() {
        "response.output_text.delta" => {
            if let Some(delta) = event.delta
                && !delta.is_empty()
            {
                tokio::select! {
                    () = cancel.cancelled() => {
                        return Err(AgentError::Provider {
                            message: "stream cancelled".to_string(),
                        });
                    }
                    res = tx.send(ProviderEvent::TextDelta(delta)) => {
                        if res.is_err() {
                            return Ok(StreamAction::Done);
                        }
                    }
                }
            }
        }
        "response.output_item.added" | "response.output_item.done" => {
            if let Some(item) = event.item
                && item.kind == "function_call"
            {
                let idx = event.output_index.unwrap_or(partial_calls.len());
                let entry = partial_calls.entry(idx).or_default();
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
                partial_calls
                    .entry(idx)
                    .or_default()
                    .arguments_json
                    .push_str(&delta);
            }
        }
        "response.function_call_arguments.done" => {
            if let (Some(idx), Some(arguments)) = (event.output_index, event.arguments) {
                partial_calls.entry(idx).or_default().arguments_json = arguments;
            }
        }
        "response.completed" => return Ok(StreamAction::Done),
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

    Ok(StreamAction::Continue)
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
            } => {
                input.push(WireInputItem::FunctionCallOutput {
                    call_id: tool_call_id.as_str(),
                    output: content.as_str(),
                });
            }
        }
    }

    let mut tools = Vec::with_capacity(request.tools.len());
    for def in request.tools {
        let parameters: serde_json::Value =
            serde_json::from_str(def.parameters_schema).map_err(|err| AgentError::Provider {
                message: format!("invalid static schema for tool `{}`: {err}", def.name),
            })?;
        tools.push(WireTool {
            kind: "function",
            name: def.name,
            description: def.description,
            parameters,
        });
    }

    let instructions = if request.system_prompt.is_empty() {
        None
    } else {
        Some(request.system_prompt.as_str())
    };

    Ok(WireResponsesRequest {
        model: &request.model,
        stream: true,
        store: false,
        instructions,
        tools,
        input,
    })
}

#[derive(Serialize)]
struct WireResponsesRequest<'a> {
    model: &'a str,
    stream: bool,
    store: bool,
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
    parameters: serde_json::Value,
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
    error: Option<WireErrorDetail>,
    incomplete_details: Option<WireIncompleteDetails>,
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
            messages: vec![
                Message::User {
                    content: "inspect".to_string(),
                },
                Message::Assistant {
                    content: String::new(),
                    tool_calls: vec![ToolCallRequest {
                        id: ToolCallId::parse("call_1").expect("id"),
                        name: "read".to_string(),
                        arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
                    }],
                },
                Message::Tool {
                    tool_call_id: ToolCallId::parse("call_1").expect("id"),
                    content: "1| [workspace]\n".to_string(),
                },
            ],
        }
    }

    #[tokio::test]
    async fn enforces_store_false_stable_tools_and_streams_multibyte_text() {
        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好Responses\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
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
        provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .expect("stream responses");

        let mut text = String::new();
        while let Some(ProviderEvent::TextDelta(delta)) = rx.recv().await {
            text.push_str(&delta);
        }
        assert_eq!(text, "你好Responses");

        server.await.expect("server join");
        let raw_req = captured.lock().expect("lock").clone();
        assert!(raw_req.contains("\"store\":false"));
        assert!(raw_req.contains("\"stream\":true"));
        assert!(raw_req.contains("\"instructions\":\"stable instructions\""));
        assert!(!raw_req.contains("previous_response_id"));
        assert!(raw_req.contains("\"type\":\"function_call\""));
        assert!(raw_req.contains("\"type\":\"function_call_output\""));

        let read_pos = raw_req.find("\"name\":\"read\"").expect("read");
        let write_pos = raw_req.find("\"name\":\"write\"").expect("write");
        let edit_pos = raw_req.find("\"name\":\"edit\"").expect("edit");
        let bash_pos = raw_req.find("\"name\":\"bash\"").expect("bash");
        assert!(read_pos < write_pos && write_pos < edit_pos && edit_pos < bash_pos);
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
        // 1. response.failed event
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

        // 2. HTTP 401 never leaks API key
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

        // 3. Unexpected EOF before response.completed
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

        // 4. Max response bytes cap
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

        // 5. Timeout and mid-stream cancel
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
}

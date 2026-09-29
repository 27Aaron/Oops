use std::sync::{Arc, Mutex};
use std::time::Duration;

use oops_proto::{SecretString, ToolCallId};
use tokio::sync::Notify;

use super::*;
use crate::llm::ToolCallRequest;
use crate::llm::http_support::test_server;
use crate::tools;

fn sample_request() -> CompletionRequest {
    CompletionRequest {
        model: "test-model".to_string(),
        system_prompt: "system prefix".to_string(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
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
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();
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
    let (endpoint, _, server_cancel) =
        spawn_single_response_server(vec![header, first], true, Some(Arc::clone(&release_cancel)))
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

#[tokio::test]
async fn errors_on_length_content_filter_and_delta_refusal_without_emitting_partial_calls() {
    let length_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_cut\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":50}}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) = spawn_single_response_server(vec![length_sse], false, None).await;
    let provider =
        OpenAiChatProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024).expect("p");
    let (tx, mut rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("finish_reason=length"));
    let mut saw_tool_call = false;
    let mut saw_usage = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            ProviderEvent::ToolCall(_) => saw_tool_call = true,
            ProviderEvent::Usage(u) => saw_usage = Some(u),
            _ => {}
        }
    }
    assert!(!saw_tool_call);
    assert_eq!(
        saw_usage,
        Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })
    );
    srv.await.expect("join");

    let filter_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) = spawn_single_response_server(vec![filter_sse], false, None).await;
    let provider =
        OpenAiChatProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024).expect("p");
    let (tx, _rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("finish_reason=content_filter"));
    srv.await.expect("join");

    let refusal_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"content\":null,\"refusal\":\"I cannot \"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"refusal\":\"assist with that.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) = spawn_single_response_server(vec![refusal_sse], false, None).await;
    let provider =
        OpenAiChatProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024).expect("p");
    let (tx, mut rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("model refused request"));
    assert!(msg.contains("I cannot assist with that."));
    assert!(rx.recv().await.is_none());
    srv.await.expect("join");
}

#[tokio::test]
async fn separates_multiple_tool_calls_when_index_is_omitted_or_null() {
    let body = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":null,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_2\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"path\\\":\\\"src\\\"}\"}},{\"id\":\"call_3\",\"function\":{\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}}]}}]}\n\n",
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
        .expect("stream multiple unindexed tool calls");

    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_1").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"a.rs"}"#.to_string(),
        }))
    );
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_2").expect("id"),
            name: "ls".to_string(),
            arguments_json: r#"{"path":"src"}"#.to_string(),
        }))
    );
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_3").expect("id"),
            name: "glob".to_string(),
            arguments_json: r#"{"pattern":"*.rs"}"#.to_string(),
        }))
    );
    server.await.expect("server join");
}

#[tokio::test]
async fn falls_back_to_reasoning_when_reasoning_content_is_empty() {
    let body = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"\",\"reasoning\":\"fallback thought\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();

    let (endpoint, _, server) = spawn_single_response_server(vec![body], false, None).await;
    let provider =
        OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
            .expect("build provider");

    let (tx, mut rx) = mpsc::channel(4);
    provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .expect("stream reasoning fallback");

    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::ThinkingDelta("fallback thought".to_string()))
    );
    server.await.expect("server join");
}

#[tokio::test]
async fn closed_event_channel_mid_stream_returns_cancelled_and_skips_finish() {
    let body = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"dropped\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();

    let (endpoint, _, server) = spawn_single_response_server(vec![body], false, None).await;
    let provider =
        OpenAiChatProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
            .expect("build provider");

    let (tx, rx) = mpsc::channel(4);
    drop(rx);

    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("cancelled"),
        "expected cancellation error, got: {err}"
    );
    server.await.expect("server join");
}

#[tokio::test]
async fn downgrades_gracefully_when_model_rejects_reasoning_effort_with_http_400() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let captured_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_clone = std::sync::Arc::clone(&captured_bodies);

    let server = tokio::spawn(async move {
        for attempt in 0..2 {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_length = 0usize;
            let mut header_end = None;
            while let Ok(n) = socket.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && req_buf.len() >= end + content_length
                {
                    break;
                }
            }
            captured_clone
                .lock()
                .expect("lock")
                .push(String::from_utf8_lossy(&req_buf).into_owned());

            let resp = if attempt == 0 {
                concat!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                    "{\"error\":{\"message\":\"Unsupported parameter: reasoning_effort is not supported for this model\"}}"
                )
            } else {
                concat!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"downgraded ok\"}}]}\n\n",
                    "data: [DONE]\n\n"
                )
            };
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.flush().await;
        }
    });

    let provider = OpenAiChatProvider::with_timeout(
        format!("http://{addr}/v1/chat/completions"),
        None,
        Duration::from_secs(5),
        64 * 1024,
    )
    .expect("build provider");

    let mut req = sample_request();
    req.reasoning_effort = Some(oops_proto::ReasoningEffort::High);

    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream_completion(req, tx, CancellationToken::new())
        .await
        .expect("should downgrade and succeed on second attempt");

    let mut text = String::new();
    while let Some(ev) = rx.recv().await {
        if let ProviderEvent::TextDelta(delta) = ev {
            text.push_str(&delta);
        }
    }
    server.await.expect("server join");

    assert_eq!(text, "downgraded ok");
    let bodies = captured_bodies.lock().expect("lock");
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].contains("\"reasoning_effort\":\"high\""));
    assert!(!bodies[1].contains("reasoning_effort"));
}

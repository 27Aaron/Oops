use std::sync::Arc;
use std::time::Duration;

use oops_proto::{SecretString, ToolCallId};
use tokio::sync::Notify;

use super::*;
use crate::llm::ToolCallRequest;
use crate::llm::http_support::test_server::spawn_single_response_server;
use crate::tools;

fn sample_request() -> CompletionRequest {
    CompletionRequest {
        model: "gpt-4.1".to_string(),
        system_prompt: "stable instructions".to_string(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: None,
        messages: vec![
            Message::User {
                content: "inspect".to_string(),
            },
            Message::Assistant {
                content: String::new(),
                thinking_blocks: Vec::new(),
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
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();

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
    assert_eq!(tools_arr.len(), 11);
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
    let todo_pos = raw_req.find("\"name\":\"todo_write\"").expect("todo_write");
    let fetch_pos = raw_req.find("\"name\":\"web_fetch\"").expect("web_fetch");
    let search_pos = raw_req.find("\"name\":\"web_search\"").expect("web_search");
    let subagent_pos = raw_req.find("\"name\":\"subagent\"").expect("subagent");
    assert!(
        read_pos < ls_pos
            && ls_pos < glob_pos
            && glob_pos < grep_pos
            && grep_pos < write_pos
            && write_pos < edit_pos
            && edit_pos < bash_pos
            && bash_pos < todo_pos
            && todo_pos < fetch_pos
            && fetch_pos < search_pos
            && search_pos < subagent_pos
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
    let provider =
        OpenAiResponsesProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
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
    let (ep, _, srv) = spawn_single_response_server("/v1/responses", vec![eof], false, None).await;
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
    let (ep, _, srv) = spawn_single_response_server("/v1/responses", vec![big], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 32).expect("build");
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
    let first = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n".to_vec();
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

#[tokio::test]
async fn returns_provider_error_on_refusal_delta_and_done() {
    let sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.refusal.delta\n",
        "data: {\"type\":\"response.refusal.delta\",\"delta\":\"Cannot fulfill \"}\n\n",
        "event: response.refusal.delta\n",
        "data: {\"type\":\"response.refusal.delta\",\"delta\":\"that request.\"}\n\n",
        "event: response.refusal.done\n",
        "data: {\"type\":\"response.refusal.done\",\"refusal\":\"Cannot fulfill that request.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (ep, _, srv) = spawn_single_response_server("/v1/responses", vec![sse], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
    let (tx, mut rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("model refused request"));
    assert!(msg.contains("Cannot fulfill that request."));
    assert!(rx.recv().await.is_none());
    srv.await.expect("join");

    let delta_only_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.refusal.delta\n",
        "data: {\"type\":\"response.refusal.delta\",\"delta\":\"Policy blocked\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) =
        spawn_single_response_server("/v1/responses", vec![delta_only_sse], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
    let (tx, _rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Policy blocked"));
    srv.await.expect("join");
}

#[tokio::test]
async fn emits_usage_before_incomplete_and_refusal_errors() {
    let incomplete_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":500,\"output_tokens\":1024,\"input_tokens_details\":{\"cached_tokens\":300}}}}\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) =
        spawn_single_response_server("/v1/responses", vec![incomplete_sse], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
    let (tx, mut rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("max_output_tokens"));
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::Usage(TokenUsage {
            input_tokens: 500,
            output_tokens: 1024,
            cache_read_tokens: 300,
            cache_write_tokens: 0,
        }))
    );
    srv.await.expect("join");

    let refusal_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.refusal.done\n",
        "data: {\"type\":\"response.refusal.done\",\"refusal\":\"Not allowed\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":120,\"output_tokens\":15,\"input_tokens_details\":{\"cached_tokens\":60}}}}\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) =
        spawn_single_response_server("/v1/responses", vec![refusal_sse], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
    let (tx, mut rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Not allowed"));
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::Usage(TokenUsage {
            input_tokens: 120,
            output_tokens: 15,
            cache_read_tokens: 60,
            cache_write_tokens: 0,
        }))
    );
    srv.await.expect("join");
}

#[tokio::test]
async fn closed_event_channel_mid_stream_returns_cancelled_and_skips_finish() {
    let sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"dropped\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (ep, _, srv) = spawn_single_response_server("/v1/responses", vec![sse], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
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
    srv.await.expect("join");
}

#[tokio::test]
async fn errors_on_response_incomplete_with_and_without_reason_without_partial_calls() {
    let with_reason = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_cut\",\"name\":\"write\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"path\\\":\"}\n\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"content_filter\"}}}\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) =
        spawn_single_response_server("/v1/responses", vec![with_reason], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
    let (tx, mut rx) = mpsc::channel(8);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("response incomplete: content_filter")
    );
    assert!(rx.recv().await.is_none());
    srv.await.expect("join");

    let missing_details = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":null}}\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) =
        spawn_single_response_server("/v1/responses", vec![missing_details], false, None).await;
    let provider =
        OpenAiResponsesProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
    let (tx, _rx) = mpsc::channel(4);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("response incomplete: unknown reason")
    );
    srv.await.expect("join");
}

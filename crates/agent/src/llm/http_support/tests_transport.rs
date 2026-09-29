use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oops_proto::{ReasoningEffort, SecretString};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::*;

struct DoneOnDataDecoder {
    tx: mpsc::Sender<ProviderEvent>,
}

impl SseDecoder for DoneOnDataDecoder {
    async fn on_event(&mut self, event: SseEvent<'_>) -> Result<SseLineOutcome, AgentError> {
        if event.data == "[DONE]" {
            return Ok(SseLineOutcome::Done);
        }
        let _ = self
            .tx
            .send(ProviderEvent::TextDelta(event.data.to_string()))
            .await;
        Ok(SseLineOutcome::Continue)
    }

    async fn finish(self) -> Result<(), AgentError> {
        Ok(())
    }
}

struct NoopDecoder;
impl SseDecoder for NoopDecoder {
    async fn on_event(&mut self, _event: SseEvent<'_>) -> Result<SseLineOutcome, AgentError> {
        Ok(SseLineOutcome::Continue)
    }

    async fn finish(self) -> Result<(), AgentError> {
        Ok(())
    }
}

async fn spawn_sequence_server(
    responses: Vec<Vec<u8>>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let task = tokio::spawn(async move {
        for resp in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(&resp).await;
            let _ = socket.flush().await;
            let _ = socket.shutdown().await;
        }
    });

    (format!("http://{addr}/v1/test"), hits, task)
}

fn transport_request(model: &str, message: &str) -> CompletionRequest {
    CompletionRequest {
        model: model.to_string(),
        system_prompt: "stable".to_string(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: None,
        messages: vec![crate::llm::Message::User {
            content: message.to_string(),
        }],
    }
}

#[tokio::test]
async fn sse_transport_applies_auth_blocks_redirects_and_downgrades_reasoning_on_400() {
    // 1. AuthMode::Bearer and AuthMode::AnthropicKey emit expected headers.
    let ok_sse = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: hi\n\ndata: [DONE]\n\n".to_vec();
    let (url, captured, srv) =
        test_server::spawn_single_response_server("/v1/chat", vec![ok_sse.clone()], false, None)
            .await;
    let bearer_transport = SseTransport::with_options(
        url,
        Some(SecretString::new("sk-bearer-check").expect("secret")),
        AuthMode::Bearer,
        Duration::from_secs(5),
        0,
        64 * 1024,
        "eof",
    )
    .expect("transport");
    let (tx, mut rx) = mpsc::channel(8);
    bearer_transport
        .stream_completion(
            transport_request("gpt-4.1", "hello"),
            &tx,
            &CancellationToken::new(),
            |_| Ok(b"{}".to_vec()),
            || DoneOnDataDecoder { tx: tx.clone() },
        )
        .await
        .expect("bearer stream");
    srv.await.expect("join");
    assert_eq!(rx.recv().await, Some(ProviderEvent::TextDelta("hi".into())));
    assert!(
        captured
            .lock()
            .expect("lock")
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-bearer-check")
    );

    let (url, captured, srv) =
        test_server::spawn_single_response_server("/v1/messages", vec![ok_sse], false, None).await;
    let ant_transport = SseTransport::with_options(
        url,
        Some(SecretString::new("sk-ant-check").expect("secret")),
        AuthMode::AnthropicKey {
            api_version: "2023-06-01",
        },
        Duration::from_secs(5),
        0,
        64 * 1024,
        "eof",
    )
    .expect("transport");
    let (tx, _rx) = mpsc::channel(8);
    ant_transport
        .stream_completion(
            transport_request("claude-sonnet-4", "hello"),
            &tx,
            &CancellationToken::new(),
            |_| Ok(b"{}".to_vec()),
            || DoneOnDataDecoder { tx: tx.clone() },
        )
        .await
        .expect("anthropic stream");
    srv.await.expect("join");
    let ant_req = captured.lock().expect("lock").to_ascii_lowercase();
    assert!(ant_req.contains("x-api-key: sk-ant-check"));
    assert!(ant_req.contains("anthropic-version: 2023-06-01"));

    // 2. Redirects are never followed and never leak credentials.
    let target_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let target_addr = target_listener.local_addr().expect("addr");
    let target_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&target_hits);
    let stop_target = Arc::new(Notify::new());
    let stop_clone = Arc::clone(&stop_target);
    let target_srv = tokio::spawn(async move {
        tokio::select! {
            () = stop_clone.notified() => {}
            accepted = target_listener.accept() => {
                if accepted.is_ok() {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    });
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    let (url, _, srv) =
        test_server::spawn_single_response_server("/v1/messages", vec![redirect], false, None)
            .await;
    let raw_key = "sk-redirect-secret";
    let transport = SseTransport::with_options(
        url,
        Some(SecretString::new(raw_key).expect("secret")),
        AuthMode::Bearer,
        Duration::from_secs(5),
        0,
        64 * 1024,
        "eof",
    )
    .expect("transport");
    let (tx, _rx) = mpsc::channel(4);
    let err = transport
        .stream_completion(
            transport_request("gpt-4.1", "hi"),
            &tx,
            &CancellationToken::new(),
            |_| Ok(b"{}".to_vec()),
            || NoopDecoder,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("302") && !err.to_string().contains(raw_key));
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    stop_target.notify_one();
    target_srv.await.expect("join target");
    srv.await.expect("join redirect");

    // 3. HTTP-400 unsupported reasoning triggers a single downgrade retry without reasoning_effort.
    let r400 = b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"Unsupported parameter: reasoning_effort is not supported\"}}".to_vec();
    let r200 = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: downgraded\n\ndata: [DONE]\n\n".to_vec();
    let (url, hits, srv) = spawn_sequence_server(vec![r400, r200]).await;
    let transport = SseTransport::with_options(
        url,
        None,
        AuthMode::Bearer,
        Duration::from_secs(5),
        0,
        64 * 1024,
        "eof",
    )
    .expect("transport");
    let mut req = transport_request("gpt-4.1", "hi");
    req.reasoning_effort = Some(ReasoningEffort::High);
    let seen_efforts = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_efforts);
    let (tx, mut rx) = mpsc::channel(8);
    transport
        .stream_completion(
            req,
            &tx,
            &CancellationToken::new(),
            move |r| {
                seen_clone.lock().expect("lock").push(r.reasoning_effort);
                Ok(b"{}".to_vec())
            },
            || DoneOnDataDecoder { tx: tx.clone() },
        )
        .await
        .expect("downgrade retry should succeed");
    srv.await.expect("join");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        *seen_efforts.lock().expect("lock"),
        vec![Some(ReasoningEffort::High), None]
    );
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::TextDelta("downgraded".into()))
    );
}

#[tokio::test]
async fn sse_transport_enforces_vision_preflight_byte_cap_timeout_cancel_and_closed_channel() {
    // 1. Vision preflight fails before making any network call.
    let img_block = crate::media::format_image_block("shot.png", "image/png", b"\x89PNG\r\n\x1a\n");
    let mut img_req = transport_request("deepseek-chat", &format!("check {img_block}"));
    img_req.tools = &[];
    let err = validate_vision_support(&img_req).unwrap_err();
    assert!(err.to_string().contains("does not support vision"));

    // 2. Response byte limit enforced.
    let big = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: 1234567890123456789012345678901234567890\n\ndata: [DONE]\n\n".to_vec();
    let (url, _, srv) =
        test_server::spawn_single_response_server("/v1/sse", vec![big], false, None).await;
    let transport = SseTransport::with_options(
        url,
        None,
        AuthMode::Bearer,
        Duration::from_secs(5),
        0,
        32,
        "eof",
    )
    .expect("transport");
    let (tx, _rx) = mpsc::channel(4);
    let err = transport
        .stream_completion(
            transport_request("gpt-4.1", "hi"),
            &tx,
            &CancellationToken::new(),
            |_| Ok(b"{}".to_vec()),
            || NoopDecoder,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("maximum size limit"));
    srv.await.expect("join");

    // 3. Stream idle timeout enforced.
    let release_timeout = Arc::new(Notify::new());
    let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n".to_vec();
    let (url, _, srv) = test_server::spawn_single_response_server(
        "/v1/sse",
        vec![header.clone()],
        true,
        Some(Arc::clone(&release_timeout)),
    )
    .await;
    let transport = SseTransport::with_options(
        url,
        None,
        AuthMode::Bearer,
        Duration::from_millis(80),
        0,
        64 * 1024,
        "eof",
    )
    .expect("transport");
    let (tx, _rx) = mpsc::channel(4);
    let err = transport
        .stream_completion(
            transport_request("gpt-4.1", "hi"),
            &tx,
            &CancellationToken::new(),
            |_| Ok(b"{}".to_vec()),
            || NoopDecoder,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"));
    release_timeout.notify_one();
    srv.await.expect("join");

    // 4. Mid-stream cancellation and closed event channel return cancelled.
    let release_cancel = Arc::new(Notify::new());
    let first = b"data: hi\n\n".to_vec();
    let (url, _, srv) = test_server::spawn_single_response_server(
        "/v1/sse",
        vec![header, first],
        true,
        Some(Arc::clone(&release_cancel)),
    )
    .await;
    let transport = SseTransport::with_options(
        url,
        None,
        AuthMode::Bearer,
        Duration::from_secs(10),
        0,
        64 * 1024,
        "eof",
    )
    .expect("transport");
    let (tx, mut rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let task = tokio::spawn(async move {
        transport
            .stream_completion(
                transport_request("gpt-4.1", "hi"),
                &tx,
                &cancel_clone,
                |_| Ok(b"{}".to_vec()),
                || DoneOnDataDecoder { tx: tx.clone() },
            )
            .await
    });
    assert_eq!(rx.recv().await, Some(ProviderEvent::TextDelta("hi".into())));
    cancel.cancel();
    let err = task.await.expect("join").unwrap_err();
    assert!(err.to_string().contains("cancelled"));
    release_cancel.notify_one();
    srv.await.expect("join");

    let (closed_tx, closed_rx) = mpsc::channel(1);
    drop(closed_rx);
    let err = send_event(
        &closed_tx,
        &CancellationToken::new(),
        ProviderEvent::TextDelta("dropped".into()),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("cancelled"));
}

#[tokio::test]
async fn resolve_request_tools_and_emit_tool_call_enforce_order_and_validation() {
    let mut req = transport_request("gpt-4.1", "hi");
    req.extra_tools = vec![
        crate::tools::DynamicToolDefinition {
            name: "mcp__srv__ok".to_string(),
            description: "valid extra".to_string(),
            parameters_schema: r#"{"type":"object","properties":{"q":{"type":"string"}}}"#
                .to_string(),
        },
        crate::tools::DynamicToolDefinition {
            name: "mcp__srv__fallback".to_string(),
            description: "invalid schema falls back".to_string(),
            parameters_schema: "{bad json".to_string(),
        },
    ];

    let specs = resolve_request_tools(&req).expect("resolve tools");
    assert_eq!(specs.len(), tools::catalog().len() + 2);
    assert_eq!(specs[0].name, tools::catalog()[0].name);
    let last_two = &specs[tools::catalog().len()..];
    assert_eq!(last_two[0].name, "mcp__srv__ok");
    assert!(last_two[0].parameters["properties"]["q"].is_object());
    assert_eq!(last_two[1].name, "mcp__srv__fallback");
    assert_eq!(
        last_two[1].parameters.as_ref(),
        &serde_json::json!({"type": "object", "properties": {}})
    );

    let (tx, mut rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let err = emit_tool_call(
        &tx,
        &cancel,
        "call_1".into(),
        "   ".into(),
        "{}".into(),
        "missing name",
        "bad id",
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("missing name"));

    let err = emit_tool_call(
        &tx,
        &cancel,
        "bad/id".into(),
        "read".into(),
        "{}".into(),
        "missing name",
        "bad id",
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("bad id"));

    emit_tool_call(
        &tx,
        &cancel,
        String::new(),
        "ls".into(),
        String::new(),
        "missing name",
        "bad id",
    )
    .await
    .expect("emit default args & generated id");
    match rx.recv().await {
        Some(ProviderEvent::ToolCall(tc)) => {
            assert!(!tc.id.as_str().is_empty());
            assert_eq!(tc.name, "ls");
            assert_eq!(tc.arguments_json, "{}");
        }
        other => panic!("expected ToolCall, got {other:?}"),
    }
}

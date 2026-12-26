use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use oops_proto::ProviderKind;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::test_support::{serve_single_http, spawn_mock_server, sse_response};
use super::*;
use crate::llm::redact_url_userinfo;

#[derive(Default)]
struct CollectFrames {
    frames: Vec<SseFrame>,
    fail_on_frame: Option<String>,
}

impl SseFrameHandler for CollectFrames {
    type Output = Vec<SseFrame>;

    async fn handle_frame(
        &mut self,
        frame: SseFrame,
        _api_key: &SecretString,
        _events: &mpsc::Sender<Event>,
    ) -> Result<(), OopsError> {
        if let Some(msg) = self.fail_on_frame.take() {
            return Err(OopsError::Network(msg));
        }
        self.frames.push(frame);
        Ok(())
    }

    async fn finalize(self, _events: &mpsc::Sender<Event>) -> Result<Self::Output, OopsError> {
        Ok(self.frames)
    }
}

fn transport_config(base_url: String, api_key: &str, max_retries: usize) -> ResolvedProviderConfig {
    ResolvedProviderConfig {
        profile_name: None,
        provider: ProviderKind::OpenAiChat,
        base_url,
        model: "test-model".into(),
        max_tokens: 1024,
        context_window: 200_000,
        thinking: None,
        api_key: SecretString::new(api_key),
        credential_env_vars: Vec::new(),
        max_turns: 50,
        max_retries,
    }
}

#[tokio::test]
async fn transport_sends_auth_headers_and_flushes_final_frame_on_eof() {
    let seen_reqs = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_reqs);
    let url = spawn_mock_server(move |req, _| {
        let seen = Arc::clone(&seen_clone);
        async move {
            seen.lock().await.push(req);
            // 省略结尾空行，验证 EOF 会触发 SseParser::finish()
            sse_response("event: delta\ndata: part1\n\nevent: done\ndata: tail")
        }
    })
    .await;

    let bearer = SseTransport::new(
        &transport_config(url.clone(), "sk-bearer", 0),
        "chat/completions",
        TransportAuth::Bearer,
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let frames = bearer
        .stream_sse(
            &serde_json::json!({"ok": true}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].event.as_deref(), Some("delta"));
    assert_eq!(frames[0].data, "part1");
    assert_eq!(frames[1].event.as_deref(), Some("done"));
    assert_eq!(frames[1].data, "tail");

    let custom = SseTransport::new(
        &transport_config(url, "sk-header", 0),
        "messages",
        TransportAuth::Header {
            name: "x-api-key",
            extra_headers: &[("anthropic-version", "2023-06-01")],
        },
    )
    .unwrap();
    let _ = custom
        .stream_sse(
            &serde_json::json!({"ok": true}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap();

    let expected_ua = format!("Oops/{}", env!("CARGO_PKG_VERSION"));
    let has_exact_ua = |raw_req: &str| {
        raw_req.lines().any(|line| {
            line.split_once(':').is_some_and(|(k, v)| {
                k.eq_ignore_ascii_case("user-agent") && v.trim() == expected_ua
            })
        })
    };
    let reqs = seen_reqs.lock().await;
    assert!(reqs[0].starts_with("POST /v1/chat/completions HTTP/1.1"));
    assert!(
        has_exact_ua(&reqs[0]),
        "expected exact User-Agent `{expected_ua}` in:\n{}",
        reqs[0]
    );
    assert!(
        reqs[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-bearer")
    );
    assert!(
        reqs[0]
            .to_ascii_lowercase()
            .contains("accept: text/event-stream")
    );

    assert!(reqs[1].starts_with("POST /v1/messages HTTP/1.1"));
    assert!(
        has_exact_ua(&reqs[1]),
        "expected exact User-Agent `{expected_ua}` in:\n{}",
        reqs[1]
    );
    assert!(
        reqs[1]
            .to_ascii_lowercase()
            .contains("x-api-key: sk-header")
    );
    assert!(
        reqs[1]
            .to_ascii_lowercase()
            .contains("anthropic-version: 2023-06-01")
    );
}

#[tokio::test]
async fn transport_retries_429_500_529_respects_retry_after_and_succeeds() {
    let url = spawn_mock_server(move |_, attempt| {
        let resp = match attempt {
            0 => "HTTP/1.1 429 Too Many Requests\r\nretry-after-ms: 5\r\ncontent-length: 4\r\nconnection: close\r\n\r\nslow".to_owned(),
            1 => "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom".to_owned(),
            2 => "HTTP/1.1 529 Overloaded\r\ncontent-length: 4\r\nconnection: close\r\n\r\nbusy".to_owned(),
            _ => sse_response("data: ok\n\n"),
        };
        async move { resp }
    })
    .await;

    let transport = SseTransport::new(
        &transport_config(url, "sk-test", 3),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(1);
    let (tx, mut rx) = mpsc::channel(16);

    let frames = transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "ok");

    let mut scheduled = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::RetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            ..
        } = ev
        {
            scheduled.push((attempt, max_attempts, delay_ms));
        }
    }
    assert_eq!(scheduled.len(), 3);
    assert_eq!(scheduled[0], (1, 3, 5));
    assert_eq!(scheduled[1].0, 2);
    assert_eq!(scheduled[2].0, 3);
}

#[tokio::test]
async fn transport_retries_429_using_provider_ratelimit_reset_header() {
    let url = spawn_mock_server(move |_, attempt| {
        let resp = match attempt {
            0 => "HTTP/1.1 429 Too Many Requests\r\nx-ratelimit-remaining-requests: 0\r\nx-ratelimit-reset-requests: 15ms\r\ncontent-length: 4\r\nconnection: close\r\n\r\nslow".to_owned(),
            _ => sse_response("data: recovered\n\n"),
        };
        async move { resp }
    })
    .await;

    let transport = SseTransport::new(
        &transport_config(url, "sk-test", 2),
        "chat/completions",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(500);
    let (tx, mut rx) = mpsc::channel(8);

    let frames = transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "recovered");

    let mut delays = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::RetryScheduled { delay_ms, .. } = ev {
            delays.push(delay_ms);
        }
    }
    assert_eq!(delays, vec![15]);
}

#[tokio::test]
async fn transport_refuses_http_redirects_without_following_target() {
    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_hits_clone = Arc::clone(&target_hits);
    let target_url = spawn_mock_server(move |_, _| {
        target_hits_clone.fetch_add(1, Ordering::SeqCst);
        async move { sse_response("data: leaked\n\n") }
    })
    .await;

    let redirect_resp = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nlocation: {target_url}/v1/messages\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    );
    let origin_url = serve_single_http(redirect_resp).await;

    let transport = SseTransport::new(
        &transport_config(origin_url, "sk-header-secret", 2),
        "messages",
        TransportAuth::Header {
            name: "x-api-key",
            extra_headers: &[],
        },
    )
    .unwrap()
    .with_retry_base_ms(1);
    let (tx, _rx) = mpsc::channel(8);

    let err = transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Protocol(_)));
    assert!(err.to_string().contains("redirects are disabled"));
    assert_eq!(
        target_hits.load(Ordering::SeqCst),
        0,
        "redirect target must never receive forwarded request or credentials"
    );
}

#[tokio::test]
async fn run_with_retries_stops_when_max_elapsed_budget_is_exhausted() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);
    let (tx, mut rx) = mpsc::channel(8);

    // 预算 20ms、单次等待 12ms：首次退避至少消耗 12ms，剩余预算必 <= 8ms < 12ms，
    // 即使调度抖动延迟更久也只会更快触发预算耗尽，因此断言完全确定。
    let err = run_with_retries(
        5,
        10,
        Duration::from_millis(20),
        &tx,
        &CancellationToken::new(),
        move || {
            let count = attempts_clone.fetch_add(1, Ordering::SeqCst);
            async move {
                Err::<(), _>(AttemptError::retryable(
                    OopsError::RateLimited(format!("attempt-{count}")),
                    Some(12),
                ))
            }
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(err, OopsError::RateLimited(_)));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    let mut scheduled = 0usize;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, Event::RetryScheduled { .. }) {
            scheduled += 1;
        }
    }
    assert_eq!(scheduled, 1);
}

#[tokio::test]
async fn transport_fails_after_exhausting_max_retries() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let url = spawn_mock_server(move |_, _| {
        calls_clone.fetch_add(1, Ordering::SeqCst);
        async move {
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 4\r\nconnection: close\r\n\r\ndown"
                .to_owned()
        }
    })
    .await;

    let transport = SseTransport::new(
        &transport_config(url, "sk-test", 2),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(1);
    let (tx, _rx) = mpsc::channel(16);

    let err = transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Network(_)));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn transport_does_not_retry_auth_errors_and_redacts_secret() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let url = spawn_mock_server(move |_, _| {
        calls_clone.fetch_add(1, Ordering::SeqCst);
        let body = "invalid key sk-leaked-123 via https://alice:pass123@proxy.example/v1";
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        async move { resp }
    })
    .await;

    let transport = SseTransport::new(
        &transport_config(url, "sk-leaked-123", 3),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(1);
    let (tx, _rx) = mpsc::channel(8);

    let err = transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Auth(_)));
    assert!(!err.to_string().contains("sk-leaked-123"));
    assert!(!err.to_string().contains("pass123"));
    assert!(
        err.to_string()
            .contains("https://[REDACTED]@proxy.example/v1")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transport_cancels_during_backoff_send_and_stream_read() {
    let retry_url = spawn_mock_server(move |_, _| async move {
        "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 4\r\nconnection: close\r\n\r\nslow"
            .to_owned()
    })
    .await;
    let retry_transport = SseTransport::new(
        &transport_config(retry_url, "sk-test", 3),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(5_000);
    let (tx, mut rx) = mpsc::channel(8);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        if let Some(Event::RetryScheduled { .. }) = rx.recv().await {
            trigger.cancel();
        }
    });
    let err = retry_transport
        .stream_sse(&serde_json::json!({}), &tx, &cancel, CollectFrames::default)
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Cancelled));

    let send_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let send_addr = send_listener.local_addr().unwrap();
    let (hold_send_tx, hold_send_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = send_listener.accept().await {
            let mut buf = vec![0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = hold_send_rx.await;
        }
    });
    let send_transport = SseTransport::new(
        &transport_config(format!("http://{send_addr}"), "sk-test", 0),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap();
    let send_cancel = CancellationToken::new();
    let send_trigger = send_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        send_trigger.cancel();
    });
    let send_err = send_transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &send_cancel,
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(send_err, OopsError::Cancelled));
    let _ = hold_send_tx.send(());

    let stream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stream_addr = stream_listener.local_addr().unwrap();
    let (hold_stream_tx, hold_stream_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = stream_listener.accept().await {
            let mut buf = vec![0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = hold_stream_rx.await;
        }
    });
    let stream_transport = SseTransport::new(
        &transport_config(format!("http://{stream_addr}"), "sk-test", 0),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap();
    let stream_cancel = CancellationToken::new();
    let stream_trigger = stream_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        stream_trigger.cancel();
    });
    let stream_err = stream_transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &stream_cancel,
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(stream_err, OopsError::Cancelled));
    let _ = hold_stream_tx.send(());
}

#[tokio::test]
async fn transport_rejects_non_sse_json_and_html_and_never_retries_after_stream_starts() {
    let json_calls = Arc::new(AtomicUsize::new(0));
    let json_calls_clone = Arc::clone(&json_calls);
    let json_url = spawn_mock_server(move |_, _| {
        json_calls_clone.fetch_add(1, Ordering::SeqCst);
        let json_body = r#"{"error":{"type":"rate_limit_error","message":"slow down sk-secret"}}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            json_body.len(),
            json_body
        );
        async move { resp }
    })
    .await;
    let json_transport = SseTransport::new(
        &transport_config(json_url, "sk-secret", 2),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(1);
    let (tx, _rx) = mpsc::channel(8);
    let err = json_transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::RateLimited(_)));
    assert_eq!(json_calls.load(Ordering::SeqCst), 3);
    assert!(!err.to_string().contains("sk-secret"));
    assert!(err.to_string().contains("[REDACTED]"));

    let html = "<html>bad gateway</html>";
    let html_resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        html.len(),
        html
    );
    let html_transport = SseTransport::new(
        &transport_config(serve_single_http(html_resp).await, "sk-test", 0),
        "chat/completions",
        TransportAuth::Bearer,
    )
    .unwrap();
    let html_err = html_transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(html_err, OopsError::Protocol(_)));
    assert!(html_err.to_string().contains("text/html"));

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let url = spawn_mock_server(move |_, _| {
        calls_clone.fetch_add(1, Ordering::SeqCst);
        async move { sse_response("data: first\n\n") }
    })
    .await;
    let stream_fail_transport = SseTransport::new(
        &transport_config(url, "sk-test", 3),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(1);
    let err = stream_fail_transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            || CollectFrames {
                frames: Vec::new(),
                fail_on_frame: Some("mid-stream boom".into()),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Network(_)));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn endpoint_with_v1_handles_versioned_paths_and_queries() {
    assert_eq!(
        endpoint_with_v1("https://api.openai.com", "chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        endpoint_with_v1("https://api.openai.com/", "responses"),
        "https://api.openai.com/v1/responses"
    );
    assert_eq!(
        endpoint_with_v1("https://api.anthropic.com/v1/", "messages"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        endpoint_with_v1(
            "https://ark.cn-beijing.volces.com/api/v3",
            "chat/completions"
        ),
        "https://ark.cn-beijing.volces.com/api/v3/chat/completions"
    );
    assert_eq!(
        endpoint_with_v1("https://open.bigmodel.cn/api/paas/v4/", "chat/completions"),
        "https://open.bigmodel.cn/api/paas/v4/chat/completions"
    );
    assert_eq!(
        endpoint_with_v1(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "chat/completions"
        ),
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
    );
    assert_eq!(
        endpoint_with_v1(
            "https://proxy.example.com/openai?api-version=2024-06-01",
            "responses"
        ),
        "https://proxy.example.com/openai/v1/responses?api-version=2024-06-01"
    );
    assert_eq!(
        endpoint_with_v1(
            "https://proxy.example.com/api/v3?tenant=dev",
            "chat/completions"
        ),
        "https://proxy.example.com/api/v3/chat/completions?tenant=dev"
    );
}

#[test]
fn classify_http_error_maps_status_and_redacts() {
    let key = SecretString::new("sk-secret-999");

    let e307 = classify_http_error(StatusCode::TEMPORARY_REDIRECT, "secret", &key, None);
    assert!(!e307.retryable);
    assert!(matches!(e307.error, OopsError::Protocol(_)));
    assert!(!e307.error.to_string().contains("secret"));

    let e401 = classify_http_error(StatusCode::UNAUTHORIZED, "bad sk-secret-999", &key, None);
    assert!(!e401.retryable);
    assert!(matches!(e401.error, OopsError::Auth(_)));
    assert!(!e401.error.to_string().contains("sk-secret-999"));

    let e408 = classify_http_error(StatusCode::REQUEST_TIMEOUT, "timeout", &key, Some(200));
    assert!(e408.retryable);
    assert_eq!(e408.retry_after_ms, Some(200));
    assert!(matches!(e408.error, OopsError::Network(_)));

    let e429 = classify_http_error(StatusCode::TOO_MANY_REQUESTS, "slow", &key, Some(1000));
    assert!(e429.retryable);
    assert!(matches!(e429.error, OopsError::RateLimited(_)));

    let e529 = classify_http_error(StatusCode::from_u16(529).unwrap(), "overloaded", &key, None);
    assert!(e529.retryable);
    assert!(matches!(e529.error, OopsError::RateLimited(_)));

    let e503 = classify_http_error(StatusCode::SERVICE_UNAVAILABLE, "down", &key, None);
    assert!(e503.retryable);
    assert!(matches!(e503.error, OopsError::Network(_)));

    let e400 = classify_http_error(StatusCode::BAD_REQUEST, "invalid", &key, None);
    assert!(!e400.retryable);
    assert!(matches!(e400.error, OopsError::Protocol(_)));
}

#[test]
fn redact_url_userinfo_scrubs_credentials_and_preserves_plain_text() {
    assert_eq!(
        redact_url_userinfo("failed connecting to https://alice:s3cr3t@proxy.local:8443/v1"),
        "failed connecting to https://[REDACTED]@proxy.local:8443/v1"
    );
    assert_eq!(
        redact_url_userinfo("http://token@127.0.0.1:8080 and https://api.openai.com/v1"),
        "http://[REDACTED]@127.0.0.1:8080 and https://api.openai.com/v1"
    );
    assert_eq!(
        redact_url_userinfo("contact dev@example.com or https://example.com/user@name"),
        "contact dev@example.com or https://example.com/user@name"
    );
}

#[tokio::test]
async fn classify_send_error_marks_builder_error_fatal() {
    let client = build_http_client().unwrap();
    let err = client.post("://not-a-valid-url").send().await.unwrap_err();
    assert!(err.is_builder());

    let attempt = classify_send_error(&err, &SecretString::new("sk-test"));
    assert!(!attempt.retryable);
    assert!(matches!(attempt.error, OopsError::Config(_)));
}

#[test]
fn compute_backoff_ms_applies_bounded_jitter() {
    let low = compute_backoff_ms(500, 1, 0);
    let high = compute_backoff_ms(500, 1, u64::MAX);
    assert!((429..=571).contains(&low));
    assert!((429..=571).contains(&high));
    assert!(compute_backoff_ms(16_000, 5, 100) <= MAX_RETRY_DELAY_MS);
}

#[test]
fn truncate_utf8_preserves_char_boundaries() {
    let text = "你好世界测试";
    let truncated = truncate_utf8(text, 10);
    assert!(truncated.len() <= 10);
    assert!(truncated.ends_with("..."));
    assert_eq!(truncated, "你好...");
}

#[tokio::test]
async fn read_error_body_bounds_redacts_and_truncates_utf8() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let payload = format!("错误 sk-secret-abc {}", "中".repeat(5000));
    let payload_len = payload.len();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 1024];
        let _ = stream.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 500 Internal Server Error\r\ncontent-length: {payload_len}\r\nconnection: close\r\n\r\n{payload}"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let client = build_http_client().unwrap();
    let resp = client.get(format!("http://{addr}")).send().await.unwrap();
    let body = read_error_body(
        resp,
        &CancellationToken::new(),
        &SecretString::new("sk-secret-abc"),
        128,
    )
    .await
    .unwrap();

    assert!(body.len() <= 128);
    assert!(body.contains("[REDACTED]"));
    assert!(!body.contains("sk-secret-abc"));
    assert!(body.ends_with("..."));
}

#[tokio::test]
async fn read_error_body_respects_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 1024];
        let _ = stream.read(&mut buf).await;
        let header = "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 1000\r\nconnection: close\r\n\r\npart";
        let _ = stream.write_all(header.as_bytes()).await;
        let _ = hold_rx.await;
    });

    let client = build_http_client().unwrap();
    let resp = client.get(format!("http://{addr}")).send().await.unwrap();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        trigger.cancel();
    });

    let err = read_error_body(resp, &cancel, &SecretString::new("sk-test"), 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Cancelled));
    let _ = hold_tx.send(());
}

#[test]
fn validate_tool_input_json_accepts_objects_and_rejects_invalid() {
    assert_eq!(validate_tool_input_json("").unwrap(), "{}");
    assert_eq!(validate_tool_input_json("  ").unwrap(), "{}");
    assert_eq!(
        validate_tool_input_json(r#"{"path":"a.rs"}"#).unwrap(),
        r#"{"path":"a.rs"}"#
    );
    assert!(matches!(
        validate_tool_input_json("null"),
        Err(OopsError::Protocol(_))
    ));
    assert!(matches!(
        validate_tool_input_json("[1,2]"),
        Err(OopsError::Protocol(_))
    ));
    assert!(matches!(
        validate_tool_input_json(r#"{"path":"a.rs""#),
        Err(OopsError::Protocol(_))
    ));
    let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(4 * 1024 * 1024 + 32));
    assert!(matches!(
        validate_tool_input_json(&oversized),
        Err(OopsError::Protocol(_))
    ));
}

struct EmitOnFrameHandler;

impl SseFrameHandler for EmitOnFrameHandler {
    type Output = ();

    async fn handle_frame(
        &mut self,
        frame: SseFrame,
        _api_key: &SecretString,
        events: &mpsc::Sender<Event>,
    ) -> Result<(), OopsError> {
        let _ = events.send(Event::TextDelta { text: frame.data }).await;
        Ok(())
    }

    async fn finalize(self, _events: &mpsc::Sender<Event>) -> Result<Self::Output, OopsError> {
        Ok(())
    }
}

#[tokio::test]
async fn transport_cancels_under_events_backpressure_and_fast_fails_quota_or_huge_retry_after() {
    let url = serve_single_http(sse_response("data: blocked-delta\n\n")).await;
    let transport = SseTransport::new(
        &transport_config(url, "sk-test", 0),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap();
    let (full_tx, _full_rx) = mpsc::channel(1);
    full_tx
        .try_send(Event::TextDelta {
            text: "prefill".into(),
        })
        .unwrap();
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel_trigger.cancel();
    });
    let res = tokio::time::timeout(
        Duration::from_millis(400),
        transport.stream_sse(&serde_json::json!({}), &full_tx, &cancel, || {
            EmitOnFrameHandler
        }),
    )
    .await
    .expect("stream_sse deadlocked on full events channel despite cancellation");
    assert!(matches!(res, Err(OopsError::Cancelled)));

    let quota_calls = Arc::new(AtomicUsize::new(0));
    let quota_calls_clone = Arc::clone(&quota_calls);
    let quota_url = spawn_mock_server(move |_, _| {
        quota_calls_clone.fetch_add(1, Ordering::SeqCst);
        let body = r#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"You exceeded your current quota"}}"#;
        let resp = format!(
            "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        async move { resp }
    })
    .await;
    let quota_transport = SseTransport::new(
        &transport_config(quota_url, "sk-test", 3),
        "chat/completions",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_retry_base_ms(1);
    let (tx, _rx) = mpsc::channel(8);
    let quota_err = quota_transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(!quota_err.is_retryable());
    assert_eq!(quota_calls.load(Ordering::SeqCst), 1);

    let long_calls = Arc::new(AtomicUsize::new(0));
    let long_calls_clone = Arc::clone(&long_calls);
    let long_url = spawn_mock_server(move |_, _| {
        long_calls_clone.fetch_add(1, Ordering::SeqCst);
        async move {
            "HTTP/1.1 429 Too Many Requests\r\nretry-after: 600\r\ncontent-length: 4\r\nconnection: close\r\n\r\nslow"
                .to_owned()
        }
    })
    .await;
    let long_transport = SseTransport::new(
        &transport_config(long_url, "sk-test", 3),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap();
    let long_err = tokio::time::timeout(
        Duration::from_millis(400),
        long_transport.stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        ),
    )
    .await
    .expect("Retry-After: 600 should fail fast instead of sleeping 16s")
    .unwrap_err();
    assert!(matches!(long_err, OopsError::RateLimited(_)));
    assert_eq!(long_calls.load(Ordering::SeqCst), 1);

    let many_frames = "data: 0123456789abcdef\n\n".repeat(32);
    let cap_url = serve_single_http(sse_response(&many_frames)).await;
    let cap_transport = SseTransport::new(
        &transport_config(cap_url, "sk-test", 0),
        "messages",
        TransportAuth::Bearer,
    )
    .unwrap()
    .with_max_stream_bytes(256);
    let cap_err = cap_transport
        .stream_sse(
            &serde_json::json!({}),
            &tx,
            &CancellationToken::new(),
            CollectFrames::default,
        )
        .await
        .unwrap_err();
    assert!(matches!(cap_err, OopsError::Protocol(_)));
    assert!(cap_err.to_string().contains("SSE stream exceeds limit"));
}

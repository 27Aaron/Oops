use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use oops_proto::SecretString;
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

#[tokio::test]
async fn error_body_read_redacts_echoed_secret_and_honors_cancellation() {
    let secret = SecretString::new("sk-echoed-secret-xyz").expect("secret");
    let echoed = format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"error\":{{\"message\":\"rejected key {}\"}}}}",
        secret.expose()
    )
    .into_bytes();
    let (url, hits, srv) = spawn_sequence_server(vec![echoed]).await;
    let client = build_http_client(Duration::from_secs(5)).expect("client");
    let (tx, mut rx) = mpsc::channel(8);
    let err = send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: Duration::from_secs(5),
            max_retries: 3,
            max_response_bytes: 64 * 1024,
            api_key: Some(&secret),
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        NoopDecoder,
    )
    .await
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("401"));
    assert!(msg.contains("[REDACTED]"));
    assert!(!msg.contains(secret.expose()));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(rx.try_recv().is_err());
    srv.await.expect("join");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let sent = Arc::new(Notify::new());
    let sent_clone = Arc::clone(&sent);
    let release = Arc::new(Notify::new());
    let release_clone = Arc::clone(&release);
    let srv = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        let _ = socket
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: 1024\r\n\r\npartial",
            )
            .await;
        let _ = socket.flush().await;
        sent_clone.notify_one();
        release_clone.notified().await;
    });

    let client = build_http_client(Duration::from_secs(10)).expect("client");
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let url = format!("http://{addr}/v1/test");
    let (tx, _rx) = mpsc::channel(4);

    let task = tokio::spawn(async move {
        send_and_stream_sse(
            || client.post(&url),
            SseRequestOptions {
                timeout: Duration::from_secs(10),
                max_retries: 2,
                max_response_bytes: 64 * 1024,
                api_key: None,
                eof_message: "eof",
            },
            &tx,
            &cancel_clone,
            NoopDecoder,
        )
        .await
    });

    sent.notified().await;
    cancel.cancel();

    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancellation must not wait for 10s error body timeout")
        .expect("join")
        .unwrap_err();
    assert!(err.to_string().contains("cancelled"));
    release.notify_one();
    srv.await.expect("join");
}

/// Drives an SSE request on real loopback TCP while advancing `RetryScheduled` backoffs via
/// temporarily paused Tokio time (avoiding `start_paused = true` auto-advance racing OS TCP I/O).
async fn collect_events_advancing_retries(
    mut rx: mpsc::Receiver<ProviderEvent>,
) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        let retry_delay = match &ev {
            ProviderEvent::RetryScheduled { delay_ms, .. } => Some(*delay_ms),
            _ => None,
        };
        events.push(ev);
        if let Some(delay_ms) = retry_delay {
            tokio::time::pause();
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(delay_ms)).await;
            tokio::time::resume();
        }
    }
    events
}

#[tokio::test]
async fn retries_429_with_retry_after_and_529_overloaded_redacting_secrets() {
    let secret = SecretString::new("sk-retry-secret-999").expect("secret");
    let r429 = format!(
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 4\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"error\":{{\"message\":\"rate limited {}\"}}}}",
        secret.expose()
    )
    .into_bytes();
    let r529 = b"HTTP/1.1 529 Overloaded\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"overloaded\"}}".to_vec();
    let r200 = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: recovered\n\ndata: [DONE]\n\n".to_vec();

    let (url, hits, srv) = spawn_sequence_server(vec![r429, r529, r200]).await;
    let client = build_http_client(Duration::from_secs(30)).expect("client");
    let (tx, rx) = mpsc::channel(16);
    let collector = tokio::spawn(collect_events_advancing_retries(rx));

    send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: Duration::from_secs(30),
            max_retries: 3,
            max_response_bytes: 64 * 1024,
            api_key: Some(&secret),
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        DoneOnDataDecoder { tx: tx.clone() },
    )
    .await
    .expect("should recover on third attempt");
    drop(tx);
    srv.await.expect("server join");

    assert_eq!(hits.load(Ordering::SeqCst), 3);

    let events = collector.await.expect("collector join");
    assert_eq!(events.len(), 3);
    match &events[0] {
        ProviderEvent::RetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            reason,
        } => {
            assert_eq!((*attempt, *max_attempts, *delay_ms), (1, 3, 4000));
            assert!(reason.contains("429"));
            assert!(reason.contains("[REDACTED]"));
            assert!(!reason.contains(secret.expose()));
        }
        other => panic!("expected RetryScheduled 1, got {other:?}"),
    }
    match &events[1] {
        ProviderEvent::RetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            reason,
        } => {
            assert_eq!((*attempt, *max_attempts), (2, 3));
            assert!(*delay_ms >= 1000 && *delay_ms <= 1250);
            assert!(reason.contains("529"));
        }
        other => panic!("expected RetryScheduled 2, got {other:?}"),
    }
    assert_eq!(events[2], ProviderEvent::TextDelta("recovered".to_string()));
}

#[tokio::test]
async fn retry_exhaustion_returns_last_error_and_retry_after_clamps_to_timeout() {
    let r429 = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 999\r\nConnection: close\r\n\r\nrate limited".to_vec();
    let r503 = b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nstill down".to_vec();
    let (url, hits, srv) = spawn_sequence_server(vec![r429, r503]).await;
    let client = build_http_client(Duration::from_secs(5)).expect("client");
    let (tx, rx) = mpsc::channel(8);
    let collector = tokio::spawn(collect_events_advancing_retries(rx));

    let err = send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: Duration::from_secs(5),
            max_retries: 1,
            max_response_bytes: 64 * 1024,
            api_key: None,
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        NoopDecoder,
    )
    .await
    .unwrap_err();
    drop(tx);
    srv.await.expect("join");

    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(err.to_string().contains("503"));
    let events = collector.await.expect("collector join");
    match events.first() {
        Some(ProviderEvent::RetryScheduled { delay_ms, .. }) => {
            assert_eq!(*delay_ms, 5000);
        }
        other => panic!("expected clamped RetryScheduled, got {other:?}"),
    }
}

#[tokio::test]
async fn cancellation_during_retry_backoff_aborts_immediately() {
    let r429 =
        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nConnection: close\r\n\r\nslow down"
            .to_vec();
    let (url, hits, srv) = spawn_sequence_server(vec![r429]).await;
    let client = build_http_client(Duration::from_secs(30)).expect("client");
    let (tx, mut rx) = mpsc::channel(8);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();

    let task = tokio::spawn(async move {
        send_and_stream_sse(
            || client.post(&url),
            SseRequestOptions {
                timeout: Duration::from_secs(30),
                max_retries: 3,
                max_response_bytes: 64 * 1024,
                api_key: None,
                eof_message: "eof",
            },
            &tx,
            &cancel_clone,
            NoopDecoder,
        )
        .await
    });

    assert!(matches!(
        rx.recv().await,
        Some(ProviderEvent::RetryScheduled {
            attempt: 1,
            delay_ms: 30000,
            ..
        })
    ));
    cancel.cancel();

    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancel must abort 30s backoff promptly")
        .expect("join")
        .unwrap_err();
    assert!(err.to_string().contains("cancelled"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    srv.await.expect("join");
}

#[tokio::test]
async fn error_body_read_timeout_still_retries_retryable_status() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let release_stalled = Arc::new(Notify::new());
    let release_clone = Arc::clone(&release_stalled);

    let srv = tokio::spawn(async move {
        let Ok((mut first, _)) = listener.accept().await else {
            return;
        };
        hits_clone.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 1024];
        let _ = first.read(&mut buf).await;
        let _ = first
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: 1024\r\n\r\npartial",
            )
            .await;
        let _ = first.flush().await;
        let hold_first = tokio::spawn(async move {
            release_clone.notified().await;
            drop(first);
        });

        if let Ok((mut second, _)) = listener.accept().await {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let _ = second.read(&mut buf).await;
            let _ = second
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: recovered\n\ndata: [DONE]\n\n",
                )
                .await;
            let _ = second.flush().await;
            let _ = second.shutdown().await;
        }
        let _ = hold_first.await;
    });

    let client = build_http_client(Duration::from_secs(5)).expect("client");
    let url = format!("http://{addr}/v1/test");
    let (tx, mut rx) = mpsc::channel(8);

    send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: Duration::from_millis(80),
            max_retries: 1,
            max_response_bytes: 64 * 1024,
            api_key: None,
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        DoneOnDataDecoder { tx: tx.clone() },
    )
    .await
    .expect("retryable 502 with stalled error body should retry and recover");
    drop(tx);
    release_stalled.notify_one();
    srv.await.expect("join");

    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert_eq!(events.len(), 2);
    match &events[0] {
        ProviderEvent::RetryScheduled {
            attempt, reason, ..
        } => {
            assert_eq!(*attempt, 1);
            assert!(reason.contains("502"));
            assert!(reason.contains("timed out"));
        }
        other => panic!("expected RetryScheduled, got {other:?}"),
    }
    assert_eq!(events[1], ProviderEvent::TextDelta("recovered".to_string()));
}

#[tokio::test]
async fn extreme_timeout_does_not_panic_on_error_body_or_stream_deadlines() {
    let extreme = Duration::from_secs(u64::MAX);
    let r401 = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"bad key\"}}".to_vec();
    let r200 = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: ok\n\ndata: [DONE]\n\n".to_vec();
    let (url, hits, srv) = spawn_sequence_server(vec![r401, r200]).await;
    let client = build_http_client(extreme).expect("client");

    let (tx, _rx) = mpsc::channel(4);
    let err = send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: extreme,
            max_retries: 0,
            max_response_bytes: 64 * 1024,
            api_key: None,
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        NoopDecoder,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("401"));
    assert!(err.to_string().contains("bad key"));

    let (tx, mut rx) = mpsc::channel(4);
    send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: extreme,
            max_retries: 0,
            max_response_bytes: 64 * 1024,
            api_key: None,
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        DoneOnDataDecoder { tx: tx.clone() },
    )
    .await
    .expect("200 stream with extreme timeout should succeed");
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::TextDelta("ok".to_string()))
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    srv.await.expect("join");
}

#[tokio::test]
async fn sse_parser_handles_bom_multiline_data_empty_keepalives_and_cr_endings() {
    let header =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();
    let c1 = vec![0xEF, 0xBB];
    let c2 = b"\xBFdata: line1\ndata: line2\n\n".to_vec();
    let c3 = b"event: ping\ndata:\n\ndata:   \r\r".to_vec();
    let c4 = b"data: cr-only\r\rdata: split-crlf\r".to_vec();
    let c5 = b"\n\r\ndata: [DONE]\r".to_vec();

    let (url, _, srv) = test_server::spawn_single_response_server(
        "/v1/test",
        vec![header, c1, c2, c3, c4, c5],
        false,
        None,
    )
    .await;

    let client = build_http_client(Duration::from_secs(5)).expect("client");
    let (tx, mut rx) = mpsc::channel(8);

    send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: Duration::from_secs(5),
            max_retries: 0,
            max_response_bytes: 64 * 1024,
            api_key: None,
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        DoneOnDataDecoder { tx: tx.clone() },
    )
    .await
    .expect("spec-compliant SSE stream should succeed");
    drop(tx);
    srv.await.expect("join");

    let mut deltas = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let ProviderEvent::TextDelta(text) = ev {
            deltas.push(text);
        }
    }
    assert_eq!(deltas, vec!["line1\nline2", "cr-only", "split-crlf"]);
}

#[tokio::test]
async fn retries_pre_stream_connection_reset_and_recovers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let srv = tokio::spawn(async move {
        if let Ok((mut first, _)) = listener.accept().await {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = first.read(&mut buf).await;
            drop(first);
        }
        if let Ok((mut second, _)) = listener.accept().await {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = second.read(&mut buf).await;
            let _ = second
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: recovered\n\ndata: [DONE]\n\n",
                )
                .await;
            let _ = second.flush().await;
            let _ = second.shutdown().await;
        }
    });

    let client = build_http_client(Duration::from_secs(10)).expect("client");
    let url = format!("http://{addr}/v1/test");
    let (tx, rx) = mpsc::channel(8);
    let collector = tokio::spawn(collect_events_advancing_retries(rx));

    send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: Duration::from_secs(10),
            max_retries: 2,
            max_response_bytes: 64 * 1024,
            api_key: None,
            eof_message: "eof",
        },
        &tx,
        &CancellationToken::new(),
        DoneOnDataDecoder { tx: tx.clone() },
    )
    .await
    .expect("pre-stream connection reset should retry and recover");
    drop(tx);
    srv.await.expect("join");

    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let events = collector.await.expect("collector join");
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        ProviderEvent::RetryScheduled {
            attempt: 1,
            max_attempts: 2,
            ..
        }
    ));
    assert_eq!(events[1], ProviderEvent::TextDelta("recovered".to_string()));
}

#[tokio::test]
async fn never_retries_non_retryable_4xx_statuses() {
    for (code, reason) in [
        (400u16, "Bad Request"),
        (403, "Forbidden"),
        (404, "Not Found"),
        (422, "Unprocessable Entity"),
    ] {
        let resp = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"error\":{{\"message\":\"client error {code}\"}}}}"
        )
        .into_bytes();
        let (url, hits, srv) = spawn_sequence_server(vec![resp]).await;
        let client = build_http_client(Duration::from_secs(5)).expect("client");
        let (tx, mut rx) = mpsc::channel(8);

        let err = send_and_stream_sse(
            || client.post(&url),
            SseRequestOptions {
                timeout: Duration::from_secs(5),
                max_retries: 3,
                max_response_bytes: 64 * 1024,
                api_key: None,
                eof_message: "eof",
            },
            &tx,
            &CancellationToken::new(),
            NoopDecoder,
        )
        .await
        .unwrap_err();
        drop(tx);
        srv.await.expect("join");

        assert!(err.to_string().contains(&code.to_string()));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(rx.recv().await.is_none());
    }
}

#[tokio::test]
async fn never_retries_mid_stream_failure_after_emitting_deltas() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let stop = Arc::new(Notify::new());
    let stop_clone = Arc::clone(&stop);

    let srv = tokio::spawn(async move {
        if let Ok((mut first, _)) = listener.accept().await {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = first.read(&mut buf).await;
            let _ = first
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: partial\n\n",
                )
                .await;
            let _ = first.flush().await;
            let _ = first.shutdown().await;
        }
        tokio::select! {
            () = stop_clone.notified() => {}
            accepted = listener.accept() => {
                if accepted.is_ok() {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    });

    let client = build_http_client(Duration::from_secs(5)).expect("client");
    let url = format!("http://{addr}/v1/test");
    let (tx, mut rx) = mpsc::channel(8);

    let err = send_and_stream_sse(
        || client.post(&url),
        SseRequestOptions {
            timeout: Duration::from_secs(5),
            max_retries: 3,
            max_response_bytes: 64 * 1024,
            api_key: None,
            eof_message: "mid-stream eof",
        },
        &tx,
        &CancellationToken::new(),
        DoneOnDataDecoder { tx: tx.clone() },
    )
    .await
    .unwrap_err();
    drop(tx);
    stop.notify_one();
    srv.await.expect("join");

    assert!(err.to_string().contains("mid-stream eof"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert_eq!(
        events,
        vec![ProviderEvent::TextDelta("partial".to_string())]
    );
}

#[test]
fn cached_tool_schemas_returns_error_on_malformed_catalog_schema() {
    static BAD_CATALOG: &[ToolDefinition] = &[ToolDefinition {
        name: "broken_tool",
        description: "broken",
        parameters_schema: "{not-valid-json",
    }];
    static BAD_CACHE: OnceLock<Result<Vec<serde_json::Value>, String>> = OnceLock::new();

    let err = cached_tool_schemas_for(BAD_CATALOG, BAD_CATALOG, &BAD_CACHE).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("invalid static schema for tool `broken_tool`"));

    let ok = cached_tool_schemas(tools::catalog()).expect("built-in catalog schemas must parse");
    assert_eq!(ok.len(), tools::catalog().len());
    assert!(ok.iter().all(|(_, schema)| schema.is_object()));
}

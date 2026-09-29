use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use oops_proto::{SecretString, ToolCallId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::*;
use crate::llm::ToolCallRequest;
use crate::llm::http_support::test_server::spawn_single_response_server;
use crate::tools;

fn sample_request() -> CompletionRequest {
    CompletionRequest {
        model: "anthropic-sonnet".to_string(),
        system_prompt: "stable system prefix".to_string(),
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
                tool_calls: vec![
                    ToolCallRequest {
                        id: ToolCallId::parse("toolu_1").expect("id"),
                        name: "read".to_string(),
                        arguments_json: r#"{"path":"a.rs"}"#.to_string(),
                    },
                    ToolCallRequest {
                        id: ToolCallId::parse("toolu_2").expect("id"),
                        name: "read".to_string(),
                        arguments_json: r#"{"path":"b.rs"}"#.to_string(),
                    },
                ],
            },
            Message::Tool {
                tool_call_id: ToolCallId::parse("toolu_1").expect("id"),
                ok: true,
                content: "1| a\n".to_string(),
            },
            Message::Tool {
                tool_call_id: ToolCallId::parse("toolu_2").expect("id"),
                ok: false,
                content: "file not found".to_string(),
            },
        ],
    }
}

#[tokio::test]
async fn sends_anthropic_headers_grouped_tool_results_stable_tools_and_streams_utf8() {
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":300,\"cache_read_input_tokens\":1500,\"cache_creation_input_tokens\":200,\"output_tokens\":1}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"你好Anthropic\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":15}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let raw = sse.as_bytes();
    let split = sse.find('你').expect("CJK") + 1;
    let header =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();

    let (endpoint, captured, server) = spawn_single_response_server(
        "/v1/messages",
        vec![header, raw[..split].to_vec(), raw[split..].to_vec()],
        false,
        None,
    )
    .await;

    let provider = AnthropicProvider::with_timeout(
        endpoint,
        Some(SecretString::new("sk-ant-test-token").expect("secret")),
        Duration::from_secs(5),
        64 * 1024,
    )
    .expect("build provider");

    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .expect("stream anthropic");

    let mut text = String::new();
    let mut usage = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            ProviderEvent::TextDelta(delta) => text.push_str(&delta),
            ProviderEvent::Usage(u) => usage = Some(u),
            _ => {}
        }
    }
    assert_eq!(text, "你好Anthropic");
    assert_eq!(
        usage,
        Some(TokenUsage {
            input_tokens: 2000,
            output_tokens: 15,
            cache_read_tokens: 1500,
            cache_write_tokens: 200,
        })
    );

    server.await.expect("server join");
    let raw_req = captured.lock().expect("lock").clone();
    assert!(
        raw_req
            .to_ascii_lowercase()
            .contains("x-api-key: sk-ant-test-token")
    );
    assert!(
        raw_req
            .to_ascii_lowercase()
            .contains("anthropic-version: 2023-06-01")
    );
    assert!(raw_req.contains("\"input_schema\""));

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

    let body = raw_req.split_once("\r\n\r\n").expect("http body").1;
    let parsed: serde_json::Value = serde_json::from_str(body).expect("json body");
    assert_eq!(parsed["system"][0]["text"], "stable system prefix");
    assert_eq!(parsed["system"][0]["cache_control"]["type"], "ephemeral");

    let tools_arr = parsed["tools"].as_array().expect("tools array");
    assert_eq!(
        tools_arr.last().expect("last tool")["cache_control"]["type"],
        "ephemeral"
    );

    let messages = parsed["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2]["role"], "user");
    let tool_blocks = messages[2]["content"].as_array().expect("blocks");
    assert_eq!(tool_blocks.len(), 2);
    assert!(tool_blocks[0].get("is_error").is_none());
    assert_eq!(tool_blocks[1]["is_error"], serde_json::Value::Bool(true));
    assert_eq!(tool_blocks[1]["cache_control"]["type"], "ephemeral");
}

#[tokio::test]
async fn coerces_non_object_tool_input_avoids_empty_text_and_errors_on_max_tokens() {
    let req = CompletionRequest {
        model: "anthropic-sonnet".to_string(),
        system_prompt: String::new(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: None,
        messages: vec![
            Message::User {
                content: "hi".to_string(),
            },
            Message::Assistant {
                content: String::new(),
                thinking_blocks: Vec::new(),
                tool_calls: Vec::new(),
            },
            Message::User {
                content: "retry".to_string(),
            },
            Message::Assistant {
                content: String::new(),
                thinking_blocks: Vec::new(),
                tool_calls: vec![ToolCallRequest {
                    id: ToolCallId::parse("toolu_bad").expect("id"),
                    name: "read".to_string(),
                    arguments_json: "null".to_string(),
                }],
            },
            Message::Tool {
                tool_call_id: ToolCallId::parse("toolu_bad").expect("id"),
                ok: false,
                content: "invalid arguments".to_string(),
            },
        ],
    };

    let wire = build_wire_request(&req).expect("build wire request");
    let json: serde_json::Value = serde_json::to_value(&wire).expect("serialize wire request");
    let asst_text = json["messages"][1]["content"][0]["text"]
        .as_str()
        .expect("assistant text");
    assert!(!asst_text.trim().is_empty());
    assert!(json["messages"][3]["content"][0]["input"].is_object());

    let sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cut\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![sse], false, None).await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
        .expect("build");
    let (tx, _rx) = mpsc::channel(4);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("max_tokens"));
    srv.await.expect("join");
}

#[tokio::test]
async fn reassembles_fragmented_tool_use_input_json_deltas_in_block_index_order() {
    let body = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_b\",\"name\":\"bash\",\"input\":{}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_a\",\"name\":\"read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"Cargo.toml\\\"}\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"pwd\\\"}\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (endpoint, _, server) =
        spawn_single_response_server("/v1/messages", vec![body], false, None).await;
    let provider =
        AnthropicProvider::with_timeout(endpoint, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");

    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .expect("stream tool use");

    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("toolu_a").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
        }))
    );
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("toolu_b").expect("id"),
            name: "bash".to_string(),
            arguments_json: r#"{"command":"pwd"}"#.to_string(),
        }))
    );
    server.await.expect("server join");
}

#[tokio::test]
async fn handles_stream_error_http_error_eof_size_cap_timeout_and_cancel() {
    let sse_err = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}\n\n"
    )
    .as_bytes()
    .to_vec();
    let (ep, _, srv) =
        spawn_single_response_server("/v1/messages", vec![sse_err], false, None).await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
        .expect("build");
    let (tx, _rx) = mpsc::channel(4);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("overloaded"));
    srv.await.expect("join");

    let secret = "sk-ant-never-leak-key";
    let unauth = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"invalid x-api-key\"}}".to_vec();
    let (ep, _, srv) =
        spawn_single_response_server("/v1/messages", vec![unauth], false, None).await;
    let provider = AnthropicProvider::with_timeout(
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

    let eof = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cut\"}}\n\n".to_vec();
    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![eof], false, None).await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
        .expect("build");
    let (tx, _rx) = mpsc::channel(4);
    let err = provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unexpected EOF"));
    srv.await.expect("join");

    let big = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"12345678901234567890\"}}\n\n".to_vec();
    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![big], false, None).await;
    let provider =
        AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 32).expect("build");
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
        "/v1/messages",
        vec![header.clone()],
        true,
        Some(Arc::clone(&release_timeout)),
    )
    .await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_millis(80), 64 * 1024)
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
    let first = b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".to_vec();
    let (ep, _, srv) = spawn_single_response_server(
        "/v1/messages",
        vec![header, first],
        true,
        Some(Arc::clone(&release_cancel)),
    )
    .await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(10), 64 * 1024)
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
async fn streams_and_replays_signed_anthropic_thinking_while_omitting_unsigned_thoughts() {
    let req = CompletionRequest {
        model: "claude-sonnet-4".to_string(),
        system_prompt: "stable".to_string(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: Some(ReasoningEffort::Medium),
        messages: vec![
            Message::User {
                content: "step 1".to_string(),
            },
            Message::Assistant {
                content: "using tool".to_string(),
                thinking_blocks: vec![
                    ThinkingBlock::Thinking {
                        text: "plan first".to_string(),
                        signature: Some("sig-valid-123".to_string()),
                    },
                    ThinkingBlock::Redacted {
                        data: "opaque-blob".to_string(),
                    },
                ],
                tool_calls: vec![],
            },
            Message::User {
                content: "step 2".to_string(),
            },
            Message::Assistant {
                content: "cross-provider reply".to_string(),
                thinking_blocks: vec![ThinkingBlock::Thinking {
                    text: "openai thought without signature".to_string(),
                    signature: None,
                }],
                tool_calls: vec![],
            },
            Message::User {
                content: "step 3".to_string(),
            },
        ],
    };

    let wire = build_wire_request(&req).expect("wire request");
    let body = serde_json::to_value(&wire).expect("json");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 4096);
    assert!(body["max_tokens"].as_u64().expect("max_tokens") > 4096);

    let msg1_blocks = body["messages"][1]["content"].as_array().expect("msg1");
    assert_eq!(msg1_blocks[0]["type"], "thinking");
    assert_eq!(msg1_blocks[0]["thinking"], "plan first");
    assert_eq!(msg1_blocks[0]["signature"], "sig-valid-123");
    assert_eq!(msg1_blocks[1]["type"], "redacted_thinking");
    assert_eq!(msg1_blocks[1]["data"], "opaque-blob");
    assert_eq!(msg1_blocks[2]["type"], "text");

    let msg3_blocks = body["messages"][3]["content"].as_array().expect("msg3");
    assert_eq!(msg3_blocks.len(), 1);
    assert_eq!(msg3_blocks[0]["type"], "text");

    let sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"analyze \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_part1\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"enc_blob\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![sse], false, None).await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
        .expect("provider");
    let (tx, mut rx) = mpsc::channel(16);
    provider
        .stream_completion(req, tx, CancellationToken::new())
        .await
        .expect("stream");
    srv.await.expect("join");

    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert_eq!(
        events,
        vec![
            ProviderEvent::ThinkingDelta("analyze ".to_string()),
            ProviderEvent::TextDelta("answer".to_string()),
            ProviderEvent::ThinkingBlock(ThinkingBlock::Thinking {
                text: "analyze ".to_string(),
                signature: Some("sig_part1".to_string()),
            }),
            ProviderEvent::ThinkingBlock(ThinkingBlock::Redacted {
                data: "enc_blob".to_string(),
            }),
        ]
    );
}

#[tokio::test]
async fn preserves_redacted_before_thinking_and_multiple_thinking_blocks_without_concatenation() {
    let redacted_first_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"enc_first\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"after redaction\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_after\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_r1\",\"name\":\"read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (ep, _, srv) =
        spawn_single_response_server("/v1/messages", vec![redacted_first_sse], false, None).await;
    let provider =
        AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024).expect("p");
    let (tx, mut rx) = mpsc::channel(16);
    provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .expect("stream redacted-first");
    srv.await.expect("join");

    let mut streamed_blocks = Vec::new();
    let mut streamed_calls = Vec::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            ProviderEvent::ThinkingBlock(b) => streamed_blocks.push(b),
            ProviderEvent::ToolCall(tc) => streamed_calls.push(tc),
            _ => {}
        }
    }
    assert_eq!(
        streamed_blocks,
        vec![
            ThinkingBlock::Redacted {
                data: "enc_first".to_string(),
            },
            ThinkingBlock::Thinking {
                text: "after redaction".to_string(),
                signature: Some("sig_after".to_string()),
            },
        ]
    );
    assert_eq!(streamed_calls.len(), 1);

    let replay_redacted_first = CompletionRequest {
        model: "claude-sonnet-4".to_string(),
        system_prompt: "stable".to_string(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: Some(ReasoningEffort::Medium),
        messages: vec![
            Message::User {
                content: "inspect".to_string(),
            },
            Message::Assistant {
                content: String::new(),
                thinking_blocks: streamed_blocks,
                tool_calls: streamed_calls,
            },
            Message::Tool {
                tool_call_id: ToolCallId::parse("toolu_r1").expect("id"),
                ok: true,
                content: "1| ok\n".to_string(),
            },
        ],
    };
    let wire_rf = build_wire_request(&replay_redacted_first).expect("wire rf");
    let json_rf = serde_json::to_value(&wire_rf).expect("json rf");
    let blocks_rf = json_rf["messages"][1]["content"]
        .as_array()
        .expect("assistant blocks");
    assert_eq!(blocks_rf.len(), 3);
    assert_eq!(blocks_rf[0]["type"], "redacted_thinking");
    assert_eq!(blocks_rf[0]["data"], "enc_first");
    assert_eq!(blocks_rf[1]["type"], "thinking");
    assert_eq!(blocks_rf[1]["thinking"], "after redaction");
    assert_eq!(blocks_rf[1]["signature"], "sig_after");
    assert_eq!(blocks_rf[2]["type"], "tool_use");

    let multi_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"first \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"thought\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_1a\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"_1b\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"mid_blob\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"second thought\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_2\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (ep, _, srv) =
        spawn_single_response_server("/v1/messages", vec![multi_sse], false, None).await;
    let provider =
        AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024).expect("p");
    let (tx, mut rx) = mpsc::channel(16);
    provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .expect("stream multi-block");
    srv.await.expect("join");

    let mut deltas = Vec::new();
    let mut blocks = Vec::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            ProviderEvent::ThinkingDelta(d) => deltas.push(d),
            ProviderEvent::ThinkingBlock(b) => blocks.push(b),
            _ => {}
        }
    }
    assert_eq!(deltas, vec!["first ", "thought", "second thought"]);
    assert_eq!(
        blocks,
        vec![
            ThinkingBlock::Thinking {
                text: "first thought".to_string(),
                signature: Some("sig_1a_1b".to_string()),
            },
            ThinkingBlock::Redacted {
                data: "mid_blob".to_string(),
            },
            ThinkingBlock::Thinking {
                text: "second thought".to_string(),
                signature: Some("sig_2".to_string()),
            },
        ]
    );

    let replay_multi = CompletionRequest {
        model: "claude-sonnet-4".to_string(),
        system_prompt: "stable".to_string(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: Some(ReasoningEffort::Medium),
        messages: vec![
            Message::User {
                content: "step 1".to_string(),
            },
            Message::Assistant {
                content: "reply".to_string(),
                thinking_blocks: blocks,
                tool_calls: Vec::new(),
            },
            Message::User {
                content: "step 2".to_string(),
            },
        ],
    };
    let wire_multi = build_wire_request(&replay_multi).expect("wire multi");
    let json_multi = serde_json::to_value(&wire_multi).expect("json multi");
    let out_blocks = json_multi["messages"][1]["content"]
        .as_array()
        .expect("multi blocks");
    assert_eq!(out_blocks.len(), 4);
    assert_eq!(out_blocks[0]["type"], "thinking");
    assert_eq!(out_blocks[0]["thinking"], "first thought");
    assert_eq!(out_blocks[0]["signature"], "sig_1a_1b");
    assert_eq!(out_blocks[1]["type"], "redacted_thinking");
    assert_eq!(out_blocks[1]["data"], "mid_blob");
    assert_eq!(out_blocks[2]["type"], "thinking");
    assert_eq!(out_blocks[2]["thinking"], "second thought");
    assert_eq!(out_blocks[2]["signature"], "sig_2");
    assert_eq!(out_blocks[3]["type"], "text");
}

#[tokio::test]
async fn preserves_signed_empty_thinking_block_for_tool_replay_and_skips_unsigned_empty() {
    let sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_omitted_123\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_empty_t\",\"name\":\"read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![sse], false, None).await;
    let provider =
        AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024).expect("p");
    let (tx, mut rx) = mpsc::channel(16);
    provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .expect("stream empty signed thinking");
    srv.await.expect("join");

    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert_eq!(
        events,
        vec![
            ProviderEvent::ThinkingBlock(ThinkingBlock::Thinking {
                text: String::new(),
                signature: Some("sig_omitted_123".to_string()),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("toolu_empty_t").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"a.rs"}"#.to_string(),
            }),
        ]
    );

    let replay_req = CompletionRequest {
        model: "claude-sonnet-4".to_string(),
        system_prompt: "stable".to_string(),
        tools: tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: Some(ReasoningEffort::Medium),
        messages: vec![
            Message::User {
                content: "inspect".to_string(),
            },
            Message::Assistant {
                content: String::new(),
                thinking_blocks: vec![ThinkingBlock::Thinking {
                    text: String::new(),
                    signature: Some("sig_omitted_123".to_string()),
                }],
                tool_calls: vec![ToolCallRequest {
                    id: ToolCallId::parse("toolu_empty_t").expect("id"),
                    name: "read".to_string(),
                    arguments_json: r#"{"path":"a.rs"}"#.to_string(),
                }],
            },
            Message::Tool {
                tool_call_id: ToolCallId::parse("toolu_empty_t").expect("id"),
                ok: true,
                content: "1| ok\n".to_string(),
            },
        ],
    };
    let wire = build_wire_request(&replay_req).expect("wire");
    let json = serde_json::to_value(&wire).expect("json");
    let blocks = json["messages"][1]["content"]
        .as_array()
        .expect("assistant blocks");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["thinking"], "");
    assert_eq!(blocks[0]["signature"], "sig_omitted_123");
    assert_eq!(blocks[1]["type"], "tool_use");
}

#[tokio::test]
async fn redacts_api_key_echoed_in_in_band_sse_error() {
    let raw_key = "sk-ant-sse-secret-do-not-leak";
    let sse = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
         event: error\n\
         data: {{\"type\":\"error\",\"error\":{{\"type\":\"authentication_error\",\"message\":\"invalid key {raw_key}\"}}}}\n\n"
    )
    .into_bytes();

    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![sse], false, None).await;
    let provider = AnthropicProvider::with_timeout(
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

#[tokio::test]
async fn does_not_follow_http_redirects_or_forward_api_key() {
    let target_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind target");
    let target_addr = target_listener.local_addr().expect("target addr");
    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_hits_clone = Arc::clone(&target_hits);
    let stop_target = Arc::new(Notify::new());
    let stop_target_clone = Arc::clone(&stop_target);

    let target_server = tokio::spawn(async move {
        tokio::select! {
            () = stop_target_clone.notified() => {}
            accepted = target_listener.accept() => {
                if let Ok((mut socket, _)) = accepted {
                    target_hits_clone.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        }
    });

    let redirect_resp = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    let (ep, _, redirect_server) =
        spawn_single_response_server("/v1/messages", vec![redirect_resp], false, None).await;

    let raw_key = "sk-ant-redirect-secret";
    let provider = AnthropicProvider::with_timeout(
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
    assert!(msg.contains("302"), "expected 302 error, got: {msg}");
    assert!(!msg.contains(raw_key));
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);

    stop_target.notify_one();
    target_server.await.expect("join target");
    redirect_server.await.expect("join redirect");
}

#[tokio::test]
async fn decodes_multiline_sse_json_with_bom_and_empty_keepalives() {
    let mut resp =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();
    resp.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    resp.extend_from_slice(
        concat!(
            "event: ping\r",
            "data:\r\r",
            "event: content_block_delta\r",
            "data: {\"index\":0,\r",
            "data: \"delta\":{\"type\":\"text_delta\",\"text\":\"multi\"}}\r\r",
            "event: message_stop\r",
            "data: {\"type\":\"message_stop\"}\r\r"
        )
        .as_bytes(),
    );

    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![resp], false, None).await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
        .expect("build");
    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream_completion(sample_request(), tx, CancellationToken::new())
        .await
        .expect("multiline SSE should succeed");
    assert_eq!(
        rx.recv().await,
        Some(ProviderEvent::TextDelta("multi".to_string()))
    );
    srv.await.expect("join");
}

#[tokio::test]
async fn emits_usage_before_incomplete_or_refusal_errors_including_context_window_exceeded() {
    for reason in ["max_tokens", "refusal", "model_context_window_exceeded"] {
        let sse = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
             event: message_start\n\
             data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":50,\"cache_read_input_tokens\":200,\"cache_creation_input_tokens\":10,\"output_tokens\":1}}}}}}\n\n\
             event: message_delta\n\
             data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}},\"usage\":{{\"output_tokens\":4096}}}}\n\n\
             event: message_stop\n\
             data: {{\"type\":\"message_stop\"}}\n\n"
        )
        .into_bytes();

        let (ep, _, srv) =
            spawn_single_response_server("/v1/messages", vec![sse], false, None).await;
        let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
            .expect("build");
        let (tx, mut rx) = mpsc::channel(8);
        let err = provider
            .stream_completion(sample_request(), tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(&format!("stop_reason={reason}")),
            "unexpected err: {err}"
        );
        assert_eq!(
            rx.recv().await,
            Some(ProviderEvent::Usage(TokenUsage {
                input_tokens: 260,
                output_tokens: 4096,
                cache_read_tokens: 200,
                cache_write_tokens: 10,
            }))
        );
        srv.await.expect("join");
    }
}

#[tokio::test]
async fn closed_event_channel_mid_stream_returns_cancelled_and_skips_finish() {
    let sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"dropped\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let (ep, _, srv) = spawn_single_response_server("/v1/messages", vec![sse], false, None).await;
    let provider = AnthropicProvider::with_timeout(ep, None, Duration::from_secs(5), 64 * 1024)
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

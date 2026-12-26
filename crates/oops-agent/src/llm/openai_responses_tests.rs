use oops_proto::ProviderKind;

use crate::llm::http::test_support::{serve_single_http, sse_response};

use super::*;

#[tokio::test]
async fn streams_output_text_function_call_and_usage() {
    let sse = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Checking\"}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"glob\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":30,\"output_tokens\":12,\"input_tokens_details\":{\"cached_tokens\":16}}}}\n\n",
    );

    let client = test_client(serve_single_http(sse_response(sse)).await);
    let (tx, _rx) = mpsc::channel(32);
    let resp = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    assert_eq!(resp.usage.input_tokens, 30);
    assert_eq!(resp.usage.cache_read_input_tokens, 16);
    assert_eq!(
        resp.message.content,
        vec![
            ContentBlock::Text {
                text: "Checking".into()
            },
            ContentBlock::ToolUse {
                id: ToolCallId::parse("fc_1").unwrap(),
                name: "glob".into(),
                input_json: r#"{"pattern":"*.rs"}"#.into(),
            }
        ]
    );
}

fn test_client(base_url: String) -> OpenAiResponsesClient {
    let cfg = ResolvedProviderConfig {
        profile_name: None,
        provider: ProviderKind::OpenAiResponses,
        base_url,
        model: "gpt-5".into(),
        max_tokens: 1024,
        context_window: 200_000,
        thinking: None,
        api_key: SecretString::new("sk-test"),
        credential_env_vars: Vec::new(),
        max_turns: 50,
        max_retries: 0,
    };
    OpenAiResponsesClient::from_config(&cfg).unwrap()
}

fn simple_req() -> CompletionRequest {
    CompletionRequest {
        system_prompt: "sys".into(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::new(),
        max_tokens: 128,
        thinking: None,
    }
}

#[tokio::test]
async fn rejects_unclosed_function_call_in_responses_stream() {
    let sse = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"read\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
    );
    let client = test_client(serve_single_http(sse_response(sse)).await);
    let (tx, _rx) = mpsc::channel(16);
    let err = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Network(_)));
}

#[tokio::test]
async fn rejects_missing_response_completed_event() {
    let sse = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
    let client = test_client(serve_single_http(sse_response(sse)).await);
    let (tx, _rx) = mpsc::channel(8);
    let err = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Network(_)));
}

#[tokio::test]
async fn accepts_explicit_null_fields_in_responses_events() {
    let sse = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":null}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":null,\"output_tokens\":7,\"input_tokens_details\":{\"cached_tokens\":null}}}}\n\n",
    );
    let client = test_client(serve_single_http(sse_response(sse)).await);
    let (tx, _rx) = mpsc::channel(16);
    let out = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.usage.input_tokens, 0);
    assert_eq!(out.usage.output_tokens, 7);
    assert_eq!(out.usage.cache_read_input_tokens, 0);
    assert_eq!(
        out.message.content,
        vec![ContentBlock::Text { text: "ok".into() }]
    );
}

#[tokio::test]
async fn handles_response_incomplete_reasons_and_preserves_usage() {
    let sse_max = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"cut\"}\n\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":40,\"output_tokens\":128}}}\n\n",
    );
    let client = test_client(serve_single_http(sse_response(sse_max)).await);
    let (tx, _rx) = mpsc::channel(16);
    let out = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.stop_reason, StopReason::MaxTokens);
    assert_eq!(out.usage.input_tokens, 40);
    assert_eq!(out.usage.output_tokens, 128);

    let sse_filter = concat!(
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"},\"usage\":{\"input_tokens\":15,\"output_tokens\":2}}}\n\n",
    );
    let client2 = test_client(serve_single_http(sse_response(sse_filter)).await);
    let out2 = client2
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        out2.stop_reason,
        StopReason::Unknown("content_filter".into())
    );
    assert_eq!(out2.usage.input_tokens, 15);
    assert_eq!(out2.usage.output_tokens, 2);
}

#[tokio::test]
async fn classifies_and_truncates_failed_and_error_events() {
    let huge = "x".repeat(MAX_ERROR_BODY_BYTES + 2048);
    let sse_failed = format!(
        "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"rate_limit_exceeded\",\"message\":\"sk-test {huge}\"}}}}}}\n\n"
    );
    let client = test_client(serve_single_http(sse_response(&sse_failed)).await);
    let (tx, _rx) = mpsc::channel(8);
    let err = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::RateLimited(_)));
    let msg = err.to_string();
    assert!(!msg.contains("sk-test"));
    assert!(msg.contains("[REDACTED]"));
    assert!(msg.len() <= MAX_ERROR_BODY_BYTES + 128);

    let sse_err = "event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"backend crashed\"}\n\n";
    let client2 = test_client(serve_single_http(sse_response(sse_err)).await);
    let err2 = client2
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err2, OopsError::Network(_)));
}

#[test]
fn build_wire_request_maps_thinking_and_preserves_tool_error() {
    let req = CompletionRequest {
        system_prompt: "sys".into(),
        messages: vec![
            Message::user_text("run"),
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: ToolCallId::parse("fc_1").unwrap(),
                    content: "command failed".into(),
                    is_error: true,
                }],
            },
        ],
        tools: Vec::new(),
        max_tokens: 1024,
        thinking: Some(oops_proto::ThinkingConfig {
            budget_tokens: 8192,
        }),
    };

    let wire = build_wire_request("gpt-5", &req).unwrap();
    let json = serde_json::to_value(&wire).unwrap();
    assert_eq!(json["reasoning"]["effort"], "medium");
    assert_eq!(json["input"][1]["output"], "[tool_error]\ncommand failed");

    let low_req = CompletionRequest {
        thinking: Some(oops_proto::ThinkingConfig {
            budget_tokens: 2048,
        }),
        ..req.clone()
    };
    let low = build_wire_request("gpt-5", &low_req).unwrap();
    assert_eq!(
        serde_json::to_value(&low).unwrap()["reasoning"]["effort"],
        "low"
    );

    let high_req = CompletionRequest {
        thinking: Some(oops_proto::ThinkingConfig {
            budget_tokens: 32_768,
        }),
        ..req
    };
    let high = build_wire_request("gpt-5", &high_req).unwrap();
    assert_eq!(
        serde_json::to_value(&high).unwrap()["reasoning"]["effort"],
        "high"
    );
}

#[tokio::test]
async fn backfills_function_call_on_output_item_done_without_added() {
    let sse = concat!(
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_direct\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"lib.rs\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
    );
    let client = test_client(serve_single_http(sse_response(sse)).await);
    let (tx, mut rx) = mpsc::channel(16);
    let out = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        out.message.content,
        vec![ContentBlock::ToolUse {
            id: ToolCallId::parse("fc_direct").unwrap(),
            name: "read".into(),
            input_json: r#"{"path":"lib.rs"}"#.into(),
        }]
    );
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert_eq!(
        events,
        vec![
            Event::ToolCallStarted {
                id: ToolCallId::parse("fc_direct").unwrap(),
                name: "read".into(),
            },
            Event::ToolCallCompleted {
                id: ToolCallId::parse("fc_direct").unwrap(),
                name: "read".into(),
                input_json: r#"{"path":"lib.rs"}"#.into(),
            },
        ]
    );
}

#[tokio::test]
async fn supports_function_call_arguments_done_with_or_without_item_done() {
    let sse_only_arg_done = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_2\",\"name\":\"glob\"}}\n\n",
        "event: response.function_call_arguments.done\n",
        "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"arguments\":\"{\\\"pattern\\\":\\\"*.toml\\\"}\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
    );
    let client1 = test_client(serve_single_http(sse_response(sse_only_arg_done)).await);
    let (tx1, mut rx1) = mpsc::channel(16);
    let out1 = client1
        .stream_completion(&simple_req(), &tx1, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        out1.message.content,
        vec![ContentBlock::ToolUse {
            id: ToolCallId::parse("fc_2").unwrap(),
            name: "glob".into(),
            input_json: r#"{"pattern":"*.toml"}"#.into(),
        }]
    );
    let mut events1 = Vec::new();
    while let Ok(ev) = rx1.try_recv() {
        events1.push(ev);
    }
    assert_eq!(
        events1,
        vec![
            Event::ToolCallStarted {
                id: ToolCallId::parse("fc_2").unwrap(),
                name: "glob".into(),
            },
            Event::ToolCallCompleted {
                id: ToolCallId::parse("fc_2").unwrap(),
                name: "glob".into(),
                input_json: r#"{"pattern":"*.toml"}"#.into(),
            },
        ]
    );

    // 同时出现 arguments.done 与 output_item.done 时不能重复发射 ToolCallCompleted。
    let sse_both = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_3\",\"name\":\"glob\"}}\n\n",
        "event: response.function_call_arguments.done\n",
        "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"arguments\":\"{\\\"pattern\\\":\\\"*.md\\\"}\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_3\",\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*.md\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
    );
    let client2 = test_client(serve_single_http(sse_response(sse_both)).await);
    let (tx2, mut rx2) = mpsc::channel(16);
    let _ = client2
        .stream_completion(&simple_req(), &tx2, CancellationToken::new())
        .await
        .unwrap();
    let mut completed_count = 0usize;
    while let Ok(ev) = rx2.try_recv() {
        if matches!(ev, Event::ToolCallCompleted { .. }) {
            completed_count += 1;
        }
    }
    assert_eq!(completed_count, 1);
}

#[tokio::test]
async fn preserves_alternation_on_unsigned_thinking_and_backfills_late_call_id() {
    let mut req = simple_req();
    req.messages = vec![
        Message::user_text("first question"),
        Message::assistant(vec![ContentBlock::Thinking {
            text: "internal reasoning only".into(),
            signature: None,
        }]),
        Message::user_text("second question"),
    ];
    let wire = serde_json::to_value(build_wire_request("gpt-5", &req).unwrap()).unwrap();
    let input = wire["input"].as_array().unwrap();
    assert_eq!(input.len(), 3, "assistant turn collapsed: {wire}");
    assert_eq!(input[1]["role"], "assistant");

    let sse = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"name\":\"glob\"}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_late_real\",\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
    );
    let client = test_client(serve_single_http(sse_response(sse)).await);
    let (tx, _rx) = mpsc::channel(16);
    let resp = client
        .stream_completion(&simple_req(), &tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        resp.message.content,
        vec![ContentBlock::ToolUse {
            id: ToolCallId::parse("fc_late_real").unwrap(),
            name: "glob".into(),
            input_json: r#"{"pattern":"*.rs"}"#.into(),
        }]
    );
}

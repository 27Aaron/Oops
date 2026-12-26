use oops_proto::ProviderKind;

use crate::llm::http::test_support::{serve_single_http, spawn_mock_server, sse_response};

use super::*;

fn test_config(base_url: String, api_key: &str, max_retries: usize) -> ResolvedProviderConfig {
    ResolvedProviderConfig {
        profile_name: None,
        provider: ProviderKind::Anthropic,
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

fn sample_request() -> CompletionRequest {
    CompletionRequest {
        system_prompt: "You are helpful.".into(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::new(),
        max_tokens: 1024,
        thinking: None,
    }
}

#[tokio::test]
async fn streams_thinking_text_tool_use_and_usage() {
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":3}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"step 1\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig123\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"world\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.rs\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let url = spawn_mock_server(move |req, _| {
        assert!(req.starts_with("POST /v1/messages HTTP/1.1"));
        assert!(req.to_ascii_lowercase().contains("x-api-key: secret-key"));
        assert!(
            req.to_ascii_lowercase()
                .contains("anthropic-version: 2023-06-01")
        );
        let body = sse_response(sse);
        async move { body }
    })
    .await;

    let client = AnthropicClient::from_config(&test_config(url, "secret-key", 0)).unwrap();
    let (tx, mut rx) = mpsc::channel(64);

    let resp = client
        .stream_completion(&sample_request(), &tx, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(resp.stop_reason, StopReason::ToolUse);
    assert_eq!(
        resp.usage,
        TokenUsage {
            input_tokens: 20,
            output_tokens: 20,
            cache_read_input_tokens: 5,
            cache_creation_input_tokens: 3,
        }
    );
    assert_eq!(
        resp.message.content,
        vec![
            ContentBlock::Thinking {
                text: "step 1".into(),
                signature: Some("sig123".into()),
            },
            ContentBlock::Text {
                text: "Hello world".into(),
            },
            ContentBlock::ToolUse {
                id: ToolCallId::parse("toolu_1").unwrap(),
                name: "read".into(),
                input_json: r#"{"path":"a.rs"}"#.into(),
            },
        ]
    );

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert!(events.contains(&Event::TextDelta {
        text: "Hello ".into()
    }));
    assert!(events.contains(&Event::ToolCallCompleted {
        id: ToolCallId::parse("toolu_1").unwrap(),
        name: "read".into(),
        input_json: r#"{"path":"a.rs"}"#.into(),
    }));
}

#[tokio::test]
async fn rejects_empty_or_whitespace_tool_use_id_in_stream() {
    let sse = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"   \",\"name\":\"read\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let url = serve_single_http(sse_response(sse)).await;
    let client = AnthropicClient::from_config(&test_config(url, "sk-test", 0)).unwrap();
    let (tx, _rx) = mpsc::channel(16);
    let err = client
        .stream_completion(&sample_request(), &tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Protocol(_)));
}

#[tokio::test]
async fn rejects_truncated_stream_missing_message_stop() {
    let sse = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hi\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    );
    let url = serve_single_http(sse_response(sse)).await;

    let client = AnthropicClient::from_config(&test_config(url, "sk-test", 0)).unwrap();
    let (tx, _rx) = mpsc::channel(16);
    let err = client
        .stream_completion(&sample_request(), &tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Network(_)));
}

#[tokio::test]
async fn rejects_invalid_or_null_tool_input_json() {
    let sse = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"null\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let url = serve_single_http(sse_response(sse)).await;

    let client = AnthropicClient::from_config(&test_config(url, "sk-test", 0)).unwrap();
    let (tx, _rx) = mpsc::channel(16);
    let err = client
        .stream_completion(&sample_request(), &tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Protocol(_)));
}

#[test]
fn build_wire_request_filters_unsigned_thinking_and_empty_blocks() {
    let req = CompletionRequest {
        system_prompt: "sys".into(),
        messages: vec![
            Message::user_text("hi"),
            // 仅含无签名思考和空文本的 assistant 消息会被整体跳过。
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "unsigned".into(),
                    signature: None,
                },
                ContentBlock::Thinking {
                    text: "empty-sig".into(),
                    signature: Some(String::new()),
                },
                ContentBlock::Text {
                    text: String::new(),
                },
            ]),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "signed".into(),
                    signature: Some("sig_ok".into()),
                },
                ContentBlock::Text {
                    text: String::new(),
                },
                ContentBlock::Text {
                    text: "answer".into(),
                },
            ]),
        ],
        tools: Vec::new(),
        max_tokens: 256,
        thinking: None,
    };

    let wire = build_wire_request("claude-test", &req).unwrap();
    let json = serde_json::to_value(&wire).unwrap();
    let msgs = json["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    let assistant_blocks = msgs[1]["content"].as_array().unwrap();
    assert_eq!(assistant_blocks.len(), 2);
    assert_eq!(assistant_blocks[0]["type"], "thinking");
    assert_eq!(assistant_blocks[0]["signature"], "sig_ok");
    assert_eq!(assistant_blocks[1]["type"], "text");
    assert_eq!(assistant_blocks[1]["text"], "answer");

    // 若无签名思考块夹在两轮 user 之间，过滤后仍必须补齐占位 assistant 以维持 user/assistant 交替。
    let resumed_req = CompletionRequest {
        system_prompt: "sys".into(),
        messages: vec![
            Message::user_text("u1"),
            Message::assistant(vec![ContentBlock::Thinking {
                text: "from-openai".into(),
                signature: None,
            }]),
            Message::user_text("u2"),
        ],
        tools: Vec::new(),
        max_tokens: 256,
        thinking: None,
    };
    let resumed_json =
        serde_json::to_value(build_wire_request("claude-test", &resumed_req).unwrap()).unwrap();
    let resumed_msgs = resumed_json["messages"].as_array().unwrap();
    assert_eq!(resumed_msgs.len(), 3);
    assert_eq!(resumed_msgs[0]["role"], "user");
    assert_eq!(resumed_msgs[1]["role"], "assistant");
    assert_eq!(resumed_msgs[2]["role"], "user");
}

#[test]
fn build_wire_request_adds_bounded_cache_control_breakpoints() {
    let req = CompletionRequest {
        system_prompt: "You are oops.".into(),
        messages: vec![
            Message::user_text("turn 1"),
            Message::assistant(vec![ContentBlock::Text {
                text: "reply 1".into(),
            }]),
            Message::user_text("turn 2"),
            Message::assistant(vec![ContentBlock::Text {
                text: "reply 2".into(),
            }]),
            Message::user_text("turn 3"),
        ],
        tools: vec![
            ToolSpec {
                name: "read".into(),
                description: "read file".into(),
                input_schema_json: r#"{"type":"object"}"#.into(),
            },
            ToolSpec {
                name: "write".into(),
                description: "write file".into(),
                input_schema_json: r#"{"type":"object"}"#.into(),
            },
        ],
        max_tokens: 512,
        thinking: None,
    };

    let wire = build_wire_request("claude-sonnet", &req).unwrap();
    let json = serde_json::to_value(&wire).unwrap();

    assert_eq!(json["system"][0]["type"], "text");
    assert_eq!(json["system"][0]["cache_control"]["type"], "ephemeral");

    assert!(json["tools"][0].get("cache_control").is_none());
    assert_eq!(json["tools"][1]["cache_control"]["type"], "ephemeral");

    assert!(
        json["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
    assert_eq!(
        json["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        json["messages"][4]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );

    fn count_cache_controls(val: &Value) -> usize {
        match val {
            Value::Object(map) => {
                let here = usize::from(map.contains_key("cache_control"));
                here + map.values().map(count_cache_controls).sum::<usize>()
            }
            Value::Array(arr) => arr.iter().map(count_cache_controls).sum(),
            _ => 0,
        }
    }
    assert_eq!(count_cache_controls(&json), 4);
}

#[test]
fn apply_usage_normalizes_total_input_without_double_counting() {
    let mut acc = StreamAccumulator::default();
    acc.apply_usage(WireUsage {
        input_tokens: Some(100),
        output_tokens: Some(5),
        cache_read_input_tokens: Some(400),
        cache_creation_input_tokens: Some(50),
    });
    assert_eq!(acc.usage.input_tokens, 550);
    assert_eq!(acc.usage.cache_read_input_tokens, 400);
    assert_eq!(acc.usage.cache_creation_input_tokens, 50);

    // message_delta 仅更新 output_tokens 时不得重复叠加缓存 token。
    acc.apply_usage(WireUsage {
        input_tokens: None,
        output_tokens: Some(80),
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
    });
    assert_eq!(acc.usage.input_tokens, 550);
    assert_eq!(acc.usage.output_tokens, 80);

    // message_delta 若更新原始 input_tokens，应基于原始字段重新求和。
    acc.apply_usage(WireUsage {
        input_tokens: Some(120),
        output_tokens: Some(90),
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
    });
    assert_eq!(acc.usage.input_tokens, 570);
    assert_eq!(acc.usage.output_tokens, 90);
}

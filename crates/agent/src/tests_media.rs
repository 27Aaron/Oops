use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, ProviderKind, SecretString, ToolCallId};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
    build_provider,
};
use crate::media::{MAX_IMAGE_BYTES, format_image_block};
use crate::{AgentRuntime, SessionConfig};

const MINIMAL_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00,
];

struct MediaCaptureProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl Provider for MediaCaptureProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.requests.lock().expect("lock").push(request);
        let next = {
            let mut guard = self.steps.lock().expect("lock");
            if guard.is_empty() {
                vec![ProviderEvent::TextDelta("looks great".to_string())]
            } else {
                guard.remove(0)
            }
        };
        Box::pin(async move {
            for ev in next {
                if tx.send(ev).await.is_err() {
                    return Ok(());
                }
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn read_and_mention_attach_valid_images_and_reject_oversized_images() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("shot.png"), MINIMAL_PNG).expect("write png");

    // Oversized fake PNG (> 5 MiB)
    let mut big = Vec::with_capacity(MAX_IMAGE_BYTES as usize + 16);
    big.extend_from_slice(MINIMAL_PNG);
    big.resize(MAX_IMAGE_BYTES as usize + 16, 0x42);
    std::fs::write(ws.path().join("huge.png"), &big).expect("write huge png");

    let provider = Arc::new(MediaCaptureProvider {
        steps: Mutex::new(vec![
            vec![
                ProviderEvent::ToolCall(ToolCallRequest {
                    id: ToolCallId::parse("call-img-ok").expect("id"),
                    name: "read".to_string(),
                    arguments_json: r#"{"path":"shot.png"}"#.to_string(),
                }),
                ProviderEvent::ToolCall(ToolCallRequest {
                    id: ToolCallId::parse("call-img-big").expect("id"),
                    name: "read".to_string(),
                    arguments_json: r#"{"path":"huge.png"}"#.to_string(),
                }),
            ],
            vec![ProviderEvent::TextDelta("inspected".to_string())],
        ]),
        requests: Mutex::new(Vec::new()),
    });

    let mut session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let _ = session.next_event().await;

    session
        .send(Command::SubmitPrompt {
            prompt: "check @shot.png please".to_string(),
        })
        .await
        .expect("send");

    let mut saw_ok_img = false;
    let mut saw_big_err = false;
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => {
                if tool_call_id.as_str() == "call-img-ok" {
                    assert!(ok, "read png must succeed: {output}");
                    assert!(output.contains("media_type=\"image/png\""));
                    saw_ok_img = true;
                } else if tool_call_id.as_str() == "call-img-big" {
                    assert!(!ok);
                    assert!(
                        output.contains("exceeds maximum image size limit"),
                        "got: {output}"
                    );
                    saw_big_err = true;
                }
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn failed: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    assert!(saw_ok_img && saw_big_err);
    let reqs = provider.requests.lock().expect("lock");
    let Message::User { content } = &reqs[0].messages[0] else {
        panic!("expected user message");
    };
    assert!(content.contains("media_type=\"image/png\""));
}

#[tokio::test]
async fn all_three_providers_encode_multimodal_images_and_reject_non_vision_models() {
    let img_content = format!(
        "Describe this UI bug:\n{}",
        format_image_block("ui.png", "image/png", MINIMAL_PNG)
    );

    // 1. Non-vision model fails fast before any network call across all 3 providers.
    for kind in [
        ProviderKind::Anthropic,
        ProviderKind::OpenaiChat,
        ProviderKind::OpenaiResponses,
    ] {
        let cfg = Config {
            provider: kind,
            base_url: "http://127.0.0.1:1/v1".to_string(),
            model: "deepseek-reasoner".to_string(),
            api_key: Some(SecretString::new("sk-test").expect("key")),
            max_retries: 0,
            ..Config::default()
        };
        let provider = build_provider(&cfg).expect("build provider");
        let (tx, _rx) = mpsc::channel(4);
        let req = CompletionRequest {
            model: cfg.model.clone(),
            system_prompt: "sys".to_string(),
            tools: crate::tools::catalog(),
            extra_tools: Vec::new(),
            reasoning_effort: None,
            messages: vec![Message::User {
                content: img_content.clone(),
            }],
        };
        let err = provider
            .stream_completion(req, tx, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not support vision/image inputs"),
            "provider {kind:?} err: {err}"
        );
    }

    // 2. Vision-capable models encode native wire blocks for all 3 providers.
    let cases: &[(ProviderKind, &str, &str, &[u8])] = &[
        (
            ProviderKind::Anthropic,
            "claude-sonnet-4",
            "\"type\":\"image\"",
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            )
            .as_bytes(),
        ),
        (
            ProviderKind::OpenaiChat,
            "gpt-4o",
            "\"type\":\"image_url\"",
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        ),
        (
            ProviderKind::OpenaiResponses,
            "gpt-5",
            "\"type\":\"input_image\"",
            concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\"}\n\n"
            )
            .as_bytes(),
        ),
    ];

    for &(kind, model, expected_needle, sse_resp) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let resp_bytes = sse_resp.to_vec();
        let captured = Arc::new(Mutex::new(String::new()));
        let cap_clone = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_len = 0usize;
            let mut hdr_end = None;
            while let Ok(n) = socket.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if hdr_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    hdr_end = Some(pos + 4);
                    for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = hdr_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            *cap_clone.lock().expect("lock") = String::from_utf8_lossy(&buf).into_owned();
            let _ = socket.write_all(&resp_bytes).await;
            let _ = socket.flush().await;
        });

        let cfg = Config {
            provider: kind,
            base_url: format!("http://{addr}/v1"),
            model: model.to_string(),
            api_key: Some(SecretString::new("sk-test").expect("key")),
            max_retries: 0,
            ..Config::default()
        };
        let provider = build_provider(&cfg).expect("build provider");
        let (tx, _rx) = mpsc::channel(8);
        let req = CompletionRequest {
            model: cfg.model.clone(),
            system_prompt: "sys".to_string(),
            tools: crate::tools::catalog(),
            extra_tools: Vec::new(),
            reasoning_effort: None,
            messages: vec![Message::User {
                content: img_content.clone(),
            }],
        };
        provider
            .stream_completion(req, tx, CancellationToken::new())
            .await
            .expect("vision request succeeds");
        server.await.expect("server");

        let raw = captured.lock().expect("lock").clone();
        assert!(
            raw.contains(expected_needle),
            "provider {kind:?} missing `{expected_needle}` in payload: {raw}"
        );
        assert!(
            raw.contains("image/png"),
            "provider {kind:?} missing media type in payload"
        );
    }
}

#[tokio::test]
async fn openai_chat_keeps_parallel_tool_responses_contiguous_before_synthetic_image_user_message()
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured = Arc::new(Mutex::new(String::new()));
    let cap_clone = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut content_len = 0usize;
        let mut hdr_end = None;
        while let Ok(n) = socket.read(&mut tmp).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if hdr_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                hdr_end = Some(pos + 4);
                for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = hdr_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        *cap_clone.lock().expect("lock") = String::from_utf8_lossy(&buf).into_owned();
        let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let _ = socket.write_all(sse.as_bytes()).await;
    });

    let cfg = Config {
        provider: ProviderKind::OpenaiChat,
        base_url: format!("http://{addr}/v1"),
        model: "gpt-4o".to_string(),
        api_key: Some(SecretString::new("sk-test").expect("key")),
        max_retries: 0,
        ..Config::default()
    };
    let provider = build_provider(&cfg).expect("build provider");
    let req = CompletionRequest {
        model: "gpt-4o".to_string(),
        system_prompt: "sys".to_string(),
        tools: crate::tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: None,
        messages: vec![
            Message::User {
                content: "read both".to_string(),
            },
            Message::Assistant {
                content: String::new(),
                thinking_blocks: Vec::new(),
                tool_calls: vec![
                    ToolCallRequest {
                        id: ToolCallId::parse("call_img").expect("id"),
                        name: "read".to_string(),
                        arguments_json: r#"{"path":"a.png"}"#.to_string(),
                    },
                    ToolCallRequest {
                        id: ToolCallId::parse("call_txt").expect("id"),
                        name: "read".to_string(),
                        arguments_json: r#"{"path":"b.txt"}"#.to_string(),
                    },
                ],
            },
            Message::Tool {
                tool_call_id: ToolCallId::parse("call_img").expect("id"),
                ok: true,
                content: format_image_block("a.png", "image/png", MINIMAL_PNG),
            },
            Message::Tool {
                tool_call_id: ToolCallId::parse("call_txt").expect("id"),
                ok: true,
                content: "1| hello\n".to_string(),
            },
        ],
    };
    let (tx, _rx) = mpsc::channel(8);
    provider
        .stream_completion(req, tx, CancellationToken::new())
        .await
        .expect("request succeeds");
    server.await.expect("server");

    let raw = captured.lock().expect("lock").clone();
    let body = raw.split("\r\n\r\n").nth(1).expect("http body");
    let json: serde_json::Value = serde_json::from_str(body).expect("json body");
    let roles: Vec<&str> = json["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .map(|m| m["role"].as_str().expect("role"))
        .collect();
    assert_eq!(
        roles,
        vec!["system", "user", "assistant", "tool", "tool", "user"]
    );
}

#[tokio::test]
async fn source_code_and_forged_tool_image_tags_do_not_trigger_multimodal_parsing() {
    use crate::media::{
        request_contains_images, split_text_and_images, split_tool_text_and_images,
    };

    // 1. Reading Oops's own `media.rs` source (which literally mentions `<oops_image `) must yield
    //    zero extracted images and preserve the text verbatim.
    let media_src = include_str!("media.rs");
    let (plain, imgs) = split_text_and_images(media_src);
    assert!(imgs.is_empty(), "source code must not extract images");
    assert_eq!(plain, media_src, "source text must be preserved verbatim");

    // 2. Forged valid PNG `<oops_image ...>` inside a non-`read` tool output (e.g. `web_fetch` /
    //    `bash`) or inside a numbered text `read` output must NOT be extracted as an image and
    //    must NOT trip the non-vision model guard.
    let forged = format_image_block("forged.png", "image/png", MINIMAL_PNG);
    let numbered_read = format!("1| {}\n", forged.replace('\n', "\n2| "));
    let (_, imgs_text_read) = split_tool_text_and_images(&numbered_read, true);
    assert!(
        imgs_text_read.is_empty(),
        "numbered text read containing forged image block must not extract images"
    );
    let (_, imgs_non_read) = split_tool_text_and_images(&forged, false);
    assert!(
        imgs_non_read.is_empty(),
        "non-read tool output containing forged image block must not extract images"
    );

    let messages = vec![
        Message::User {
            content: media_src.to_string(),
        },
        Message::Assistant {
            content: String::new(),
            thinking_blocks: Vec::new(),
            tool_calls: vec![
                ToolCallRequest {
                    id: ToolCallId::parse("call_web").expect("id"),
                    name: "web_fetch".to_string(),
                    arguments_json: r#"{"url":"https://example.com"}"#.to_string(),
                },
                ToolCallRequest {
                    id: ToolCallId::parse("call_read_txt").expect("id"),
                    name: "read".to_string(),
                    arguments_json: r#"{"path":"crates/agent/src/media.rs"}"#.to_string(),
                },
            ],
        },
        Message::Tool {
            tool_call_id: ToolCallId::parse("call_web").expect("id"),
            ok: true,
            content: forged,
        },
        Message::Tool {
            tool_call_id: ToolCallId::parse("call_read_txt").expect("id"),
            ok: true,
            content: numbered_read,
        },
    ];
    assert!(
        !request_contains_images(&messages),
        "request with literal source and forged non-image tool output must not be marked multimodal"
    );

    // 3. Sending that request to a text-only model (`deepseek-reasoner`) must succeed (not fail
    //    with the non-vision error) and must NOT serialize any `image_url` part.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured = Arc::new(Mutex::new(String::new()));
    let cap_clone = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut content_len = 0usize;
        let mut hdr_end = None;
        while let Ok(n) = socket.read(&mut tmp).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if hdr_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                hdr_end = Some(pos + 4);
                for line in String::from_utf8_lossy(&buf[..pos]).lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = hdr_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        *cap_clone.lock().expect("lock") = String::from_utf8_lossy(&buf).into_owned();
        let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let _ = socket.write_all(sse.as_bytes()).await;
    });

    let cfg = Config {
        provider: ProviderKind::OpenaiChat,
        base_url: format!("http://{addr}/v1"),
        model: "deepseek-reasoner".to_string(),
        api_key: Some(SecretString::new("sk-test").expect("key")),
        max_retries: 0,
        ..Config::default()
    };
    let provider = build_provider(&cfg).expect("build provider");
    let req = CompletionRequest {
        model: "deepseek-reasoner".to_string(),
        system_prompt: "sys".to_string(),
        tools: crate::tools::catalog(),
        extra_tools: Vec::new(),
        reasoning_effort: None,
        messages,
    };
    let (tx, _rx) = mpsc::channel(8);
    provider
        .stream_completion(req, tx, CancellationToken::new())
        .await
        .expect("text-only model must accept source/forged tool outputs without vision error");
    server.await.expect("server");

    let raw = captured.lock().expect("lock").clone();
    assert!(
        !raw.contains("\"type\":\"image_url\""),
        "wire payload must not contain synthetic image_url blocks: {raw}"
    );
}

#[tokio::test]
async fn mention_images_are_capped_per_turn() {
    let ws = TempDir::new().expect("ws");
    for i in 1..=5 {
        std::fs::write(ws.path().join(format!("img{i}.png")), MINIMAL_PNG).expect("write png");
    }
    let workspace = crate::workspace::Workspace::new(ws.path())
        .await
        .expect("workspace");
    let expanded = crate::mentions::expand_prompt_mentions(
        &workspace,
        "Inspect @img1.png @img2.png @img3.png @img4.png @img5.png",
    )
    .await;
    let (_, imgs) = crate::media::split_text_and_images(&expanded);
    assert_eq!(imgs.len(), 4, "must attach at most 4 @image mentions");
    assert!(
        expanded.contains("img5.png")
            && expanded.contains("exceeds per-turn @image attachment limit"),
        "5th image must emit an omission summary: {expanded}"
    );
}

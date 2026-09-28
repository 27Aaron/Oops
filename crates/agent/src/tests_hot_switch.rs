mod factory;

use std::sync::{Arc, Mutex};

use oops_proto::{
    Command, Config, ConfigLayer, Event, ProviderKind, ProviderProfileLayer, SecretString,
    ThinkingBlock,
};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::{AgentRuntime, SessionConfig, inspect_session, journal_path};

struct CaptureProvider {
    emit_signed_thinking: bool,
    seen: Mutex<Vec<CompletionRequest>>,
}

impl CaptureProvider {
    fn new(emit_signed_thinking: bool) -> Arc<Self> {
        Arc::new(Self {
            emit_signed_thinking,
            seen: Mutex::new(Vec::new()),
        })
    }
}

impl Provider for CaptureProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.seen.lock().expect("lock").push(request);
        let emit_thinking = self.emit_signed_thinking;
        Box::pin(async move {
            if emit_thinking {
                let _ = tx
                    .send(ProviderEvent::ThinkingDelta("plan".to_string()))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Thinking {
                        text: "plan".to_string(),
                        signature: Some("sig-ant-1".to_string()),
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Redacted {
                        data: "blob-1".to_string(),
                    }))
                    .await;
            }
            let _ = tx.send(ProviderEvent::TextDelta("ok".to_string())).await;
            Ok(())
        })
    }
}

fn multi_provider_config() -> Config {
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        ProviderKind::Anthropic,
        ProviderProfileLayer {
            base_url: Some("https://anthropic.example/v1".to_string()),
            model: Some("claude-sonnet-4".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-ant-hot").expect("secret")),
            reasoning_effort: None,
        },
    );
    providers.insert(
        ProviderKind::OpenaiResponses,
        ProviderProfileLayer {
            base_url: Some("https://openai.example/v1".to_string()),
            model: Some("gpt-5".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-oai-hot").expect("secret")),
            reasoning_effort: None,
        },
    );
    Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        providers,
        ..ConfigLayer::default()
    }])
    .expect("resolve multi-provider config")
}

#[tokio::test]
async fn hot_switch_persists_config_strips_cross_provider_signatures_and_resumes() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let cfg = multi_provider_config();
    assert!(!format!("{cfg:?}").contains("sk-ant-hot"));
    assert!(!format!("{cfg:?}").contains("sk-oai-hot"));

    let p1 = CaptureProvider::new(true);
    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: cfg.clone(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 1".to_string(),
        })
        .await
        .expect("turn 1");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    handle
        .send(Command::SwitchModel {
            model: "claude-opus-4".to_string(),
        })
        .await
        .expect("switch model");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-opus-4".to_string(),
            reasoning_effort: None,
        })
    );

    handle
        .send(Command::SwitchProvider {
            provider: ProviderKind::OpenaiResponses,
            model: None,
        })
        .await
        .expect("switch provider");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::OpenaiResponses,
            model: "gpt-5".to_string(),
            reasoning_effort: None,
        })
    );

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 2".to_string(),
        })
        .await
        .expect("turn 2");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    {
        let seen = p1.seen.lock().expect("lock");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].model, "claude-sonnet-4");
        assert_eq!(seen[1].model, "gpt-5");
        assert_eq!(
            seen[1].messages[1],
            Message::Assistant {
                content: "ok".to_string(),
                thinking_blocks: vec![ThinkingBlock::Thinking {
                    text: "plan".to_string(),
                    signature: None,
                }],
                tool_calls: Vec::new(),
            }
        );
    }

    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(raw.contains("\"type\":\"config_changed\""));
    let summary = inspect_session(sessions.path(), &session_id)
        .await
        .expect("inspect");
    assert_eq!(summary.provider, Some(ProviderKind::OpenaiResponses));
    assert_eq!(summary.model, "gpt-5");

    let p2 = CaptureProvider::new(false);
    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&p2) as Arc<dyn Provider>,
    )
    .await
    .expect("resume");

    let _ = resumed.next_event().await;
    let _ = resumed.next_event().await;
    assert_eq!(
        resumed.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::OpenaiResponses,
            model: "gpt-5".to_string(),
            reasoning_effort: None,
        })
    );
    resumed
        .send(Command::SubmitPrompt {
            prompt: "turn 3".to_string(),
        })
        .await
        .expect("turn 3");
    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed.shutdown().await.expect("shutdown resumed");
    let seen2 = p2.seen.lock().expect("lock");
    assert_eq!(seen2[0].model, "gpt-5");
    assert_eq!(
        seen2[0].messages[1],
        Message::Assistant {
            content: "ok".to_string(),
            thinking_blocks: vec![ThinkingBlock::Thinking {
                text: "plan".to_string(),
                signature: None,
            }],
            tool_calls: Vec::new(),
        }
    );
}

#[tokio::test]
async fn anthropic_empty_signed_thinking_replays_across_tool_step_and_resume() {
    use oops_proto::{HistoryItem, ReasoningEffort};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let step1_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_omitted_42\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_read1\",\"name\":\"read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"note.txt\\\"}\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();
    let final_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);
    let responses = vec![step1_sse, final_sse.clone(), final_sse];
    let server = tokio::spawn(async move {
        for resp in responses {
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
            let raw = String::from_utf8_lossy(&req_buf);
            let body = raw.split_once("\r\n\r\n").expect("http body").1;
            let parsed: serde_json::Value = serde_json::from_str(body).expect("json body");
            captured_clone.lock().expect("lock").push(parsed);
            let _ = socket.write_all(&resp).await;
            let _ = socket.flush().await;
        }
    });

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::write(ws.path().join("note.txt"), "hello world\n").expect("write note");

    let cfg = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        base_url: Some(format!("http://{addr}/v1")),
        model: Some("claude-sonnet-4".to_string()),
        reasoning_effort: Some(ReasoningEffort::Low),
        max_retries: Some(0),
        ..ConfigLayer::default()
    }])
    .expect("resolve config");

    let mut handle = AgentRuntime::start_session(SessionConfig {
        workspace_root: ws.path().to_path_buf(),
        additional_dirs: Vec::new(),
        config: Config {
            permission_mode: oops_proto::PermissionMode::Bypass,
            ..cfg.clone()
        },
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    })
    .await
    .expect("start session");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "read note.txt".to_string(),
        })
        .await
        .expect("submit turn 1");
    while let Some(ev) = handle.next_event().await {
        assert!(!matches!(ev, Event::ThinkingDelta { .. }));
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    let mut resumed = AgentRuntime::start_session(SessionConfig {
        workspace_root: ws.path().to_path_buf(),
        additional_dirs: Vec::new(),
        config: Config {
            permission_mode: oops_proto::PermissionMode::Bypass,
            ..cfg
        },
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: Some(session_id),
        global_instructions_path: None,
    })
    .await
    .expect("resume session");
    let _ = resumed.next_event().await;
    let Some(Event::SessionHistory { items }) = resumed.next_event().await else {
        panic!("expected SessionHistory");
    };
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, HistoryItem::Thinking { .. })),
        "empty signed thinking must not produce blank HistoryItem::Thinking"
    );

    resumed
        .send(Command::SubmitPrompt {
            prompt: "follow up".to_string(),
        })
        .await
        .expect("submit turn 2");
    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed.shutdown().await.expect("shutdown resumed");
    server.await.expect("server join");

    let reqs = captured.lock().expect("lock");
    assert_eq!(reqs.len(), 3);
    for req_idx in [1usize, 2usize] {
        let blocks = reqs[req_idx]["messages"][1]["content"]
            .as_array()
            .expect("assistant blocks");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "");
        assert_eq!(blocks[0]["signature"], "sig_omitted_42");
        assert_eq!(blocks[1]["type"], "tool_use");
    }
}

#[tokio::test]
async fn cross_provider_resume_without_config_changed_strips_thinking_signatures() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let anthropic_cfg = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        model: Some("claude-sonnet-4".to_string()),
        ..ConfigLayer::default()
    }])
    .expect("anthropic cfg");
    let openai_cfg = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::OpenaiResponses),
        model: Some("gpt-5".to_string()),
        ..ConfigLayer::default()
    }])
    .expect("openai cfg");

    let p1 = CaptureProvider::new(true);
    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: anthropic_cfg.clone(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 1 on anthropic".to_string(),
        })
        .await
        .expect("turn 1");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(!raw.contains("\"type\":\"config_changed\""));

    // Resuming on the same provider preserves signatures and redacted blocks.
    let p_same = CaptureProvider::new(false);
    let mut same = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: anthropic_cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id.clone()),
            global_instructions_path: None,
        },
        Arc::clone(&p_same) as Arc<dyn Provider>,
    )
    .await
    .expect("resume same provider");
    let _ = same.next_event().await;
    let _ = same.next_event().await;
    same.send(Command::SubmitPrompt {
        prompt: "turn 2 same provider".to_string(),
    })
    .await
    .expect("turn 2");
    while let Some(ev) = same.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    same.shutdown().await.expect("shutdown same");
    {
        let seen = p_same.seen.lock().expect("lock");
        assert_eq!(
            seen[0].messages[1],
            Message::Assistant {
                content: "ok".to_string(),
                thinking_blocks: vec![
                    ThinkingBlock::Thinking {
                        text: "plan".to_string(),
                        signature: Some("sig-ant-1".to_string()),
                    },
                    ThinkingBlock::Redacted {
                        data: "blob-1".to_string(),
                    },
                ],
                tool_calls: Vec::new(),
            }
        );
    }

    // Resuming on a different provider without a ConfigChanged entry strips provider signatures.
    let p_other = CaptureProvider::new(false);
    let mut other = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: openai_cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&p_other) as Arc<dyn Provider>,
    )
    .await
    .expect("resume other provider");
    let _ = other.next_event().await;
    let _ = other.next_event().await;
    other
        .send(Command::SubmitPrompt {
            prompt: "turn 3 different provider".to_string(),
        })
        .await
        .expect("turn 3");
    while let Some(ev) = other.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    other.shutdown().await.expect("shutdown other");

    let seen_other = p_other.seen.lock().expect("lock");
    assert_eq!(
        seen_other[0].messages[1],
        Message::Assistant {
            content: "ok".to_string(),
            thinking_blocks: vec![ThinkingBlock::Thinking {
                text: "plan".to_string(),
                signature: None,
            }],
            tool_calls: Vec::new(),
        }
    );
}

#[tokio::test]
async fn mention_expanded_turn_keeps_raw_journal_and_strips_affected_signatures_on_resume() {
    use oops_proto::HistoryItem;

    struct NumberedSignedProvider {
        seen: Mutex<Vec<CompletionRequest>>,
        step: Mutex<usize>,
    }

    impl Provider for NumberedSignedProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let n = {
                self.seen.lock().expect("lock").push(request);
                let mut s = self.step.lock().expect("lock");
                *s += 1;
                *s
            };
            Box::pin(async move {
                let thought = format!("thought-{n}");
                let _ = tx.send(ProviderEvent::ThinkingDelta(thought.clone())).await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Thinking {
                        text: thought,
                        signature: Some(format!("sig-{n}")),
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Redacted {
                        data: format!("blob-{n}"),
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::TextDelta(format!("reply-{n}")))
                    .await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(ws.path().join("src/lib.rs"), "pub fn demo() -> u32 { 7 }\n").expect("write");

    let cfg = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        model: Some("claude-sonnet-4".to_string()),
        ..ConfigLayer::default()
    }])
    .expect("resolve config");

    let p1 = Arc::new(NumberedSignedProvider {
        seen: Mutex::new(Vec::new()),
        step: Mutex::new(0),
    });
    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..cfg.clone()
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    for prompt in ["baseline turn", "inspect @src/lib.rs", "follow up"] {
        handle
            .send(Command::SubmitPrompt {
                prompt: prompt.to_string(),
            })
            .await
            .expect("send turn");
        while let Some(ev) = handle.next_event().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
    }
    handle.shutdown().await.expect("shutdown");

    // Live session retains expanded prompt and intact signatures through turn 3.
    {
        let seen = p1.seen.lock().expect("lock");
        assert_eq!(seen.len(), 3);
        assert!(matches!(
            &seen[2].messages[2],
            Message::User { content }
                if content.contains("[Referenced workspace context]")
                    && content.contains("pub fn demo() -> u32 { 7 }")
        ));
        assert_eq!(
            seen[2].messages[3],
            Message::Assistant {
                content: "reply-2".to_string(),
                thinking_blocks: vec![
                    ThinkingBlock::Thinking {
                        text: "thought-2".to_string(),
                        signature: Some("sig-2".to_string()),
                    },
                    ThinkingBlock::Redacted {
                        data: "blob-2".to_string(),
                    },
                ],
                tool_calls: Vec::new(),
            }
        );
    }

    // Journal stores raw prompt without inlined file bytes (ADR-0002 §6) plus metadata flag.
    let raw_journal =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(raw_journal.contains("inspect @src/lib.rs"));
    assert!(raw_journal.contains("\"mentions_expanded\":true"));
    assert!(!raw_journal.contains("pub fn demo() -> u32 { 7 }"));
    assert!(!raw_journal.contains("[Referenced workspace context]"));

    let p2 = Arc::new(NumberedSignedProvider {
        seen: Mutex::new(Vec::new()),
        step: Mutex::new(10),
    });
    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..cfg
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&p2) as Arc<dyn Provider>,
    )
    .await
    .expect("resume");
    let _ = resumed.next_event().await;
    let Some(Event::SessionHistory { items }) = resumed.next_event().await else {
        panic!("expected SessionHistory");
    };
    assert!(items.iter().any(|item| matches!(
        item,
        HistoryItem::User { content } if content == "inspect @src/lib.rs"
    )));

    resumed
        .send(Command::SubmitPrompt {
            prompt: "resumed turn".to_string(),
        })
        .await
        .expect("send turn 4");
    while let Some(ev) = resumed.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed.shutdown().await.expect("shutdown resumed");

    let seen2 = p2.seen.lock().expect("lock");
    assert_eq!(seen2.len(), 1);
    let msgs = &seen2[0].messages;
    // Turn 1 preceded any @path expansion and keeps its signature & redacted block.
    assert_eq!(
        msgs[1],
        Message::Assistant {
            content: "reply-1".to_string(),
            thinking_blocks: vec![
                ThinkingBlock::Thinking {
                    text: "thought-1".to_string(),
                    signature: Some("sig-1".to_string()),
                },
                ThinkingBlock::Redacted {
                    data: "blob-1".to_string(),
                },
            ],
            tool_calls: Vec::new(),
        }
    );
    // Turn 2 replays raw prompt; turn 2 and downstream turn 3 have prefix-bound signatures stripped.
    assert_eq!(
        msgs[2],
        Message::User {
            content: "inspect @src/lib.rs".to_string(),
        }
    );
    assert_eq!(
        msgs[3],
        Message::Assistant {
            content: "reply-2".to_string(),
            thinking_blocks: vec![ThinkingBlock::Thinking {
                text: "thought-2".to_string(),
                signature: None,
            }],
            tool_calls: Vec::new(),
        }
    );
    assert_eq!(
        msgs[5],
        Message::Assistant {
            content: "reply-3".to_string(),
            thinking_blocks: vec![ThinkingBlock::Thinking {
                text: "thought-3".to_string(),
                signature: None,
            }],
            tool_calls: Vec::new(),
        }
    );
}

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use oops_proto::{
    Command, Config, ConfigLayer, Event, ProviderKind, ProviderProfileLayer, SecretString,
    SessionId, TokenUsage,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::{CaptureProvider, multi_provider_config};
use crate::actor::SessionActor;
use crate::journal::SessionJournal;
use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture};
use crate::permission::PermissionGate;
use crate::workspace::Workspace;
use crate::{AgentError, AgentRuntime, CliOverrides, SessionConfig, journal_path};

#[tokio::test]
async fn hot_switch_rebuilds_real_provider_client_and_routes_to_switched_protocol() {
    let ant_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"from-ant\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();
    let oai_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"from-oai\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured_raw: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_raw);
    let server = tokio::spawn(async move {
        for resp in [ant_sse, oai_sse] {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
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
            captured_clone
                .lock()
                .expect("lock")
                .push(String::from_utf8_lossy(&buf).into_owned());
            let _ = socket.write_all(&resp).await;
            let _ = socket.flush().await;
        }
    });

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let mut providers = BTreeMap::new();
    providers.insert(
        ProviderKind::Anthropic,
        ProviderProfileLayer {
            base_url: Some(format!("http://{addr}/anthropic/v1")),
            model: Some("claude-sonnet-4".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-ant-test").expect("secret")),
            reasoning_effort: None,
        },
    );
    providers.insert(
        ProviderKind::OpenaiResponses,
        ProviderProfileLayer {
            base_url: Some(format!("http://{addr}/openai/v1")),
            model: Some("gpt-5".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-oai-test").expect("secret")),
            reasoning_effort: None,
        },
    );
    let cfg = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        max_retries: Some(0),
        providers,
        ..ConfigLayer::default()
    }])
    .expect("resolve");

    let mut handle = AgentRuntime::start_session(SessionConfig {
        workspace_root: ws.path().to_path_buf(),
        additional_dirs: Vec::new(),
        yolo: true,
        config: cfg,
        cli_overrides: CliOverrides::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    })
    .await
    .expect("start real session");
    let _ = handle.next_event().await;

    let mut out1 = String::new();
    handle
        .send(Command::SubmitPrompt {
            prompt: "ping ant".to_string(),
        })
        .await
        .expect("send 1");
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::TextDelta { delta, .. } => out1.push_str(&delta),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    assert_eq!(out1, "from-ant");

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

    let mut out2 = String::new();
    handle
        .send(Command::SubmitPrompt {
            prompt: "ping oai".to_string(),
        })
        .await
        .expect("send 2");
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::TextDelta { delta, .. } => out2.push_str(&delta),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    assert_eq!(out2, "from-oai");

    handle.shutdown().await.expect("shutdown");
    server.await.expect("server join");

    let reqs = captured_raw.lock().expect("lock");
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].starts_with("POST /anthropic/v1/messages "));
    assert!(
        reqs[0]
            .to_ascii_lowercase()
            .contains("x-api-key: sk-ant-test")
    );
    assert!(reqs[1].starts_with("POST /openai/v1/responses "));
    assert!(
        reqs[1]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-oai-test")
    );
    assert!(!reqs[1].contains("sk-ant-test"));
}

#[tokio::test]
async fn hot_switch_rejects_factory_error_invalid_inputs_and_busy_turns_without_persisting() {
    fn failing_factory(_cfg: &Config) -> Result<Arc<dyn Provider>, AgentError> {
        Err(AgentError::Provider {
            message: "factory init failed".to_string(),
        })
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let cfg = multi_provider_config();
    let session_id = SessionId::generate();
    let journal = SessionJournal::create(
        sessions.path(),
        &session_id,
        cfg.provider,
        &cfg.model,
        ws.path(),
    )
    .await
    .expect("create journal");
    let provider = CaptureProvider::new(false);
    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();

    let actor = SessionActor {
        session_id: session_id.clone(),
        nesting_depth: 0,
        config: SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: cfg.clone(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        system_prompt: cfg.system_prompt.clone(),
        session_context_index: None,
        loaded_instruction_dirs: std::collections::HashSet::new(),
        workspace: Workspace::new(ws.path()).await.expect("workspace"),
        permissions: PermissionGate::new(
            oops_proto::PermissionMode::Bypass,
            &oops_proto::PermissionRules::default(),
        ),
        provider: Arc::clone(&provider) as Arc<dyn Provider>,
        provider_factory: Some(failing_factory),
        journal,
        checkpoints: crate::checkpoint::CheckpointStore::open_sync(sessions.path(), &session_id),
        bg_tasks: crate::bg_tasks::BackgroundTaskManager::new(cancel.clone(), mpsc::channel(4).0),
        bg_done_rx: mpsc::channel(4).1,
        mcp: Arc::new(tokio::sync::Mutex::new(crate::mcp::McpManager::new(
            ws.path().to_path_buf(),
            Default::default(),
        ))),
        mcp_tool_defs: Vec::new(),
        compaction_summary: None,
        active_turns: Vec::new(),
        replayed_items: Vec::new(),
        todo_items: Vec::new(),
        resumed_config_notice: None,
        session_usage: TokenUsage::default(),
        latest_context_tokens: 0,
        turn_baseline_context_tokens: None,
        cmd_rx,
        event_tx,
        cancel: cancel.clone(),
    };
    let task = tokio::spawn(actor.run());
    let _ = event_rx.recv().await;

    for (cmd, expected) in [
        (
            Command::SwitchModel {
                model: "   ".to_string(),
            },
            "must not be empty",
        ),
        (
            Command::SwitchProvider {
                provider: ProviderKind::OpenaiResponses,
                model: Some("   ".to_string()),
            },
            "must not be empty",
        ),
        (
            Command::SwitchProvider {
                provider: ProviderKind::OpenaiResponses,
                model: None,
            },
            "factory init failed",
        ),
    ] {
        cmd_tx.send(cmd).await.expect("send switch");
        assert!(matches!(
            event_rx.recv().await,
            Some(Event::CommandRejected { reason }) if reason.contains(expected)
        ));
    }

    cmd_tx
        .send(Command::SubmitPrompt {
            prompt: "still original".to_string(),
        })
        .await
        .expect("send prompt");
    while let Some(ev) = event_rx.recv().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    cancel.cancel();
    task.await.expect("join actor");

    {
        let seen = provider.seen.lock().expect("lock");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].model, "claude-sonnet-4");
    }
    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(!raw.contains("\"type\":\"config_changed\""));

    // Busy-turn SwitchModel / SwitchProvider are rejected and never persist ConfigChanged.
    struct BlockingTurnProvider {
        started: Arc<Notify>,
    }

    impl Provider for BlockingTurnProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                let _ = tx.send(ProviderEvent::TextDelta("busy".to_string())).await;
                started.notify_one();
                cancel.cancelled().await;
                Ok(())
            })
        }
    }

    let started = Arc::new(Notify::new());
    let mut busy_handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: cfg,
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(BlockingTurnProvider {
            started: Arc::clone(&started),
        }),
    )
    .await
    .expect("start busy session");
    let busy_id = busy_handle.session_id().clone();
    let _ = busy_handle.next_event().await;
    busy_handle
        .send(Command::SubmitPrompt {
            prompt: "hold".to_string(),
        })
        .await
        .expect("submit");
    assert!(matches!(
        busy_handle.next_event().await,
        Some(Event::TurnStarted { .. })
    ));
    assert!(matches!(
        busy_handle.next_event().await,
        Some(Event::TextDelta { .. })
    ));
    started.notified().await;

    busy_handle
        .send(Command::SwitchModel {
            model: "claude-opus-4".to_string(),
        })
        .await
        .expect("busy switch model");
    assert!(matches!(
        busy_handle.next_event().await,
        Some(Event::CommandRejected { reason }) if reason.contains("cannot switch model")
    ));
    busy_handle
        .send(Command::SwitchProvider {
            provider: ProviderKind::OpenaiResponses,
            model: None,
        })
        .await
        .expect("busy switch provider");
    assert!(matches!(
        busy_handle.next_event().await,
        Some(Event::CommandRejected { reason }) if reason.contains("cannot switch provider")
    ));

    busy_handle.send(Command::CancelTurn).await.expect("cancel");
    assert!(matches!(
        busy_handle.next_event().await,
        Some(Event::TurnFailed { .. })
    ));
    busy_handle.shutdown().await.expect("shutdown busy");

    let busy_raw =
        std::fs::read_to_string(journal_path(sessions.path(), &busy_id)).expect("busy journal");
    assert!(!busy_raw.contains("\"type\":\"config_changed\""));
}

#[tokio::test]
async fn cross_provider_switch_reencodes_history_without_incompatible_thinking_signatures() {
    let ant_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"private chain\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-ant-only-xyz\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer from ant\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let oai_sse = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"seamless followup\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\"}\n\n"
    )
    .as_bytes()
    .to_vec();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        for resp in [ant_sse, oai_sse] {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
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
            captured_clone
                .lock()
                .expect("lock")
                .push(String::from_utf8_lossy(&buf).into_owned());
            let _ = socket.write_all(&resp).await;
            let _ = socket.flush().await;
        }
    });

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let mut providers = BTreeMap::new();
    providers.insert(
        ProviderKind::Anthropic,
        ProviderProfileLayer {
            base_url: Some(format!("http://{addr}/anthropic/v1")),
            model: Some("claude-sonnet-4".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-ant-test").expect("secret")),
            reasoning_effort: None,
        },
    );
    providers.insert(
        ProviderKind::OpenaiResponses,
        ProviderProfileLayer {
            base_url: Some(format!("http://{addr}/openai/v1")),
            model: Some("gpt-5".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-oai-test").expect("secret")),
            reasoning_effort: None,
        },
    );
    let cfg = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        max_retries: Some(0),
        providers,
        ..ConfigLayer::default()
    }])
    .expect("resolve");

    let mut handle = AgentRuntime::start_session(SessionConfig {
        workspace_root: ws.path().to_path_buf(),
        additional_dirs: Vec::new(),
        yolo: true,
        config: cfg,
        cli_overrides: CliOverrides::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: None,
        global_instructions_path: None,
    })
    .await
    .expect("start session");
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn one".to_string(),
        })
        .await
        .expect("send turn 1");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    handle
        .send(Command::SwitchProvider {
            provider: ProviderKind::OpenaiResponses,
            model: Some("gpt-5".to_string()),
        })
        .await
        .expect("switch provider");
    assert!(matches!(
        handle.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::OpenaiResponses,
            ..
        })
    ));

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn two".to_string(),
        })
        .await
        .expect("send turn 2");
    let mut second_text = String::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::TextDelta { delta, .. } => second_text.push_str(&delta),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("turn 2 failed: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");
    server.await.expect("server");

    assert_eq!(second_text, "seamless followup");
    let reqs = captured.lock().expect("lock");
    assert_eq!(reqs.len(), 2);
    // OpenAI Responses payload preserves prior assistant text while omitting Anthropic thinking signature.
    assert!(reqs[1].contains("answer from ant"));
    assert!(!reqs[1].contains("sig-ant-only-xyz"));
    assert!(!reqs[1].contains("private chain"));
}

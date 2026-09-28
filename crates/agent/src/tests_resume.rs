use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use oops_proto::{
    Command, Config, ConfigLayer, Event, ProtoError, ProviderKind, ProviderProfileLayer,
    SecretString, SessionId, ThinkingBlock,
};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::{
    AgentError, AgentRuntime, CliOverrides, EffortOverride, SessionConfig, journal_path,
    load_config_with,
};

struct RecordingThinkingProvider {
    emit_signed_thinking: bool,
    seen: Mutex<Vec<CompletionRequest>>,
}

impl RecordingThinkingProvider {
    fn new(emit_signed_thinking: bool) -> Arc<Self> {
        Arc::new(Self {
            emit_signed_thinking,
            seen: Mutex::new(Vec::new()),
        })
    }
}

impl Provider for RecordingThinkingProvider {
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
                        signature: Some("sig-ant-resume".to_string()),
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::ThinkingBlock(ThinkingBlock::Redacted {
                        data: "blob-resume".to_string(),
                    }))
                    .await;
            }
            let _ = tx.send(ProviderEvent::TextDelta("ok".to_string())).await;
            Ok(())
        })
    }
}

fn multi_provider_config(active_provider: ProviderKind, model_override: Option<&str>) -> Config {
    let mut providers = BTreeMap::new();
    providers.insert(
        ProviderKind::Anthropic,
        ProviderProfileLayer {
            base_url: Some("https://anthropic.example/v1".to_string()),
            model: Some("claude-sonnet-4".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-ant-resume").expect("secret")),
            reasoning_effort: None,
        },
    );
    providers.insert(
        ProviderKind::OpenaiResponses,
        ProviderProfileLayer {
            base_url: Some("https://openai.example/v1".to_string()),
            model: Some("gpt-5".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-oai-resume").expect("secret")),
            reasoning_effort: None,
        },
    );
    providers.insert(
        ProviderKind::OpenaiChat,
        ProviderProfileLayer {
            base_url: Some("https://chat.example/v1".to_string()),
            model: Some("gpt-4.1".to_string()),
            fast_model: None,
            api_key: Some(SecretString::new("sk-chat-resume").expect("secret")),
            reasoning_effort: None,
        },
    );
    Config::resolve([
        ConfigLayer {
            provider: Some(ProviderKind::OpenaiChat),
            providers,
            ..ConfigLayer::default()
        },
        ConfigLayer {
            provider: Some(active_provider),
            model: model_override.map(ToOwned::to_owned),
            ..ConfigLayer::default()
        },
    ])
    .expect("resolve multi-provider config")
}

#[tokio::test]
async fn resume_respects_cli_provider_and_model_precedence_over_journal_config_changed() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    // Start on OpenaiChat, hot-switch to Anthropic/claude-opus-4, and complete a turn with signed thinking.
    let initial_cfg = multi_provider_config(ProviderKind::OpenaiChat, None);
    let p_init = RecordingThinkingProvider::new(true);
    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: initial_cfg,
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&p_init) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SwitchProvider {
            provider: ProviderKind::Anthropic,
            model: Some("claude-opus-4".to_string()),
        })
        .await
        .expect("switch provider");
    assert_eq!(
        handle.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-opus-4".to_string(),
            reasoning_effort: None,
        })
    );

    handle
        .send(Command::SubmitPrompt {
            prompt: "turn 1 on anthropic".to_string(),
        })
        .await
        .expect("submit turn 1");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    // 1. Explicit CLI --provider + --model win over journal ConfigChanged AND strip cross-provider signatures.
    let p_both = RecordingThinkingProvider::new(false);
    let mut resumed_both = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: multi_provider_config(ProviderKind::OpenaiResponses, Some("gpt-5-cli")),
            cli_overrides: CliOverrides {
                provider: true,
                model: true,
                effort: false,
            },
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id.clone()),
            global_instructions_path: None,
        },
        Arc::clone(&p_both) as Arc<dyn Provider>,
    )
    .await
    .expect("resume both overrides");
    assert!(matches!(
        resumed_both.next_event().await,
        Some(Event::SessionStarted { .. })
    ));
    assert!(matches!(
        resumed_both.next_event().await,
        Some(Event::SessionHistory { .. })
    ));
    resumed_both
        .send(Command::SubmitPrompt {
            prompt: "cli both".to_string(),
        })
        .await
        .expect("send cli both");
    let mut saw_config_updated = false;
    while let Some(ev) = resumed_both.next_event().await {
        if matches!(ev, Event::ConfigUpdated { .. }) {
            saw_config_updated = true;
        }
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed_both.shutdown().await.expect("shutdown both");
    assert!(
        !saw_config_updated,
        "explicit CLI overrides must not be reverted by journal ConfigUpdated"
    );
    {
        let seen = p_both.seen.lock().expect("lock");
        assert_eq!(seen[0].model, "gpt-5-cli");
        assert_eq!(
            seen[0].messages[1],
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

    // 2. Explicit CLI --provider alone (different provider) keeps target provider's model and strips signatures.
    let p_prov = RecordingThinkingProvider::new(false);
    let mut resumed_prov = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: multi_provider_config(ProviderKind::OpenaiResponses, None),
            cli_overrides: CliOverrides {
                provider: true,
                model: false,
                effort: false,
            },
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id.clone()),
            global_instructions_path: None,
        },
        Arc::clone(&p_prov) as Arc<dyn Provider>,
    )
    .await
    .expect("resume provider override");
    let _ = resumed_prov.next_event().await;
    let _ = resumed_prov.next_event().await;
    resumed_prov
        .send(Command::SubmitPrompt {
            prompt: "cli provider only".to_string(),
        })
        .await
        .expect("send");
    while let Some(ev) = resumed_prov.next_event().await {
        assert!(!matches!(ev, Event::ConfigUpdated { .. }));
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed_prov.shutdown().await.expect("shutdown prov");
    {
        let seen = p_prov.seen.lock().expect("lock");
        assert_eq!(seen[0].model, "gpt-5");
        assert_eq!(
            seen[0].messages[1],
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

    // 3. Explicit CLI --provider matching saved provider restores saved journal model and keeps signatures.
    let p_same_prov = RecordingThinkingProvider::new(false);
    let mut resumed_same = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: multi_provider_config(ProviderKind::Anthropic, None),
            cli_overrides: CliOverrides {
                provider: true,
                model: false,
                effort: false,
            },
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id.clone()),
            global_instructions_path: None,
        },
        Arc::clone(&p_same_prov) as Arc<dyn Provider>,
    )
    .await
    .expect("resume same provider override");
    let _ = resumed_same.next_event().await;
    let _ = resumed_same.next_event().await;
    assert_eq!(
        resumed_same.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-opus-4".to_string(),
            reasoning_effort: None,
        })
    );
    resumed_same
        .send(Command::SubmitPrompt {
            prompt: "same provider".to_string(),
        })
        .await
        .expect("send");
    while let Some(ev) = resumed_same.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed_same.shutdown().await.expect("shutdown same");
    {
        let seen = p_same_prov.seen.lock().expect("lock");
        assert_eq!(seen[0].model, "claude-opus-4");
        assert_eq!(
            seen[0].messages[1],
            Message::Assistant {
                content: "ok".to_string(),
                thinking_blocks: vec![
                    ThinkingBlock::Thinking {
                        text: "plan".to_string(),
                        signature: Some("sig-ant-resume".to_string()),
                    },
                    ThinkingBlock::Redacted {
                        data: "blob-resume".to_string(),
                    },
                ],
                tool_calls: Vec::new(),
            }
        );
    }

    // 4. Explicit CLI --model alone keeps CLI model while restoring saved provider and emitting ConfigUpdated.
    let p_model = RecordingThinkingProvider::new(false);
    let mut resumed_model = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: multi_provider_config(ProviderKind::OpenaiChat, Some("claude-haiku-cli")),
            cli_overrides: CliOverrides {
                provider: false,
                model: true,
                effort: false,
            },
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&p_model) as Arc<dyn Provider>,
    )
    .await
    .expect("resume model override");
    let _ = resumed_model.next_event().await;
    let _ = resumed_model.next_event().await;
    assert_eq!(
        resumed_model.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::Anthropic,
            model: "claude-haiku-cli".to_string(),
            reasoning_effort: None,
        })
    );
    resumed_model
        .send(Command::SubmitPrompt {
            prompt: "cli model only".to_string(),
        })
        .await
        .expect("send");
    while let Some(ev) = resumed_model.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    resumed_model.shutdown().await.expect("shutdown model");
    {
        let seen = p_model.seen.lock().expect("lock");
        assert_eq!(seen[0].model, "claude-haiku-cli");
    }
}

#[tokio::test]
async fn resume_propagates_invalid_saved_config_changed_errors_instead_of_swallowing() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let bad_id = SessionId::parse("sess-bad-saved-cfg").expect("id");
    let raw = concat!(
        "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-bad-saved-cfg\",\"model\":\"gpt-4.1\",\"provider\":\"openai_chat\"}}\n",
        "{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{\"type\":\"config_changed\",\"provider\":\"anthropic\",\"model\":\"   \"}}\n"
    );
    std::fs::write(journal_path(sessions.path(), &bad_id), raw).expect("write journal");

    let err = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(bad_id.clone()),
            global_instructions_path: None,
        },
        RecordingThinkingProvider::new(false),
    )
    .await
    .err()
    .expect("invalid saved ConfigChanged model must fail explicitly");
    assert!(matches!(
        err,
        AgentError::ConfigValidation(ProtoError::InvalidConfig { field: "model", .. })
    ));

    // Invalid target profile base_url also fails explicitly on resume instead of silently continuing.
    let bad_profile_id = SessionId::parse("sess-bad-profile").expect("id");
    let raw_profile = concat!(
        "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-bad-profile\",\"model\":\"gpt-4.1\",\"provider\":\"openai_chat\"}}\n",
        "{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{\"type\":\"config_changed\",\"provider\":\"anthropic\",\"model\":\"claude-sonnet-4\"}}\n"
    );
    std::fs::write(journal_path(sessions.path(), &bad_profile_id), raw_profile)
        .expect("write profile journal");

    let mut cfg = Config::default();
    cfg.provider_profiles
        .get_mut(&ProviderKind::Anthropic)
        .expect("anthropic profile")
        .base_url = "ftp://invalid.example".to_string();

    let profile_err = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: cfg,
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(bad_profile_id),
            global_instructions_path: None,
        },
        RecordingThinkingProvider::new(false),
    )
    .await
    .err()
    .expect("invalid target provider profile must fail explicitly");
    assert!(matches!(
        profile_err,
        AgentError::ConfigValidation(ProtoError::InvalidConfig {
            field: "base_url",
            ..
        })
    ));

    // Passing explicit CLI --provider + --model bypasses the corrupted saved ConfigChanged cleanly.
    let mut rescued = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: multi_provider_config(ProviderKind::OpenaiResponses, Some("gpt-5-rescue")),
            cli_overrides: CliOverrides {
                provider: true,
                model: true,
                effort: false,
            },
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(bad_id),
            global_instructions_path: None,
        },
        RecordingThinkingProvider::new(false),
    )
    .await
    .expect("explicit CLI provider+model rescues session");
    rescued.shutdown().await.expect("shutdown rescued");
}

#[test]
fn load_config_records_explicit_cli_flags_including_effort_off() {
    let ws = TempDir::new().expect("ws");
    std::fs::create_dir_all(ws.path().join(".oops")).expect("mkdir .oops");
    std::fs::write(
        ws.path().join(".oops/config.toml"),
        "reasoning_effort = \"high\"\n",
    )
    .expect("write repo config");

    let loaded = load_config_with(
        None,
        ws.path(),
        |_| None,
        ConfigLayer {
            provider: Some(ProviderKind::Anthropic),
            model: Some("claude-custom".to_string()),
            ..ConfigLayer::default()
        },
        EffortOverride::Off,
    )
    .expect("load with overrides");
    assert_eq!(loaded.config.provider, ProviderKind::Anthropic);
    assert_eq!(loaded.config.model, "claude-custom");
    assert_eq!(loaded.config.reasoning_effort, None);
    assert_eq!(
        loaded.cli_overrides,
        CliOverrides {
            provider: true,
            model: true,
            effort: true,
        }
    );

    let unchanged = load_config_with(
        None,
        ws.path(),
        |_| None,
        ConfigLayer::default(),
        EffortOverride::Unchanged,
    )
    .expect("load without overrides");
    assert_eq!(
        unchanged.config.reasoning_effort,
        Some(oops_proto::ReasoningEffort::High)
    );
    assert_eq!(unchanged.cli_overrides, CliOverrides::default());
}

#[tokio::test]
async fn resume_respects_cli_effort_override_and_emits_restored_session_usage() {
    use oops_proto::{ReasoningEffort, TokenUsage};

    struct UsageRecordingProvider {
        seen: Mutex<Vec<CompletionRequest>>,
        usage: Option<TokenUsage>,
    }

    impl Provider for UsageRecordingProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            self.seen.lock().expect("lock").push(request);
            let usage = self.usage;
            Box::pin(async move {
                if let Some(u) = usage {
                    let _ = tx.send(ProviderEvent::Usage(u)).await;
                }
                let _ = tx.send(ProviderEvent::TextDelta("ok".to_string())).await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    let p1 = Arc::new(UsageRecordingProvider {
        seen: Mutex::new(Vec::new()),
        usage: Some(TokenUsage {
            input_tokens: 1200,
            output_tokens: 300,
            cache_read_tokens: 400,
            cache_write_tokens: 100,
        }),
    });

    let mut s1 = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: CliOverrides::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start s1");
    let session_id = s1.session_id().clone();
    let _ = s1.next_event().await;

    s1.send(Command::SwitchReasoningEffort {
        effort: Some(ReasoningEffort::High),
    })
    .await
    .expect("switch effort");
    let _ = s1.next_event().await;

    s1.send(Command::SubmitPrompt {
        prompt: "turn 1".to_string(),
    })
    .await
    .expect("send");
    while let Some(ev) = s1.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    s1.shutdown().await.expect("shutdown s1");

    // Resume with explicit CLI `--effort off` -> must override journaled `High` effort
    // AND emit `Event::SessionUsageRestored` with the recorded session usage.
    let p2 = Arc::new(UsageRecordingProvider {
        seen: Mutex::new(Vec::new()),
        usage: None,
    });
    let mut cfg = Config::default();
    cfg.switch_reasoning_effort(None);
    let mut s2 = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: cfg,
            cli_overrides: CliOverrides {
                provider: false,
                model: false,
                effort: true,
            },
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&p2) as Arc<dyn Provider>,
    )
    .await
    .expect("resume s2");

    let mut restored_usage = None;
    let mut saw_config_updated = false;
    s2.send(Command::SubmitPrompt {
        prompt: "turn 2".to_string(),
    })
    .await
    .expect("send 2");
    while let Some(ev) = s2.next_event().await {
        match ev {
            Event::SessionUsageRestored { session_usage } => restored_usage = Some(session_usage),
            Event::ConfigUpdated { .. } => saw_config_updated = true,
            Event::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    s2.shutdown().await.expect("shutdown s2");

    assert!(
        !saw_config_updated,
        "explicit CLI --effort override must not be overwritten by journal ReasoningEffortChanged"
    );
    assert_eq!(
        p2.seen.lock().expect("lock")[0].reasoning_effort,
        None,
        "explicit CLI --effort off must stay None"
    );
    assert_eq!(
        restored_usage,
        Some(TokenUsage {
            input_tokens: 1200,
            output_tokens: 300,
            cache_read_tokens: 400,
            cache_write_tokens: 100,
        }),
        "resuming a session with prior usage must emit SessionUsageRestored"
    );
}

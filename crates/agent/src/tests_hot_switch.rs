use std::sync::{Arc, Mutex};

use oops_proto::{
    Command, Config, ConfigLayer, Event, ProviderKind, ProviderProfileLayer, SecretString,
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
                    .send(ProviderEvent::ThinkingSignature("sig-ant-1".to_string()))
                    .await;
                let _ = tx
                    .send(ProviderEvent::RedactedThinking("blob-1".to_string()))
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
            api_key: Some(SecretString::new("sk-ant-hot").expect("secret")),
            reasoning_effort: None,
        },
    );
    providers.insert(
        ProviderKind::OpenaiResponses,
        ProviderProfileLayer {
            base_url: Some("https://openai.example/v1".to_string()),
            model: Some("gpt-5".to_string()),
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
            yolo: false,
            config: cfg.clone(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&p1) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await; // SessionStarted

    // Turn 1 on Anthropic records signed thinking + redacted thinking.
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

    // Hot-switch model in place.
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
        })
    );

    // Hot-switch provider to OpenAI Responses (using retained profile default model `gpt-5`).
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
        })
    );

    // Turn 2 after provider switch must use `gpt-5` and strip Anthropic signatures from history.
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
        assert!(matches!(
            &seen[1].messages[1],
            Message::Assistant {
                thinking: Some(t),
                thinking_signature: None,
                redacted_thinking,
                ..
            } if t == "plan" && redacted_thinking.is_empty()
        ));
    }

    // Journal contains ConfigChanged entries and `inspect_session` reflects switched config.
    let raw = std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(raw.contains("\"type\":\"config_changed\""));
    let summary = inspect_session(sessions.path(), &session_id)
        .await
        .expect("inspect");
    assert_eq!(summary.provider, Some(ProviderKind::OpenaiResponses));
    assert_eq!(summary.model, "gpt-5");

    // Resuming remembers switched provider/model and emits ConfigUpdated.
    let p2 = CaptureProvider::new(false);
    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: false,
            config: cfg,
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&p2) as Arc<dyn Provider>,
    )
    .await
    .expect("resume");

    let _ = resumed.next_event().await; // SessionStarted
    let _ = resumed.next_event().await; // SessionHistory
    assert_eq!(
        resumed.next_event().await,
        Some(Event::ConfigUpdated {
            provider: ProviderKind::OpenaiResponses,
            model: "gpt-5".to_string(),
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
    assert!(matches!(
        &seen2[0].messages[1],
        Message::Assistant {
            thinking: Some(t),
            thinking_signature: None,
            redacted_thinking,
            ..
        } if t == "plan" && redacted_thinking.is_empty()
    ));
}

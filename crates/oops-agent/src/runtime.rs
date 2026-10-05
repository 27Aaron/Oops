use std::sync::Arc;

use oops_proto::{
    Command, Event, Message, OopsError, ResolvedProviderConfig, StopReason, ThinkingConfig,
    TokenUsage, ToolSpec, TurnId,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, DEFAULT_SYSTEM_PROMPT, LlmProvider};

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 128;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub system_prompt: String,
    pub max_tokens: u32,
    pub thinking: Option<ThinkingConfig>,
    pub tools: Vec<ToolSpec>,
}

impl SessionConfig {
    pub fn from_provider_config(config: &ResolvedProviderConfig) -> Self {
        Self {
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            max_tokens: config.max_tokens,
            thinking: config.thinking,
            tools: Vec::new(),
        }
    }
}

pub struct SessionHandle {
    pub commands: mpsc::Sender<Command>,
    pub events: mpsc::Receiver<Event>,
}

/// 启动独占会话状态的 Tokio Actor，前端仅通过返回的通道交互。
pub fn spawn_session(provider: Arc<dyn LlmProvider>, config: SessionConfig) -> SessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

    tokio::spawn(run_actor(provider, config, cmd_rx, event_tx));

    SessionHandle {
        commands: cmd_tx,
        events: event_rx,
    }
}

async fn run_actor(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
    mut cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<Event>,
) {
    let mut history: Vec<Message> = Vec::new();
    let mut turn_seq: u64 = 0;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            Command::Prompt { text } => {
                turn_seq += 1;
                let turn_id = TurnId::new(format!("turn-{turn_seq}"));
                if event_tx
                    .send(Event::TurnStarted {
                        turn_id: turn_id.clone(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }

                history.push(Message::user_text(text));
                let request = CompletionRequest {
                    system_prompt: config.system_prompt.clone(),
                    messages: history.clone(),
                    tools: config.tools.clone(),
                    max_tokens: config.max_tokens,
                    thinking: config.thinking,
                };

                let cancel = CancellationToken::new();
                let mut stream_fut =
                    provider.stream_completion(&request, &event_tx, cancel.clone());
                let mut shutdown_requested = false;

                let result = loop {
                    tokio::select! {
                        res = &mut stream_fut => break res,
                        next_cmd = cmd_rx.recv() => {
                            match next_cmd {
                                Some(Command::Cancel) => cancel.cancel(),
                                Some(Command::Shutdown) | None => {
                                    shutdown_requested = true;
                                    cancel.cancel();
                                }
                                Some(_) => {}
                            }
                        }
                    }
                };

                match result {
                    Ok(resp) => {
                        history.push(resp.message);
                        let _ = event_tx
                            .send(Event::TurnCompleted {
                                turn_id,
                                stop_reason: resp.stop_reason,
                                usage: resp.usage,
                            })
                            .await;
                    }
                    Err(OopsError::Cancelled) => {
                        history.pop();
                        let _ = event_tx
                            .send(Event::TurnCompleted {
                                turn_id,
                                stop_reason: StopReason::Cancelled,
                                usage: TokenUsage::default(),
                            })
                            .await;
                    }
                    Err(err) => {
                        history.pop();
                        let _ = event_tx
                            .send(Event::Error {
                                code: err.code(),
                                message: err.to_string(),
                                retryable: err.is_retryable(),
                            })
                            .await;
                    }
                }

                if shutdown_requested {
                    break;
                }
            }
            Command::Shutdown => break,
            Command::Cancel
            | Command::Steer { .. }
            | Command::FollowUp { .. }
            | Command::ApproveTool { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use oops_proto::ContentBlock;

    use super::*;
    use crate::llm::{BoxFuture, CompletionResponse};

    struct FakeProvider {
        delay_ms: u64,
        reply: String,
    }

    impl LlmProvider for FakeProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: &'a CompletionRequest,
            events: &'a mpsc::Sender<Event>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
            Box::pin(async move {
                if self.delay_ms > 0 {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(self.delay_ms)) => {}
                    }
                }
                let _ = events
                    .send(Event::TextDelta {
                        text: self.reply.clone(),
                    })
                    .await;
                Ok(CompletionResponse {
                    message: Message::assistant(vec![ContentBlock::Text {
                        text: self.reply.clone(),
                    }]),
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 5,
                        output_tokens: 3,
                        ..Default::default()
                    },
                })
            })
        }
    }

    #[tokio::test]
    async fn streams_turn_and_completes() {
        let provider = Arc::new(FakeProvider {
            delay_ms: 0,
            reply: "pong".into(),
        });
        let mut handle = spawn_session(
            provider,
            SessionConfig {
                system_prompt: String::new(),
                max_tokens: 128,
                thinking: None,
                tools: Vec::new(),
            },
        );

        handle
            .commands
            .send(Command::Prompt {
                text: "ping".into(),
            })
            .await
            .unwrap();
        handle.commands.send(Command::Shutdown).await.unwrap();

        let mut events = Vec::new();
        while let Some(ev) = handle.events.recv().await {
            events.push(ev);
        }

        assert!(matches!(events[0], Event::TurnStarted { .. }));
        assert_eq!(
            events[1],
            Event::TextDelta {
                text: "pong".into()
            }
        );
        assert!(matches!(
            events[2],
            Event::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn cancels_inflight_prompt() {
        let provider = Arc::new(FakeProvider {
            delay_ms: 5_000,
            reply: "never".into(),
        });
        let mut handle = spawn_session(
            provider,
            SessionConfig {
                system_prompt: String::new(),
                max_tokens: 128,
                thinking: None,
                tools: Vec::new(),
            },
        );

        handle
            .commands
            .send(Command::Prompt {
                text: "slow".into(),
            })
            .await
            .unwrap();
        assert!(matches!(
            handle.events.recv().await,
            Some(Event::TurnStarted { .. })
        ));

        handle.commands.send(Command::Cancel).await.unwrap();
        assert!(matches!(
            handle.events.recv().await,
            Some(Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            })
        ));
        handle.commands.send(Command::Shutdown).await.unwrap();
    }
}

//! Core agent engine for Oops.
//!
//! Exposes an actor-owned session seam communicating strictly through `oops-proto`
//! commands and events over bounded channels.

mod config;
mod error;
pub mod llm;

use std::path::PathBuf;
use std::sync::Arc;

use oops_proto::{Command, Config, Event, SessionId, TurnId};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use config::{load_config, load_config_with};
pub use error::AgentError;
use llm::{CompletionRequest, Message, Provider, ProviderEvent, Role};

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 128;
const PROVIDER_CHANNEL_CAPACITY: usize = 64;

/// Configuration required to start an [`AgentRuntime`] session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Bounded project directory root for workspace operations.
    pub workspace_root: PathBuf,
    /// When `true`, skips interactive approval prompts for gated tools.
    pub yolo: bool,
    /// Resolved model and runtime configuration.
    pub config: Config,
}

/// Entry point for creating Oops agent sessions.
#[derive(Debug, Default)]
pub struct AgentRuntime;

impl AgentRuntime {
    /// Starts an actor-owned session using the provider specified by `config.config`.
    pub fn start_session(config: SessionConfig) -> Result<SessionHandle, AgentError> {
        let provider = llm::build_provider(&config.config)?;
        Self::start_session_with_provider(config, provider)
    }

    /// Starts an actor-owned session with an explicit [`Provider`] implementation.
    ///
    /// This is the primary seam for injecting deterministic mock providers in tests
    /// or custom provider adapters.
    pub fn start_session_with_provider(
        config: SessionConfig,
        provider: Arc<dyn Provider>,
    ) -> Result<SessionHandle, AgentError> {
        if !config.workspace_root.is_dir() {
            return Err(AgentError::InvalidWorkspaceRoot {
                path: config.workspace_root,
            });
        }

        let session_id = SessionId::generate();
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();

        let actor = SessionActor {
            session_id: session_id.clone(),
            config,
            provider,
            history: Vec::new(),
            cmd_rx,
            event_tx,
            cancel: cancel.clone(),
        };

        let task = tokio::spawn(actor.run());

        Ok(SessionHandle {
            session_id,
            cmd_tx,
            event_rx,
            cancel,
            task: Some(task),
        })
    }
}

/// Handle to a running session actor.
///
/// Owns the actor's cancellation token and join handle so tasks are never orphaned.
pub struct SessionHandle {
    session_id: SessionId,
    cmd_tx: mpsc::Sender<Command>,
    event_rx: mpsc::Receiver<Event>,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl SessionHandle {
    /// Returns the identifier of this session.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Sends a command to the session actor.
    pub async fn send(&self, command: Command) -> Result<(), AgentError> {
        self.cmd_tx
            .send(command)
            .await
            .map_err(|_| AgentError::SessionClosed)
    }

    /// Receives the next event emitted by the session actor, or `None` once closed.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.event_rx.recv().await
    }

    /// Signals cancellation and awaits clean actor shutdown. Idempotent.
    pub async fn shutdown(&mut self) -> Result<(), AgentError> {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            task.await.map_err(|_| AgentError::SessionPanicked)?;
        }
        Ok(())
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct ActiveTurn {
    turn_id: TurnId,
    user_prompt: String,
    assistant_buf: String,
    cancel: CancellationToken,
    delta_rx: mpsc::Receiver<ProviderEvent>,
    task: JoinHandle<Result<(), AgentError>>,
}

struct SessionActor {
    session_id: SessionId,
    config: SessionConfig,
    provider: Arc<dyn Provider>,
    history: Vec<Message>,
    cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<Event>,
    cancel: CancellationToken,
}

impl SessionActor {
    async fn run(mut self) {
        if !self
            .emit(Event::SessionStarted {
                session_id: self.session_id.clone(),
            })
            .await
        {
            return;
        }

        let mut active_turn: Option<ActiveTurn> = None;

        loop {
            if let Some(mut turn) = active_turn.take() {
                tokio::select! {
                    () = self.cancel.cancelled() => {
                        Self::abort_turn(turn).await;
                        break;
                    }
                    maybe_cmd = self.cmd_rx.recv() => {
                        match maybe_cmd {
                            None => {
                                Self::abort_turn(turn).await;
                                break;
                            }
                            Some(Command::CancelTurn) => {
                                let turn_id = turn.turn_id.clone();
                                Self::abort_turn(turn).await;
                                if !self.emit(Event::TurnFailed {
                                    turn_id,
                                    reason: "turn cancelled".to_string(),
                                }).await {
                                    break;
                                }
                            }
                            Some(Command::SubmitPrompt { .. }) => {
                                active_turn = Some(turn);
                                let rejected_id = TurnId::generate();
                                if !self.emit(Event::TurnFailed {
                                    turn_id: rejected_id,
                                    reason: "another turn is already in progress".to_string(),
                                }).await {
                                    if let Some(in_flight) = active_turn.take() {
                                        Self::abort_turn(in_flight).await;
                                    }
                                    break;
                                }
                            }
                            Some(Command::ResolveApproval { .. }) => {
                                active_turn = Some(turn);
                            }
                        }
                    }
                    maybe_event = turn.delta_rx.recv() => {
                        match maybe_event {
                            Some(ProviderEvent::TextDelta(delta)) => {
                                turn.assistant_buf.push_str(&delta);
                                let turn_id = turn.turn_id.clone();
                                if !self.emit(Event::TextDelta { turn_id, delta }).await {
                                    Self::abort_turn(turn).await;
                                    break;
                                }
                                active_turn = Some(turn);
                            }
                            None => {
                                if !self.finish_turn(turn).await {
                                    break;
                                }
                            }
                        }
                    }
                }
            } else {
                tokio::select! {
                    () = self.cancel.cancelled() => break,
                    maybe_cmd = self.cmd_rx.recv() => {
                        let Some(cmd) = maybe_cmd else {
                            break;
                        };
                        match self.handle_idle_command(cmd).await {
                            IdleOutcome::Continue => {}
                            IdleOutcome::Started(turn) => active_turn = Some(turn),
                            IdleOutcome::Stop => break,
                        }
                    }
                }
            }
        }
    }

    async fn handle_idle_command(&self, command: Command) -> IdleOutcome {
        match command {
            Command::SubmitPrompt { prompt } => {
                let turn_id = TurnId::generate();
                if !self
                    .emit(Event::TurnStarted {
                        turn_id: turn_id.clone(),
                    })
                    .await
                {
                    return IdleOutcome::Stop;
                }

                if prompt.trim().is_empty() {
                    let ok = self
                        .emit(Event::TurnFailed {
                            turn_id,
                            reason: "prompt must not be empty".to_string(),
                        })
                        .await;
                    return if ok {
                        IdleOutcome::Continue
                    } else {
                        IdleOutcome::Stop
                    };
                }

                let mut messages = self.history.clone();
                messages.push(Message {
                    role: Role::User,
                    content: prompt.clone(),
                });

                let request = CompletionRequest {
                    model: self.config.config.model.clone(),
                    system_prompt: self.config.config.system_prompt.clone(),
                    messages,
                };

                let (delta_tx, delta_rx) = mpsc::channel(PROVIDER_CHANNEL_CAPACITY);
                let turn_cancel = self.cancel.child_token();
                let provider = Arc::clone(&self.provider);
                let task_cancel = turn_cancel.clone();

                let task = tokio::spawn(async move {
                    provider
                        .stream_completion(request, delta_tx, task_cancel)
                        .await
                });

                IdleOutcome::Started(ActiveTurn {
                    turn_id,
                    user_prompt: prompt,
                    assistant_buf: String::new(),
                    cancel: turn_cancel,
                    delta_rx,
                    task,
                })
            }
            Command::ResolveApproval { .. } | Command::CancelTurn => IdleOutcome::Continue,
        }
    }

    async fn finish_turn(&mut self, turn: ActiveTurn) -> bool {
        let turn_id = turn.turn_id;
        match turn.task.await {
            Ok(Ok(())) => {
                self.history.push(Message {
                    role: Role::User,
                    content: turn.user_prompt,
                });
                self.history.push(Message {
                    role: Role::Assistant,
                    content: turn.assistant_buf,
                });
                self.emit(Event::TurnCompleted { turn_id }).await
            }
            Ok(Err(err)) => {
                self.emit(Event::TurnFailed {
                    turn_id,
                    reason: err.to_string(),
                })
                .await
            }
            Err(_) => {
                self.emit(Event::TurnFailed {
                    turn_id,
                    reason: "provider task terminated unexpectedly".to_string(),
                })
                .await
            }
        }
    }

    async fn abort_turn(mut turn: ActiveTurn) {
        turn.cancel.cancel();
        turn.delta_rx.close();
        let _ = turn.task.await;
    }

    async fn emit(&self, event: Event) -> bool {
        tokio::select! {
            () = self.cancel.cancelled() => false,
            res = self.event_tx.send(event) => res.is_ok(),
        }
    }
}

enum IdleOutcome {
    Continue,
    Started(ActiveTurn),
    Stop,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::sync::Notify;

    use super::*;
    use crate::llm::ProviderFuture;

    struct ScriptedProvider {
        chunks: Vec<Result<String, String>>,
        seen_requests: Mutex<Vec<CompletionRequest>>,
    }

    impl ScriptedProvider {
        fn ok(chunks: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                chunks: chunks.iter().map(|s| Ok((*s).to_string())).collect(),
                seen_requests: Mutex::new(Vec::new()),
            })
        }

        fn failing_after(chunks: &[&str], err: &str) -> Arc<Self> {
            let mut items: Vec<Result<String, String>> =
                chunks.iter().map(|s| Ok((*s).to_string())).collect();
            items.push(Err(err.to_string()));
            Arc::new(Self {
                chunks: items,
                seen_requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl Provider for ScriptedProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            self.seen_requests
                .lock()
                .expect("lock requests")
                .push(request);
            let chunks = self.chunks.clone();
            Box::pin(async move {
                for item in chunks {
                    if cancel.is_cancelled() {
                        return Err(AgentError::Provider {
                            message: "cancelled".to_string(),
                        });
                    }
                    match item {
                        Ok(text) => {
                            if tx.send(ProviderEvent::TextDelta(text)).await.is_err() {
                                return Ok(());
                            }
                        }
                        Err(message) => return Err(AgentError::Provider { message }),
                    }
                }
                Ok(())
            })
        }
    }

    struct BlockingProvider {
        started: Arc<Notify>,
        cancelled: Arc<Notify>,
    }

    impl Provider for BlockingProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let started = Arc::clone(&self.started);
            let cancelled = Arc::clone(&self.cancelled);
            Box::pin(async move {
                let _ = tx
                    .send(ProviderEvent::TextDelta("partial".to_string()))
                    .await;
                started.notify_one();
                cancel.cancelled().await;
                cancelled.notify_one();
                Ok(())
            })
        }
    }

    fn test_session_config() -> SessionConfig {
        SessionConfig {
            workspace_root: std::env::temp_dir(),
            yolo: false,
            config: Config::default(),
        }
    }

    #[tokio::test]
    async fn start_session_rejects_missing_workspace_root() {
        let missing = std::env::temp_dir().join("oops-nonexistent-workspace-root-test");
        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: missing.clone(),
                yolo: false,
                config: Config::default(),
            },
            ScriptedProvider::ok(&[]),
        )
        .err()
        .expect("missing directory should fail");

        assert!(matches!(
            err,
            AgentError::InvalidWorkspaceRoot { path } if path == missing
        ));
    }

    #[tokio::test]
    async fn session_streams_deltas_completes_and_preserves_multi_turn_history() {
        let provider = ScriptedProvider::ok(&["Hello", ", ", "Oops!"]);
        let mut handle =
            AgentRuntime::start_session_with_provider(test_session_config(), provider.clone())
                .expect("start session");

        assert_eq!(
            handle.next_event().await,
            Some(Event::SessionStarted {
                session_id: handle.session_id().clone(),
            })
        );

        handle
            .send(Command::SubmitPrompt {
                prompt: "first".to_string(),
            })
            .await
            .expect("send first");

        let turn1 = match handle.next_event().await {
            Some(Event::TurnStarted { turn_id }) => turn_id,
            other => panic!("expected TurnStarted, got {other:?}"),
        };

        let mut collected = String::new();
        loop {
            match handle.next_event().await {
                Some(Event::TextDelta { turn_id, delta }) => {
                    assert_eq!(turn_id, turn1);
                    collected.push_str(&delta);
                }
                Some(Event::TurnCompleted { turn_id }) => {
                    assert_eq!(turn_id, turn1);
                    break;
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(collected, "Hello, Oops!");

        handle
            .send(Command::SubmitPrompt {
                prompt: "second".to_string(),
            })
            .await
            .expect("send second");

        while let Some(ev) = handle.next_event().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }

        let requests = provider.seen_requests.lock().expect("lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].messages.len(), 3);
        assert_eq!(requests[1].messages[0].content, "first");
        assert_eq!(requests[1].messages[1].content, "Hello, Oops!");
        assert_eq!(requests[1].messages[2].content, "second");

        handle.shutdown().await.expect("first shutdown");
        handle.shutdown().await.expect("idempotent second shutdown");
        assert!(matches!(
            handle.send(Command::CancelTurn).await,
            Err(AgentError::SessionClosed)
        ));
    }

    #[tokio::test]
    async fn provider_error_emits_turn_failed_without_turn_completed() {
        let provider = ScriptedProvider::failing_after(&["hi"], "upstream closed");
        let mut handle = AgentRuntime::start_session_with_provider(test_session_config(), provider)
            .expect("start session");

        let _ = handle.next_event().await;
        handle
            .send(Command::SubmitPrompt {
                prompt: "ping".to_string(),
            })
            .await
            .expect("send");

        let turn_id = match handle.next_event().await {
            Some(Event::TurnStarted { turn_id }) => turn_id,
            other => panic!("expected TurnStarted, got {other:?}"),
        };

        assert_eq!(
            handle.next_event().await,
            Some(Event::TextDelta {
                turn_id: turn_id.clone(),
                delta: "hi".to_string(),
            })
        );

        match handle.next_event().await {
            Some(Event::TurnFailed {
                turn_id: failed_id,
                reason,
            }) => {
                assert_eq!(failed_id, turn_id);
                assert!(reason.contains("upstream closed"));
            }
            other => panic!("expected TurnFailed, got {other:?}"),
        }

        handle.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn cancel_turn_aborts_in_flight_provider_and_emits_turn_failed() {
        let started = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let provider = Arc::new(BlockingProvider {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        });

        let mut handle = AgentRuntime::start_session_with_provider(test_session_config(), provider)
            .expect("start session");

        let _ = handle.next_event().await;
        handle
            .send(Command::SubmitPrompt {
                prompt: "slow".to_string(),
            })
            .await
            .expect("send");

        let turn_id = match handle.next_event().await {
            Some(Event::TurnStarted { turn_id }) => turn_id,
            other => panic!("expected TurnStarted, got {other:?}"),
        };

        assert_eq!(
            handle.next_event().await,
            Some(Event::TextDelta {
                turn_id: turn_id.clone(),
                delta: "partial".to_string(),
            })
        );
        started.notified().await;

        handle.send(Command::CancelTurn).await.expect("cancel turn");
        cancelled.notified().await;

        assert_eq!(
            handle.next_event().await,
            Some(Event::TurnFailed {
                turn_id,
                reason: "turn cancelled".to_string(),
            })
        );

        handle.shutdown().await.expect("shutdown");
    }
}

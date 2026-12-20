//! Core agent engine for Oops.
//!
//! Exposes an actor-owned session seam communicating strictly through `oops-proto`
//! commands and events over bounded channels.

mod config;
mod error;
mod journal;
pub mod llm;

use std::path::PathBuf;
use std::sync::Arc;

use oops_proto::{Command, Config, Event, JournalPayload, SessionId, TurnId};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use config::{load_config, load_config_with};
pub use error::AgentError;
use journal::SessionJournal;
pub use journal::{default_sessions_dir, journal_path};
use llm::{CompletionRequest, Message, Provider, ProviderEvent, Role};

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 128;
const PROVIDER_CHANNEL_CAPACITY: usize = 64;

/// Configuration required to start or resume an [`AgentRuntime`] session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Bounded project directory root for workspace operations.
    pub workspace_root: PathBuf,
    /// When `true`, skips interactive approval prompts for gated tools.
    pub yolo: bool,
    /// Resolved model and runtime configuration.
    pub config: Config,
    /// Directory where session JSONL journals are stored (defaults to XDG data dir).
    pub sessions_dir: Option<PathBuf>,
    /// Existing session identifier to resume, or `None` to start a fresh session.
    pub resume_session: Option<SessionId>,
}

/// Entry point for creating or resuming Oops agent sessions.
#[derive(Debug, Default)]
pub struct AgentRuntime;

impl AgentRuntime {
    /// Starts or resumes an actor-owned session using the provider specified by `config.config`.
    pub async fn start_session(config: SessionConfig) -> Result<SessionHandle, AgentError> {
        let provider = llm::build_provider(&config.config)?;
        Self::start_session_with_provider(config, provider).await
    }

    /// Starts or resumes an actor-owned session with an explicit [`Provider`] implementation.
    ///
    /// This is the primary seam for injecting deterministic mock providers in tests
    /// or custom provider adapters.
    pub async fn start_session_with_provider(
        config: SessionConfig,
        provider: Arc<dyn Provider>,
    ) -> Result<SessionHandle, AgentError> {
        if !config.workspace_root.is_dir() {
            return Err(AgentError::InvalidWorkspaceRoot {
                path: config.workspace_root,
            });
        }

        let sessions_dir = match config.sessions_dir.clone() {
            Some(dir) => dir,
            None => default_sessions_dir()?,
        };

        let (session_id, journal, history) = match config.resume_session.clone() {
            Some(existing_id) => {
                let (journal, history) =
                    SessionJournal::open_existing(&sessions_dir, &existing_id).await?;
                (existing_id, journal, history)
            }
            None => {
                let new_id = SessionId::generate();
                let journal =
                    SessionJournal::create(&sessions_dir, &new_id, &config.config.model).await?;
                (new_id, journal, Vec::new())
            }
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();

        let actor = SessionActor {
            session_id: session_id.clone(),
            config,
            provider,
            journal,
            history,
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
    journal: SessionJournal,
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
                                let reason = "turn cancelled".to_string();
                                let _ = self
                                    .journal
                                    .append(JournalPayload::TurnFailed {
                                        turn_id: turn_id.clone(),
                                        reason: reason.clone(),
                                    })
                                    .await;
                                if !self.emit(Event::TurnFailed { turn_id, reason }).await {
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

    async fn handle_idle_command(&mut self, command: Command) -> IdleOutcome {
        match command {
            Command::SubmitPrompt { prompt } => {
                let turn_id = TurnId::generate();

                if prompt.trim().is_empty() {
                    if !self
                        .emit(Event::TurnStarted {
                            turn_id: turn_id.clone(),
                        })
                        .await
                    {
                        return IdleOutcome::Stop;
                    }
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

                // Durability ordering: persist the user turn before emitting `TurnStarted`.
                if let Err(err) = self
                    .journal
                    .append(JournalPayload::UserMessage {
                        turn_id: turn_id.clone(),
                        content: prompt.clone(),
                    })
                    .await
                {
                    let ok = self
                        .emit(Event::TurnFailed {
                            turn_id,
                            reason: err.to_string(),
                        })
                        .await;
                    return if ok {
                        IdleOutcome::Continue
                    } else {
                        IdleOutcome::Stop
                    };
                }

                if !self
                    .emit(Event::TurnStarted {
                        turn_id: turn_id.clone(),
                    })
                    .await
                {
                    return IdleOutcome::Stop;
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
                // Durability ordering: flush assistant output and completion marker before emitting `TurnCompleted`.
                if let Err(err) = self
                    .journal
                    .append(JournalPayload::AssistantMessage {
                        turn_id: turn_id.clone(),
                        content: turn.assistant_buf.clone(),
                    })
                    .await
                {
                    return self
                        .emit(Event::TurnFailed {
                            turn_id,
                            reason: err.to_string(),
                        })
                        .await;
                }
                if let Err(err) = self
                    .journal
                    .append(JournalPayload::TurnCompleted {
                        turn_id: turn_id.clone(),
                    })
                    .await
                {
                    return self
                        .emit(Event::TurnFailed {
                            turn_id,
                            reason: err.to_string(),
                        })
                        .await;
                }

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
                let reason = err.to_string();
                let _ = self
                    .journal
                    .append(JournalPayload::TurnFailed {
                        turn_id: turn_id.clone(),
                        reason: reason.clone(),
                    })
                    .await;
                self.emit(Event::TurnFailed { turn_id, reason }).await
            }
            Err(_) => {
                let reason = "provider task terminated unexpectedly".to_string();
                let _ = self
                    .journal
                    .append(JournalPayload::TurnFailed {
                        turn_id: turn_id.clone(),
                        reason: reason.clone(),
                    })
                    .await;
                self.emit(Event::TurnFailed { turn_id, reason }).await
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
    use std::path::Path;
    use std::sync::Mutex;

    use oops_proto::JournalEntry;
    use tempfile::TempDir;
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

    fn test_session_config(sessions_dir: &Path) -> SessionConfig {
        SessionConfig {
            workspace_root: std::env::temp_dir(),
            yolo: false,
            config: Config::default(),
            sessions_dir: Some(sessions_dir.to_path_buf()),
            resume_session: None,
        }
    }

    fn read_journal_entries(sessions_dir: &Path, session_id: &SessionId) -> Vec<JournalEntry> {
        let raw = std::fs::read_to_string(journal_path(sessions_dir, session_id))
            .expect("journal file must already exist on disk");
        raw.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<JournalEntry>(line).expect("valid journal entry"))
            .collect()
    }

    #[tokio::test]
    async fn start_session_rejects_missing_workspace_root() {
        let dir = TempDir::new().expect("temp dir");
        let missing = dir.path().join("nonexistent-workspace-root");
        let err = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: missing.clone(),
                yolo: false,
                config: Config::default(),
                sessions_dir: Some(dir.path().to_path_buf()),
                resume_session: None,
            },
            ScriptedProvider::ok(&[]),
        )
        .await
        .err()
        .expect("missing directory should fail");

        assert!(matches!(
            err,
            AgentError::InvalidWorkspaceRoot { path } if path == missing
        ));
    }

    #[tokio::test]
    async fn session_enforces_durability_ordering_and_resumes_across_restarts() {
        let dir = TempDir::new().expect("temp dir");
        let provider1 = ScriptedProvider::ok(&["Hello", ", ", "Oops!"]);
        let mut handle = AgentRuntime::start_session_with_provider(
            test_session_config(dir.path()),
            provider1.clone(),
        )
        .await
        .expect("start session");

        let session_id = handle.session_id().clone();
        assert_eq!(
            handle.next_event().await,
            Some(Event::SessionStarted {
                session_id: session_id.clone(),
            })
        );

        // Durability check 1: root `SessionCreated` is already on disk on `SessionStarted`.
        let entries = read_journal_entries(dir.path(), &session_id);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].parent_id.is_none());
        assert!(matches!(
            &entries[0].payload,
            JournalPayload::SessionCreated { session_id: id, .. } if id == &session_id
        ));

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

        // Durability check 2: `UserMessage` is already on disk on `TurnStarted`.
        let entries = read_journal_entries(dir.path(), &session_id);
        assert!(entries.len() >= 2);
        assert_eq!(entries[1].parent_id.as_ref(), Some(&entries[0].id));
        assert!(matches!(
            &entries[1].payload,
            JournalPayload::UserMessage { turn_id, content } if turn_id == &turn1 && content == "first"
        ));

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

        // Durability check 3: `AssistantMessage` + `TurnCompleted` are already on disk on `TurnCompleted`.
        let entries = read_journal_entries(dir.path(), &session_id);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[2].parent_id.as_ref(), Some(&entries[1].id));
        assert_eq!(entries[3].parent_id.as_ref(), Some(&entries[2].id));
        assert!(matches!(
            &entries[3].payload,
            JournalPayload::TurnCompleted { turn_id } if turn_id == &turn1
        ));

        handle.shutdown().await.expect("first shutdown");
        handle.shutdown().await.expect("idempotent second shutdown");
        assert!(matches!(
            handle.send(Command::CancelTurn).await,
            Err(AgentError::SessionClosed)
        ));

        // Restart and resume the persisted session in a brand-new actor.
        let provider2 = ScriptedProvider::ok(&["Resumed!"]);
        let mut resume_cfg = test_session_config(dir.path());
        resume_cfg.resume_session = Some(session_id.clone());

        let mut resumed = AgentRuntime::start_session_with_provider(resume_cfg, provider2.clone())
            .await
            .expect("resume session");

        assert_eq!(
            resumed.next_event().await,
            Some(Event::SessionStarted {
                session_id: session_id.clone(),
            })
        );

        resumed
            .send(Command::SubmitPrompt {
                prompt: "second".to_string(),
            })
            .await
            .expect("send second");

        while let Some(ev) = resumed.next_event().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }

        let requests = provider2.seen_requests.lock().expect("lock").clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].messages.len(), 3);
        assert_eq!(requests[0].messages[0].content, "first");
        assert_eq!(requests[0].messages[1].content, "Hello, Oops!");
        assert_eq!(requests[0].messages[2].content, "second");

        // Verify continuous parent_id chain across the restart boundary.
        let all_entries = read_journal_entries(dir.path(), &session_id);
        assert_eq!(all_entries.len(), 7);
        for pair in all_entries.windows(2) {
            assert_eq!(pair[1].parent_id.as_ref(), Some(&pair[0].id));
        }

        resumed.shutdown().await.expect("resumed shutdown");
    }

    #[tokio::test]
    async fn provider_error_journals_turn_failed_and_does_not_pollute_resumed_history() {
        let dir = TempDir::new().expect("temp dir");
        let provider = ScriptedProvider::failing_after(&["hi"], "upstream closed");
        let mut handle =
            AgentRuntime::start_session_with_provider(test_session_config(dir.path()), provider)
                .await
                .expect("start session");

        let session_id = handle.session_id().clone();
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

        let entries = read_journal_entries(dir.path(), &session_id);
        assert!(matches!(
            entries.last().map(|e| &e.payload),
            Some(JournalPayload::TurnFailed { turn_id: id, .. }) if id == &turn_id
        ));

        handle.shutdown().await.expect("shutdown");

        // Resuming after a failed turn should not include the unanswered prompt in history.
        let ok_provider = ScriptedProvider::ok(&["fresh"]);
        let mut resume_cfg = test_session_config(dir.path());
        resume_cfg.resume_session = Some(session_id);

        let mut resumed =
            AgentRuntime::start_session_with_provider(resume_cfg, ok_provider.clone())
                .await
                .expect("resume session");
        let _ = resumed.next_event().await;
        resumed
            .send(Command::SubmitPrompt {
                prompt: "retry".to_string(),
            })
            .await
            .expect("send retry");
        while let Some(ev) = resumed.next_event().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }

        let requests = ok_provider.seen_requests.lock().expect("lock").clone();
        assert_eq!(requests[0].messages.len(), 1);
        assert_eq!(requests[0].messages[0].content, "retry");

        resumed.shutdown().await.expect("shutdown resumed");
    }

    #[tokio::test]
    async fn cancel_turn_aborts_in_flight_provider_and_journals_turn_failed() {
        let dir = TempDir::new().expect("temp dir");
        let started = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let provider = Arc::new(BlockingProvider {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        });

        let mut handle =
            AgentRuntime::start_session_with_provider(test_session_config(dir.path()), provider)
                .await
                .expect("start session");

        let session_id = handle.session_id().clone();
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
                turn_id: turn_id.clone(),
                reason: "turn cancelled".to_string(),
            })
        );

        let entries = read_journal_entries(dir.path(), &session_id);
        assert!(matches!(
            entries.last().map(|e| &e.payload),
            Some(JournalPayload::TurnFailed { turn_id: id, reason })
                if id == &turn_id && reason == "turn cancelled"
        ));

        handle.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn resume_rejects_missing_and_corrupted_journals_without_discarding_data() {
        let dir = TempDir::new().expect("temp dir");
        let missing_id = SessionId::parse("sess-missing").expect("valid id");
        let mut missing_cfg = test_session_config(dir.path());
        missing_cfg.resume_session = Some(missing_id.clone());

        let err = AgentRuntime::start_session_with_provider(missing_cfg, ScriptedProvider::ok(&[]))
            .await
            .err()
            .expect("missing session must fail");
        assert!(matches!(
            err,
            AgentError::SessionNotFound { session_id } if session_id == missing_id
        ));

        // Corrupted JSONL must fail closed and preserve exact original bytes on disk.
        let corrupt_id = SessionId::parse("sess-corrupt").expect("valid id");
        let corrupt_path = journal_path(dir.path(), &corrupt_id);
        let original_bytes = "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-corrupt\",\"model\":\"m\"}}\n{not-json\n";
        std::fs::write(&corrupt_path, original_bytes).expect("write corrupt journal");

        let mut corrupt_cfg = test_session_config(dir.path());
        corrupt_cfg.resume_session = Some(corrupt_id.clone());

        let err = AgentRuntime::start_session_with_provider(corrupt_cfg, ScriptedProvider::ok(&[]))
            .await
            .err()
            .expect("corrupted journal must fail");
        assert!(matches!(
            err,
            AgentError::CorruptedJournal { session_id, line: 2, .. } if session_id == corrupt_id
        ));
        assert_eq!(
            std::fs::read_to_string(&corrupt_path).expect("re-read corrupt journal"),
            original_bytes
        );

        // Broken parent_id reference must also be detected.
        let broken_id = SessionId::parse("sess-broken-parent").expect("valid id");
        let broken_path = journal_path(dir.path(), &broken_id);
        let broken_bytes = concat!(
            "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"sess-broken-parent\",\"model\":\"m\"}}\n",
            "{\"id\":\"e2\",\"parent_id\":\"ghost-parent\",\"payload\":{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}\n"
        );
        std::fs::write(&broken_path, broken_bytes).expect("write broken parent journal");

        let mut broken_cfg = test_session_config(dir.path());
        broken_cfg.resume_session = Some(broken_id.clone());
        let err = AgentRuntime::start_session_with_provider(broken_cfg, ScriptedProvider::ok(&[]))
            .await
            .err()
            .expect("broken parent_id must fail");
        assert!(matches!(
            err,
            AgentError::CorruptedJournal { session_id, line: 2, .. } if session_id == broken_id
        ));
    }
}

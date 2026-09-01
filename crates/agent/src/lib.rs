//! Core agent engine for Oops.
//!
//! Exposes an actor-owned session seam communicating strictly through `oops-proto`
//! commands and events over bounded channels.

mod error;

use std::io;
use std::path::{Path, PathBuf};

use oops_proto::{Command, Event, SessionId, TurnId};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use error::AgentError;

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 128;

/// Configuration required to start an [`AgentRuntime`] session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Bounded project directory root for workspace operations.
    pub workspace_root: PathBuf,
    /// When `true`, skips interactive approval prompts for gated tools.
    pub yolo: bool,
}

/// Entry point for creating Oops agent sessions.
#[derive(Debug, Default)]
pub struct AgentRuntime;

impl AgentRuntime {
    /// Starts an actor-owned session bound to the canonicalized `config.workspace_root`.
    ///
    /// Returns [`AgentError::RuntimeUnavailable`] when invoked outside an active Tokio runtime.
    pub async fn start_session(config: SessionConfig) -> Result<SessionHandle, AgentError> {
        let runtime = Handle::try_current().map_err(|_| AgentError::RuntimeUnavailable)?;

        let SessionConfig {
            workspace_root,
            yolo: _,
        } = config;

        let canonical_root = runtime
            .spawn_blocking(move || {
                let canonical = std::fs::canonicalize(&workspace_root)?;
                if !canonical.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "workspace root is not a directory",
                    ));
                }
                Ok(canonical)
            })
            .await
            .map_err(|_| AgentError::SessionPanicked)?
            .map_err(|source| AgentError::InvalidWorkspaceRoot { source })?;

        let session_id = SessionId::generate();
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();

        let actor = SessionActor {
            session_id: session_id.clone(),
            cmd_rx,
            event_tx,
            cancel: cancel.clone(),
        };

        let task = runtime.spawn(actor.run());

        Ok(SessionHandle {
            session_id,
            workspace_root: canonical_root,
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
    workspace_root: PathBuf,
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

    /// Returns the canonicalized workspace root bound to this session.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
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

struct SessionActor {
    session_id: SessionId,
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

        loop {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => break,
                maybe_cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        break;
                    };
                    if !self.handle_command(cmd).await {
                        break;
                    }
                }
            }
        }
    }

    async fn handle_command(&self, command: Command) -> bool {
        match command {
            Command::SubmitPrompt { prompt } => {
                let turn_id = TurnId::generate();
                if !self
                    .emit(Event::TurnStarted {
                        turn_id: turn_id.clone(),
                    })
                    .await
                {
                    return false;
                }

                let reason = if prompt.trim().is_empty() {
                    "prompt must not be empty".to_string()
                } else {
                    "no LLM provider configured yet".to_string()
                };

                self.emit(Event::TurnFailed { turn_id, reason }).await
            }
            Command::ResolveApproval { .. } | Command::CancelTurn => true,
        }
    }

    async fn emit(&self, event: Event) -> bool {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            res = self.event_tx.send(event) => res.is_ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    #[tokio::test]
    async fn start_session_rejects_missing_workspace_root_without_leaking_path() {
        let missing = std::env::temp_dir().join("oops-nonexistent-workspace-root-test");
        let err = AgentRuntime::start_session(SessionConfig {
            workspace_root: missing.clone(),
            yolo: false,
        })
        .await
        .err()
        .expect("missing directory should fail");

        assert!(matches!(
            err,
            AgentError::InvalidWorkspaceRoot { ref source }
                if source.kind() == io::ErrorKind::NotFound
        ));
        assert!(!err.to_string().contains(&missing.display().to_string()));
    }

    #[test]
    fn start_session_returns_error_outside_tokio_runtime() {
        let mut fut = pin!(AgentRuntime::start_session(SessionConfig {
            workspace_root: std::env::temp_dir(),
            yolo: false,
        }));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(Err(AgentError::RuntimeUnavailable)) => {}
            Poll::Ready(Err(other)) => panic!("expected RuntimeUnavailable, got {other:?}"),
            Poll::Ready(Ok(_)) => panic!("expected RuntimeUnavailable, got Ok(SessionHandle)"),
            Poll::Pending => panic!("expected immediate RuntimeUnavailable, got Pending"),
        }
    }

    #[tokio::test]
    async fn start_session_rejects_regular_file_as_workspace_root() {
        let file_path = std::env::temp_dir().join(format!(
            "oops-not-a-dir-{}.tmp",
            SessionId::generate().as_str()
        ));
        std::fs::write(&file_path, b"not a directory").expect("create temp file");

        let result = AgentRuntime::start_session(SessionConfig {
            workspace_root: file_path.clone(),
            yolo: false,
        })
        .await;
        let _ = std::fs::remove_file(&file_path);

        let err = result.err().expect("regular file should fail");
        assert!(matches!(
            err,
            AgentError::InvalidWorkspaceRoot { ref source }
                if source.kind() == io::ErrorKind::NotADirectory
        ));
    }

    #[tokio::test]
    async fn session_emits_started_handles_prompt_and_shuts_down_idempotently() {
        let workspace_root = std::env::temp_dir();
        let expected_canonical =
            std::fs::canonicalize(&workspace_root).expect("canonical temp dir");
        let mut handle = AgentRuntime::start_session(SessionConfig {
            workspace_root: workspace_root.clone(),
            yolo: false,
        })
        .await
        .expect("start session");

        assert_eq!(handle.workspace_root(), expected_canonical.as_path());

        let started = handle.next_event().await.expect("session started event");
        assert_eq!(
            started,
            Event::SessionStarted {
                session_id: handle.session_id().clone(),
            }
        );

        handle
            .send(Command::SubmitPrompt {
                prompt: "   ".to_string(),
            })
            .await
            .expect("send empty prompt");

        let empty_turn_id = match handle.next_event().await {
            Some(Event::TurnStarted { turn_id }) => turn_id,
            other => panic!("expected TurnStarted, got {other:?}"),
        };
        match handle.next_event().await {
            Some(Event::TurnFailed { turn_id, reason }) => {
                assert_eq!(turn_id, empty_turn_id);
                assert_eq!(reason, "prompt must not be empty");
            }
            other => panic!("expected TurnFailed, got {other:?}"),
        }

        handle
            .send(Command::SubmitPrompt {
                prompt: "hello".to_string(),
            })
            .await
            .expect("send prompt");

        let turn_id = match handle.next_event().await {
            Some(Event::TurnStarted { turn_id }) => turn_id,
            other => panic!("expected TurnStarted, got {other:?}"),
        };

        match handle.next_event().await {
            Some(Event::TurnFailed {
                turn_id: failed_id,
                reason,
            }) => {
                assert_eq!(failed_id, turn_id);
                assert_eq!(reason, "no LLM provider configured yet");
                assert!(!reason.contains(&expected_canonical.display().to_string()));
            }
            other => panic!("expected TurnFailed, got {other:?}"),
        }

        handle.shutdown().await.expect("first shutdown");
        handle.shutdown().await.expect("idempotent second shutdown");
        assert!(matches!(
            handle.send(Command::CancelTurn).await,
            Err(AgentError::SessionClosed)
        ));
    }
}

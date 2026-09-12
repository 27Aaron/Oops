//! Core agent engine for Oops.
//!
//! Exposes an actor-owned session seam communicating strictly through `oops-proto`
//! commands and events over bounded channels.

mod actor;
mod config;
mod error;
mod instructions;
mod journal;
pub mod llm;
mod permission;
pub mod tools;
mod workspace;

#[cfg(test)]
mod tests_bash;
#[cfg(test)]
mod tests_instructions;
#[cfg(test)]
mod tests_search;
#[cfg(test)]
mod tests_session;
#[cfg(test)]
mod tests_tools;

use std::path::PathBuf;
use std::sync::Arc;

use oops_proto::{Command, Config, Event, SessionId, TokenUsage};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use actor::SessionActor;
pub use config::{load_config, load_config_with, load_config_with_cli, load_config_with_overrides};
pub use error::AgentError;
pub use instructions::default_global_instructions_path;
use journal::SessionJournal;
pub use journal::{
    SessionSummary, default_sessions_dir, delete_session, inspect_session, journal_path,
    latest_session_for_workspace, list_sessions,
};
use llm::Provider;
use permission::PermissionGate;
pub use tools::list_workspace_files;
use workspace::Workspace;

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 128;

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
    /// Optional explicit user-global `AGENTS.md` path (`None` skips global instructions).
    pub global_instructions_path: Option<PathBuf>,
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
        let workspace = Workspace::new(&config.workspace_root).await?;
        let system_prompt = instructions::compose_system_prompt(
            &config.config.system_prompt,
            config.global_instructions_path.as_deref(),
            &workspace,
        )
        .await?;

        let sessions_dir = match config.sessions_dir.clone() {
            Some(dir) => dir,
            None => default_sessions_dir()?,
        };

        let (session_id, journal, history, replayed_items) = match config.resume_session.clone() {
            Some(existing_id) => {
                let (journal, history, replayed_items) =
                    SessionJournal::open_existing(&sessions_dir, &existing_id).await?;
                (existing_id, journal, history, replayed_items)
            }
            None => {
                let new_id = SessionId::generate();
                let journal = SessionJournal::create(
                    &sessions_dir,
                    &new_id,
                    config.config.provider,
                    &config.config.model,
                    workspace.root(),
                )
                .await?;
                (new_id, journal, Vec::new(), Vec::new())
            }
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let permissions = PermissionGate::new(config.yolo);

        let actor = SessionActor {
            session_id: session_id.clone(),
            config,
            system_prompt,
            workspace,
            permissions,
            provider,
            journal,
            history,
            replayed_items,
            session_usage: TokenUsage::default(),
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

    /// Returns the next buffered event without waiting, useful for coalescing rapid deltas.
    pub fn try_next_event(&mut self) -> Option<Event> {
        self.event_rx.try_recv().ok()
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

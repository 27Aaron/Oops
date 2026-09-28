mod actor;
mod bg_tasks;
mod checkpoint;
mod config;
mod error;
pub mod hooks;
mod instructions;
mod journal;
pub mod llm;
pub mod mcp;
pub mod media;
pub mod memory;
mod mentions;
mod permission;
pub mod sandbox;
pub mod skills;
mod subagent;
pub mod tools;
pub mod trust;
mod workspace;
mod worktree;

#[cfg(test)]
mod tests_actor_contracts;
#[cfg(test)]
mod tests_bash;
#[cfg(test)]
mod tests_bg_tasks;
#[cfg(test)]
mod tests_checkpoint;
#[cfg(test)]
mod tests_compaction;
#[cfg(test)]
mod tests_ergonomics;
#[cfg(test)]
mod tests_hooks;
#[cfg(test)]
mod tests_hot_switch;
#[cfg(test)]
mod tests_instructions;
#[cfg(test)]
mod tests_local_shell;
#[cfg(test)]
mod tests_mcp;
#[cfg(test)]
mod tests_media;
#[cfg(test)]
mod tests_memory;
#[cfg(test)]
mod tests_mentions;
#[cfg(test)]
mod tests_plan_mode;
#[cfg(test)]
mod tests_resume;
#[cfg(test)]
mod tests_sandbox;
#[cfg(test)]
mod tests_search;
#[cfg(test)]
mod tests_session;
#[cfg(test)]
mod tests_skills;
#[cfg(test)]
mod tests_subagent;
#[cfg(test)]
mod tests_todo;
#[cfg(test)]
mod tests_tools;

use std::path::PathBuf;
use std::sync::Arc;

use oops_proto::{Command, Config, Event, PermissionMode, SessionId, TokenUsage};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use actor::{SessionActor, SessionActorInit};
use checkpoint::CheckpointStore;
pub use checkpoint::list_session_checkpoints;
pub use config::{
    CliOverrides, load_config, load_config_with, load_config_with_cli, load_config_with_cli_layer,
    load_config_with_override_provenance, load_config_with_overrides,
};
pub use error::AgentError;
pub use instructions::{
    active_config_paths, active_instruction_paths, default_global_instructions_path,
};
use journal::SessionJournal;
pub use journal::{
    SessionSummary, default_sessions_dir, delete_session, fork_session, inspect_session,
    journal_path, latest_session_for_workspace, list_sessions,
};
use llm::Provider;
pub use mentions::MAX_MENTION_INLINE_BYTES;
use permission::PermissionGate;
pub use permission::persist_project_permission_rule;
pub use tools::{list_workspace_files, list_workspace_paths};
use workspace::Workspace;
pub use workspace::{ensure_contained_subdir, read_bounded_regular_file};

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 128;

#[derive(Debug, Default, Clone)]
pub struct SessionConfig {
    pub workspace_root: PathBuf,
    /// Additional whitelisted directories outside `workspace_root` (from `--add-dir`).
    pub additional_dirs: Vec<PathBuf>,
    /// Skips interactive approval prompts for gated tools.
    pub yolo: bool,
    pub config: Config,
    /// Tracks explicit CLI `--provider`/`--model` flags so they win over journaled `ConfigChanged` on resume.
    pub cli_overrides: CliOverrides,
    /// Defaults to [`default_sessions_dir`] when `None`.
    pub sessions_dir: Option<PathBuf>,
    /// Resumes an existing session; starts a new one when `None`.
    pub resume_session: Option<SessionId>,
    /// User-global `AGENTS.md` path; `None` skips loading global instructions.
    pub global_instructions_path: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct AgentRuntime;

impl AgentRuntime {
    pub async fn start_session(config: SessionConfig) -> Result<SessionHandle, AgentError> {
        Self::start_session_internal(config, None, Some(llm::build_provider), None, 0, None).await
    }

    /// Uses `provider` for all completions, keeping it across runtime config switches.
    pub async fn start_session_with_provider(
        config: SessionConfig,
        provider: Arc<dyn Provider>,
    ) -> Result<SessionHandle, AgentError> {
        Self::start_session_internal(config, Some(provider), None, None, 0, None).await
    }

    pub(crate) async fn start_child_session(
        config: SessionConfig,
        provider: Arc<dyn Provider>,
        parent_session_id: SessionId,
        nesting_depth: u8,
    ) -> Result<SessionHandle, AgentError> {
        Self::start_session_internal(
            config,
            Some(provider),
            None,
            Some(parent_session_id),
            nesting_depth,
            None,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn start_session_for_test(
        config: SessionConfig,
        provider: Arc<dyn Provider>,
        provider_factory: Option<actor::ProviderFactory>,
        journal_fault: Option<journal::JournalFault>,
    ) -> Result<SessionHandle, AgentError> {
        Self::start_session_internal(
            config,
            Some(provider),
            provider_factory,
            None,
            0,
            journal_fault,
        )
        .await
    }

    async fn start_session_internal(
        mut config: SessionConfig,
        injected_provider: Option<Arc<dyn Provider>>,
        provider_factory: Option<actor::ProviderFactory>,
        parent_session_id: Option<SessionId>,
        nesting_depth: u8,
        #[cfg(test)] journal_fault: Option<journal::JournalFault>,
        #[cfg(not(test))] _journal_fault: Option<()>,
    ) -> Result<SessionHandle, AgentError> {
        let workspace =
            Workspace::with_additional_dirs(&config.workspace_root, &config.additional_dirs)
                .await?;
        let system_prompt = instructions::compose_system_prompt(
            &config.config.system_prompt,
            config.global_instructions_path.as_deref(),
            &workspace,
        )
        .await?;
        if nesting_depth == 0 {
            let trust_store = trust::resolve_session_trust_store(config.sessions_dir.as_deref());
            let _ = trust::enforce_fail_closed_trust(
                workspace.root(),
                &mut config.config,
                trust_store.as_deref(),
            )?;
        }

        let sessions_dir = match config.sessions_dir.clone() {
            Some(dir) => dir,
            None => default_sessions_dir()?,
        };

        let (
            session_id,
            journal,
            compaction_summary,
            active_turns,
            replayed_items,
            todo_items,
            resumed_config_notice,
            session_usage,
        ) = match config.resume_session.clone() {
            Some(existing_id) => {
                let (journal, mut replay) =
                    SessionJournal::open_existing(&sessions_dir, &existing_id).await?;
                let mut config_notice = None;
                if let Some((saved_provider, saved_model)) = replay.last_config_change {
                    let prev_provider = config.config.provider;
                    match (config.cli_overrides.provider, config.cli_overrides.model) {
                        (false, false) => {
                            config
                                .config
                                .switch_provider(saved_provider, Some(saved_model))?;
                            config_notice = Some((
                                config.config.provider,
                                config.config.model.clone(),
                                config.config.reasoning_effort,
                            ));
                        }
                        (false, true) => {
                            let explicit_model = config.config.model.clone();
                            config
                                .config
                                .switch_provider(saved_provider, Some(explicit_model))?;
                            if saved_provider != prev_provider {
                                config_notice = Some((
                                    config.config.provider,
                                    config.config.model.clone(),
                                    config.config.reasoning_effort,
                                ));
                            }
                        }
                        (true, false) => {
                            if saved_provider == config.config.provider {
                                config.config.switch_model(saved_model)?;
                                config_notice = Some((
                                    config.config.provider,
                                    config.config.model.clone(),
                                    config.config.reasoning_effort,
                                ));
                            }
                        }
                        (true, true) => {}
                    }
                }
                if let Some(saved_effort) = replay.last_reasoning_effort
                    && !config.cli_overrides.effort
                    && (!config.cli_overrides.provider
                        || replay.active_provider == Some(config.config.provider))
                {
                    config.config.switch_reasoning_effort(saved_effort);
                    config_notice = Some((
                        config.config.provider,
                        config.config.model.clone(),
                        config.config.reasoning_effort,
                    ));
                }
                if replay.active_provider != Some(config.config.provider) {
                    journal::strip_provider_specific_signatures(&mut replay.active_turns);
                }
                (
                    existing_id,
                    journal,
                    replay.compaction_summary,
                    replay.active_turns,
                    replay.transcript,
                    replay.todo_items,
                    config_notice,
                    replay.session_usage,
                )
            }
            None => {
                let new_id = SessionId::generate();
                let journal = SessionJournal::create_with_parent(
                    &sessions_dir,
                    &new_id,
                    config.config.provider,
                    &config.config.model,
                    workspace.root(),
                    parent_session_id,
                )
                .await?;
                (
                    new_id,
                    journal,
                    None,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    None,
                    TokenUsage::default(),
                )
            }
        };

        let provider = match injected_provider {
            Some(p) => p,
            None => llm::build_provider(&config.config)?,
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let effective_mode = if config.yolo {
            PermissionMode::Bypass
        } else {
            config.config.permission_mode
        };
        config.config.permission_mode = effective_mode;
        let permissions = PermissionGate::new(effective_mode, &config.config.permissions);

        let index_ws_root = workspace.root().to_path_buf();
        let use_host_user_dirs = config.sessions_dir.is_none();
        let session_context_index = tokio::task::spawn_blocking(move || {
            let mut suffix = String::new();
            let user_memory_dir = use_host_user_dirs
                .then(memory::default_user_memory_dir)
                .flatten();
            let user_home = use_host_user_dirs.then(skills::default_user_home).flatten();
            memory::append_dynamic_memory_index(
                &index_ws_root,
                user_memory_dir.as_deref(),
                &mut suffix,
            );
            skills::append_dynamic_skills_index(&index_ws_root, user_home.as_deref(), &mut suffix);
            (!suffix.is_empty()).then_some(suffix)
        })
        .await
        .unwrap_or(None);

        #[cfg(test)]
        let mut journal = journal;
        #[cfg(test)]
        if let Some(fault) = journal_fault {
            journal.set_fault(fault);
        }

        let checkpoints = CheckpointStore::open_sync(&sessions_dir, &session_id);
        let task = SessionActor::spawn(SessionActorInit {
            session_id: session_id.clone(),
            nesting_depth,
            config,
            system_prompt,
            session_context_index,
            workspace,
            permissions,
            provider,
            provider_factory,
            journal,
            checkpoints,
            compaction_summary,
            active_turns,
            replayed_items,
            todo_items,
            resumed_config_notice,
            session_usage,
            cmd_rx,
            event_tx,
            cancel: cancel.clone(),
        });

        Ok(SessionHandle {
            session_id,
            cmd_tx,
            event_rx,
            cancel,
            task: Some(task),
        })
    }
}

/// Handle to a running session actor. Dropping cancels the actor; call [`Self::shutdown`] to await exit.
pub struct SessionHandle {
    session_id: SessionId,
    cmd_tx: mpsc::Sender<Command>,
    event_rx: mpsc::Receiver<Event>,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl SessionHandle {
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub async fn send(&self, command: Command) -> Result<(), AgentError> {
        self.cmd_tx
            .send(command)
            .await
            .map_err(|_| AgentError::SessionClosed)
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        self.event_rx.recv().await
    }

    pub fn try_next_event(&mut self) -> Option<Event> {
        self.event_rx.try_recv().ok()
    }

    /// Cancels the actor and awaits exit. Idempotent.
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

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event as CrosstermEvent, EventStream, KeyEventKind, MouseEventKind};
use futures_util::StreamExt;
use oops_agent::{
    AgentError, AgentRuntime, CliOverrides, SessionConfig, SessionHandle, active_config_paths,
    active_instruction_paths, default_sessions_dir, list_session_checkpoints, list_sessions,
    list_workspace_paths,
};
use oops_proto::{Event, SessionId, ToolKind};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::tui::app::{AppEffect, AppState, MemoryAction, SkillsAction, TuiBootstrap};
use crate::tui::{TerminalPort, clipboard, custom_commands, editor, history};

const MAX_INDEXED_WORKSPACE_FILES: usize = 5_000;
const INDEX_REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);

/// Local filesystem paths injected into the TUI runtime so tests stay isolated
/// inside temporary directories without mocking filesystems.
#[derive(Debug, Clone)]
pub(super) struct TuiPaths {
    pub(super) history_path: Option<PathBuf>,
    pub(super) user_commands_dir: Option<PathBuf>,
    pub(super) user_home: Option<PathBuf>,
    pub(super) user_memory_dir: Option<PathBuf>,
}

impl TuiPaths {
    #[must_use]
    pub(super) fn default_system() -> Self {
        Self {
            history_path: history::default_history_path(),
            user_commands_dir: custom_commands::default_user_commands_dir(),
            user_home: oops_agent::skills::default_user_home(),
            user_memory_dir: oops_agent::memory::default_user_memory_dir(),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn isolated(root: &Path) -> Self {
        Self {
            history_path: Some(root.join("history.jsonl")),
            user_commands_dir: Some(root.join("commands")),
            user_home: Some(root.join("home")),
            user_memory_dir: Some(root.join("memory")),
        }
    }
}

/// Terminal event source feeding [`run_tui_loop`].
pub(super) enum InputDriver {
    Live(Option<EventStream>),
    #[cfg(test)]
    Scripted(mpsc::Receiver<CrosstermEvent>),
}

impl InputDriver {
    async fn next(&mut self) -> Option<io::Result<CrosstermEvent>> {
        match self {
            Self::Live(Some(events)) => events.next().await,
            Self::Live(None) => std::future::pending().await,
            #[cfg(test)]
            Self::Scripted(rx) => rx.recv().await.map(Ok),
        }
    }

    fn pause_for_editor(&mut self) {
        match self {
            Self::Live(stream) => *stream = None,
            #[cfg(test)]
            Self::Scripted(_) => {}
        }
    }

    fn resume_after_editor(&mut self) {
        match self {
            Self::Live(stream) => *stream = Some(EventStream::new()),
            #[cfg(test)]
            Self::Scripted(_) => {}
        }
    }
}

pub(super) struct WorkspaceIndexer {
    root: PathBuf,
    tx: mpsc::Sender<Vec<String>>,
    pub(super) rx: mpsc::Receiver<Vec<String>>,
    active_cancel: Option<CancellationToken>,
    active_task: Option<JoinHandle<()>>,
    debounce: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl WorkspaceIndexer {
    pub(super) fn new(root: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel(2);
        let mut indexer = Self {
            root,
            tx,
            rx,
            active_cancel: None,
            active_task: None,
            debounce: None,
        };
        indexer.spawn_scan();
        indexer
    }

    fn schedule_refresh(&mut self) {
        self.debounce = Some(Box::pin(tokio::time::sleep(INDEX_REFRESH_DEBOUNCE)));
    }

    pub(super) fn spawn_scan(&mut self) {
        self.debounce = None;
        if let Some(prev_cancel) = self.active_cancel.take() {
            prev_cancel.cancel();
        }
        // Reap any already-finished handle; in-flight scans exit promptly on cancel.
        if let Some(prev_task) = self.active_task.take() {
            prev_task.abort();
        }
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let root = self.root.clone();
        let tx = self.tx.clone();
        let task = tokio::spawn(async move {
            if let Ok(paths) =
                list_workspace_paths(&root, MAX_INDEXED_WORKSPACE_FILES, task_cancel).await
            {
                let _ = tx.send(paths).await;
            }
        });
        self.active_cancel = Some(cancel);
        self.active_task = Some(task);
    }

    pub(super) async fn shutdown(&mut self) {
        self.debounce = None;
        if let Some(cancel) = self.active_cancel.take() {
            cancel.cancel();
        }
        if let Some(task) = self.active_task.take() {
            let _ = task.await;
        }
    }
}

pub(super) async fn load_bootstrap(config: &SessionConfig, paths: &TuiPaths) -> TuiBootstrap {
    let config_sources = active_config_paths(&config.workspace_root)
        .into_iter()
        .map(|p| p.display().to_string())
        .collect();
    let loaded_instructions = active_instruction_paths(
        &config.workspace_root,
        config.global_instructions_path.as_deref(),
    )
    .into_iter()
    .map(|p| p.display().to_string())
    .collect();
    let persisted_history = if let Some(history_path) = paths.history_path.clone() {
        tokio::task::spawn_blocking(move || {
            history::load_history(&history_path, history::MAX_PERSISTED_HISTORY)
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let custom_commands = {
        let root = config.workspace_root.clone();
        let user_dir = paths.user_commands_dir.clone();
        tokio::task::spawn_blocking(move || {
            custom_commands::load_custom_commands(&root, user_dir.as_deref())
        })
        .await
        .unwrap_or_default()
    };
    TuiBootstrap {
        config_sources,
        loaded_instructions,
        persisted_history,
        custom_commands,
    }
}

/// Bundled runtime dependencies passed through the TUI loop and effect executor.
pub(super) struct RuntimeContext<'a, T: TerminalPort> {
    pub(super) session: &'a mut SessionHandle,
    pub(super) config: &'a mut SessionConfig,
    pub(super) app: &'a mut AppState,
    pub(super) terminal: &'a mut T,
    pub(super) input: &'a mut InputDriver,
    pub(super) paths: &'a TuiPaths,
}

/// Runs the interactive TUI loop with guaranteed [`WorkspaceIndexer`] and
/// [`SessionHandle`] teardown on both clean exit and error paths.
pub(super) async fn run_session_with_terminal<T: TerminalPort>(
    ctx: &mut RuntimeContext<'_, T>,
    initial_prompt: Option<String>,
) -> Result<()> {
    let mut indexer = WorkspaceIndexer::new(ctx.config.workspace_root.clone());

    let run_result = run_tui_loop(ctx, &mut indexer, initial_prompt).await;

    indexer.shutdown().await;
    let shutdown_result = ctx.session.shutdown().await;

    run_result?;
    shutdown_result?;
    Ok(())
}

async fn run_tui_loop<T: TerminalPort>(
    ctx: &mut RuntimeContext<'_, T>,
    indexer: &mut WorkspaceIndexer,
    initial_prompt: Option<String>,
) -> Result<()> {
    let mut pending_initial_prompt = initial_prompt.filter(|p| !p.trim().is_empty());
    let bell_enabled = bell_enabled_from_env();

    ctx.terminal.draw(ctx.app)?;

    loop {
        tokio::select! {
            maybe_files = indexer.rx.recv() => {
                if let Some(files) = maybe_files {
                    ctx.app.set_workspace_files(files);
                    ctx.terminal.draw(ctx.app)?;
                }
            }
            () = async {
                match &mut indexer.debounce {
                    Some(sleep) => sleep.as_mut().await,
                    None => std::future::pending().await,
                }
            }, if indexer.debounce.is_some() => {
                indexer.spawn_scan();
            }
            maybe_agent_event = ctx.session.next_event() => {
                let Some(event) = maybe_agent_event else {
                    break;
                };
                if should_refresh_workspace_index(&event) {
                    indexer.schedule_refresh();
                }
                sync_runtime_config(ctx.config, &event);
                ctx.app.apply_agent_event(event);
                while let Some(queued) = ctx.session.try_next_event() {
                    if should_refresh_workspace_index(&queued) {
                        indexer.schedule_refresh();
                    }
                    sync_runtime_config(ctx.config, &queued);
                    ctx.app.apply_agent_event(queued);
                }
                if ctx.app.session_id().is_some()
                    && let Some(prompt) = pending_initial_prompt.take()
                    && let Some(cmd) = ctx.app.submit_initial_prompt(prompt)
                    && ctx.session.send(cmd).await.is_err()
                {
                    break;
                }
                let queued_effects = ctx.app.take_queued_dispatch_effects();
                if execute_app_effects(queued_effects, ctx).await? {
                    break;
                }
                ctx.terminal.draw(ctx.app)?;
                if bell_enabled && ctx.app.take_pending_bell() {
                    let _ = ctx.terminal.write_escape(b"\x07");
                }
            }
            maybe_term_event = ctx.input.next() => {
                let Some(term_res) = maybe_term_event else {
                    break;
                };
                match term_res? {
                    CrosstermEvent::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        let effects = ctx.app.handle_key(key);
                        if execute_app_effects(effects, ctx).await? {
                            break;
                        }
                        ctx.terminal.draw(ctx.app)?;
                    }
                    CrosstermEvent::Paste(text) => {
                        ctx.app.handle_paste(&text);
                        ctx.terminal.draw(ctx.app)?;
                    }
                    CrosstermEvent::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            ctx.app.handle_mouse_scroll(true);
                            ctx.terminal.draw(ctx.app)?;
                        }
                        MouseEventKind::ScrollDown => {
                            ctx.app.handle_mouse_scroll(false);
                            ctx.terminal.draw(ctx.app)?;
                        }
                        _ => {}
                    },
                    CrosstermEvent::Resize(_, _) => {
                        ctx.terminal.draw(ctx.app)?;
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

pub(super) async fn execute_app_effects<T: TerminalPort>(
    effects: Vec<AppEffect>,
    ctx: &mut RuntimeContext<'_, T>,
) -> Result<bool> {
    execute_app_effects_with(effects, ctx, AgentRuntime::start_session).await
}

pub(super) async fn execute_app_effects_with<T, F, Fut>(
    effects: Vec<AppEffect>,
    ctx: &mut RuntimeContext<'_, T>,
    mut start_session: F,
) -> Result<bool>
where
    T: TerminalPort,
    F: FnMut(SessionConfig) -> Fut,
    Fut: Future<Output = std::result::Result<SessionHandle, AgentError>>,
{
    let mut pending: VecDeque<AppEffect> = effects.into();
    while let Some(effect) = pending.pop_front() {
        match effect {
            AppEffect::SendCommand(cmd) => {
                if let oops_proto::Command::SubmitPrompt { ref prompt } = cmd
                    && let Some(history_path) = ctx.paths.history_path.clone()
                {
                    let entry = prompt.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        history::append_history_entry(&history_path, &entry);
                    })
                    .await;
                }
                if ctx.session.send(cmd).await.is_err() {
                    return Ok(true);
                }
            }
            AppEffect::ClearSession => {
                replace_session_with(
                    ctx.session,
                    ctx.config,
                    ctx.app,
                    None,
                    Some("Started a fresh session (previous session preserved).".to_string()),
                    "failed to start new session",
                    &mut start_session,
                )
                .await?;
            }
            AppEffect::OpenRewindPicker => {
                let Some(session_id) = ctx.app.session_id().cloned() else {
                    ctx.app
                        .push_notice("Session is still starting.".to_string());
                    continue;
                };
                let sessions_dir = match ctx.config.sessions_dir.clone() {
                    Some(dir) => Ok(dir),
                    None => default_sessions_dir(),
                };
                match sessions_dir {
                    Ok(dir) => {
                        let checkpoints = list_session_checkpoints(&dir, &session_id);
                        ctx.app.open_rewind_modal(checkpoints);
                    }
                    Err(err) => ctx.app.push_error(err.to_string()),
                }
            }
            AppEffect::OpenSessionsPicker => {
                let sessions_dir = match ctx.config.sessions_dir.clone() {
                    Some(dir) => Ok(dir),
                    None => default_sessions_dir(),
                };
                match sessions_dir {
                    Ok(dir) => match list_sessions(&dir, Some(&ctx.config.workspace_root)).await {
                        Ok(list) => ctx.app.open_sessions_modal(list),
                        Err(err) => ctx
                            .app
                            .push_error(format!("failed to list sessions: {err}")),
                    },
                    Err(err) => ctx.app.push_error(err.to_string()),
                }
            }
            AppEffect::SwitchSession(target_id) => {
                switch_session_with(
                    ctx.session,
                    ctx.config,
                    ctx.app,
                    target_id,
                    &mut start_session,
                )
                .await?;
            }
            AppEffect::CopyToClipboard { label, content } => {
                match clipboard::build_osc52_sequence(&content) {
                    Ok(seq) => {
                        if let Err(err) = ctx.terminal.write_escape(seq.as_bytes()) {
                            ctx.app.push_error(format!(
                                "failed to write OSC 52 clipboard sequence: {err}"
                            ));
                        } else {
                            ctx.app.push_notice(format!(
                                "Copied {label} ({} bytes) via OSC 52.",
                                content.len()
                            ));
                        }
                    }
                    Err(reason) => ctx.app.push_error(reason),
                }
            }
            AppEffect::PasteClipboardImage => {
                let root = ctx.config.workspace_root.clone();
                let res =
                    tokio::task::spawn_blocking(move || clipboard::save_clipboard_image(&root))
                        .await
                        .unwrap_or_else(|err| Err(format!("clipboard task failed: {err}")));
                match res {
                    Ok(rel) => ctx.app.attach_clipboard_image(&rel),
                    Err(reason) => ctx.app.push_error(reason),
                }
            }
            AppEffect::MemoryCommand(action) => {
                let root = ctx.config.workspace_root.clone();
                let user_dir = ctx.paths.user_memory_dir.clone();
                let res = tokio::task::spawn_blocking(move || {
                    handle_memory_command(&root, user_dir.as_deref(), &action)
                })
                .await
                .unwrap_or_else(|err| Err(format!("memory task failed: {err}")));
                match res {
                    Ok(msg) => ctx.app.push_notice(msg),
                    Err(err) => ctx.app.push_error(err),
                }
            }
            AppEffect::SkillsCommand(action) => {
                let root = ctx.config.workspace_root.clone();
                let user_home = ctx.paths.user_home.clone();
                let res = tokio::task::spawn_blocking(move || {
                    handle_skills_command(&root, user_home.as_deref(), &action)
                })
                .await
                .unwrap_or_else(|err| Err(format!("skills task failed: {err}")));
                match res {
                    Ok(SkillsCommandOutcome::Notice(msg)) => ctx.app.push_notice(msg),
                    Ok(SkillsCommandOutcome::DispatchPrompt {
                        skill_name,
                        source_label,
                        prompt,
                    }) => {
                        ctx.app.push_notice(format!(
                            "Loaded skill `{skill_name}` [{source_label}] on demand."
                        ));
                        let follow_up = ctx.app.dispatch_prompt(prompt);
                        for next in follow_up.into_iter().rev() {
                            pending.push_front(next);
                        }
                    }
                    Err(err) => ctx.app.push_error(err),
                }
            }
            AppEffect::OpenExternalEditor => match editor::resolve_editor_command() {
                Ok(cmd) => {
                    let initial_draft = ctx.app.expanded_composer_text();
                    ctx.input.pause_for_editor();
                    ctx.terminal.suspend()?;
                    let outcome = editor::edit_draft_with_editor(&cmd, &initial_draft).await;
                    let resume_res = ctx.terminal.resume();
                    ctx.input.resume_after_editor();
                    resume_res?;
                    match outcome {
                        Ok(edited) => ctx.app.apply_external_editor_draft(&edited),
                        Err(err) => {
                            ctx.app.push_error(format!("external editor failed: {err}"));
                        }
                    }
                }
                Err(err) => {
                    ctx.app
                        .push_error(format!("invalid external editor configuration: {err}"));
                }
            },
            AppEffect::Redraw => {
                ctx.terminal.clear()?;
            }
            AppEffect::Quit => {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn should_refresh_workspace_index(event: &Event) -> bool {
    matches!(
        event,
        Event::ToolCallCompleted {
            tool: ToolKind::Write | ToolKind::Bash,
            ok: true,
            ..
        } | Event::LocalShellCompleted { ok: true, .. }
    )
}

fn bell_enabled_from_env() -> bool {
    !matches!(
        std::env::var("OOPS_BELL")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

enum SkillsCommandOutcome {
    Notice(String),
    DispatchPrompt {
        skill_name: String,
        source_label: &'static str,
        prompt: String,
    },
}

fn handle_skills_command(
    workspace_root: &Path,
    user_home: Option<&Path>,
    action: &SkillsAction,
) -> Result<SkillsCommandOutcome, String> {
    use oops_agent::skills::{
        discover_skills, format_loaded_skill_prompt, format_skills_listing, load_skill,
    };

    match action {
        SkillsAction::List => {
            let skills = discover_skills(workspace_root, user_home);
            Ok(SkillsCommandOutcome::Notice(format_skills_listing(&skills)))
        }
        SkillsAction::Show { name } => {
            let loaded = load_skill(workspace_root, user_home, name)?;
            Ok(SkillsCommandOutcome::Notice(format!(
                "Skill `{}` [{}] ({}):\n{}",
                loaded.summary.name,
                loaded.summary.source.label(),
                loaded.summary.display_path,
                loaded.body
            )))
        }
        SkillsAction::Run { name, task } => {
            let loaded = load_skill(workspace_root, user_home, name)?;
            let prompt = format_loaded_skill_prompt(&loaded, task.as_deref());
            Ok(SkillsCommandOutcome::DispatchPrompt {
                skill_name: loaded.summary.name,
                source_label: loaded.summary.source.label(),
                prompt,
            })
        }
    }
}

fn handle_memory_command(
    workspace_root: &Path,
    user_dir: Option<&Path>,
    action: &MemoryAction,
) -> Result<String, String> {
    use oops_agent::memory::{
        MemoryScope, clear_memories, delete_memory, list_memories, read_memory, save_memory,
    };

    match action {
        MemoryAction::List => {
            let items = list_memories(workspace_root, user_dir);
            if items.is_empty() {
                return Ok(
                    "No memories saved yet. Use `/memory add <name> <text>` to save one."
                        .to_string(),
                );
            }
            let mut lines = vec!["Saved memories:".to_string()];
            for item in items {
                lines.push(format!(
                    "  [{}] {} — {}",
                    item.scope.as_str(),
                    item.name,
                    item.summary
                ));
            }
            Ok(lines.join("\n"))
        }
        MemoryAction::Add { name, content } => {
            let path = save_memory(
                workspace_root,
                user_dir,
                MemoryScope::Project,
                name,
                content,
            )?;
            Ok(format!(
                "Saved project memory `{name}` to {}",
                path.display()
            ))
        }
        MemoryAction::Show { name } => {
            let text = read_memory(workspace_root, user_dir, MemoryScope::Project, name)
                .or_else(|_| read_memory(workspace_root, user_dir, MemoryScope::User, name))?;
            Ok(format!("Memory `{name}`:\n{text}"))
        }
        MemoryAction::Delete { name } => {
            delete_memory(workspace_root, user_dir, MemoryScope::Project, name)?;
            Ok(format!("Deleted project memory `{name}`."))
        }
        MemoryAction::Clear => {
            let count = clear_memories(workspace_root, user_dir, MemoryScope::Project)?;
            Ok(format!("Cleared {count} project memory entries."))
        }
    }
}

#[cfg(test)]
pub(super) async fn clear_session(
    session: &mut SessionHandle,
    config: &mut SessionConfig,
    app: &mut AppState,
) -> Result<()> {
    replace_session_with(
        session,
        config,
        app,
        None,
        Some("Started a fresh session (previous session preserved).".to_string()),
        "failed to start new session",
        AgentRuntime::start_session,
    )
    .await
}

#[cfg(test)]
pub(super) async fn switch_session(
    session: &mut SessionHandle,
    config: &mut SessionConfig,
    app: &mut AppState,
    target_id: SessionId,
) -> Result<()> {
    switch_session_with(session, config, app, target_id, AgentRuntime::start_session).await
}

async fn switch_session_with<F, Fut>(
    session: &mut SessionHandle,
    config: &mut SessionConfig,
    app: &mut AppState,
    target_id: SessionId,
    start: F,
) -> Result<()>
where
    F: FnOnce(SessionConfig) -> Fut,
    Fut: Future<Output = std::result::Result<SessionHandle, AgentError>>,
{
    if session.session_id() == &target_id || app.session_id() == Some(&target_id) {
        app.push_notice(format!("Already viewing session {target_id}."));
        return Ok(());
    }
    let error_prefix = format!("failed to switch to session {target_id}");
    replace_session_with(
        session,
        config,
        app,
        Some(target_id),
        None,
        &error_prefix,
        start,
    )
    .await
}

pub(super) async fn replace_session_with<F, Fut>(
    session: &mut SessionHandle,
    config: &mut SessionConfig,
    app: &mut AppState,
    next_resume: Option<SessionId>,
    initial_notice: Option<String>,
    error_prefix: &str,
    start: F,
) -> Result<()>
where
    F: FnOnce(SessionConfig) -> Fut,
    Fut: Future<Output = std::result::Result<SessionHandle, AgentError>>,
{
    let mut next_config = config.clone();
    next_config.resume_session = next_resume;
    next_config.cli_overrides = CliOverrides::default();
    match start(next_config.clone()).await {
        Ok(mut next_session) => {
            if let Err(err) = session.shutdown().await {
                let _ = next_session.shutdown().await;
                return Err(err.into());
            }
            *session = next_session;
            *config = next_config;
            app.reset_for_new_session(initial_notice);
            Ok(())
        }
        Err(err) => {
            app.push_error(format!("{error_prefix}: {err}"));
            Ok(())
        }
    }
}

pub(super) fn sync_runtime_config(config: &mut SessionConfig, event: &Event) {
    match event {
        Event::ConfigUpdated {
            provider,
            model,
            reasoning_effort,
        } => {
            let _ = config
                .config
                .switch_provider(*provider, Some(model.clone()));
            config.config.switch_reasoning_effort(*reasoning_effort);
        }
        Event::PermissionModeUpdated { mode } => {
            config.config.permission_mode = *mode;
        }
        Event::PermissionRulesUpdated { rules } => {
            config.config.permissions = rules.clone();
        }
        _ => {}
    }
}

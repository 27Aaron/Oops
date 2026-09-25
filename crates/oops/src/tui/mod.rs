mod app;
mod app_input;
mod clipboard;
mod completion;
mod composer;
mod custom_commands;
mod editor;
mod history;
mod keymap;
mod markdown;
mod modals;
mod slash;
mod status;
mod transcript;
mod ui;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_completion;
#[cfg(test)]
mod tests_coverage;
#[cfg(test)]
mod tests_editor;
#[cfg(test)]
mod tests_keymap;
#[cfg(test)]
mod tests_lifecycle;
#[cfg(test)]
mod tests_local_shell;
#[cfg(test)]
mod tests_markdown;
#[cfg(test)]
mod tests_queue;

use std::future::Future;
use std::io::{self, Stdout, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as CrosstermEvent, EventStream, KeyEventKind, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use oops_agent::{
    AgentError, AgentRuntime, CliOverrides, SessionConfig, SessionHandle, active_config_paths,
    active_instruction_paths, default_sessions_dir, list_session_checkpoints, list_sessions,
    list_workspace_paths, persist_project_permission_rule,
};
use oops_proto::{Event, SessionId, ToolKind};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use app::{AppEffect, AppState};
use completion::ProviderProfileSummary;

const MAX_INDEXED_WORKSPACE_FILES: usize = 5_000;
const INDEX_REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: Once = Once::new();

fn write_terminal_restore(out: &mut impl io::Write) -> io::Result<()> {
    execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    )
}

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = write_terminal_restore(&mut out);
}

fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
                restore_terminal_best_effort();
            }
            prev(info);
        }));
    });
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
                restore_terminal_best_effort();
                Err(err.into())
            }
        }
    }

    fn draw(&mut self, app: &mut AppState) -> Result<()> {
        self.terminal.draw(|frame| ui::render(frame, app))?;
        Ok(())
    }

    fn clear(&mut self) -> Result<()> {
        self.terminal.clear()?;
        Ok(())
    }

    fn write_terminal_escape(&mut self, bytes: &[u8]) -> Result<()> {
        self.terminal.backend_mut().write_all(bytes)?;
        self.terminal.backend_mut().flush()?;
        Ok(())
    }

    fn suspend(&mut self) -> Result<()> {
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        disable_raw_mode()?;
        write_terminal_restore(self.terminal.backend_mut())?;
        self.terminal.backend_mut().flush()?;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        enable_raw_mode()?;
        if let Err(err) = execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        self.terminal.clear()?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

struct WorkspaceIndexer {
    root: PathBuf,
    tx: mpsc::Sender<Vec<String>>,
    rx: mpsc::Receiver<Vec<String>>,
    active_cancel: Option<CancellationToken>,
    active_task: Option<JoinHandle<()>>,
    debounce: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl WorkspaceIndexer {
    fn new(root: PathBuf) -> Self {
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

    fn spawn_scan(&mut self) {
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

    async fn shutdown(&mut self) {
        self.debounce = None;
        if let Some(cancel) = self.active_cancel.take() {
            cancel.cancel();
        }
        if let Some(task) = self.active_task.take() {
            let _ = task.await;
        }
    }
}

pub(crate) async fn run(
    mut config: SessionConfig,
    initial_prompt: Option<String>,
    open_sessions_picker: bool,
) -> Result<()> {
    let mut app = AppState::new(
        config.config.provider,
        config.config.model.clone(),
        &config.workspace_root,
        config.yolo,
    );
    app.reasoning_effort = config.config.reasoning_effort;
    app.permission_mode = config.config.permission_mode;
    app.permission_rules = config.config.permissions.clone();
    app.auto_compact_tokens = config.config.auto_compact_tokens;
    app.config_sources = active_config_paths(&config.workspace_root)
        .into_iter()
        .map(|p| p.display().to_string())
        .collect();
    app.loaded_instructions = active_instruction_paths(
        &config.workspace_root,
        config.global_instructions_path.as_deref(),
    )
    .into_iter()
    .map(|p| p.display().to_string())
    .collect();
    app.set_model_profiles(config.config.model_profiles.clone());
    app.set_model_pricing(config.config.model_pricing.clone());
    if let Some(history_path) = history::default_history_path() {
        let entries = tokio::task::spawn_blocking(move || {
            history::load_history(&history_path, history::MAX_PERSISTED_HISTORY)
        })
        .await
        .unwrap_or_default();
        for entry in entries {
            app.composer.seed_history(&entry);
        }
    }
    {
        let root = config.workspace_root.clone();
        let user_dir = custom_commands::default_user_commands_dir();
        let loaded = tokio::task::spawn_blocking(move || {
            custom_commands::load_custom_commands(&root, user_dir.as_deref())
        })
        .await
        .unwrap_or_default();
        app.set_custom_commands(loaded);
    }
    app.set_provider_profiles(
        config
            .config
            .provider_profiles
            .iter()
            .map(|(&provider, profile)| ProviderProfileSummary {
                provider,
                model: profile.model.clone(),
                has_api_key: profile.api_key.is_some(),
            })
            .collect(),
    );

    if open_sessions_picker {
        match default_sessions_dir() {
            Ok(dir) => match list_sessions(&dir, Some(&config.workspace_root)).await {
                Ok(sessions) => app.open_sessions_modal(sessions),
                Err(err) => app.push_error(format!("Failed to list sessions: {err}")),
            },
            Err(err) => app.push_error(format!("Sessions directory unavailable: {err}")),
        }
    }

    let mut session = AgentRuntime::start_session(config.clone()).await?;
    let mut indexer = WorkspaceIndexer::new(config.workspace_root.clone());

    let run_result = run_tui_loop(
        &mut session,
        &mut config,
        &mut app,
        &mut indexer,
        initial_prompt,
    )
    .await;

    indexer.shutdown().await;
    let shutdown_result = session.shutdown().await;

    run_result?;
    shutdown_result?;
    Ok(())
}

#[cfg(test)]
async fn run_with_cleanup<F>(
    session: &mut SessionHandle,
    index_cancel: &CancellationToken,
    index_task: JoinHandle<()>,
    body: F,
) -> Result<()>
where
    F: AsyncFnOnce(&mut SessionHandle) -> Result<()>,
{
    let _index_drop_guard = index_cancel.clone().drop_guard();
    let run_result = body(session).await;

    index_cancel.cancel();
    let _ = index_task.await;
    let shutdown_result = session.shutdown().await;

    run_result?;
    shutdown_result?;
    Ok(())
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
    workspace_root: &std::path::Path,
    args: &str,
) -> Result<SkillsCommandOutcome, String> {
    use oops_agent::skills::{
        default_user_home, discover_skills, format_loaded_skill_prompt, format_skills_listing,
        load_skill,
    };

    let home = default_user_home();
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        let skills = discover_skills(workspace_root, home.as_deref());
        return Ok(SkillsCommandOutcome::Notice(format_skills_listing(&skills)));
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();

    if first.eq_ignore_ascii_case("show") || first.eq_ignore_ascii_case("read") {
        if rest.is_empty() {
            return Err("Usage: /skills show <name>".to_string());
        }
        let loaded = load_skill(workspace_root, home.as_deref(), rest)?;
        return Ok(SkillsCommandOutcome::Notice(format!(
            "Skill `{}` [{}] ({}):\n{}",
            loaded.summary.name,
            loaded.summary.source.label(),
            loaded.summary.display_path,
            loaded.body
        )));
    }

    let loaded = load_skill(workspace_root, home.as_deref(), first)?;
    let task = (!rest.is_empty()).then_some(rest);
    let prompt = format_loaded_skill_prompt(&loaded, task);
    Ok(SkillsCommandOutcome::DispatchPrompt {
        skill_name: loaded.summary.name,
        source_label: loaded.summary.source.label(),
        prompt,
    })
}

fn handle_memory_command(workspace_root: &std::path::Path, args: &str) -> Result<String, String> {
    use oops_agent::memory::{
        MemoryScope, clear_memories, default_user_memory_dir, delete_memory, list_memories,
        read_memory, save_memory,
    };

    let user_dir = default_user_memory_dir();
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
        let items = list_memories(workspace_root, user_dir.as_deref());
        if items.is_empty() {
            return Ok(
                "No memories saved yet. Use `/memory add <name> <text>` to save one.".to_string(),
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
        return Ok(lines.join("\n"));
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    match sub.as_str() {
        "add" | "save" => {
            let mut add_parts = rest.splitn(2, char::is_whitespace);
            let name = add_parts.next().unwrap_or("").trim();
            let content = add_parts.next().unwrap_or("").trim();
            if name.is_empty() || content.is_empty() {
                return Err("Usage: /memory add <name> <content>".to_string());
            }
            let path = save_memory(
                workspace_root,
                user_dir.as_deref(),
                MemoryScope::Project,
                name,
                content,
            )?;
            Ok(format!(
                "Saved project memory `{name}` to {}",
                path.display()
            ))
        }
        "show" | "read" => {
            if rest.is_empty() {
                return Err("Usage: /memory show <name>".to_string());
            }
            let text = read_memory(
                workspace_root,
                user_dir.as_deref(),
                MemoryScope::Project,
                rest,
            )
            .or_else(|_| {
                read_memory(workspace_root, user_dir.as_deref(), MemoryScope::User, rest)
            })?;
            Ok(format!("Memory `{rest}`:\n{text}"))
        }
        "delete" | "rm" => {
            if rest.is_empty() {
                return Err("Usage: /memory delete <name>".to_string());
            }
            delete_memory(
                workspace_root,
                user_dir.as_deref(),
                MemoryScope::Project,
                rest,
            )?;
            Ok(format!("Deleted project memory `{rest}`."))
        }
        "clear" => {
            let count = clear_memories(workspace_root, user_dir.as_deref(), MemoryScope::Project)?;
            Ok(format!("Cleared {count} project memory entries."))
        }
        _ => Err(
            "Usage: /memory [list | add <name> <content> | show <name> | delete <name> | clear]"
                .to_string(),
        ),
    }
}

async fn run_tui_loop(
    session: &mut SessionHandle,
    config: &mut SessionConfig,
    app: &mut AppState,
    indexer: &mut WorkspaceIndexer,
    initial_prompt: Option<String>,
) -> Result<()> {
    let mut pending_initial_prompt = initial_prompt.filter(|p| !p.trim().is_empty());
    let bell_enabled = bell_enabled_from_env();
    let mut guard = TerminalGuard::enter()?;
    let mut input_events = Some(EventStream::new());

    guard.draw(app)?;

    loop {
        tokio::select! {
            maybe_files = indexer.rx.recv() => {
                if let Some(files) = maybe_files {
                    app.set_workspace_files(files);
                    guard.draw(app)?;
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
            maybe_agent_event = session.next_event() => {
                let Some(event) = maybe_agent_event else {
                    break;
                };
                if should_refresh_workspace_index(&event) {
                    indexer.schedule_refresh();
                }
                sync_runtime_config(config, &event);
                app.apply_agent_event(event);
                while let Some(queued) = session.try_next_event() {
                    if should_refresh_workspace_index(&queued) {
                        indexer.schedule_refresh();
                    }
                    sync_runtime_config(config, &queued);
                    app.apply_agent_event(queued);
                }
                if app.session_id.is_some()
                    && let Some(prompt) = pending_initial_prompt.take()
                    && let Some(cmd) = app.submit_initial_prompt(prompt)
                    && session.send(cmd).await.is_err()
                {
                    break;
                }
                let queued_effects = app.take_queued_dispatch_effects();
                if execute_app_effects(
                    queued_effects,
                    session,
                    config,
                    app,
                    &mut guard,
                    &mut input_events,
                )
                .await?
                {
                    break;
                }
                guard.draw(app)?;
                if bell_enabled && app.take_pending_bell() {
                    let _ = guard.write_terminal_escape(b"\x07");
                }
            }
            maybe_term_event = next_terminal_event(&mut input_events) => {
                let Some(term_res) = maybe_term_event else {
                    break;
                };
                match term_res? {
                    CrosstermEvent::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        let effects = app.handle_key(key);
                        if execute_app_effects(
                            effects,
                            session,
                            config,
                            app,
                            &mut guard,
                            &mut input_events,
                        )
                        .await?
                        {
                            break;
                        }
                        guard.draw(app)?;
                    }
                    CrosstermEvent::Paste(text) => {
                        app.handle_paste(&text);
                        guard.draw(app)?;
                    }
                    CrosstermEvent::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            app.handle_mouse_scroll(true);
                            guard.draw(app)?;
                        }
                        MouseEventKind::ScrollDown => {
                            app.handle_mouse_scroll(false);
                            guard.draw(app)?;
                        }
                        _ => {}
                    },
                    CrosstermEvent::Resize(_, _) => {
                        guard.draw(app)?;
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

async fn next_terminal_event(
    stream: &mut Option<EventStream>,
) -> Option<io::Result<CrosstermEvent>> {
    match stream {
        Some(events) => events.next().await,
        None => std::future::pending().await,
    }
}

async fn execute_app_effects(
    effects: Vec<AppEffect>,
    session: &mut SessionHandle,
    config: &mut SessionConfig,
    app: &mut AppState,
    guard: &mut TerminalGuard,
    input_events: &mut Option<EventStream>,
) -> Result<bool> {
    for effect in effects {
        match effect {
            AppEffect::SendCommand(cmd) => {
                if let oops_proto::Command::SubmitPrompt { ref prompt } = cmd
                    && let Some(history_path) = history::default_history_path()
                {
                    let entry = prompt.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        history::append_history_entry(&history_path, &entry);
                    })
                    .await;
                }
                if session.send(cmd).await.is_err() {
                    return Ok(true);
                }
            }
            AppEffect::ClearSession => {
                clear_session(session, config, app).await?;
            }
            AppEffect::OpenRewindPicker => {
                let Some(session_id) = app.session_id.clone() else {
                    app.push_notice("Session is still starting.".to_string());
                    continue;
                };
                let sessions_dir = match config.sessions_dir.clone() {
                    Some(dir) => Ok(dir),
                    None => default_sessions_dir(),
                };
                match sessions_dir {
                    Ok(dir) => {
                        let checkpoints = list_session_checkpoints(&dir, &session_id);
                        app.open_rewind_modal(checkpoints);
                    }
                    Err(err) => app.push_error(err.to_string()),
                }
            }
            AppEffect::OpenSessionsPicker => {
                let sessions_dir = match config.sessions_dir.clone() {
                    Some(dir) => Ok(dir),
                    None => default_sessions_dir(),
                };
                match sessions_dir {
                    Ok(dir) => match list_sessions(&dir, Some(&config.workspace_root)).await {
                        Ok(list) => app.open_sessions_modal(list),
                        Err(err) => app.push_error(format!("failed to list sessions: {err}")),
                    },
                    Err(err) => app.push_error(err.to_string()),
                }
            }
            AppEffect::SwitchSession(target_id) => {
                switch_session(session, config, app, target_id).await?;
            }
            AppEffect::CopyToClipboard { label, content } => {
                match clipboard::build_osc52_sequence(&content) {
                    Ok(seq) => {
                        if let Err(err) = guard.write_terminal_escape(seq.as_bytes()) {
                            app.push_error(format!(
                                "failed to write OSC 52 clipboard sequence: {err}"
                            ));
                        } else {
                            app.push_notice(format!(
                                "Copied {label} ({} bytes) via OSC 52.",
                                content.len()
                            ));
                        }
                    }
                    Err(reason) => app.push_error(reason),
                }
            }
            AppEffect::PasteClipboardImage => {
                let root = config.workspace_root.clone();
                let res =
                    tokio::task::spawn_blocking(move || clipboard::save_clipboard_image(&root))
                        .await
                        .unwrap_or_else(|err| Err(format!("clipboard task failed: {err}")));
                match res {
                    Ok(rel) => {
                        app.composer.insert_paste(&format!("@{rel} "));
                        app.sync_completion_popup();
                        app.push_notice(format!("Attached clipboard image: @{rel}"));
                    }
                    Err(reason) => app.push_error(reason),
                }
            }
            AppEffect::MemoryCommand(args) => {
                let root = config.workspace_root.clone();
                let res = tokio::task::spawn_blocking(move || handle_memory_command(&root, &args))
                    .await
                    .unwrap_or_else(|err| Err(format!("memory task failed: {err}")));
                match res {
                    Ok(msg) => app.push_notice(msg),
                    Err(err) => app.push_error(err),
                }
            }
            AppEffect::SkillsCommand(args) => {
                let root = config.workspace_root.clone();
                let res = tokio::task::spawn_blocking(move || handle_skills_command(&root, &args))
                    .await
                    .unwrap_or_else(|err| Err(format!("skills task failed: {err}")));
                match res {
                    Ok(SkillsCommandOutcome::Notice(msg)) => app.push_notice(msg),
                    Ok(SkillsCommandOutcome::DispatchPrompt {
                        skill_name,
                        source_label,
                        prompt,
                    }) => {
                        app.push_notice(format!(
                            "Loaded skill `{skill_name}` [{source_label}] on demand."
                        ));
                        let follow_up = app.dispatch_prompt(prompt);
                        for next in follow_up {
                            if let AppEffect::SendCommand(cmd) = next {
                                session.send(cmd).await?;
                            }
                        }
                    }
                    Err(err) => app.push_error(err),
                }
            }
            AppEffect::PersistPermissionRule { bucket, rule } => {
                match persist_project_permission_rule(&config.workspace_root, &bucket, &rule).await
                {
                    Ok(()) => {
                        let target_list = match bucket.as_str() {
                            "allow" => &mut app.permission_rules.allow,
                            "ask" => &mut app.permission_rules.ask,
                            _ => &mut app.permission_rules.deny,
                        };
                        if !target_list.iter().any(|r| r == &rule) {
                            target_list.push(rule.clone());
                        }
                        config.config.permissions = app.permission_rules.clone();
                        app.push_notice(format!(
                            "Saved `[permissions].{bucket}` rule `{rule}` to `.oops/config.toml` (takes full effect on new sessions)."
                        ));
                    }
                    Err(err) => app.push_error(err),
                }
            }
            AppEffect::OpenExternalEditor => match editor::resolve_editor_command() {
                Ok(cmd) => {
                    let initial_draft = app.composer.expanded_text();
                    *input_events = None;
                    guard.suspend()?;
                    let outcome = editor::edit_draft_with_editor(&cmd, &initial_draft).await;
                    let resume_res = guard.resume();
                    *input_events = Some(EventStream::new());
                    resume_res?;
                    match outcome {
                        Ok(edited) => {
                            app.composer.apply_external_editor_text(&edited);
                            app.sync_completion_popup();
                            app.footer_notice = Some(
                                "Loaded draft from external editor (press Enter to send)."
                                    .to_string(),
                            );
                        }
                        Err(err) => {
                            app.push_error(format!("external editor failed: {err}"));
                        }
                    }
                }
                Err(err) => {
                    app.push_error(format!("invalid external editor configuration: {err}"));
                }
            },
            AppEffect::Redraw => {
                guard.clear()?;
            }
            AppEffect::Quit => {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn clear_session(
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

async fn switch_session(
    session: &mut SessionHandle,
    config: &mut SessionConfig,
    app: &mut AppState,
    target_id: SessionId,
) -> Result<()> {
    if session.session_id() == &target_id || app.session_id.as_ref() == Some(&target_id) {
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
        AgentRuntime::start_session,
    )
    .await
}

async fn replace_session_with<F, Fut>(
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

fn sync_runtime_config(config: &mut SessionConfig, event: &oops_proto::Event) {
    match event {
        oops_proto::Event::ConfigUpdated {
            provider,
            model,
            reasoning_effort,
        } => {
            let _ = config
                .config
                .switch_provider(*provider, Some(model.clone()));
            config.config.switch_reasoning_effort(*reasoning_effort);
        }
        oops_proto::Event::PermissionModeUpdated { mode } => {
            config.config.permission_mode = *mode;
            config.yolo = *mode == oops_proto::PermissionMode::Bypass;
        }
        _ => {}
    }
}

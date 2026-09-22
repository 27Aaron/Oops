#[cfg(test)]
mod cli_tests;
mod tui;

use std::borrow::Cow;
use std::fmt::Write as _;
use std::future::Future;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_PIPED_STDIN_BYTES: usize = 64 * 1024;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use oops_agent::{
    AgentRuntime, SessionConfig, SessionHandle, SessionSummary, default_global_instructions_path,
    default_sessions_dir, delete_session, inspect_session, latest_session_for_workspace,
    list_sessions, load_config_with_cli_layer,
};
use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, ConfigLayer, Event, PermissionMode, ProviderKind,
    SessionId,
};
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(name = "oops", version, about = "Lightweight terminal coding agent")]
struct Cli {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,

    /// Additional allowed directory outside the workspace root (may be passed multiple times).
    #[arg(long = "add-dir", value_name = "PATH", global = true)]
    add_dirs: Vec<PathBuf>,

    /// Override the model protocol (`openai_chat`, `openai_responses`, or `anthropic`).
    #[arg(long, global = true)]
    provider: Option<String>,

    /// Override the model identifier.
    #[arg(long, global = true)]
    model: Option<String>,

    /// Maximum model/tool steps allowed per turn (1..=256).
    #[arg(long, global = true)]
    max_turns: Option<usize>,

    /// Permission admission mode (`default` or `bypass`).
    #[arg(long, global = true, conflicts_with = "yolo")]
    permission_mode: Option<String>,

    /// Skip interactive approval prompts for gated tools (alias for `--permission-mode bypass`).
    #[arg(long, global = true)]
    yolo: bool,

    /// Resume an existing session by its identifier.
    #[arg(long, global = true, conflicts_with = "continue_latest")]
    session: Option<String>,

    /// Resume the most recently updated session for the current workspace.
    #[arg(short = 'c', long = "continue", global = true)]
    continue_latest: bool,

    /// Optional initial prompt to submit immediately upon opening the interactive TUI.
    #[arg(value_name = "PROMPT")]
    initial_prompt: Option<String>,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Run a single prompt in headless mode (reads piped stdin when non-interactive).
    Run {
        /// Prompt text to submit to the agent (optional when piped stdin is provided).
        prompt: Option<String>,
    },
    /// List, inspect, or delete persisted session journals.
    Sessions {
        #[command(subcommand)]
        action: Option<SessionsCommand>,
    },
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// List saved sessions (defaults to current workspace; pass `--all` for all workspaces).
    List {
        /// Show sessions from all workspaces instead of filtering to the current workspace.
        #[arg(long)]
        all: bool,
    },
    /// Show detailed metadata for a single session.
    Show {
        /// Session identifier to inspect.
        id: String,
    },
    /// Permanently delete a saved session journal.
    Rm {
        /// Session identifier to delete.
        id: String,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run_cli().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("oops: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli() -> Result<ExitCode> {
    let cli = Cli::parse();
    let workspace_root = match cli.workspace {
        Some(path) => path,
        None => std::env::current_dir()?,
    };

    if cli.initial_prompt.is_some() && cli.command.is_some() {
        bail!("cannot combine a positional prompt with a subcommand");
    }

    if let Some(CliCommand::Sessions { action }) = cli.command {
        return run_sessions_command(&workspace_root, action).await;
    }

    let cli_provider = cli
        .provider
        .as_deref()
        .map(ProviderKind::parse)
        .transpose()?;
    let resume_session = if cli.continue_latest {
        let sessions_dir = default_sessions_dir()?;
        let latest = latest_session_for_workspace(&sessions_dir, &workspace_root).await?;
        let Some(summary) = latest else {
            bail!(
                "no previous session found for workspace `{}` (run without `-c` to start a new session)",
                workspace_root.display()
            );
        };
        Some(summary.session_id)
    } else {
        cli.session.map(SessionId::parse).transpose()?
    };

    let permission_mode = if cli.yolo {
        PermissionMode::Bypass
    } else if let Some(raw) = cli.permission_mode.as_deref() {
        PermissionMode::parse(raw)?
    } else {
        PermissionMode::Default
    };

    let (config, cli_overrides) = load_config_with_cli_layer(
        &workspace_root,
        ConfigLayer {
            provider: cli_provider,
            model: cli.model,
            max_tool_steps: cli.max_turns,
            ..ConfigLayer::default()
        },
    )?;
    let session_config = SessionConfig {
        workspace_root,
        additional_dirs: cli.add_dirs,
        yolo: permission_mode == PermissionMode::Bypass,
        config,
        cli_overrides,
        sessions_dir: None,
        resume_session,
        global_instructions_path: default_global_instructions_path(),
    };

    match cli.command {
        Some(CliCommand::Run { prompt }) => {
            let piped = if io::stdin().is_terminal() {
                None
            } else {
                tokio::task::spawn_blocking(|| {
                    read_bounded_stdin(io::stdin().lock(), MAX_PIPED_STDIN_BYTES)
                })
                .await??
            };
            let combined = compose_headless_prompt(prompt, piped)?;
            run_headless(session_config, combined).await
        }
        Some(CliCommand::Sessions { .. }) => unreachable!("handled above"),
        None => {
            if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
                bail!(
                    "interactive TUI requires a terminal (use `oops run \"<prompt>\"` for headless mode)"
                );
            }
            tui::run(session_config, cli.initial_prompt).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn read_bounded_stdin<R: Read>(reader: R, max_bytes: usize) -> Result<Option<String>> {
    let mut buf = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;

    let truncated = buf.len() > max_bytes;
    let slice = if truncated { &buf[..max_bytes] } else { &buf };

    if slice.contains(&0) {
        bail!("piped stdin contains binary NUL bytes and cannot be sent as UTF-8 text");
    }

    let valid_text = match std::str::from_utf8(slice) {
        Ok(text) => text,
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&slice[..err.valid_up_to()])
                .map_err(|_| anyhow::anyhow!("piped stdin must be valid UTF-8 text"))?
        }
        Err(_) => bail!("piped stdin must be valid UTF-8 text"),
    };

    if valid_text.trim().is_empty() && !truncated {
        return Ok(None);
    }

    if truncated {
        Ok(Some(format!(
            "{valid_text}\n[stdin truncated at {max_bytes} bytes]"
        )))
    } else {
        Ok(Some(valid_text.to_string()))
    }
}

fn compose_headless_prompt(
    positional: Option<String>,
    piped_stdin: Option<String>,
) -> Result<String> {
    let positional = positional.filter(|p| !p.trim().is_empty());
    let piped_stdin = piped_stdin.filter(|s| !s.trim().is_empty());

    match (positional, piped_stdin) {
        (Some(prompt), Some(stdin_text)) => {
            let trimmed_stdin = stdin_text.trim_end_matches('\n');
            Ok(format!("<stdin>\n{trimmed_stdin}\n</stdin>\n\n{prompt}"))
        }
        (Some(prompt), None) => Ok(prompt),
        (None, Some(stdin_text)) => Ok(stdin_text),
        (None, None) => bail!("oops run requires a prompt argument or non-empty piped stdin"),
    }
}

async fn run_sessions_command(
    workspace_root: &Path,
    action: Option<SessionsCommand>,
) -> Result<ExitCode> {
    let sessions_dir = default_sessions_dir()?;
    let mut stdout = io::stdout();
    run_sessions_command_in(&sessions_dir, workspace_root, action, &mut stdout).await
}

async fn run_sessions_command_in(
    sessions_dir: &Path,
    workspace_root: &Path,
    action: Option<SessionsCommand>,
    out: &mut dyn Write,
) -> Result<ExitCode> {
    match action.unwrap_or(SessionsCommand::List { all: false }) {
        SessionsCommand::List { all } => {
            let filter = if all { None } else { Some(workspace_root) };
            let sessions = list_sessions(sessions_dir, filter).await?;
            if sessions.is_empty() {
                if all {
                    writeln!(out, "No saved sessions found.")?;
                } else {
                    writeln!(
                        out,
                        "No saved sessions for this workspace (pass `--all` to list all workspaces)."
                    )?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            let now = now_epoch_secs();
            for item in sessions {
                writeln!(out, "{}", format_session_row(&item, now))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        SessionsCommand::Show { id } => {
            let session_id = SessionId::parse(id)?;
            let summary = inspect_session(sessions_dir, &session_id).await?;
            writeln!(out, "session: {}", summary.session_id)?;
            writeln!(
                out,
                "provider: {}",
                summary
                    .provider
                    .map(provider_label)
                    .unwrap_or("unknown (v0.1)")
            )?;
            writeln!(out, "model: {}", summary.model)?;
            if let Some(ws) = &summary.workspace_root {
                writeln!(out, "workspace: {ws}")?;
            }
            writeln!(out, "turns: {}", summary.completed_turns)?;
            writeln!(
                out,
                "updated: {}",
                format_age(now_epoch_secs(), summary.updated_at_epoch_secs)
            )?;
            if let Some(prompt) = &summary.first_prompt {
                writeln!(out, "first_prompt: {prompt}")?;
            }
            Ok(ExitCode::SUCCESS)
        }
        SessionsCommand::Rm { id } => {
            let session_id = SessionId::parse(id)?;
            delete_session(sessions_dir, &session_id).await?;
            writeln!(out, "deleted session {session_id}")?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn format_session_row(item: &SessionSummary, now_secs: u64) -> String {
    let provider = item.provider.map(provider_label).unwrap_or("v0.1");
    let age = format_age(now_secs, item.updated_at_epoch_secs);
    let preview = item.first_prompt.as_deref().unwrap_or("(no turns yet)");
    format!(
        "{}  {:>7}  {}t  {}:{}  {}",
        item.session_id, age, item.completed_turns, provider, item.model, preview
    )
}

fn provider_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::OpenaiChat => "openai_chat",
        ProviderKind::OpenaiResponses => "openai_responses",
        ProviderKind::Anthropic => "anthropic",
    }
}

fn format_age(now_secs: u64, then_secs: u64) -> String {
    if then_secs == 0 {
        return "unknown".to_string();
    }
    let delta = now_secs.saturating_sub(then_secs);
    if delta < 60 {
        format!("{delta}s ago")
    } else if delta < 3600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3600)
    } else {
        format!("{}d ago", delta / 86_400)
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn run_headless(config: SessionConfig, prompt: String) -> Result<ExitCode> {
    let session = AgentRuntime::start_session(config).await?;
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut ctrl_c = CtrlCListener::new();
    run_headless_with_session(session, prompt, &mut stdout, &mut stderr, &mut ctrl_c).await
}

async fn run_headless_with_session(
    session: SessionHandle,
    prompt: String,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ctrl_c: &mut CtrlCListener,
) -> Result<ExitCode> {
    run_headless_with_io(
        session,
        prompt,
        stdout,
        stderr,
        ctrl_c,
        HeadlessStdin::from_process_stdin(),
    )
    .await
}

async fn run_headless_with_io(
    mut session: SessionHandle,
    prompt: String,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ctrl_c: &mut CtrlCListener,
    mut stdin: HeadlessStdin,
) -> Result<ExitCode> {
    let run_result =
        run_headless_loop(&mut session, prompt, stdout, stderr, ctrl_c, &mut stdin).await;
    let shutdown_result = session.shutdown().await;

    let succeeded = run_result?;
    shutdown_result?;
    Ok(if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn run_headless_loop(
    session: &mut SessionHandle,
    prompt: String,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ctrl_c: &mut CtrlCListener,
    stdin: &mut HeadlessStdin,
) -> Result<bool> {
    if let Some(Event::SessionStarted { session_id }) = session.next_event().await {
        writeln!(stderr, "session: {session_id}")?;
        session.send(Command::SubmitPrompt { prompt }).await?;
    }

    let mut wrote_output = false;
    let mut succeeded = false;
    let mut cancel_sent = false;
    let mut waiting_for_compaction = false;

    loop {
        tokio::select! {
            () = ctrl_c.recv() => {
                if !cancel_sent {
                    cancel_sent = true;
                    let _ = session.send(Command::CancelTurn).await;
                } else {
                    break;
                }
            }
            maybe_event = session.next_event() => {
                let Some(event) = maybe_event else {
                    break;
                };
                match event {
                    Event::TextDelta { delta, .. } => {
                        stdout.write_all(delta.as_bytes())?;
                        stdout.flush()?;
                        wrote_output = true;
                    }
                    Event::RetryScheduled {
                        attempt,
                        max_attempts,
                        delay_ms,
                        reason,
                        ..
                    } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        writeln!(
                            stderr,
                            "[retry {attempt}/{max_attempts} in {:.1}s] {reason}",
                            delay_ms as f64 / 1000.0
                        )?;
                    }
                    Event::ToolCallStarted { summary, .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        writeln!(stderr, "[tool] {summary}")?;
                    }
                    Event::ToolCallCompleted { ok, output, .. } => {
                        if !ok {
                            writeln!(stderr, "[tool error] {output}")?;
                        }
                    }
                    Event::LocalShellStarted { command } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        writeln!(stderr, "[! shell] {}", sanitize_command_line(&command, false))?;
                    }
                    Event::LocalShellOutputDelta { .. } => {}
                    Event::LocalShellCompleted { ok, output, .. } => {
                        if !ok {
                            writeln!(stderr, "[! shell error] {output}")?;
                        }
                    }
                    Event::ApprovalRequested { request, .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        match prompt_approval(&request, stderr, stdin, &mut cancel_sent, ctrl_c)
                            .await?
                        {
                            Some((decision, feedback)) => {
                                session
                                    .send(Command::ResolveApproval {
                                        tool_call_id: request.tool_call_id,
                                        decision,
                                        feedback,
                                    })
                                    .await?;
                            }
                            None => {
                                let _ = session.send(Command::CancelTurn).await;
                            }
                        }
                    }
                    Event::TurnCompleted {
                        auto_compacting, ..
                    } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        succeeded = true;
                        if auto_compacting {
                            waiting_for_compaction = true;
                        } else {
                            break;
                        }
                    }
                    Event::ContextCompactionStarted { .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        writeln!(stderr, "[compact] compacting session context...")?;
                        waiting_for_compaction = true;
                    }
                    Event::ContextCompacted { .. } => {
                        writeln!(stderr, "[compact] context compacted")?;
                        if waiting_for_compaction {
                            break;
                        }
                    }
                    Event::ContextCompactionFailed { reason, .. } => {
                        writeln!(stderr, "oops: {reason}")?;
                        if waiting_for_compaction {
                            break;
                        }
                    }
                    Event::TurnFailed { reason, .. } | Event::CommandRejected { reason } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                        }
                        writeln!(stderr, "oops: {reason}")?;
                        break;
                    }
                    Event::SessionStarted { .. }
                    | Event::SessionHistory { .. }
                    | Event::TurnStarted { .. }
                    | Event::ThinkingDelta { .. }
                    | Event::ToolOutputDelta { .. }
                    | Event::UsageUpdated { .. }
                    | Event::ConfigUpdated { .. } => {}
                }
            }
        }
    }

    Ok(succeeded)
}

/// Persistent interrupt listener reused across `select!` polls and approval prompts.
struct CtrlCListener {
    inner: CtrlCInner,
}

enum CtrlCInner {
    #[cfg(unix)]
    Signal(tokio::signal::unix::Signal),
    #[cfg(windows)]
    Signal(tokio::signal::windows::CtrlC),
    #[cfg(test)]
    Channel(mpsc::Receiver<()>),
    Disabled,
}

impl CtrlCListener {
    fn new() -> Self {
        #[cfg(unix)]
        let res = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
        #[cfg(windows)]
        let res = tokio::signal::windows::ctrl_c();
        #[cfg(not(any(unix, windows)))]
        let res: io::Result<std::convert::Infallible> =
            Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported"));

        match res {
            #[cfg(any(unix, windows))]
            Ok(sig) => Self {
                inner: CtrlCInner::Signal(sig),
            },
            Err(_) => Self {
                inner: CtrlCInner::Disabled,
            },
        }
    }

    #[cfg(test)]
    fn from_receiver(rx: mpsc::Receiver<()>) -> Self {
        Self {
            inner: CtrlCInner::Channel(rx),
        }
    }

    #[cfg(test)]
    fn disabled() -> Self {
        Self {
            inner: CtrlCInner::Disabled,
        }
    }

    async fn recv(&mut self) {
        match &mut self.inner {
            #[cfg(any(unix, windows))]
            CtrlCInner::Signal(sig) => {
                if sig.recv().await.is_none() {
                    self.inner = CtrlCInner::Disabled;
                    std::future::pending::<()>().await;
                }
            }
            #[cfg(test)]
            CtrlCInner::Channel(rx) => {
                if rx.recv().await.is_none() {
                    self.inner = CtrlCInner::Disabled;
                    std::future::pending::<()>().await;
                }
            }
            CtrlCInner::Disabled => std::future::pending::<()>().await,
        }
    }
}

// Runs on a detached OS thread so a blocked `stdin().read_line()` does not hang Tokio runtime shutdown on Ctrl+C.
struct StdinLineReader {
    rx: mpsc::Receiver<io::Result<Option<String>>>,
}

impl StdinLineReader {
    fn spawn_stdin() -> io::Result<Self> {
        let stdin = io::stdin();
        Self::spawn_with(move |buf| stdin.read_line(buf))
    }

    fn spawn_with<F>(mut read_line: F) -> io::Result<Self>
    where
        F: FnMut(&mut String) -> io::Result<usize> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(1);
        std::thread::Builder::new()
            .name("oops-stdin".to_string())
            .spawn(move || {
                loop {
                    let mut buf = String::new();
                    match read_line(&mut buf) {
                        Ok(0) => {
                            let _ = tx.blocking_send(Ok(None));
                            break;
                        }
                        Ok(_) => {
                            if tx.blocking_send(Ok(Some(buf))).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.blocking_send(Err(err));
                            break;
                        }
                    }
                }
            })?;
        Ok(Self { rx })
    }

    async fn next_line(&mut self) -> io::Result<Option<String>> {
        match self.rx.recv().await {
            Some(res) => res,
            None => Ok(None),
        }
    }
}

enum HeadlessStdin {
    NonInteractive,
    Interactive(Option<StdinLineReader>),
}

impl HeadlessStdin {
    fn from_process_stdin() -> Self {
        if io::stdin().is_terminal() {
            Self::Interactive(None)
        } else {
            Self::NonInteractive
        }
    }
}

/// Sanitizes a single command or preview line for terminal display without hiding any bytes.
///
/// Escapes control characters (including ESC/CSI/OSC triggers, `\r`, and `\x08`) as visible
/// notation so terminal sequences can neither execute nor swallow subsequent text.
pub(crate) fn sanitize_command_line(line: &str, expand_tabs: bool) -> Cow<'_, str> {
    if !line
        .chars()
        .any(|c| c.is_control() && (expand_tabs || c != '\t'))
    {
        return Cow::Borrowed(line);
    }

    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        match ch {
            '\t' if expand_tabs => out.push_str("    "),
            '\t' => out.push('\t'),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    let _ = write!(out, "\\x{code:02x}");
                } else {
                    let _ = write!(out, "\\u{{{code:04x}}}");
                }
            }
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn write_approval_preview(out: &mut dyn Write, request: &ApprovalRequest) -> io::Result<()> {
    writeln!(
        out,
        "\n[approval] {}",
        sanitize_command_line(&request.summary, false)
    )?;
    if let Some(diff) = &request.diff_preview {
        for line in diff.lines() {
            writeln!(out, "{}", sanitize_command_line(line, false))?;
        }
    } else if let Some(command) = &request.command {
        writeln!(out, "--- command ---")?;
        let trimmed_trailing_nl = command.strip_suffix('\n').unwrap_or(command);
        for line in trimmed_trailing_nl.split('\n') {
            writeln!(out, "{}", sanitize_command_line(line, false))?;
        }
        writeln!(out, "---")?;
    }
    out.flush()
}

async fn prompt_approval(
    request: &ApprovalRequest,
    stderr: &mut dyn Write,
    stdin: &mut HeadlessStdin,
    cancel_sent: &mut bool,
    ctrl_c: &mut CtrlCListener,
) -> Result<Option<(ApprovalDecision, Option<String>)>> {
    write_approval_preview(stderr, request)?;

    let stdin_reader = match stdin {
        HeadlessStdin::NonInteractive => {
            writeln!(
                stderr,
                "oops: non-interactive stdin; denying `{}` (pass --permission-mode bypass or --yolo to auto-approve)",
                sanitize_command_line(&request.summary, false)
            )?;
            return Ok(Some((ApprovalDecision::Deny, None)));
        }
        HeadlessStdin::Interactive(reader) => reader,
    };

    if *cancel_sent {
        return Ok(None);
    }

    let reader = match stdin_reader {
        Some(existing) => existing,
        None => stdin_reader.insert(StdinLineReader::spawn_stdin()?),
    };

    let decision = read_approval_choice(reader, stderr, ctrl_c.recv()).await?;
    if decision.is_none() {
        *cancel_sent = true;
    }
    Ok(decision)
}

async fn read_approval_choice(
    reader: &mut StdinLineReader,
    stderr: &mut dyn Write,
    cancel: impl Future<Output = ()>,
) -> Result<Option<(ApprovalDecision, Option<String>)>> {
    tokio::pin!(cancel);

    loop {
        write!(
            stderr,
            "Allow? [a]llow once / [s]ession allow / [d]eny [reason] (default: deny): "
        )?;
        stderr.flush()?;

        let read_res = tokio::select! {
            () = &mut cancel => return Ok(None),
            res = reader.next_line() => res?,
        };

        let Some(raw) = read_res else {
            return Ok(Some((ApprovalDecision::Deny, None)));
        };

        if let Some(choice) = parse_approval_input(&raw) {
            return Ok(Some(choice));
        }
        writeln!(
            stderr,
            "Please enter `a` (allow once), `s` (allow session), `d` (deny), or `n <reason>`."
        )?;
    }
}

fn parse_approval_input(raw: &str) -> Option<(ApprovalDecision, Option<String>)> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "a" | "y" | "yes" | "once" => return Some((ApprovalDecision::AllowOnce, None)),
        "s" | "session" | "always" => return Some((ApprovalDecision::AllowSession, None)),
        "" | "d" | "n" | "no" | "deny" => return Some((ApprovalDecision::Deny, None)),
        _ => {}
    }

    for prefix in ["deny", "no", "d", "n"] {
        if lower.starts_with(prefix) {
            let rest = &trimmed[prefix.len()..];
            if let Some(after) = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix(' '))
                .or_else(|| rest.strip_prefix('\t'))
            {
                let reason = after.trim();
                let feedback = (!reason.is_empty()).then(|| reason.to_string());
                return Some((ApprovalDecision::Deny, feedback));
            }
        }
    }

    None
}

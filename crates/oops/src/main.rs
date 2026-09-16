mod tui;

use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use oops_agent::{
    AgentRuntime, SessionConfig, SessionHandle, SessionSummary, default_global_instructions_path,
    default_sessions_dir, delete_session, inspect_session, latest_session_for_workspace,
    list_sessions, load_config_with_overrides,
};
use oops_proto::{ApprovalDecision, ApprovalRequest, Command, Event, ProviderKind, SessionId};
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(name = "oops", version, about = "Lightweight terminal coding agent")]
struct Cli {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,

    /// Override the model protocol (`openai_chat`, `openai_responses`, or `anthropic`).
    #[arg(long, global = true)]
    provider: Option<String>,

    /// Override the model identifier.
    #[arg(long, global = true)]
    model: Option<String>,

    /// Skip interactive approval prompts for gated tools.
    #[arg(long, global = true)]
    yolo: bool,

    /// Resume an existing session by its identifier.
    #[arg(long, global = true, conflicts_with = "continue_latest")]
    session: Option<String>,

    /// Resume the most recently updated session for the current workspace.
    #[arg(short = 'c', long = "continue", global = true)]
    continue_latest: bool,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Run a single prompt in headless mode.
    Run {
        /// Prompt text to submit to the agent.
        prompt: String,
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

    let config = load_config_with_overrides(&workspace_root, cli_provider, cli.model)?;
    let session_config = SessionConfig {
        workspace_root,
        yolo: cli.yolo,
        config,
        sessions_dir: None,
        resume_session,
        global_instructions_path: default_global_instructions_path(),
    };

    match cli.command {
        Some(CliCommand::Run { prompt }) => run_headless(session_config, prompt).await,
        Some(CliCommand::Sessions { .. }) => unreachable!("handled above"),
        None => {
            if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
                bail!(
                    "interactive TUI requires a terminal (use `oops run \"<prompt>\"` for headless mode)"
                );
            }
            tui::run(session_config).await?;
            Ok(ExitCode::SUCCESS)
        }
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
    mut session: SessionHandle,
    prompt: String,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ctrl_c: &mut CtrlCListener,
) -> Result<ExitCode> {
    let run_result = run_headless_loop(&mut session, prompt, stdout, stderr, ctrl_c).await;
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
) -> Result<bool> {
    if let Some(Event::SessionStarted { session_id }) = session.next_event().await {
        writeln!(stderr, "session: {session_id}")?;
        session.send(Command::SubmitPrompt { prompt }).await?;
    }

    let mut wrote_output = false;
    let mut succeeded = false;
    let mut cancel_sent = false;
    let mut stdin_reader: Option<StdinLineReader> = None;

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
                    Event::ApprovalRequested { request, .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        match prompt_approval(&request, &mut stdin_reader, &mut cancel_sent, ctrl_c).await? {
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
                    Event::TurnCompleted { .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                        }
                        succeeded = true;
                        break;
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
                    | Event::ConfigUpdated { .. }
                    | Event::ContextCompacted { .. } => {}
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

async fn prompt_approval(
    request: &ApprovalRequest,
    stdin_reader: &mut Option<StdinLineReader>,
    cancel_sent: &mut bool,
    ctrl_c: &mut CtrlCListener,
) -> Result<Option<(ApprovalDecision, Option<String>)>> {
    eprintln!("\n[approval] {}", request.summary);
    if let Some(diff) = &request.diff_preview {
        eprintln!("{diff}");
    }

    if !io::stdin().is_terminal() {
        eprintln!(
            "oops: non-interactive stdin; denying `{}` (pass --yolo to auto-approve)",
            request.summary
        );
        return Ok(Some((ApprovalDecision::Deny, None)));
    }

    if *cancel_sent {
        return Ok(None);
    }

    let reader = match stdin_reader {
        Some(existing) => existing,
        None => stdin_reader.insert(StdinLineReader::spawn_stdin()?),
    };

    let decision = read_approval_choice(reader, ctrl_c.recv()).await?;
    if decision.is_none() {
        *cancel_sent = true;
    }
    Ok(decision)
}

async fn read_approval_choice(
    reader: &mut StdinLineReader,
    cancel: impl Future<Output = ()>,
) -> Result<Option<(ApprovalDecision, Option<String>)>> {
    tokio::pin!(cancel);

    loop {
        eprint!("Allow? [a]llow once / [s]ession allow / [d]eny [reason] (default: deny): ");
        io::stderr().flush()?;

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
        eprintln!(
            "Please enter `a` (allow once), `s` (allow session), `d` (deny), or `n <reason>`."
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headless_run_with_global_flags_and_session() {
        let cli = Cli::try_parse_from([
            "oops",
            "--yolo",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-4",
            "run",
            "--session",
            "sess-42",
            "inspect repo",
        ])
        .expect("valid cli invocation");
        assert!(cli.yolo);
        assert_eq!(cli.provider.as_deref(), Some("anthropic"));
        assert_eq!(cli.model.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(cli.session.as_deref(), Some("sess-42"));
        assert!(!cli.continue_latest);
        assert!(matches!(
            cli.command,
            Some(CliCommand::Run { prompt }) if prompt == "inspect repo"
        ));

        let cont = Cli::try_parse_from(["oops", "-c"]).expect("valid -c");
        assert!(cont.continue_latest);
        assert!(Cli::try_parse_from(["oops", "-c", "--session", "s1"]).is_err());

        let sess_list =
            Cli::try_parse_from(["oops", "sessions", "list", "--all"]).expect("sessions list");
        assert!(matches!(
            sess_list.command,
            Some(CliCommand::Sessions {
                action: Some(SessionsCommand::List { all: true })
            })
        ));
        let sess_rm = Cli::try_parse_from(["oops", "sessions", "rm", "s1"]).expect("sessions rm");
        assert!(matches!(
            sess_rm.command,
            Some(CliCommand::Sessions {
                action: Some(SessionsCommand::Rm { id })
            }) if id == "s1"
        ));
    }

    #[test]
    fn approval_input_defaults_to_deny_and_parses_explicit_choices() {
        assert_eq!(
            parse_approval_input("a\n"),
            Some((ApprovalDecision::AllowOnce, None))
        );
        assert_eq!(
            parse_approval_input("S\n"),
            Some((ApprovalDecision::AllowSession, None))
        );
        assert_eq!(
            parse_approval_input("\n"),
            Some((ApprovalDecision::Deny, None))
        );
        assert_eq!(
            parse_approval_input("d\n"),
            Some((ApprovalDecision::Deny, None))
        );
        assert_eq!(
            parse_approval_input("n use cargo test --locked\n"),
            Some((
                ApprovalDecision::Deny,
                Some("use cargo test --locked".to_string())
            ))
        );
        assert_eq!(
            parse_approval_input("D: keep existing config\n"),
            Some((
                ApprovalDecision::Deny,
                Some("keep existing config".to_string())
            ))
        );
        assert_eq!(parse_approval_input("maybe\n"), None);
    }

    #[test]
    fn cancelled_approval_prompt_does_not_block_tokio_runtime_shutdown() {
        use std::sync::mpsc as std_mpsc;
        use std::time::Duration;

        let (release_tx, release_rx) = std_mpsc::channel::<()>();
        let (started_tx, started_rx) = std_mpsc::channel::<()>();
        let (done_tx, done_rx) = std_mpsc::channel::<()>();

        let worker = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build runtime");

            rt.block_on(async {
                let mut reader = StdinLineReader::spawn_with(move |_buf| {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                    Ok(0)
                })
                .expect("spawn reader");

                started_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("reader thread entered blocking read");

                let cancel = tokio::sync::Notify::new();
                cancel.notify_one();
                let decision = read_approval_choice(&mut reader, cancel.notified())
                    .await
                    .expect("cancelled prompt");
                assert_eq!(decision, None);
            });

            drop(rt);
            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Tokio runtime drop hung on blocked stdin reader");
        let _ = release_tx.send(());
        worker.join().expect("join test worker");
    }

    #[tokio::test]
    async fn read_approval_choice_retries_invalid_lines_and_defaults_eof_to_deny() {
        use std::collections::VecDeque;

        let mut lines = VecDeque::from(vec!["invalid\n".to_string(), "s\n".to_string()]);
        let mut reader = StdinLineReader::spawn_with(move |buf| {
            if let Some(next) = lines.pop_front() {
                buf.push_str(&next);
                Ok(next.len())
            } else {
                Ok(0)
            }
        })
        .expect("spawn reader");

        let decision = read_approval_choice(&mut reader, std::future::pending())
            .await
            .expect("read choice");
        assert_eq!(decision, Some((ApprovalDecision::AllowSession, None)));

        let eof_decision = read_approval_choice(&mut reader, std::future::pending())
            .await
            .expect("read eof");
        assert_eq!(eof_decision, Some((ApprovalDecision::Deny, None)));
    }

    #[tokio::test]
    async fn run_headless_shuts_down_session_when_stdout_write_fails() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use oops_agent::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture};
        use oops_proto::Config;
        use tokio_util::sync::CancellationToken;

        struct StreamingThenWaitProvider {
            cancelled: Arc<AtomicBool>,
        }

        impl Provider for StreamingThenWaitProvider {
            fn stream_completion<'a>(
                &'a self,
                _request: CompletionRequest,
                tx: mpsc::Sender<ProviderEvent>,
                cancel: CancellationToken,
            ) -> ProviderFuture<'a> {
                let cancelled = Arc::clone(&self.cancelled);
                Box::pin(async move {
                    let _ = tx.send(ProviderEvent::TextDelta("chunk".to_string())).await;
                    cancel.cancelled().await;
                    cancelled.store(true, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        struct BrokenPipeWriter;

        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let base =
            std::env::temp_dir().join(format!("oops-cli-cleanup-test-{}", std::process::id()));
        let workspace = base.join("ws");
        let sessions_dir = base.join("sessions");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&workspace).expect("mkdir ws");
        std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

        let cancelled = Arc::new(AtomicBool::new(false));
        let provider: Arc<dyn Provider> = Arc::new(StreamingThenWaitProvider {
            cancelled: Arc::clone(&cancelled),
        });
        let session = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: workspace,
                yolo: false,
                config: Config::default(),
                sessions_dir: Some(sessions_dir),
                resume_session: None,
                global_instructions_path: None,
            },
            provider,
        )
        .await
        .expect("start session");

        let mut stdout = BrokenPipeWriter;
        let mut stderr = Vec::new();
        let mut ctrl_c = CtrlCListener::disabled();
        let err = run_headless_with_session(
            session,
            "hello".to_string(),
            &mut stdout,
            &mut stderr,
            &mut ctrl_c,
        )
        .await
        .expect_err("broken pipe must return Err");

        let _ = std::fs::remove_dir_all(&base);
        assert!(err.to_string().contains("broken pipe"));
        assert!(
            cancelled.load(Ordering::SeqCst),
            "session actor must be shut down before run_headless returns Err"
        );
    }

    #[tokio::test]
    async fn persistent_ctrl_c_delivers_buffered_signal_and_disables_on_close() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use oops_agent::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture};
        use oops_proto::Config;
        use tokio_util::sync::CancellationToken;

        struct InterruptibleProvider {
            sig_tx: mpsc::Sender<()>,
            cancelled: Arc<AtomicBool>,
        }

        impl Provider for InterruptibleProvider {
            fn stream_completion<'a>(
                &'a self,
                _request: CompletionRequest,
                tx: mpsc::Sender<ProviderEvent>,
                cancel: CancellationToken,
            ) -> ProviderFuture<'a> {
                let sig_tx = self.sig_tx.clone();
                let cancelled = Arc::clone(&self.cancelled);
                Box::pin(async move {
                    let _ = tx.send(ProviderEvent::TextDelta("part1".to_string())).await;
                    let _ = sig_tx.send(()).await;
                    cancel.cancelled().await;
                    cancelled.store(true, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        let base = std::env::temp_dir().join(format!("oops-cli-ctrlc-test-{}", std::process::id()));
        let workspace = base.join("ws");
        let sessions_dir = base.join("sessions");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&workspace).expect("mkdir ws");
        std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

        let (sig_tx, sig_rx) = mpsc::channel(2);
        let cancelled = Arc::new(AtomicBool::new(false));
        let provider: Arc<dyn Provider> = Arc::new(InterruptibleProvider {
            sig_tx,
            cancelled: Arc::clone(&cancelled),
        });
        let session = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: workspace,
                yolo: false,
                config: Config::default(),
                sessions_dir: Some(sessions_dir),
                resume_session: None,
                global_instructions_path: None,
            },
            provider,
        )
        .await
        .expect("start session");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctrl_c = CtrlCListener::from_receiver(sig_rx);
        let code = run_headless_with_session(
            session,
            "work".to_string(),
            &mut stdout,
            &mut stderr,
            &mut ctrl_c,
        )
        .await
        .expect("cancelled turn exits cleanly");
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(code, ExitCode::FAILURE);
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(String::from_utf8_lossy(&stderr).contains("turn cancelled"));

        // Closed signal stream transitions to Disabled without busy-spinning.
        let (closed_tx, closed_rx) = mpsc::channel(1);
        drop(closed_tx);
        let mut closed_listener = CtrlCListener::from_receiver(closed_rx);
        let did_not_spin = tokio::select! {
            biased;
            () = closed_listener.recv() => false,
            () = tokio::task::yield_now() => true,
        };
        assert!(did_not_spin);
    }
}

mod tui;

use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use oops_agent::{AgentRuntime, SessionConfig, default_global_instructions_path, load_config};
use oops_proto::{ApprovalDecision, ApprovalRequest, Command, Event, SessionId};
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(name = "oops", version, about = "Lightweight terminal coding agent")]
struct Cli {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,

    /// Skip interactive approval prompts for gated tools.
    #[arg(long, global = true)]
    yolo: bool,

    /// Resume an existing session by its identifier.
    #[arg(long, global = true)]
    session: Option<String>,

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
    let resume_session = cli.session.map(SessionId::parse).transpose()?;
    let config = load_config(&workspace_root)?;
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

async fn run_headless(config: SessionConfig, prompt: String) -> Result<ExitCode> {
    let mut session = AgentRuntime::start_session(config).await?;

    // Wait for the actor startup confirmation before dispatching the turn.
    if let Some(Event::SessionStarted { session_id }) = session.next_event().await {
        eprintln!("session: {session_id}");
        session.send(Command::SubmitPrompt { prompt }).await?;
    }

    let mut stdout = io::stdout();
    let mut wrote_output = false;
    let mut succeeded = false;
    let mut cancel_sent = false;
    let mut stdin_reader: Option<StdinLineReader> = None;

    loop {
        tokio::select! {
            ctrl_res = tokio::signal::ctrl_c() => {
                if ctrl_res.is_ok() {
                    if !cancel_sent {
                        cancel_sent = true;
                        let _ = session.send(Command::CancelTurn).await;
                    } else {
                        break;
                    }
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
                        eprintln!(
                            "[retry {attempt}/{max_attempts} in {:.1}s] {reason}",
                            delay_ms as f64 / 1000.0
                        );
                    }
                    Event::ToolCallStarted { summary, .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        eprintln!("[tool] {summary}");
                    }
                    Event::ToolCallCompleted { ok, output, .. } => {
                        if !ok {
                            eprintln!("[tool error] {output}");
                        }
                    }
                    Event::ApprovalRequested { request, .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        match prompt_approval(&request, &mut stdin_reader, &mut cancel_sent).await? {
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
                        eprintln!("oops: {reason}");
                        break;
                    }
                    Event::SessionStarted { .. }
                    | Event::SessionHistory { .. }
                    | Event::TurnStarted { .. }
                    | Event::ThinkingDelta { .. }
                    | Event::ToolOutputDelta { .. }
                    | Event::UsageUpdated { .. } => {}
                }
            }
        }
    }

    session.shutdown().await?;
    Ok(if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Dedicated OS-thread line reader for interactive headless approval prompts.
///
/// Using a regular OS thread instead of `tokio::task::spawn_blocking` ensures a
/// blocked `stdin().read_line()` never hangs `#[tokio::main]` runtime shutdown
/// after `Ctrl+C` cancellation.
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

    let decision = read_approval_choice(reader, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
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
            "run",
            "--session",
            "sess-42",
            "inspect repo",
        ])
        .expect("valid cli invocation");
        assert!(cli.yolo);
        assert_eq!(cli.session.as_deref(), Some("sess-42"));
        assert!(matches!(
            cli.command,
            Some(CliCommand::Run { prompt }) if prompt == "inspect repo"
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

            // Dropping `rt` must complete immediately even though the reader
            // thread is still blocked awaiting stdin.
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
}

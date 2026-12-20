use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use oops_agent::{AgentRuntime, SessionConfig, load_config};
use oops_proto::{ApprovalDecision, ApprovalRequest, Command, Event, SessionId};

#[derive(Debug, Parser)]
#[command(name = "oops", version, about = "Lightweight terminal coding agent")]
struct Cli {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,

    /// Skip interactive approval prompts for gated tools.
    #[arg(long, global = true)]
    yolo: bool,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Run a single prompt in headless mode.
    Run {
        /// Resume an existing session by its identifier.
        #[arg(long)]
        session: Option<String>,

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

    match cli.command {
        Some(CliCommand::Run { session, prompt }) => {
            let resume_session = session.map(SessionId::parse).transpose()?;
            let config = load_config(&workspace_root)?;
            run_headless(
                SessionConfig {
                    workspace_root,
                    yolo: cli.yolo,
                    config,
                    sessions_dir: None,
                    resume_session,
                },
                prompt,
            )
            .await
        }
        None => {
            println!(
                "Oops v{} — interactive TUI is coming in an upcoming slice. Use `oops run \"<prompt>\"` or `oops --help`.",
                env!("CARGO_PKG_VERSION")
            );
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
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            _ = &mut ctrl_c, if !cancel_sent => {
                cancel_sent = true;
                let _ = session.send(Command::CancelTurn).await;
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
                        match prompt_approval(&request, &mut ctrl_c, &mut cancel_sent).await? {
                            Some(decision) => {
                                session
                                    .send(Command::ResolveApproval {
                                        tool_call_id: request.tool_call_id,
                                        decision,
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
                    Event::TurnFailed { reason, .. } => {
                        if wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                        }
                        eprintln!("oops: {reason}");
                        break;
                    }
                    Event::SessionStarted { .. } | Event::TurnStarted { .. } => {}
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

async fn prompt_approval(
    request: &ApprovalRequest,
    ctrl_c: &mut std::pin::Pin<&mut impl std::future::Future<Output = io::Result<()>>>,
    cancel_sent: &mut bool,
) -> Result<Option<ApprovalDecision>> {
    eprintln!("\n[approval] {}", request.summary);
    if let Some(diff) = &request.diff_preview {
        eprintln!("{diff}");
    }

    if !io::stdin().is_terminal() {
        eprintln!(
            "oops: non-interactive stdin; denying `{}` (pass --yolo to auto-approve)",
            request.summary
        );
        return Ok(Some(ApprovalDecision::Deny));
    }

    loop {
        eprint!("Allow? [a]llow once / [s]ession allow / [d]eny (default: deny): ");
        io::stderr().flush()?;

        let line_task = tokio::task::spawn_blocking(|| {
            let mut buf = String::new();
            let n = io::stdin().read_line(&mut buf)?;
            Ok::<Option<String>, io::Error>(if n == 0 { None } else { Some(buf) })
        });

        let read_res = tokio::select! {
            _ = ctrl_c.as_mut(), if !*cancel_sent => {
                *cancel_sent = true;
                return Ok(None);
            }
            res = line_task => res??,
        };

        let Some(raw) = read_res else {
            return Ok(Some(ApprovalDecision::Deny));
        };

        if let Some(decision) = parse_approval_input(&raw) {
            return Ok(Some(decision));
        }
        eprintln!("Please enter `a` (allow once), `s` (allow session), or `d` (deny).");
    }
}

fn parse_approval_input(raw: &str) -> Option<ApprovalDecision> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "a" | "y" | "yes" | "once" => Some(ApprovalDecision::AllowOnce),
        "s" | "session" | "always" => Some(ApprovalDecision::AllowSession),
        "" | "d" | "n" | "no" | "deny" => Some(ApprovalDecision::Deny),
        _ => None,
    }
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
        assert!(matches!(
            cli.command,
            Some(CliCommand::Run {
                session: Some(id),
                prompt
            }) if id == "sess-42" && prompt == "inspect repo"
        ));
    }

    #[test]
    fn approval_input_defaults_to_deny_and_parses_explicit_choices() {
        assert_eq!(
            parse_approval_input("a\n"),
            Some(ApprovalDecision::AllowOnce)
        );
        assert_eq!(
            parse_approval_input("S\n"),
            Some(ApprovalDecision::AllowSession)
        );
        assert_eq!(parse_approval_input("\n"), Some(ApprovalDecision::Deny));
        assert_eq!(parse_approval_input("d\n"), Some(ApprovalDecision::Deny));
        assert_eq!(parse_approval_input("maybe\n"), None);
    }
}

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use oops_agent::{AgentRuntime, SessionConfig, load_config};
use oops_proto::{Command, Event, SessionId};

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
                    Event::SessionStarted { .. }
                    | Event::TurnStarted { .. }
                    | Event::ApprovalRequested { .. } => {}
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
}

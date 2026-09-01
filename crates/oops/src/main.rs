use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use oops_agent::{AgentRuntime, SessionConfig};
use oops_proto::{ApprovalDecision, Command, Event};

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
        /// Prompt text to submit to the agent.
        prompt: String,
    },
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let workspace_root = match cli.workspace {
        Some(path) => path,
        None => std::env::current_dir()?,
    };

    match cli.command {
        Some(CliCommand::Run { prompt }) => {
            run_headless(
                SessionConfig {
                    workspace_root,
                    yolo: cli.yolo,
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
    match session.next_event().await {
        Some(Event::SessionStarted { .. }) => {
            session.send(Command::SubmitPrompt { prompt }).await?;
        }
        _ => {
            session.shutdown().await?;
            return Ok(ExitCode::FAILURE);
        }
    }

    let mut exit_code = ExitCode::FAILURE;
    let mut wrote_text = false;
    let mut ended_with_newline = false;

    while let Some(event) = session.next_event().await {
        match event {
            Event::TextDelta { delta, .. } => {
                if !delta.is_empty() {
                    print!("{delta}");
                    let _ = io::stdout().flush();
                    wrote_text = true;
                    ended_with_newline = delta.ends_with('\n');
                }
            }
            Event::ApprovalRequested { request, .. } => {
                eprintln!(
                    "oops: tool approval required in headless mode (re-run with --yolo to allow): {}",
                    request.summary
                );
                session
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::Deny,
                    })
                    .await?;
            }
            Event::TurnCompleted { .. } => {
                if wrote_text && !ended_with_newline {
                    println!();
                }
                exit_code = ExitCode::SUCCESS;
                break;
            }
            Event::TurnFailed { reason, .. } => {
                if wrote_text && !ended_with_newline {
                    println!();
                }
                eprintln!("oops: {reason}");
                exit_code = ExitCode::FAILURE;
                break;
            }
            Event::SessionStarted { .. } | Event::TurnStarted { .. } => {}
        }
    }

    session.shutdown().await?;
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headless_run_with_global_flags() {
        let cli = Cli::try_parse_from(["oops", "--yolo", "run", "inspect repo"])
            .expect("valid cli invocation");
        assert!(cli.yolo);
        assert!(matches!(
            cli.command,
            Some(CliCommand::Run { prompt }) if prompt == "inspect repo"
        ));
    }

    #[tokio::test]
    async fn run_headless_returns_failure_exit_code_when_turn_fails() {
        let code = run_headless(
            SessionConfig {
                workspace_root: std::env::temp_dir(),
                yolo: false,
            },
            "hello".to_string(),
        )
        .await
        .expect("headless run should complete cleanly");

        assert_eq!(code, ExitCode::FAILURE);
    }
}

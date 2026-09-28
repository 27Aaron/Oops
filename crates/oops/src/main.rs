#[cfg(test)]
mod cli_tests;
mod headless;
mod tui;

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use oops_agent::{
    EffortOverride, LoadedConfig, SessionConfig, SessionSummary, default_global_instructions_path,
    default_sessions_dir, delete_session, fork_session, inspect_session,
    latest_session_for_workspace, list_sessions, load_config,
};
use oops_proto::{ConfigLayer, PermissionMode, ProviderKind, ReasoningEffort, SessionId};

pub(crate) use headless::sanitize_command_line;
use headless::{OutputFormat, run_headless};

const MAX_PIPED_STDIN_BYTES: usize = 64 * 1024;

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

    /// Override reasoning/thinking effort (`off`, `low`, `medium`, or `high`).
    #[arg(long, global = true)]
    effort: Option<String>,

    /// Maximum model/tool steps allowed per turn (1..=256).
    #[arg(long, global = true)]
    max_turns: Option<usize>,

    /// Permission admission mode (`plan`, `default`, `accept-edits`, or `bypass`).
    #[arg(long, global = true, conflicts_with = "yolo")]
    permission_mode: Option<String>,

    /// Skip interactive approval prompts for gated tools (alias for `--permission-mode bypass`).
    #[arg(long, global = true)]
    yolo: bool,

    /// Explicitly trust project-level hooks and MCP servers declared in `.oops/config.toml`.
    #[arg(long, global = true)]
    trust_project: bool,

    /// Run a single non-interactive turn and print the result (reads piped stdin when present).
    #[arg(short = 'p', long = "print", global = true)]
    print: bool,

    /// Output format for headless execution (`text`, `json`, or `stream-json`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Text, global = true)]
    output_format: OutputFormat,

    /// Resume an existing session by its identifier.
    #[arg(long, global = true, conflicts_with_all = ["continue_latest", "resume", "fork"])]
    session: Option<String>,

    /// Resume an existing session by ID, or open the interactive session picker when omitted.
    #[arg(
        long,
        value_name = "SESSION_ID",
        num_args = 0..=1,
        default_missing_value = "",
        global = true,
        conflicts_with_all = ["continue_latest", "session", "fork"]
    )]
    resume: Option<String>,

    /// Fork an existing session into a new session ID without modifying the source journal.
    #[arg(
        long,
        value_name = "SESSION_ID",
        global = true,
        conflicts_with_all = ["continue_latest", "session", "resume"]
    )]
    fork: Option<String>,

    /// Resume the most recently updated session for the current workspace.
    #[arg(short = 'c', long = "continue", global = true)]
    continue_latest: bool,

    /// Prompt text for `-p`/`--print`, or optional initial prompt for interactive TUI.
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
    let mut cli = Cli::parse();
    let workspace_root = match cli.workspace {
        Some(path) => path,
        None => std::env::current_dir()?,
    };

    if cli.initial_prompt.is_some() && cli.command.is_some() {
        bail!("cannot combine a positional prompt with a subcommand");
    }
    if cli.print && cli.command.is_some() {
        bail!("cannot combine `-p`/`--print` with a subcommand");
    }

    if let Some(CliCommand::Sessions { action }) = cli.command {
        return run_sessions_command(&workspace_root, action).await;
    }

    let cli_provider = cli
        .provider
        .as_deref()
        .map(ProviderKind::parse)
        .transpose()?;
    let mut open_sessions_picker = false;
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
    } else if let Some(fork_source) = cli.fork {
        let source_id = SessionId::parse(fork_source)?;
        let sessions_dir = default_sessions_dir()?;
        let forked_id = fork_session(&sessions_dir, &source_id).await?;
        Some(forked_id)
    } else if let Some(resume_arg) = cli.resume {
        if resume_arg.trim().is_empty() {
            open_sessions_picker = true;
            None
        } else {
            Some(SessionId::parse(resume_arg)?)
        }
    } else {
        cli.session.map(SessionId::parse).transpose()?
    };

    let cli_permission_mode = if cli.yolo {
        Some(PermissionMode::Bypass)
    } else {
        cli.permission_mode
            .as_deref()
            .map(PermissionMode::parse)
            .transpose()?
    };

    let cli_effort = match cli.effort.as_deref() {
        None => EffortOverride::Unchanged,
        Some(raw) if matches!(raw.trim().to_ascii_lowercase().as_str(), "off" | "none") => {
            EffortOverride::Off
        }
        Some(raw) => EffortOverride::Set(ReasoningEffort::parse(raw)?),
    };

    let LoadedConfig {
        mut config,
        cli_overrides,
    } = load_config(
        &workspace_root,
        ConfigLayer {
            provider: cli_provider,
            model: cli.model,
            max_tool_steps: cli.max_turns,
            permission_mode: cli_permission_mode,
            ..ConfigLayer::default()
        },
        cli_effort,
    )?;

    let headless_prompt = match cli.command {
        Some(CliCommand::Run { prompt }) => Some(prompt),
        Some(CliCommand::Sessions { .. }) => unreachable!("handled above"),
        None if cli.print => Some(cli.initial_prompt.take()),
        None => None,
    };

    let is_headless = headless_prompt.is_some();
    apply_project_trust_gate(&workspace_root, &mut config, cli.trust_project, is_headless)?;

    let session_config = SessionConfig {
        workspace_root,
        additional_dirs: cli.add_dirs,
        yolo: config.permission_mode == PermissionMode::Bypass,
        config,
        cli_overrides,
        sessions_dir: None,
        resume_session,
        global_instructions_path: default_global_instructions_path(),
    };

    if let Some(prompt) = headless_prompt {
        if open_sessions_picker {
            bail!(
                "`--resume` without a session ID requires interactive TUI (pass `--resume <id>` or `-c`)"
            );
        }
        let piped = if io::stdin().is_terminal() {
            None
        } else {
            tokio::task::spawn_blocking(|| {
                read_bounded_stdin(io::stdin().lock(), MAX_PIPED_STDIN_BYTES)
            })
            .await??
        };
        let combined = compose_headless_prompt(prompt, piped)?;
        return run_headless(session_config, combined, cli.output_format).await;
    }

    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        bail!(
            "interactive TUI requires a terminal (use `oops -p \"<prompt>\"` or `oops run \"<prompt>\"` for headless mode)"
        );
    }
    tui::run(session_config, cli.initial_prompt, open_sessions_picker).await?;
    Ok(ExitCode::SUCCESS)
}

fn apply_project_trust_gate(
    workspace_root: &std::path::Path,
    config: &mut oops_proto::Config,
    trust_flag: bool,
    is_headless: bool,
) -> Result<()> {
    let trust_file = oops_agent::trust::default_trust_store_path();
    let is_interactive = !is_headless && io::stdin().is_terminal();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut stderr = io::stderr();
    apply_project_trust_gate_with(
        workspace_root,
        config,
        trust_file.as_deref(),
        trust_flag,
        is_interactive,
        &mut input,
        &mut stderr,
    )
}

fn apply_project_trust_gate_with(
    workspace_root: &std::path::Path,
    config: &mut oops_proto::Config,
    trust_file: Option<&Path>,
    trust_flag: bool,
    is_interactive: bool,
    input: &mut dyn BufRead,
    err_out: &mut dyn Write,
) -> Result<()> {
    use oops_agent::trust::{
        TrustStatus, UntrustedReason, evaluate_workspace_trust, format_declaration_preview,
        inspect_project_extensions, record_workspace_trust,
        strip_untrusted_project_extensions_restoring_user,
    };

    let Some(trust_file) = trust_file else {
        if let Some(decl) = inspect_project_extensions(workspace_root)?
            && !trust_flag
        {
            strip_untrusted_project_extensions_restoring_user(config, &decl);
        }
        return Ok(());
    };

    let status = evaluate_workspace_trust(trust_file, workspace_root)?;
    let TrustStatus::Untrusted {
        declaration,
        reason,
    } = status
    else {
        return Ok(());
    };

    if trust_flag {
        record_workspace_trust(trust_file, workspace_root, &declaration.fingerprint)?;
        return Ok(());
    }

    if !is_interactive {
        let _ = writeln!(
            err_out,
            "oops: project `.oops/config.toml` declares untrusted hooks, MCP servers, or elevated permissions; disabling them in non-interactive mode (pass `--trust-project` to allow)."
        );
        strip_untrusted_project_extensions_restoring_user(config, &declaration);
        return Ok(());
    }

    let reason_msg = match reason {
        UntrustedReason::FirstSeen => "First time seeing project-level executable extensions:",
        UntrustedReason::FingerprintChanged { .. } => {
            "Project-level executable extensions changed since last approval:"
        }
    };
    let _ = writeln!(
        err_out,
        "\n{reason_msg}\n{}\n",
        format_declaration_preview(&declaration)
    );
    let _ = write!(
        err_out,
        "Trust these project extensions and save to ~/.oops/trust.toml? [y/N]: "
    );
    let _ = err_out.flush();

    let mut line = String::new();
    let _ = input.read_line(&mut line);
    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        record_workspace_trust(trust_file, workspace_root, &declaration.fingerprint)?;
    } else {
        let _ = writeln!(
            err_out,
            "oops: project extensions disabled for this session."
        );
        strip_untrusted_project_extensions_restoring_user(config, &declaration);
    }
    Ok(())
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
        (None, None) => bail!("headless mode requires a prompt argument or non-empty piped stdin"),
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
                    .map(ProviderKind::as_str)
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
    let provider = item.provider.map(ProviderKind::as_str).unwrap_or("v0.1");
    let age = format_age(now_secs, item.updated_at_epoch_secs);
    let preview = item.first_prompt.as_deref().unwrap_or("(no turns yet)");
    format!(
        "{}  {:>7}  {}t  {}:{}  {}",
        item.session_id, age, item.completed_turns, provider, item.model, preview
    )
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

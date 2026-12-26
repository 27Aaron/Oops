mod interactive;
mod serve;
mod tui;

use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use oops_agent::{
    ConfigOverrides, LlmProvider, SessionConfig, SessionHandle, SessionStore, WorkspaceRoot,
    build_provider, load_provider_config, spawn_session, try_load_workspace_instructions,
};
use oops_proto::{
    ApprovalDecision, ApprovalPreview, Command, Event, PermissionMode, ProviderKind, SecretString,
    SessionId, StopReason,
};
use tokio::io::{AsyncBufRead, BufReader};
use tokio::sync::mpsc;

use crate::interactive::{SlashCommand, format_tree_node, parse_slash_command};
use crate::serve::{LineRead, read_bounded_line};

const TOOL_PREVIEW_CHARS: usize = 120;
const MAX_REPL_LINE_BYTES: usize = 1024 * 1024;
const SHUTDOWN_SEND_TIMEOUT: Duration = Duration::from_millis(300);

fn parse_secret_string(raw: &str) -> Result<SecretString, std::convert::Infallible> {
    Ok(SecretString::new(raw))
}

#[derive(Debug, Parser)]
#[command(name = "oops", version, about = "Minimal Rust coding agent")]
struct Cli {
    #[command(flatten)]
    provider: ProviderArgs,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Args)]
struct ProviderArgs {
    #[arg(long, global = true)]
    profile: Option<String>,

    /// 模型协议：anthropic | openai-responses | openai-chat
    #[arg(long, global = true)]
    provider: Option<ProviderKind>,

    #[arg(long, global = true)]
    base_url: Option<String>,

    #[arg(long, global = true)]
    model: Option<String>,

    #[arg(long, global = true, value_parser = parse_secret_string)]
    api_key: Option<SecretString>,

    #[arg(long, global = true)]
    max_tokens: Option<u32>,

    #[arg(long, global = true)]
    thinking_budget: Option<u32>,

    /// 按会话 ID 恢复已有会话
    #[arg(long, global = true, conflicts_with = "no_session")]
    resume: Option<SessionId>,

    /// 禁用 JSONL 会话落盘
    #[arg(long, global = true, conflicts_with = "resume")]
    no_session: bool,

    /// 权限模式：default | auto-edit | yolo
    #[arg(long, global = true, default_value = "default")]
    permission_mode: PermissionMode,

    /// 等价于 --permission-mode yolo
    #[arg(long, global = true)]
    yolo: bool,
}

impl ProviderArgs {
    fn effective_permission_mode(&self) -> PermissionMode {
        if self.yolo {
            PermissionMode::Yolo
        } else {
            self.permission_mode
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 单次无头执行并流式输出结果
    Run {
        prompt: String,
        /// 按 NDJSON 输出全部事件流
        #[arg(long)]
        json: bool,
    },
    /// 纯文本多轮交互 REPL
    Repl,
    /// 启动 stdio JSON-RPC 2.0 无头服务
    Serve,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli).await {
        Ok(code) => code,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "error: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli(cli: Cli) -> Result<ExitCode, String> {
    let cwd = std::env::current_dir().map_err(|err| format!("failed to get cwd: {err}"))?;
    let permission_mode = cli.provider.effective_permission_mode();
    let overrides = ConfigOverrides {
        profile: cli.provider.profile,
        provider: cli.provider.provider,
        base_url: cli.provider.base_url,
        model: cli.provider.model,
        api_key: cli.provider.api_key,
        max_tokens: cli.provider.max_tokens,
        thinking_budget: cli.provider.thinking_budget,
    };

    let resolved = load_provider_config(&cwd, &overrides).map_err(|err| err.to_string())?;
    let provider = build_provider(&resolved).map_err(|err| err.to_string())?;
    let workspace = WorkspaceRoot::new(&cwd).map_err(|err| err.to_string())?;
    let instructions = match try_load_workspace_instructions(&workspace) {
        Ok(text) => text,
        Err(err) => {
            let _ = writeln!(io::stderr(), "warning: failed to load AGENTS.md: {err}");
            None
        }
    };
    let mut session_cfg = SessionConfig::from_provider_config_with_instructions(
        &resolved,
        workspace.clone(),
        instructions.as_deref(),
    );
    session_cfg.permission_mode = permission_mode;

    if !cli.provider.no_session {
        let store = SessionStore::default_root().map_err(|err| err.to_string())?;
        session_cfg.timeline = if let Some(resume_id) = cli.provider.resume {
            store
                .open(&workspace, &resume_id)
                .map_err(|err| err.to_string())?
        } else {
            store
                .create(&workspace, resolved.model())
                .map_err(|err| err.to_string())?
        };
    }

    match cli.command {
        Some(Commands::Run { prompt, json }) => run_once(provider, session_cfg, prompt, json).await,
        Some(Commands::Repl) => run_repl(provider, session_cfg).await,
        Some(Commands::Serve) => serve::run_serve(provider, session_cfg).await,
        None => tui::run_tui(provider, session_cfg, resolved.model().to_owned()).await,
    }
}

struct CtrlCListener {
    rx: mpsc::Receiver<()>,
    stop_tx: mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl CtrlCListener {
    fn spawn() -> Self {
        let (tx, rx) = mpsc::channel(4);
        let (stop_tx, mut stop_rx) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.recv() => break,
                    res = tokio::signal::ctrl_c() => {
                        if res.is_err() || tx.send(()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self { rx, stop_tx, task }
    }

    async fn shutdown(self) {
        drop(self.stop_tx);
        let _ = self.task.await;
    }
}

async fn run_once(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
    prompt: String,
    json_mode: bool,
) -> Result<ExitCode, String> {
    let handle = spawn_session(provider, config);
    let mut ctrl_c = CtrlCListener::spawn();
    let res = run_once_on_handle(
        handle,
        prompt,
        json_mode,
        &mut ctrl_c.rx,
        |renderer, event| {
            let mut stdout = io::stdout().lock();
            let mut stderr = io::stderr().lock();
            renderer.render(event, &mut stdout, &mut stderr)
        },
        |msg| {
            let _ = writeln!(io::stderr(), "{msg}");
        },
    )
    .await;
    ctrl_c.shutdown().await;
    res
}

async fn run_once_on_handle<FRender, FErr>(
    mut handle: SessionHandle,
    prompt: String,
    json_mode: bool,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
    mut render_event: FRender,
    mut write_err: FErr,
) -> Result<ExitCode, String>
where
    FRender: FnMut(&mut OutputRenderer, &Event) -> io::Result<bool>,
    FErr: FnMut(&str),
{
    if handle
        .commands
        .send(Command::Prompt { text: prompt })
        .await
        .is_err()
    {
        write_err("error: session actor terminated unexpectedly");
        return Ok(ExitCode::FAILURE);
    }

    let mut renderer = OutputRenderer::new(json_mode);
    let mut exit_code = ExitCode::SUCCESS;
    let mut cancel_requested = false;
    let mut saw_terminal = false;

    loop {
        tokio::select! {
            maybe_event = handle.events.recv() => {
                let Some(event) = maybe_event else {
                    write_err("error: session actor terminated unexpectedly");
                    exit_code = ExitCode::FAILURE;
                    break;
                };
                let terminal = render_event(&mut renderer, &event).map_err(|err| err.to_string())?;
                match &event {
                    Event::ApprovalRequired { tool_use_id, .. } => {
                        if handle
                            .commands
                            .send(Command::ApproveTool {
                                tool_use_id: tool_use_id.clone(),
                                decision: ApprovalDecision::Deny {
                                    reason: Some(
                                        "non-interactive run; pass --yolo or --permission-mode auto-edit"
                                            .into(),
                                    ),
                                },
                            })
                            .await
                            .is_err()
                        {
                            write_err("error: session actor terminated unexpectedly");
                            exit_code = ExitCode::FAILURE;
                            break;
                        }
                    }
                    Event::Error { .. } => exit_code = ExitCode::FAILURE,
                    Event::TurnCompleted {
                        stop_reason: StopReason::Cancelled,
                        ..
                    } => exit_code = ExitCode::from(130),
                    Event::TurnCompleted {
                        stop_reason: StopReason::MaxTurns,
                        ..
                    } => exit_code = ExitCode::FAILURE,
                    _ => {}
                }
                if terminal {
                    saw_terminal = true;
                    break;
                }
            }
            Some(()) = ctrl_c_rx.recv() => {
                if !cancel_requested {
                    cancel_requested = true;
                    write_err("\n[cancelling... press Ctrl-C again to force quit]");
                    let _ = handle.commands.try_send(Command::Cancel);
                } else {
                    let _ = handle.commands.try_send(Command::Shutdown);
                    exit_code = ExitCode::from(130);
                    break;
                }
            }
        }
    }

    if saw_terminal {
        handle.shutdown_with_timeout(SHUTDOWN_SEND_TIMEOUT).await;
    }
    Ok(exit_code)
}

enum ReplOpOutcome {
    Done,
    ActorClosed,
    ForceQuit,
}

async fn run_repl_slash_op(
    handle: &mut SessionHandle,
    cmd: Command,
    renderer: &mut OutputRenderer,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
) -> Result<ReplOpOutcome, String> {
    if handle.commands.send(cmd).await.is_err() {
        return Ok(ReplOpOutcome::ActorClosed);
    }
    let mut cancel_requested = false;
    loop {
        tokio::select! {
            maybe_event = handle.events.recv() => {
                let Some(event) = maybe_event else {
                    return Ok(ReplOpOutcome::ActorClosed);
                };
                let is_non_terminal = matches!(
                    event,
                    Event::Warning { .. } | Event::RetryScheduled { .. }
                );
                {
                    let mut stdout = io::stdout().lock();
                    let mut stderr = io::stderr().lock();
                    renderer
                        .render(&event, &mut stdout, &mut stderr)
                        .map_err(|err| err.to_string())?;
                }
                if !is_non_terminal {
                    return Ok(ReplOpOutcome::Done);
                }
            }
            Some(()) = ctrl_c_rx.recv() => {
                if !cancel_requested {
                    cancel_requested = true;
                    let _ = writeln!(io::stderr(), "\n[cancelling... press Ctrl-C again to force quit]");
                    let _ = handle.commands.try_send(Command::Cancel);
                } else {
                    let _ = handle.commands.try_send(Command::Shutdown);
                    return Ok(ReplOpOutcome::ForceQuit);
                }
            }
        }
    }
}

async fn run_repl(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
) -> Result<ExitCode, String> {
    let has_journal = config.timeline.has_journal();
    let handle = spawn_session(provider, config);
    let mut renderer = OutputRenderer::new(false);
    let mut ctrl_c = CtrlCListener::spawn();
    let mut stdin = BufReader::new(tokio::io::stdin());

    let result = run_repl_inner(
        handle,
        has_journal,
        &mut stdin,
        &mut renderer,
        &mut ctrl_c.rx,
    )
    .await;
    ctrl_c.shutdown().await;
    result
}

async fn run_repl_inner<R: AsyncBufRead + Unpin>(
    mut handle: SessionHandle,
    has_journal: bool,
    reader: &mut R,
    renderer: &mut OutputRenderer,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
) -> Result<ExitCode, String> {
    if has_journal {
        let Some(event) = handle.events.recv().await else {
            let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
            return Ok(ExitCode::FAILURE);
        };
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        renderer
            .render(&event, &mut stdout, &mut stderr)
            .map_err(|err| err.to_string())?;
    }

    loop {
        {
            let mut stderr = io::stderr().lock();
            write!(stderr, "\n> ").map_err(|err| err.to_string())?;
            stderr.flush().map_err(|err| err.to_string())?;
        }

        let line = tokio::select! {
            read_res = read_bounded_line(reader, MAX_REPL_LINE_BYTES) => match read_res {
                Ok(LineRead::Eof) => break,
                Ok(LineRead::TooLong) => {
                    let _ = writeln!(
                        io::stderr(),
                        "error: input line exceeds {MAX_REPL_LINE_BYTES} byte limit"
                    );
                    continue;
                }
                Ok(LineRead::Line(bytes)) => match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(err) => {
                        let _ = writeln!(io::stderr(), "error: invalid UTF-8 input: {err}");
                        continue;
                    }
                },
                Err(err) => return Err(format!("stdin read failed: {err}")),
            },
            Some(()) = ctrl_c_rx.recv() => {
                let _ = writeln!(io::stderr(), "\n(use /exit or Ctrl-D to quit)");
                continue;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(slash) = parse_slash_command(trimmed, false) {
            match slash {
                SlashCommand::Exit => break,
                SlashCommand::Clear => continue,
                SlashCommand::Error(err) => {
                    let _ = writeln!(io::stderr(), "error: {err}");
                    continue;
                }
                SlashCommand::Mode(mode) => {
                    if handle
                        .commands
                        .send(Command::SetPermissionMode { mode })
                        .await
                        .is_err()
                    {
                        let _ =
                            writeln!(io::stderr(), "error: session actor terminated unexpectedly");
                        return Ok(ExitCode::FAILURE);
                    }
                    let _ = writeln!(io::stderr(), "[mode] {mode}");
                    continue;
                }
                SlashCommand::Compact => {
                    match run_repl_slash_op(&mut handle, Command::Compact, renderer, ctrl_c_rx)
                        .await?
                    {
                        ReplOpOutcome::Done => continue,
                        ReplOpOutcome::ActorClosed => {
                            let _ = writeln!(
                                io::stderr(),
                                "error: session actor terminated unexpectedly"
                            );
                            return Ok(ExitCode::FAILURE);
                        }
                        ReplOpOutcome::ForceQuit => return Ok(ExitCode::from(130)),
                    }
                }
                SlashCommand::Tree => {
                    match run_repl_slash_op(&mut handle, Command::Tree, renderer, ctrl_c_rx).await?
                    {
                        ReplOpOutcome::Done => continue,
                        ReplOpOutcome::ActorClosed => {
                            let _ = writeln!(
                                io::stderr(),
                                "error: session actor terminated unexpectedly"
                            );
                            return Ok(ExitCode::FAILURE);
                        }
                        ReplOpOutcome::ForceQuit => return Ok(ExitCode::from(130)),
                    }
                }
                SlashCommand::Fork(entry_id) => {
                    match run_repl_slash_op(
                        &mut handle,
                        Command::Fork { entry_id },
                        renderer,
                        ctrl_c_rx,
                    )
                    .await?
                    {
                        ReplOpOutcome::Done => continue,
                        ReplOpOutcome::ActorClosed => {
                            let _ = writeln!(
                                io::stderr(),
                                "error: session actor terminated unexpectedly"
                            );
                            return Ok(ExitCode::FAILURE);
                        }
                        ReplOpOutcome::ForceQuit => return Ok(ExitCode::from(130)),
                    }
                }
            }
        }

        if handle
            .commands
            .send(Command::Prompt {
                text: trimmed.to_owned(),
            })
            .await
            .is_err()
        {
            let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
            return Ok(ExitCode::FAILURE);
        }

        renderer.reset_turn();
        let mut cancel_requested = false;
        loop {
            tokio::select! {
                maybe_event = handle.events.recv() => {
                    let Some(event) = maybe_event else {
                        let _ = writeln!(io::stderr(), "error: session actor terminated unexpectedly");
                        return Ok(ExitCode::FAILURE);
                    };
                    if let Event::ApprovalRequired {
                        tool_use_id,
                        tool_name,
                        preview,
                    } = event
                    {
                        match prompt_repl_approval(
                            &tool_name,
                            &preview,
                            reader,
                            ctrl_c_rx,
                            cancel_requested,
                        )
                        .await
                        .map_err(|err| err.to_string())?
                        {
                            ReplApprovalOutcome::Decision(decision) => {
                                if handle
                                    .commands
                                    .send(Command::ApproveTool {
                                        tool_use_id,
                                        decision,
                                    })
                                    .await
                                    .is_err()
                                {
                                    let _ = writeln!(
                                        io::stderr(),
                                        "error: session actor terminated unexpectedly"
                                    );
                                    return Ok(ExitCode::FAILURE);
                                }
                            }
                            ReplApprovalOutcome::Cancelled => {
                                cancel_requested = true;
                                let _ = writeln!(
                                    io::stderr(),
                                    "\n[cancelling... press Ctrl-C again to force quit]"
                                );
                                let _ = handle.commands.try_send(Command::Cancel);
                            }
                            ReplApprovalOutcome::ForceQuit => {
                                let _ = handle.commands.try_send(Command::Shutdown);
                                return Ok(ExitCode::from(130));
                            }
                        }
                        continue;
                    }
                    let done = {
                        let mut stdout = io::stdout().lock();
                        let mut stderr = io::stderr().lock();
                        renderer
                            .render(&event, &mut stdout, &mut stderr)
                            .map_err(|err| err.to_string())?
                    };
                    if done {
                        break;
                    }
                }
                Some(()) = ctrl_c_rx.recv() => {
                    if !cancel_requested {
                        cancel_requested = true;
                        let _ = writeln!(
                            io::stderr(),
                            "\n[cancelling... press Ctrl-C again to force quit]"
                        );
                        let _ = handle.commands.try_send(Command::Cancel);
                    } else {
                        let _ = handle.commands.try_send(Command::Shutdown);
                        return Ok(ExitCode::from(130));
                    }
                }
            }
        }
    }

    handle.shutdown_with_timeout(SHUTDOWN_SEND_TIMEOUT).await;
    Ok(ExitCode::SUCCESS)
}

enum ReplApprovalOutcome {
    Decision(ApprovalDecision),
    Cancelled,
    ForceQuit,
}

async fn prompt_repl_approval<R: AsyncBufRead + Unpin>(
    tool_name: &str,
    preview: &ApprovalPreview,
    reader: &mut R,
    ctrl_c_rx: &mut mpsc::Receiver<()>,
    cancel_requested: bool,
) -> io::Result<ReplApprovalOutcome> {
    {
        let mut stderr = io::stderr().lock();
        writeln!(stderr, "\n[approval required] {tool_name}")?;
        match preview {
            ApprovalPreview::Diff { path, unified_diff } => {
                writeln!(stderr, "file: {path}")?;
                writeln!(stderr, "{unified_diff}")?;
            }
            ApprovalPreview::Command { command, workdir } => {
                if let Some(dir) = workdir {
                    writeln!(stderr, "workdir: {dir}")?;
                }
                writeln!(stderr, "$ {command}")?;
            }
            ApprovalPreview::Generic { summary } => {
                writeln!(stderr, "{summary}")?;
            }
        }
        write!(stderr, "Allow? [y=once / a=session / n=deny]: ")?;
        stderr.flush()?;
    }

    tokio::select! {
        read_res = read_bounded_line(reader, MAX_REPL_LINE_BYTES) => {
            let decision = match read_res? {
                LineRead::Line(bytes) => match String::from_utf8(bytes) {
                    Ok(reply) => parse_approval_reply(&reply),
                    Err(_) => ApprovalDecision::Deny {
                        reason: Some("invalid UTF-8 approval reply".into()),
                    },
                },
                LineRead::TooLong => ApprovalDecision::Deny {
                    reason: Some("approval reply exceeded line limit".into()),
                },
                LineRead::Eof => ApprovalDecision::Deny { reason: None },
            };
            Ok(ReplApprovalOutcome::Decision(decision))
        }
        Some(()) = ctrl_c_rx.recv() => {
            if cancel_requested {
                Ok(ReplApprovalOutcome::ForceQuit)
            } else {
                Ok(ReplApprovalOutcome::Cancelled)
            }
        }
    }
}

fn parse_approval_reply(raw: &str) -> ApprovalDecision {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalDecision::AllowOnce,
        "a" | "all" | "session" => ApprovalDecision::AllowSession,
        "n" | "no" | "" => ApprovalDecision::Deny { reason: None },
        _ => ApprovalDecision::Deny {
            reason: Some(trimmed.to_owned()),
        },
    }
}

struct OutputRenderer {
    json_mode: bool,
    wrote_text: bool,
    ended_with_newline: bool,
}

impl OutputRenderer {
    fn new(json_mode: bool) -> Self {
        Self {
            json_mode,
            wrote_text: false,
            ended_with_newline: false,
        }
    }

    fn reset_turn(&mut self) {
        self.wrote_text = false;
        self.ended_with_newline = false;
    }

    fn render(
        &mut self,
        event: &Event,
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> io::Result<bool> {
        if self.json_mode {
            let line = serde_json::to_string(event).map_err(io::Error::other)?;
            writeln!(out, "{line}")?;
            out.flush()?;
            return Ok(matches!(
                event,
                Event::TurnCompleted { .. } | Event::Error { .. }
            ));
        }

        match event {
            Event::SessionOpened { session_id } => {
                writeln!(err, "[session] {session_id}")?;
                Ok(false)
            }
            Event::TextDelta { text } => {
                out.write_all(text.as_bytes())?;
                out.flush()?;
                if !text.is_empty() {
                    self.wrote_text = true;
                    self.ended_with_newline = text.ends_with('\n');
                }
                Ok(false)
            }
            Event::ToolCallCompleted {
                name, input_json, ..
            } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[tool] {name} {}",
                    compact_preview(input_json, TOOL_PREVIEW_CHARS)
                )?;
                Ok(false)
            }
            Event::ApprovalRequired { tool_name, .. } => {
                self.flush_line_break(out)?;
                writeln!(err, "[approval required] {tool_name}")?;
                Ok(false)
            }
            Event::ToolExecutionCompleted {
                name,
                output,
                is_error,
                ..
            } => {
                let tag = if *is_error { "tool err" } else { "tool ok" };
                writeln!(
                    err,
                    "[{tag}] {name}: {}",
                    compact_preview(output, TOOL_PREVIEW_CHARS)
                )?;
                Ok(false)
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                reason,
            } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[retry {attempt}/{max_attempts} in {delay_ms}ms] {reason}"
                )?;
                Ok(false)
            }
            Event::TurnCompleted {
                stop_reason, usage, ..
            } => {
                self.flush_line_break(out)?;
                if *stop_reason == StopReason::Cancelled {
                    writeln!(err, "[cancelled]")?;
                } else {
                    if *stop_reason == StopReason::MaxTurns {
                        writeln!(err, "[stopped: max_turns limit reached]")?;
                    }
                    if usage.input_tokens > 0 || usage.output_tokens > 0 {
                        writeln!(
                            err,
                            "[usage] in={} out={} cache_read={} cache_write={}",
                            usage.input_tokens,
                            usage.output_tokens,
                            usage.cache_read_input_tokens,
                            usage.cache_creation_input_tokens
                        )?;
                    }
                }
                Ok(true)
            }
            Event::Compacted {
                kept_messages,
                summary,
                ..
            } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[compacted] kept={kept_messages} summary={}",
                    compact_preview(summary, TOOL_PREVIEW_CHARS)
                )?;
                Ok(false)
            }
            Event::SessionTree { nodes, .. } => {
                self.flush_line_break(out)?;
                for node in nodes {
                    writeln!(err, "{}", format_tree_node(node))?;
                }
                Ok(false)
            }
            Event::BranchSwitched {
                head,
                message_count,
            } => {
                self.flush_line_break(out)?;
                writeln!(err, "[branch] head={head} messages={message_count}")?;
                Ok(false)
            }
            Event::Warning { message } => {
                self.flush_line_break(out)?;
                writeln!(err, "[warning] {message}")?;
                Ok(false)
            }
            Event::Error { message, .. } => {
                self.flush_line_break(out)?;
                writeln!(err, "error: {message}")?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn flush_line_break(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.wrote_text && !self.ended_with_newline {
            writeln!(out)?;
            out.flush()?;
            self.ended_with_newline = true;
        }
        Ok(())
    }
}

fn compact_preview(raw: &str, max_chars: usize) -> String {
    let single_line = raw.lines().next().unwrap_or("").trim();
    let mut chars = single_line.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() || raw.lines().nth(1).is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

#[cfg(test)]
mod tests {
    use oops_proto::{TokenUsage, ToolCallId, TurnId};

    use super::*;

    #[test]
    fn parses_permission_mode_and_yolo_flags() {
        let cli = Cli::try_parse_from([
            "oops",
            "--permission-mode",
            "auto-edit",
            "--resume",
            "sess-1",
            "run",
            "hello",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            cli.provider.effective_permission_mode(),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            cli.provider.resume.as_ref().map(SessionId::as_str),
            Some("sess-1")
        );
        assert!(Cli::try_parse_from(["oops", "--resume", "../escape", "repl"]).is_err());
        assert!(Cli::try_parse_from(["oops", "--resume", "", "repl"]).is_err());

        let yolo = Cli::try_parse_from(["oops", "--yolo", "repl"]).unwrap();
        assert_eq!(
            yolo.provider.effective_permission_mode(),
            PermissionMode::Yolo
        );

        let default_tui = Cli::try_parse_from(["oops"]).unwrap();
        assert!(default_tui.command.is_none());
    }

    #[test]
    fn rejects_conflicting_no_session_and_resume_and_redacts_api_key_debug() {
        let conflict =
            Cli::try_parse_from(["oops", "--no-session", "--resume", "sess-1", "run", "hi"]);
        assert!(conflict.is_err());

        let cli = Cli::try_parse_from(["oops", "--api-key", "sk-super-secret", "repl"]).unwrap();
        let dbg = format!("{cli:?}");
        assert!(!dbg.contains("sk-super-secret"));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(
            cli.provider.api_key.as_ref().map(SecretString::expose),
            Some("sk-super-secret")
        );
    }

    #[test]
    fn parses_repl_approval_replies() {
        assert_eq!(parse_approval_reply("y"), ApprovalDecision::AllowOnce);
        assert_eq!(parse_approval_reply("a"), ApprovalDecision::AllowSession);
        assert_eq!(
            parse_approval_reply("n"),
            ApprovalDecision::Deny { reason: None }
        );
        assert_eq!(
            parse_approval_reply("skip tests"),
            ApprovalDecision::Deny {
                reason: Some("skip tests".into())
            }
        );
    }

    #[test]
    fn renders_plain_text_tools_warnings_and_ndjson_modes() {
        let turn_id = TurnId::from_seq(1);
        let events = [
            Event::SessionOpened {
                session_id: SessionId::parse("sess-1").unwrap(),
            },
            Event::TurnStarted {
                turn_id: turn_id.clone(),
            },
            Event::Warning {
                message: "auto compaction skipped".into(),
            },
            Event::ToolCallCompleted {
                id: ToolCallId::parse("c1").unwrap(),
                name: "read".into(),
                input_json: r#"{"path":"a.rs"}"#.into(),
            },
            Event::ToolExecutionCompleted {
                id: ToolCallId::parse("c1").unwrap(),
                name: "read".into(),
                output: "1| fn main() {}".into(),
                is_error: false,
            },
            Event::TextDelta { text: "hi".into() },
            Event::TurnCompleted {
                turn_id,
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 2,
                    ..Default::default()
                },
            },
        ];

        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut plain = OutputRenderer::new(false);
        for (idx, ev) in events.iter().enumerate() {
            let terminal = plain.render(ev, &mut out, &mut err).unwrap();
            assert_eq!(terminal, idx + 1 == events.len());
        }
        assert_eq!(String::from_utf8(out).unwrap(), "hi\n");
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("[session] sess-1"));
        assert!(err_text.contains("[warning] auto compaction skipped"));
        assert!(err_text.contains("[tool] read"));
        assert!(err_text.contains("[tool ok] read"));
        assert!(err_text.contains("in=10 out=2"));

        let mut json_out = Vec::new();
        let mut json_err = Vec::new();
        let mut ndjson = OutputRenderer::new(true);
        for (idx, ev) in events.iter().enumerate() {
            let terminal = ndjson.render(ev, &mut json_out, &mut json_err).unwrap();
            assert_eq!(terminal, idx + 1 == events.len());
        }
        let lines: Vec<&str> = std::str::from_utf8(&json_out).unwrap().lines().collect();
        assert_eq!(lines.len(), 7);
        assert!(lines[0].contains(r#""type":"session_opened""#));
        assert!(lines[2].contains(r#""type":"warning""#));
        assert!(lines[4].contains(r#""type":"tool_execution_completed""#));
    }

    fn make_temp_workspace(tag: &str) -> (std::path::PathBuf, WorkspaceRoot) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-cli-test-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let ws = WorkspaceRoot::new(&dir).unwrap();
        (dir, ws)
    }

    fn sse_http_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    fn sse_text_body(text: &str) -> String {
        let escaped = serde_json::to_string(text).unwrap();
        format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{escaped}}},\"finish_reason\":null}}]}}\n\n\
             data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":12,\"completion_tokens\":4}}}}\n\n\
             data: [DONE]\n\n"
        )
    }

    fn sse_tool_call_body(call_id: &str, name: &str, args_json: &str) -> String {
        let escaped_args = serde_json::to_string(args_json).unwrap();
        format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped_args}}}}}]}},\"finish_reason\":null}}]}}\n\n\
             data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\n\
             data: [DONE]\n\n"
        )
    }

    async fn spawn_mock_provider(sse_bodies: Vec<String>) -> Arc<dyn LlmProvider> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for body in sse_bodies {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = vec![0u8; 8192];
                let _ = stream.read(&mut req_buf).await;
                let resp = sse_http_response(&body);
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let cfg = oops_agent::ResolvedProviderConfig::from_overrides(&ConfigOverrides {
            provider: Some(ProviderKind::OpenAiChat),
            base_url: Some(format!("http://{addr}")),
            model: Some("mock-model".into()),
            max_tokens: Some(1024),
            api_key: Some(SecretString::new("sk-mock")),
            ..Default::default()
        })
        .unwrap()
        .with_max_retries(0);
        build_provider(&cfg).unwrap()
    }

    fn make_session_config(workspace: WorkspaceRoot, mode: PermissionMode) -> SessionConfig {
        let cfg = oops_agent::ResolvedProviderConfig::from_overrides(&ConfigOverrides {
            provider: Some(ProviderKind::OpenAiChat),
            base_url: Some("http://127.0.0.1:1".into()),
            model: Some("mock-model".into()),
            max_tokens: Some(1024),
            api_key: Some(SecretString::new("sk-mock")),
            ..Default::default()
        })
        .unwrap()
        .with_max_retries(0);
        let mut session_cfg = SessionConfig::from_provider_config(&cfg, workspace);
        session_cfg.max_turns = 8;
        session_cfg.permission_mode = mode;
        session_cfg
    }

    #[tokio::test]
    async fn run_once_end_to_end_with_mock_provider_plain_and_json() {
        let (dir, ws) = make_temp_workspace("run_once");
        let provider = spawn_mock_provider(vec![
            sse_text_body("hello from mock"),
            sse_text_body("json reply"),
        ])
        .await;

        let handle1 = spawn_session(
            Arc::clone(&provider),
            make_session_config(ws.clone(), PermissionMode::Default),
        );
        let (_tx1, mut rx1) = mpsc::channel(4);
        let mut out1 = Vec::new();
        let mut err1 = Vec::new();
        let mut errs1 = Vec::new();
        let code1 = run_once_on_handle(
            handle1,
            "say hi".into(),
            false,
            &mut rx1,
            |renderer, ev| renderer.render(ev, &mut out1, &mut err1),
            |m| errs1.push(m.to_owned()),
        )
        .await
        .unwrap();
        assert_eq!(code1, ExitCode::SUCCESS);
        assert_eq!(String::from_utf8(out1).unwrap(), "hello from mock\n");
        assert!(String::from_utf8(err1).unwrap().contains("in=12 out=4"));
        assert!(errs1.is_empty());

        let handle2 = spawn_session(provider, make_session_config(ws, PermissionMode::Default));
        let (_tx2, mut rx2) = mpsc::channel(4);
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let code2 = run_once_on_handle(
            handle2,
            "say json".into(),
            true,
            &mut rx2,
            |renderer, ev| renderer.render(ev, &mut out2, &mut err2),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(code2, ExitCode::SUCCESS);
        let ndjson = String::from_utf8(out2).unwrap();
        assert!(ndjson.contains(r#""type":"text_delta""#));
        assert!(ndjson.contains("json reply"));
        assert!(ndjson.contains(r#""type":"turn_completed""#));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_once_denies_bash_approval_in_non_interactive_mode() {
        let (dir, ws) = make_temp_workspace("run_once_deny");
        let provider = spawn_mock_provider(vec![
            sse_tool_call_body("call-1", "bash", r#"{"command":"echo hi"}"#),
            sse_text_body("understood, denied"),
        ])
        .await;

        let handle = spawn_session(provider, make_session_config(ws, PermissionMode::Default));
        let (_tx, mut rx) = mpsc::channel(4);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_once_on_handle(
            handle,
            "run bash".into(),
            false,
            &mut rx,
            |renderer, ev| renderer.render(ev, &mut out, &mut err),
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(String::from_utf8(out).unwrap(), "understood, denied\n");
        let err_str = String::from_utf8(err).unwrap();
        assert!(err_str.contains("[approval required] bash"));
        assert!(err_str.contains("[tool err] bash"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_once_double_ctrl_c_and_actor_drop_and_warning() {
        // 1) 二次 Ctrl-C：首次发 Cancel，二次发 Shutdown 并以 130 强退
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
        let errs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let errs_clone = Arc::clone(&errs);

        let task = tokio::spawn(async move {
            run_once_on_handle(
                handle,
                "stuck".into(),
                false,
                &mut ctrl_rx,
                |_, _| Ok(false),
                move |m| errs_clone.lock().unwrap().push(m.to_owned()),
            )
            .await
        });

        assert_eq!(
            cmd_rx.recv().await,
            Some(Command::Prompt {
                text: "stuck".into()
            })
        );
        ctrl_tx.send(()).await.unwrap();
        assert_eq!(cmd_rx.recv().await, Some(Command::Cancel));
        ctrl_tx.send(()).await.unwrap();
        assert_eq!(cmd_rx.recv().await, Some(Command::Shutdown));
        assert_eq!(task.await.unwrap().unwrap(), ExitCode::from(130));
        assert!(
            errs.lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("press Ctrl-C again"))
        );

        // 2) 非预期 Actor 断链返回 FAILURE
        let (cmd_tx2, _cmd_rx2) = mpsc::channel(8);
        let (ev_tx2, ev_rx2) = mpsc::channel(8);
        let handle2 = SessionHandle::from_channels(cmd_tx2, ev_rx2);
        drop(ev_tx2);
        let (_c2, mut rx2) = mpsc::channel(4);
        let mut errs2 = Vec::new();
        let code2 = run_once_on_handle(
            handle2,
            "hi".into(),
            false,
            &mut rx2,
            |_, _| Ok(false),
            |m| errs2.push(m.to_owned()),
        )
        .await
        .unwrap();
        assert_eq!(code2, ExitCode::FAILURE);
        assert!(errs2.iter().any(|m| m.contains("terminated unexpectedly")));

        // 3) Warning 事件不终止 turn、不置 FAILURE
        let (cmd_tx3, mut cmd_rx3) = mpsc::channel(8);
        let (ev_tx3, ev_rx3) = mpsc::channel(8);
        let handle3 = SessionHandle::from_channels(cmd_tx3, ev_rx3);
        tokio::spawn(async move {
            let _ = cmd_rx3.recv().await;
            let _ = ev_tx3
                .send(Event::Warning {
                    message: "soft warn".into(),
                })
                .await;
            let _ = ev_tx3.send(Event::TextDelta { text: "ok".into() }).await;
            let _ = ev_tx3
                .send(Event::TurnCompleted {
                    turn_id: TurnId::from_seq(1),
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                })
                .await;
        });
        let (_c3, mut rx3) = mpsc::channel(4);
        let mut out3 = Vec::new();
        let mut err3 = Vec::new();
        let code3 = run_once_on_handle(
            handle3,
            "hi".into(),
            false,
            &mut rx3,
            |r, ev| r.render(ev, &mut out3, &mut err3),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(code3, ExitCode::SUCCESS);
        assert_eq!(String::from_utf8(out3).unwrap(), "ok\n");
        assert!(
            String::from_utf8(err3)
                .unwrap()
                .contains("[warning] soft warn")
        );

        // 4) MaxTurns 终止返回 FAILURE 并输出触顶提示
        let (cmd_tx4, mut cmd_rx4) = mpsc::channel(8);
        let (ev_tx4, ev_rx4) = mpsc::channel(8);
        let handle4 = SessionHandle::from_channels(cmd_tx4, ev_rx4);
        tokio::spawn(async move {
            let _ = cmd_rx4.recv().await;
            let _ = ev_tx4
                .send(Event::TurnCompleted {
                    turn_id: TurnId::from_seq(1),
                    stop_reason: StopReason::MaxTurns,
                    usage: TokenUsage {
                        input_tokens: 5,
                        output_tokens: 2,
                        ..Default::default()
                    },
                })
                .await;
        });
        let (_c4, mut rx4) = mpsc::channel(4);
        let mut out4 = Vec::new();
        let mut err4 = Vec::new();
        let code4 = run_once_on_handle(
            handle4,
            "loop".into(),
            false,
            &mut rx4,
            |r, ev| r.render(ev, &mut out4, &mut err4),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(code4, ExitCode::FAILURE);
        let err4_text = String::from_utf8(err4).unwrap();
        assert!(err4_text.contains("[stopped: max_turns limit reached]"));
        assert!(err4_text.contains("in=5 out=2"));
    }

    #[tokio::test]
    async fn run_serve_end_to_end_with_mock_provider_and_piped_eof() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

        let (dir, ws) = make_temp_workspace("serve_e2e");
        let provider = spawn_mock_provider(vec![
            sse_text_body("serve ok"),
            sse_text_body("follow up ok"),
        ])
        .await;
        let handle = spawn_session(provider, make_session_config(ws, PermissionMode::Default));

        let (mut stdin_w, stdin_r) = tokio::io::duplex(16 * 1024);
        let (stdout_w, mut stdout_r) = tokio::io::duplex(16 * 1024);

        let serve_task = tokio::spawn(async move {
            serve::run_serve_with_io(
                handle,
                BufReader::new(stdin_r),
                stdout_w,
                std::future::pending::<()>(),
            )
            .await
        });

        stdin_w
            .write_all(
                br#"{"jsonrpc":"2.0","id":42,"method":"prompt","params":{"text":"ping"}}
{"jsonrpc":"2.0","id":43,"method":"follow_up","params":{"text":"pong"}}
"#,
            )
            .await
            .unwrap();
        stdin_w.shutdown().await.unwrap();

        let read_task = tokio::spawn(async move {
            let mut out = String::new();
            stdout_r.read_to_string(&mut out).await.unwrap();
            out
        });

        let code = serve_task.await.unwrap().unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        let out = read_task.await.unwrap();
        assert!(out.contains(r#""id":42"#));
        assert!(out.contains(r#""id":43"#));
        assert!(out.contains("serve ok"));
        assert!(out.contains("follow up ok"));
        assert!(out.contains(r#""type":"turn_completed""#));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repl_approval_ctrl_c_and_slash_op_handle_cancel_and_actor_close() {
        let (_stdin_w, stdin_r) = tokio::io::duplex(64);
        let mut reader = BufReader::new(stdin_r);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<()>(4);
        let preview = ApprovalPreview::Generic {
            summary: "test".into(),
        };

        ctrl_tx.send(()).await.unwrap();
        let first = prompt_repl_approval("bash", &preview, &mut reader, &mut ctrl_rx, false)
            .await
            .unwrap();
        assert!(matches!(first, ReplApprovalOutcome::Cancelled));

        ctrl_tx.send(()).await.unwrap();
        let second = prompt_repl_approval("bash", &preview, &mut reader, &mut ctrl_rx, true)
            .await
            .unwrap();
        assert!(matches!(second, ReplApprovalOutcome::ForceQuit));

        // 管道输入驱动 REPL `/mode` 与 `/exit`（无游离 OS 线程且正常关机）
        let (cmd_tx_repl, mut cmd_rx_repl) = mpsc::channel(8);
        let (_ev_tx_repl, ev_rx_repl) = mpsc::channel(8);
        let repl_handle = SessionHandle::from_channels(cmd_tx_repl, ev_rx_repl);
        let mut repl_input = BufReader::new(&b"/mode auto-edit\n/exit\n"[..]);
        let mut repl_renderer = OutputRenderer::new(false);
        let (_repl_ctrl_tx, mut repl_ctrl_rx) = mpsc::channel(4);
        let repl_actor = tokio::spawn(async move {
            assert_eq!(
                cmd_rx_repl.recv().await,
                Some(Command::SetPermissionMode {
                    mode: PermissionMode::AutoEdit
                })
            );
            assert_eq!(cmd_rx_repl.recv().await, Some(Command::Shutdown));
        });
        let repl_exit = run_repl_inner(
            repl_handle,
            false,
            &mut repl_input,
            &mut repl_renderer,
            &mut repl_ctrl_rx,
        )
        .await
        .unwrap();
        assert_eq!(repl_exit, ExitCode::SUCCESS);
        repl_actor.await.unwrap();

        // slash op 遇 Warning 继续等待，遇 Compacted 完成
        let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
        let (ev_tx, ev_rx) = mpsc::channel(4);
        let mut handle = SessionHandle::from_channels(cmd_tx, ev_rx);
        tokio::spawn(async move {
            assert_eq!(cmd_rx.recv().await, Some(Command::Compact));
            let _ = ev_tx
                .send(Event::Warning {
                    message: "warn".into(),
                })
                .await;
            let _ = ev_tx
                .send(Event::Compacted {
                    entry_id: None,
                    summary: "done".into(),
                    kept_messages: 1,
                })
                .await;
        });
        let mut renderer = OutputRenderer::new(false);
        let outcome = run_repl_slash_op(&mut handle, Command::Compact, &mut renderer, &mut ctrl_rx)
            .await
            .unwrap();
        assert!(matches!(outcome, ReplOpOutcome::Done));

        // slash op 遇 Actor 断链返回 ActorClosed
        let (cmd_tx2, _cmd_rx2) = mpsc::channel(4);
        let (ev_tx2, ev_rx2) = mpsc::channel(4);
        let mut handle2 = SessionHandle::from_channels(cmd_tx2, ev_rx2);
        drop(ev_tx2);
        let closed = run_repl_slash_op(&mut handle2, Command::Tree, &mut renderer, &mut ctrl_rx)
            .await
            .unwrap();
        assert!(matches!(closed, ReplOpOutcome::ActorClosed));
    }

    #[test]
    fn try_load_workspace_instructions_surfaces_invalid_agents_md_error() {
        let (dir, ws) = make_temp_workspace("agents_md_warn");
        std::fs::write(dir.join("AGENTS.md"), [0xff, 0xfe]).unwrap();
        assert!(try_load_workspace_instructions(&ws).is_err());

        std::fs::write(dir.join("AGENTS.md"), "valid rules").unwrap();
        assert_eq!(
            try_load_workspace_instructions(&ws).unwrap().as_deref(),
            Some("valid rules")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

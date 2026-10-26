mod serve;
mod tui;

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use oops_agent::{
    ConfigOverrides, LlmProvider, SessionConfig, SessionStore, WorkspaceRoot, build_provider,
    load_provider_config, spawn_session,
};
use oops_proto::{
    ApprovalDecision, ApprovalPreview, Command, EntryId, Event, PermissionMode, ProviderKind,
    SecretString, SessionId, StopReason,
};
use tokio::sync::mpsc;

const TOOL_PREVIEW_CHARS: usize = 120;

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

    /// 模型协议：anthropic | openai-responses | openai-chat。
    #[arg(long, global = true)]
    provider: Option<ProviderKind>,

    #[arg(long, global = true)]
    base_url: Option<String>,

    #[arg(long, global = true)]
    model: Option<String>,

    #[arg(long, global = true)]
    api_key: Option<String>,

    #[arg(long, global = true)]
    max_tokens: Option<u32>,

    #[arg(long, global = true)]
    thinking_budget: Option<u32>,

    /// 恢复已有会话（按会话 ID 从用户数据目录加载）。
    #[arg(long, global = true)]
    resume: Option<String>,

    /// 禁用 JSONL 会话落盘。
    #[arg(long, global = true)]
    no_session: bool,

    /// 权限模式：default | auto-edit | yolo。
    #[arg(long, global = true, default_value = "default")]
    permission_mode: PermissionMode,

    /// 等价于 --permission-mode yolo（全自动放行工具调用）。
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
    /// 单次无头执行并流式输出结果。
    Run {
        prompt: String,
        /// 按 NDJSON 输出全部 Event 流。
        #[arg(long)]
        json: bool,
    },
    /// 纯文本多轮交互 REPL（支持审批确认、/mode 切换、Ctrl-C 取消当前轮）。
    Repl,
    /// 启动 stdio JSON-RPC 2.0 无头服务，供桌面端或外部宿主接入。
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
        api_key: cli.provider.api_key.map(SecretString::new),
        max_tokens: cli.provider.max_tokens,
        thinking_budget: cli.provider.thinking_budget,
    };

    let resolved = load_provider_config(&cwd, &overrides).map_err(|err| err.to_string())?;
    let provider = build_provider(&resolved).map_err(|err| err.to_string())?;
    let workspace = WorkspaceRoot::new(&cwd).map_err(|err| err.to_string())?;
    let mut session_cfg = SessionConfig::from_provider_config(&resolved, workspace.clone());
    session_cfg.permission_mode = permission_mode;

    if !cli.provider.no_session {
        let store = SessionStore::default_root().map_err(|err| err.to_string())?;
        if let Some(resume_id) = cli.provider.resume {
            let (journal, history) = store
                .open(&workspace, &SessionId::new(resume_id))
                .map_err(|err| err.to_string())?;
            session_cfg.journal = Some(journal);
            session_cfg.initial_history = history;
        } else {
            let journal = store
                .create(&workspace, &resolved.model)
                .map_err(|err| err.to_string())?;
            session_cfg.journal = Some(journal);
        }
    } else if cli.provider.resume.is_some() {
        return Err("--resume cannot be combined with --no-session".to_owned());
    }

    match cli.command {
        Some(Commands::Run { prompt, json }) => run_once(provider, session_cfg, prompt, json).await,
        Some(Commands::Repl) => run_repl(provider, session_cfg).await,
        Some(Commands::Serve) => serve::run_serve(provider, session_cfg).await,
        None => tui::run_tui(provider, session_cfg, resolved.model).await,
    }
}

async fn run_once(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
    prompt: String,
    json_mode: bool,
) -> Result<ExitCode, String> {
    let mut handle = spawn_session(provider, config);
    handle
        .commands
        .send(Command::Prompt { text: prompt })
        .await
        .map_err(|_| "session actor terminated unexpectedly".to_owned())?;

    let cancel_tx = handle.commands.clone();
    let ctrl_c_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = cancel_tx.send(Command::Cancel).await;
        }
    });

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut renderer = OutputRenderer::new(json_mode);
    let mut exit_code = ExitCode::SUCCESS;

    while let Some(event) = handle.events.recv().await {
        let terminal = renderer
            .render(&event, &mut stdout, &mut stderr)
            .map_err(|err| err.to_string())?;
        match &event {
            Event::ApprovalRequired { tool_use_id, .. } => {
                // 无头单次模式不阻塞等待输入，明确拒绝并提示用户显式授权。
                let _ = handle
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
                    .await;
            }
            Event::Error { .. } => exit_code = ExitCode::FAILURE,
            Event::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                ..
            } => exit_code = ExitCode::from(130),
            _ => {}
        }
        if terminal {
            break;
        }
    }

    ctrl_c_task.abort();
    let _ = handle.commands.send(Command::Shutdown).await;
    Ok(exit_code)
}

async fn run_repl(
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
) -> Result<ExitCode, String> {
    let has_journal = config.journal.is_some();
    let mut handle = spawn_session(provider, config);
    let mut renderer = OutputRenderer::new(false);

    if has_journal && let Some(event) = handle.events.recv().await {
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        renderer
            .render(&event, &mut stdout, &mut stderr)
            .map_err(|err| err.to_string())?;
    }

    let mut lines_rx = spawn_stdin_reader();

    loop {
        {
            let mut stderr = io::stderr().lock();
            write!(stderr, "\n> ").map_err(|err| err.to_string())?;
            stderr.flush().map_err(|err| err.to_string())?;
        }

        let line = tokio::select! {
            maybe_line = lines_rx.recv() => match maybe_line {
                Some(l) => l,
                None => break,
            },
            _ = tokio::signal::ctrl_c() => {
                let _ = writeln!(io::stderr(), "\n(use /exit or Ctrl-D to quit)");
                continue;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "/exit" | "/quit") {
            break;
        }
        if trimmed == "/compact" {
            let _ = handle.commands.send(Command::Compact).await;
            if let Some(event) = handle.events.recv().await {
                let mut stdout = io::stdout().lock();
                let mut stderr = io::stderr().lock();
                renderer
                    .render(&event, &mut stdout, &mut stderr)
                    .map_err(|err| err.to_string())?;
            }
            continue;
        }
        if trimmed == "/tree" {
            let _ = handle.commands.send(Command::Tree).await;
            if let Some(event) = handle.events.recv().await {
                let mut stdout = io::stdout().lock();
                let mut stderr = io::stderr().lock();
                renderer
                    .render(&event, &mut stdout, &mut stderr)
                    .map_err(|err| err.to_string())?;
            }
            continue;
        }
        if let Some(arg) = trimmed.strip_prefix("/fork ") {
            let target = arg.trim();
            if !target.is_empty() {
                let _ = handle
                    .commands
                    .send(Command::Fork {
                        entry_id: EntryId::new(target),
                    })
                    .await;
                if let Some(event) = handle.events.recv().await {
                    let mut stdout = io::stdout().lock();
                    let mut stderr = io::stderr().lock();
                    renderer
                        .render(&event, &mut stdout, &mut stderr)
                        .map_err(|err| err.to_string())?;
                }
            }
            continue;
        }
        if let Some(arg) = trimmed.strip_prefix("/mode ") {
            match PermissionMode::from_str(arg) {
                Ok(mode) => {
                    let _ = handle
                        .commands
                        .send(Command::SetPermissionMode { mode })
                        .await;
                    let _ = writeln!(io::stderr(), "[mode] {mode}");
                }
                Err(err) => {
                    let _ = writeln!(io::stderr(), "error: {err}");
                }
            }
            continue;
        }

        handle
            .commands
            .send(Command::Prompt {
                text: trimmed.to_owned(),
            })
            .await
            .map_err(|_| "session actor terminated unexpectedly".to_owned())?;

        renderer.reset_turn();
        loop {
            tokio::select! {
                maybe_event = handle.events.recv() => {
                    let Some(event) = maybe_event else {
                        return Ok(ExitCode::SUCCESS);
                    };
                    if let Event::ApprovalRequired {
                        tool_use_id,
                        tool_name,
                        preview,
                    } = event
                    {
                        let decision = prompt_repl_approval(&tool_name, &preview, &mut lines_rx)
                            .await
                            .map_err(|err| err.to_string())?;
                        let _ = handle
                            .commands
                            .send(Command::ApproveTool {
                                tool_use_id,
                                decision,
                            })
                            .await;
                        continue;
                    }
                    let mut stdout = io::stdout().lock();
                    let mut stderr = io::stderr().lock();
                    let done = renderer
                        .render(&event, &mut stdout, &mut stderr)
                        .map_err(|err| err.to_string())?;
                    if done {
                        break;
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    let _ = handle.commands.send(Command::Cancel).await;
                }
            }
        }
    }

    let _ = handle.commands.send(Command::Shutdown).await;
    Ok(ExitCode::SUCCESS)
}

async fn prompt_repl_approval(
    tool_name: &str,
    preview: &ApprovalPreview,
    lines_rx: &mut mpsc::Receiver<String>,
) -> io::Result<ApprovalDecision> {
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

    let reply = tokio::select! {
        line = lines_rx.recv() => line.unwrap_or_default(),
        _ = tokio::signal::ctrl_c() => "n".to_owned(),
    };
    Ok(parse_approval_reply(&reply))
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

fn spawn_stdin_reader() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(text) => {
                    if tx.blocking_send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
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

    /// 返回 `true` 表示当前轮次已结束，调用方可停止等待事件。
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
                } else if usage.input_tokens > 0 || usage.output_tokens > 0 {
                    writeln!(
                        err,
                        "[usage] in={} out={} cache_read={} cache_write={}",
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cache_read_input_tokens,
                        usage.cache_creation_input_tokens
                    )?;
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
                    let mark = if node.is_head { "*" } else { " " };
                    let parent = node
                        .parent_id
                        .as_ref()
                        .map(|p| p.as_str())
                        .unwrap_or("root");
                    writeln!(err, "{mark} {} <- {parent}: {}", node.id, node.preview)?;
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
    if chars.next().is_some() || raw.lines().count() > 1 {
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
        assert_eq!(cli.provider.resume.as_deref(), Some("sess-1"));

        let yolo = Cli::try_parse_from(["oops", "--yolo", "repl"]).unwrap();
        assert_eq!(
            yolo.provider.effective_permission_mode(),
            PermissionMode::Yolo
        );

        let default_tui = Cli::try_parse_from(["oops"]).unwrap();
        assert!(default_tui.command.is_none());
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
    fn renders_plain_text_tools_and_ndjson_modes() {
        let turn_id = TurnId::new("turn-1");
        let events = [
            Event::SessionOpened {
                session_id: SessionId::new("sess-1"),
            },
            Event::TurnStarted {
                turn_id: turn_id.clone(),
            },
            Event::ToolCallCompleted {
                id: ToolCallId::new("c1"),
                name: "read".into(),
                input_json: r#"{"path":"a.rs"}"#.into(),
            },
            Event::ToolExecutionCompleted {
                id: ToolCallId::new("c1"),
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
        for ev in &events {
            plain.render(ev, &mut out, &mut err).unwrap();
        }
        assert_eq!(String::from_utf8(out).unwrap(), "hi\n");
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("[session] sess-1"));
        assert!(err_text.contains("[tool] read"));
        assert!(err_text.contains("[tool ok] read"));
        assert!(err_text.contains("in=10 out=2"));

        let mut json_out = Vec::new();
        let mut json_err = Vec::new();
        let mut ndjson = OutputRenderer::new(true);
        for ev in &events {
            ndjson.render(ev, &mut json_out, &mut json_err).unwrap();
        }
        let lines: Vec<&str> = std::str::from_utf8(&json_out).unwrap().lines().collect();
        assert_eq!(lines.len(), 6);
        assert!(lines[0].contains(r#""type":"session_opened""#));
        assert!(lines[3].contains(r#""type":"tool_execution_completed""#));
    }
}

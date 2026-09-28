use std::borrow::Cow;
use std::fmt::Write as _;
use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use anyhow::Result;
use clap::ValueEnum;
use oops_agent::{AgentRuntime, SessionConfig, SessionHandle};
use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, Event, SessionId, TokenUsage, TurnFailureKind,
};
use serde::Serialize;
use tokio::sync::mpsc;

pub(crate) const EXIT_MAX_TURNS: u8 = 2;
pub(crate) const EXIT_CANCELLED: u8 = 130;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    #[default]
    Text,
    Json,
    StreamJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadlessStatus {
    Completed,
    Failed,
    MaxTurns,
    Cancelled,
}

impl HeadlessStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::MaxTurns => "max_turns",
            Self::Cancelled => "cancelled",
        }
    }

    fn exit_code(self) -> ExitCode {
        match self {
            Self::Completed => ExitCode::SUCCESS,
            Self::Failed => ExitCode::FAILURE,
            Self::MaxTurns => ExitCode::from(EXIT_MAX_TURNS),
            Self::Cancelled => ExitCode::from(EXIT_CANCELLED),
        }
    }
}

#[derive(Serialize)]
struct HeadlessJsonOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<SessionId>,
    status: &'static str,
    output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    usage: TokenUsage,
    tool_calls: usize,
}

pub(crate) async fn run_headless(
    config: SessionConfig,
    prompt: String,
    format: OutputFormat,
) -> Result<ExitCode> {
    let session = AgentRuntime::start_session(config).await?;
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut ctrl_c = CtrlCListener::new();
    run_headless_with_session(
        session,
        prompt,
        format,
        &mut stdout,
        &mut stderr,
        &mut ctrl_c,
    )
    .await
}

pub(crate) async fn run_headless_with_session(
    session: SessionHandle,
    prompt: String,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ctrl_c: &mut CtrlCListener,
) -> Result<ExitCode> {
    run_headless_with_io(
        session,
        prompt,
        format,
        stdout,
        stderr,
        ctrl_c,
        HeadlessStdin::from_process_stdin(),
    )
    .await
}

pub(crate) async fn run_headless_with_io(
    mut session: SessionHandle,
    prompt: String,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ctrl_c: &mut CtrlCListener,
    mut stdin: HeadlessStdin,
) -> Result<ExitCode> {
    let run_result = run_headless_loop(
        &mut session,
        prompt,
        format,
        stdout,
        stderr,
        ctrl_c,
        &mut stdin,
    )
    .await;
    let shutdown_result = session.shutdown().await;

    let status = run_result?;
    shutdown_result?;
    Ok(status.exit_code())
}

fn classify_failure(kind: TurnFailureKind, cancel_sent: bool) -> HeadlessStatus {
    if cancel_sent || kind == TurnFailureKind::Cancelled {
        HeadlessStatus::Cancelled
    } else if kind == TurnFailureKind::MaxStepsExceeded {
        HeadlessStatus::MaxTurns
    } else {
        HeadlessStatus::Failed
    }
}

fn write_stream_json_event(stdout: &mut dyn Write, event: &Event) -> Result<()> {
    let line = serde_json::to_string(event)?;
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    Ok(())
}

async fn run_headless_loop(
    session: &mut SessionHandle,
    prompt: String,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ctrl_c: &mut CtrlCListener,
    stdin: &mut HeadlessStdin,
) -> Result<HeadlessStatus> {
    let mut session_id: Option<SessionId> = None;
    if let Some(first_event) = session.next_event().await {
        if format == OutputFormat::StreamJson {
            write_stream_json_event(stdout, &first_event)?;
        }
        if let Event::SessionStarted {
            session_id: started_id,
        } = first_event
        {
            if format == OutputFormat::Text {
                writeln!(stderr, "session: {started_id}")?;
            }
            session_id = Some(started_id);
            session.send(Command::SubmitPrompt { prompt }).await?;
        }
    }

    let mut wrote_output = false;
    let mut status = HeadlessStatus::Failed;
    let mut cancel_sent = false;
    let mut waiting_for_compaction = false;
    let mut buffered_text = String::new();
    let mut error_message: Option<String> = None;
    let mut usage = TokenUsage::default();
    let mut tool_calls: usize = 0;

    loop {
        tokio::select! {
            () = ctrl_c.recv() => {
                if !cancel_sent {
                    cancel_sent = true;
                    status = HeadlessStatus::Cancelled;
                    let _ = session.send(Command::CancelTurn).await;
                } else {
                    status = HeadlessStatus::Cancelled;
                    break;
                }
            }
            maybe_event = session.next_event() => {
                let Some(event) = maybe_event else {
                    break;
                };
                if format == OutputFormat::StreamJson {
                    write_stream_json_event(stdout, &event)?;
                }
                match event {
                    Event::TextDelta { delta, .. } => {
                        match format {
                            OutputFormat::Text => {
                                stdout.write_all(delta.as_bytes())?;
                                stdout.flush()?;
                                wrote_output = true;
                            }
                            OutputFormat::Json => {
                                buffered_text.push_str(&delta);
                            }
                            OutputFormat::StreamJson => {}
                        }
                    }
                    Event::UsageUpdated { session_usage, .. }
                    | Event::SessionUsageRestored { session_usage } => {
                        usage = session_usage;
                    }
                    Event::RetryScheduled {
                        attempt,
                        max_attempts,
                        delay_ms,
                        reason,
                        ..
                    } => {
                        if format == OutputFormat::Text {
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
                    }
                    Event::ToolCallStarted { summary, .. } => {
                        tool_calls = tool_calls.saturating_add(1);
                        if format == OutputFormat::Text {
                            if wrote_output {
                                writeln!(stdout)?;
                                stdout.flush()?;
                                wrote_output = false;
                            }
                            writeln!(stderr, "[tool] {summary}")?;
                        }
                    }
                    Event::ToolCallCompleted { ok, output, .. } => {
                        if format == OutputFormat::Text && !ok {
                            writeln!(stderr, "[tool error] {output}")?;
                        }
                    }
                    Event::LocalShellStarted { command } => {
                        if format == OutputFormat::Text {
                            if wrote_output {
                                writeln!(stdout)?;
                                stdout.flush()?;
                                wrote_output = false;
                            }
                            writeln!(stderr, "[! shell] {}", sanitize_command_line(&command, false))?;
                        }
                    }
                    Event::LocalShellOutputDelta { .. } => {}
                    Event::LocalShellCompleted { ok, output, .. } => {
                        if format == OutputFormat::Text && !ok {
                            writeln!(stderr, "[! shell error] {output}")?;
                        }
                    }
                    Event::ApprovalRequested { request, .. } => {
                        if format == OutputFormat::Text && wrote_output {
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
                                status = HeadlessStatus::Cancelled;
                                let _ = session.send(Command::CancelTurn).await;
                            }
                        }
                    }
                    Event::TurnCompleted {
                        auto_compacting, ..
                    } => {
                        if format == OutputFormat::Text && wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                            wrote_output = false;
                        }
                        status = HeadlessStatus::Completed;
                        if auto_compacting {
                            waiting_for_compaction = true;
                        } else {
                            break;
                        }
                    }
                    Event::ContextCompactionStarted { .. } => {
                        if format == OutputFormat::Text {
                            if wrote_output {
                                writeln!(stdout)?;
                                stdout.flush()?;
                                wrote_output = false;
                            }
                            writeln!(stderr, "[compact] compacting session context...")?;
                        }
                        waiting_for_compaction = true;
                    }
                    Event::ContextCompacted { .. } => {
                        if format == OutputFormat::Text {
                            writeln!(stderr, "[compact] context compacted")?;
                        }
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
                    Event::TurnFailed { kind, reason, .. } => {
                        if format == OutputFormat::Text && wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                        }
                        if format != OutputFormat::Json {
                            writeln!(stderr, "oops: {reason}")?;
                        }
                        status = classify_failure(kind, cancel_sent);
                        error_message = Some(reason);
                        break;
                    }
                    Event::CommandRejected { reason } => {
                        if format == OutputFormat::Text && wrote_output {
                            writeln!(stdout)?;
                            stdout.flush()?;
                        }
                        if format != OutputFormat::Json {
                            writeln!(stderr, "oops: {reason}")?;
                        }
                        status = classify_failure(TurnFailureKind::Other, cancel_sent);
                        error_message = Some(reason);
                        break;
                    }
                    Event::Notice { message } => {
                        if format != OutputFormat::Json {
                            let _ = writeln!(stderr, "[notice] {message}");
                        }
                    }
                    Event::SessionStarted { .. }
                    | Event::SessionHistory { .. }
                    | Event::TurnStarted { .. }
                    | Event::ThinkingDelta { .. }
                    | Event::ToolOutputDelta { .. }
                    | Event::ConfigUpdated { .. }
                    | Event::PermissionModeUpdated { .. }
                    | Event::PermissionRulesUpdated { .. }
                    | Event::SessionRewound { .. }
                    | Event::TodoListUpdated { .. }
                    | Event::BackgroundTaskCompleted { .. }
                    | Event::BackgroundTaskReport { .. }
                    | Event::SubagentStatus { .. } => {}
                }
            }
        }
    }

    if format == OutputFormat::Json {
        let payload = HeadlessJsonOutput {
            session_id,
            status: status.as_str(),
            output: buffered_text,
            error: error_message,
            usage,
            tool_calls,
        };
        let encoded = serde_json::to_string(&payload)?;
        writeln!(stdout, "{encoded}")?;
        stdout.flush()?;
    }

    Ok(status)
}

/// Persistent interrupt listener reused across `select!` polls and approval prompts.
pub(crate) struct CtrlCListener {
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
    pub(crate) fn new() -> Self {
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
    pub(crate) fn from_receiver(rx: mpsc::Receiver<()>) -> Self {
        Self {
            inner: CtrlCInner::Channel(rx),
        }
    }

    #[cfg(test)]
    pub(crate) fn disabled() -> Self {
        Self {
            inner: CtrlCInner::Disabled,
        }
    }

    pub(crate) async fn recv(&mut self) {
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
pub(crate) struct StdinLineReader {
    rx: mpsc::Receiver<io::Result<Option<String>>>,
}

impl StdinLineReader {
    fn spawn_stdin() -> io::Result<Self> {
        let stdin = io::stdin();
        Self::spawn_with(move |buf| stdin.read_line(buf))
    }

    pub(crate) fn spawn_with<F>(mut read_line: F) -> io::Result<Self>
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

pub(crate) enum HeadlessStdin {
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

pub(crate) fn write_approval_preview(
    out: &mut dyn Write,
    request: &ApprovalRequest,
) -> io::Result<()> {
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

pub(crate) async fn read_approval_choice(
    reader: &mut StdinLineReader,
    stderr: &mut dyn Write,
    cancel: impl Future<Output = ()>,
) -> Result<Option<(ApprovalDecision, Option<String>)>> {
    tokio::pin!(cancel);

    loop {
        write!(
            stderr,
            "Allow? [a]llow once / [s]ession allow / [p]roject allow / [d]eny [reason] (default: deny): "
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
            "Please enter `a` (allow once), `s` (allow session), `p` (allow project), `d` (deny), or `n <reason>`."
        )?;
    }
}

pub(crate) fn parse_approval_input(raw: &str) -> Option<(ApprovalDecision, Option<String>)> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "a" | "y" | "yes" | "once" => return Some((ApprovalDecision::AllowOnce, None)),
        "s" | "session" | "always" => return Some((ApprovalDecision::AllowSession, None)),
        "p" | "project" | "persist" => return Some((ApprovalDecision::AllowProject, None)),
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use oops_agent::llm::{
        CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
    };
    use oops_proto::{Config, ConfigLayer, ToolCallId};
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct MultiModeProvider {
        mode: &'static str,
        step: AtomicUsize,
    }

    impl Provider for MultiModeProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let mode = self.mode;
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                match mode {
                    "ok" => {
                        let _ = tx
                            .send(ProviderEvent::Usage(TokenUsage {
                                input_tokens: 42,
                                output_tokens: 10,
                                ..TokenUsage::default()
                            }))
                            .await;
                        let _ = tx
                            .send(ProviderEvent::TextDelta("hello ".to_string()))
                            .await;
                        let _ = tx.send(ProviderEvent::TextDelta("world".to_string())).await;
                        Ok(())
                    }
                    "max_turns" => {
                        let _ = tx
                            .send(ProviderEvent::ToolCall(ToolCallRequest {
                                id: ToolCallId::parse(format!("call-{step}")).expect("id"),
                                name: "read".to_string(),
                                arguments_json: r#"{"path":"seed.txt"}"#.to_string(),
                            }))
                            .await;
                        Ok(())
                    }
                    _ => Err(oops_agent::AgentError::Provider {
                        message: "upstream boom".to_string(),
                    }),
                }
            })
        }
    }

    struct FlushCountingWriter {
        buf: Vec<u8>,
        flushes: usize,
        lines_at_flush: Vec<usize>,
    }

    impl Write for FlushCountingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            self.lines_at_flush
                .push(String::from_utf8_lossy(&self.buf).lines().count());
            Ok(())
        }
    }

    #[tokio::test]
    async fn headless_json_and_stream_json_emit_pure_machine_json_and_distinct_exit_codes() {
        let base =
            std::env::temp_dir().join(format!("oops-cli-json-modes-test-{}", std::process::id()));
        let workspace = base.join("ws");
        let sessions_dir = base.join("sessions");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&workspace).expect("mkdir ws");
        std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
        std::fs::write(workspace.join("seed.txt"), "seed\n").expect("write seed");

        // 1. `--output-format json` emits exactly one parseable JSON object on stdout.
        let session = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: workspace.clone(),
                additional_dirs: Vec::new(),
                config: Config {
                    permission_mode: oops_proto::PermissionMode::Bypass,
                    ..Config::default()
                },
                cli_overrides: Default::default(),
                sessions_dir: Some(sessions_dir.clone()),
                resume_session: None,
                global_instructions_path: None,
            },
            Arc::new(MultiModeProvider {
                mode: "ok",
                step: AtomicUsize::new(0),
            }),
        )
        .await
        .expect("start json session");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut ctrl_c = CtrlCListener::disabled();
        let code = run_headless_with_io(
            session,
            "summarize".to_string(),
            OutputFormat::Json,
            &mut stdout,
            &mut stderr,
            &mut ctrl_c,
            HeadlessStdin::NonInteractive,
        )
        .await
        .expect("json run");
        assert_eq!(code, ExitCode::SUCCESS);
        let parsed: serde_json::Value =
            serde_json::from_slice(&stdout).expect("stdout must be a single valid JSON object");
        assert_eq!(parsed["status"], "completed");
        assert_eq!(parsed["output"], "hello world");
        assert_eq!(parsed["usage"]["input_tokens"], 42);
        assert_eq!(parsed["usage"]["output_tokens"], 10);
        assert!(parsed["session_id"].is_string());

        // 2. `--output-format stream-json` flushes each NDJSON event line immediately.
        let stream_session = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: workspace.clone(),
                additional_dirs: Vec::new(),
                config: Config {
                    permission_mode: oops_proto::PermissionMode::Bypass,
                    ..Config::default()
                },
                cli_overrides: Default::default(),
                sessions_dir: Some(sessions_dir.clone()),
                resume_session: None,
                global_instructions_path: None,
            },
            Arc::new(MultiModeProvider {
                mode: "ok",
                step: AtomicUsize::new(0),
            }),
        )
        .await
        .expect("start stream-json session");
        let mut flush_writer = FlushCountingWriter {
            buf: Vec::new(),
            flushes: 0,
            lines_at_flush: Vec::new(),
        };
        let mut stream_err = Vec::new();
        let stream_code = run_headless_with_io(
            stream_session,
            "stream me".to_string(),
            OutputFormat::StreamJson,
            &mut flush_writer,
            &mut stream_err,
            &mut ctrl_c,
            HeadlessStdin::NonInteractive,
        )
        .await
        .expect("stream-json run");
        assert_eq!(stream_code, ExitCode::SUCCESS);
        let raw_ndjson = String::from_utf8(flush_writer.buf).expect("utf8 ndjson");
        let lines: Vec<&str> = raw_ndjson.lines().collect();
        assert!(
            lines.len() >= 5,
            "expected multiple NDJSON events: {raw_ndjson}"
        );
        assert_eq!(
            flush_writer.flushes,
            lines.len(),
            "every NDJSON event line must flush immediately"
        );
        assert_eq!(flush_writer.lines_at_flush[0], 1);
        for line in &lines {
            let val: serde_json::Value =
                serde_json::from_str(line).expect("each NDJSON line must be valid JSON");
            assert!(val["type"].is_string());
        }

        // 3. Max-turns returns distinct EXIT_MAX_TURNS (2) and status `max_turns` in JSON mode.
        let limit_cfg = Config::resolve([ConfigLayer {
            max_tool_steps: Some(1),
            ..ConfigLayer::default()
        }])
        .expect("resolve limit cfg");
        let max_session = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: workspace.clone(),
                additional_dirs: Vec::new(),
                config: Config {
                    permission_mode: oops_proto::PermissionMode::Bypass,
                    ..limit_cfg
                },
                cli_overrides: Default::default(),
                sessions_dir: Some(sessions_dir.clone()),
                resume_session: None,
                global_instructions_path: None,
            },
            Arc::new(MultiModeProvider {
                mode: "max_turns",
                step: AtomicUsize::new(0),
            }),
        )
        .await
        .expect("start max-turns session");
        let mut max_out = Vec::new();
        let mut max_err = Vec::new();
        let max_code = run_headless_with_io(
            max_session,
            "loop".to_string(),
            OutputFormat::Json,
            &mut max_out,
            &mut max_err,
            &mut ctrl_c,
            HeadlessStdin::NonInteractive,
        )
        .await
        .expect("max turns run");
        assert_eq!(max_code, ExitCode::from(EXIT_MAX_TURNS));
        let max_json: serde_json::Value = serde_json::from_slice(&max_out).expect("valid json");
        assert_eq!(max_json["status"], "max_turns");

        // 4. Provider error returns EXIT_FAILURE (1) and status `failed`.
        let err_session = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: workspace,
                additional_dirs: Vec::new(),
                config: Config {
                    permission_mode: oops_proto::PermissionMode::Bypass,
                    ..Config::default()
                },
                cli_overrides: Default::default(),
                sessions_dir: Some(sessions_dir),
                resume_session: None,
                global_instructions_path: None,
            },
            Arc::new(MultiModeProvider {
                mode: "error",
                step: AtomicUsize::new(0),
            }),
        )
        .await
        .expect("start error session");
        let mut err_out = Vec::new();
        let mut err_stderr = Vec::new();
        let err_code = run_headless_with_io(
            err_session,
            "fail".to_string(),
            OutputFormat::Json,
            &mut err_out,
            &mut err_stderr,
            &mut ctrl_c,
            HeadlessStdin::NonInteractive,
        )
        .await
        .expect("error run");
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(err_code, ExitCode::FAILURE);
        let err_json: serde_json::Value = serde_json::from_slice(&err_out).expect("valid json");
        assert_eq!(err_json["status"], "failed");
        assert!(
            err_json["error"]
                .as_str()
                .is_some_and(|m| m.contains("upstream boom"))
        );
    }
}

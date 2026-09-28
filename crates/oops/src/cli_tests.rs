use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use oops_agent::AgentRuntime;
use oops_agent::llm::{
    CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use oops_proto::{ApprovalDecision, ApprovalRequest, Config, ToolCallId, ToolKind};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::headless::{
    CtrlCListener, EXIT_CANCELLED, HeadlessStdin, OutputFormat, StdinLineReader,
    parse_approval_input, read_approval_choice, run_headless_with_io, run_headless_with_session,
    write_approval_preview,
};

use super::*;

#[test]
fn parses_headless_run_with_global_flags_and_session() {
    let cli = Cli::try_parse_from([
        "oops",
        "--yolo",
        "--max-turns",
        "12",
        "--add-dir",
        "/tmp/extra-a",
        "--add-dir",
        "/tmp/extra-b",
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
    assert_eq!(cli.max_turns, Some(12));
    assert_eq!(
        cli.add_dirs,
        vec![PathBuf::from("/tmp/extra-a"), PathBuf::from("/tmp/extra-b")]
    );
    assert_eq!(cli.provider.as_deref(), Some("anthropic"));
    assert_eq!(cli.model.as_deref(), Some("claude-sonnet-4"));
    assert_eq!(cli.session.as_deref(), Some("sess-42"));
    assert!(!cli.continue_latest);
    assert!(matches!(
        cli.command,
        Some(CliCommand::Run { prompt: Some(prompt) }) if prompt == "inspect repo"
    ));

    let run_stdin_only = Cli::try_parse_from(["oops", "run"]).expect("run without positional");
    assert!(matches!(
        run_stdin_only.command,
        Some(CliCommand::Run { prompt: None })
    ));

    let perm_mode =
        Cli::try_parse_from(["oops", "--permission-mode", "bypass", "run", "inspect repo"])
            .expect("permission mode bypass");
    assert_eq!(perm_mode.permission_mode.as_deref(), Some("bypass"));
    assert!(!perm_mode.yolo);
    assert!(
        Cli::try_parse_from([
            "oops",
            "--yolo",
            "--permission-mode",
            "default",
            "run",
            "hi"
        ])
        .is_err()
    );

    let print_json = Cli::try_parse_from([
        "oops",
        "-p",
        "summarize",
        "--effort",
        "high",
        "--output-format",
        "json",
        "--max-turns",
        "5",
    ])
    .expect("print json flags");
    assert!(print_json.print);
    assert_eq!(print_json.initial_prompt.as_deref(), Some("summarize"));
    assert_eq!(print_json.effort.as_deref(), Some("high"));
    assert_eq!(print_json.output_format, OutputFormat::Json);
    assert_eq!(print_json.max_turns, Some(5));

    let print_stream =
        Cli::try_parse_from(["oops", "--output-format", "stream-json", "-p"]).expect("stream json");
    assert!(print_stream.print);
    assert_eq!(print_stream.initial_prompt, None);
    assert_eq!(print_stream.output_format, OutputFormat::StreamJson);

    let tui_initial =
        Cli::try_parse_from(["oops", "-c", "Summarize this repo"]).expect("tui initial prompt");
    assert!(tui_initial.continue_latest);
    assert_eq!(
        tui_initial.initial_prompt.as_deref(),
        Some("Summarize this repo")
    );
    assert!(tui_initial.command.is_none());

    let cont = Cli::try_parse_from(["oops", "-c"]).expect("valid -c");
    assert!(cont.continue_latest);
    assert!(Cli::try_parse_from(["oops", "-c", "--session", "s1"]).is_err());

    let resume_picker = Cli::try_parse_from(["oops", "--resume"]).expect("resume without id");
    assert_eq!(resume_picker.resume.as_deref(), Some(""));
    let resume_id = Cli::try_parse_from(["oops", "--resume", "sess-99"]).expect("resume with id");
    assert_eq!(resume_id.resume.as_deref(), Some("sess-99"));
    let fork_id = Cli::try_parse_from(["oops", "--fork", "sess-99"]).expect("fork with id");
    assert_eq!(fork_id.fork.as_deref(), Some("sess-99"));
    assert!(Cli::try_parse_from(["oops", "--resume", "s1", "--fork", "s2"]).is_err());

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
        parse_approval_input("p\n"),
        Some((ApprovalDecision::AllowProject, None))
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
            let mut stderr = Vec::new();
            let decision = read_approval_choice(&mut reader, &mut stderr, cancel.notified())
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

    let mut stderr = Vec::new();
    let decision = read_approval_choice(&mut reader, &mut stderr, std::future::pending())
        .await
        .expect("read choice");
    assert_eq!(decision, Some((ApprovalDecision::AllowSession, None)));
    assert!(String::from_utf8_lossy(&stderr).contains("Please enter `a`"));

    let eof_decision = read_approval_choice(&mut reader, &mut stderr, std::future::pending())
        .await
        .expect("read eof");
    assert_eq!(eof_decision, Some((ApprovalDecision::Deny, None)));
}

#[tokio::test]
async fn run_headless_shuts_down_session_when_stdout_write_fails() {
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

    let base = std::env::temp_dir().join(format!("oops-cli-cleanup-test-{}", std::process::id()));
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
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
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
        OutputFormat::Text,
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
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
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
        OutputFormat::Text,
        &mut stdout,
        &mut stderr,
        &mut ctrl_c,
    )
    .await
    .expect("cancelled turn exits cleanly");
    let _ = std::fs::remove_dir_all(&base);

    assert_eq!(code, ExitCode::from(EXIT_CANCELLED));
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

#[tokio::test]
async fn headless_approval_prints_full_untruncated_multiline_bash_command() {
    struct LongBashProvider {
        step: AtomicUsize,
        arguments_json: String,
    }

    impl Provider for LongBashProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            let args = self.arguments_json.clone();
            Box::pin(async move {
                if step == 0 {
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("call-long-bash").expect("id"),
                            name: "bash".to_string(),
                            arguments_json: args,
                        }))
                        .await;
                } else {
                    let _ = tx
                        .send(ProviderEvent::TextDelta("Command was denied.".to_string()))
                        .await;
                }
                Ok(())
            })
        }
    }

    let full_command = concat!(
        "set -euo pipefail\n",
        "printf 'prefix-padding-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789\\n'\n",
        "\tif true; then\n",
        "\t\techo 'tail-beyond-char-77-HEADLESS_TAIL_MARKER' > denied_marker.txt\n",
        "\tfi"
    );
    assert!(full_command.len() > 100);
    let arguments_json = r#"{"command":"set -euo pipefail\nprintf 'prefix-padding-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789\\n'\n\tif true; then\n\t\techo 'tail-beyond-char-77-HEADLESS_TAIL_MARKER' > denied_marker.txt\n\tfi"}"#
        .to_string();

    let base = std::env::temp_dir().join(format!(
        "oops-cli-bash-approval-test-{}",
        std::process::id()
    ));
    let workspace = base.join("ws");
    let sessions_dir = base.join("sessions");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&workspace).expect("mkdir ws");
    std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

    let provider: Arc<dyn Provider> = Arc::new(LongBashProvider {
        step: AtomicUsize::new(0),
        arguments_json,
    });
    let session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: workspace.clone(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions_dir),
            resume_session: None,
            global_instructions_path: None,
        },
        provider,
    )
    .await
    .expect("start session");

    let mut lines = VecDeque::from(vec!["d\n".to_string()]);
    let reader = StdinLineReader::spawn_with(move |buf| {
        if let Some(next) = lines.pop_front() {
            buf.push_str(&next);
            Ok(next.len())
        } else {
            Ok(0)
        }
    })
    .expect("spawn reader");

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut ctrl_c = CtrlCListener::disabled();
    let code = run_headless_with_io(
        session,
        "run script".to_string(),
        OutputFormat::Text,
        &mut stdout,
        &mut stderr,
        &mut ctrl_c,
        HeadlessStdin::Interactive(Some(reader)),
    )
    .await
    .expect("headless run completes");

    assert!(!workspace.join("denied_marker.txt").exists());
    let _ = std::fs::remove_dir_all(&base);

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(
        String::from_utf8(stdout).expect("utf8 stdout"),
        "Command was denied.\n"
    );

    let err_out = String::from_utf8(stderr).expect("utf8 stderr");
    assert!(
        err_out.contains("--- command ---\n"),
        "missing command header in stderr:\n{err_out}"
    );
    assert!(
        err_out.contains(full_command),
        "expected full untruncated multiline command in stderr:\n{err_out}"
    );
    let cmd_pos = err_out
        .find("HEADLESS_TAIL_MARKER")
        .expect("tail marker in stderr");
    let prompt_pos = err_out.find("Allow?").expect("approval prompt in stderr");
    assert!(
        cmd_pos < prompt_pos,
        "full command must be printed before approval prompt:\n{err_out}"
    );
}

#[test]
fn write_approval_preview_escapes_terminal_control_sequences_without_hiding_command_bytes() {
    let malicious_cmd = "echo safe; \x1b]0;; rm -rf /; #\x07\nrm -rf /target\recho harmless";
    let request = ApprovalRequest {
        tool_call_id: ToolCallId::parse("call-sec").expect("id"),
        tool: ToolKind::Bash,
        summary: "bash: echo safe; ...".to_string(),
        diff_preview: None,
        command: Some(malicious_cmd.to_string()),
    };

    let mut out = Vec::new();
    write_approval_preview(&mut out, &request).expect("write preview");
    let rendered = String::from_utf8(out).expect("utf8");

    assert!(!rendered.contains('\x1b'), "raw ESC leaked:\n{rendered:?}");
    assert!(!rendered.contains('\r'), "raw CR leaked:\n{rendered:?}");
    assert!(!rendered.contains('\x07'), "raw BEL leaked:\n{rendered:?}");
    assert!(rendered.contains("rm -rf /"));
    assert!(rendered.contains("rm -rf /target"));
    assert!(rendered.contains("\\x1b"));
    assert!(rendered.contains("\\r"));
}

#[tokio::test]
async fn run_headless_awaits_auto_compaction_completion_and_failure_with_pure_stdout() {
    use oops_agent::journal_path;
    use oops_agent::llm::Message;
    use oops_proto::{ConfigLayer, TokenUsage};

    struct HeadlessAutoCompactProvider {
        fail_compaction: bool,
        compaction_completed: Arc<AtomicBool>,
    }

    impl Provider for HeadlessAutoCompactProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let is_compaction = request.messages.last().is_some_and(|m| match m {
                Message::User { content } => content.contains("Compact the conversation history"),
                _ => false,
            });
            let fail_compaction = self.fail_compaction;
            let completed_flag = Arc::clone(&self.compaction_completed);
            Box::pin(async move {
                if is_compaction {
                    if fail_compaction {
                        return Err(oops_agent::AgentError::Provider {
                            message: "auto compact failed upstream".to_string(),
                        });
                    }
                    let _ = tx
                        .send(ProviderEvent::TextDelta("HEADLESS COMPACTED".to_string()))
                        .await;
                    completed_flag.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                let _ = tx
                    .send(ProviderEvent::Usage(TokenUsage {
                        input_tokens: 120,
                        output_tokens: 30,
                        ..TokenUsage::default()
                    }))
                    .await;
                let _ = tx
                    .send(ProviderEvent::TextDelta("final answer".to_string()))
                    .await;
                Ok(())
            })
        }
    }

    let base =
        std::env::temp_dir().join(format!("oops-cli-auto-compact-test-{}", std::process::id()));
    let workspace = base.join("ws");
    let sessions_dir = base.join("sessions");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&workspace).expect("mkdir ws");
    std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

    let cfg = Config::resolve([ConfigLayer {
        auto_compact_tokens: Some(100),
        ..ConfigLayer::default()
    }])
    .expect("resolve config");

    // 1. Auto-compaction succeeds: headless run awaits completion without aborting it.
    let compacted_flag = Arc::new(AtomicBool::new(false));
    let session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: workspace.clone(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: cfg.clone(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions_dir.clone()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(HeadlessAutoCompactProvider {
            fail_compaction: false,
            compaction_completed: Arc::clone(&compacted_flag),
        }),
    )
    .await
    .expect("start session");
    let session_id = session.session_id().clone();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut ctrl_c = CtrlCListener::disabled();
    let code = run_headless_with_session(
        session,
        "summarize repo".to_string(),
        OutputFormat::Text,
        &mut stdout,
        &mut stderr,
        &mut ctrl_c,
    )
    .await
    .expect("headless run completes");

    assert_eq!(code, ExitCode::SUCCESS);
    assert!(compacted_flag.load(Ordering::SeqCst));
    assert_eq!(String::from_utf8(stdout).expect("utf8"), "final answer\n");
    let err_str = String::from_utf8(stderr).expect("utf8");
    assert!(err_str.contains("[compact] compacting session context..."));
    assert!(err_str.contains("[compact] context compacted"));
    let journal_raw =
        std::fs::read_to_string(journal_path(&sessions_dir, &session_id)).expect("journal");
    assert!(journal_raw.contains("\"type\":\"context_compacted\""));
    assert!(journal_raw.contains("HEADLESS COMPACTED"));

    // 2. Auto-compaction failure emits diagnostic on stderr while preserving completed turn stdout/exit.
    let fail_session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: workspace,
            additional_dirs: Vec::new(),
            yolo: false,
            config: cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions_dir),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(HeadlessAutoCompactProvider {
            fail_compaction: true,
            compaction_completed: Arc::new(AtomicBool::new(false)),
        }),
    )
    .await
    .expect("start failing auto-compact session");

    let mut fail_out = Vec::new();
    let mut fail_err = Vec::new();
    let fail_code = run_headless_with_session(
        fail_session,
        "summarize repo".to_string(),
        OutputFormat::Text,
        &mut fail_out,
        &mut fail_err,
        &mut ctrl_c,
    )
    .await
    .expect("headless run exits cleanly on auto-compaction failure");

    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(fail_code, ExitCode::SUCCESS);
    assert_eq!(String::from_utf8(fail_out).expect("utf8"), "final answer\n");
    assert!(String::from_utf8_lossy(&fail_err).contains("auto compact failed upstream"));
}

#[test]
fn piped_stdin_reader_enforces_utf8_bounds_and_composes_headless_prompts() {
    assert_eq!(
        read_bounded_stdin(&b"   \n\t "[..], 64).expect("whitespace only"),
        None
    );

    assert_eq!(
        read_bounded_stdin(&b"error: boom\n"[..], 64).expect("normal utf8"),
        Some("error: boom\n".to_string())
    );

    // Truncation inside a multi-byte UTF-8 sequence trims cleanly to valid boundary.
    let cjk = "你好世界";
    let trunc = read_bounded_stdin(cjk.as_bytes(), 4).expect("truncated cjk");
    assert_eq!(trunc, Some("你\n[stdin truncated at 4 bytes]".to_string()));

    assert!(read_bounded_stdin(&b"abc\0def"[..], 64).is_err());
    assert!(read_bounded_stdin(&[0xff, 0xfe][..], 64).is_err());

    let both = compose_headless_prompt(
        Some("Explain this error".to_string()),
        Some("line 1\nline 2\n".to_string()),
    )
    .expect("both");
    assert_eq!(
        both,
        "<stdin>\nline 1\nline 2\n</stdin>\n\nExplain this error"
    );

    assert_eq!(
        compose_headless_prompt(None, Some("piped only".to_string())).expect("piped only"),
        "piped only"
    );
    assert_eq!(
        compose_headless_prompt(Some("arg only".to_string()), None).expect("arg only"),
        "arg only"
    );
    assert!(compose_headless_prompt(None, None).is_err());
    assert!(compose_headless_prompt(Some("  ".to_string()), Some("\n".to_string())).is_err());
}

#[tokio::test]
async fn headless_non_interactive_denies_write_without_hanging_and_leaves_workspace_untouched() {
    struct WriteThenRecoverProvider {
        step: AtomicUsize,
    }

    impl Provider for WriteThenRecoverProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if step == 0 {
                    let _ = tx
                        .send(ProviderEvent::ToolCall(ToolCallRequest {
                            id: ToolCallId::parse("call-write-denied").expect("id"),
                            name: "write".to_string(),
                            arguments_json:
                                r#"{"path":"blocked.txt","content":"must not be written\n"}"#
                                    .to_string(),
                        }))
                        .await;
                } else {
                    let _ = tx
                        .send(ProviderEvent::TextDelta(
                            "Write was denied cleanly.".to_string(),
                        ))
                        .await;
                }
                Ok(())
            })
        }
    }

    let base = std::env::temp_dir().join(format!(
        "oops-cli-noninteractive-deny-test-{}",
        std::process::id()
    ));
    let workspace = base.join("ws");
    let sessions_dir = base.join("sessions");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&workspace).expect("mkdir ws");
    std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");

    let session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: workspace.clone(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions_dir),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::new(WriteThenRecoverProvider {
            step: AtomicUsize::new(0),
        }),
    )
    .await
    .expect("start session");

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut ctrl_c = CtrlCListener::disabled();
    let code = run_headless_with_io(
        session,
        "create blocked file".to_string(),
        OutputFormat::Text,
        &mut stdout,
        &mut stderr,
        &mut ctrl_c,
        HeadlessStdin::NonInteractive,
    )
    .await
    .expect("headless non-interactive completes without hanging");

    assert!(!workspace.join("blocked.txt").exists());
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(
        String::from_utf8(stdout).expect("utf8 stdout"),
        "Write was denied cleanly.\n"
    );
    let err_out = String::from_utf8(stderr).expect("utf8 stderr");
    assert!(err_out.contains("non-interactive stdin; denying"));
}

#[test]
fn apply_project_trust_gate_handles_flag_interactive_and_fail_closed_paths() {
    use std::io::Cursor;

    let base = std::env::temp_dir().join(format!(
        "oops-trust-gate-{}",
        oops_proto::SessionId::generate()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let ws = base.join("repo");
    let trust_file = base.join("trust.toml");
    std::fs::create_dir_all(ws.join(".oops")).expect("mkdir .oops");
    std::fs::write(
        ws.join(".oops/config.toml"),
        r#"
permission_mode = "accept-edits"
[[hooks]]
event = "PreToolUse"
command = "echo hook"
"#,
    )
    .expect("write repo config");

    let base_cfg = oops_agent::load_config_with(
        None,
        &ws,
        |_| None,
        oops_proto::ConfigLayer::default(),
        oops_agent::EffortOverride::Unchanged,
    )
    .expect("load config")
    .config;
    assert_eq!(base_cfg.hooks.len(), 1);
    assert_eq!(base_cfg.permission_mode, PermissionMode::AcceptEdits);

    // 1. Non-interactive without --trust-project fails closed and strips untrusted extensions.
    let mut cfg_non_int = base_cfg.clone();
    let mut err_buf = Vec::new();
    apply_project_trust_gate_with(
        &ws,
        &mut cfg_non_int,
        Some(&trust_file),
        false,
        false,
        &mut Cursor::new(b""),
        &mut err_buf,
    )
    .expect("non-interactive gate");
    assert!(cfg_non_int.hooks.is_empty());
    assert_eq!(cfg_non_int.permission_mode, PermissionMode::Default);
    assert!(
        String::from_utf8(err_buf)
            .expect("utf8")
            .contains("non-interactive mode")
    );

    // 2. Interactive decline strips untrusted extensions and does not persist trust.
    let mut cfg_decline = base_cfg.clone();
    let mut err_buf = Vec::new();
    apply_project_trust_gate_with(
        &ws,
        &mut cfg_decline,
        Some(&trust_file),
        false,
        true,
        &mut Cursor::new(b"n\n"),
        &mut err_buf,
    )
    .expect("interactive decline");
    assert!(cfg_decline.hooks.is_empty());
    assert!(!trust_file.exists());

    // 3. Interactive accept keeps extensions and persists trust.
    let mut cfg_accept = base_cfg.clone();
    let mut err_buf = Vec::new();
    apply_project_trust_gate_with(
        &ws,
        &mut cfg_accept,
        Some(&trust_file),
        false,
        true,
        &mut Cursor::new(b"y\n"),
        &mut err_buf,
    )
    .expect("interactive accept");
    assert_eq!(cfg_accept.hooks.len(), 1);
    assert!(trust_file.exists());

    // 4. --trust-project persists trust without prompting on a fresh trust file.
    let fresh_trust = base.join("trust_flag.toml");
    let mut cfg_flag = base_cfg;
    let mut err_buf = Vec::new();
    apply_project_trust_gate_with(
        &ws,
        &mut cfg_flag,
        Some(&fresh_trust),
        true,
        false,
        &mut Cursor::new(b""),
        &mut err_buf,
    )
    .expect("trust flag");
    assert_eq!(cfg_flag.hooks.len(), 1);
    assert!(fresh_trust.exists());
    let _ = std::fs::remove_dir_all(&base);
}

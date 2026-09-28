use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, HistoryItem, ToolCallId, ToolKind};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture, ToolCallRequest};
use crate::{AgentRuntime, SessionConfig, list_workspace_files};

struct StepProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
}

impl StepProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps),
        })
    }
}

impl Provider for StepProvider {
    fn stream_completion<'a>(
        &'a self,
        _request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        let events = {
            let mut guard = self.steps.lock().expect("lock steps");
            if guard.is_empty() {
                vec![ProviderEvent::TextDelta("done".to_string())]
            } else {
                guard.remove(0)
            }
        };
        Box::pin(async move {
            for ev in events {
                if tx.send(ev).await.is_err() {
                    return Ok(());
                }
            }
            Ok(())
        })
    }
}

fn call_ev(id: &str, name: &str, args: &str) -> ProviderEvent {
    ProviderEvent::ToolCall(ToolCallRequest {
        id: ToolCallId::parse(id).expect("valid tool id"),
        name: name.to_string(),
        arguments_json: args.to_string(),
    })
}

fn cfg(ws: &TempDir, sessions: &TempDir, resume: Option<oops_proto::SessionId>) -> SessionConfig {
    SessionConfig {
        workspace_root: ws.path().to_path_buf(),
        additional_dirs: Vec::new(),
        config: Config::default(),
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.path().to_path_buf()),
        resume_session: resume,
        global_instructions_path: None,
    }
}

#[tokio::test]
async fn ls_glob_and_grep_auto_execute_respect_gitignore_and_replay_in_history() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    std::fs::write(ws.path().join(".gitignore"), "ignored_dir/\n*.log\n").expect("gitignore");
    std::fs::create_dir_all(ws.path().join(".git/objects")).expect("mkdir .git");
    std::fs::write(ws.path().join(".git/objects/secret.rs"), "needle_git").expect("git file");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::create_dir_all(ws.path().join("ignored_dir")).expect("mkdir ignored");
    std::fs::write(ws.path().join("src/lib.rs"), "pub fn needle_alpha() {}\n").expect("lib.rs");
    std::fs::write(ws.path().join("src/main.rs"), "fn NEEDLE_BETA() {}\n").expect("main.rs");
    std::fs::write(ws.path().join("src/readme.txt"), "needle_txt\n").expect("readme");
    std::fs::write(ws.path().join("ignored_dir/skip.rs"), "needle_ignored\n").expect("skip");
    std::fs::write(ws.path().join("debug.log"), "needle_log\n").expect("log");
    std::fs::write(ws.path().join("src/bin.dat"), b"needle_bin\0\xff\xfe").expect("binary");
    std::fs::write(ws.path().join(".hidden"), "secret_dot\n").expect("hidden");

    let provider = StepProvider::new(vec![
        vec![
            call_ev("c-ls", "ls", r#"{}"#),
            call_ev("c-ls-h", "ls", r#"{"include_hidden":true}"#),
            call_ev("c-glob", "glob", r#"{"pattern":"**/*.rs"}"#),
            call_ev(
                "c-glob-ign",
                "glob",
                r#"{"pattern":"**/*.rs","include_ignored":true}"#,
            ),
            call_ev(
                "c-grep",
                "grep",
                r#"{"pattern":"needle_","glob":"*.rs","case_sensitive":false}"#,
            ),
            call_ev(
                "c-grep-lit",
                "grep",
                r#"{"pattern":"needle_alpha()","path":"src/lib.rs","literal":true}"#,
            ),
        ],
        vec![ProviderEvent::TextDelta("all searched".to_string())],
    ]);

    let mut session = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, None),
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start");
    let session_id = session.session_id().clone();
    let _ = session.next_event().await;

    session
        .send(Command::SubmitPrompt {
            prompt: "explore workspace".to_string(),
        })
        .await
        .expect("submit");

    let mut completed: Vec<(ToolCallId, ToolKind, bool, String)> = Vec::new();
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ApprovalRequested { .. } => {
                panic!("read-only ls/glob/grep must never prompt for approval");
            }
            Event::ToolCallCompleted {
                tool_call_id,
                tool,
                ok,
                output,
                ..
            } => completed.push((tool_call_id, tool, ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    assert_eq!(completed.len(), 6);

    assert_eq!(completed[0].1, ToolKind::Ls);
    assert!(completed[0].2);
    assert!(completed[0].3.contains("src/"));
    assert!(!completed[0].3.contains(".hidden"));

    assert!(completed[1].2);
    assert!(completed[1].3.contains(".hidden"));

    assert_eq!(completed[2].1, ToolKind::Glob);
    assert!(completed[2].2);
    assert!(completed[2].3.contains("src/lib.rs"));
    assert!(completed[2].3.contains("src/main.rs"));
    assert!(!completed[2].3.contains("ignored_dir/skip.rs"));
    assert!(!completed[2].3.contains(".git/"));

    assert!(completed[3].2);
    assert!(completed[3].3.contains("ignored_dir/skip.rs"));
    assert!(!completed[3].3.contains(".git/"));

    assert_eq!(completed[4].1, ToolKind::Grep);
    assert!(completed[4].2);
    assert!(completed[4].3.contains("src/lib.rs:1:"));
    assert!(completed[4].3.contains("src/main.rs:1:"));
    assert!(!completed[4].3.contains("readme.txt"));
    assert!(!completed[4].3.contains("ignored_dir"));
    assert!(!completed[4].3.contains("bin.dat"));
    assert!(!completed[4].3.contains(".git/"));

    assert!(completed[5].2);
    assert!(
        completed[5]
            .3
            .contains("src/lib.rs:1: pub fn needle_alpha() {}")
    );

    let mut resumed = AgentRuntime::start_session_with_provider(
        cfg(&ws, &sessions, Some(session_id)),
        StepProvider::new(vec![]),
    )
    .await
    .expect("resume");
    let _ = resumed.next_event().await;
    let Some(Event::SessionHistory { items }) = resumed.next_event().await else {
        panic!("expected SessionHistory");
    };
    let replayed_tools: Vec<ToolKind> = items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::Tool { tool, .. } => Some(*tool),
            _ => None,
        })
        .collect();
    assert_eq!(
        replayed_tools,
        vec![
            ToolKind::Ls,
            ToolKind::Ls,
            ToolKind::Glob,
            ToolKind::Glob,
            ToolKind::Grep,
            ToolKind::Grep,
        ]
    );
    resumed.shutdown().await.expect("shutdown resumed");
}

#[tokio::test]
async fn search_tools_block_traversal_symlink_escapes_and_truncate_large_outputs() {
    let ws = TempDir::new().expect("ws");
    let outside = TempDir::new().expect("outside");
    let sessions = TempDir::new().expect("sessions");

    std::fs::write(outside.path().join("secret.rs"), "TOP_SECRET_OUTSIDE\n").expect("outside");
    std::fs::create_dir_all(ws.path().join("many")).expect("mkdir many");
    for i in 0..220 {
        std::fs::write(
            ws.path().join(format!("many/f_{i:03}.txt")),
            format!("hit_{i:03}\n"),
        )
        .expect("write file");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.path(), ws.path().join("escape_dir")).expect("symlink dir");
        symlink(
            outside.path().join("secret.rs"),
            ws.path().join("escape_file.rs"),
        )
        .expect("symlink file");
    }

    let mut calls = vec![
        call_ev("c-ls-esc", "ls", r#"{"path":".."}"#),
        call_ev("c-glob-esc", "glob", r#"{"pattern":"*","path":".."}"#),
        call_ev(
            "c-grep-esc",
            "grep",
            r#"{"pattern":"TOP_SECRET","path":".."}"#,
        ),
        call_ev("c-ls-root", "ls", r#"{}"#),
        call_ev("c-glob-root", "glob", r#"{"pattern":"**/*"}"#),
        call_ev("c-grep-root", "grep", r#"{"pattern":"TOP_SECRET_OUTSIDE"}"#),
        call_ev("c-ls-many", "ls", r#"{"path":"many"}"#),
        call_ev("c-glob-many", "glob", r#"{"pattern":"many/*.txt"}"#),
        call_ev("c-grep-many", "grep", r#"{"pattern":"hit_","path":"many"}"#),
    ];
    #[cfg(unix)]
    {
        calls.extend([
            call_ev("c-ls-sym", "ls", r#"{"path":"escape_dir"}"#),
            call_ev(
                "c-glob-sym",
                "glob",
                r#"{"pattern":"*","path":"escape_dir"}"#,
            ),
            call_ev(
                "c-grep-sym-dir",
                "grep",
                r#"{"pattern":"TOP_SECRET","path":"escape_dir"}"#,
            ),
            call_ev(
                "c-grep-sym-file",
                "grep",
                r#"{"pattern":"TOP_SECRET","path":"escape_file.rs"}"#,
            ),
        ]);
    }

    let provider = StepProvider::new(vec![
        calls,
        vec![ProviderEvent::TextDelta("checked".to_string())],
    ]);

    let mut session =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, None), provider)
            .await
            .expect("start");
    let _ = session.next_event().await;
    session
        .send(Command::SubmitPrompt {
            prompt: "boundary check".to_string(),
        })
        .await
        .expect("submit");

    let mut results: Vec<(ToolCallId, bool, String)> = Vec::new();
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => results.push((tool_call_id, ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    let by_id = |id: &str| -> (bool, &str) {
        results
            .iter()
            .find(|(cid, _, _)| cid.as_str() == id)
            .map(|(_, ok, out)| (*ok, out.as_str()))
            .unwrap_or_else(|| panic!("missing tool result for {id}"))
    };

    for id in ["c-ls-esc", "c-glob-esc", "c-grep-esc"] {
        let (ok, out) = by_id(id);
        assert!(
            !ok && out.contains("escapes workspace boundary"),
            "{id}: {out}"
        );
    }

    let (ok, ls_root) = by_id("c-ls-root");
    assert!(ok);
    assert!(ls_root.contains("many/"));
    assert!(!ls_root.contains("escape_dir"));
    assert!(!ls_root.contains("escape_file.rs"));

    let (ok, glob_root) = by_id("c-glob-root");
    assert!(ok);
    assert!(!glob_root.contains("escape_file.rs"));
    assert!(!glob_root.contains("escape_dir"));
    assert!(!glob_root.contains("secret.rs"));

    let (ok, grep_root) = by_id("c-grep-root");
    assert!(ok && grep_root == "(no matches)");

    let (ok, ls_many) = by_id("c-ls-many");
    assert!(ok && ls_many.contains("[truncated: showing 200 of 220 entries]"));
    let (ok, glob_many) = by_id("c-glob-many");
    assert!(ok && glob_many.contains("[truncated:"));
    let (ok, grep_many) = by_id("c-grep-many");
    assert!(ok && grep_many.contains("[truncated:"));

    #[cfg(unix)]
    for id in [
        "c-ls-sym",
        "c-glob-sym",
        "c-grep-sym-dir",
        "c-grep-sym-file",
    ] {
        let (ok, out) = by_id(id);
        assert!(
            !ok && out.contains("escapes workspace boundary"),
            "{id}: {out}"
        );
    }
}

#[tokio::test]
async fn list_workspace_files_respects_gitignore_cap_symlink_safety_and_cancel() {
    let ws = TempDir::new().expect("ws");
    let outside = TempDir::new().expect("outside");
    std::fs::write(ws.path().join(".gitignore"), "target/\n").expect("gitignore");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::create_dir_all(ws.path().join("target")).expect("mkdir target");
    std::fs::write(ws.path().join("Cargo.toml"), "[package]\n").expect("cargo");
    std::fs::write(ws.path().join("src/a.rs"), "fn a() {}\n").expect("a");
    std::fs::write(ws.path().join("src/b.rs"), "fn b() {}\n").expect("b");
    std::fs::write(ws.path().join("target/out.rs"), "ignored\n").expect("ignored");
    std::fs::write(outside.path().join("leak.rs"), "leak\n").expect("leak");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            outside.path().join("leak.rs"),
            ws.path().join("src/leak_link.rs"),
        )
        .expect("symlink");
    }

    let files = list_workspace_files(ws.path(), 50, CancellationToken::new())
        .await
        .expect("list files");
    assert_eq!(files, vec!["Cargo.toml", "src/a.rs", "src/b.rs"]);

    let capped = list_workspace_files(ws.path(), 2, CancellationToken::new())
        .await
        .expect("capped list");
    assert_eq!(capped, vec!["Cargo.toml", "src/a.rs"]);

    let zero_cap = list_workspace_files(ws.path(), 0, CancellationToken::new())
        .await
        .expect("zero-cap list");
    assert!(zero_cap.is_empty());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let empty = list_workspace_files(ws.path(), 50, cancelled)
        .await
        .expect("cancelled list");
    assert!(empty.is_empty());
}

#[tokio::test]
async fn grep_applies_glob_filter_when_path_is_a_single_file() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(ws.path().join("src/lib.rs"), "needle_here\n").expect("write rs");
    std::fs::write(ws.path().join("Cargo.toml"), "needle_here\n").expect("write toml");

    let provider = StepProvider::new(vec![
        vec![
            call_ev(
                "g-miss-ext",
                "grep",
                r#"{"pattern":"needle_here","path":"Cargo.toml","glob":"*.rs"}"#,
            ),
            call_ev(
                "g-hit-ext",
                "grep",
                r#"{"pattern":"needle_here","path":"src/lib.rs","glob":"*.rs"}"#,
            ),
            call_ev(
                "g-hit-rel",
                "grep",
                r#"{"pattern":"needle_here","path":"src/lib.rs","glob":"src/*.rs"}"#,
            ),
            call_ev(
                "g-miss-rel",
                "grep",
                r#"{"pattern":"needle_here","path":"src/lib.rs","glob":"other/*.rs"}"#,
            ),
        ],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut session =
        AgentRuntime::start_session_with_provider(cfg(&ws, &sessions, None), provider)
            .await
            .expect("start");
    let _ = session.next_event().await;
    session
        .send(Command::SubmitPrompt {
            prompt: "grep single file glob".to_string(),
        })
        .await
        .expect("submit");

    let mut results = Vec::new();
    while let Some(ev) = session.next_event().await {
        match ev {
            Event::ToolCallCompleted { ok, output, .. } => results.push((ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    session.shutdown().await.expect("shutdown");

    assert_eq!(results.len(), 4);
    assert!(results[0].0 && results[0].1 == "(no matches)");
    assert!(results[1].0 && results[1].1.contains("src/lib.rs:1: needle_here"));
    assert!(results[2].0 && results[2].1.contains("src/lib.rs:1: needle_here"));
    assert!(results[3].0 && results[3].1 == "(no matches)");
}

#[tokio::test]
async fn search_tools_honor_cancellation_for_ls_glob_and_grep() {
    use crate::tools::{PendingAction, PreparedCall, execute_search, prepare_tool_call};
    use crate::workspace::Workspace;

    let ws_dir = TempDir::new().expect("ws");
    let body = "match_line\n".repeat(600);
    std::fs::write(ws_dir.path().join("big.txt"), &body).expect("write big.txt");
    std::fs::write(ws_dir.path().join("other.txt"), "match_line\n").expect("write other.txt");

    let ws = Workspace::new(ws_dir.path()).await.expect("workspace");
    let config = Config::default();

    let cases = [
        ("ls", r#"{}"#, "ls cancelled"),
        ("glob", r#"{"pattern":"**/*.txt"}"#, "glob cancelled"),
        ("grep", r#"{"pattern":"match_line"}"#, "grep cancelled"),
        (
            "grep",
            r#"{"pattern":"match_line","path":"big.txt"}"#,
            "grep cancelled",
        ),
    ];

    for (name, args, expected_msg) in cases {
        let PreparedCall::Action(PendingAction::Search(task)) =
            prepare_tool_call(&ws, &config, None, name, args).await
        else {
            panic!("expected PreparedCall::Action(PendingAction::Search) for {name}");
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome =
            execute_search(ws.root().to_path_buf(), ws.allowed_roots(), task, cancel).await;
        assert!(!outcome.ok, "{name} should fail when cancelled");
        assert_eq!(outcome.output, expected_msg);
    }
}

#[tokio::test]
async fn glob_reports_truncation_even_when_path_contains_truncated_marker() {
    use crate::tools::{PendingAction, PreparedCall, execute_search, prepare_tool_call};
    use crate::workspace::Workspace;

    let ws_dir = TempDir::new().expect("ws");
    std::fs::write(ws_dir.path().join("000_[truncated:fake.txt"), "x").expect("write marker file");
    for i in 0..205 {
        std::fs::write(ws_dir.path().join(format!("f_{i:03}.txt")), "x").expect("write file");
    }

    let ws = Workspace::new(ws_dir.path()).await.expect("workspace");
    let PreparedCall::Action(PendingAction::Search(task)) = prepare_tool_call(
        &ws,
        &Config::default(),
        None,
        "glob",
        r#"{"pattern":"*.txt"}"#,
    )
    .await
    else {
        panic!("expected PreparedCall::Action(PendingAction::Search)");
    };
    let outcome = execute_search(
        ws.root().to_path_buf(),
        ws.allowed_roots(),
        task,
        CancellationToken::new(),
    )
    .await;
    assert!(outcome.ok);
    assert!(outcome.output.contains("000_[truncated:fake.txt"));
    assert!(
        outcome
            .output
            .ends_with("[truncated: showing first 200 files]\n"),
        "expected trailing count truncation notice, got tail: {:?}",
        &outcome.output[outcome.output.len().saturating_sub(120)..]
    );
}

#[tokio::test]
async fn additional_dirs_allow_file_and_search_tools_while_blocking_siblings() {
    let parent = TempDir::new().expect("parent");
    let ws_dir = parent.path().join("ws");
    let extra_dir = parent.path().join("extra");
    let sibling_dir = parent.path().join("sibling");
    let sessions = TempDir::new().expect("sessions");
    std::fs::create_dir_all(&ws_dir).expect("mkdir ws");
    std::fs::create_dir_all(&extra_dir).expect("mkdir extra");
    std::fs::create_dir_all(&sibling_dir).expect("mkdir sibling");
    std::fs::write(extra_dir.join("note.txt"), "needle_in_extra\n").expect("write extra");
    std::fs::write(sibling_dir.join("secret.txt"), "hidden\n").expect("write sibling");

    let extra_str = extra_dir.to_string_lossy().into_owned();
    let extra_file = extra_dir.join("note.txt").to_string_lossy().into_owned();
    let sibling_file = sibling_dir
        .join("secret.txt")
        .to_string_lossy()
        .into_owned();

    let provider = StepProvider::new(vec![
        vec![
            call_ev(
                "r-ok",
                "read",
                &serde_json::json!({ "path": extra_file }).to_string(),
            ),
            call_ev(
                "ls-ok",
                "ls",
                &serde_json::json!({ "path": extra_str }).to_string(),
            ),
            call_ev(
                "g-ok",
                "grep",
                &serde_json::json!({ "pattern": "needle_in_extra", "path": extra_str }).to_string(),
            ),
            call_ev(
                "e-ok",
                "edit",
                &serde_json::json!({
                    "path": extra_file,
                    "old_text": "needle_in_extra",
                    "new_text": "updated_in_extra"
                })
                .to_string(),
            ),
            call_ev(
                "r-deny",
                "read",
                &serde_json::json!({ "path": sibling_file }).to_string(),
            ),
        ],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]);

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws_dir,
            additional_dirs: vec![extra_dir.clone()],
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..Config::default()
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        provider,
    )
    .await
    .expect("start");
    let _ = handle.next_event().await;
    handle
        .send(Command::SubmitPrompt {
            prompt: "check extra dir".to_string(),
        })
        .await
        .expect("send");

    let mut outcomes = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted {
                tool_call_id,
                ok,
                output,
                ..
            } => outcomes.push((tool_call_id.as_str().to_string(), ok, output)),
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert_eq!(outcomes.len(), 5);
    assert!(outcomes[0].1 && outcomes[0].2.contains("needle_in_extra"));
    assert!(outcomes[1].1 && outcomes[1].2.contains("note.txt"));
    assert!(outcomes[2].1 && outcomes[2].2.contains("needle_in_extra"));
    assert!(outcomes[3].1);
    assert!(!outcomes[4].1 && outcomes[4].2.contains("escapes workspace boundary"));
    assert_eq!(
        std::fs::read_to_string(extra_dir.join("note.txt")).expect("read edited"),
        "updated_in_extra\n"
    );
}

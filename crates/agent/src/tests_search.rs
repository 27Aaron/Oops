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
        yolo: false,
        config: Config::default(),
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

    let provider = StepProvider::new(vec![
        vec![
            call_ev("c-ls-esc", "ls", r#"{"path":".."}"#),
            call_ev("c-glob-esc", "glob", r#"{"pattern":"*","path":".."}"#),
            call_ev(
                "c-grep-esc",
                "grep",
                r#"{"pattern":"TOP_SECRET","path":".."}"#,
            ),
            call_ev("c-grep-root", "grep", r#"{"pattern":"TOP_SECRET_OUTSIDE"}"#),
            call_ev("c-glob-many", "glob", r#"{"pattern":"many/*.txt"}"#),
            call_ev("c-grep-many", "grep", r#"{"pattern":"hit_","path":"many"}"#),
        ],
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

    assert!(!results[0].1 && results[0].2.contains("escapes workspace boundary"));
    assert!(!results[1].1 && results[1].2.contains("escapes workspace boundary"));
    assert!(!results[2].1 && results[2].2.contains("escapes workspace boundary"));
    assert!(results[3].1 && results[3].2 == "(no matches)");
    assert!(results[4].1 && results[4].2.contains("[truncated:"));
    assert!(results[5].1 && results[5].2.contains("[truncated:"));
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

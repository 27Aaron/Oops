use std::fs;
use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, HookDefinition, HookEvent, PermissionMode, ToolCallId};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::hooks::matcher_matches;
use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use crate::{AgentRuntime, SessionConfig};

struct ScriptedProvider {
    steps: Mutex<Vec<Vec<ProviderEvent>>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl ScriptedProvider {
    fn new(steps: Vec<Vec<ProviderEvent>>) -> Self {
        Self {
            steps: Mutex::new(steps),
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for ScriptedProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.requests.lock().expect("lock").push(request);
        let events = {
            let mut guard = self.steps.lock().expect("lock");
            if guard.is_empty() {
                vec![ProviderEvent::TextDelta("done".to_string())]
            } else {
                guard.remove(0)
            }
        };
        Box::pin(async move {
            for ev in events {
                let _ = tx.send(ev).await;
            }
            Ok(())
        })
    }
}

#[test]
fn hook_matcher_supports_wildcards_and_alternation() {
    assert!(matcher_matches(None, Some("bash")));
    assert!(matcher_matches(Some("*"), Some("write")));
    assert!(matcher_matches(Some("write|edit"), Some("edit")));
    assert!(!matcher_matches(Some("write|edit"), Some("bash")));
    assert!(matcher_matches(Some("mcp__gh__*"), Some("mcp__gh__issue")));
    assert!(!matcher_matches(Some("bash"), None));
}

#[tokio::test]
async fn pre_tool_use_hook_blocks_dangerous_command_and_returns_reason_to_model() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");

    let cfg = Config {
        permission_mode: PermissionMode::Bypass,
        hooks: vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("bash".to_string()),
            // Reads stdin JSON; blocks when command mentions forbidden marker.
            command: r#"payload=$(cat); if echo "$payload" | grep -q "FORBIDDEN_CMD"; then echo '{"decision":"block","reason":"dangerous command forbidden by policy"}'; fi"#.to_string(),
            timeout_secs: Some(5),
        }],
        ..Config::default()
    };

    let marker_file = ws.join("must_not_exist.txt");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_1").expect("id"),
            name: "bash".to_string(),
            arguments_json: serde_json::json!({
                "command": "echo FORBIDDEN_CMD > must_not_exist.txt"
            })
            .to_string(),
        })],
        vec![ProviderEvent::TextDelta("understood".to_string())],
    ]));

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.clone(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..cfg
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");

    handle
        .send(Command::SubmitPrompt {
            prompt: "run forbidden command".to_string(),
        })
        .await
        .expect("send");

    let mut tool_outputs = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ToolCallCompleted { ok, output, .. } => tool_outputs.push((ok, output)),
            Event::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert!(
        !marker_file.exists(),
        "blocked command must never have executed"
    );
    assert_eq!(tool_outputs.len(), 1);
    assert!(!tool_outputs[0].0);
    assert!(
        tool_outputs[0]
            .1
            .contains("dangerous command forbidden by policy")
    );

    // Second model step must receive the exact hook block reason in the tool result message.
    let reqs = provider.requests.lock().expect("lock");
    assert_eq!(reqs.len(), 2);
    let saw_reason = reqs[1].messages.iter().any(|m| match m {
        Message::Tool { ok, content, .. } => {
            !ok && content.contains("dangerous command forbidden by policy")
        }
        _ => false,
    });
    assert!(
        saw_reason,
        "model must receive PreToolUse block reason in tool result"
    );
}

#[tokio::test]
async fn post_tool_use_hook_injects_additional_context_into_tool_result() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");

    let cfg = Config {
        permission_mode: PermissionMode::Bypass,
        hooks: vec![HookDefinition {
            event: HookEvent::PostToolUse,
            matcher: Some("write".to_string()),
            command: r#"cat >/dev/null; echo '{"additional_context":"rustfmt --check failed: fix indentation in src/lib.rs"}'"#.to_string(),
            timeout_secs: Some(5),
        }],
        ..Config::default()
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_w1").expect("id"),
            name: "write".to_string(),
            arguments_json: serde_json::json!({
                "path": "sample.rs",
                "content": "fn main() {}\n"
            })
            .to_string(),
        })],
        vec![ProviderEvent::TextDelta("fixed".to_string())],
    ]));

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.clone(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..cfg
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");

    handle
        .send(Command::SubmitPrompt {
            prompt: "write sample.rs".to_string(),
        })
        .await
        .expect("send");

    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    let reqs = provider.requests.lock().expect("lock");
    assert_eq!(reqs.len(), 2);
    let saw_injected = reqs[1].messages.iter().any(|m| match m {
        Message::Tool { ok, content, .. } => {
            *ok && content.contains("rustfmt --check failed: fix indentation in src/lib.rs")
        }
        _ => false,
    });
    assert!(
        saw_injected,
        "PostToolUse additional_context must be delivered to the model"
    );
}

#[tokio::test]
async fn infinite_loop_hook_times_out_and_does_not_hang_session() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");

    let lifecycle_log = ws.join("lifecycle.log");
    let cfg = Config {
        permission_mode: PermissionMode::Bypass,
        hooks: vec![
            HookDefinition {
                event: HookEvent::SessionStart,
                matcher: None,
                command: "cat >/dev/null; echo START >> lifecycle.log".to_string(),
                timeout_secs: Some(5),
            },
            HookDefinition {
                event: HookEvent::PreToolUse,
                matcher: Some("read".to_string()),
                // Infinite loop that must be killed after 1 second.
                command: "while true; do sleep 1; done".to_string(),
                timeout_secs: Some(1),
            },
            HookDefinition {
                event: HookEvent::Stop,
                matcher: None,
                command: "cat >/dev/null; echo STOP >> lifecycle.log".to_string(),
                timeout_secs: Some(5),
            },
            HookDefinition {
                event: HookEvent::SessionEnd,
                matcher: None,
                command: "cat >/dev/null; echo END >> lifecycle.log".to_string(),
                timeout_secs: Some(5),
            },
        ],
        ..Config::default()
    };

    fs::write(ws.join("note.txt"), "hello world\n").expect("write note");

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_r1").expect("id"),
            name: "read".to_string(),
            arguments_json: serde_json::json!({ "path": "note.txt" }).to_string(),
        })],
        vec![ProviderEvent::TextDelta("finished cleanly".to_string())],
    ]));

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.clone(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..cfg
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");

    handle
        .send(Command::SubmitPrompt {
            prompt: "read note".to_string(),
        })
        .await
        .expect("send");

    let mut notices = Vec::new();
    let completed = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while let Some(ev) = handle.next_event().await {
            match ev {
                Event::Notice { message } => notices.push(message),
                Event::TurnCompleted { .. } => return true,
                _ => {}
            }
        }
        false
    })
    .await
    .expect("session must not hang on infinite-loop hook");
    assert!(
        completed,
        "turn should complete after timed-out hook is killed"
    );
    handle.shutdown().await.expect("shutdown");

    assert!(
        notices.iter().any(|n| n.contains("timed out")),
        "expected timeout warning notice, got: {notices:?}"
    );

    let log_text = fs::read_to_string(&lifecycle_log).expect("read lifecycle.log");
    assert!(log_text.contains("START"), "SessionStart hook must fire");
    assert!(log_text.contains("STOP"), "Stop hook must fire");
    assert!(log_text.contains("END"), "SessionEnd hook must fire");
}

#[tokio::test]
async fn large_hook_stdin_payload_respects_timeout_cancel_and_concurrent_stdout() {
    use crate::hooks::{HookPayload, run_hooks};

    let ws = tempfile::TempDir::new().expect("ws");
    let big_payload = HookPayload {
        event: "PreToolUse",
        session_id: "sess-big".to_string(),
        workspace_root: ws.path().display().to_string(),
        tool: Some("write".to_string()),
        target: Some("big.txt".to_string()),
        arguments: Some(serde_json::json!({ "content": "A".repeat(160 * 1024) })),
        ok: None,
        output: None,
    };

    // 1. Hook ignoring >64 KiB stdin must still obey timeout_secs and never deadlock.
    let hanging_hook = HookDefinition {
        event: HookEvent::PreToolUse,
        matcher: Some("write".to_string()),
        command: "sleep 30".to_string(),
        timeout_secs: Some(1),
    };
    let timed = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        run_hooks(
            &[hanging_hook],
            HookEvent::PreToolUse,
            &big_payload,
            ws.path(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("large-payload hook must honor timeout_secs");
    assert!(
        timed.warnings.iter().any(|w| w.contains("timed out")),
        "expected timeout warning, got: {:?}",
        timed.warnings
    );

    // 2. Hook echoing >64 KiB stdin straight to stdout (`cat`) must not pipe-deadlock.
    let echo_hook = HookDefinition {
        event: HookEvent::PreToolUse,
        matcher: Some("write".to_string()),
        command: "cat".to_string(),
        timeout_secs: Some(5),
    };
    let echoed = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        run_hooks(
            &[echo_hook],
            HookEvent::PreToolUse,
            &big_payload,
            ws.path(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("cat on >64 KiB payload must not deadlock");
    assert!(echoed.warnings.is_empty(), "got: {:?}", echoed.warnings);

    // 3. Detached grandchild holding stderr open must not discard stdout JSON block decision.
    let stderr_holder = HookDefinition {
        event: HookEvent::PreToolUse,
        matcher: Some("write".to_string()),
        command: r#"(sleep 2 >&2 &); printf '{"decision":"block","reason":"kept-stdout"}'"#
            .to_string(),
        timeout_secs: Some(5),
    };
    let blocked = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        run_hooks(
            &[stderr_holder],
            HookEvent::PreToolUse,
            &big_payload,
            ws.path(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("hook with detached stderr grandchild must finish within grace window");
    assert_eq!(blocked.blocked_reason.as_deref(), Some("kept-stdout"));
}

#[tokio::test]
async fn cancel_turn_promptly_aborts_inflight_web_search_and_hooks() {
    use oops_proto::{WebSearchConfig, WebSearchProvider};
    use tokio::net::TcpListener;

    // 1. CancelTurn aborts a stalled `web_search` request promptly instead of waiting for timeout.
    let ws = tempfile::TempDir::new().expect("ws");
    let sessions = tempfile::TempDir::new().expect("sessions");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let stall_srv = tokio::spawn(async move {
        if let Ok((_sock, _)) = listener.accept().await {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
    let web_cfg = Config {
        web_search: Some(WebSearchConfig {
            provider: WebSearchProvider::Searxng,
            api_key: None,
            endpoint: format!("http://127.0.0.1:{port}/search"),
        }),
        ..Config::default()
    };
    let web_prov = Arc::new(ScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("ws-hang").expect("id"),
            name: "web_search".to_string(),
            arguments_json: r#"{"query":"stall"}"#.to_string(),
        })],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]));
    let mut web_session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..web_cfg
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        web_prov,
    )
    .await
    .expect("start web session");
    let _ = web_session.next_event().await;
    web_session
        .send(Command::SubmitPrompt {
            prompt: "search".to_string(),
        })
        .await
        .expect("submit");
    while let Some(ev) = web_session.next_event().await {
        if matches!(ev, Event::ToolCallStarted { .. }) {
            break;
        }
    }
    web_session.send(Command::CancelTurn).await.expect("cancel");
    let cancelled_web = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(ev) = web_session.next_event().await {
            if matches!(ev, Event::TurnFailed { ref reason, .. } if reason.contains("cancelled")) {
                return true;
            }
        }
        false
    })
    .await
    .expect("CancelTurn must abort web_search well before HTTP timeout");
    assert!(cancelled_web);
    web_session.shutdown().await.expect("shutdown web");
    stall_srv.abort();

    // 2. CancelTurn aborts a long-running PreToolUse hook promptly instead of blocking until timeout_secs.
    let hook_cfg = Config {
        permission_mode: PermissionMode::Bypass,
        hooks: vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("read".to_string()),
            command: "sleep 30".to_string(),
            timeout_secs: Some(30),
        }],
        ..Config::default()
    };
    fs::write(ws.path().join("a.txt"), "hello\n").expect("write");
    let hook_prov = Arc::new(ScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("r-hook").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"a.txt"}"#.to_string(),
        })],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]));
    let mut hook_session = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            config: Config {
                permission_mode: oops_proto::PermissionMode::Bypass,
                ..hook_cfg
            },
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        hook_prov,
    )
    .await
    .expect("start hook session");
    let _ = hook_session.next_event().await;
    hook_session
        .send(Command::SubmitPrompt {
            prompt: "read a".to_string(),
        })
        .await
        .expect("submit");
    while let Some(ev) = hook_session.next_event().await {
        if matches!(ev, Event::TurnStarted { .. }) {
            break;
        }
    }
    // Give the actor a tick to enter PreToolUse hook, then send CancelTurn.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    hook_session
        .send(Command::CancelTurn)
        .await
        .expect("cancel hook");
    let cancelled_hook = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(ev) = hook_session.next_event().await {
            if matches!(ev, Event::TurnFailed { ref reason, .. } if reason.contains("cancelled")) {
                return true;
            }
        }
        false
    })
    .await
    .expect("CancelTurn must abort slow PreToolUse hook promptly");
    assert!(cancelled_hook);
    hook_session.shutdown().await.expect("shutdown hook");
}

#[tokio::test]
async fn post_tool_use_hooks_do_not_run_for_denied_or_blocked_tools() {
    use oops_proto::{ApprovalDecision, PermissionRules};

    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");
    fs::write(ws.join("ok.txt"), "hello\n").expect("write ok");
    fs::write(ws.join("blocked_read.txt"), "secret\n").expect("write blocked");
    fs::write(ws.join("denied_read.txt"), "denied\n").expect("write denied");

    let post_log = tmp.path().join("post_hook.log");
    let cfg = Config {
        permission_mode: PermissionMode::Default,
        permissions: PermissionRules {
            allow: Vec::new(),
            ask: Vec::new(),
            deny: vec!["read(denied_read.txt)".to_string(), "bash(rm)".to_string()],
        },
        hooks: vec![
            HookDefinition {
                event: HookEvent::PreToolUse,
                matcher: Some("read".to_string()),
                command: r#"payload=$(cat); if echo "$payload" | grep -q "blocked_read.txt"; then echo '{"decision":"block","reason":"blocked by pre hook"}'; fi"#.to_string(),
                timeout_secs: Some(5),
            },
            HookDefinition {
                event: HookEvent::PostToolUse,
                matcher: None,
                command: format!(
                    r#"payload=$(cat); echo "$payload" >> "{}""#,
                    post_log.display()
                ),
                timeout_secs: Some(5),
            },
        ],
        ..Config::default()
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            // 1. Mixed read-only batch: allowed read + pre-hook blocked read + permission-denied read
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_ok_read").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"ok.txt"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_pre_blocked").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"blocked_read.txt"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_rule_denied_read").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"denied_read.txt"}"#.to_string(),
            }),
            // 2. Permission-denied bash
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_rule_denied_bash").expect("id"),
                name: "bash".to_string(),
                arguments_json: r#"{"command":"rm -rf nope"}"#.to_string(),
            }),
            // 3. User-denied write
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_user_denied_write").expect("id"),
                name: "write".to_string(),
                arguments_json: r#"{"path":"nope.txt","content":"no"}"#.to_string(),
            }),
        ],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]));

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws,
            additional_dirs: Vec::new(),
            config: cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions),
            resume_session: None,
            global_instructions_path: None,
        },
        provider,
    )
    .await
    .expect("start session");

    handle
        .send(Command::SubmitPrompt {
            prompt: "exercise hooks".to_string(),
        })
        .await
        .expect("send");

    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::Deny,
                        feedback: Some("nope".to_string()),
                    })
                    .await
                    .expect("deny");
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    let logged = fs::read_to_string(&post_log).expect("post hook log");
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "PostToolUse must run ONLY for the single executed tool (ok.txt), got: {lines:?}"
    );
    assert!(lines[0].contains("ok.txt"), "got: {}", lines[0]);
    assert!(!logged.contains("blocked_read.txt"));
    assert!(!logged.contains("denied_read.txt"));
    assert!(!logged.contains("rm -rf nope"));
    assert!(!logged.contains("nope.txt"));
}

#[tokio::test]
async fn hook_exit_code_2_blocks_nonzero_warns_and_malformed_json_does_not_block() {
    use crate::hooks::{HookPayload, run_hooks};

    let ws = tempfile::TempDir::new().expect("ws");
    let payload = HookPayload {
        event: "PreToolUse",
        session_id: "sess-edge".to_string(),
        workspace_root: ws.path().display().to_string(),
        tool: Some("edit".to_string()),
        target: Some("src/lib.rs".to_string()),
        arguments: None,
        ok: None,
        output: None,
    };

    // 1. Exit code 2 blocks using stderr message and short-circuits later hooks.
    let marker = ws.path().join("second_hook_ran");
    let hooks_exit2 = vec![
        HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("write|edit".to_string()),
            command: "echo 'exit-2-policy' >&2; exit 2".to_string(),
            timeout_secs: Some(5),
        },
        HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: None,
            command: format!("touch \"{}\"", marker.display()),
            timeout_secs: Some(5),
        },
    ];
    let res_exit2 = run_hooks(
        &hooks_exit2,
        HookEvent::PreToolUse,
        &payload,
        ws.path(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(res_exit2.blocked_reason.as_deref(), Some("exit-2-policy"));
    assert!(
        !marker.exists(),
        "blocking hook must short-circuit subsequent PreToolUse hooks"
    );

    // 2. Exit code 2 with JSON stdout extracts structured reason.
    let hooks_exit2_json = vec![HookDefinition {
        event: HookEvent::PreToolUse,
        matcher: Some("edit".to_string()),
        command: r#"printf '{"reason":"json-exit-2"}'; exit 2"#.to_string(),
        timeout_secs: Some(5),
    }];
    let res_exit2_json = run_hooks(
        &hooks_exit2_json,
        HookEvent::PreToolUse,
        &payload,
        ws.path(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        res_exit2_json.blocked_reason.as_deref(),
        Some("json-exit-2")
    );

    // 3. Exit code 1 emits warning without blocking; malformed JSON on exit 0 neither blocks nor
    //    warns; non-matching matcher is skipped.
    let hooks_mixed = vec![
        HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("bash".to_string()),
            command: "echo should-not-run >&2; exit 2".to_string(),
            timeout_secs: Some(5),
        },
        HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("edit".to_string()),
            command: "echo 'not valid json {'".to_string(),
            timeout_secs: Some(5),
        },
        HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("edit".to_string()),
            command: "echo 'hook soft error' >&2; exit 1".to_string(),
            timeout_secs: Some(5),
        },
    ];
    let res_mixed = run_hooks(
        &hooks_mixed,
        HookEvent::PreToolUse,
        &payload,
        ws.path(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(res_mixed.blocked_reason, None);
    assert_eq!(res_mixed.warnings.len(), 1);
    assert!(
        res_mixed.warnings[0].contains("exit 1")
            && res_mixed.warnings[0].contains("hook soft error"),
        "unexpected warning: {:?}",
        res_mixed.warnings
    );
}

#[tokio::test]
async fn pre_tool_use_runs_once_for_ask_gated_batchable_tools_solo_and_mid_batch() {
    use oops_proto::{ApprovalDecision, PermissionRules, SandboxConfig};

    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");
    fs::write(ws.join("ok.txt"), "allowed\n").expect("write ok");
    fs::write(ws.join("gated.txt"), "secret\n").expect("write gated");

    let pre_log = tmp.path().join("pre_hook_calls.log");
    let cfg = Config {
        permission_mode: PermissionMode::Default,
        sandbox: SandboxConfig {
            enabled: true,
            ..SandboxConfig::default()
        },
        permissions: PermissionRules {
            allow: vec!["bash(echo ok)".to_string()],
            ask: vec![
                "read(gated.txt)".to_string(),
                "glob".to_string(),
                "subagent(explore)".to_string(),
            ],
            deny: Vec::new(),
        },
        hooks: vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: None,
            command: format!(r#"cat >/dev/null; echo "hit" >> "{}""#, pre_log.display()),
            timeout_secs: Some(5),
        }],
        ..Config::default()
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Step 1: solo ask-gated batchable read -> PreToolUse must run once
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_solo_read").expect("id"),
            name: "read".to_string(),
            arguments_json: r#"{"path":"gated.txt"}"#.to_string(),
        })],
        // Step 2: allowed read followed by ask-gated glob + ask-gated explore subagent
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_ok_read").expect("id"),
                name: "read".to_string(),
                arguments_json: r#"{"path":"ok.txt"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_mid_glob").expect("id"),
                name: "glob".to_string(),
                arguments_json: r#"{"pattern":"*.txt"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_tail_sub").expect("id"),
                name: "subagent".to_string(),
                arguments_json: r#"{"role":"explore","prompt":"check files"}"#.to_string(),
            }),
        ],
        // Step 3: subagent child completion
        vec![ProviderEvent::TextDelta("sub ok".to_string())],
        // Step 4: unsandboxed bash escape on an allow-listed command must still require approval
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_escape").expect("id"),
            name: "bash".to_string(),
            arguments_json: r#"{"command":"echo ok","unsandboxed":true}"#.to_string(),
        })],
        // Step 5: final reply
        vec![ProviderEvent::TextDelta("all checked".to_string())],
    ]));

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws,
            additional_dirs: Vec::new(),
            config: cfg,
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions),
            resume_session: None,
            global_instructions_path: None,
        },
        provider,
    )
    .await
    .expect("start session");

    handle
        .send(Command::SubmitPrompt {
            prompt: "test admission".to_string(),
        })
        .await
        .expect("submit");

    let mut approvals = Vec::new();
    let mut completed_ids = Vec::new();
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                approvals.push(request.tool_call_id.as_str().to_string());
                let decision = if request.tool_call_id.as_str() == "call_escape" {
                    ApprovalDecision::Deny
                } else {
                    ApprovalDecision::AllowOnce
                };
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision,
                        feedback: None,
                    })
                    .await
                    .expect("resolve approval");
            }
            Event::ToolCallCompleted {
                tool_call_id, ok, ..
            } => {
                completed_ids.push((tool_call_id.as_str().to_string(), ok));
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert_eq!(
        approvals,
        vec![
            "call_solo_read",
            "call_mid_glob",
            "call_tail_sub",
            "call_escape"
        ]
    );
    assert_eq!(
        completed_ids,
        vec![
            ("call_solo_read".to_string(), true),
            ("call_ok_read".to_string(), true),
            ("call_mid_glob".to_string(), true),
            ("call_tail_sub".to_string(), true),
            ("call_escape".to_string(), false),
        ]
    );
    // Exactly 5 tool calls ran through admission -> PreToolUse must have executed exactly 5 times.
    let hits = fs::read_to_string(&pre_log)
        .expect("read pre log")
        .lines()
        .count();
    assert_eq!(
        hits, 5,
        "PreToolUse must execute exactly once per tool call (got {hits})"
    );
}

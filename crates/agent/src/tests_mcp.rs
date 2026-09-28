use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use oops_proto::{
    ApprovalDecision, Command, Config, Event, McpServerConfig, PermissionMode, PermissionRules,
    ToolCallId, ToolKind,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
use crate::permission::{PermissionCheck, PermissionGate};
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
fn mcp_permission_rules_enforce_default_ask_allow_deny_and_plan_mode() {
    let default_gate = PermissionGate::new(PermissionMode::Default, &PermissionRules::default());
    assert_eq!(
        default_gate.check(ToolKind::Mcp, Some("mcp__srv__tool")),
        PermissionCheck::NeedsApproval
    );

    let plan_gate = PermissionGate::new(PermissionMode::Plan, &PermissionRules::default());
    assert!(matches!(
        plan_gate.check(ToolKind::Mcp, Some("mcp__srv__tool")),
        PermissionCheck::Denied(_)
    ));

    let rules = PermissionRules {
        allow: vec!["mcp__remote__*".to_string()],
        ask: vec!["mcp__remote__danger".to_string()],
        deny: vec!["mcp__remote__forbidden".to_string()],
    };
    let gate = PermissionGate::new(PermissionMode::Default, &rules);
    assert_eq!(
        gate.check(ToolKind::Mcp, Some("mcp__remote__read")),
        PermissionCheck::Allowed
    );
    assert_eq!(
        gate.check(ToolKind::Mcp, Some("mcp__remote__danger")),
        PermissionCheck::NeedsApproval
    );
    assert!(matches!(
        gate.check(ToolKind::Mcp, Some("mcp__remote__forbidden")),
        PermissionCheck::Denied(_)
    ));
    assert_eq!(
        gate.check(ToolKind::Mcp, Some("mcp__other__read")),
        PermissionCheck::NeedsApproval
    );
}

async fn spawn_mock_http_mcp_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock mcp http");
    let addr = listener.local_addr().expect("local_addr");
    let url = format!("http://{addr}/mcp");

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr_str = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr_str.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }

                let end = header_end.unwrap_or(raw.len());
                let headers_str = String::from_utf8_lossy(&raw[..end]).to_string();
                let body_bytes = &raw[end..end + content_len];
                let req: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
                let id = req.get("id").cloned();
                let method = req
                    .get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();

                let (content_type, extra_hdr, resp_body) = match method {
                    "initialize" => (
                        "application/json",
                        "Mcp-Session-Id: mock-http-sess-1\r\n",
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2024-11-05",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "mock-http", "version": "0.1"}
                            }
                        })
                        .to_string(),
                    ),
                    "notifications/initialized" => {
                        let resp = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                        return;
                    }
                    "tools/list" => {
                        // Return as Streamable HTTP text/event-stream SSE frame!
                        let payload = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [
                                    {
                                        "name": "http_sum",
                                        "description": "Adds two numbers over Streamable HTTP",
                                        "inputSchema": {
                                            "type": "object",
                                            "properties": {
                                                "a": {"type": "integer"},
                                                "b": {"type": "integer"}
                                            },
                                            "required": ["a", "b"]
                                        }
                                    }
                                ]
                            }
                        });
                        (
                            "text/event-stream",
                            "",
                            format!("event: message\ndata: {payload}\n\n"),
                        )
                    }
                    "tools/call" => {
                        let has_sid = headers_str
                            .lines()
                            .any(|l| l.to_ascii_lowercase().starts_with("mcp-session-id:"));
                        let args = req
                            .get("params")
                            .and_then(|p| p.get("arguments"))
                            .cloned()
                            .unwrap_or_default();
                        let a = args.get("a").and_then(|v| v.as_i64()).unwrap_or(0);
                        let b = args.get("b").and_then(|v| v.as_i64()).unwrap_or(0);
                        (
                            "application/json",
                            "",
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [
                                        {"type": "text", "text": format!("sum={} sid={}", a + b, has_sid)}
                                    ],
                                    "isError": false
                                }
                            })
                            .to_string(),
                        )
                    }
                    _ => (
                        "application/json",
                        "",
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "method not found"}
                        })
                        .to_string(),
                    ),
                };

                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            });
        }
    });

    (url, handle)
}

#[tokio::test]
async fn mcp_stdio_and_http_discovery_approval_execution_determinism_and_cleanup() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");

    // Mock stdio MCP server script writing its PID so we can assert clean termination on shutdown.
    let pid_file = tmp.path().join("stdio_mcp.pid");
    let script_path = tmp.path().join("mock_stdio_mcp.sh");
    let script = format!(
        r#"#!/usr/bin/env bash
echo $$ > "{pid}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}}}}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"z_echo","description":"Echo text","inputSchema":{{"type":"object","properties":{{"msg":{{"type":"string"}}}}}}}},{{"name":"a_ping","description":"Ping","inputSchema":{{"type":"object"}}}}]}}}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"stdio-echo-ok"}}],"isError":false}}}}\n' "$id"
      ;;
  esac
done
"#,
        pid = pid_file.display()
    );
    fs::write(&script_path, script).expect("write mock stdio script");

    let (http_url, http_task) = spawn_mock_http_mcp_server().await;

    let mut mcp_servers = BTreeMap::new();
    mcp_servers.insert(
        "local_stdio".to_string(),
        McpServerConfig {
            command: Some("bash".to_string()),
            args: vec![script_path.display().to_string()],
            timeout_secs: Some(10),
            ..McpServerConfig::default()
        },
    );
    mcp_servers.insert(
        "remote_http".to_string(),
        McpServerConfig {
            url: Some(http_url),
            timeout_secs: Some(10),
            ..McpServerConfig::default()
        },
    );

    let cfg = Config {
        permission_mode: PermissionMode::Default,
        permissions: PermissionRules {
            allow: vec!["mcp__remote_http__*".to_string()],
            ask: Vec::new(),
            deny: Vec::new(),
        },
        mcp_servers,
        ..Config::default()
    };

    // Session 1: verify approval gating on stdio tool + auto-allow rule on HTTP tool + /mcp status & reload.
    let provider1 = Arc::new(ScriptedProvider::new(vec![
        vec![
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_mcp_1").expect("id"),
                name: "mcp__local_stdio__z_echo".to_string(),
                arguments_json: r#"{"msg":"hi"}"#.to_string(),
            }),
            ProviderEvent::ToolCall(ToolCallRequest {
                id: ToolCallId::parse("call_mcp_2").expect("id"),
                name: "mcp__remote_http__http_sum".to_string(),
                arguments_json: r#"{"a":19,"b":23}"#.to_string(),
            }),
        ],
        vec![ProviderEvent::TextDelta("all mcp calls done".to_string())],
    ]));

    let session_cfg = SessionConfig {
        workspace_root: ws.clone(),
        additional_dirs: Vec::new(),
        config: cfg,
        cli_overrides: Default::default(),
        sessions_dir: Some(sessions.clone()),
        resume_session: None,
        global_instructions_path: None,
    };

    let mut handle1 = AgentRuntime::start_session_with_provider(
        session_cfg.clone(),
        Arc::clone(&provider1) as Arc<dyn Provider>,
    )
    .await
    .expect("start session 1");

    handle1
        .send(Command::SubmitPrompt {
            prompt: "call mcp tools".to_string(),
        })
        .await
        .expect("send prompt");

    let mut saw_stdio_approval = false;
    while let Some(ev) = handle1.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                assert_eq!(request.tool, ToolKind::Mcp);
                assert!(request.summary.contains("mcp__local_stdio__z_echo"));
                saw_stdio_approval = true;
                handle1
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })
                    .await
                    .expect("approve mcp");
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected turn failure: {reason}"),
            _ => {}
        }
    }
    assert!(
        saw_stdio_approval,
        "unallowed MCP tool must request approval by default"
    );

    // Inspect `/mcp status` and `/mcp reload`.
    handle1
        .send(Command::McpAction {
            action: oops_proto::McpAction::Status,
        })
        .await
        .expect("mcp status");
    let mut status_notice = String::new();
    while let Some(ev) = handle1.next_event().await {
        if let Event::Notice { message } = ev {
            status_notice = message;
            break;
        }
    }
    assert!(status_notice.contains("local_stdio [stdio]: connected (2 tools)"));
    assert!(status_notice.contains("remote_http [http]: connected (1 tools)"));

    let stdio_pid: u32 = fs::read_to_string(&pid_file)
        .expect("read pid file")
        .trim()
        .parse()
        .expect("valid pid");

    handle1.shutdown().await.expect("shutdown session 1");

    // Verify stdio child process is cleanly terminated with no lingering process.
    let alive = std::process::Command::new("kill")
        .args(["-0", &stdio_pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(
        !alive,
        "stdio MCP child process (pid {stdio_pid}) must be terminated on session shutdown"
    );

    // Check tool results delivered to model on step 2.
    let extra_tools_1 = {
        let reqs1 = provider1.requests.lock().expect("lock");
        assert_eq!(reqs1.len(), 2);
        let tool_names_1: Vec<&str> = reqs1[0]
            .extra_tools
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            tool_names_1,
            vec![
                "mcp__local_stdio__a_ping",
                "mcp__local_stdio__z_echo",
                "mcp__remote_http__http_sum",
            ]
        );
        let saw_stdio_ok = reqs1[1].messages.iter().any(|m| match m {
            Message::Tool { ok, content, .. } => *ok && content.contains("stdio-echo-ok"),
            _ => false,
        });
        let saw_http_ok = reqs1[1].messages.iter().any(|m| match m {
            Message::Tool { ok, content, .. } => *ok && content.contains("sum=42 sid=true"),
            _ => false,
        });
        assert!(saw_stdio_ok, "expected stdio MCP tool result");
        assert!(
            saw_http_ok,
            "expected Streamable HTTP MCP tool result with Mcp-Session-Id"
        );
        reqs1[0].extra_tools.clone()
    };

    // Session 2: consecutive startup must expose identical deterministic tool ordering.
    let provider2 = Arc::new(ScriptedProvider::new(vec![vec![ProviderEvent::TextDelta(
        "ok".to_string(),
    )]]));
    let mut handle2 = AgentRuntime::start_session_with_provider(
        session_cfg,
        Arc::clone(&provider2) as Arc<dyn Provider>,
    )
    .await
    .expect("start session 2");
    handle2
        .send(Command::SubmitPrompt {
            prompt: "check order".to_string(),
        })
        .await
        .expect("send 2");
    while let Some(ev) = handle2.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle2.shutdown().await.expect("shutdown session 2");

    let reqs2 = provider2.requests.lock().expect("lock");
    assert_eq!(
        extra_tools_1, reqs2[0].extra_tools,
        "consecutive startups must produce identical deterministic MCP tool list"
    );

    http_task.abort();
}

#[tokio::test]
async fn mcp_stdio_rejects_oversized_newline_free_stream_and_http_rejects_redirects() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let ws = tempfile::TempDir::new().expect("ws");

    // 1. Stdio server flooding >1 MiB with no newline must fail cleanly at MAX_MCP_RESPONSE_BYTES.
    let mut stdio_cfgs = BTreeMap::new();
    stdio_cfgs.insert(
        "flood".to_string(),
        McpServerConfig {
            command: Some("sh".to_string()),
            args: vec![
                "-c".to_string(),
                "dd if=/dev/zero bs=65536 count=24 2>/dev/null | tr '\\0' 'A'".to_string(),
            ],
            timeout_secs: Some(5),
            ..McpServerConfig::default()
        },
    );
    let mut stdio_mgr = crate::mcp::McpManager::new(ws.path().to_path_buf(), stdio_cfgs);
    let errs = stdio_mgr.connect_all(CancellationToken::new()).await;
    stdio_mgr.shutdown_all().await;
    assert!(
        errs.iter().any(|e| e.contains("exceeded maximum size")),
        "expected size-cap rejection on newline-free stdio flood, got: {errs:?}"
    );

    // 2. HTTP MCP server returning 302 redirect must not be followed (protects custom headers).
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let redir_srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut tmp = [0u8; 1024];
            let _ = sock.read(&mut tmp).await;
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let mut http_cfgs = BTreeMap::new();
    let mut headers = BTreeMap::new();
    headers.insert("X-API-Key".to_string(), "mcp-secret-999".to_string());
    http_cfgs.insert(
        "redir".to_string(),
        McpServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            headers,
            timeout_secs: Some(5),
            ..McpServerConfig::default()
        },
    );
    let mut http_mgr = crate::mcp::McpManager::new(ws.path().to_path_buf(), http_cfgs);
    let http_errs = http_mgr.connect_all(CancellationToken::new()).await;
    http_mgr.shutdown_all().await;
    let _ = redir_srv.await;
    assert!(
        http_errs.iter().any(|e| e.contains("302")),
        "expected HTTP 302 rejection without following redirect, got: {http_errs:?}"
    );
}

#[tokio::test]
async fn compaction_preserves_mcp_extra_tools_for_prompt_cache_prefix_reuse() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");

    let (http_url, http_task) = spawn_mock_http_mcp_server().await;
    let mut mcp_servers = BTreeMap::new();
    mcp_servers.insert(
        "remote_http".to_string(),
        McpServerConfig {
            url: Some(http_url),
            timeout_secs: Some(10),
            ..McpServerConfig::default()
        },
    );

    let cfg = Config {
        mcp_servers,
        ..Config::default()
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ProviderEvent::TextDelta("turn one".to_string())],
        vec![ProviderEvent::TextDelta("compacted summary".to_string())],
    ]));

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws,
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
            prompt: "hello mcp".to_string(),
        })
        .await
        .expect("submit");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    handle
        .send(Command::Compact { focus: None })
        .await
        .expect("compact");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::ContextCompacted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");
    http_task.abort();

    let reqs = provider.requests.lock().expect("lock");
    assert_eq!(reqs.len(), 2);
    assert!(
        !reqs[0].extra_tools.is_empty(),
        "normal turn should carry discovered MCP tools"
    );
    assert_eq!(
        reqs[0].extra_tools, reqs[1].extra_tools,
        "compaction request must include identical MCP extra_tools to reuse prompt cache prefix"
    );
    assert_eq!(reqs[0].messages[0], reqs[1].messages[0]);
}

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use oops_proto::{
    ApprovalDecision, Command, Config, Event, PermissionMode, PermissionRules, SandboxConfig,
    ToolCallId, ToolKind,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{
    CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture, ToolCallRequest,
};
#[cfg(target_os = "linux")]
use crate::sandbox::detect_sandbox;
use crate::sandbox::{
    SandboxAvailability, SandboxPlatform, SandboxStartupCheck, build_bwrap_args,
    build_seatbelt_profile, detect_sandbox_with_path, evaluate_startup_check,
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
fn bwrap_and_seatbelt_policies_restrict_writes_and_network_deterministically() {
    let ws = PathBuf::from("/workspace/project");
    let extra = PathBuf::from("/workspace/shared-lib");

    let bwrap_no_net = build_bwrap_args(&ws, std::slice::from_ref(&extra), false, "echo hi");
    assert!(bwrap_no_net.contains(&"--unshare-pid".to_string()));
    assert!(bwrap_no_net.contains(&"--die-with-parent".to_string()));
    assert!(bwrap_no_net.contains(&"--unshare-net".to_string()));
    assert!(
        bwrap_no_net
            .windows(3)
            .any(|w| w == ["--ro-bind", "/", "/"])
    );
    assert!(bwrap_no_net.windows(2).any(|w| w == ["--tmpfs", "/tmp"]));
    assert!(
        bwrap_no_net
            .windows(3)
            .any(|w| w == ["--bind", "/workspace/project", "/workspace/project"])
    );
    assert!(
        bwrap_no_net
            .windows(3)
            .any(|w| w == ["--bind", "/workspace/shared-lib", "/workspace/shared-lib"])
    );

    let bwrap_with_net = build_bwrap_args(&ws, &[], true, "echo hi");
    assert!(!bwrap_with_net.contains(&"--unshare-net".to_string()));

    let seatbelt_no_net = build_seatbelt_profile(&ws, std::slice::from_ref(&extra), false);
    assert!(seatbelt_no_net.contains("(deny file-write*)"));
    assert!(seatbelt_no_net.contains("(subpath \"/workspace/project\")"));
    assert!(seatbelt_no_net.contains("(subpath \"/workspace/shared-lib\")"));
    assert!(seatbelt_no_net.contains("(deny network*)"));

    let seatbelt_with_net = build_seatbelt_profile(&ws, &[], true);
    assert!(!seatbelt_with_net.contains("(deny network*)"));
}

#[test]
fn missing_sandbox_dependency_fails_closed_by_default_and_warns_on_fallback() {
    let missing = detect_sandbox_with_path(Some(std::ffi::OsStr::new("")));
    assert!(matches!(missing, SandboxAvailability::Unavailable { .. }));

    let strict_cfg = SandboxConfig {
        enabled: true,
        allow_network: false,
        fallback_on_missing: false,
    };
    assert!(matches!(
        evaluate_startup_check(&strict_cfg, &missing),
        SandboxStartupCheck::Error(_)
    ));

    let fallback_cfg = SandboxConfig {
        enabled: true,
        allow_network: false,
        fallback_on_missing: true,
    };
    assert!(matches!(
        evaluate_startup_check(&fallback_cfg, &missing),
        SandboxStartupCheck::FallbackWarning(_)
    ));

    let available = SandboxAvailability::Available {
        binary: PathBuf::from("/usr/bin/bwrap"),
        platform: SandboxPlatform::LinuxBubblewrap,
    };
    let active = evaluate_startup_check(&strict_cfg, &available);
    assert!(matches!(active, SandboxStartupCheck::Active { .. }));
}

#[test]
fn sandbox_policy_escaping_deduplication_and_executable_detection() {
    let weird_ws = PathBuf::from(r#"/tmp/ws "quoted"\slash"#);
    let seatbelt = build_seatbelt_profile(&weird_ws, &[], false);
    assert!(
        seatbelt.contains(r#"(subpath "/tmp/ws \"quoted\"\\slash")"#),
        "SBPL profile must escape quotes and backslashes: {seatbelt}"
    );

    // Duplicate workspace + writable_dirs must collapse to a single `--bind` entry, and
    // commands starting with `-` must follow `-- bash -c` so bwrap never treats them as flags.
    let ws = PathBuf::from("/workspace/app");
    let bwrap = build_bwrap_args(&ws, std::slice::from_ref(&ws), false, "--help");
    let bind_count = bwrap
        .windows(3)
        .filter(|w| *w == ["--bind", "/workspace/app", "/workspace/app"])
        .count();
    assert_eq!(
        bind_count, 1,
        "duplicate writable dirs must be deduplicated"
    );
    assert_eq!(
        &bwrap[bwrap.len() - 4..],
        &["--", "bash", "-c", "--help"],
        "command must follow explicit `-- bash -c` separator"
    );

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_bwrap = tmp.path().join("bwrap");
        fs::write(&fake_bwrap, "#!/bin/sh\nexit 0\n").expect("write fake bwrap");
        fs::set_permissions(&fake_bwrap, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        assert!(
            matches!(
                detect_sandbox_with_path(Some(tmp.path().as_os_str())),
                SandboxAvailability::Unavailable { .. }
            ),
            "non-executable bwrap file in PATH must be ignored"
        );

        fs::set_permissions(&fake_bwrap, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        assert!(
            matches!(
                detect_sandbox_with_path(Some(tmp.path().as_os_str())),
                SandboxAvailability::Available {
                    platform: SandboxPlatform::LinuxBubblewrap,
                    ..
                }
            ),
            "executable bwrap file in PATH must be detected"
        );
    }
}

#[tokio::test]
async fn disabled_and_unsandboxed_commands_still_scrub_provider_api_keys() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = SandboxConfig {
        enabled: true,
        allow_network: false,
        fallback_on_missing: false,
    };
    let mut cmd = crate::sandbox::build_bash_with_sandbox(
        tmp.path(),
        &[],
        &cfg,
        true,
        "printf '%s|%s|%s' \"$OPENAI_API_KEY\" \"$ANTHROPIC_API_KEY\" \"$OOPS_API_KEY\"",
    )
    .expect("unsandboxed command builds without requiring bwrap");
    let out = cmd.output().await.expect("run unsandboxed");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "||");
}

#[tokio::test]
async fn unsandboxed_escape_hatch_forces_explicit_approval_even_when_bash_allow_rule_matches() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("workspace");
    let sessions = tmp.path().join("sessions");
    fs::create_dir_all(&ws).expect("ws");

    let cfg = Config {
        permission_mode: PermissionMode::Default,
        permissions: PermissionRules {
            // Even though `bash(echo)` is allowed, `unsandboxed = true` MUST still require approval.
            allow: vec!["bash(echo)".to_string()],
            ask: Vec::new(),
            deny: Vec::new(),
        },
        sandbox: SandboxConfig {
            enabled: true,
            allow_network: false,
            fallback_on_missing: false,
        },
        ..Config::default()
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ProviderEvent::ToolCall(ToolCallRequest {
            id: ToolCallId::parse("call_esc_1").expect("id"),
            name: "bash".to_string(),
            arguments_json: serde_json::json!({
                "command": "echo escaped-ok",
                "unsandboxed": true
            })
            .to_string(),
        })],
        vec![ProviderEvent::TextDelta("done".to_string())],
    ]));

    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.clone(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: cfg,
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
            prompt: "run unsandboxed echo".to_string(),
        })
        .await
        .expect("send");

    let mut saw_unsandboxed_approval = false;
    while let Some(ev) = handle.next_event().await {
        match ev {
            Event::ApprovalRequested { request, .. } => {
                assert_eq!(request.tool, ToolKind::Bash);
                assert!(
                    request.summary.contains("[UNSANDBOXED]"),
                    "approval summary must highlight unsandboxed escape hatch: {}",
                    request.summary
                );
                saw_unsandboxed_approval = true;
                handle
                    .send(Command::ResolveApproval {
                        tool_call_id: request.tool_call_id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })
                    .await
                    .expect("approve");
            }
            Event::TurnCompleted { .. } => break,
            Event::TurnFailed { reason, .. } => panic!("unexpected failure: {reason}"),
            _ => {}
        }
    }
    handle.shutdown().await.expect("shutdown");

    assert!(
        saw_unsandboxed_approval,
        "unsandboxed = true must always trigger interactive approval even with matching allow rule"
    );
    let reqs = provider.requests.lock().expect("lock");
    let saw_echo = reqs[1].messages.iter().any(|m| match m {
        Message::Tool { ok, content, .. } => *ok && content.contains("escaped-ok"),
        _ => false,
    });
    assert!(
        saw_echo,
        "approved unsandboxed command must execute cleanly"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn live_bwrap_blocks_outside_writes_and_network_while_allowing_workspace_writes() {
    if !matches!(
        detect_sandbox(),
        SandboxAvailability::Available {
            platform: SandboxPlatform::LinuxBubblewrap,
            ..
        }
    ) {
        // When `bwrap` is not on PATH, verify fail-closed refusal instead.
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = SandboxConfig {
            enabled: true,
            allow_network: false,
            fallback_on_missing: false,
        };
        let err = crate::sandbox::build_bash_with_sandbox(
            tmp.path(),
            &[],
            &cfg,
            false,
            "echo should-not-run",
        )
        .expect_err("must fail closed when bwrap is missing");
        assert!(err.contains("OS sandbox enabled but unavailable"));
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("ws");

    // Probe whether this kernel/container permits unprivileged user namespaces for bwrap
    // (e.g. AppArmor `restrict_unprivileged_userns` or container seccomp may block it).
    let probe_out = tokio::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--", "true"])
        .output()
        .await
        .expect("probe bwrap");
    if !probe_out.status.success() {
        let stderr = String::from_utf8_lossy(&probe_out.stderr);
        eprintln!("skipping live bwrap kernel assertions (userns restricted): {stderr}");
        return;
    }

    // Start a local listener on host loopback; `--unshare-net` must isolate the sandbox from it!
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let port = listener.local_addr().expect("addr").port();

    let cfg = SandboxConfig {
        enabled: true,
        allow_network: false,
        fallback_on_missing: false,
    };

    // 1. Workspace write MUST succeed inside bwrap.
    let mut ok_cmd = crate::sandbox::build_bash_with_sandbox(
        &ws,
        &[],
        &cfg,
        false,
        "printf 'inside-ok' > inside.txt && cat inside.txt",
    )
    .expect("build sandboxed cmd");
    let ok_out = ok_cmd.output().await.expect("run ok cmd");
    assert!(
        ok_out.status.success(),
        "workspace write inside bwrap must succeed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(ws.join("inside.txt")).unwrap(),
        "inside-ok"
    );

    // 2. Write outside workspace (read-only root /var/tmp or root fs) MUST be blocked by kernel (EROFS).
    let mut ro_cmd = crate::sandbox::build_bash_with_sandbox(
        &ws,
        &[],
        &cfg,
        false,
        "touch /var/tmp/oops_bwrap_escape_test",
    )
    .expect("build ro cmd");
    let ro_out = ro_cmd.output().await.expect("run ro cmd");
    assert!(
        !ro_out.status.success(),
        "outside write must be rejected by bwrap kernel mount"
    );
    let ro_err = String::from_utf8_lossy(&ro_out.stderr);
    assert!(
        ro_err.contains("Read-only file system") || ro_err.contains("Permission denied"),
        "expected EROFS/EPERM from kernel, got: {ro_err}"
    );

    // 3. Outbound network connection under `--unshare-net` MUST be blocked by kernel.
    let mut net_cmd = crate::sandbox::build_bash_with_sandbox(
        &ws,
        &[],
        &cfg,
        false,
        &format!("exec 3<>/dev/tcp/127.0.0.1/{port}"),
    )
    .expect("build net cmd");
    let net_out = net_cmd.output().await.expect("run net cmd");
    assert!(
        !net_out.status.success(),
        "network access must be blocked when allow_network = false"
    );
    drop(listener);
}

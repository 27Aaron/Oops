use std::fs;

use super::*;
use crate::test_support::TestDir;

fn make_ctx(tag: &str) -> (TestDir, ToolContext) {
    let dir = TestDir::new(tag);
    let ctx = dir.tool_context();
    (dir, ctx)
}

#[tokio::test]
async fn captures_stdout_stderr_and_exit_code() {
    let (_dir, ctx) = make_ctx("io");

    let ok = BashTool::default()
        .execute(r#"{"command":"echo out && echo err >&2"}"#, &ctx)
        .await
        .unwrap();
    assert!(!ok.is_error);
    assert!(ok.content.contains("out"));
    assert!(ok.content.contains("err"));

    let fail = BashTool::default()
        .execute(r#"{"command":"echo bad >&2; exit 7"}"#, &ctx)
        .await
        .unwrap();
    assert!(fail.is_error);
    assert!(fail.content.contains("exit code 7"));
    assert!(fail.content.contains("bad"));
}

#[tokio::test]
async fn truncates_large_utf8_output_head_and_tail() {
    let text = "中".repeat(20_000);
    let truncated = truncate_head_tail(&text, MAX_OUTPUT_BYTES);
    assert!(truncated.contains("omitted"));
    assert!(truncated.starts_with('中'));
    assert!(truncated.ends_with('中'));
}

#[tokio::test]
async fn timeout_moves_running_command_to_background_and_stop_kills_process_group() {
    let (dir, ctx) = make_ctx("timeout-bg");
    let pid_file = dir.join("child.pid");
    let gate_file = dir.join("go");
    let manager = BackgroundProcessManager::default();
    let bash = BashTool::with_background(Vec::new(), manager.clone());
    let cmd = format!(
        "echo before-timeout; sleep 30 & echo $! > {}; while [ ! -f {} ]; do sleep 0.05; done; echo after-handoff; wait",
        pid_file.display(),
        gate_file.display()
    );
    let input = serde_json::json!({ "command": cmd, "timeout_secs": 1 }).to_string();

    let out = bash.execute(&input, &ctx).await.unwrap();
    assert!(
        !out.is_error,
        "expected auto-background success: {}",
        out.content
    );
    assert!(out.content.contains("moved to background as bg-1"));
    assert!(out.content.contains("before-timeout"));

    // 放行命令输出后续内容，验证管道无缝交接不丢输出。
    fs::write(&gate_file, "ok").unwrap();
    let mut saw_later = false;
    for _ in 0..40 {
        let read = manager.read("bg-1").await.unwrap();
        if read.contains("after-handoff") {
            saw_later = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_later,
        "adopted background process should stream subsequent stdout"
    );

    let stop_out = manager.stop("bg-1", &ctx.cancel).await.unwrap().unwrap();
    assert!(stop_out.contains("stopped background process bg-1"));

    if let Ok(pid_str) = fs::read_to_string(&pid_file)
        && let Ok(pid) = pid_str.trim().parse::<u32>()
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "grandchild process {pid} should be killed on stop");
    }
}

#[tokio::test]
async fn timeout_kills_process_group_when_background_limit_reached() {
    let (dir, ctx) = make_ctx("timeout-full");
    let manager = BackgroundProcessManager::default();
    let bash = BashTool::with_background(Vec::new(), manager.clone());

    for _ in 0..8 {
        let started = bash
            .execute(r#"{"command":"sleep 30","background":true}"#, &ctx)
            .await
            .unwrap();
        assert!(
            !started.is_error,
            "unexpected spawn error: {}",
            started.content
        );
    }

    let pid_file = dir.join("child.pid");
    let cmd = format!("sleep 30 & echo $! > {} && wait", pid_file.display());
    let input = serde_json::json!({ "command": cmd, "timeout_secs": 1 }).to_string();

    let out = bash.execute(&input, &ctx).await.unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("timed out"));
    assert!(out.content.contains("background process limit reached"));

    if let Ok(pid_str) = fs::read_to_string(&pid_file)
        && let Ok(pid) = pid_str.trim().parse::<u32>()
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "grandchild process {pid} should be killed when background full"
        );
    }

    bash.shutdown().await;
}

#[tokio::test]
async fn cancels_running_command() {
    let (_dir, ctx) = make_ctx("cancel");
    let trigger = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });

    let err = BashTool::default()
        .execute(r#"{"command":"sleep 30"}"#, &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Cancelled));
}

#[test]
fn identifies_sensitive_env_keys() {
    for key in [
        "OOPS_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "AWS_SECRET_ACCESS_KEY",
        "GITHUB_TOKEN",
        "DB_PASSWORD",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "SSH_PRIVATE_KEY",
        "api_key",
    ] {
        assert!(is_sensitive_env_key(key), "expected sensitive: {key}");
    }
    for key in [
        "PATH",
        "HOME",
        "USER",
        "CARGO_HOME",
        "RUSTFLAGS",
        "TERM",
        "XDG_CONFIG_HOME",
    ] {
        assert!(!is_sensitive_env_key(key), "expected safe: {key}");
    }
}

#[tokio::test]
async fn scrub_sensitive_env_removes_credentials_and_custom_api_key_env_from_child() {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(
        r#"printf "%s|%s|%s|%s|%s|%s|%s" "$OOPS_API_KEY" "$AWS_SECRET_ACCESS_KEY" "$GITHUB_TOKEN" "$DB_PASSWORD" "$MY_CREDENTIALS" "$MAGPIE_KEY" "$OOPS_SAFE_VAR""#,
    );
    cmd.env("OOPS_API_KEY", "sk-secret")
        .env("AWS_SECRET_ACCESS_KEY", "aws-secret")
        .env("GITHUB_TOKEN", "ghp-secret")
        .env("DB_PASSWORD", "pw-secret")
        .env("MY_CREDENTIALS", "cred-secret")
        .env("MAGPIE_KEY", "custom-profile-secret")
        .env("OOPS_SAFE_VAR", "visible");

    let extra = vec!["magpie_key".to_owned()];
    scrub_sensitive_env(
        &mut cmd,
        [
            "OOPS_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "DB_PASSWORD",
            "MY_CREDENTIALS",
            "MAGPIE_KEY",
            "OOPS_SAFE_VAR",
        ]
        .into_iter()
        .map(OsString::from),
        &extra,
    );

    let output = cmd.output().await.unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "||||||visible");
}

#[tokio::test]
async fn bash_tool_does_not_leak_parent_sensitive_env() {
    let (_dir, ctx) = make_ctx("env-scrub");
    let out = BashTool::default()
        .execute(r#"{"command":"env | cut -d= -f1"}"#, &ctx)
        .await
        .unwrap();
    assert!(!out.is_error);
    for key in out.content.lines() {
        assert!(
            !is_sensitive_env_key(key),
            "sensitive env leaked into bash child: {key}"
        );
    }
}

#[test]
fn bounded_head_tail_caps_memory_and_preserves_utf8() {
    let mut buf = BoundedHeadTail::new(MAX_OUTPUT_BYTES);
    let chunk = "中".repeat(4096);
    for _ in 0..100 {
        buf.push(chunk.as_bytes());
        assert!(buf.stored_bytes() <= MAX_OUTPUT_BYTES);
    }
    assert!(buf.omitted_bytes > 0);
    let rendered = buf.into_string_with_limit(MAX_OUTPUT_BYTES);
    assert!(rendered.contains("omitted"));
    assert!(rendered.starts_with('中'));
    assert!(rendered.ends_with('中'));
    assert!(!rendered.contains('\u{FFFD}'));
    assert!(rendered.len() <= MAX_OUTPUT_BYTES + 128);
}

#[tokio::test]
async fn streams_large_command_output_without_unbounded_buffering() {
    let (_dir, ctx) = make_ctx("stream-bound");
    let out = BashTool::default()
        .execute(
            r#"{"command":"head -c 524288 /dev/zero | tr '\\0' 'a'"}"#,
            &ctx,
        )
        .await
        .unwrap();
    assert!(!out.is_error);
    assert!(out.content.contains("omitted"));
    assert!(out.content.len() <= MAX_OUTPUT_BYTES + 128);
}

#[tokio::test]
async fn background_child_inheriting_pipes_does_not_hang() {
    let (dir, ctx) = make_ctx("bg-pipe");
    let pid_file = dir.join("bg.pid");
    let cmd = format!("echo ready; sleep 30 & echo $! > {}", pid_file.display());
    let input = serde_json::json!({ "command": cmd, "timeout_secs": 10 }).to_string();

    let started = tokio::time::Instant::now();
    let out = BashTool::default().execute(&input, &ctx).await.unwrap();
    let elapsed = started.elapsed();

    assert!(!out.is_error, "unexpected error: {}", out.content);
    assert!(out.content.contains("ready"));
    assert!(
        elapsed < Duration::from_secs(3),
        "background pipe holder hung for {elapsed:?}"
    );

    if let Ok(pid_str) = fs::read_to_string(&pid_file)
        && let Ok(pid) = pid_str.trim().parse::<u32>()
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "background child {pid} should be cleaned up");
    }
}

#[tokio::test]
async fn cancel_during_exit_drain_grace_returns_cancelled() {
    let (_dir, ctx) = make_ctx("cancel-drain");
    let trigger = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });

    let started = tokio::time::Instant::now();
    let err = BashTool::default()
        .execute(r#"{"command":"sleep 30 &","timeout_secs":10}"#, &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, OopsError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn spills_oversized_stdout_to_workspace_and_skips_small_output() {
    let (dir, ctx) = make_ctx("spill-bash");

    let small = BashTool::default()
        .execute(r#"{"command":"echo tiny"}"#, &ctx)
        .await
        .unwrap();
    assert!(!small.is_error);
    assert!(!dir.join(".oops/outputs").exists());

    let cmd = r#"python3 -c 'print("A"*20000); print("MIDDLE_NEEDLE_42"); print("Z"*20000)' 2>/dev/null || { printf '%0.sA' $(seq 1 20000); printf '\nMIDDLE_NEEDLE_42\n'; printf '%0.sZ' $(seq 1 20000); }"#;
    let input = serde_json::json!({ "command": cmd }).to_string();
    let out = BashTool::default().execute(&input, &ctx).await.unwrap();
    assert!(!out.is_error);
    assert!(out.content.contains("omitted"));
    assert!(!out.content.contains("MIDDLE_NEEDLE_42"));
    assert!(out.content.contains(".oops/outputs/bash-stdout-"));
    assert!(out.content.len() <= MAX_OUTPUT_BYTES + 128);

    let spill_path = out
        .content
        .split_whitespace()
        .find(|tok| tok.starts_with(".oops/outputs/bash-stdout-"))
        .expect("spill path should be reported");
    let read_out = crate::tools::default_tools()
        .get("read")
        .unwrap()
        .execute(&serde_json::json!({ "path": spill_path }).to_string(), &ctx)
        .await
        .unwrap();
    assert!(!read_out.is_error);
    assert!(read_out.content.contains("MIDDLE_NEEDLE_42"));
}

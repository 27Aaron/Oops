use std::fs;

use super::*;
use crate::test_support::TestDir;
use crate::tools::bash::BashTool;

#[tokio::test]
async fn background_job_lifecycle_output_kill_and_idempotent_repeat() {
    let dir = TestDir::new("bg-lifecycle");
    let ctx = dir.tool_context();
    let manager = BackgroundProcessManager::default();
    let bash = BashTool::with_background(Vec::new(), manager.clone());
    let output_tool = BashOutputTool::new(manager.clone());
    let kill_tool = BashKillTool::new(manager.clone());

    let pid_file = dir.join("srv.pid");
    let cmd = format!(
        "echo boot-ready; sleep 30 & echo $! > {}; wait",
        pid_file.display()
    );
    let started = bash
        .execute(
            &serde_json::json!({ "command": cmd, "background": true }).to_string(),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!started.is_error, "unexpected error: {}", started.content);
    assert!(started.content.contains("job-1"));
    assert!(started.content.contains("bash_output"));
    assert!(started.content.contains("bash_kill"));

    let list = output_tool.execute("{}", &ctx).await.unwrap();
    assert!(!list.is_error);
    assert!(list.content.contains("job-1 [running]"));

    // 等待子进程输出就绪，避免脆弱固定长 sleep。
    let mut saw_boot = false;
    for _ in 0..40 {
        let poll = output_tool
            .execute(r#"{"job_id":"job-1"}"#, &ctx)
            .await
            .unwrap();
        if poll.content.contains("boot-ready") {
            saw_boot = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(saw_boot, "expected incremental stdout from job-1");

    // 第二次读取应返回无新增输出（增量窗口已消费）。
    let empty = output_tool
        .execute(r#"{"job_id":"job-1"}"#, &ctx)
        .await
        .unwrap();
    assert!(empty.content.contains("(no new output)"));

    let killed = kill_tool
        .execute(r#"{"job_id":"job-1"}"#, &ctx)
        .await
        .unwrap();
    assert!(!killed.is_error);
    assert!(killed.content.contains("killed background job job-1"));

    // 重复 kill 必须幂等。
    let repeat = kill_tool
        .execute(r#"{"job_id":"job-1"}"#, &ctx)
        .await
        .unwrap();
    assert!(!repeat.is_error);
    assert!(repeat.content.contains("already finished"));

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
        assert!(!alive, "grandchild pid {pid} should be killed");
    }
}

#[tokio::test]
async fn shutdown_all_kills_running_background_jobs_idempotently() {
    let dir = TestDir::new("bg-shutdown");
    let ctx = dir.tool_context();
    let manager = BackgroundProcessManager::default();
    let bash = BashTool::with_background(Vec::new(), manager.clone());

    let pid_file = dir.join("bg.pid");
    let cmd = format!("echo $$ > {}; sleep 30", pid_file.display());
    let started = bash
        .execute(
            &serde_json::json!({ "command": cmd, "background": true }).to_string(),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!started.is_error);

    for _ in 0..40 {
        if pid_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    manager.shutdown_all().await;
    manager.shutdown_all().await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(
        !alive,
        "background pid {pid} must be terminated on shutdown"
    );
}

#[tokio::test]
async fn unknown_or_empty_job_id_returns_tool_error() {
    let dir = TestDir::new("bg-missing");
    let ctx = dir.tool_context();
    let manager = BackgroundProcessManager::default();
    let output_tool = BashOutputTool::new(manager.clone());
    let kill_tool = BashKillTool::new(manager);

    let r = output_tool
        .execute(r#"{"job_id":"job-999"}"#, &ctx)
        .await
        .unwrap();
    assert!(r.is_error);
    assert!(r.content.contains("unknown background job"));

    let s = kill_tool
        .execute(r#"{"job_id":"job-999"}"#, &ctx)
        .await
        .unwrap();
    assert!(s.is_error);
    assert!(s.content.contains("unknown background job"));

    let empty = kill_tool
        .execute(r#"{"job_id":"   "}"#, &ctx)
        .await
        .unwrap();
    assert!(empty.is_error);
    assert!(empty.content.contains("job_id must not be empty"));
}

#[tokio::test]
async fn kill_and_shutdown_reap_detached_grandchild_daemon_after_leader_exits() {
    let dir = TestDir::new("bg-detached-daemon");
    let ctx = dir.tool_context();
    let manager = BackgroundProcessManager::default();
    let bash = BashTool::with_background(Vec::new(), manager.clone());
    let output_tool = BashOutputTool::new(manager.clone());
    let kill_tool = BashKillTool::new(manager.clone());

    let pid1_file = dir.join("daemon1.pid");
    let pid2_file = dir.join("daemon2.pid");
    for (idx, pid_file) in [(1, &pid1_file), (2, &pid2_file)] {
        let cmd = format!(
            "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > {}",
            pid_file.display()
        );
        let out = bash
            .execute(
                &serde_json::json!({ "command": cmd, "background": true }).to_string(),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "job-{idx} failed: {}", out.content);
    }

    // 等待顶层 bash 进程退出到 [exited (0)]，此时两个孙守护进程仍在各自进程组中存活。
    let mut leaders_exited = false;
    for _ in 0..50 {
        let list = output_tool.execute("{}", &ctx).await.unwrap().content;
        if list.contains("job-1 [exited (0)]")
            && list.contains("job-2 [exited (0)]")
            && pid1_file.exists()
            && pid2_file.exists()
        {
            leaders_exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(leaders_exited, "expected top-level bash leaders to exit");

    let pid1: u32 = fs::read_to_string(&pid1_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pid2: u32 = fs::read_to_string(&pid2_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let _ = kill_tool
        .execute(r#"{"job_id":"job-1"}"#, &ctx)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let alive1 = Command::new("kill")
        .args(["-0", &pid1.to_string()])
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(
        !alive1,
        "detached grandchild daemon {pid1} leaked after bash_kill"
    );

    manager.shutdown_all().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let alive2 = Command::new("kill")
        .args(["-0", &pid2.to_string()])
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(
        !alive2,
        "detached grandchild daemon {pid2} leaked after shutdown_all"
    );
}

#[test]
fn unread_ring_preserves_multibyte_utf8_across_chunk_splits_and_overflow() {
    let mut ring = UnreadRing::default();
    let sample = "你好世界".as_bytes(); // 12 字节（每字 3 字节）
    ring.push(&sample[..5]); // "你" + "好" 的前 2 字节
    let part1 = ring.take_text(false);
    ring.push(&sample[5..]); // "好" 的第 3 字节 + "世界"
    let part2 = ring.take_text(true);
    assert_eq!(format!("{part1}{part2}"), "你好世界");

    let mut overflow_ring = UnreadRing::default();
    // 写入 65536 + 1 字节，使环形缓冲淘汰点恰好落在 3 字节中文字符中间。
    let payload = format!("a{}", "中".repeat(21_846));
    overflow_ring.push(payload.as_bytes());
    let drained = overflow_ring.take_text(true);
    assert!(
        !drained.contains('\u{FFFD}'),
        "ring overflow produced replacement char: {drained}"
    );
}

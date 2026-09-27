use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use oops_proto::EntryId;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const MAX_DIFF_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_GIT_STDOUT_BYTES: usize = 64 * 1024;
const MAX_GIT_STDERR_BYTES: usize = 16 * 1024;
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub(crate) struct WorktreeDiffReport {
    pub(crate) has_changes: bool,
    pub(crate) status_porcelain: String,
    pub(crate) diff_preview: String,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedWorktree {
    pub(crate) repo_root: PathBuf,
    pub(crate) path: PathBuf,
    /// Relative path from `repo_root` to the parent session's `workspace_root` (empty if equal).
    pub(crate) workspace_subdir: PathBuf,
    pub(crate) branch: String,
    base_head: String,
}

impl PreparedWorktree {
    /// Creates an isolated temporary `git worktree` based on current `HEAD`.
    ///
    /// Fails cleanly without modifying the main workspace if `workspace_root` is not a git
    /// repository or has no `HEAD` commit.
    pub(crate) async fn create(
        workspace_root: &Path,
        base_temp_root: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<Self, String> {
        let (top, _) = run_git_bounded(
            workspace_root,
            &["rev-parse", "--show-toplevel"],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            cancel,
        )
        .await
        .map_err(|err| format!("worktree isolation requires a git repository ({err})"))?;
        let repo_root = PathBuf::from(top.trim());
        let canonical_repo = tokio::fs::canonicalize(&repo_root)
            .await
            .unwrap_or_else(|_| repo_root.clone());
        let canonical_ws = tokio::fs::canonicalize(workspace_root)
            .await
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        let workspace_subdir = canonical_ws
            .strip_prefix(&canonical_repo)
            .unwrap_or_else(|_| Path::new(""))
            .to_path_buf();

        let (base_head_raw, _) = run_git_bounded(
            &repo_root,
            &["rev-parse", "--verify", "HEAD"],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            cancel,
        )
        .await
        .map_err(|err| format!("worktree isolation requires an existing HEAD commit ({err})"))?;
        let base_head = base_head_raw.trim().to_string();

        let id = EntryId::generate();
        let short: String = id.as_str().chars().take(12).collect();
        let branch = format!("oops-wt-{short}");

        let worktrees_parent = base_temp_root
            .map(|p| p.join("worktrees"))
            .unwrap_or_else(|| std::env::temp_dir().join("oops-worktrees"));
        tokio::fs::create_dir_all(&worktrees_parent)
            .await
            .map_err(|err| format!("failed to create worktrees parent directory: {err}"))?;
        let path = worktrees_parent.join(format!("wt-{short}"));

        let path_str = path.to_string_lossy().into_owned();
        run_git_bounded(
            &repo_root,
            &["worktree", "add", "-b", &branch, &path_str, "HEAD"],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            cancel,
        )
        .await
        .map_err(|err| format!("failed to create git worktree: {err}"))?;

        Ok(Self {
            repo_root,
            path,
            workspace_subdir,
            branch,
            base_head,
        })
    }

    /// Inspects working tree changes and commits relative to the base `HEAD`.
    pub(crate) async fn inspect_changes(
        &self,
        cancel: &CancellationToken,
    ) -> Result<WorktreeDiffReport, String> {
        let (status_porcelain, _) = run_git_bounded(
            &self.path,
            &["status", "--porcelain"],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            cancel,
        )
        .await
        .unwrap_or_default();
        let current_head = run_git_bounded(
            &self.path,
            &["rev-parse", "HEAD"],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            cancel,
        )
        .await
        .map(|(s, _)| s.trim().to_string())
        .unwrap_or_else(|_| self.base_head.clone());
        let head_moved = current_head != self.base_head;
        let has_changes = head_moved || !status_porcelain.trim().is_empty();

        if !has_changes {
            return Ok(WorktreeDiffReport {
                has_changes: false,
                status_porcelain: String::new(),
                diff_preview: String::new(),
            });
        }

        let (mut raw_diff, diff_truncated) = run_git_bounded(
            &self.path,
            &["diff", &self.base_head],
            MAX_DIFF_SUMMARY_BYTES,
            GIT_COMMAND_TIMEOUT,
            cancel,
        )
        .await
        .unwrap_or_default();
        if diff_truncated || raw_diff.len() > MAX_DIFF_SUMMARY_BYTES {
            let mut cut = raw_diff.len().min(MAX_DIFF_SUMMARY_BYTES);
            while cut > 0 && !raw_diff.is_char_boundary(cut) {
                cut -= 1;
            }
            raw_diff.truncate(cut);
            raw_diff.push_str("\n[diff truncated]");
        }

        Ok(WorktreeDiffReport {
            has_changes: true,
            status_porcelain: status_porcelain.trim().to_string(),
            diff_preview: raw_diff.trim().to_string(),
        })
    }

    /// Removes the temporary worktree directory and deletes its temporary branch.
    pub(crate) async fn cleanup(&self) {
        let cleanup_cancel = CancellationToken::new();
        let path_str = self.path.to_string_lossy().into_owned();
        let _ = run_git_bounded(
            &self.repo_root,
            &["worktree", "remove", "--force", &path_str],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            &cleanup_cancel,
        )
        .await;
        if tokio::fs::try_exists(&self.path).await.unwrap_or(false) {
            let _ = tokio::fs::remove_dir_all(&self.path).await;
            let _ = run_git_bounded(
                &self.repo_root,
                &["worktree", "prune"],
                MAX_GIT_STDOUT_BYTES,
                GIT_COMMAND_TIMEOUT,
                &cleanup_cancel,
            )
            .await;
        }
        let _ = run_git_bounded(
            &self.repo_root,
            &["branch", "-D", &self.branch],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            &cleanup_cancel,
        )
        .await;
    }
}

async fn read_stream_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> (Vec<u8>, bool) {
    let mut kept = Vec::with_capacity(max_bytes.min(8 * 1024));
    let mut truncated = false;
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < max_bytes {
                    let take = (max_bytes - kept.len()).min(n);
                    kept.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (kept, truncated)
}

async fn run_git_bounded(
    cwd: &Path,
    args: &[&str],
    max_stdout_bytes: usize,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(String, bool), String> {
    if cancel.is_cancelled() {
        return Err("git command cancelled".to_string());
    }

    let mut child = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| format!("failed to run git: {err}"))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture git stdout".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "failed to capture git stderr".to_string())?;

    let stdout_task = tokio::spawn(read_stream_bounded(stdout_pipe, max_stdout_bytes));
    let stderr_task = tokio::spawn(read_stream_bounded(stderr_pipe, MAX_GIT_STDERR_BYTES));

    let status = tokio::select! {
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err("git command cancelled".to_string());
        }
        () = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(format!("git {:?} timed out after {}s", args, timeout.as_secs()));
        }
        res = child.wait() => {
            res.map_err(|err| format!("failed waiting for git: {err}"))?
        }
    };

    let (stdout_bytes, stdout_truncated) = stdout_task.await.unwrap_or_default();
    let (stderr_bytes, _) = stderr_task.await.unwrap_or_default();

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git {:?} exited with {}", args, status)
        } else {
            stderr
        });
    }
    Ok((
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stdout_truncated,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn run_git_bounded_truncates_large_diff_and_respects_cancellation() {
        let dir = TempDir::new().expect("dir");
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
        ] {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("git");
            assert!(st.success());
        }
        std::fs::write(dir.path().join("big.txt"), "seed\n").expect("seed");
        for args in [&["add", "."][..], &["commit", "-q", "-m", "init"]] {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("git");
            assert!(st.success());
        }
        std::fs::write(dir.path().join("big.txt"), "A".repeat(128 * 1024)).expect("write big");

        let (diff, truncated) = run_git_bounded(
            dir.path(),
            &["diff"],
            MAX_DIFF_SUMMARY_BYTES,
            GIT_COMMAND_TIMEOUT,
            &CancellationToken::new(),
        )
        .await
        .expect("bounded diff succeeds");
        assert!(truncated, "large diff must report truncation");
        assert!(diff.len() <= MAX_DIFF_SUMMARY_BYTES);

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = run_git_bounded(
            dir.path(),
            &["status"],
            MAX_GIT_STDOUT_BYTES,
            GIT_COMMAND_TIMEOUT,
            &pre_cancelled,
        )
        .await
        .expect_err("cancelled git must fail");
        assert!(err.contains("cancelled"));
    }
}

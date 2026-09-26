use std::path::{Path, PathBuf};

use oops_proto::EntryId;
use tokio::process::Command;

const MAX_DIFF_SUMMARY_BYTES: usize = 8 * 1024;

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
    ) -> Result<Self, String> {
        let top = run_git(workspace_root, &["rev-parse", "--show-toplevel"])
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

        let base_head = run_git(&repo_root, &["rev-parse", "--verify", "HEAD"])
            .await
            .map_err(|err| format!("worktree isolation requires an existing HEAD commit ({err})"))?
            .trim()
            .to_string();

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
        run_git(
            &repo_root,
            &["worktree", "add", "-b", &branch, &path_str, "HEAD"],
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
    pub(crate) async fn inspect_changes(&self) -> Result<WorktreeDiffReport, String> {
        let status_porcelain = run_git(&self.path, &["status", "--porcelain"])
            .await
            .unwrap_or_default();
        let current_head = run_git(&self.path, &["rev-parse", "HEAD"])
            .await
            .map(|s| s.trim().to_string())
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

        let mut raw_diff = run_git(&self.path, &["diff", &self.base_head])
            .await
            .unwrap_or_default();
        if raw_diff.len() > MAX_DIFF_SUMMARY_BYTES {
            let mut cut = MAX_DIFF_SUMMARY_BYTES;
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
        let path_str = self.path.to_string_lossy().into_owned();
        let _ = run_git(
            &self.repo_root,
            &["worktree", "remove", "--force", &path_str],
        )
        .await;
        if self.path.exists() {
            let _ = tokio::fs::remove_dir_all(&self.path).await;
            let _ = run_git(&self.repo_root, &["worktree", "prune"]).await;
        }
        let _ = run_git(&self.repo_root, &["branch", "-D", &self.branch]).await;
    }
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .await
        .map_err(|err| format!("failed to run git: {err}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git {:?} exited with {}", args, out.status)
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

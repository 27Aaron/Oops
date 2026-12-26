use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::tools::ToolContext;
use crate::workspace::WorkspaceRoot;

static COUNTER: AtomicU64 = AtomicU64::new(1);

/// 单测专用临时目录守卫：混入 PID、时间戳与原子序号防止并发碰撞，析构（含断言 panic）时自动清理。
pub(crate) struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub(crate) fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("oops-test-{tag}-{pid}-{nanos}-{seq}"));
        fs::create_dir_all(&path).expect("failed to create test temp dir");
        Self { path }
    }

    pub(crate) fn workspace(&self) -> WorkspaceRoot {
        WorkspaceRoot::new(&self.path).expect("failed to resolve WorkspaceRoot")
    }

    pub(crate) fn tool_context(&self) -> ToolContext {
        ToolContext {
            workspace: self.workspace(),
            cancel: CancellationToken::new(),
        }
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

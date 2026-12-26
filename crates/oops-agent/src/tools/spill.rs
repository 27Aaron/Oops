use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::workspace::WorkspaceRoot;

pub(crate) const SPILL_DIR_REL: &str = ".oops/outputs";
pub(crate) const MAX_SPILL_BYTES: usize = 4 * 1024 * 1024;
const SPILL_CHANNEL_CAPACITY: usize = 16;

static SPILL_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpillReport {
    pub(crate) rel_path: String,
    pub(crate) written_bytes: usize,
    pub(crate) total_bytes: usize,
    pub(crate) lines: usize,
    pub(crate) capped: bool,
}

impl SpillReport {
    pub(crate) fn format_note(&self, label: &str) -> String {
        if self.capped {
            format!(
                "[{label}: first {} of {} bytes ({} lines) saved to {} — inspect with read]",
                self.written_bytes, self.total_bytes, self.lines, self.rel_path
            )
        } else {
            format!(
                "[full {label} ({} lines, {} bytes) saved to {} — inspect with read]",
                self.lines, self.total_bytes, self.rel_path
            )
        }
    }
}

/// 在工作区 `.oops/outputs/` 下同步落盘完整输出（受 `WorkspaceRoot` 约束与 `MAX_SPILL_BYTES` 上限保护）。
pub(crate) fn write_spill_file(
    workspace: &WorkspaceRoot,
    prefix: &str,
    data: &[u8],
    total_bytes: usize,
) -> Option<SpillReport> {
    let (abs_path, rel_path) = allocate_spill_path(workspace, prefix)?;
    let parent = abs_path.parent()?;
    fs::create_dir_all(parent).ok()?;

    let mut file = create_exclusive_file(&abs_path)?;
    let capped = data.len() > MAX_SPILL_BYTES || total_bytes > MAX_SPILL_BYTES;
    let slice = &data[..data.len().min(MAX_SPILL_BYTES)];
    if file.write_all(slice).is_err() || file.flush().is_err() {
        drop(file);
        let _ = fs::remove_file(&abs_path);
        return None;
    }

    Some(SpillReport {
        rel_path,
        written_bytes: slice.len(),
        total_bytes: total_bytes.max(slice.len()),
        lines: count_lines(slice),
        capped,
    })
}

enum SpillMsg {
    Chunk(Vec<u8>),
    Finish,
    Abort,
}

/// 异步流式溢出落盘句柄：所有文件 I/O 均在独立 `spawn_blocking` 线程执行，取消或丢弃时自动清理残留文件。
pub(crate) struct AsyncSpillWriter {
    tx: Option<mpsc::Sender<SpillMsg>>,
    handle: Option<JoinHandle<Option<SpillReport>>>,
}

impl AsyncSpillWriter {
    pub(crate) fn start(workspace: WorkspaceRoot, prefix: &'static str, initial: Vec<u8>) -> Self {
        let (tx, rx) = mpsc::channel(SPILL_CHANNEL_CAPACITY);
        let handle =
            tokio::task::spawn_blocking(move || run_spill_worker(workspace, prefix, initial, rx));
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    pub(crate) async fn write_chunk(&mut self, chunk: Vec<u8>) {
        if chunk.is_empty() {
            return;
        }
        if let Some(tx) = self.tx.as_ref()
            && tx.send(SpillMsg::Chunk(chunk)).await.is_err()
        {
            self.tx = None;
        }
    }

    pub(crate) async fn finish(mut self) -> Option<SpillReport> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SpillMsg::Finish).await;
        }
        match self.handle.take() {
            Some(handle) => handle.await.ok().flatten(),
            None => None,
        }
    }

    pub(crate) async fn abort(mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.try_send(SpillMsg::Abort);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

fn run_spill_worker(
    workspace: WorkspaceRoot,
    prefix: &str,
    initial: Vec<u8>,
    mut rx: mpsc::Receiver<SpillMsg>,
) -> Option<SpillReport> {
    let (abs_path, rel_path) = allocate_spill_path(&workspace, prefix)?;
    let parent = abs_path.parent()?;
    fs::create_dir_all(parent).ok()?;
    let mut file = create_exclusive_file(&abs_path)?;

    let mut written_bytes = 0usize;
    let mut total_bytes = 0usize;
    let mut lines = 0usize;
    let mut last_byte: Option<u8> = None;
    let mut capped = false;
    let mut write_failed = false;

    let mut append_bytes = |chunk: &[u8]| {
        if chunk.is_empty() || write_failed {
            return;
        }
        total_bytes = total_bytes.saturating_add(chunk.len());
        let rem = MAX_SPILL_BYTES.saturating_sub(written_bytes);
        if rem == 0 {
            capped = true;
            return;
        }
        let to_write = chunk.len().min(rem);
        if to_write < chunk.len() {
            capped = true;
        }
        let slice = &chunk[..to_write];
        if file.write_all(slice).is_err() {
            write_failed = true;
            return;
        }
        written_bytes += slice.len();
        lines += slice.iter().filter(|&&b| b == b'\n').count();
        last_byte = slice.last().copied();
    };

    append_bytes(&initial);

    let mut finished = false;
    while let Some(msg) = rx.blocking_recv() {
        match msg {
            SpillMsg::Chunk(chunk) => append_bytes(&chunk),
            SpillMsg::Finish => {
                finished = true;
                break;
            }
            SpillMsg::Abort => {
                finished = false;
                break;
            }
        }
    }

    if !finished || write_failed || file.flush().is_err() {
        drop(file);
        let _ = fs::remove_file(&abs_path);
        return None;
    }

    // 末尾不带换行符时补计最后一行。
    if written_bytes > 0 && last_byte != Some(b'\n') {
        lines += 1;
    }

    Some(SpillReport {
        rel_path,
        written_bytes,
        total_bytes,
        lines,
        capped,
    })
}

fn allocate_spill_path(workspace: &WorkspaceRoot, prefix: &str) -> Option<(PathBuf, String)> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = SPILL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let rel = format!("{SPILL_DIR_REL}/{prefix}-{pid}-{nanos}-{seq}.log");
    let abs = workspace.resolve_for_write(&rel).ok()?;
    Some((abs, rel))
}

fn create_exclusive_file(path: &std::path::Path) -> Option<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).ok()
}

fn count_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    #[test]
    fn write_spill_file_saves_inside_workspace_and_caps_size() {
        let dir = TestDir::new("spill-sync");
        let ws = dir.workspace();

        let payload = b"line1\nline2\nline3";
        let report = write_spill_file(&ws, "grep", payload, payload.len()).unwrap();
        assert!(report.rel_path.starts_with(".oops/outputs/grep-"));
        assert_eq!(report.lines, 3);
        assert_eq!(report.written_bytes, payload.len());
        assert!(!report.capped);
        assert_eq!(fs::read(dir.join(&report.rel_path)).unwrap(), payload);
    }

    #[cfg(unix)]
    #[test]
    fn write_spill_file_refuses_symlinked_oops_dir_escaping_workspace() {
        use std::os::unix::fs::symlink;

        let base = TestDir::new("spill-symlink");
        let ws_dir = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(&ws_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, ws_dir.join(".oops")).unwrap();

        let ws = WorkspaceRoot::new(&ws_dir).unwrap();
        assert!(write_spill_file(&ws, "bash", b"secret", 6).is_none());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn async_spill_writer_finishes_and_cleans_up_on_abort() {
        let dir = TestDir::new("spill-async");
        let ws = dir.workspace();

        let mut writer = AsyncSpillWriter::start(ws.clone(), "bash", b"head\n".to_vec());
        writer.write_chunk(b"middle\ntail\n".to_vec()).await;
        let report = writer.finish().await.unwrap();
        assert_eq!(report.lines, 3);
        assert_eq!(
            fs::read_to_string(dir.join(&report.rel_path)).unwrap(),
            "head\nmiddle\ntail\n"
        );

        let mut aborted = AsyncSpillWriter::start(ws, "bash", b"partial\n".to_vec());
        aborted.write_chunk(b"more\n".to_vec()).await;
        aborted.abort().await;

        let entries: Vec<_> = fs::read_dir(dir.join(SPILL_DIR_REL))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(entries.len(), 1, "aborted spill file must be deleted");
    }
}

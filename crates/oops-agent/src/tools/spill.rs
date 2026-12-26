use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::workspace::WorkspaceRoot;

pub(crate) const SPILL_DIR_REL: &str = ".oops/outputs";
pub(crate) const MAX_SPILL_BYTES: usize = 4 * 1024 * 1024;
const MAX_RETAINED_SPILL_FILES: usize = 32;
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

/// 在工作区 `.oops/outputs/` 下同步落盘 UTF-8 归一化输出（受 `WorkspaceRoot`、`MAX_SPILL_BYTES` 与目录配额约束）。
pub(crate) fn write_spill_file(
    workspace: &WorkspaceRoot,
    prefix: &str,
    data: &[u8],
    total_bytes: usize,
    force_capped: bool,
) -> Option<SpillReport> {
    let (abs_path, rel_path) = allocate_spill_path(workspace, prefix)?;
    let parent = abs_path.parent()?;
    prepare_spill_dir(workspace, parent)?;

    let mut file = create_exclusive_file(&abs_path)?;
    let mut pending = Vec::new();
    let decoded = decode_utf8_streaming(data, &mut pending, true);
    let cut = decoded.floor_char_boundary(MAX_SPILL_BYTES);
    let slice = &decoded.as_bytes()[..cut];
    let capped = force_capped || cut < decoded.len() || total_bytes > data.len();
    if file.write_all(slice).is_err() || file.flush().is_err() {
        drop(file);
        let _ = fs::remove_file(&abs_path);
        return None;
    }
    drop(file);
    prune_old_spill_files(parent);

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
    let parent = abs_path.parent()?.to_path_buf();
    prepare_spill_dir(&workspace, &parent)?;
    let mut file = create_exclusive_file(&abs_path)?;

    let mut written_bytes = 0usize;
    let mut total_bytes = 0usize;
    let mut lines = 0usize;
    let mut last_byte: Option<u8> = None;
    let mut capped = false;
    let mut write_failed = false;
    let mut pending_utf8 = Vec::new();

    let mut append_chunk = |chunk: &[u8], is_final: bool| {
        if (chunk.is_empty() && !is_final) || write_failed {
            return;
        }
        total_bytes = total_bytes.saturating_add(chunk.len());
        let decoded = decode_utf8_streaming(chunk, &mut pending_utf8, is_final);
        if decoded.is_empty() {
            return;
        }
        let rem = MAX_SPILL_BYTES.saturating_sub(written_bytes);
        if rem == 0 {
            capped = true;
            return;
        }
        let cut = decoded.floor_char_boundary(rem);
        if cut < decoded.len() {
            capped = true;
        }
        let slice = &decoded.as_bytes()[..cut];
        if slice.is_empty() {
            return;
        }
        if file.write_all(slice).is_err() {
            write_failed = true;
            return;
        }
        written_bytes += slice.len();
        lines += slice.iter().filter(|&&b| b == b'\n').count();
        last_byte = slice.last().copied();
    };

    append_chunk(&initial, false);

    let mut finished = false;
    while let Some(msg) = rx.blocking_recv() {
        match msg {
            SpillMsg::Chunk(chunk) => append_chunk(&chunk, false),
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

    if finished {
        append_chunk(&[], true);
    }

    if !finished || write_failed || file.flush().is_err() {
        drop(file);
        let _ = fs::remove_file(&abs_path);
        return None;
    }
    drop(file);
    prune_old_spill_files(&parent);

    // 末尾不带换行符时补计最后一行。
    if written_bytes > 0 && last_byte != Some(b'\n') {
        lines += 1;
    }

    Some(SpillReport {
        rel_path,
        written_bytes,
        total_bytes: total_bytes.max(written_bytes),
        lines,
        capped,
    })
}

/// 将任意字节流跨分片解码为合法无 NUL 的 UTF-8 文本，保证落盘日志始终可被 `read` 工具直接读取。
fn decode_utf8_streaming(chunk: &[u8], pending: &mut Vec<u8>, is_final: bool) -> String {
    let combined_owned;
    let mut rest: &[u8] = if pending.is_empty() {
        chunk
    } else {
        let mut buf = std::mem::take(pending);
        buf.extend_from_slice(chunk);
        combined_owned = buf;
        &combined_owned
    };

    let mut out = String::with_capacity(rest.len());
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                push_sanitized_nul(&mut out, valid);
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0
                    && let Ok(valid) = std::str::from_utf8(&rest[..valid_len])
                {
                    push_sanitized_nul(&mut out, valid);
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        rest = &rest[valid_len + bad_len..];
                    }
                    None => {
                        if is_final {
                            out.push('\u{FFFD}');
                        } else {
                            pending.extend_from_slice(&rest[valid_len..]);
                        }
                        break;
                    }
                }
            }
        }
    }
    out
}

fn push_sanitized_nul(out: &mut String, valid: &str) {
    if valid.contains('\0') {
        for ch in valid.chars() {
            out.push(if ch == '\0' { '\u{FFFD}' } else { ch });
        }
    } else {
        out.push_str(valid);
    }
}

fn prepare_spill_dir(workspace: &WorkspaceRoot, parent: &Path) -> Option<()> {
    fs::create_dir_all(parent).ok()?;
    // 创建目录后复核规范路径仍位于工作区内，防止并发符号链接逃逸。
    let verified = workspace.resolve_existing(SPILL_DIR_REL).ok()?;
    if verified != parent {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    // 自动在溢出目录内放置 `.gitignore`，避免只读工具触发溢出时污染宿主仓库 `git status`。
    let gitignore = parent.join(".gitignore");
    if let Ok(mut gi) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(gitignore)
    {
        let _ = gi.write_all(b"*\n");
    }
    Some(())
}

fn prune_old_spill_files(dir: &Path) {
    let Ok(iter) = fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<(SystemTime, PathBuf)> = iter
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("log") {
                return None;
            }
            let meta = fs::symlink_metadata(&path).ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            Some((mtime, path))
        })
        .collect();

    if logs.len() <= MAX_RETAINED_SPILL_FILES {
        return;
    }
    logs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let remove_count = logs.len() - MAX_RETAINED_SPILL_FILES;
    for (_, path) in logs.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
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

fn create_exclusive_file(path: &Path) -> Option<fs::File> {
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
        let report = write_spill_file(&ws, "grep", payload, payload.len(), false).unwrap();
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
        assert!(write_spill_file(&ws, "bash", b"secret", 6, false).is_none());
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
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "log"))
            .collect();
        assert_eq!(entries.len(), 1, "aborted spill file must be deleted");
    }

    #[tokio::test]
    async fn spill_sanitizes_non_utf8_creates_gitignore_prunes_old_logs_and_is_readable() {
        use crate::tools::Tool;
        use crate::tools::read::ReadTool;

        let dir = TestDir::new("spill-utf8-read");
        let ctx = dir.tool_context();
        let ws = ctx.workspace.clone();

        // 模拟跨分片拆开的 3 字节中文字符 + NUL 字节 + 非法 UTF-8 字节。
        let mut writer = AsyncSpillWriter::start(ws.clone(), "bash", vec![0xE4, 0xBD]);
        writer
            .write_chunk(vec![0xA0, b' ', 0x00, b' ', 0xFF, b'\n'])
            .await;
        let report = writer.finish().await.unwrap();

        assert_eq!(
            fs::read_to_string(dir.join(".oops/outputs/.gitignore")).unwrap(),
            "*\n"
        );

        let read_out = ReadTool
            .execute(
                &serde_json::json!({ "path": report.rel_path }).to_string(),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            !read_out.is_error,
            "ReadTool failed on spill: {}",
            read_out.content
        );
        assert!(read_out.content.contains('你'));

        for _ in 0..40 {
            let _ = write_spill_file(&ws, "bash", b"ok\n", 3, false).unwrap();
        }
        let log_count = fs::read_dir(dir.join(SPILL_DIR_REL))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "log"))
            .count();
        assert!(
            log_count <= 32,
            "expected spill logs pruned to <= 32, got {log_count}"
        );
    }
}

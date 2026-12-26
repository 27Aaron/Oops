use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_HISTORY_ENTRIES: usize = 200;
const MAX_HISTORY_FILE_BYTES: u64 = 512 * 1024;
static HISTORY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Clone)]
pub struct InputHistory {
    entries: Vec<String>,
    cursor: Option<usize>,
    draft: String,
    dirty: bool,
}

impl InputHistory {
    pub fn load_default() -> Self {
        let Some(path) = default_history_path() else {
            return Self::default();
        };
        Self::load_from_path(&path)
    }

    pub fn load_from_path(path: &Path) -> Self {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return Self::default();
        };
        if !meta.file_type().is_file() || meta.len() > MAX_HISTORY_FILE_BYTES {
            return Self::default();
        }
        let Ok(file) = File::open(path) else {
            return Self::default();
        };
        let mut entries = Vec::new();
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<String>(trimmed)
                && !entry.trim().is_empty()
            {
                entries.push(entry);
            }
        }
        if entries.len() > MAX_HISTORY_ENTRIES {
            let drop_count = entries.len() - MAX_HISTORY_ENTRIES;
            entries.drain(..drop_count);
        }
        Self {
            entries,
            cursor: None,
            draft: String::new(),
            dirty: false,
        }
    }

    pub fn save_default(&mut self) {
        if !self.dirty {
            return;
        }
        if let Some(path) = default_history_path() {
            let _ = self.save_to_path(&path);
        }
    }

    pub fn save_to_path(&mut self, path: &Path) -> std::io::Result<()> {
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidInput, "history path has no parent")
        })?;
        fs::create_dir_all(parent)?;
        // 拒绝覆写符号链接或非普通文件，并通过同目录独占 0600 临时文件原子替换以收紧既有文件权限。
        match fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_file() => return Ok(()),
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut created = None;
        for _ in 0..32 {
            let seq = HISTORY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(".tui-history.tmp-{pid}-{nanos}-{seq}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&tmp) {
                Ok(file) => {
                    created = Some((file, tmp));
                    break;
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        let (mut file, tmp_path) = created.ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::AlreadyExists,
                "failed to create history temp file",
            )
        })?;

        let write_res = (|| -> std::io::Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            for entry in &self.entries {
                if let Ok(json) = serde_json::to_string(entry) {
                    writeln!(file, "{json}")?;
                }
            }
            file.sync_all()
        })();
        drop(file);

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        self.dirty = false;
        Ok(())
    }

    pub fn push(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.last().map(String::as_str) != Some(trimmed) {
            self.entries.push(trimmed.to_owned());
            if self.entries.len() > MAX_HISTORY_ENTRIES {
                let drop_count = self.entries.len() - MAX_HISTORY_ENTRIES;
                self.entries.drain(..drop_count);
            }
            self.dirty = true;
        }
        self.reset_navigation();
    }

    pub fn is_navigating(&self) -> bool {
        self.cursor.is_some()
    }

    pub fn reset_navigation(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }

    /// 向上翻一条历史；首次进入翻阅模式时暂存当前草稿，便于向下翻回原输入。
    pub fn prev(&mut self, current_input: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        match self.cursor {
            None => {
                self.draft = current_input.to_owned();
                let idx = self.entries.len() - 1;
                self.cursor = Some(idx);
                Some(self.entries[idx].clone())
            }
            Some(0) => None,
            Some(idx) => {
                let next = idx - 1;
                self.cursor = Some(next);
                Some(self.entries[next].clone())
            }
        }
    }

    /// 向下翻一条历史；越过最新条目时恢复进入翻阅前的草稿。
    pub fn next(&mut self) -> Option<String> {
        let idx = self.cursor?;
        if idx + 1 < self.entries.len() {
            let next = idx + 1;
            self.cursor = Some(next);
            Some(self.entries[next].clone())
        } else {
            self.cursor = None;
            Some(std::mem::take(&mut self.draft))
        }
    }
}

fn default_history_path() -> Option<PathBuf> {
    resolve_history_path(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn resolve_history_path(
    xdg_data_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_data_home
        && let Some(raw) = xdg.to_str()
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                return Some(path.join("oops").join("tui-history.jsonl"));
            }
        }
    }
    let home = home
        .and_then(|v| v.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("oops")
            .join("tui-history.jsonl"),
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;
    use crate::test_support::TestDir;

    #[test]
    fn navigates_history_and_restores_in_progress_draft() {
        let mut history = InputHistory::default();
        history.push("first prompt");
        history.push("first prompt");
        history.push("second\nmultiline");

        assert_eq!(history.prev("draft"), Some("second\nmultiline".into()));
        assert_eq!(history.prev("ignored"), Some("first prompt".into()));
        assert_eq!(history.prev("ignored"), None);

        assert_eq!(history.next(), Some("second\nmultiline".into()));
        assert_eq!(history.next(), Some("draft".into()));
        assert_eq!(history.next(), None);
    }

    #[test]
    fn persists_and_reloads_multiline_jsonl_entries() {
        let dir = TestDir::new("tui-history");
        let path = dir.join("tui-history.jsonl");

        let mut history = InputHistory::default();
        history.push("hello world");
        history.push("line1\nline2");
        history.save_to_path(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let mut loaded = InputHistory::load_from_path(&path);
        assert_eq!(loaded.prev(""), Some("line1\nline2".into()));
        assert_eq!(loaded.prev(""), Some("hello world".into()));
        assert_eq!(loaded.prev(""), None);
    }

    #[test]
    fn resolves_xdg_and_home_history_paths() {
        assert_eq!(
            resolve_history_path(Some(OsStr::new("/tmp/xdg")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/tmp/xdg/oops/tui-history.jsonl"))
        );
        assert_eq!(
            resolve_history_path(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/share/oops/tui-history.jsonl"))
        );
        assert_eq!(resolve_history_path(None, None), None);
        // 相对路径 XDG_DATA_HOME 必须回退到 HOME/.local/share，防止向当前工作区写历史文件。
        assert_eq!(
            resolve_history_path(
                Some(OsStr::new("relative/dir")),
                Some(OsStr::new("/home/u"))
            ),
            Some(PathBuf::from("/home/u/.local/share/oops/tui-history.jsonl"))
        );
    }
}

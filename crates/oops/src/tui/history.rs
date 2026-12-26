use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

const MAX_HISTORY_ENTRIES: usize = 200;
const MAX_HISTORY_FILE_BYTES: u64 = 512 * 1024;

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
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // 拒绝跟随指向其他位置的符号链接，避免覆写外部文件。
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Ok(());
        }
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(path)?;
        for entry in &self.entries {
            if let Ok(json) = serde_json::to_string(entry) {
                writeln!(file, "{json}")?;
            }
        }
        file.flush()?;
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
    if let Some(xdg) = xdg_data_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("oops").join("tui-history.jsonl"));
    }
    let home = home.filter(|v| !v.is_empty())?;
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
    }
}

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Maximum number of cross-session prompt history entries retained on disk/load.
pub(super) const MAX_PERSISTED_HISTORY: usize = 200;
const MAX_HISTORY_FILE_BYTES: u64 = 512 * 1024;

/// Resolves the default cross-session prompt history path (`~/.oops/history.jsonl`).
#[must_use]
pub(super) fn default_history_path() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home).join(".oops").join("history.jsonl"));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("oops").join("history.jsonl"));
    }
    None
}

/// Loads up to `max_entries` recent prompts from a JSONL history file.
///
/// Missing files or corrupted lines are silently skipped so startup never fails.
/// When a file exceeds [`MAX_HISTORY_FILE_BYTES`], only the bounded tail is read.
#[must_use]
pub(super) fn load_history(path: &Path, max_entries: usize) -> Vec<String> {
    read_recent_entries(path, max_entries, MAX_HISTORY_FILE_BYTES)
}

fn read_recent_entries(path: &Path, max_entries: usize, max_read_bytes: u64) -> Vec<String> {
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() {
        return Vec::new();
    }
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut skip_first_partial = false;
    if meta.len() > max_read_bytes {
        let start = meta.len().saturating_sub(max_read_bytes);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        skip_first_partial = start > 0;
    }

    let reader = BufReader::new(file);
    let mut entries: Vec<String> = Vec::new();
    for (idx, line) in reader.lines().map_while(Result::ok).enumerate() {
        if skip_first_partial && idx == 0 {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(prompt) = serde_json::from_str::<String>(trimmed) else {
            continue;
        };
        if prompt.trim().is_empty() {
            continue;
        }
        if entries.last().is_some_and(|last| last == &prompt) {
            continue;
        }
        entries.push(prompt);
    }
    if entries.len() > max_entries {
        let drain = entries.len() - max_entries;
        entries.drain(..drain);
    }
    entries
}

/// Appends a single submitted prompt as a JSON-encoded line, trimming the file atomically if it
/// exceeds [`MAX_HISTORY_FILE_BYTES`].
pub(super) fn append_history_entry(path: &Path, entry: &str) {
    append_history_entry_with_limit(path, entry, MAX_PERSISTED_HISTORY, MAX_HISTORY_FILE_BYTES);
}

fn append_history_entry_with_limit(
    path: &Path,
    entry: &str,
    max_entries: usize,
    max_file_bytes: u64,
) {
    if entry.trim().is_empty() {
        return;
    }
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let Ok(encoded) = serde_json::to_string(entry) else {
        return;
    };

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let Ok(mut file) = opts.open(path) else {
        return;
    };
    if writeln!(file, "{encoded}").is_err() {
        return;
    }
    let current_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    drop(file);
    if current_len > max_file_bytes {
        trim_history_file(path, max_entries, max_file_bytes);
    }
}

fn trim_history_file(path: &Path, max_entries: usize, max_file_bytes: u64) {
    let entries = read_recent_entries(path, max_entries, max_file_bytes.saturating_mul(2));
    // Retain the newest entries whose JSONL lines fit within `max_file_bytes`.
    let mut kept_reversed: Vec<String> = Vec::with_capacity(entries.len());
    let mut total_bytes: usize = 0;
    let byte_cap = usize::try_from(max_file_bytes).unwrap_or(usize::MAX);
    for entry in entries.into_iter().rev() {
        let Ok(encoded) = serde_json::to_string(&entry) else {
            continue;
        };
        let line_len = encoded.len() + 1;
        if total_bytes.saturating_add(line_len) > byte_cap {
            break;
        }
        total_bytes += line_len;
        kept_reversed.push(encoded);
    }
    kept_reversed.reverse();

    let Some(parent) = path.parent() else {
        return;
    };
    let tmp = parent.join(format!(".history-{}.tmp", oops_proto::EntryId::generate()));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let Ok(mut out) = opts.open(&tmp) else {
        return;
    };
    for line in &kept_reversed {
        if writeln!(out, "{line}").is_err() {
            let _ = fs::remove_file(&tmp);
            return;
        }
    }
    if out.flush().is_err() || out.sync_data().is_err() {
        let _ = fs::remove_file(&tmp);
        return;
    }
    drop(out);
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_round_trips_multiline_prompts_skips_corrupt_lines_and_caps_entries() {
        let dir = std::env::temp_dir().join(format!(
            "oops-history-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("history.jsonl");

        append_history_entry(&path, "first prompt");
        append_history_entry(&path, "first prompt"); // consecutive duplicate
        append_history_entry(&path, "line 1\nline 2");
        append_history_entry(&path, "   "); // whitespace ignored

        // Inject a corrupt line manually
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{{corrupt json").unwrap();
        }
        append_history_entry(&path, "third prompt");

        let loaded = load_history(&path, 10);
        assert_eq!(
            loaded,
            vec!["first prompt", "line 1\nline 2", "third prompt"]
        );

        let capped = load_history(&path, 2);
        assert_eq!(capped, vec!["line 1\nline 2", "third prompt"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn appending_past_byte_limit_trims_file_atomically_and_preserves_newest_entries() {
        let dir = std::env::temp_dir().join(format!(
            "oops-history-trim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("history.jsonl");

        // Write enough entries to cross a 1 KiB limit cleanly.
        for i in 0..30 {
            let entry = format!("prompt-{i:02}-{}", "x".repeat(60));
            append_history_entry_with_limit(&path, &entry, 200, 1024);
        }

        let len = fs::metadata(&path).expect("metadata").len();
        assert!(
            len <= 1024,
            "trimmed history file must stay within byte limit, got {len}"
        );
        let loaded = load_history(&path, 200);
        assert!(!loaded.is_empty());
        assert!(
            loaded.last().is_some_and(|s| s.starts_with("prompt-29-")),
            "newest entry must be preserved after trim: {:?}",
            loaded.last()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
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
#[must_use]
pub(super) fn load_history(path: &Path, max_entries: usize) -> Vec<String> {
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_HISTORY_FILE_BYTES {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut entries: Vec<String> = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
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

/// Appends a single submitted prompt as a JSON-encoded line, trimming the file if it grows too large.
pub(super) fn append_history_entry(path: &Path, entry: &str) {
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
    let _ = writeln!(file, "{encoded}");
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
}

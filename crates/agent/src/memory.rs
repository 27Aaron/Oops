use std::fs;
use std::path::{Path, PathBuf};

use oops_proto::EntryId;

/// Maximum UTF-8 bytes injected into dynamic turn context for the memory index.
pub const MAX_MEMORY_INDEX_BYTES: usize = 4 * 1024;
/// Maximum UTF-8 bytes allowed for a single memory entry file.
pub const MAX_MEMORY_ENTRY_BYTES: usize = 16 * 1024;
const MAX_INDEX_ENTRIES: usize = 50;
const MAX_SUMMARY_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope {
    Project,
    User,
}

impl MemoryScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntrySummary {
    pub scope: MemoryScope,
    pub name: String,
    pub path: PathBuf,
    pub summary: String,
}

/// Resolves the default user-level memory directory (`~/.oops/memory`).
#[must_use]
pub fn default_user_memory_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".oops").join("memory"))
}

/// Resolves the project-level memory directory (`<workspace>/.oops/memory`).
#[must_use]
pub fn project_memory_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".oops").join("memory")
}

/// Validates and normalizes a memory entry slug (`[a-z0-9_-]`, 1..=64 chars).
pub fn validate_memory_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches(".md").to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("memory name must be 1..=64 characters".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid memory name `{raw}`: use only lowercase letters, digits, `-`, or `_`"
        ));
    }
    Ok(trimmed)
}

/// Saves or updates a memory entry atomically inside the chosen scope directory.
pub fn save_memory(
    workspace_root: &Path,
    user_dir: Option<&Path>,
    scope: MemoryScope,
    name: &str,
    content: &str,
) -> Result<PathBuf, String> {
    let slug = validate_memory_name(name)?;
    let trimmed_content = content.trim();
    if trimmed_content.is_empty() {
        return Err("memory content must not be empty".to_string());
    }
    if trimmed_content.len() > MAX_MEMORY_ENTRY_BYTES {
        return Err(format!(
            "memory entry exceeds maximum size ({MAX_MEMORY_ENTRY_BYTES} bytes)"
        ));
    }
    let dir = resolve_scope_dir(workspace_root, user_dir, scope, true)?;
    let target = dir.join(format!("{slug}.md"));
    if scope == MemoryScope::Project {
        crate::workspace::verify_contained_existing_file(workspace_root, &target)?;
    }
    let tmp = dir.join(format!(".{slug}-{}.tmp", EntryId::generate()));
    fs::write(&tmp, format!("{trimmed_content}\n"))
        .map_err(|err| format!("failed to write memory temp file: {err}"))?;
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to save memory `{slug}`: {err}"));
    }
    Ok(target)
}

/// Reads a single memory entry's content by scope and slug.
pub fn read_memory(
    workspace_root: &Path,
    user_dir: Option<&Path>,
    scope: MemoryScope,
    name: &str,
) -> Result<String, String> {
    let slug = validate_memory_name(name)?;
    let dir = resolve_scope_dir(workspace_root, user_dir, scope, false)?;
    let target = dir.join(format!("{slug}.md"));
    let containment = (scope == MemoryScope::Project).then_some(workspace_root);
    crate::workspace::read_bounded_regular_file(&target, containment, MAX_MEMORY_ENTRY_BYTES)
        .map_err(|err| format!("failed to read memory `{slug}`: {err}"))
}

/// Deletes a single memory entry by scope and slug.
pub fn delete_memory(
    workspace_root: &Path,
    user_dir: Option<&Path>,
    scope: MemoryScope,
    name: &str,
) -> Result<(), String> {
    let slug = validate_memory_name(name)?;
    let dir = resolve_scope_dir(workspace_root, user_dir, scope, false)?;
    let target = dir.join(format!("{slug}.md"));
    if scope == MemoryScope::Project {
        crate::workspace::verify_contained_existing_file(workspace_root, &target)?;
    }
    fs::remove_file(&target).map_err(|err| format!("failed to delete memory `{slug}`: {err}"))
}

/// Removes all `.md` memory entries in the chosen scope directory and returns count removed.
pub fn clear_memories(
    workspace_root: &Path,
    user_dir: Option<&Path>,
    scope: MemoryScope,
) -> Result<usize, String> {
    let dir = match resolve_scope_dir(workspace_root, user_dir, scope, false) {
        Ok(dir) => dir,
        Err(_) => return Ok(0),
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(0);
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Lists all saved project and user memories in deterministic alphabetical order.
#[must_use]
pub fn list_memories(workspace_root: &Path, user_dir: Option<&Path>) -> Vec<MemoryEntrySummary> {
    let mut out = Vec::new();
    if let Ok(project_dir) =
        crate::workspace::ensure_contained_subdir(workspace_root, &[".oops", "memory"], false)
    {
        collect_scope_memories(
            &project_dir,
            Some(workspace_root),
            MemoryScope::Project,
            &mut out,
        );
    }
    if let Some(dir) = user_dir {
        collect_scope_memories(dir, None, MemoryScope::User, &mut out);
    }
    out.sort_by(|a, b| {
        a.scope
            .as_str()
            .cmp(b.scope.as_str())
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// Builds a bounded `<memory_index>` block for dynamic turn-tail injection.
///
/// Returns `None` when no memory entries exist. Never alters static system prompt or tool catalog.
#[must_use]
pub fn build_memory_index_block(workspace_root: &Path, user_dir: Option<&Path>) -> Option<String> {
    let entries = list_memories(workspace_root, user_dir);
    if entries.is_empty() {
        return None;
    }

    let mut out = String::from(
        "<memory_index>\nPersistent memories (read full entry on demand; save project notes in `.oops/memory/<name>.md`):\n",
    );
    let mut included = 0usize;
    let mut truncated = false;
    for entry in &entries {
        if included >= MAX_INDEX_ENTRIES {
            truncated = true;
            break;
        }
        let loc = match entry.scope {
            MemoryScope::Project => format!(".oops/memory/{}.md", entry.name),
            MemoryScope::User => format!("~/.oops/memory/{}.md", entry.name),
        };
        let line = format!(
            "- [{}] {} ({loc}): {}\n",
            entry.scope.as_str(),
            entry.name,
            entry.summary
        );
        if out.len() + line.len() + 64 > MAX_MEMORY_INDEX_BYTES {
            truncated = true;
            break;
        }
        out.push_str(&line);
        included += 1;
    }
    if truncated {
        let omitted = entries.len().saturating_sub(included);
        out.push_str(&format!("... [{omitted} more memory entries omitted]\n"));
    }
    out.push_str("</memory_index>");
    Some(out)
}

/// Appends the bounded memory index block to the dynamic user message of the current turn
/// (keeping static system prompt and tool catalog 100% byte-identical for prompt cache reuse).
pub(crate) fn append_dynamic_memory_index(workspace_root: &Path, user_content: &mut String) {
    let user_dir = default_user_memory_dir();
    if let Some(index) = build_memory_index_block(workspace_root, user_dir.as_deref()) {
        user_content.push_str("\n\n");
        user_content.push_str(&index);
    }
}

fn resolve_scope_dir(
    workspace_root: &Path,
    user_dir: Option<&Path>,
    scope: MemoryScope,
    create: bool,
) -> Result<PathBuf, String> {
    match scope {
        MemoryScope::Project => {
            crate::workspace::ensure_contained_subdir(workspace_root, &[".oops", "memory"], create)
        }
        MemoryScope::User => {
            let dir = user_dir
                .map(Path::to_path_buf)
                .ok_or_else(|| "user memory directory unavailable (HOME is not set)".to_string())?;
            if create {
                fs::create_dir_all(&dir)
                    .map_err(|err| format!("failed to create memory dir: {err}"))?;
            }
            Ok(dir)
        }
    }
}

fn collect_scope_memories(
    dir: &Path,
    containment_root: Option<&Path>,
    scope: MemoryScope,
    out: &mut Vec<MemoryEntrySummary>,
) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(name) = validate_memory_name(stem) else {
            continue;
        };
        let Ok(raw) = crate::workspace::read_bounded_regular_file(
            &path,
            containment_root,
            MAX_MEMORY_ENTRY_BYTES,
        ) else {
            continue;
        };
        let summary = raw
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| {
                let clean = line.trim_start_matches('#').trim();
                let mut s: String = clean.chars().take(MAX_SUMMARY_CHARS).collect();
                if clean.chars().count() > MAX_SUMMARY_CHARS {
                    s.push('…');
                }
                s
            })
            .unwrap_or_else(|| "(empty)".to_string());
        out.push(MemoryEntrySummary {
            scope,
            name,
            path,
            summary,
        });
    }
}

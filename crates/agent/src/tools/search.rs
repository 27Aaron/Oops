use std::fs;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use oops_proto::ToolKind;
use regex::RegexBuilder;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::tools::{MAX_FILE_READ_BYTES, PreparedTool, ToolOutcome, read_file_bytes_bounded_sync};
use crate::workspace::{Workspace, display_relative_posix};

const MAX_LS_ENTRIES: usize = 200;
const MAX_GLOB_RESULTS: usize = 200;
const MAX_GREP_MATCHES: usize = 200;
const MAX_SEARCH_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_GREP_LINE_CHARS: usize = 400;
const MAX_REGEX_SIZE_BYTES: usize = 10 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LsInput {
    path: Option<String>,
    #[serde(default)]
    include_hidden: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobInput {
    pattern: String,
    path: Option<String>,
    #[serde(default)]
    include_ignored: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepInput {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    include_ignored: bool,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedSearch {
    tool: ToolKind,
    summary: String,
    kind: SearchKind,
}

impl PreparedSearch {
    #[must_use]
    pub(crate) fn tool(&self) -> ToolKind {
        self.tool
    }

    #[must_use]
    pub(crate) fn summary(&self) -> &str {
        &self.summary
    }
}

#[derive(Debug, Clone)]
enum SearchKind {
    Ls {
        dir: PathBuf,
        include_hidden: bool,
    },
    Glob {
        search_root: PathBuf,
        matcher: GlobMatcher,
        include_ignored: bool,
    },
    Grep {
        target: PathBuf,
        regex: regex::Regex,
        file_glob: Option<(GlobMatcher, bool)>,
        include_ignored: bool,
    },
}

pub(crate) async fn prepare_ls(workspace: &Workspace, arguments_json: &str) -> PreparedTool {
    let input = match serde_json::from_str::<LsInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return invalid_args(ToolKind::Ls, "ls", err);
        }
    };

    let dir = match workspace.resolve_existing_dir(input.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Ls,
                summary: format!("ls {}", input.path.as_deref().unwrap_or(".")),
                outcome: ToolOutcome {
                    ok: false,
                    output: err,
                },
            };
        }
    };

    let rel = workspace.display_relative(&dir);
    PreparedTool::Search(PreparedSearch {
        tool: ToolKind::Ls,
        summary: format!("ls {rel}"),
        kind: SearchKind::Ls {
            dir,
            include_hidden: input.include_hidden,
        },
    })
}

pub(crate) async fn prepare_glob(workspace: &Workspace, arguments_json: &str) -> PreparedTool {
    let input = match serde_json::from_str::<GlobInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return invalid_args(ToolKind::Glob, "glob", err);
        }
    };

    let pattern = input.pattern.trim();
    if pattern.is_empty() {
        return PreparedTool::Immediate {
            tool: ToolKind::Glob,
            summary: "glob (empty pattern)".to_string(),
            outcome: ToolOutcome {
                ok: false,
                output: "`pattern` must not be empty".to_string(),
            },
        };
    }

    let matcher = match GlobBuilder::new(pattern).literal_separator(true).build() {
        Ok(glob) => glob.compile_matcher(),
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Glob,
                summary: format!("glob {pattern}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid glob pattern `{pattern}`: {err}"),
                },
            };
        }
    };

    let search_root = match workspace.resolve_existing_dir(input.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Glob,
                summary: format!("glob {pattern}"),
                outcome: ToolOutcome {
                    ok: false,
                    output: err,
                },
            };
        }
    };

    let rel = workspace.display_relative(&search_root);
    let summary = if rel == "." {
        format!("glob {pattern}")
    } else {
        format!("glob {pattern} in {rel}")
    };

    PreparedTool::Search(PreparedSearch {
        tool: ToolKind::Glob,
        summary,
        kind: SearchKind::Glob {
            search_root,
            matcher,
            include_ignored: input.include_ignored,
        },
    })
}

pub(crate) async fn prepare_grep(workspace: &Workspace, arguments_json: &str) -> PreparedTool {
    let input = match serde_json::from_str::<GrepInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return invalid_args(ToolKind::Grep, "grep", err);
        }
    };

    if input.pattern.is_empty() {
        return PreparedTool::Immediate {
            tool: ToolKind::Grep,
            summary: "grep (empty pattern)".to_string(),
            outcome: ToolOutcome {
                ok: false,
                output: "`pattern` must not be empty".to_string(),
            },
        };
    }

    let regex_src = if input.literal {
        regex::escape(&input.pattern)
    } else {
        input.pattern.clone()
    };
    let regex = match RegexBuilder::new(&regex_src)
        .case_insensitive(!input.case_sensitive)
        .size_limit(MAX_REGEX_SIZE_BYTES)
        .build()
    {
        Ok(re) => re,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Grep,
                summary: format!("grep {}", input.pattern),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid regex pattern: {err}"),
                },
            };
        }
    };

    let file_glob = match input
        .glob
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match GlobBuilder::new(raw).literal_separator(true).build() {
            Ok(g) => Some((g.compile_matcher(), raw.contains('/'))),
            Err(err) => {
                return PreparedTool::Immediate {
                    tool: ToolKind::Grep,
                    summary: format!("grep {}", input.pattern),
                    outcome: ToolOutcome {
                        ok: false,
                        output: format!("invalid file glob `{raw}`: {err}"),
                    },
                };
            }
        },
        None => None,
    };

    let target = match workspace
        .resolve_existing_entry(input.path.as_deref())
        .await
    {
        Ok(path) => path,
        Err(err) => {
            return PreparedTool::Immediate {
                tool: ToolKind::Grep,
                summary: format!("grep {}", input.pattern),
                outcome: ToolOutcome {
                    ok: false,
                    output: err,
                },
            };
        }
    };

    let rel = workspace.display_relative(&target);
    let summary = if rel == "." {
        format!("grep {}", input.pattern)
    } else {
        format!("grep {} in {rel}", input.pattern)
    };

    PreparedTool::Search(PreparedSearch {
        tool: ToolKind::Grep,
        summary,
        kind: SearchKind::Grep {
            target,
            regex,
            file_glob,
            include_ignored: input.include_ignored,
        },
    })
}

pub(crate) async fn execute(
    workspace_root: PathBuf,
    task: PreparedSearch,
    cancel: CancellationToken,
) -> ToolOutcome {
    tokio::task::spawn_blocking(move || match task.kind {
        SearchKind::Ls {
            dir,
            include_hidden,
        } => run_ls(&workspace_root, &dir, include_hidden, &cancel),
        SearchKind::Glob {
            search_root,
            matcher,
            include_ignored,
        } => run_glob(
            &workspace_root,
            &search_root,
            &matcher,
            include_ignored,
            &cancel,
        ),
        SearchKind::Grep {
            target,
            regex,
            file_glob,
            include_ignored,
        } => run_grep(
            &workspace_root,
            &target,
            &regex,
            file_glob.as_ref(),
            include_ignored,
            &cancel,
        ),
    })
    .await
    .unwrap_or_else(|_| ToolOutcome {
        ok: false,
        output: "search task terminated unexpectedly".to_string(),
    })
}

/// Lists `.gitignore`-aware workspace-relative file paths sorted with `/` separators,
/// up to `max_entries`, skipping `.git` and symlinks escaping the workspace.
pub async fn list_workspace_files(
    workspace_root: &Path,
    max_entries: usize,
    cancel: CancellationToken,
) -> Result<Vec<String>, AgentError> {
    let workspace = Workspace::new(workspace_root).await?;
    if max_entries == 0 {
        return Ok(Vec::new());
    }
    let root = workspace.root().to_path_buf();

    let files = tokio::task::spawn_blocking(move || {
        let mut results = Vec::new();
        for entry in build_walker(&root, false).build().flatten() {
            if cancel.is_cancelled() || results.len() >= max_entries {
                break;
            }
            let path = entry.path();
            if path == root {
                continue;
            }
            if !is_safe_workspace_regular_file(&root, path, entry.path_is_symlink()) {
                continue;
            }
            results.push(display_relative_posix(&root, path));
        }
        results
    })
    .await
    .map_err(|_| AgentError::SessionPanicked)?;

    Ok(files)
}

fn invalid_args(tool: ToolKind, name: &str, err: serde_json::Error) -> PreparedTool {
    PreparedTool::Immediate {
        tool,
        summary: format!("{name} (invalid arguments)"),
        outcome: ToolOutcome {
            ok: false,
            output: format!("invalid arguments for `{name}`: {err}"),
        },
    }
}

fn build_walker(root: &Path, include_ignored: bool) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .follow_links(false)
        .require_git(false)
        .standard_filters(!include_ignored)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
    builder
}

fn is_safe_workspace_regular_file(workspace_root: &Path, path: &Path, is_symlink: bool) -> bool {
    if is_symlink {
        let Ok(canonical) = fs::canonicalize(path) else {
            return false;
        };
        if !canonical.starts_with(workspace_root) {
            return false;
        }
        return fs::metadata(&canonical).is_ok_and(|meta| meta.is_file());
    }
    path.starts_with(workspace_root) && fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn run_ls(
    workspace_root: &Path,
    dir: &Path,
    include_hidden: bool,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            return ToolOutcome {
                ok: false,
                output: format!("failed to list directory: {err}"),
            };
        }
    };

    let mut entries: Vec<String> = Vec::new();
    for item in read_dir {
        if cancel.is_cancelled() {
            return ToolOutcome {
                ok: false,
                output: "ls cancelled".to_string(),
            };
        }
        let Ok(entry) = item else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() {
            let Ok(canonical) = fs::canonicalize(&path) else {
                continue;
            };
            if !canonical.starts_with(workspace_root) {
                continue;
            }
            if fs::metadata(&canonical).is_ok_and(|m| m.is_dir()) {
                entries.push(format!("{name}/"));
            } else {
                entries.push(name);
            }
        } else if sym_meta.is_dir() {
            entries.push(format!("{name}/"));
        } else {
            entries.push(name);
        }
    }

    entries.sort();

    if entries.is_empty() {
        return ToolOutcome {
            ok: true,
            output: "(empty directory)".to_string(),
        };
    }

    format_bounded_lines(
        &entries,
        MAX_LS_ENTRIES,
        false,
        MAX_SEARCH_OUTPUT_BYTES,
        "entries",
    )
}

fn run_glob(
    workspace_root: &Path,
    search_root: &Path,
    matcher: &GlobMatcher,
    include_ignored: bool,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let mut matches: Vec<String> = Vec::new();
    let mut truncated_by_count = false;

    for entry in build_walker(search_root, include_ignored).build().flatten() {
        if cancel.is_cancelled() {
            return ToolOutcome {
                ok: false,
                output: "glob cancelled".to_string(),
            };
        }
        let path = entry.path();
        if path == search_root {
            continue;
        }
        if !is_safe_workspace_regular_file(workspace_root, path, entry.path_is_symlink()) {
            continue;
        }
        let rel_search = display_relative_posix(search_root, path);
        if matcher.is_match(&rel_search) {
            if matches.len() >= MAX_GLOB_RESULTS {
                truncated_by_count = true;
                break;
            }
            matches.push(display_relative_posix(workspace_root, path));
        }
    }

    if matches.is_empty() {
        return ToolOutcome {
            ok: true,
            output: "(no matching files)".to_string(),
        };
    }

    format_bounded_lines(
        &matches,
        MAX_GLOB_RESULTS,
        truncated_by_count,
        MAX_SEARCH_OUTPUT_BYTES,
        "files",
    )
}

fn run_grep(
    workspace_root: &Path,
    target: &Path,
    regex: &regex::Regex,
    file_glob: Option<&(GlobMatcher, bool)>,
    include_ignored: bool,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let mut output = String::new();
    let mut match_count = 0usize;
    let mut truncated = false;

    let mut scan_file = |file_path: &Path, is_symlink: bool| -> Result<bool, &'static str> {
        if cancel.is_cancelled() {
            return Err("grep cancelled");
        }
        if !is_safe_workspace_regular_file(workspace_root, file_path, is_symlink) {
            return Ok(true);
        }
        let Ok(meta) = fs::metadata(file_path) else {
            return Ok(true);
        };
        if meta.len() > MAX_FILE_READ_BYTES {
            return Ok(true);
        }
        let Ok(bytes) = read_file_bytes_bounded_sync(file_path, MAX_FILE_READ_BYTES) else {
            return Ok(true);
        };
        let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
        if bytes[..sniff_len].contains(&0) {
            return Ok(true);
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Ok(true);
        };

        let rel = display_relative_posix(workspace_root, file_path);
        for (idx, line) in text.lines().enumerate() {
            if idx % 256 == 0 && cancel.is_cancelled() {
                return Err("grep cancelled");
            }
            if !regex.is_match(line) {
                continue;
            }
            if match_count >= MAX_GREP_MATCHES {
                truncated = true;
                return Ok(false);
            }
            let preview = truncate_chars(line, MAX_GREP_LINE_CHARS);
            let formatted = format!("{rel}:{}: {preview}\n", idx + 1);
            if output.len() + formatted.len() > MAX_SEARCH_OUTPUT_BYTES {
                truncated = true;
                return Ok(false);
            }
            output.push_str(&formatted);
            match_count += 1;
        }
        Ok(true)
    };

    if target.is_file() {
        let glob_matches = match file_glob {
            Some((matcher, match_rel_path)) => {
                let candidate = if *match_rel_path {
                    display_relative_posix(workspace_root, target)
                } else {
                    target
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                };
                matcher.is_match(&candidate)
            }
            None => true,
        };
        if glob_matches && let Err(msg) = scan_file(target, false) {
            return ToolOutcome {
                ok: false,
                output: msg.to_string(),
            };
        }
    } else {
        for entry in build_walker(target, include_ignored).build().flatten() {
            if cancel.is_cancelled() {
                return ToolOutcome {
                    ok: false,
                    output: "grep cancelled".to_string(),
                };
            }
            let path = entry.path();
            if path == target {
                continue;
            }
            if let Some((matcher, match_rel_path)) = file_glob {
                let candidate = if *match_rel_path {
                    display_relative_posix(target, path)
                } else {
                    entry.file_name().to_string_lossy().into_owned()
                };
                if !matcher.is_match(&candidate) {
                    continue;
                }
            }
            match scan_file(path, entry.path_is_symlink()) {
                Ok(true) => {}
                Ok(false) => break,
                Err(msg) => {
                    return ToolOutcome {
                        ok: false,
                        output: msg.to_string(),
                    };
                }
            }
        }
    }

    if output.is_empty() {
        return ToolOutcome {
            ok: true,
            output: "(no matches)".to_string(),
        };
    }

    if truncated {
        output.push_str(&format!(
            "[truncated: showing first {match_count} matches within output limits]\n"
        ));
    }

    ToolOutcome { ok: true, output }
}

fn format_bounded_lines(
    items: &[String],
    max_items: usize,
    has_more: bool,
    max_bytes: usize,
    noun: &str,
) -> ToolOutcome {
    let mut output = String::new();
    let mut shown = 0usize;
    let mut truncated_by_bytes = false;

    for item in items.iter().take(max_items) {
        let line = format!("{item}\n");
        if output.len() + line.len() > max_bytes {
            truncated_by_bytes = true;
            break;
        }
        output.push_str(&line);
        shown += 1;
    }

    let truncated_by_count = has_more || items.len() > max_items;
    if truncated_by_bytes && has_more {
        output.push_str(&format!(
            "[truncated: showing first {shown} of {}+ {noun}]\n",
            items.len()
        ));
    } else if truncated_by_bytes || items.len() > max_items {
        output.push_str(&format!(
            "[truncated: showing {shown} of {} {noun}]\n",
            items.len()
        ));
    } else if truncated_by_count {
        output.push_str(&format!("[truncated: showing first {shown} {noun}]\n"));
    }

    ToolOutcome { ok: true, output }
}

fn truncate_chars(line: &str, max_chars: usize) -> String {
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bounded_lines_tracks_count_and_byte_truncation_explicitly() {
        let tricky = vec!["a[truncated:x.rs".to_string(), "b.rs".to_string()];
        let count_only = format_bounded_lines(&tricky, 2, true, 1024, "files");
        assert!(count_only.ok);
        assert!(
            count_only
                .output
                .ends_with("[truncated: showing first 2 files]\n")
        );

        let items = vec![
            "long_name_01.rs".to_string(),
            "long_name_02.rs".to_string(),
            "long_name_03.rs".to_string(),
        ];
        let combined = format_bounded_lines(&items, 3, true, 32, "files");
        assert!(combined.ok);
        assert!(
            combined
                .output
                .ends_with("[truncated: showing first 2 of 3+ files]\n"),
            "got: {}",
            combined.output
        );

        let bytes_only = format_bounded_lines(&items, 3, false, 32, "files");
        assert!(bytes_only.ok);
        assert!(
            bytes_only
                .output
                .ends_with("[truncated: showing 2 of 3 files]\n"),
            "got: {}",
            bytes_only.output
        );
    }
}

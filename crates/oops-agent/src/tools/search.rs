use std::collections::BinaryHeap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use oops_proto::{OopsError, ToolSpec};
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::spill::write_spill_file;
use crate::tools::{
    Tool, ToolCapability, ToolContext, ToolOutput, parse_args, tool_input_schema_json,
};
use crate::workspace::WorkspaceRoot;

const MAX_GLOB_RESULTS: usize = 200;
const MAX_GREP_MATCHES: usize = 200;
const MAX_GREP_BYTES: usize = 32 * 1024;
const MAX_GREP_SPILL_MATCHES: usize = 5_000;
const MAX_GREP_SPILL_BYTES: usize = 1024 * 1024;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GREP_CONTEXT_LINES: usize = 5;
const BINARY_PROBE_BYTES: usize = 4096;

pub(crate) struct GlobTool;
pub(crate) struct GrepTool;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    #[schemars(description = "Glob pattern relative to search root (e.g. '**/*.rs').")]
    pattern: String,
    #[serde(default)]
    #[schemars(description = "Optional subdirectory inside the workspace.")]
    path: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    #[schemars(description = "Regular expression to search for.")]
    pattern: String,
    #[serde(default)]
    #[schemars(description = "Optional file or subdirectory inside the workspace.")]
    path: Option<String>,
    #[serde(default)]
    #[schemars(description = "Optional glob filter for file names/paths (e.g. '*.rs').")]
    glob: Option<String>,
    #[serde(default)]
    #[schemars(description = "Case-insensitive search when true (default false).")]
    case_insensitive: bool,
    #[serde(default)]
    #[schemars(
        description = "Return only matching file paths instead of matching lines when true (default false)."
    )]
    files_only: bool,
    #[serde(default)]
    #[schemars(
        range(max = 5),
        description = "Context lines to include before and after each match (0..=5, default 0; ignored when files_only is true)."
    )]
    context_lines: Option<usize>,
}

#[derive(Clone, Copy)]
struct GrepOptions {
    files_only: bool,
    context_lines: usize,
}

impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description:
                "Find files in the workspace matching a glob pattern, respecting .gitignore.".into(),
            input_schema_json: tool_input_schema_json::<GlobArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::ReadOnly
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: GlobArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            let matcher = match compile_glob(&args.pattern) {
                Ok(m) => m,
                Err(out) => return Ok(out),
            };
            let workspace = ctx.workspace.clone();
            let cancel = ctx.cancel.clone();

            tokio::task::spawn_blocking(move || {
                let search_root = match resolve_search_root(&workspace, args.path.as_deref()) {
                    Ok(p) => p,
                    Err(out) => return Ok(out),
                };

                let mut top_matches: BinaryHeap<String> = BinaryHeap::new();
                let mut truncated = false;

                for entry in build_walker(&search_root).build().flatten() {
                    if cancel.is_cancelled() {
                        return Err(OopsError::Cancelled);
                    }
                    if entry.path_is_symlink() || !entry.file_type().is_some_and(|ft| ft.is_file())
                    {
                        continue;
                    }
                    let path = entry.path();
                    let rel_from_search = path.strip_prefix(&search_root).unwrap_or(path);
                    if matcher.is_match(rel_from_search) {
                        let rel = workspace.display_relative(path);
                        if top_matches.len() < MAX_GLOB_RESULTS {
                            top_matches.push(rel);
                        } else {
                            truncated = true;
                            if let Some(largest) = top_matches.peek()
                                && rel < *largest
                            {
                                top_matches.pop();
                                top_matches.push(rel);
                            }
                        }
                    }
                }

                let matches = top_matches.into_sorted_vec();
                if matches.is_empty() {
                    return Ok(ToolOutput::ok("(no matching files)"));
                }
                let mut out = matches.join("\n");
                if truncated {
                    out.push_str(&format!("\n[truncated at {MAX_GLOB_RESULTS} files]"));
                }
                Ok(ToolOutput::ok(out))
            })
            .await
            .map_err(|err| OopsError::Internal(format!("glob task failed: {err}")))?
        })
    }
}

impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Search UTF-8 text files inside the workspace with a regex pattern, respecting .gitignore."
                .into(),
            input_schema_json: tool_input_schema_json::<GrepArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::ReadOnly
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: GrepArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            if args.pattern.is_empty() {
                return Ok(ToolOutput::err("pattern must not be empty"));
            }
            let regex = match RegexBuilder::new(&args.pattern)
                .case_insensitive(args.case_insensitive)
                .build()
            {
                Ok(r) => r,
                Err(err) => return Ok(ToolOutput::err(format!("invalid regex: {err}"))),
            };
            let glob_filter = match args.glob.as_deref() {
                Some(g) => match compile_glob(g) {
                    Ok(m) => Some(m),
                    Err(out) => return Ok(out),
                },
                None => None,
            };

            let opts = GrepOptions {
                files_only: args.files_only,
                context_lines: if args.files_only {
                    0
                } else {
                    args.context_lines.unwrap_or(0).min(MAX_GREP_CONTEXT_LINES)
                },
            };
            let workspace = ctx.workspace.clone();
            let cancel = ctx.cancel.clone();

            tokio::task::spawn_blocking(move || {
                let target = match args.path.as_deref() {
                    Some(p) => match workspace.resolve_existing(p) {
                        Ok(resolved) => resolved,
                        Err(err) => return Ok(ToolOutput::err(err.to_string())),
                    },
                    None => workspace.path().to_path_buf(),
                };
                let meta = match fs::symlink_metadata(&target) {
                    Ok(m) => m,
                    Err(err) => {
                        return Ok(ToolOutput::err(format!("failed to inspect target: {err}")));
                    }
                };

                let mut acc = GrepAccumulator::default();

                if meta.file_type().is_file() {
                    let allowed = glob_filter
                        .as_ref()
                        .is_none_or(|f| matches_glob_filter(&target, workspace.path(), f));
                    if allowed {
                        grep_file(&target, &workspace, &regex, opts, &mut acc);
                    }
                } else if meta.is_dir() {
                    for entry in build_walker(&target).build().flatten() {
                        if cancel.is_cancelled() {
                            return Err(OopsError::Cancelled);
                        }
                        if entry.path_is_symlink()
                            || !entry.file_type().is_some_and(|ft| ft.is_file())
                        {
                            continue;
                        }
                        let path = entry.path();
                        if let Some(filter) = glob_filter.as_ref()
                            && !matches_glob_filter(path, &target, filter)
                        {
                            continue;
                        }
                        if grep_file(path, &workspace, &regex, opts, &mut acc) {
                            break;
                        }
                    }
                } else {
                    return Ok(ToolOutput::err(
                        "target path is neither a regular file nor a directory",
                    ));
                }

                if acc.preview.is_empty() {
                    return Ok(ToolOutput::ok("(no matches)"));
                }
                if acc.truncated {
                    let spill_note = write_spill_file(
                        &workspace,
                        "grep",
                        acc.spill_buf.as_bytes(),
                        acc.total_bytes,
                        acc.spill_capped,
                    )
                    .map(|report| format!("\n{}", report.format_note("grep output")));
                    let unit = if opts.files_only { "files" } else { "matches" };
                    let footer = format!(
                        "[truncated at {} {unit} / {MAX_GREP_BYTES} bytes]{}",
                        acc.preview_matches,
                        spill_note.as_deref().unwrap_or("")
                    );
                    let budget = MAX_GREP_BYTES.saturating_sub(footer.len());
                    let mut preview = acc.preview;
                    if preview.len() > budget {
                        let cut = preview.floor_char_boundary(budget);
                        preview.truncate(cut);
                        if !preview.ends_with('\n') {
                            preview.push('\n');
                        }
                    }
                    preview.push_str(&footer);
                    return Ok(ToolOutput::ok(preview));
                }
                if acc.preview.ends_with('\n') {
                    acc.preview.pop();
                }
                Ok(ToolOutput::ok(acc.preview))
            })
            .await
            .map_err(|err| OopsError::Internal(format!("grep task failed: {err}")))?
        })
    }
}

fn resolve_search_root(
    workspace: &WorkspaceRoot,
    raw: Option<&str>,
) -> Result<PathBuf, ToolOutput> {
    match raw {
        Some(dir) => match workspace.resolve_existing(dir) {
            Ok(p) if p.is_dir() => Ok(p),
            Ok(_) => Err(ToolOutput::err(format!("`{dir}` is not a directory"))),
            Err(err) => Err(ToolOutput::err(err.to_string())),
        },
        None => Ok(workspace.path().to_path_buf()),
    }
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, ToolOutput> {
    Glob::new(pattern)
        .map(|g| g.compile_matcher())
        .map_err(|err| ToolOutput::err(format!("invalid glob pattern `{pattern}`: {err}")))
}

fn matches_glob_filter(path: &Path, base: &Path, filter: &GlobMatcher) -> bool {
    let rel = path.strip_prefix(base).unwrap_or(path);
    let name_match = path
        .file_name()
        .map(|n| filter.is_match(n))
        .unwrap_or(false);
    filter.is_match(rel) || name_match
}

#[derive(Default)]
struct GrepAccumulator {
    preview: String,
    preview_matches: usize,
    truncated: bool,
    spill_buf: String,
    total_matches: usize,
    total_bytes: usize,
    spill_capped: bool,
}

impl GrepAccumulator {
    fn push_entry(&mut self, row: &str, matches_in_row: usize) -> bool {
        self.total_matches = self.total_matches.saturating_add(matches_in_row);
        self.total_bytes = self.total_bytes.saturating_add(row.len());

        if !self.truncated {
            let preview_full = (matches_in_row > 0 && self.preview_matches >= MAX_GREP_MATCHES)
                || (self.preview.is_empty() && row.len() > MAX_GREP_BYTES)
                || (!self.preview.is_empty() && self.preview.len() + row.len() > MAX_GREP_BYTES);
            if !preview_full {
                self.preview.push_str(row);
                self.preview_matches = self.preview_matches.saturating_add(matches_in_row);
                return false;
            }

            // 首次截断时将已有预览转入溢出缓冲，后续匹配按上限落盘，不丢证据。
            self.spill_buf.push_str(&self.preview);
            if self.preview.is_empty() && row.len() > MAX_GREP_BYTES {
                let cut = row.floor_char_boundary(MAX_GREP_BYTES);
                self.preview.push_str(&row[..cut]);
                if !self.preview.ends_with('\n') {
                    self.preview.push('\n');
                }
                self.preview_matches = self.preview_matches.saturating_add(matches_in_row.max(1));
            }
            self.truncated = true;
        }

        if self.total_matches > MAX_GREP_SPILL_MATCHES
            || self.spill_buf.len().saturating_add(row.len()) > MAX_GREP_SPILL_BYTES
        {
            self.spill_capped = true;
            return true;
        }
        self.spill_buf.push_str(row);
        false
    }
}

fn grep_file(
    file: &Path,
    workspace: &WorkspaceRoot,
    regex: &regex::Regex,
    opts: GrepOptions,
    acc: &mut GrepAccumulator,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(file) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() > MAX_GREP_FILE_BYTES {
        return false;
    }
    let Ok(handle) = fs::File::open(file) else {
        return false;
    };
    let mut bytes = Vec::new();
    if handle
        .take(MAX_GREP_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_GREP_FILE_BYTES
    {
        return false;
    }
    let probe = bytes.len().min(BINARY_PROBE_BYTES);
    if bytes[..probe].contains(&0) {
        return false;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return false;
    };

    let rel = workspace.display_relative(file);
    if opts.files_only {
        if text.lines().any(|line| regex.is_match(line)) {
            let row = format!("{rel}\n");
            return acc.push_entry(&row, 1);
        }
        return false;
    }

    if opts.context_lines == 0 {
        for (idx, line) in text.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            let row = format!("{rel}:{}: {line}\n", idx + 1);
            if acc.push_entry(&row, 1) {
                return true;
            }
        }
        return false;
    }

    let lines: Vec<&str> = text.lines().collect();
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut is_match = vec![false; lines.len()];
    for (idx, &line) in lines.iter().enumerate() {
        if !regex.is_match(line) {
            continue;
        }
        is_match[idx] = true;
        let start = idx.saturating_sub(opts.context_lines);
        let end = (idx + opts.context_lines).min(lines.len() - 1);
        if let Some(last) = hunks.last_mut()
            && start <= last.1 + 1
        {
            last.1 = last.1.max(end);
        } else {
            hunks.push((start, end));
        }
    }

    for (start, end) in hunks {
        let mut need_sep = acc.total_bytes > 0;
        for idx in start..=end {
            let sep = if need_sep {
                need_sep = false;
                "--\n"
            } else {
                ""
            };
            let matched = is_match[idx];
            let mark = if matched { ':' } else { '-' };
            let row = format!("{sep}{rel}{mark}{}{mark} {}\n", idx + 1, lines[idx]);
            if acc.push_entry(&row, usize::from(matched)) {
                return true;
            }
        }
    }
    false
}

fn build_walker(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    // 禁止跟随符号链接、跳过 .git 与工具溢出目录 .oops/outputs，并在非 Git 目录中同样应用 .gitignore。
    builder
        .follow_links(false)
        .hidden(false)
        .require_git(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|e| {
            if e.file_name() == ".git" {
                return false;
            }
            !(e.file_name() == "outputs"
                && e.path()
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|p| p == ".oops"))
        });
    builder
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::test_support::TestDir;

    fn make_ctx(tag: &str) -> (TestDir, ToolContext) {
        let dir = TestDir::new(tag);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        fs::write(dir.join("src/b.txt"), "Beta note\n").unwrap();
        let ctx = dir.tool_context();
        (dir, ctx)
    }

    #[tokio::test]
    async fn glob_finds_matching_files_sorted() {
        let (_dir, ctx) = make_ctx("glob");
        let out = GlobTool
            .execute(r#"{"pattern":"**/*.rs"}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content, "src/a.rs");
    }

    #[tokio::test]
    async fn grep_matches_regex_with_glob_and_case_flag() {
        let (_dir, ctx) = make_ctx("grep");
        let out = GrepTool
            .execute(
                r#"{"pattern":"beta","case_insensitive":true,"glob":"*.rs"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content, "src/a.rs:2: fn beta() {}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glob_and_grep_skip_symlinks_pointing_outside_workspace() {
        use std::os::unix::fs::symlink;

        let base = TestDir::new("search-symlink");
        let ws = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(ws.join("src/ok.rs"), "fn safe() {}\n").unwrap();
        let secret = outside.join("secret.rs");
        fs::write(&secret, "const SECRET_LEAK: &str = \"top-secret\";\n").unwrap();

        symlink(&secret, ws.join("src/leak.rs")).unwrap();
        symlink(&outside, ws.join("ext")).unwrap();

        let ctx = ToolContext {
            workspace: WorkspaceRoot::new(&ws).unwrap(),
            cancel: CancellationToken::new(),
        };

        let glob_out = GlobTool
            .execute(r#"{"pattern":"**/*.rs"}"#, &ctx)
            .await
            .unwrap();
        assert!(!glob_out.is_error);
        assert_eq!(glob_out.content, "src/ok.rs");

        let grep_out = GrepTool
            .execute(r#"{"pattern":"SECRET_LEAK"}"#, &ctx)
            .await
            .unwrap();
        assert!(!grep_out.is_error);
        assert_eq!(grep_out.content, "(no matches)");
    }

    #[tokio::test]
    async fn glob_truncates_deterministically_after_sorting() {
        let (dir, ctx) = make_ctx("glob-sort");
        for i in (0..205).rev() {
            fs::write(dir.join(format!("item_{i:03}.txt")), "x").unwrap();
        }

        let out = GlobTool
            .execute(r#"{"pattern":"item_*.txt"}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        let lines: Vec<&str> = out.content.lines().collect();
        assert_eq!(lines.len(), MAX_GLOB_RESULTS + 1);
        assert_eq!(lines[0], "item_000.txt");
        assert_eq!(lines[MAX_GLOB_RESULTS - 1], "item_199.txt");
        assert!(lines[MAX_GLOB_RESULTS].contains("truncated"));
    }

    #[tokio::test]
    async fn grep_applies_glob_to_single_file_and_respects_gitignore_without_git() {
        let (dir, ctx) = make_ctx("grep-filter");
        fs::write(dir.join(".gitignore"), "ignored.rs\n").unwrap();
        fs::write(dir.join("ignored.rs"), "fn alpha() {}\n").unwrap();

        let excluded = GrepTool
            .execute(
                r#"{"pattern":"alpha","path":"src/a.rs","glob":"*.txt"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!excluded.is_error);
        assert_eq!(excluded.content, "(no matches)");

        let included = GrepTool
            .execute(
                r#"{"pattern":"alpha","path":"src/a.rs","glob":"*.rs"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!included.is_error);
        assert_eq!(included.content, "src/a.rs:1: fn alpha() {}");

        let ignored = GrepTool
            .execute(r#"{"pattern":"alpha"}"#, &ctx)
            .await
            .unwrap();
        assert!(!ignored.is_error);
        assert_eq!(ignored.content, "src/a.rs:1: fn alpha() {}");
    }

    #[tokio::test]
    async fn grep_truncates_oversized_first_utf8_line() {
        let (dir, ctx) = make_ctx("grep-huge-line");
        let huge = format!("needle {}", "中".repeat(20_000));
        fs::write(dir.join("minified.txt"), huge).unwrap();

        let out = GrepTool
            .execute(r#"{"pattern":"needle","path":"minified.txt"}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("truncated"));
        assert!(out.content.len() <= MAX_GREP_BYTES + 128);
    }

    #[tokio::test]
    async fn grep_spills_overflow_matches_and_walker_skips_spill_dir() {
        let (dir, ctx) = make_ctx("grep-spill");
        let lines: String = (1..=250).map(|i| format!("hit MATCH_{i:03}\n")).collect();
        fs::write(dir.join("many.txt"), lines).unwrap();

        let out = GrepTool
            .execute(r#"{"pattern":"MATCH_"}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("truncated"));
        assert!(!out.content.contains("MATCH_240"));
        assert!(out.content.contains(".oops/outputs/grep-"));

        let spill_path = out
            .content
            .split_whitespace()
            .find(|tok| tok.starts_with(".oops/outputs/grep-"))
            .expect("spill path should be reported");
        let full = fs::read_to_string(dir.join(spill_path)).unwrap();
        assert!(full.contains("MATCH_240"));

        // 溢出目录中的日志文件不应污染后续 grep/glob 搜索结果。
        let rerun = GrepTool
            .execute(r#"{"pattern":"MATCH_240"}"#, &ctx)
            .await
            .unwrap();
        assert!(!rerun.is_error);
        assert_eq!(rerun.content, "many.txt:240: hit MATCH_240");

        // 超过 MAX_GREP_SPILL_MATCHES (5000) 提前截断时，提示语严禁谎称 [full grep output ...]。
        let huge_lines: String = (1..=5_010).map(|i| format!("cap CAP_{i:04}\n")).collect();
        fs::write(dir.join("capped.txt"), huge_lines).unwrap();
        let capped_out = GrepTool
            .execute(r#"{"pattern":"CAP_"}"#, &ctx)
            .await
            .unwrap();
        assert!(!capped_out.is_error);
        assert!(
            !capped_out.content.contains("[full grep output"),
            "must not claim full grep output when spill_capped: {}",
            capped_out.content
        );
        assert!(capped_out.content.contains("[grep output: first"));
    }

    #[tokio::test]
    async fn grep_supports_files_only_and_merged_context_hunks() {
        let (dir, ctx) = make_ctx("grep-ctx");
        fs::write(
            dir.join("src/c.rs"),
            "line1\nhit_one\nline3\nhit_two\nline5\nline6\nline7\nhit_three\nline9\n",
        )
        .unwrap();

        let files_only = GrepTool
            .execute(
                r#"{"pattern":"beta|hit_","case_insensitive":true,"files_only":true}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!files_only.is_error);
        assert_eq!(files_only.content, "src/a.rs\nsrc/b.txt\nsrc/c.rs");

        let ctx_out = GrepTool
            .execute(
                r#"{"pattern":"hit_","path":"src/c.rs","context_lines":1}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!ctx_out.is_error);
        assert_eq!(
            ctx_out.content,
            "src/c.rs-1- line1\nsrc/c.rs:2: hit_one\nsrc/c.rs-3- line3\nsrc/c.rs:4: hit_two\nsrc/c.rs-5- line5\n--\nsrc/c.rs-7- line7\nsrc/c.rs:8: hit_three\nsrc/c.rs-9- line9"
        );
    }
}

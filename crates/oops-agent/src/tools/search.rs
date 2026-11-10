use std::fs;
use std::path::PathBuf;

use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use oops_proto::{OopsError, ToolSpec};
use regex::RegexBuilder;
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::{Tool, ToolContext, ToolOutput, parse_args};
use crate::workspace::WorkspaceRoot;

const MAX_GLOB_RESULTS: usize = 200;
const MAX_GREP_MATCHES: usize = 200;
const MAX_GREP_BYTES: usize = 32 * 1024;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 4096;

pub struct GlobTool;
pub struct GrepTool;

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    case_insensitive: bool,
}

impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "Find files in the workspace matching a glob pattern, respecting .gitignore."
                .into(),
            input_schema_json: r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern relative to search root (e.g. '**/*.rs')."},"path":{"type":"string","description":"Optional subdirectory inside the workspace."}},"required":["pattern"],"additionalProperties":false}"#
                .into(),
        }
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
            let search_root = match resolve_search_root(&ctx.workspace, args.path.as_deref()) {
                Ok(p) => p,
                Err(out) => return Ok(out),
            };
            let matcher = match compile_glob(&args.pattern) {
                Ok(m) => m,
                Err(out) => return Ok(out),
            };

            let mut matches = Vec::new();
            let mut truncated = false;

            for entry in build_walker(&search_root).build().flatten() {
                if ctx.cancel.is_cancelled() {
                    return Err(OopsError::Cancelled);
                }
                if entry.path_is_symlink() || !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let path = entry.path();
                let rel_from_search = path.strip_prefix(&search_root).unwrap_or(path);
                if matcher.is_match(rel_from_search) {
                    if matches.len() >= MAX_GLOB_RESULTS {
                        truncated = true;
                        break;
                    }
                    matches.push(ctx.workspace.display_relative(path));
                }
            }

            matches.sort();
            if matches.is_empty() {
                return Ok(ToolOutput::ok("(no matching files)"));
            }
            let mut out = matches.join("\n");
            if truncated {
                out.push_str(&format!("\n[truncated at {MAX_GLOB_RESULTS} files]"));
            }
            Ok(ToolOutput::ok(out))
        })
    }
}

impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Search UTF-8 text files inside the workspace with a regex pattern, respecting .gitignore."
                .into(),
            input_schema_json: r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Regular expression to search for."},"path":{"type":"string","description":"Optional file or subdirectory inside the workspace."},"glob":{"type":"string","description":"Optional glob filter for file names/paths (e.g. '*.rs')."},"case_insensitive":{"type":"boolean","description":"Case-insensitive search when true."}},"required":["pattern"],"additionalProperties":false}"#
                .into(),
        }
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

            let target = match args.path.as_deref() {
                Some(p) => match ctx.workspace.resolve_existing(p) {
                    Ok(resolved) => resolved,
                    Err(err) => return Ok(ToolOutput::err(err.to_string())),
                },
                None => ctx.workspace.path().to_path_buf(),
            };

            let mut out = String::new();
            let mut match_count = 0usize;
            let mut truncated = false;

            let files: Vec<PathBuf> = if fs::symlink_metadata(&target)
                .is_ok_and(|m| m.file_type().is_file())
            {
                vec![target]
            } else {
                let mut collected = Vec::new();
                for entry in build_walker(&target).build().flatten() {
                    if ctx.cancel.is_cancelled() {
                        return Err(OopsError::Cancelled);
                    }
                    if entry.path_is_symlink() || !entry.file_type().is_some_and(|ft| ft.is_file())
                    {
                        continue;
                    }
                    let path = entry.path();
                    if let Some(filter) = glob_filter.as_ref() {
                        let rel = path.strip_prefix(&target).unwrap_or(path);
                        let name_match = path
                            .file_name()
                            .map(|n| filter.is_match(n))
                            .unwrap_or(false);
                        if !filter.is_match(rel) && !name_match {
                            continue;
                        }
                    }
                    collected.push(path.to_path_buf());
                }
                collected.sort();
                collected
            };

            'outer: for file in files {
                if ctx.cancel.is_cancelled() {
                    return Err(OopsError::Cancelled);
                }
                let Ok(meta) = fs::symlink_metadata(&file) else {
                    continue;
                };
                if !meta.file_type().is_file() || meta.len() > MAX_GREP_FILE_BYTES {
                    continue;
                }
                let Ok(bytes) = fs::read(&file) else {
                    continue;
                };
                let probe = bytes.len().min(BINARY_PROBE_BYTES);
                if bytes[..probe].contains(&0) {
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };

                let rel = ctx.workspace.display_relative(&file);
                for (idx, line) in text.lines().enumerate() {
                    if !regex.is_match(line) {
                        continue;
                    }
                    let row = format!("{rel}:{}: {line}\n", idx + 1);
                    if match_count >= MAX_GREP_MATCHES
                        || (!out.is_empty() && out.len() + row.len() > MAX_GREP_BYTES)
                    {
                        truncated = true;
                        break 'outer;
                    }
                    out.push_str(&row);
                    match_count += 1;
                }
            }

            if out.is_empty() {
                return Ok(ToolOutput::ok("(no matches)"));
            }
            if truncated {
                out.push_str(&format!(
                    "[truncated at {match_count} matches / {MAX_GREP_BYTES} bytes]"
                ));
            } else if out.ends_with('\n') {
                out.pop();
            }
            Ok(ToolOutput::ok(out))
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

fn build_walker(root: &std::path::Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    // 禁止跟随符号链接，避免遍历逃出工作区边界。
    builder
        .follow_links(false)
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git");
    builder
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use tokio_util::sync::CancellationToken;

    use super::*;

    fn make_ctx(tag: &str) -> (PathBuf, ToolContext) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-search-{tag}-{nanos}"));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        fs::write(dir.join("src/b.txt"), "Beta note\n").unwrap();
        let workspace = WorkspaceRoot::new(&dir).unwrap();
        (
            dir,
            ToolContext {
                workspace,
                cancel: CancellationToken::new(),
            },
        )
    }

    #[tokio::test]
    async fn glob_finds_matching_files_sorted() {
        let (dir, ctx) = make_ctx("glob");
        let out = GlobTool
            .execute(r#"{"pattern":"**/*.rs"}"#, &ctx)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content, "src/a.rs");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_matches_regex_with_glob_and_case_flag() {
        let (dir, ctx) = make_ctx("grep");
        let out = GrepTool
            .execute(
                r#"{"pattern":"beta","case_insensitive":true,"glob":"*.rs"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content, "src/a.rs:2: fn beta() {}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glob_and_grep_skip_symlinks_pointing_outside_workspace() {
        use std::os::unix::fs::symlink;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("oops-search-symlink-{nanos}"));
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

        let _ = fs::remove_dir_all(&base);
    }
}

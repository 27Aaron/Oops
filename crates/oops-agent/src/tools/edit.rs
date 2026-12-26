use oops_proto::{ApprovalPreview, OopsError, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::llm::BoxFuture;
use crate::tools::{
    BoundedRead, MAX_PREVIEW_DIFF_BYTES, MAX_PREVIEW_FILE_BYTES, Tool, ToolCapability, ToolContext,
    ToolInspection, ToolOutput, atomic_write_file, parse_args, read_regular_file_bounded,
    render_unified_diff, tool_input_schema_json, truncate_generic,
};
use crate::workspace::WorkspaceRoot;

const MAX_DIFF_BYTES: usize = 32 * 1024;
const MAX_EDIT_FILE_BYTES: u64 = 10 * 1024 * 1024;
const DIAGNOSTIC_PREVIEW_CHARS: usize = 96;
const MIN_CLOSEST_PREFIX_CHARS: usize = 12;
const MAX_MATCH_CANDIDATES: usize = 64;
const MAX_REPORTED_AMBIGUOUS_LINES: usize = 5;

pub(crate) struct EditTool;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    #[schemars(description = "Relative or workspace-contained path to edit.")]
    path: String,
    #[schemars(description = "Exact text to replace.")]
    old_string: String,
    #[schemars(description = "Replacement text.")]
    new_string: String,
    #[serde(default)]
    #[schemars(description = "Replace every occurrence when true (default false).")]
    replace_all: bool,
}

impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace an exact string inside a workspace file and return a unified diff. Fails if old_string is missing or ambiguous unless replace_all is true."
                .into(),
            input_schema_json: tool_input_schema_json::<EditArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::FileEdit
    }

    fn inspect(
        &self,
        input_json: &str,
        workspace: &WorkspaceRoot,
        build_preview: bool,
    ) -> ToolInspection {
        let Ok(args) = serde_json::from_str::<EditArgs>(input_json) else {
            return if build_preview {
                ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(input_json),
                })
            } else {
                ToolInspection::Safe
            };
        };
        let resolved = match workspace.resolve_existing(&args.path) {
            Ok(path) => path,
            Err(OopsError::PermissionDenied(reason)) => {
                return ToolInspection::WorkspaceEscape(reason);
            }
            Err(_) => {
                return if build_preview {
                    ToolInspection::Preview(ApprovalPreview::Generic {
                        summary: truncate_generic(&format!("edit {}", args.path)),
                    })
                } else {
                    ToolInspection::Safe
                };
            }
        };
        if !build_preview {
            return ToolInspection::Safe;
        }
        let rel = workspace.display_relative(&resolved);
        let original = match read_regular_file_bounded(&resolved, MAX_PREVIEW_FILE_BYTES) {
            BoundedRead::Text(text) => text,
            BoundedRead::IsDir | BoundedRead::NotRegularFile => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!("edit {rel}: target is not a regular file")),
                });
            }
            BoundedRead::TooLarge(len) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "edit {rel}: file exceeds preview limit ({len} bytes)"
                    )),
                });
            }
            BoundedRead::Binary(len) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!(
                        "edit {rel}: target is binary/non-UTF-8 ({len} bytes)"
                    )),
                });
            }
            BoundedRead::NotFound | BoundedRead::IoError(_) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!("edit {rel}")),
                });
            }
        };

        if args.old_string.is_empty() {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: old_string is empty (edit will fail)"
                )),
            });
        }
        if args.old_string == args.new_string {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: new_string equals old_string (edit will fail)"
                )),
            });
        }
        let match_count = original.matches(&args.old_string).count();
        if match_count == 0 {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: old_string not found (edit will fail)"
                )),
            });
        }
        if !args.replace_all && match_count > 1 {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: conflict - old_string matched {match_count} times with replace_all=false (edit will fail)"
                )),
            });
        }
        let replace_count = if args.replace_all { match_count } else { 1 };
        let Some(expanded_len) = checked_replaced_len(
            original.len(),
            args.old_string.len(),
            args.new_string.len(),
            replace_count,
        ) else {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: replacement overflows preview limit"
                )),
            });
        };
        if expanded_len as u64 > MAX_PREVIEW_FILE_BYTES {
            return ToolInspection::Preview(ApprovalPreview::Generic {
                summary: truncate_generic(&format!(
                    "edit {rel}: replacement result ({expanded_len} bytes) exceeds preview limit ({MAX_PREVIEW_FILE_BYTES} bytes)"
                )),
            });
        }

        let updated = if args.replace_all {
            original.replace(&args.old_string, &args.new_string)
        } else {
            original.replacen(&args.old_string, &args.new_string, 1)
        };
        ToolInspection::Preview(ApprovalPreview::Diff {
            path: rel.clone(),
            unified_diff: render_unified_diff(&original, &updated, &rel, MAX_PREVIEW_DIFF_BYTES),
        })
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: EditArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };
            if args.old_string.is_empty() {
                return Ok(ToolOutput::err("old_string must not be empty"));
            }
            if args.old_string == args.new_string {
                return Ok(ToolOutput::err("new_string must differ from old_string"));
            }

            let workspace = ctx.workspace.clone();
            tokio::task::spawn_blocking(move || {
                let target = match workspace.resolve_existing(&args.path) {
                    Ok(p) => p,
                    Err(err) => return Ok(ToolOutput::err(err.to_string())),
                };
                let rel = workspace.display_relative(&target);

                let original = match read_regular_file_bounded(&target, MAX_EDIT_FILE_BYTES) {
                    BoundedRead::Text(text) => text,
                    BoundedRead::IsDir => {
                        return Ok(ToolOutput::err(format!(
                            "`{rel}` is a directory, not a file"
                        )));
                    }
                    BoundedRead::NotRegularFile => {
                        return Ok(ToolOutput::err(format!("`{rel}` is not a regular file")));
                    }
                    BoundedRead::TooLarge(_) => {
                        return Ok(ToolOutput::err(format!(
                            "`{rel}` exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
                        )));
                    }
                    BoundedRead::Binary(_) => {
                        return Ok(ToolOutput::err(format!(
                            "`{rel}` is not valid UTF-8 text"
                        )));
                    }
                    BoundedRead::NotFound => {
                        return Ok(ToolOutput::err(format!("failed to read `{rel}`: not found")));
                    }
                    BoundedRead::IoError(err) => {
                        return Ok(ToolOutput::err(format!("failed to read `{rel}`: {err}")));
                    }
                };

                let count = original.matches(&args.old_string).count();
                if count == 0 {
                    let hint = describe_missing_old_string(&original, &args.old_string);
                    return Ok(ToolOutput::err(format!(
                        "old_string not found in `{rel}`{hint}"
                    )));
                }
                if count > 1 && !args.replace_all {
                    let lines_hint = describe_ambiguous_lines(&original, &args.old_string, count);
                    return Ok(ToolOutput::err(format!(
                        "old_string matched {count} times in `{rel}`{lines_hint}; provide more surrounding context or set replace_all=true"
                    )));
                }

                let replace_count = if args.replace_all { count } else { 1 };
                let Some(expanded_len) = checked_replaced_len(
                    original.len(),
                    args.old_string.len(),
                    args.new_string.len(),
                    replace_count,
                ) else {
                    return Ok(ToolOutput::err(format!(
                        "`{rel}` edit result exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
                    )));
                };
                if expanded_len as u64 > MAX_EDIT_FILE_BYTES {
                    return Ok(ToolOutput::err(format!(
                        "`{rel}` edit result ({expanded_len} bytes) exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
                    )));
                }

                let updated = if args.replace_all {
                    original.replace(&args.old_string, &args.new_string)
                } else {
                    original.replacen(&args.old_string, &args.new_string, 1)
                };

                if let Err(err) = atomic_write_file(&target, updated.as_bytes()) {
                    return Ok(ToolOutput::err(format!("failed to write `{rel}`: {err}")));
                }

                Ok(ToolOutput::ok(render_unified_diff(
                    &original,
                    &updated,
                    &rel,
                    MAX_DIFF_BYTES,
                )))
            })
            .await
            .map_err(|err| OopsError::Internal(format!("edit task failed: {err}")))?
        })
    }
}

fn checked_replaced_len(
    original_len: usize,
    old_len: usize,
    new_len: usize,
    replace_count: usize,
) -> Option<usize> {
    let removed = replace_count.checked_mul(old_len)?;
    let added = replace_count.checked_mul(new_len)?;
    original_len.checked_sub(removed)?.checked_add(added)
}

fn single_line_preview(text: &str, max_chars: usize) -> String {
    let mut preview = String::with_capacity(text.len().min(max_chars));
    for (idx, ch) in text.chars().enumerate() {
        if idx == max_chars {
            preview.push_str("...");
            return preview;
        }
        preview.push(if ch.is_control() { ' ' } else { ch });
    }
    preview
}

fn line_number_at_byte(content: &str, byte_index: usize) -> usize {
    content[..byte_index]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1
}

/// 精确定位 `old_string` 匹配失败时的最近行号与首个差异点，避免模型整文件盲目重读。
fn describe_missing_old_string(content: &str, old_string: &str) -> String {
    let file_lines: Vec<&str> = content.lines().collect();
    if file_lines.is_empty() {
        return "; target file is empty".to_owned();
    }

    let old_lines: Vec<&str> = old_string.lines().collect();
    let Some(&first) = old_lines.first() else {
        return String::new();
    };

    let mut exact_starts = Vec::new();
    let mut trailing_ws_start = None;
    let mut trimmed_ws_start = None;
    let mut trimmed_contains_start = None;
    let first_trimmed = first.trim();

    for (idx, &line) in file_lines.iter().enumerate() {
        if line == first {
            if exact_starts.len() < MAX_MATCH_CANDIDATES {
                exact_starts.push(idx);
            }
            continue;
        }
        if trailing_ws_start.is_none() && line.trim_end() == first.trim_end() {
            trailing_ws_start = Some(idx);
        }
        if trimmed_ws_start.is_none() && !first_trimmed.is_empty() && line.trim() == first_trimmed {
            trimmed_ws_start = Some(idx);
        }
        if old_lines.len() == 1
            && trimmed_contains_start.is_none()
            && !first_trimmed.is_empty()
            && line.contains(first_trimmed)
        {
            trimmed_contains_start = Some(idx);
        }
    }

    if !exact_starts.is_empty() {
        // 遍历全部首行命中候选，汇报连续匹配行数最长的那一处作为首个分歧点。
        let mut best: Option<(usize, usize, Option<String>)> = None;
        for start in exact_starts {
            let divergence = first_line_divergence(&file_lines, &old_lines, start);
            let matched = divergence
                .as_ref()
                .map_or(old_lines.len(), |(offset, _)| *offset);
            if best
                .as_ref()
                .is_none_or(|(best_matched, _, _)| matched > *best_matched)
            {
                best = Some((matched, start, divergence.map(|(_, clause)| clause)));
            }
        }
        if let Some((_, start, divergence)) = best {
            return match divergence {
                Some(clause) => format!("; first line matches at line {}, but {clause}", start + 1),
                None => format!(
                    "; all {} line(s) match starting at line {}, but line endings differ (CRLF vs LF)",
                    old_lines.len(),
                    start + 1
                ),
            };
        }
    }

    if let Some(idx) = trailing_ws_start {
        return format!(
            "; line {} matches first line except trailing whitespace",
            idx + 1
        );
    }
    if let Some(idx) = trimmed_ws_start {
        return format!(
            "; line {} matches first line except leading/trailing whitespace",
            idx + 1
        );
    }
    if let Some(idx) = trimmed_contains_start {
        return format!(
            "; line {} contains the trimmed text: \"{}\"",
            idx + 1,
            single_line_preview(file_lines[idx], DIAGNOSTIC_PREVIEW_CHARS),
        );
    }

    match closest_line_by_prefix(&file_lines, first) {
        Some((idx, line)) => format!(
            "; closest line is line {}: \"{}\"",
            idx + 1,
            single_line_preview(line, DIAGNOSTIC_PREVIEW_CHARS),
        ),
        None => String::new(),
    }
}

fn first_line_divergence(
    file_lines: &[&str],
    old_lines: &[&str],
    start: usize,
) -> Option<(usize, String)> {
    for (offset, &expected) in old_lines.iter().enumerate().skip(1) {
        match file_lines.get(start + offset) {
            Some(&actual) if actual == expected => {}
            Some(&actual) => {
                return Some((
                    offset,
                    format!(
                        "line {} differs: expected \"{}\", found \"{}\"",
                        start + offset + 1,
                        single_line_preview(expected, DIAGNOSTIC_PREVIEW_CHARS),
                        single_line_preview(actual, DIAGNOSTIC_PREVIEW_CHARS),
                    ),
                ));
            }
            None => {
                return Some((
                    offset,
                    format!(
                        "old_string extends past end of file ({} line(s))",
                        file_lines.len()
                    ),
                ));
            }
        }
    }
    None
}

fn closest_line_by_prefix<'a>(file_lines: &[&'a str], first: &str) -> Option<(usize, &'a str)> {
    let target = first.trim();
    let mut best: Option<(usize, &'a str, usize)> = None;
    for (idx, &line) in file_lines.iter().enumerate() {
        let shared = target
            .chars()
            .zip(line.trim().chars())
            .take_while(|(a, b)| a == b)
            .count();
        if shared < MIN_CLOSEST_PREFIX_CHARS {
            continue;
        }
        if best.is_none_or(|(_, _, best_shared)| shared > best_shared) {
            best = Some((idx, line, shared));
        }
    }
    best.map(|(idx, line, _)| (idx, line))
}

fn describe_ambiguous_lines(content: &str, old_string: &str, total_count: usize) -> String {
    let lines: Vec<String> = content
        .match_indices(old_string)
        .take(MAX_REPORTED_AMBIGUOUS_LINES)
        .map(|(byte_idx, _)| line_number_at_byte(content, byte_idx).to_string())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let suffix = if total_count > MAX_REPORTED_AMBIGUOUS_LINES {
        ", ..."
    } else {
        ""
    };
    format!(" (lines {}{suffix})", lines.join(", "))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::TestDir;

    fn make_ctx(tag: &str) -> (TestDir, ToolContext) {
        let dir = TestDir::new(tag);
        let ctx = dir.tool_context();
        (dir, ctx)
    }

    #[tokio::test]
    async fn replaces_exact_unique_match_and_returns_diff() {
        let (dir, ctx) = make_ctx("unique");
        fs::write(
            dir.join("lib.rs"),
            "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        )
        .unwrap();

        let out = EditTool
            .execute(
                r#"{"path":"lib.rs","old_string":"a - b","new_string":"a + b"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("-    a - b"));
        assert!(out.content.contains("+    a + b"));
        assert!(
            fs::read_to_string(dir.join("lib.rs"))
                .unwrap()
                .contains("a + b")
        );
    }

    #[tokio::test]
    async fn rejects_missing_or_ambiguous_unless_replace_all() {
        let (dir, ctx) = make_ctx("ambiguous");
        fs::write(dir.join("a.txt"), "foo\nbar\nfoo\n").unwrap();

        let missing = EditTool
            .execute(
                r#"{"path":"a.txt","old_string":"baz","new_string":"qux"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(missing.is_error);

        let ambiguous = EditTool
            .execute(
                r#"{"path":"a.txt","old_string":"foo","new_string":"baz"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(ambiguous.is_error);
        assert!(ambiguous.content.contains("matched 2 times"));
        assert!(ambiguous.content.contains("(lines 1, 3)"));

        let all = EditTool
            .execute(
                r#"{"path":"a.txt","old_string":"foo","new_string":"baz","replace_all":true}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!all.is_error);
        assert_eq!(
            fs::read_to_string(dir.join("a.txt")).unwrap(),
            "baz\nbar\nbaz\n"
        );
    }

    #[tokio::test]
    async fn truncates_large_utf8_diff_safely() {
        let (dir, ctx) = make_ctx("huge-diff");
        let original = "旧行".repeat(12_000);
        let replacement = "新行".repeat(12_000);
        fs::write(dir.join("big.txt"), &original).unwrap();

        let input = serde_json::json!({
            "path": "big.txt",
            "old_string": original,
            "new_string": replacement,
        })
        .to_string();
        let out = EditTool.execute(&input, &ctx).await.unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("truncated: diff exceeded"));
        assert!(out.content.len() <= MAX_DIFF_BYTES + 128);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_fifo_without_blocking() {
        let (dir, ctx) = make_ctx("fifo");
        let fifo = dir.join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let out = EditTool
            .execute(
                r#"{"path":"pipe.fifo","old_string":"a","new_string":"b"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not a regular file"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_edit_preserves_permissions_and_cleans_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, ctx) = make_ctx("perms");
        let script = dir.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let out = EditTool
            .execute(
                r#"{"path":"run.sh","old_string":"old","new_string":"new"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            "#!/bin/sh\necho new\n"
        );
        let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".oops-tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn rejects_replace_all_memory_amplification_in_inspect_and_execute() {
        let (dir, ctx) = make_ctx("amplify");
        fs::write(dir.join("seed.txt"), "a".repeat(5_000)).unwrap();

        let inspect_input = serde_json::json!({
            "path": "seed.txt",
            "old_string": "a",
            "new_string": "x".repeat(200),
            "replace_all": true,
        })
        .to_string();
        let inspection = EditTool.inspect(&inspect_input, &ctx.workspace, true);
        assert!(
            matches!(
                inspection,
                ToolInspection::Preview(ApprovalPreview::Generic { ref summary })
                    if summary.contains("preview limit")
            ),
            "inspect should refuse >256KiB replace_all expansion, got: {inspection:?}"
        );

        let exec_input = serde_json::json!({
            "path": "seed.txt",
            "old_string": "a",
            "new_string": "x".repeat(3_000),
            "replace_all": true,
        })
        .to_string();
        let out = EditTool.execute(&exec_input, &ctx).await.unwrap();
        assert!(out.is_error, "execute should reject >10MiB expansion");
        assert!(out.content.contains("exceeds maximum editable file size"));
        assert_eq!(fs::metadata(dir.join("seed.txt")).unwrap().len(), 5_000);
    }

    #[tokio::test]
    async fn reports_first_diverging_line_when_multiline_old_string_mismatches() {
        let (dir, ctx) = make_ctx("diag-diverge");
        fs::write(
            dir.join("main.rs"),
            "fn demo() {\n    let a = 1;\n    let b = 2;\n}\nfn demo() {\n    let a = 1;\n    let b = 99;\n}\n",
        )
        .unwrap();

        let input = serde_json::json!({
            "path": "main.rs",
            "old_string": "fn demo() {\n    let a = 1;\n    let b = 42;\n}",
            "new_string": "fn demo() {}",
        })
        .to_string();
        let out = EditTool.execute(&input, &ctx).await.unwrap();
        assert!(out.is_error);
        assert!(
            out.content.contains("first line matches at line 1"),
            "got: {}",
            out.content
        );
        assert!(
            out.content.contains("line 3 differs"),
            "got: {}",
            out.content
        );
        assert!(
            out.content.contains("expected \"    let b = 42;\""),
            "got: {}",
            out.content
        );
        assert!(
            out.content.contains("found \"    let b = 2;\""),
            "got: {}",
            out.content
        );
    }

    #[tokio::test]
    async fn reports_crlf_whitespace_and_closest_prefix_diagnostics() {
        let (dir, ctx) = make_ctx("diag-hints");

        fs::write(dir.join("crlf.txt"), "alpha\r\nbeta\r\n").unwrap();
        let crlf_out = EditTool
            .execute(
                r#"{"path":"crlf.txt","old_string":"alpha\nbeta","new_string":"gamma"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(crlf_out.is_error);
        assert!(
            crlf_out
                .content
                .contains("line endings differ (CRLF vs LF)"),
            "got: {}",
            crlf_out.content
        );

        fs::write(dir.join("ws.txt"), "    fn compute_value() {}\n").unwrap();
        let ws_out = EditTool
            .execute(
                r#"{"path":"ws.txt","old_string":"\tfn compute_value() {}","new_string":"    fn x() {}"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(ws_out.is_error);
        assert!(
            ws_out
                .content
                .contains("line 1 matches first line except leading/trailing whitespace"),
            "got: {}",
            ws_out.content
        );

        fs::write(
            dir.join("prefix.txt"),
            "fn calculate_total_price(items: usize) -> usize { items }\n",
        )
        .unwrap();
        let prefix_out = EditTool
            .execute(
                r#"{"path":"prefix.txt","old_string":"fn calculate_total_price(count: u32)","new_string":"fn x()"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(prefix_out.is_error);
        assert!(
            prefix_out.content.contains("closest line is line 1:"),
            "got: {}",
            prefix_out.content
        );
    }

    #[tokio::test]
    async fn caps_reported_ambiguous_match_lines() {
        let (dir, ctx) = make_ctx("diag-ambig-cap");
        fs::write(dir.join("many.txt"), "dup\ndup\ndup\ndup\ndup\ndup\ndup\n").unwrap();

        let out = EditTool
            .execute(
                r#"{"path":"many.txt","old_string":"dup","new_string":"one"}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(
            out.content
                .contains("matched 7 times in `many.txt` (lines 1, 2, 3, 4, 5, ...)"),
            "got: {}",
            out.content
        );
    }
}

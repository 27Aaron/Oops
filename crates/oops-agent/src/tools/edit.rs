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
const MAX_EDIT_OPERATIONS: usize = 64;
const DIAGNOSTIC_PREVIEW_CHARS: usize = 96;
const MIN_CLOSEST_PREFIX_CHARS: usize = 12;
const MAX_MATCH_CANDIDATES: usize = 64;
const MAX_REPORTED_AMBIGUOUS_LINES: usize = 5;

pub(crate) struct EditTool;

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditItem {
    #[schemars(description = "Exact text to replace.")]
    old_string: String,
    #[schemars(description = "Replacement text.")]
    new_string: String,
    #[serde(default)]
    #[schemars(description = "Replace every occurrence when true (default false).")]
    replace_all: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    #[schemars(description = "Relative or workspace-contained path to edit.")]
    path: String,
    #[serde(default)]
    #[schemars(
        description = "Exact text to replace for a single edit (mutually exclusive with edits)."
    )]
    old_string: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Replacement text for a single edit (mutually exclusive with edits)."
    )]
    new_string: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Replace every occurrence for a single edit when true (default false)."
    )]
    replace_all: bool,
    #[serde(default)]
    #[schemars(
        description = "Ordered list of replacements to apply atomically to the same file (1..=64 items; mutually exclusive with top-level old_string/new_string)."
    )]
    edits: Option<Vec<EditItem>>,
}

impl EditArgs {
    fn into_operations(self) -> Result<(String, Vec<EditItem>), String> {
        match self.edits {
            Some(items) => {
                if self.old_string.is_some() || self.new_string.is_some() || self.replace_all {
                    return Err(
                        "cannot combine `edits` with top-level `old_string`, `new_string`, or `replace_all`"
                            .to_owned(),
                    );
                }
                if items.is_empty() {
                    return Err("`edits` must not be empty".to_owned());
                }
                if items.len() > MAX_EDIT_OPERATIONS {
                    return Err(format!(
                        "`edits` exceeds maximum of {MAX_EDIT_OPERATIONS} operations (got {})",
                        items.len()
                    ));
                }
                Ok((self.path, items))
            }
            None => match (self.old_string, self.new_string) {
                (Some(old_string), Some(new_string)) => Ok((
                    self.path,
                    vec![EditItem {
                        old_string,
                        new_string,
                        replace_all: self.replace_all,
                    }],
                )),
                _ => Err("provide either (`old_string` and `new_string`) or `edits`".to_owned()),
            },
        }
    }
}

impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace exact string(s) inside a workspace file atomically and return a unified diff. Pass either (old_string, new_string) for one replacement or edits for multiple ordered replacements on the same file. Fails without modifying the file if any old_string is missing or ambiguous unless replace_all is true."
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
        // 先校验工作区边界，确保任何非法编辑参数也无法绕过越界硬拦截。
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
        let ops = match args.into_operations() {
            Ok((_, ops)) => ops,
            Err(reason) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&format!("edit {rel}: {reason} (edit will fail)")),
                });
            }
        };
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

        let updated = match apply_preview_operations(&original, &ops, &rel) {
            Ok(text) => text,
            Err(summary) => {
                return ToolInspection::Preview(ApprovalPreview::Generic {
                    summary: truncate_generic(&summary),
                });
            }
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
            let (path, ops) = match args.into_operations() {
                Ok(parsed) => parsed,
                Err(msg) => return Ok(ToolOutput::err(msg)),
            };
            let multi = ops.len() > 1;
            for (idx, op) in ops.iter().enumerate() {
                let prefix = step_prefix(multi, idx);
                if op.old_string.is_empty() {
                    return Ok(ToolOutput::err(format!(
                        "{prefix}old_string must not be empty"
                    )));
                }
                if op.old_string == op.new_string {
                    return Ok(ToolOutput::err(format!(
                        "{prefix}new_string must differ from old_string"
                    )));
                }
            }

            let workspace = ctx.workspace.clone();
            tokio::task::spawn_blocking(move || {
                let target = match workspace.resolve_existing(&path) {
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

                let updated = match apply_execute_operations(&original, &ops, &rel) {
                    Ok(text) => text,
                    Err(msg) => return Ok(ToolOutput::err(msg)),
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

fn step_prefix(multi: bool, idx: usize) -> String {
    if multi {
        format!("edit #{}: ", idx + 1)
    } else {
        String::new()
    }
}

fn apply_preview_operations(original: &str, ops: &[EditItem], rel: &str) -> Result<String, String> {
    let multi = ops.len() > 1;
    let mut current = original.to_owned();
    for (idx, op) in ops.iter().enumerate() {
        let prefix = step_prefix(multi, idx);
        if op.old_string.is_empty() {
            return Err(format!(
                "edit {rel}: {prefix}old_string is empty (edit will fail)"
            ));
        }
        if op.old_string == op.new_string {
            return Err(format!(
                "edit {rel}: {prefix}new_string equals old_string (edit will fail)"
            ));
        }
        let match_count = current.matches(&op.old_string).count();
        if match_count == 0 {
            return Err(format!(
                "edit {rel}: {prefix}old_string not found (edit will fail)"
            ));
        }
        if !op.replace_all && match_count > 1 {
            return Err(format!(
                "edit {rel}: {prefix}conflict - old_string matched {match_count} times with replace_all=false (edit will fail)"
            ));
        }
        let replace_count = if op.replace_all { match_count } else { 1 };
        let Some(expanded_len) = checked_replaced_len(
            current.len(),
            op.old_string.len(),
            op.new_string.len(),
            replace_count,
        ) else {
            return Err(format!(
                "edit {rel}: {prefix}replacement overflows preview limit"
            ));
        };
        if expanded_len as u64 > MAX_PREVIEW_FILE_BYTES {
            return Err(format!(
                "edit {rel}: {prefix}replacement result ({expanded_len} bytes) exceeds preview limit ({MAX_PREVIEW_FILE_BYTES} bytes)"
            ));
        }
        current = if op.replace_all {
            current.replace(&op.old_string, &op.new_string)
        } else {
            current.replacen(&op.old_string, &op.new_string, 1)
        };
    }
    if current == original {
        return Err(format!(
            "edit {rel}: edits produced no net change (edit will fail)"
        ));
    }
    Ok(current)
}

fn apply_execute_operations(original: &str, ops: &[EditItem], rel: &str) -> Result<String, String> {
    let multi = ops.len() > 1;
    let mut current = original.to_owned();
    for (idx, op) in ops.iter().enumerate() {
        let prefix = step_prefix(multi, idx);
        let count = current.matches(&op.old_string).count();
        if count == 0 {
            let hint = describe_missing_old_string(&current, &op.old_string);
            return Err(format!("{prefix}old_string not found in `{rel}`{hint}"));
        }
        if count > 1 && !op.replace_all {
            let lines_hint = describe_ambiguous_lines(&current, &op.old_string, count);
            return Err(format!(
                "{prefix}old_string matched {count} times in `{rel}`{lines_hint}; provide more surrounding context or set replace_all=true"
            ));
        }
        let replace_count = if op.replace_all { count } else { 1 };
        let Some(expanded_len) = checked_replaced_len(
            current.len(),
            op.old_string.len(),
            op.new_string.len(),
            replace_count,
        ) else {
            return Err(format!(
                "`{rel}` {prefix}edit result exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
            ));
        };
        if expanded_len as u64 > MAX_EDIT_FILE_BYTES {
            return Err(format!(
                "`{rel}` {prefix}edit result ({expanded_len} bytes) exceeds maximum editable file size ({MAX_EDIT_FILE_BYTES} bytes)"
            ));
        }
        current = if op.replace_all {
            current.replace(&op.old_string, &op.new_string)
        } else {
            current.replacen(&op.old_string, &op.new_string, 1)
        };
    }
    if current == original {
        return Err(format!("edits produced no net change in `{rel}`"));
    }
    Ok(current)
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
#[path = "edit_tests.rs"]
mod tests;

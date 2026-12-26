use serde::Deserialize;

use crate::interactive::{compact_one_line, sanitize_terminal_text};

const MAX_DETAIL_CHARS: usize = 76;
const MAX_ERROR_SUMMARY_CHARS: usize = 68;

#[derive(Default, Deserialize)]
struct ToolDisplayArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default)]
    replace_all: Option<bool>,
    #[serde(default)]
    edits: Option<Vec<EditEntryPlaceholder>>,
    #[serde(default)]
    todos: Option<Vec<TodoEntryPlaceholder>>,
}

#[derive(Deserialize)]
struct EditEntryPlaceholder {}

#[derive(Deserialize)]
struct TodoEntryPlaceholder {
    #[serde(default)]
    status: Option<String>,
}

/// 将工具名与参数 JSON 提炼为人类可读的动词与摘要，避免在对话流中暴露原始 JSON 噪声。
pub(crate) fn format_tool_header(name: &str, input_json: &str) -> (String, String) {
    let clean_name = sanitize_terminal_text(name);
    let parsed = serde_json::from_str::<ToolDisplayArgs>(input_json).ok();

    match (clean_name.as_str(), parsed) {
        ("read", Some(args)) if args.path.is_some() => {
            let mut detail = compact_one_line(args.path.as_deref().unwrap_or(""), MAX_DETAIL_CHARS);
            match (args.offset, args.limit) {
                (Some(off), Some(lim)) => {
                    let end = off.saturating_add(lim.saturating_sub(1));
                    detail.push_str(&format!(" L{off}-{end}"));
                }
                (Some(off), None) => detail.push_str(&format!(" L{off}+")),
                (None, Some(lim)) => detail.push_str(&format!(" ({lim} lines)")),
                (None, None) => {}
            }
            ("Read".to_owned(), detail)
        }
        ("edit", Some(args)) if args.path.is_some() => {
            let mut detail = compact_one_line(args.path.as_deref().unwrap_or(""), MAX_DETAIL_CHARS);
            if let Some(edits) = args.edits {
                if edits.len() > 1 {
                    detail.push_str(&format!(" ({} edits)", edits.len()));
                }
            } else if args.replace_all == Some(true) {
                detail.push_str(" (replace all)");
            }
            ("Edit".to_owned(), detail)
        }
        ("write", Some(args)) if args.path.is_some() => (
            "Write".to_owned(),
            compact_one_line(args.path.as_deref().unwrap_or(""), MAX_DETAIL_CHARS),
        ),
        ("bash", Some(args)) if args.command.is_some() => {
            let cmd = compact_one_line(args.command.as_deref().unwrap_or(""), MAX_DETAIL_CHARS);
            let mut detail = if args.background == Some(true) {
                format!("[bg] {cmd}")
            } else {
                cmd
            };
            if let Some(cwd) = args.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
                let clean_cwd = compact_one_line(cwd, 24);
                detail.push_str(&format!(" ({clean_cwd})"));
            }
            ("Bash".to_owned(), detail)
        }
        ("glob", Some(args)) if args.pattern.is_some() => {
            let mut detail =
                compact_one_line(args.pattern.as_deref().unwrap_or(""), MAX_DETAIL_CHARS);
            if let Some(path) = args.path.as_deref().filter(|s| !s.trim().is_empty()) {
                detail.push_str(&format!(" in {}", compact_one_line(path, 28)));
            }
            ("Glob".to_owned(), detail)
        }
        ("grep", Some(args)) if args.pattern.is_some() => {
            let pat = compact_one_line(args.pattern.as_deref().unwrap_or(""), 44);
            let mut detail = format!("\"{pat}\"");
            if let Some(path) = args.path.as_deref().filter(|s| !s.trim().is_empty()) {
                detail.push_str(&format!(" in {}", compact_one_line(path, 28)));
            }
            ("Grep".to_owned(), detail)
        }
        ("bash_output", Some(args)) => {
            let detail = args
                .job_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|id| compact_one_line(id, 32))
                .unwrap_or_else(|| "active jobs".to_owned());
            ("Output".to_owned(), detail)
        }
        ("bash_kill", Some(args)) if args.job_id.is_some() => (
            "Kill".to_owned(),
            compact_one_line(args.job_id.as_deref().unwrap_or(""), 32),
        ),
        ("todo", Some(args)) if args.todos.is_some() => {
            let items = args.todos.unwrap_or_default();
            let done = items
                .iter()
                .filter(|item| item.status.as_deref() == Some("completed"))
                .count();
            (
                "Todo".to_owned(),
                format!("{} items ({done} done)", items.len()),
            )
        }
        _ => {
            let detail = if input_json.trim().is_empty() || input_json.trim() == "{}" {
                String::new()
            } else {
                compact_one_line(input_json, MAX_DETAIL_CHARS)
            };
            (title_case_tool(&clean_name), detail)
        }
    }
}

pub(crate) fn summarize_tool_output(output: &str, is_error: bool) -> String {
    let clean = sanitize_terminal_text(output);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return if is_error {
            "error".to_owned()
        } else {
            "empty".to_owned()
        };
    }

    if is_error {
        return compact_one_line(trimmed, MAX_ERROR_SUMMARY_CHARS);
    }

    if let Some((added, removed)) = count_unified_diff_changes(&clean) {
        return format!("+{added} -{removed}");
    }

    let line_count = clean.lines().count();
    if line_count == 1 {
        "1 line".to_owned()
    } else {
        format!("{line_count} lines")
    }
}

pub(crate) fn is_unified_diff(text: &str) -> bool {
    count_unified_diff_changes(text).is_some()
}

fn count_unified_diff_changes(text: &str) -> Option<(usize, usize)> {
    let mut has_hunk = false;
    let mut has_header = false;
    let mut added = 0usize;
    let mut removed = 0usize;

    for line in text.lines() {
        if line.starts_with("@@ ") {
            has_hunk = true;
        } else if line.starts_with("--- ") || line.starts_with("+++ ") {
            has_header = true;
        } else if line.starts_with('+') && !line.starts_with("+++") {
            added = added.saturating_add(1);
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed = removed.saturating_add(1);
        }
    }

    (has_hunk && (has_header || added > 0 || removed > 0)).then_some((added, removed))
}

fn title_case_tool(name: &str) -> String {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return "Tool".to_owned();
    };
    let mut out = String::with_capacity(name.len());
    out.extend(first.to_uppercase());
    out.push_str(chars.as_str());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_builtin_tools_into_human_readable_headers() {
        assert_eq!(
            format_tool_header("read", r#"{"path":"src/lib.rs","offset":10,"limit":40}"#),
            ("Read".into(), "src/lib.rs L10-49".into())
        );
        assert_eq!(
            format_tool_header(
                "edit",
                r#"{"path":"src/main.rs","edits":[{"old_string":"a","new_string":"b"},{"old_string":"c","new_string":"d"}]}"#
            ),
            ("Edit".into(), "src/main.rs (2 edits)".into())
        );
        assert_eq!(
            format_tool_header(
                "bash",
                r#"{"command":"cargo test","cwd":"crates/oops","background":true}"#
            ),
            ("Bash".into(), "[bg] cargo test (crates/oops)".into())
        );
        assert_eq!(
            format_tool_header(
                "grep",
                r#"{"pattern":"sync_data","path":"crates/oops-agent"}"#
            ),
            ("Grep".into(), "\"sync_data\" in crates/oops-agent".into())
        );
        assert_eq!(
            format_tool_header("glob", r#"{"pattern":"**/*.rs"}"#),
            ("Glob".into(), "**/*.rs".into())
        );
        assert_eq!(
            format_tool_header("custom_tool", r#"{"foo":"bar"}"#),
            ("Custom_tool".into(), r#"{"foo":"bar"}"#.into())
        );
    }

    #[test]
    fn summarizes_diff_plain_and_error_tool_outputs() {
        let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n-old\n+new1\n+new2\n";
        assert!(is_unified_diff(diff));
        assert_eq!(summarize_tool_output(diff, false), "+2 -1");

        assert_eq!(
            summarize_tool_output("line1\nline2\nline3", false),
            "3 lines"
        );
        assert_eq!(
            summarize_tool_output("permission denied", true),
            "permission denied"
        );
        assert_eq!(summarize_tool_output("", false), "empty");
    }
}

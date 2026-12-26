use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_agent::{ConfigOverrides, load_provider_config};
use oops_proto::{
    ApprovalDecision, ApprovalPreview, Command, EntryId, ErrorCode, Event, JournalRecord,
    PermissionMode, SecretString, SessionId, StopReason, TokenUsage, ToolCallId, ToolSpec, TurnId,
};
use serde_json::{Map, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "oops-docs-test-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
pub(crate) struct CodeFence {
    pub(crate) lang: String,
    pub(crate) line: usize,
    pub(crate) body: String,
}

pub(crate) fn extract_fences(markdown: &str) -> Result<Vec<CodeFence>, String> {
    let mut fences = Vec::new();
    let mut active: Option<(String, usize, String)> = None;

    for (idx, raw_line) in markdown.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim_start();
        if let Some((lang, start_line, mut buf)) = active.take() {
            if trimmed.starts_with("```") {
                fences.push(CodeFence {
                    lang,
                    line: start_line,
                    body: buf,
                });
            } else {
                buf.push_str(raw_line);
                buf.push('\n');
                active = Some((lang, start_line, buf));
            }
        } else if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.split_whitespace().next().unwrap_or("").to_owned();
            active = Some((lang, line_no, String::new()));
        }
    }
    if let Some((_, start_line, _)) = active {
        return Err(format!("unclosed code fence starting at line {start_line}"));
    }
    Ok(fences)
}

fn gfm_slug(heading: &str) -> String {
    let mut out = String::new();
    let cleaned = heading.trim();
    for ch in cleaned.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    out
}

fn collect_heading_slugs(markdown: &str) -> HashSet<String> {
    let mut slugs = HashSet::new();
    let mut counts = HashMap::<String, usize>::new();
    let mut in_fence = false;

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes)
            && let Some(title) = trimmed[hashes..].strip_prefix(' ')
        {
            let base = gfm_slug(title);
            if !base.is_empty() {
                let seen = counts.entry(base.clone()).or_insert(0);
                let slug = if *seen == 0 {
                    base
                } else {
                    format!("{base}-{seen}")
                };
                *seen += 1;
                slugs.insert(slug);
            }
        }
    }
    slugs
}

/// 提取非代码块且非行内反引号内的 Markdown 链接目标。
pub(crate) fn extract_markdown_links(markdown: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut in_fence = false;

    for (idx, line) in markdown.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_code = false;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_code = !in_code;
                i += 1;
                continue;
            }
            if !in_code && bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                let start = i + 2;
                let mut depth = 1usize;
                let mut j = start;
                while j < bytes.len() && depth > 0 {
                    if bytes[j] == b'(' {
                        depth += 1;
                    } else if bytes[j] == b')' {
                        depth -= 1;
                    }
                    j += 1;
                }
                if depth == 0 {
                    let raw_target = line[start..j - 1].trim();
                    let path_only = raw_target
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    if !path_only.is_empty() {
                        links.push((idx + 1, path_only));
                    }
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
    }
    links
}

pub(crate) fn verify_relative_link(
    source_file: &Path,
    source_text: &str,
    target: &str,
) -> Result<(), String> {
    if target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("mailto:")
    {
        return Ok(());
    }

    let (rel_path, anchor) = match target.split_once('#') {
        Some((p, a)) => (p, Some(a)),
        None => (target, None),
    };

    let target_file = if rel_path.is_empty() {
        source_file.to_path_buf()
    } else {
        source_file
            .parent()
            .ok_or_else(|| "missing parent directory".to_owned())?
            .join(rel_path)
    };

    if !target_file.exists() {
        return Err(format!(
            "broken link `{target}` -> `{}` does not exist",
            target_file.display()
        ));
    }

    if let Some(anchor) = anchor
        && target_file.extension().and_then(|e| e.to_str()) == Some("md")
    {
        let body = if rel_path.is_empty() {
            source_text.to_owned()
        } else {
            fs::read_to_string(&target_file).map_err(|e| e.to_string())?
        };
        let slugs = collect_heading_slugs(&body);
        if !slugs.contains(anchor) {
            return Err(format!(
                "missing heading anchor `#{anchor}` in `{}` (available: {slugs:?})",
                target_file.display()
            ));
        }
    }

    Ok(())
}

pub(crate) fn validate_toml_snippet(snippet: &str) -> Result<(), String> {
    let dir = TempDir::new("toml").map_err(|e| e.to_string())?;
    let is_project_snippet = !snippet.contains("default_profile");

    if is_project_snippet {
        let empty_global = dir.path().join("global.toml");
        fs::write(&empty_global, "").map_err(|e| e.to_string())?;
        let dot_oops = dir.path().join(".oops");
        fs::create_dir_all(&dot_oops).map_err(|e| e.to_string())?;
        fs::write(dot_oops.join("config.toml"), snippet).map_err(|e| e.to_string())?;

        let overrides = ConfigOverrides {
            config_path: Some(empty_global),
            api_key: Some(SecretString::new("doc-test-key")),
            ..Default::default()
        };
        load_provider_config(dir.path(), &overrides).map_err(|e| e.to_string())?;
    } else {
        let global_file = dir.path().join("config.toml");
        fs::write(&global_file, snippet).map_err(|e| e.to_string())?;
        let overrides = ConfigOverrides {
            config_path: Some(global_file),
            api_key: Some(SecretString::new("doc-test-key")),
            ..Default::default()
        };
        load_provider_config(dir.path(), &overrides).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn validate_json_wire_line(line: &str) -> Result<(), String> {
    let value: Value = serde_json::from_str(line).map_err(|e| format!("invalid JSON: {e}"))?;
    let Value::Object(ref obj) = value else {
        return Err("expected top-level JSON object".into());
    };

    if obj.contains_key("jsonrpc") {
        let version = obj
            .get("jsonrpc")
            .and_then(Value::as_str)
            .ok_or_else(|| "jsonrpc must be a string".to_owned())?;
        if version != "2.0" {
            return Err(format!("unexpected jsonrpc version `{version}`"));
        }

        if let Some(method_val) = obj.get("method") {
            let method = method_val
                .as_str()
                .ok_or_else(|| "method must be a string".to_owned())?;
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if method == "event" {
                serde_json::from_value::<Event>(params)
                    .map_err(|e| format!("invalid event notification params: {e}"))?;
            } else if method == "command" {
                serde_json::from_value::<Command>(params)
                    .map_err(|e| format!("invalid command request params: {e}"))?;
            } else if Command::is_known_tag(method) {
                let mut map = match params {
                    Value::Null => Map::new(),
                    Value::Object(m) => m,
                    _ => return Err("shorthand params must be object or null".into()),
                };
                map.insert("type".into(), Value::String(method.to_owned()));
                serde_json::from_value::<Command>(Value::Object(map))
                    .map_err(|e| format!("invalid `{method}` shorthand params: {e}"))?;
            } else {
                return Err(format!("unknown JSON-RPC method `{method}`"));
            }
            return Ok(());
        }

        if obj.contains_key("result") || obj.contains_key("error") {
            if !obj.contains_key("id") {
                return Err("JSON-RPC response missing `id`".into());
            }
            return Ok(());
        }
        return Err("JSON-RPC envelope missing `method`, `result`, and `error`".into());
    }

    if obj.contains_key("record") {
        serde_json::from_str::<JournalRecord>(line)
            .map_err(|e| format!("invalid JournalRecord: {e}"))?;
        return Ok(());
    }

    if obj.contains_key("type") {
        if serde_json::from_str::<Command>(line).is_ok()
            || serde_json::from_str::<Event>(line).is_ok()
        {
            return Ok(());
        }
        return Err(format!(
            "tagged object matched neither Command nor Event: {line}"
        ));
    }

    Err(format!("unrecognized JSON wire example: {line}"))
}

pub(crate) fn validate_numbered_doc_filename(rel: &str) -> Result<u32, String> {
    let file_name = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid doc path `{rel}`"))?;
    let Some((num, slug_md)) = file_name.split_once('-') else {
        return Err(format!("`{rel}` must follow `NNNN-slug.md` naming"));
    };
    if num.len() != 4 || !num.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("`{rel}` prefix `{num}` must be 4 ASCII digits"));
    }
    let seq: u32 = num.parse().map_err(|_| format!("invalid `{num}`"))?;
    if seq == 0 {
        return Err(format!("`{rel}` sequence number must be nonzero"));
    }
    let Some(slug) = slug_md.strip_suffix(".md") else {
        return Err(format!("`{rel}` must end with `.md`"));
    };
    if slug.is_empty()
        || !slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!("`{rel}` slug `{slug}` must be kebab-case"));
    }
    Ok(seq)
}

pub(crate) fn validate_adr_document(rel: &str, body: &str) -> Result<(), String> {
    validate_numbered_doc_filename(rel)?;

    let mut non_empty = body.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(title) = non_empty.next() else {
        return Err(format!("ADR `{rel}` is empty"));
    };
    if !title.starts_with("# ") || title.len() <= 2 {
        return Err(format!("ADR `{rel}` must start with a `# <Title>` heading"));
    }
    let Some(date_line) = non_empty.next() else {
        return Err(format!("ADR `{rel}` missing `Date: YYYY-MM-DD` line"));
    };
    let Some(date) = date_line.strip_prefix("Date: ") else {
        return Err(format!(
            "ADR `{rel}` second non-empty line must be `Date: YYYY-MM-DD`, got `{date_line}`"
        ));
    };
    let bytes = date.as_bytes();
    let valid_date = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    if !valid_date {
        return Err(format!("ADR `{rel}` has invalid ISO date `{date}`"));
    }
    if non_empty.next().is_none() {
        return Err(format!("ADR `{rel}` missing decision body"));
    }
    Ok(())
}

fn all_canonical_command_tags() -> BTreeSet<&'static str> {
    let samples = [
        Command::Prompt { text: "x".into() },
        Command::Steer { text: "x".into() },
        Command::FollowUp { text: "x".into() },
        Command::ApproveTool {
            tool_use_id: ToolCallId::from_index(1),
            decision: ApprovalDecision::AllowOnce,
        },
        Command::SetPermissionMode {
            mode: PermissionMode::Default,
        },
        Command::Compact,
        Command::Tree,
        Command::Fork {
            entry_id: EntryId::from_seq(1),
        },
        Command::Cancel,
        Command::Drain,
        Command::Shutdown,
    ];
    samples
        .iter()
        .map(|cmd| match cmd {
            Command::Prompt { .. }
            | Command::Steer { .. }
            | Command::FollowUp { .. }
            | Command::ApproveTool { .. }
            | Command::SetPermissionMode { .. }
            | Command::Compact
            | Command::Tree
            | Command::Fork { .. }
            | Command::Cancel
            | Command::Drain
            | Command::Shutdown => cmd.tag(),
        })
        .collect()
}

fn all_canonical_event_tags() -> Result<BTreeSet<String>, String> {
    let usage = TokenUsage {
        input_tokens: 1,
        output_tokens: 1,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
    };
    let session_id = SessionId::parse("sess-1")?;
    let samples = [
        Event::SessionOpened {
            session_id: session_id.clone(),
        },
        Event::TurnStarted {
            turn_id: TurnId::from_seq(1),
        },
        Event::TextDelta { text: "x".into() },
        Event::ThinkingDelta { text: "x".into() },
        Event::ToolCallStarted {
            id: ToolCallId::from_index(1),
            name: "read".into(),
        },
        Event::ToolCallDelta {
            id: ToolCallId::from_index(1),
            input_json_delta: "{}".into(),
        },
        Event::ToolCallCompleted {
            id: ToolCallId::from_index(1),
            name: "read".into(),
            input_json: "{}".into(),
        },
        Event::ApprovalRequired {
            tool_use_id: ToolCallId::from_index(1),
            tool_name: "bash".into(),
            preview: ApprovalPreview::Generic {
                summary: "x".into(),
            },
        },
        Event::ToolExecutionCompleted {
            id: ToolCallId::from_index(1),
            name: "read".into(),
            output: "ok".into(),
            is_error: false,
        },
        Event::UsageUpdated { usage },
        Event::TurnCompleted {
            turn_id: TurnId::from_seq(1),
            stop_reason: StopReason::EndTurn,
            usage,
        },
        Event::RetryScheduled {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 500,
            reason: "429".into(),
        },
        Event::Compacted {
            entry_id: None,
            summary: "s".into(),
            kept_messages: 2,
        },
        Event::SessionTree {
            session_id,
            head: None,
            nodes: Vec::new(),
        },
        Event::BranchSwitched {
            head: EntryId::from_seq(1),
            message_count: 2,
        },
        Event::TodosUpdated { items: Vec::new() },
        Event::Warning {
            message: "w".into(),
        },
        Event::Error {
            code: ErrorCode::Config,
            message: "e".into(),
            retryable: false,
        },
    ];
    let mut tags = BTreeSet::new();
    for ev in &samples {
        let tag = match ev {
            Event::SessionOpened { .. }
            | Event::TurnStarted { .. }
            | Event::TextDelta { .. }
            | Event::ThinkingDelta { .. }
            | Event::ToolCallStarted { .. }
            | Event::ToolCallDelta { .. }
            | Event::ToolCallCompleted { .. }
            | Event::ApprovalRequired { .. }
            | Event::ToolExecutionCompleted { .. }
            | Event::UsageUpdated { .. }
            | Event::TurnCompleted { .. }
            | Event::RetryScheduled { .. }
            | Event::Compacted { .. }
            | Event::SessionTree { .. }
            | Event::BranchSwitched { .. }
            | Event::TodosUpdated { .. }
            | Event::Warning { .. }
            | Event::Error { .. } => serde_json::to_value(ev)
                .map_err(|e| e.to_string())?
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| "serialized Event missing string `type` tag".to_owned())?
                .to_owned(),
        };
        tags.insert(tag);
    }
    Ok(tags)
}

fn extract_section_first_column_codes(markdown: &str, heading_prefix: &str) -> Vec<String> {
    let Some(pos) = markdown.find(heading_prefix) else {
        return Vec::new();
    };
    let mut after_divider = false;
    let mut out = Vec::new();
    for line in markdown[pos + heading_prefix.len()..]
        .lines()
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with("## "))
    {
        let trimmed = line.trim_start();
        if trimmed.starts_with("| ---") {
            after_divider = true;
            continue;
        }
        if after_divider
            && let Some(rest) = trimmed.strip_prefix("| `")
            && let Some((tag, _)) = rest.split_once("` |")
        {
            out.push(tag.to_owned());
        }
    }
    out
}

pub(crate) fn validate_wire_contracts_reference(wire_doc: &str) -> Result<(), String> {
    let expected_cmds = all_canonical_command_tags();
    let mut inline_cmd_tags = BTreeSet::new();
    let mut inline_cmd_count = 0usize;
    for (idx, line) in wire_doc.lines().enumerate() {
        for part in line.split('`').skip(1).step_by(2) {
            if part.starts_with("{\"type\":") {
                let cmd = serde_json::from_str::<Command>(part).map_err(|err| {
                    format!("line {}: invalid inline Command `{part}`: {err}", idx + 1)
                })?;
                inline_cmd_tags.insert(cmd.tag());
                inline_cmd_count += 1;
            }
        }
    }
    if inline_cmd_count != expected_cmds.len() || inline_cmd_tags != expected_cmds {
        return Err(format!(
            "Command inline examples mismatch (documented: {inline_cmd_tags:?}, count={inline_cmd_count}; expected: {expected_cmds:?})"
        ));
    }

    let doc_cmd_rows: BTreeSet<String> =
        extract_section_first_column_codes(wire_doc, "## `Command`")
            .into_iter()
            .collect();
    let expected_cmd_strings: BTreeSet<String> =
        expected_cmds.iter().map(|s| (*s).to_owned()).collect();
    if doc_cmd_rows != expected_cmd_strings {
        return Err(format!(
            "Command table rows mismatch (documented: {doc_cmd_rows:?}, expected: {expected_cmd_strings:?})"
        ));
    }

    let expected_events = all_canonical_event_tags()?;
    let doc_event_rows: BTreeSet<String> =
        extract_section_first_column_codes(wire_doc, "## `Event`")
            .into_iter()
            .collect();
    if doc_event_rows != expected_events {
        return Err(format!(
            "Event table rows mismatch (documented: {doc_event_rows:?}, expected: {expected_events:?})"
        ));
    }
    Ok(())
}

pub(crate) fn validate_tools_reference(
    tools_doc: &str,
    tool_specs: &[ToolSpec],
) -> Result<(), String> {
    let expected_count_phrase = format!("{} 个内置工具", tool_specs.len());
    if !tools_doc.contains(&expected_count_phrase) {
        return Err(format!("missing `{expected_count_phrase}`"));
    }

    let mut last_heading_pos = 0usize;
    for spec in tool_specs {
        let row_prefix = format!("| `{}` |", spec.name);
        if !tools_doc.contains(&row_prefix) {
            return Err(format!("missing summary table row `{row_prefix}`"));
        }

        let heading_line = format!("### `{}`", spec.name);
        let rel_pos = tools_doc[last_heading_pos..]
            .find(&heading_line)
            .ok_or_else(|| {
                format!("missing or out-of-order tool section heading `{heading_line}`")
            })?;
        let section_start = last_heading_pos + rel_pos + heading_line.len();
        last_heading_pos = section_start;

        let section_body = tools_doc[section_start..]
            .lines()
            .skip(1)
            .take_while(|line| {
                let t = line.trim_start();
                !t.starts_with("### ") && !t.starts_with("## ")
            })
            .collect::<Vec<_>>()
            .join("\n");

        let schema: Value = serde_json::from_str(&spec.input_schema_json)
            .map_err(|e| format!("invalid schema JSON for `{}`: {e}", spec.name))?;
        let expected_props: BTreeSet<String> = schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        let mut documented_props = BTreeSet::new();
        for line in section_body.lines() {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("| `")
                && let Some((param, _)) = rest.split_once("` |")
            {
                documented_props.insert(param.to_owned());
            }
        }

        if documented_props != expected_props {
            return Err(format!(
                "parameter rows for `{}` mismatch schema (documented: {documented_props:?}, schema: {expected_props:?})",
                spec.name
            ));
        }
    }
    Ok(())
}

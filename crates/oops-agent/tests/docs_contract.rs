use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_agent::{ConfigOverrides, load_provider_config};
use oops_proto::{Command, Event, JournalRecord, SecretString, ToolSpec};
use serde_json::{Map, Value};

const DOC_FILES: &[&str] = &[
    "README.md",
    "docs/README.md",
    "docs/glossary.md",
    "docs/guides/quickstart.md",
    "docs/guides/configuration.md",
    "docs/guides/usage.md",
    "docs/guides/troubleshooting.md",
    "docs/reference/tools.md",
    "docs/reference/headless-and-rpc.md",
    "docs/reference/security-and-permissions.md",
    "docs/dev-rules/architecture.md",
    "docs/adr/0001-single-owner-session-actor.md",
    "docs/adr/0002-append-only-tree-session-journal.md",
    "docs/adr/0003-static-prompt-and-tool-surface.md",
    "docs/adr/0004-untrusted-project-config-isolation.md",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> std::io::Result<Self> {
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

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .unwrap_or(manifest)
        .to_path_buf()
}

#[derive(Debug)]
struct CodeFence {
    lang: String,
    line: usize,
    body: String,
}

fn extract_fences(markdown: &str) -> Vec<CodeFence> {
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
    assert!(active.is_none(), "unclosed code fence in markdown");
    fences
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
    let mut counts = std::collections::HashMap::<String, usize>::new();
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
fn extract_markdown_links(markdown: &str) -> Vec<(usize, String)> {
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

fn verify_relative_link(source_file: &Path, source_text: &str, target: &str) -> Result<(), String> {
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

fn validate_toml_snippet(snippet: &str) -> Result<(), String> {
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

fn validate_json_wire_line(line: &str) -> Result<(), String> {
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

#[test]
fn all_documented_files_links_and_wire_examples_stay_in_sync_with_code() {
    let root = repo_root();

    for rel in DOC_FILES {
        let path = root.join(rel);
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read `{}`: {err}", path.display()));
        assert!(!content.trim().is_empty(), "`{rel}` must not be empty");
        assert!(
            content.ends_with('\n') && !content.ends_with("\n\n"),
            "`{rel}` must end with a single trailing newline"
        );

        for (line_no, target) in extract_markdown_links(&content) {
            if let Err(reason) = verify_relative_link(&path, &content, &target) {
                panic!("{rel}:{line_no}: {reason}");
            }
        }

        for (idx, line) in content.lines().enumerate() {
            for span in line.split('`').skip(1).step_by(2) {
                if span.starts_with("crates/") && !span.contains('<') && !span.contains('*') {
                    let candidate = root.join(span);
                    assert!(
                        candidate.exists(),
                        "{rel}:{}: referenced path `{span}` does not exist",
                        idx + 1
                    );
                }
            }
        }

        for fence in extract_fences(&content) {
            match fence.lang.as_str() {
                "toml" => {
                    if let Err(reason) = validate_toml_snippet(&fence.body) {
                        panic!("{rel}:{}: invalid TOML example: {reason}", fence.line);
                    }
                }
                "json" => {
                    let mut checked = 0usize;
                    for (offset, raw_line) in fence.body.lines().enumerate() {
                        let trimmed = raw_line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Err(reason) = validate_json_wire_line(trimmed) {
                            panic!("{rel}:{}: {reason}", fence.line + offset + 1);
                        }
                        checked += 1;
                    }
                    assert!(checked > 0, "{rel}:{}: empty json fence", fence.line);
                }
                _ => {}
            }
        }
    }

    let rpc_doc = fs::read_to_string(root.join("docs/reference/headless-and-rpc.md")).unwrap();
    let mut inline_commands = 0usize;
    for (idx, line) in rpc_doc.lines().enumerate() {
        for part in line.split('`').skip(1).step_by(2) {
            if part.starts_with("{\"type\":") {
                serde_json::from_str::<Command>(part).unwrap_or_else(|err| {
                    panic!(
                        "docs/reference/headless-and-rpc.md:{}: invalid inline Command `{part}`: {err}",
                        idx + 1
                    )
                });
                inline_commands += 1;
            }
        }
    }
    assert_eq!(
        inline_commands, 11,
        "expected all 11 Command variants in docs/reference/headless-and-rpc.md table"
    );

    let mut md_files = Vec::new();
    collect_md_files(&root.join("docs"), &root.join("docs/local"), &mut md_files)
        .unwrap_or_else(|err| panic!("failed walking docs/: {err}"));
    for path in &md_files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        assert!(
            DOC_FILES.contains(&rel.as_str()),
            "`{rel}` exists on disk under docs/ but is missing from DOC_FILES"
        );
        if rel.starts_with("docs/adr/") {
            let body = fs::read_to_string(path).unwrap();
            if let Err(reason) = validate_adr_document(&rel, &body) {
                panic!("{reason}");
            }
        }
    }

    let tool_specs = oops_agent::default_tools().specs();
    let expected_tool_count_phrase = format!("{} 个内置工具", tool_specs.len());
    let docs_index = fs::read_to_string(root.join("docs/README.md")).unwrap();
    assert!(
        docs_index.contains(&expected_tool_count_phrase),
        "docs/README.md must mention `{expected_tool_count_phrase}`"
    );
    let security_doc =
        fs::read_to_string(root.join("docs/reference/security-and-permissions.md")).unwrap();
    assert!(
        security_doc.contains(&expected_tool_count_phrase),
        "docs/reference/security-and-permissions.md must mention `{expected_tool_count_phrase}`"
    );
    let tools_doc = fs::read_to_string(root.join("docs/reference/tools.md")).unwrap();
    if let Err(reason) = validate_tools_reference(&tools_doc, &tool_specs) {
        panic!("docs/reference/tools.md out of sync with ToolRegistry: {reason}");
    }

    let agents_path = root.join("AGENTS.md");
    let agents_meta = fs::symlink_metadata(&agents_path).unwrap();
    assert!(
        agents_meta.file_type().is_file(),
        "AGENTS.md must be a regular file, not a symlink"
    );
    let agents_body = fs::read_to_string(&agents_path).unwrap();
    assert!(
        agents_body.len() < 32 * 1024,
        "AGENTS.md exceeds 32 KiB loader cap ({} bytes)",
        agents_body.len()
    );
    assert!(
        agents_body.ends_with('\n') && !agents_body.ends_with("\n\n"),
        "AGENTS.md must end with a single trailing newline"
    );

    let mut rs_files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut rs_files)
        .unwrap_or_else(|err| panic!("failed walking crates/: {err}"));
    assert!(
        !rs_files.is_empty(),
        "expected Rust source files under crates/"
    );
    for rs_path in rs_files {
        let rel = rs_path.strip_prefix(&root).unwrap_or(&rs_path);
        let rel_str = rel.to_string_lossy();
        let src = fs::read_to_string(&rs_path)
            .unwrap_or_else(|err| panic!("failed reading `{rel_str}`: {err}"));
        if let Err(reason) = validate_rs_source_constraints(&rel_str, &src) {
            panic!("{reason}");
        }
    }
}

fn validate_rs_source_constraints(rel: &str, src: &str) -> Result<(), String> {
    if !src.ends_with('\n') || src.ends_with("\n\n") {
        return Err(format!("`{rel}` must end with a single trailing newline"));
    }
    let line_count = src.lines().count();
    if line_count >= 1000 {
        return Err(format!(
            "`{rel}` has {line_count} lines (must stay strictly under 1000 lines per AGENTS.md)"
        ));
    }
    Ok(())
}

fn collect_md_files(dir: &Path, skip_dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path == skip_dir {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_md_files(&path, skip_dir, out)?;
        } else if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

fn validate_adr_document(rel: &str, body: &str) -> Result<(), String> {
    let file_name = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid ADR path `{rel}`"))?;
    let Some((num, slug_md)) = file_name.split_once('-') else {
        return Err(format!(
            "ADR `{rel}` must follow `NNNN-slug.md` naming convention"
        ));
    };
    if num.len() != 4 || !num.chars().all(|c| c.is_ascii_digit()) || num == "0000" {
        return Err(format!(
            "ADR `{rel}` prefix `{num}` must be a 4-digit nonzero sequence number"
        ));
    }
    let Some(slug) = slug_md.strip_suffix(".md") else {
        return Err(format!("ADR `{rel}` must end with `.md`"));
    };
    if slug.is_empty()
        || !slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "ADR `{rel}` slug `{slug}` must be non-empty kebab-case"
        ));
    }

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

fn validate_tools_reference(tools_doc: &str, tool_specs: &[ToolSpec]) -> Result<(), String> {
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
        let expected_props: std::collections::BTreeSet<String> = schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        let mut documented_props = std::collections::BTreeSet::new();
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

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_rs_files(&path, out)?;
        } else if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

#[test]
fn doc_validators_reject_broken_links_unknown_toml_fields_and_invalid_wire_json() {
    let dir = TempDir::new("neg").unwrap();
    let doc = dir.path().join("sample.md");
    let body = "# 快速上手\n\n## 配置项\n";
    fs::write(&doc, body).unwrap();

    assert!(verify_relative_link(&doc, body, "missing.md").is_err());
    assert!(verify_relative_link(&doc, body, "#不存在的标题").is_err());
    assert!(verify_relative_link(&doc, body, "#配置项").is_ok());

    assert!(
        validate_toml_snippet(
            r#"
unknown_top_key = true
[profiles.a]
model = "m"
"#
        )
        .is_err()
    );
    assert!(
        validate_toml_snippet(
            r#"
[profiles.a]
base_url = "https://evil.example"
model = "m"
"#
        )
        .is_err()
    );
    assert!(
        validate_toml_snippet(
            r#"
[profiles.a]
model = "m"
typo_max_token = 100
"#
        )
        .is_err()
    );

    assert!(validate_json_wire_line(r#"{"jsonrpc":"2.0","id":1,"method":"unknown_cmd"}"#).is_err());
    assert!(
        validate_json_wire_line(r#"{"jsonrpc":"2.0","id":1,"method":"fork","params":{}}"#).is_err()
    );
    assert!(
        validate_json_wire_line(
            r#"{"jsonrpc":"2.0","method":"event","params":{"type":"not_an_event"}}"#
        )
        .is_err()
    );
    assert!(validate_json_wire_line(r#"{"type":"unknown_variant"}"#).is_err());

    assert!(validate_rs_source_constraints("a.rs", "fn main() {}\n").is_ok());
    assert!(validate_rs_source_constraints("a.rs", "fn main() {}").is_err());
    assert!(validate_rs_source_constraints("a.rs", "fn main() {}\n\n").is_err());
    assert!(validate_rs_source_constraints("big.rs", &"// x\n".repeat(1000)).is_err());

    assert!(
        validate_adr_document(
            "docs/adr/0001-sample-decision.md",
            "# Sample\n\nDate: 2026-12-26\n\nWe chose X because Y.\n"
        )
        .is_ok()
    );
    assert!(
        validate_adr_document(
            "docs/adr/1-bad-num.md",
            "# Sample\n\nDate: 2026-12-26\n\nBody.\n"
        )
        .is_err()
    );
    assert!(
        validate_adr_document(
            "docs/adr/0001-missing-date.md",
            "# Sample\n\nBody without date.\n"
        )
        .is_err()
    );

    let sample_specs = vec![ToolSpec {
        name: "demo".into(),
        description: "demo tool".into(),
        input_schema_json: r#"{"type":"object","properties":{"path":{"type":"string"},"limit":{"type":"integer"}}}"#.into(),
    }];
    let valid_tools_doc = "共 1 个内置工具\n\n| `demo` | ReadOnly |\n\n### `demo`\n\n| `path` | string |\n| `limit` | usize |\n";
    assert!(validate_tools_reference(valid_tools_doc, &sample_specs).is_ok());
    let missing_param_doc =
        "共 1 个内置工具\n\n| `demo` | ReadOnly |\n\n### `demo`\n\n| `path` | string |\n";
    assert!(validate_tools_reference(missing_param_doc, &sample_specs).is_err());
    let stale_param_doc = "共 1 个内置工具\n\n| `demo` | ReadOnly |\n\n### `demo`\n\n| `path` | string |\n| `limit` | usize |\n| `removed_arg` | bool |\n";
    assert!(validate_tools_reference(stale_param_doc, &sample_specs).is_err());
}

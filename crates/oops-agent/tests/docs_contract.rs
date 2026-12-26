mod docs_contract_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use docs_contract_support::{
    TempDir, extract_fences, extract_markdown_links, validate_adr_document,
    validate_json_wire_line, validate_numbered_doc_filename, validate_toml_snippet,
    validate_tools_reference, validate_wire_contracts_reference, verify_relative_link,
};
use oops_proto::ToolSpec;

const DOC_FILES: &[&str] = &[
    "README.md",
    "docs/README.md",
    "docs/glossary.md",
    "docs/guides/0001-quickstart.md",
    "docs/guides/0002-configuration.md",
    "docs/guides/0003-usage.md",
    "docs/guides/0004-troubleshooting.md",
    "docs/reference/0001-cli-and-env.md",
    "docs/reference/0002-tools.md",
    "docs/reference/0003-security-and-permissions.md",
    "docs/reference/0004-headless-and-rpc.md",
    "docs/reference/0005-wire-contracts.md",
    "docs/dev-rules/0001-architecture-invariants.md",
    "docs/dev-rules/0002-extending-and-ci.md",
    "docs/adr/0001-single-owner-session-actor.md",
    "docs/adr/0002-append-only-tree-session-journal.md",
    "docs/adr/0003-static-prompt-and-tool-surface.md",
    "docs/adr/0004-untrusted-project-config-isolation.md",
];

fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .unwrap_or(manifest)
        .to_path_buf()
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

        let fences = extract_fences(&content).unwrap_or_else(|err| panic!("{rel}: {err}"));
        for fence in fences {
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

    let wire_doc = fs::read_to_string(root.join("docs/reference/0005-wire-contracts.md")).unwrap();
    if let Err(reason) = validate_wire_contracts_reference(&wire_doc) {
        panic!("docs/reference/0005-wire-contracts.md out of sync with oops-proto: {reason}");
    }

    let mut md_files = Vec::new();
    collect_md_files(&root.join("docs"), &root.join("docs/local"), &mut md_files)
        .unwrap_or_else(|err| panic!("failed walking docs/: {err}"));
    let mut subdir_seqs: BTreeMap<String, Vec<u32>> = BTreeMap::new();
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
        if rel.matches('/').count() >= 2 {
            let seq = validate_numbered_doc_filename(&rel).unwrap_or_else(|err| panic!("{err}"));
            if let Some((dir_key, _)) = rel.rsplit_once('/') {
                subdir_seqs.entry(dir_key.to_owned()).or_default().push(seq);
            }
        }
        if rel.starts_with("docs/adr/") {
            let body = fs::read_to_string(path).unwrap();
            if let Err(reason) = validate_adr_document(&rel, &body) {
                panic!("{reason}");
            }
        }
    }
    for (dir_key, mut seqs) in subdir_seqs {
        seqs.sort_unstable();
        let expected: Vec<u32> = (1..=seqs.len() as u32).collect();
        assert_eq!(
            seqs, expected,
            "`{dir_key}` must use contiguous 0001..=NNNN numbering, got {seqs:?}"
        );
    }

    let tool_specs = oops_agent::default_tools().specs();
    let expected_tool_count_phrase = format!("{} 个内置工具", tool_specs.len());
    let docs_index = fs::read_to_string(root.join("docs/README.md")).unwrap();
    assert!(
        docs_index.contains(&expected_tool_count_phrase),
        "docs/README.md must mention `{expected_tool_count_phrase}`"
    );
    let security_doc =
        fs::read_to_string(root.join("docs/reference/0003-security-and-permissions.md")).unwrap();
    assert!(
        security_doc.contains(&expected_tool_count_phrase),
        "docs/reference/0003-security-and-permissions.md must mention `{expected_tool_count_phrase}`"
    );
    let tools_doc = fs::read_to_string(root.join("docs/reference/0002-tools.md")).unwrap();
    if let Err(reason) = validate_tools_reference(&tools_doc, &tool_specs) {
        panic!("docs/reference/0002-tools.md out of sync with ToolRegistry: {reason}");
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
    assert!(extract_fences("```json\n{\"type\":\"cancel\"}\n").is_err());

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

    assert_eq!(
        validate_numbered_doc_filename("docs/guides/0001-quickstart.md"),
        Ok(1)
    );
    assert!(validate_numbered_doc_filename("docs/guides/quickstart.md").is_err());
    assert!(validate_numbered_doc_filename("docs/guides/0000-zero.md").is_err());
    assert!(validate_numbered_doc_filename("docs/guides/0001-Bad_Case.md").is_err());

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

    assert!(
        validate_wire_contracts_reference(
            "## `Command`\n| `type` | ok |\n| --- | --- |\n| `prompt` | `{\"type\":\"prompt\",\"text\":\"x\"}` |\n## `Event`\n| `type` | ok |\n| --- | --- |\n| `text_delta` | ok |\n"
        )
        .is_err()
    );
}

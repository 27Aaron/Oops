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
async fn applies_multi_hunk_edits_transactionally_and_rejects_partial_or_conflicting_forms() {
    let (dir, ctx) = make_ctx("multi-edits");
    let initial =
        "use std::io;\n\nfn calc(x: i32) -> i32 {\n    x - 1\n}\n\nconst TAG: &str = \"old\";\n";
    fs::write(dir.join("mod.rs"), initial).unwrap();

    // 混合顶层 old_string 与 edits 应报错拒绝，不触碰原文件。
    let mixed = EditTool
        .execute(
            r#"{"path":"mod.rs","old_string":"x - 1","new_string":"x + 1","edits":[{"old_string":"old","new_string":"new"}]}"#,
            &ctx,
        )
        .await
        .unwrap();
    assert!(mixed.is_error);
    assert!(mixed.content.contains("cannot combine `edits`"));
    assert_eq!(fs::read_to_string(dir.join("mod.rs")).unwrap(), initial);

    // 既未提供 old_string/new_string 也未提供 edits 应报错拒绝。
    let neither = EditTool
        .execute(r#"{"path":"mod.rs"}"#, &ctx)
        .await
        .unwrap();
    assert!(neither.is_error);
    assert!(neither.content.contains("provide either"));

    // 第 2 项匹配失败时必须整批回滚，并指明失败序号。
    let rollback = EditTool
        .execute(
            r#"{"path":"mod.rs","edits":[{"old_string":"x - 1","new_string":"x + 1"},{"old_string":"missing_token","new_string":"y"}]}"#,
            &ctx,
        )
        .await
        .unwrap();
    assert!(rollback.is_error);
    assert!(
        rollback.content.contains("edit #2: old_string not found"),
        "got: {}",
        rollback.content
    );
    assert_eq!(fs::read_to_string(dir.join("mod.rs")).unwrap(), initial);

    // 全部命中时单次原子落盘，并在审批预览与执行结果中产出合并 Unified Diff。
    let valid_input = r#"{"path":"mod.rs","edits":[{"old_string":"use std::io;","new_string":"use std::fs;\nuse std::io;"},{"old_string":"x - 1","new_string":"x + 1"},{"old_string":"\"old\"","new_string":"\"new\""}]}"#;
    let preview = EditTool.inspect(valid_input, &ctx.workspace, true);
    assert!(matches!(
        preview,
        ToolInspection::Preview(ApprovalPreview::Diff { ref unified_diff, .. })
            if unified_diff.contains("+use std::fs;")
                && unified_diff.contains("+    x + 1")
                && unified_diff.contains("+const TAG: &str = \"new\";")
    ));

    let applied = EditTool.execute(valid_input, &ctx).await.unwrap();
    assert!(!applied.is_error, "unexpected error: {}", applied.content);
    assert!(applied.content.contains("+use std::fs;"));
    assert!(applied.content.contains("+    x + 1"));
    assert!(applied.content.contains("+const TAG: &str = \"new\";"));
    assert_eq!(
        fs::read_to_string(dir.join("mod.rs")).unwrap(),
        "use std::fs;\nuse std::io;\n\nfn calc(x: i32) -> i32 {\n    x + 1\n}\n\nconst TAG: &str = \"new\";\n"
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

use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event, HistoryItem};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::{AgentRuntime, MAX_MENTION_INLINE_BYTES, SessionConfig, journal_path};

#[tokio::test]
async fn mentions_inline_small_files_enforce_24k_budget_summarize_dirs_and_block_escapes() {
    struct CaptureProvider {
        seen: Mutex<Vec<CompletionRequest>>,
    }

    impl Provider for CaptureProvider {
        fn stream_completion<'a>(
            &'a self,
            request: CompletionRequest,
            tx: mpsc::Sender<ProviderEvent>,
            _cancel: CancellationToken,
        ) -> ProviderFuture<'a> {
            self.seen.lock().expect("lock").push(request);
            Box::pin(async move {
                let _ = tx.send(ProviderEvent::TextDelta("ok".to_string())).await;
                Ok(())
            })
        }
    }

    let ws = TempDir::new().expect("ws");
    let outside = TempDir::new().expect("outside");
    let sessions = TempDir::new().expect("sessions");

    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(
        ws.path().join("src/small.rs"),
        "pub fn answer() -> u32 { 42 }\n",
    )
    .expect("write small");

    let med_line = "let x = 1234567890;\n";
    let med_content = med_line.repeat(900);
    std::fs::write(ws.path().join("src/medium.rs"), &med_content).expect("write medium");

    let overflow_content = med_line.repeat(500);
    std::fs::write(ws.path().join("src/overflow.rs"), &overflow_content).expect("write overflow");

    std::fs::write(ws.path().join("src/blob.bin"), b"\x00\x01\x02binary").expect("write bin");

    let secret_outside = outside.path().join("secret.txt");
    std::fs::write(&secret_outside, "SUPER_SECRET_OUTSIDE_CONTENT").expect("write outside");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret_outside, ws.path().join("escape_link.txt"))
        .expect("symlink");

    let provider = Arc::new(CaptureProvider {
        seen: Mutex::new(Vec::new()),
    });
    let mut handle = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await;

    handle
        .send(Command::SubmitPrompt {
            prompt: "plain baseline prompt email user@example.com".to_string(),
        })
        .await
        .expect("turn 1");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    let prompt_with_mentions = format!(
        "Check @src/small.rs, @src/medium.rs, @src/overflow.rs, @src/blob.bin, @src, \
         @../{} @escape_link.txt and contact dev@example.com.",
        secret_outside
            .file_name()
            .and_then(|s| s.to_str())
            .expect("name")
    );
    handle
        .send(Command::SubmitPrompt {
            prompt: prompt_with_mentions.clone(),
        })
        .await
        .expect("turn 2");
    while let Some(ev) = handle.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    handle.shutdown().await.expect("shutdown");

    {
        let seen = provider.seen.lock().expect("lock");
        assert_eq!(seen.len(), 2);

        assert_eq!(seen[0].system_prompt, seen[1].system_prompt);
        assert_eq!(seen[0].tools, seen[1].tools);

        assert_eq!(
            seen[0].messages,
            vec![Message::User {
                content: "plain baseline prompt email user@example.com".to_string()
            }]
        );

        let Some(Message::User { content }) = seen[1].messages.last() else {
            panic!("expected final User message");
        };
        assert!(content.starts_with(&prompt_with_mentions));
        assert!(content.contains("[Referenced workspace context]"));
        assert!(content.contains("<file path=\"src/small.rs\""));
        assert!(content.contains("pub fn answer() -> u32 { 42 }"));
        assert!(content.contains("<file path=\"src/medium.rs\""));
        assert!(content.contains("<file path=\"src/overflow.rs\""));
        assert!(content.contains("lines=\"500\""));
        assert!(content.contains("exceeds 24 KiB pre-injection budget"));
        assert!(content.contains("<file path=\"src/blob.bin\""));
        assert!(content.contains("binary file"));
        assert!(content.contains("<directory path=\"src\" entries=\"4\""));
        assert!(content.contains("use ls, glob, or grep"));
        assert!(!content.contains("SUPER_SECRET_OUTSIDE_CONTENT"));
        assert!(!content.contains("escape_link.txt\""));
        assert!(
            content.len() < prompt_with_mentions.len() + MAX_MENTION_INLINE_BYTES + 2048,
            "expanded prompt exceeded expected 24 KiB + header envelope: {}",
            content.len()
        );
    }

    let raw_journal =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(!raw_journal.contains("[Referenced workspace context]"));
    assert!(!raw_journal.contains("pub fn answer() -> u32 { 42 }"));

    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: true,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("resume");
    let _ = resumed.next_event().await;
    let Some(Event::SessionHistory { items }) = resumed.next_event().await else {
        panic!("expected SessionHistory");
    };
    assert!(items.iter().any(|item| matches!(
        item,
        HistoryItem::User { content } if content == &prompt_with_mentions
    )));
    resumed.shutdown().await.expect("shutdown resumed");
}

#[tokio::test]
async fn mentions_handle_unicode_whitespace_and_enforce_stream_read_caps() {
    use crate::mentions::{
        MAX_LINE_COUNT_FILE_BYTES, count_file_lines_bounded, expand_prompt_mentions,
        extract_mentions, summarize_or_inline_file,
    };
    use crate::workspace::Workspace;

    let ws_dir = TempDir::new().expect("ws");
    std::fs::create_dir_all(ws_dir.path().join("src")).expect("mkdir src");
    let small_path = ws_dir.path().join("src/small.rs");
    std::fs::write(&small_path, "pub fn hi() {}\n").expect("write small");

    assert_eq!(
        extract_mentions("请查看\u{3000}@src/small.rs\u{3000}和\u{00A0}@\u{3000}以及@\u{00A0}"),
        vec!["src/small.rs".to_string()]
    );
    assert!(extract_mentions("hello @\u{3000}world @\u{00A0}").is_empty());

    let workspace = Workspace::new(ws_dir.path()).await.expect("workspace");
    let stray_expanded = expand_prompt_mentions(&workspace, "check @\u{3000} and @\u{00A0}").await;
    assert_eq!(stray_expanded, "check @\u{3000} and @\u{00A0}");
    assert!(!stray_expanded.contains("<directory path=\".\""));

    let cjk_expanded =
        expand_prompt_mentions(&workspace, "看看\u{3000}@src/small.rs\u{3000}代码").await;
    assert!(cjk_expanded.contains("<file path=\"src/small.rs\""));
    assert!(cjk_expanded.contains("pub fn hi() {}"));

    let growing_path = ws_dir.path().join("src/growing.txt");
    std::fs::write(&growing_path, "line\n".repeat(400)).expect("write growing");
    let mut budget = 64usize;
    let mut image_count = 4usize;
    let mut image_bytes = 10 * 1024 * 1024usize;
    let summary = summarize_or_inline_file(
        &growing_path,
        "src/growing.txt",
        0,
        &mut budget,
        &mut image_count,
        &mut image_bytes,
    )
    .await
    .expect("summary for grown file");
    assert_eq!(budget, 64, "grown file must not consume inline budget");
    assert!(summary.contains("omitted=\"exceeds 24 KiB pre-injection budget"));
    assert!(summary.contains("lines=\"400\""));

    let huge_path = ws_dir.path().join("src/huge.log");
    let huge_size = (MAX_LINE_COUNT_FILE_BYTES as usize) + 64;
    std::fs::write(&huge_path, vec![b'a'; huge_size]).expect("write huge");
    assert_eq!(count_file_lines_bounded(&huge_path, 0).await, None);
}

#[tokio::test]
async fn line_range_mentions_extract_bounded_slices_from_large_files_and_list_workspace_paths_includes_dirs()
 {
    let ws_dir = TempDir::new().expect("ws");
    let outside = TempDir::new().expect("outside");
    std::fs::create_dir_all(ws_dir.path().join("src/nested")).expect("mkdir nested");
    std::fs::write(ws_dir.path().join(".gitignore"), "ignored_dir/\n").expect("gitignore");
    std::fs::create_dir_all(ws_dir.path().join("ignored_dir")).expect("ignored_dir");
    std::fs::write(ws_dir.path().join("ignored_dir/secret.txt"), "skip\n").expect("ignored");

    // Create a > 30 KiB UTF-8 file so full-file mention would exceed the 24 KiB budget.
    let mut big = String::new();
    for i in 1..=500 {
        big.push_str(&format!(
            "line_{i:03}_padding_0123456789_abcdefghijklmnopqrstuvwxyz_0123456789\n"
        ));
    }
    assert!(big.len() > 30 * 1024);
    std::fs::write(ws_dir.path().join("src/big.rs"), &big).expect("write big");
    std::fs::write(
        ws_dir.path().join("src/nested/leaf.rs"),
        "pub fn leaf() {}\n",
    )
    .expect("leaf");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        std::fs::write(outside.path().join("outside.txt"), "secret\n").expect("outside");
        symlink(outside.path(), ws_dir.path().join("src/escape_dir")).expect("symlink dir");
        symlink(
            outside.path().join("outside.txt"),
            ws_dir.path().join("src/escape_file.txt"),
        )
        .expect("symlink file");
    }

    let workspace = crate::workspace::Workspace::new(ws_dir.path())
        .await
        .expect("workspace");
    let expanded = crate::mentions::expand_prompt_mentions(
        &workspace,
        "Inspect @src/big.rs#L10-L12 and @src/big.rs#L50 and @src/big.rs#L999 and @src/escape_file.txt#L1",
    )
    .await;
    assert!(expanded.contains("lines=\"10-12\""));
    assert!(expanded.contains("10| line_010_padding_"));
    assert!(expanded.contains("12| line_012_padding_"));
    assert!(expanded.contains("lines=\"50-50\""));
    assert!(expanded.contains("50| line_050_padding_"));
    assert!(expanded.contains("L999-L999 is out of bounds"));
    assert!(!expanded.contains("secret"));

    let paths = crate::list_workspace_paths(
        ws_dir.path(),
        100,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("list paths");
    assert!(paths.contains(&"src/".to_string()));
    assert!(paths.contains(&"src/nested/".to_string()));
    assert!(paths.contains(&"src/big.rs".to_string()));
    assert!(paths.contains(&"src/nested/leaf.rs".to_string()));
    assert!(!paths.iter().any(|p| p.contains("ignored_dir")));
    assert!(!paths.iter().any(|p| p.contains("escape_dir")));
    assert!(!paths.iter().any(|p| p.contains("escape_file")));
}

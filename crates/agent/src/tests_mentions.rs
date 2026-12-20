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

    // 1. Small regular UTF-8 file (inlined)
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(
        ws.path().join("src/small.rs"),
        "pub fn answer() -> u32 { 42 }\n",
    )
    .expect("write small");

    // 2. Medium file (~18 KiB) + second file (~10 KiB) -> first fits 24 KiB budget, second falls back to line-count metadata!
    let med_line = "let x = 1234567890;\n"; // 20 bytes per line
    let med_content = med_line.repeat(900); // 18,000 bytes (< 24 KiB)
    std::fs::write(ws.path().join("src/medium.rs"), &med_content).expect("write medium");

    let overflow_content = med_line.repeat(500); // 10,000 bytes (18k + 10k > 24 KiB)
    std::fs::write(ws.path().join("src/overflow.rs"), &overflow_content).expect("write overflow");

    // 3. Binary file (omitted safely without crashing or consuming text budget)
    std::fs::write(ws.path().join("src/blob.bin"), b"\x00\x01\x02binary").expect("write bin");

    // 4. Outside secret file + symlink escaping workspace boundary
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
            yolo: true,
            config: Config::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("start session");
    let session_id = handle.session_id().clone();
    let _ = handle.next_event().await; // SessionStarted

    // Turn 1: baseline turn without mentions for system+tool cache stability comparison.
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

    // Turn 2: prompt mixing valid files, budget overflow, directory, binary, traversal, symlink escape, and email.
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

    // Inspect captured provider requests.
    {
        let seen = provider.seen.lock().expect("lock");
        assert_eq!(seen.len(), 2);

        // Prompt-cache invariant: system prompt and 7-tool catalog are byte-identical!
        assert_eq!(seen[0].system_prompt, seen[1].system_prompt);
        assert_eq!(seen[0].tools, seen[1].tools);

        // Turn 1 had no valid workspace mentions -> prompt untouched.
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
        // Small & medium files inlined within 24 KiB budget.
        assert!(content.contains("<file path=\"src/small.rs\""));
        assert!(content.contains("pub fn answer() -> u32 { 42 }"));
        assert!(content.contains("<file path=\"src/medium.rs\""));
        // Overflow file exceeds remaining 24 KiB budget -> concise line-count metadata header only!
        assert!(content.contains("<file path=\"src/overflow.rs\""));
        assert!(content.contains("lines=\"500\""));
        assert!(content.contains("exceeds 24 KiB pre-injection budget"));
        // Binary file safely omitted.
        assert!(content.contains("<file path=\"src/blob.bin\""));
        assert!(content.contains("binary file"));
        // Directory summarized with entry count & tool hint.
        assert!(content.contains("<directory path=\"src\" entries=\"4\""));
        assert!(content.contains("use ls, glob, or grep"));
        // Symlink escape and traversal never leak outside content!
        assert!(!content.contains("SUPER_SECRET_OUTSIDE_CONTENT"));
        assert!(!content.contains("escape_link.txt\""));
        // Sanity check total inlined content stays bounded.
        assert!(
            content.len() < prompt_with_mentions.len() + MAX_MENTION_INLINE_BYTES + 2048,
            "expanded prompt exceeded expected 24 KiB + header envelope: {}",
            content.len()
        );
    }

    // Durable journal & visual transcript replay preserve the CLEAN user prompt without raw XML dump!
    let raw_journal =
        std::fs::read_to_string(journal_path(sessions.path(), &session_id)).expect("journal");
    assert!(!raw_journal.contains("[Referenced workspace context]"));
    assert!(!raw_journal.contains("pub fn answer() -> u32 { 42 }"));

    let mut resumed = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            yolo: true,
            config: Config::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: Some(session_id),
            global_instructions_path: None,
        },
        Arc::clone(&provider) as Arc<dyn Provider>,
    )
    .await
    .expect("resume");
    let _ = resumed.next_event().await; // SessionStarted
    let Some(Event::SessionHistory { items }) = resumed.next_event().await else {
        panic!("expected SessionHistory");
    };
    assert!(items.iter().any(|item| matches!(
        item,
        HistoryItem::User { content } if content == &prompt_with_mentions
    )));
    resumed.shutdown().await.expect("shutdown resumed");
}

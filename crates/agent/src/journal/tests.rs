use std::collections::HashMap;

use std::time::Duration;

use super::*;

#[test]
fn resolves_xdg_data_home_before_home_fallback() {
    let env = HashMap::from([("XDG_DATA_HOME", "/custom/data"), ("HOME", "/home/tester")]);
    let dir =
        resolve_xdg_sessions_dir(|k| env.get(k).map(|v| (*v).to_string())).expect("xdg data home");
    assert_eq!(dir, PathBuf::from("/custom/data/oops/sessions"));

    let home_only = HashMap::from([("HOME", "/home/tester")]);
    let fallback = resolve_xdg_sessions_dir(|k| home_only.get(k).map(|v| (*v).to_string()))
        .expect("home fallback");
    assert_eq!(fallback, PathBuf::from("/home/tester/.oops/sessions"));

    let err = resolve_xdg_sessions_dir(|_| None).unwrap_err();
    assert!(matches!(err, AgentError::SessionsDirUnavailable));
}

#[tokio::test]
async fn lists_inspects_finds_latest_and_deletes_mixed_v1_and_v2_sessions() {
    let dir = tempfile::TempDir::new().expect("sessions dir");
    let ws_a = tempfile::TempDir::new().expect("ws a");
    let ws_b = tempfile::TempDir::new().expect("ws b");
    let canonical_a = fs::canonicalize(ws_a.path()).await.expect("canon a");
    let canonical_b = fs::canonicalize(ws_b.path()).await.expect("canon b");

    let v1_id = SessionId::parse("legacy-v1").expect("id");
    let v1_content = concat!(
        "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"legacy-v1\",\"model\":\"gpt-4o-mini\"}}\n",
        "{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{\"type\":\"user_message\",\"turn_id\":\"t1\",\"content\":\"legacy prompt\"}}\n",
        "{\"id\":\"e3\",\"parent_id\":\"e2\",\"payload\":{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}\n"
    );
    fs::write(journal_path(dir.path(), &v1_id), v1_content)
        .await
        .expect("write v1");

    let id_a = SessionId::parse("sess-a").expect("id a");
    let mut j_a = SessionJournal::create(
        dir.path(),
        &id_a,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        &canonical_a,
    )
    .await
    .expect("create a");
    let turn_a = TurnId::parse("t-a").expect("turn");
    j_a.append(JournalPayload::UserMessage {
        turn_id: turn_a.clone(),
        content: "inspect\nworkspace A".to_string(),
        mentions_expanded: false,
    })
    .await
    .expect("append user");
    j_a.append(JournalPayload::TurnCompleted {
        turn_id: turn_a,
        usage: None,
    })
    .await
    .expect("append completed");

    let id_b = SessionId::parse("sess-b").expect("id b");
    let _j_b = SessionJournal::create(
        dir.path(),
        &id_b,
        ProviderKind::OpenaiResponses,
        "gpt-4.1",
        &canonical_b,
    )
    .await
    .expect("create b");

    let all = list_sessions(dir.path(), None).await.expect("list all");
    assert_eq!(all.len(), 3);

    let only_a = list_sessions(dir.path(), Some(ws_a.path()))
        .await
        .expect("list ws a");
    assert_eq!(only_a.len(), 1);
    assert_eq!(only_a[0].session_id, id_a);
    assert_eq!(only_a[0].provider, Some(ProviderKind::Anthropic));
    assert_eq!(only_a[0].completed_turns, 1);
    assert_eq!(
        only_a[0].first_prompt.as_deref(),
        Some("inspect workspace A")
    );

    let latest = latest_session_for_workspace(dir.path(), ws_a.path())
        .await
        .expect("latest a")
        .expect("some latest");
    assert_eq!(latest.session_id, id_a);

    let legacy_summary = inspect_session(dir.path(), &v1_id)
        .await
        .expect("inspect v1");
    assert_eq!(legacy_summary.provider, None);
    assert_eq!(legacy_summary.workspace_root, None);
    assert_eq!(legacy_summary.completed_turns, 1);
    assert_eq!(
        legacy_summary.first_prompt.as_deref(),
        Some("legacy prompt")
    );

    delete_session(dir.path(), &id_b).await.expect("delete b");
    let missing = delete_session(dir.path(), &id_b).await.unwrap_err();
    assert!(matches!(missing, AgentError::SessionNotFound { .. }));
}

#[tokio::test]
async fn open_existing_inserts_newline_before_appending_to_unterminated_journal() {
    let dir = tempfile::TempDir::new().expect("sessions dir");
    let id = SessionId::parse("no-trailing-nl").expect("id");
    let path = journal_path(dir.path(), &id);
    let root_line = "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"no-trailing-nl\",\"model\":\"gpt-4o-mini\"}}";
    fs::write(&path, root_line).await.expect("write root");

    let (mut journal, _replay) = SessionJournal::open_existing(dir.path(), &id)
        .await
        .expect("open unterminated journal");
    let turn_id = TurnId::parse("turn-1").expect("turn id");
    journal
        .append(JournalPayload::UserMessage {
            turn_id: turn_id.clone(),
            content: "hello".to_string(),
            mentions_expanded: false,
        })
        .await
        .expect("append user message");
    journal
        .append(JournalPayload::TurnCompleted {
            turn_id,
            usage: None,
        })
        .await
        .expect("append turn completed");

    let raw = fs::read_to_string(&path).await.expect("read journal");
    assert!(raw.ends_with('\n'));
    assert_eq!(raw.lines().count(), 3);

    let (_reopened, replay) = SessionJournal::open_existing(dir.path(), &id)
        .await
        .expect("reopen journal cleanly");
    assert_eq!(replay.active_turns.len(), 1);
    let summary = inspect_session(dir.path(), &id)
        .await
        .expect("inspect journal");
    assert_eq!(summary.completed_turns, 1);
}

#[tokio::test]
async fn partial_write_rolls_back_and_unrecoverable_rollback_poisons_journal() {
    let dir = tempfile::TempDir::new().expect("sessions dir");
    let ws = tempfile::TempDir::new().expect("ws");
    let id = SessionId::parse("partial-write").expect("id");
    let path = journal_path(dir.path(), &id);

    let mut journal = SessionJournal::create(
        dir.path(),
        &id,
        ProviderKind::OpenaiChat,
        "gpt-4o-mini",
        ws.path(),
    )
    .await
    .expect("create journal");

    let before_partial = fs::read_to_string(&path).await.expect("read baseline");
    journal.inject_partial_write = true;
    let err = journal
        .append(JournalPayload::UserMessage {
            turn_id: TurnId::parse("t-fail").expect("turn"),
            content: "will fail partway".to_string(),
            mentions_expanded: false,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, AgentError::JournalIo { .. }));

    let after_rollback = fs::read_to_string(&path)
        .await
        .expect("read after rollback");
    assert_eq!(after_rollback, before_partial);

    let ok_turn = TurnId::parse("t-ok").expect("turn");
    journal
        .append(JournalPayload::UserMessage {
            turn_id: ok_turn.clone(),
            content: "recovered append".to_string(),
            mentions_expanded: false,
        })
        .await
        .expect("append after rollback must succeed");
    journal
        .append(JournalPayload::TurnCompleted {
            turn_id: ok_turn,
            usage: None,
        })
        .await
        .expect("append completion");

    let (_reopened, replay) = SessionJournal::open_existing(dir.path(), &id)
        .await
        .expect("journal remains valid after rollback");
    assert_eq!(replay.active_turns.len(), 1);

    let len_before_poison = fs::metadata(&path).await.expect("meta").len();
    journal.inject_partial_write = true;
    journal.inject_rollback_failure = true;
    let err = journal
        .append(JournalPayload::ConfigChanged {
            provider: ProviderKind::Anthropic,
            model: "claude-sonnet-4".to_string(),
        })
        .await
        .unwrap_err();
    assert!(matches!(err, AgentError::JournalIo { .. }));

    let len_after_poison_fail = fs::metadata(&path).await.expect("meta").len();
    assert!(len_after_poison_fail > len_before_poison);

    let poisoned_err = journal
        .append(JournalPayload::ConfigChanged {
            provider: ProviderKind::OpenaiResponses,
            model: "gpt-5".to_string(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(poisoned_err, AgentError::JournalIo { ref source, .. } if source.to_string().contains("poisoned")),
        "expected poisoned error, got {poisoned_err:?}"
    );
    assert_eq!(
        fs::metadata(&path).await.expect("meta").len(),
        len_after_poison_fail
    );
}

#[tokio::test]
async fn inspect_and_list_reject_structurally_corrupted_journals() {
    let dir = tempfile::TempDir::new().expect("sessions dir");
    let ws = tempfile::TempDir::new().expect("ws");
    let canonical_ws = fs::canonicalize(ws.path()).await.expect("canon ws");
    let ws_json = serde_json::to_string(&canonical_ws.display().to_string()).expect("ws json");

    let valid_id = SessionId::parse("healthy-session").expect("id");
    let _valid = SessionJournal::create(
        dir.path(),
        &valid_id,
        ProviderKind::OpenaiChat,
        "gpt-4o-mini",
        &canonical_ws,
    )
    .await
    .expect("create valid");

    let malformed_cases = [
        (
            "broken-parent",
            format!(
                "{{\"id\":\"e1\",\"parent_id\":null,\"payload\":{{\"type\":\"session_created\",\"session_id\":\"broken-parent\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n\
                 {{\"id\":\"e2\",\"parent_id\":\"ghost\",\"payload\":{{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}}}\n"
            ),
            2usize,
        ),
        (
            "self-parent",
            format!(
                "{{\"id\":\"e1\",\"parent_id\":null,\"payload\":{{\"type\":\"session_created\",\"session_id\":\"self-parent\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n\
                 {{\"id\":\"e2\",\"parent_id\":\"e2\",\"payload\":{{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}}}\n"
            ),
            2usize,
        ),
        (
            "duplicate-id",
            format!(
                "{{\"id\":\"e1\",\"parent_id\":null,\"payload\":{{\"type\":\"session_created\",\"session_id\":\"duplicate-id\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n\
                 {{\"id\":\"e1\",\"parent_id\":\"e1\",\"payload\":{{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}}}\n"
            ),
            2usize,
        ),
        (
            "duplicate-root",
            format!(
                "{{\"id\":\"e1\",\"parent_id\":null,\"payload\":{{\"type\":\"session_created\",\"session_id\":\"duplicate-root\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n\
                 {{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{{\"type\":\"session_created\",\"session_id\":\"duplicate-root\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n"
            ),
            2usize,
        ),
        (
            "non-root-first",
            format!(
                "{{\"id\":\"e1\",\"parent_id\":null,\"payload\":{{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}}}\n\
                 {{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{{\"type\":\"session_created\",\"session_id\":\"non-root-first\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n"
            ),
            1usize,
        ),
        (
            "root-with-parent",
            format!(
                "{{\"id\":\"e1\",\"parent_id\":\"e0\",\"payload\":{{\"type\":\"session_created\",\"session_id\":\"root-with-parent\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n"
            ),
            1usize,
        ),
        (
            "unsupported-version",
            format!(
                "{{\"version\":99,\"id\":\"e1\",\"parent_id\":null,\"payload\":{{\"type\":\"session_created\",\"session_id\":\"unsupported-version\",\"model\":\"m\",\"workspace_root\":{ws_json}}}}}\n"
            ),
            1usize,
        ),
    ];

    for (name, body, expected_line) in malformed_cases {
        let id = SessionId::parse(name).expect("valid id");
        fs::write(journal_path(dir.path(), &id), body)
            .await
            .expect("write malformed");
        let err = inspect_session(dir.path(), &id).await.unwrap_err();
        assert!(
            matches!(
                err,
                AgentError::CorruptedJournal {
                    ref session_id,
                    line,
                    ..
                } if session_id == &id && line == expected_line
            ),
            "expected CorruptedJournal at line {expected_line} for {name}, got {err:?}"
        );
    }

    let listed = list_sessions(dir.path(), Some(ws.path()))
        .await
        .expect("list sessions");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, valid_id);

    let latest = latest_session_for_workspace(dir.path(), ws.path())
        .await
        .expect("latest")
        .expect("some latest");
    assert_eq!(latest.session_id, valid_id);
}

#[tokio::test]
async fn list_and_latest_sort_same_second_sessions_by_subsecond_mtime() {
    let dir = tempfile::TempDir::new().expect("sessions dir");
    let ws = tempfile::TempDir::new().expect("ws");
    let canonical_ws = fs::canonicalize(ws.path()).await.expect("canon ws");

    let older_id = SessionId::parse("zzzz-older").expect("older id");
    let newer_id = SessionId::parse("aaaa-newer").expect("newer id");

    let _older = SessionJournal::create(
        dir.path(),
        &older_id,
        ProviderKind::OpenaiChat,
        "gpt-4o-mini",
        &canonical_ws,
    )
    .await
    .expect("create older");
    let _newer = SessionJournal::create(
        dir.path(),
        &newer_id,
        ProviderKind::OpenaiChat,
        "gpt-4o-mini",
        &canonical_ws,
    )
    .await
    .expect("create newer");

    let older_time = UNIX_EPOCH + Duration::new(1_700_000_000, 100_000_000);
    let newer_time = UNIX_EPOCH + Duration::new(1_700_000_000, 900_000_000);
    std::fs::File::options()
        .write(true)
        .open(journal_path(dir.path(), &older_id))
        .expect("open older")
        .set_modified(older_time)
        .expect("set older mtime");
    std::fs::File::options()
        .write(true)
        .open(journal_path(dir.path(), &newer_id))
        .expect("open newer")
        .set_modified(newer_time)
        .expect("set newer mtime");

    let listed = list_sessions(dir.path(), Some(ws.path()))
        .await
        .expect("list sessions");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].session_id, newer_id);
    assert_eq!(listed[1].session_id, older_id);
    assert_eq!(listed[0].updated_at_epoch_secs, 1_700_000_000);
    assert_eq!(listed[1].updated_at_epoch_secs, 1_700_000_000);

    let latest = latest_session_for_workspace(dir.path(), ws.path())
        .await
        .expect("latest")
        .expect("some latest");
    assert_eq!(latest.session_id, newer_id);
}

#[tokio::test]
async fn replays_legacy_flat_thinking_and_ordered_multi_block_thinking_journals() {
    let dir = tempfile::TempDir::new().expect("sessions dir");

    let legacy_id = SessionId::parse("legacy-thinking").expect("id");
    let legacy_jsonl = concat!(
        "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"legacy-thinking\",\"model\":\"claude-sonnet-4\",\"provider\":\"anthropic\"}}\n",
        "{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{\"type\":\"user_message\",\"turn_id\":\"t1\",\"content\":\"hi\"}}\n",
        "{\"id\":\"e3\",\"parent_id\":\"e2\",\"payload\":{\"type\":\"assistant_message\",\"turn_id\":\"t1\",\"content\":\"done\",\"thinking\":\"legacy plan\",\"thinking_signature\":\"sig-old\",\"redacted_thinking\":[\"blob-old\"],\"tool_calls\":[]}}\n",
        "{\"id\":\"e4\",\"parent_id\":\"e3\",\"payload\":{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}\n"
    );
    fs::write(journal_path(dir.path(), &legacy_id), legacy_jsonl)
        .await
        .expect("write legacy");

    let (_journal, replay) = SessionJournal::open_existing(dir.path(), &legacy_id)
        .await
        .expect("open legacy thinking");
    assert_eq!(replay.active_turns.len(), 1);
    assert_eq!(
        replay.active_turns[0].messages[1],
        Message::Assistant {
            content: "done".to_string(),
            thinking_blocks: vec![
                ThinkingBlock::Thinking {
                    text: "legacy plan".to_string(),
                    signature: Some("sig-old".to_string()),
                },
                ThinkingBlock::Redacted {
                    data: "blob-old".to_string(),
                },
            ],
            tool_calls: Vec::new(),
        }
    );
    assert_eq!(
        replay.transcript,
        vec![
            HistoryItem::User {
                content: "hi".to_string(),
            },
            HistoryItem::Thinking {
                content: "legacy plan".to_string(),
            },
            HistoryItem::Assistant {
                content: "done".to_string(),
            },
        ]
    );

    let ordered_id = SessionId::parse("ordered-thinking").expect("id");
    let ws = tempfile::TempDir::new().expect("ws");
    let mut j = SessionJournal::create(
        dir.path(),
        &ordered_id,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        ws.path(),
    )
    .await
    .expect("create ordered");
    let turn_id = TurnId::parse("t-ord").expect("turn");
    j.append(JournalPayload::UserMessage {
        turn_id: turn_id.clone(),
        content: "check".to_string(),
        mentions_expanded: false,
    })
    .await
    .expect("append user");
    let expected_blocks = vec![
        ThinkingBlock::Redacted {
            data: "enc-0".to_string(),
        },
        ThinkingBlock::Thinking {
            text: "part 1".to_string(),
            signature: Some("sig-1".to_string()),
        },
        ThinkingBlock::Thinking {
            text: "part 2".to_string(),
            signature: Some("sig-2".to_string()),
        },
    ];
    j.append(JournalPayload::AssistantMessage {
        turn_id: turn_id.clone(),
        content: "answer".to_string(),
        thinking_blocks: expected_blocks.clone(),
        tool_calls: Vec::new(),
    })
    .await
    .expect("append assistant");
    j.append(JournalPayload::TurnCompleted {
        turn_id,
        usage: None,
    })
    .await
    .expect("append completed");

    let (_reopened, replay_ord) = SessionJournal::open_existing(dir.path(), &ordered_id)
        .await
        .expect("reopen ordered");
    assert_eq!(
        replay_ord.active_turns[0].messages[1],
        Message::Assistant {
            content: "answer".to_string(),
            thinking_blocks: expected_blocks,
            tool_calls: Vec::new(),
        }
    );
    assert_eq!(
        replay_ord.transcript,
        vec![
            HistoryItem::User {
                content: "check".to_string(),
            },
            HistoryItem::Thinking {
                content: "part 1".to_string(),
            },
            HistoryItem::Thinking {
                content: "part 2".to_string(),
            },
            HistoryItem::Assistant {
                content: "answer".to_string(),
            },
        ]
    );
}

#[tokio::test]
async fn fork_session_copies_history_and_usage_without_mutating_source_journal() {
    let dir = tempfile::TempDir::new().expect("sessions dir");
    let ws = tempfile::TempDir::new().expect("ws");
    let source_id = SessionId::parse("source-sess").expect("id");

    let mut source = SessionJournal::create(
        dir.path(),
        &source_id,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        ws.path(),
    )
    .await
    .expect("create source");
    let t1 = TurnId::parse("turn-1").expect("turn 1");
    source
        .append(JournalPayload::UserMessage {
            turn_id: t1.clone(),
            content: "first prompt".to_string(),
            mentions_expanded: false,
        })
        .await
        .expect("append user");
    source
        .append(JournalPayload::AssistantMessage {
            turn_id: t1.clone(),
            content: "first answer".to_string(),
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
        })
        .await
        .expect("append assistant");
    source
        .append(JournalPayload::TurnCompleted {
            turn_id: t1,
            usage: Some(TokenUsage {
                input_tokens: 500,
                output_tokens: 120,
                cache_read_tokens: 200,
                cache_write_tokens: 50,
            }),
        })
        .await
        .expect("append completed");
    drop(source);

    let source_path = journal_path(dir.path(), &source_id);
    let source_bytes_before = fs::read(&source_path).await.expect("read source before");

    let forked_id = fork_session(dir.path(), &source_id)
        .await
        .expect("fork session");
    assert_ne!(forked_id, source_id);

    let (mut forked_journal, replay) = SessionJournal::open_existing(dir.path(), &forked_id)
        .await
        .expect("open forked");
    assert_eq!(replay.active_turns.len(), 1);
    assert_eq!(replay.session_usage.input_tokens, 500);
    assert_eq!(replay.session_usage.output_tokens, 120);
    assert_eq!(replay.session_usage.cache_read_tokens, 200);
    assert_eq!(replay.session_usage.cache_write_tokens, 50);

    let t2 = TurnId::parse("turn-2").expect("turn 2");
    forked_journal
        .append(JournalPayload::UserMessage {
            turn_id: t2.clone(),
            content: "forked follow-up".to_string(),
            mentions_expanded: false,
        })
        .await
        .expect("append fork turn");
    forked_journal
        .append(JournalPayload::TurnCompleted {
            turn_id: t2,
            usage: None,
        })
        .await
        .expect("complete fork turn");

    // Source journal remains byte-for-byte identical after forked session appends turns.
    let source_bytes_after = fs::read(&source_path).await.expect("read source after");
    assert_eq!(source_bytes_after, source_bytes_before);

    let forked_summary = inspect_session(dir.path(), &forked_id)
        .await
        .expect("inspect forked");
    assert_eq!(forked_summary.completed_turns, 2);
}

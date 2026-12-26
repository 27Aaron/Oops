use oops_proto::{ContentBlock, ToolCallId};

use super::*;
use crate::test_support::TestDir;

fn temp_dirs(tag: &str) -> (TestDir, WorkspaceRoot, SessionStore) {
    let base = TestDir::new(tag);
    let repo = base.join("repo");
    let data = base.join("data");
    fs::create_dir_all(&repo).unwrap();
    let ws = WorkspaceRoot::new(&repo).unwrap();
    let store = SessionStore::new(data);
    (base, ws, store)
}

#[test]
fn create_append_flush_and_reopen_restores_messages() {
    let (_base, ws, store) = temp_dirs("roundtrip");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let path = timeline.path().unwrap().to_path_buf();
    assert!(!path.starts_with(ws.path()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    let e1 = timeline
        .append_message(Message::user_text("hi"))
        .unwrap()
        .unwrap();
    let e2 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "hello".into(),
        }]))
        .unwrap()
        .unwrap();
    assert_eq!(timeline.head(), Some(&e2));
    let id = timeline.session_id().unwrap().clone();
    drop(timeline);

    let reopened = store.open(&ws, &id).unwrap();
    assert_eq!(reopened.head(), Some(&e2));
    assert_eq!(reopened.messages().len(), 2);
    assert_eq!(reopened.messages()[0], Message::user_text("hi"));
    assert_eq!(reopened.entry_ids, vec![Some(e1.clone()), Some(e2)]);
    assert_eq!(e1, EntryId::from_seq(1));
}

#[test]
fn replays_only_active_branch_via_parent_links() {
    let entries = vec![
        SessionEntry {
            id: EntryId::from_seq(1),
            parent_id: None,
            timestamp_ms: 1,
            kind: EntryKind::Message {
                message: Message::user_text("root"),
            },
        },
        SessionEntry {
            id: EntryId::from_seq(2),
            parent_id: Some(EntryId::from_seq(1)),
            timestamp_ms: 2,
            kind: EntryKind::Message {
                message: Message::user_text("abandoned branch"),
            },
        },
        SessionEntry {
            id: EntryId::from_seq(3),
            parent_id: Some(EntryId::from_seq(1)),
            timestamp_ms: 3,
            kind: EntryKind::Message {
                message: Message::user_text("active branch"),
            },
        },
    ];

    let history: Vec<Message> = replay_entries_with_ids(&entries, Some(&EntryId::from_seq(3)))
        .into_iter()
        .map(|(m, _)| m)
        .collect();
    assert_eq!(
        history,
        vec![
            Message::user_text("root"),
            Message::user_text("active branch")
        ]
    );
}

#[test]
fn compaction_appends_without_deleting_history_and_replays_tail() {
    let (_base, ws, store) = temp_dirs("compact");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let _e1 = timeline
        .append_message(Message::user_text("old 1"))
        .unwrap();
    let _e2 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "old 2".into(),
        }]))
        .unwrap();
    let e3 = timeline
        .append_message(Message::user_text("recent 1"))
        .unwrap()
        .unwrap();
    let e4 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "recent 2".into(),
        }]))
        .unwrap()
        .unwrap();
    let comp = timeline.commit_compaction(2, "earlier summary").unwrap();
    assert_eq!(comp.kept_messages, 2);
    assert!(comp.entry_id.is_some());
    let e6 = timeline
        .append_message(Message::user_text("after"))
        .unwrap()
        .unwrap();
    let id = timeline.session_id().unwrap().clone();
    let path = timeline.path().unwrap().to_path_buf();
    drop(timeline);

    let line_count = fs::read_to_string(&path).unwrap().lines().count();
    assert_eq!(line_count, 7);

    let reopened = store.open(&ws, &id).unwrap();
    assert_eq!(reopened.messages().len(), 5);
    assert!(matches!(
        &reopened.messages()[0].content[0],
        ContentBlock::Text { text } if text.contains("earlier summary")
    ));
    assert_eq!(reopened.messages()[2], Message::user_text("recent 1"));
    assert_eq!(reopened.messages()[4], Message::user_text("after"));
    assert_eq!(
        reopened.entry_ids,
        vec![None, None, Some(e3), Some(e4), Some(e6)]
    );
}

#[test]
fn checkout_forks_from_closed_assistant_entry_and_rejects_user_boundary() {
    let (_base, ws, store) = temp_dirs("fork");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let e1 = timeline
        .append_message(Message::user_text("root"))
        .unwrap()
        .unwrap();
    let e2 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "root reply".into(),
        }]))
        .unwrap()
        .unwrap();
    let e3 = timeline
        .append_message(Message::user_text("branch A prompt"))
        .unwrap()
        .unwrap();
    let _e4 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "branch A reply".into(),
        }]))
        .unwrap();

    // 禁止检出到未闭合的 User 节点，否则下一轮提问会形成连续两条 User 消息。
    assert!(matches!(timeline.checkout(&e1), Err(OopsError::Config(_))));
    assert!(matches!(timeline.checkout(&e3), Err(OopsError::Config(_))));

    let count = timeline.checkout(&e2).unwrap();
    assert_eq!(count, 2);
    assert_eq!(timeline.entry_ids, vec![Some(e1), Some(e2.clone())]);
    let e5 = timeline
        .append_message(Message::user_text("branch B prompt"))
        .unwrap()
        .unwrap();

    let (_, _, tree) = timeline.list_tree().unwrap();
    assert_eq!(tree.len(), 5);
    assert_eq!(tree[2].parent_id, Some(e2.clone()));
    assert_eq!(tree[4].parent_id, Some(e2));
    assert!(tree[4].is_head);
    assert_eq!(tree[4].id, e5);
}

#[test]
fn tolerates_single_truncated_trailing_line_and_rejects_midfile_corruption() {
    let (_base, ws, store) = temp_dirs("truncated_tail");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let e1 = timeline
        .append_message(Message::user_text("ok 1"))
        .unwrap()
        .unwrap();
    let id = timeline.session_id().unwrap().clone();
    let path = timeline.path().unwrap().to_path_buf();
    drop(timeline);

    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(br#"{"record":"entry","id":"e-2","broken"#)
        .unwrap();
    drop(f);

    let mut reopened = store.open(&ws, &id).unwrap();
    assert_eq!(reopened.messages(), &[Message::user_text("ok 1")]);
    assert_eq!(reopened.head(), Some(&e1));

    let e2 = reopened
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "ok 2".into(),
        }]))
        .unwrap()
        .unwrap();
    assert_eq!(e2, EntryId::from_seq(2));
    drop(reopened);

    let reopened2 = store.open(&ws, &id).unwrap();
    assert_eq!(reopened2.messages().len(), 2);

    let mut raw = fs::read_to_string(&path).unwrap();
    raw.push_str("{broken mid line\n");
    raw.push_str(
        r#"{"record":"entry","id":"e-3","parent_id":"e-2","timestamp_ms":1,"kind":{"type":"message","message":{"role":"user","content":[{"type":"text","text":"tail"}]}}}"#,
    );
    raw.push('\n');
    fs::write(&path, raw).unwrap();
    assert!(matches!(store.open(&ws, &id), Err(OopsError::Protocol(_))));
}

#[test]
fn cycle_detection_stops_without_duplicating_messages() {
    let entries = vec![
        SessionEntry {
            id: EntryId::from_seq(1),
            parent_id: Some(EntryId::from_seq(2)),
            timestamp_ms: 1,
            kind: EntryKind::Message {
                message: Message::user_text("a"),
            },
        },
        SessionEntry {
            id: EntryId::from_seq(2),
            parent_id: Some(EntryId::from_seq(1)),
            timestamp_ms: 2,
            kind: EntryKind::Message {
                message: Message::assistant(vec![ContentBlock::Text { text: "b".into() }]),
            },
        },
    ];

    let msgs = replay_entries_with_ids(&entries, Some(&EntryId::from_seq(2)));
    assert_eq!(msgs.len(), 2);
}

#[test]
fn next_entry_seq_uses_max_existing_seq_plus_one() {
    let (_base, ws, store) = temp_dirs("seq_gap");
    let timeline = store.create(&ws, "test-model").unwrap();
    let id = timeline.session_id().unwrap().clone();
    let path = timeline.path().unwrap().to_path_buf();
    drop(timeline);

    let gap_entry = JournalRecord::Entry(SessionEntry {
        id: EntryId::from_seq(10),
        parent_id: None,
        timestamp_ms: 1,
        kind: EntryKind::Message {
            message: Message::user_text("jumped"),
        },
    });
    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(f, "{}", serde_json::to_string(&gap_entry).unwrap()).unwrap();
    drop(f);

    let mut reopened = store.open(&ws, &id).unwrap();
    let next = reopened
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "after gap".into(),
        }]))
        .unwrap()
        .unwrap();
    assert_eq!(next, EntryId::from_seq(11));
}

#[test]
fn session_id_includes_pid_and_xdg_data_home_requires_absolute_path() {
    let (_base, ws, store) = temp_dirs("pid_xdg");
    let timeline = store.create(&ws, "test-model").unwrap();
    let pid_segment = format!("-{}-", std::process::id());
    assert!(
        timeline
            .session_id()
            .unwrap()
            .as_str()
            .contains(&pid_segment),
        "expected pid segment {pid_segment} in {}",
        timeline.session_id().unwrap()
    );

    let home = Some(PathBuf::from("/home/tester"));
    assert_eq!(
        resolve_data_home(Some(OsStr::new("/var/data")), home.clone()).unwrap(),
        PathBuf::from("/var/data")
    );
    assert_eq!(
        resolve_data_home(Some(OsStr::new("   ")), home.clone()).unwrap(),
        PathBuf::from("/home/tester/.local/share")
    );
    assert_eq!(
        resolve_data_home(Some(OsStr::new("relative/path")), home.clone()).unwrap(),
        PathBuf::from("/home/tester/.local/share")
    );
    assert_eq!(
        resolve_data_home(None, home).unwrap(),
        PathBuf::from("/home/tester/.local/share")
    );
}

#[test]
fn open_and_checkout_preserve_ids_across_compaction_in_single_pass() {
    let (_base, ws, store) = temp_dirs("replay_ids");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let e1 = timeline
        .append_message(Message::user_text("u1"))
        .unwrap()
        .unwrap();
    let _e2 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "a1".into(),
        }]))
        .unwrap();
    let e3 = timeline
        .append_message(Message::user_text("u2"))
        .unwrap()
        .unwrap();
    let e4 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "a2".into(),
        }]))
        .unwrap()
        .unwrap();
    let _c = timeline.commit_compaction(2, "sum").unwrap();
    let e6 = timeline
        .append_message(Message::user_text("u3"))
        .unwrap()
        .unwrap();
    let id = timeline.session_id().unwrap().clone();
    drop(timeline);

    let mut reopened = store.open(&ws, &id).unwrap();
    assert_eq!(reopened.messages().len(), 5);
    assert_eq!(
        reopened.entry_ids,
        vec![None, None, Some(e3.clone()), Some(e4.clone()), Some(e6)]
    );
    assert_eq!(reopened.messages()[2], Message::user_text("u2"));
    assert_eq!(reopened.messages()[4], Message::user_text("u3"));

    let count = reopened.checkout(&e4).unwrap();
    assert_eq!(count, 4);
    assert_eq!(reopened.entry_ids[0], Some(e1));
    assert_eq!(reopened.entry_ids[2], Some(e3));
    assert_eq!(reopened.entry_ids[3], Some(e4));
}

#[test]
fn checkout_rejects_unclosed_assistant_tool_use_and_tool_result_entries() {
    let (_base, ws, store) = temp_dirs("checkout_tool_use");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let _e1 = timeline.append_message(Message::user_text("run")).unwrap();
    let e2 = timeline
        .append_message(Message::assistant(vec![ContentBlock::ToolUse {
            id: ToolCallId::parse("c1").unwrap(),
            name: "read".into(),
            input_json: "{}".into(),
        }]))
        .unwrap()
        .unwrap();
    let e3 = timeline
        .append_message(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: ToolCallId::parse("c1").unwrap(),
                content: "ok".into(),
                is_error: false,
            }],
        })
        .unwrap()
        .unwrap();
    let e4 = timeline
        .append_message(Message::assistant(vec![ContentBlock::Text {
            text: "done".into(),
        }]))
        .unwrap()
        .unwrap();

    assert!(matches!(timeline.checkout(&e2), Err(OopsError::Config(_))));
    assert!(matches!(timeline.checkout(&e3), Err(OopsError::Config(_))));
    assert_eq!(timeline.head(), Some(&e4));

    assert!(timeline.checkout(&e4).is_ok());
    assert_eq!(timeline.head(), Some(&e4));
}

#[test]
fn open_validates_header_and_unique_entry_ids() {
    let (_base, ws, store) = temp_dirs("header_validation");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let id = timeline.session_id().unwrap().clone();
    let path = timeline.path().unwrap().to_path_buf();
    let _ = timeline.append_message(Message::user_text("hi")).unwrap();
    drop(timeline);

    // 重复追加同一个 EntryId 必须作为协议损坏报错。
    let dup = JournalRecord::Entry(SessionEntry {
        id: EntryId::from_seq(1),
        parent_id: None,
        timestamp_ms: 2,
        kind: EntryKind::Message {
            message: Message::assistant(vec![ContentBlock::Text { text: "dup".into() }]),
        },
    });
    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(f, "{}", serde_json::to_string(&dup).unwrap()).unwrap();
    drop(f);
    assert!(matches!(store.open(&ws, &id), Err(OopsError::Protocol(_))));

    // Entry 出现在 Header 之前或 Header 的 session_id 不匹配也必须报错。
    let entry_only = serde_json::to_string(&JournalRecord::Entry(SessionEntry {
        id: EntryId::from_seq(1),
        parent_id: None,
        timestamp_ms: 1,
        kind: EntryKind::Message {
            message: Message::user_text("no header"),
        },
    }))
    .unwrap();
    fs::write(&path, format!("{entry_only}\n{entry_only}\n")).unwrap();
    assert!(matches!(store.open(&ws, &id), Err(OopsError::Protocol(_))));

    let wrong_header = serde_json::to_string(&JournalRecord::Header(SessionHeader {
        schema_version: SESSION_SCHEMA_VERSION,
        session_id: SessionId::from_parts(999, 1, 1),
        cwd: ws.path().to_string_lossy().into_owned(),
        model: "test-model".into(),
        created_at_ms: 1,
    }))
    .unwrap();
    fs::write(&path, format!("{wrong_header}\n")).unwrap();
    assert!(matches!(store.open(&ws, &id), Err(OopsError::Protocol(_))));
}

#[test]
fn repair_unclosed_turn_heals_stranded_tool_use_and_trailing_user() {
    let (_base, ws, store) = temp_dirs("repair_unclosed");
    let mut timeline = store.create(&ws, "test-model").unwrap();
    let id = timeline.session_id().unwrap().clone();
    let _ = timeline.append_message(Message::user_text("run")).unwrap();
    let _ = timeline
        .append_message(Message::assistant(vec![ContentBlock::ToolUse {
            id: ToolCallId::parse("c1").unwrap(),
            name: "bash".into(),
            input_json: r#"{"command":"echo 1"}"#.into(),
        }]))
        .unwrap();
    drop(timeline);

    let mut reopened = store.open(&ws, &id).unwrap();
    reopened.repair_unclosed_turn().unwrap();
    assert_eq!(reopened.messages().len(), 4);
    assert_eq!(reopened.messages()[2].role, Role::User);
    assert!(matches!(
        &reopened.messages()[2].content[0],
        ContentBlock::ToolResult {
            tool_use_id,
            is_error: true,
            ..
        } if tool_use_id.as_str() == "c1"
    ));
    assert_eq!(reopened.messages()[3].role, Role::Assistant);
}

#[test]
fn in_memory_timeline_maintains_staged_turn_alternation_and_disables_tree_ops() {
    let mut timeline = SessionTimeline::in_memory(Vec::new());
    assert!(!timeline.has_journal());
    assert!(matches!(timeline.list_tree(), Err(OopsError::Config(_))));
    assert!(matches!(
        timeline.checkout(&EntryId::from_seq(1)),
        Err(OopsError::Config(_))
    ));

    timeline.stage_user(Message::user_text("cancelled first"));
    timeline.unstage_user();
    assert!(timeline.messages().is_empty());

    timeline.stage_user(Message::user_text("hello"));
    timeline
        .commit_staged_user_and_assistant(Message::assistant(vec![ContentBlock::Text {
            text: "world".into(),
        }]))
        .unwrap();
    assert_eq!(timeline.messages().len(), 2);

    timeline
        .append_tool_result_or_close(Message::user_text("trailing user"))
        .unwrap();
    timeline.close_trailing_user("[closed]").unwrap();
    assert_eq!(timeline.messages().len(), 4);
    assert_eq!(timeline.messages().last().unwrap().role, Role::Assistant);
}

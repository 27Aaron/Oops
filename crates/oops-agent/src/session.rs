use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_proto::{
    BranchNode, ContentBlock, EntryId, EntryKind, JournalRecord, Message, OopsError, Role,
    SESSION_SCHEMA_VERSION, SessionEntry, SessionHeader, SessionId,
};

use crate::workspace::WorkspaceRoot;

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct SessionStore {
    root_dir: PathBuf,
}

impl SessionStore {
    pub fn default_root() -> Result<Self, OopsError> {
        let xdg = std::env::var_os("XDG_DATA_HOME");
        let base = resolve_data_home(xdg.as_deref(), dirs::home_dir())?;
        Ok(Self {
            root_dir: base.join("oops").join("sessions"),
        })
    }

    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    pub fn create(
        &self,
        workspace: &WorkspaceRoot,
        model: &str,
    ) -> Result<SessionJournal, OopsError> {
        let dir = self.workspace_dir(workspace);
        fs::create_dir_all(&dir).map_err(|err| {
            OopsError::Io(format!(
                "failed to create session directory {}: {err}",
                dir.display()
            ))
        })?;

        let now_ms = unix_millis();
        let pid = std::process::id();
        let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let session_id = SessionId::new(format!("sess-{now_ms}-{pid}-{seq}"));
        let path = dir.join(format!("{}.jsonl", session_id.as_str()));

        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)
            .map_err(|err| {
                OopsError::Io(format!(
                    "failed to create session file {}: {err}",
                    path.display()
                ))
            })?;

        let mut journal = SessionJournal {
            session_id: session_id.clone(),
            path,
            writer: BufWriter::new(file),
            head: None,
            next_entry_seq: 1,
        };

        let header = JournalRecord::Header(SessionHeader {
            schema_version: SESSION_SCHEMA_VERSION,
            session_id,
            cwd: workspace.path().to_string_lossy().into_owned(),
            model: model.to_owned(),
            created_at_ms: now_ms,
        });
        journal.write_record(&header)?;
        Ok(journal)
    }

    pub fn open(
        &self,
        workspace: &WorkspaceRoot,
        session_id: &SessionId,
    ) -> Result<(SessionJournal, Vec<Message>), OopsError> {
        validate_session_id(session_id)?;
        let path = self
            .workspace_dir(workspace)
            .join(format!("{}.jsonl", session_id.as_str()));

        let parsed = parse_journal_file(&path, Some(session_id))?;
        let header = parsed.header.ok_or_else(|| {
            OopsError::Protocol(format!("session `{session_id}` is missing header record"))
        })?;
        validate_session_id(&header.session_id)?;

        // 若文件末尾存在崩溃截断的残行，截断回退到最后一条合法记录末尾，避免后续追加粘连。
        if parsed.truncated_tail {
            let repair_file = OpenOptions::new().write(true).open(&path).map_err(|err| {
                OopsError::Io(format!(
                    "failed to repair truncated session {}: {err}",
                    path.display()
                ))
            })?;
            repair_file
                .set_len(parsed.valid_end_offset)
                .and_then(|()| repair_file.sync_data())
                .map_err(|err| {
                    OopsError::Io(format!(
                        "failed to truncate corrupt tail in {}: {err}",
                        path.display()
                    ))
                })?;
        }

        let head = parsed.entries.last().map(|e| e.id.clone());
        let next_entry_seq = compute_next_entry_seq(&parsed.entries);
        let messages = replay_active_branch(&parsed.entries, head.as_ref());

        let append_file = OpenOptions::new().append(true).open(&path).map_err(|err| {
            OopsError::Io(format!(
                "failed to open session {} for append: {err}",
                path.display()
            ))
        })?;

        let journal = SessionJournal {
            session_id: header.session_id,
            path,
            writer: BufWriter::new(append_file),
            head,
            next_entry_seq,
        };
        Ok((journal, messages))
    }

    fn workspace_dir(&self, workspace: &WorkspaceRoot) -> PathBuf {
        let hash = fnv1a_64(workspace.path().to_string_lossy().as_bytes());
        self.root_dir.join(format!("{hash:016x}"))
    }
}

pub struct SessionJournal {
    session_id: SessionId,
    path: PathBuf,
    writer: BufWriter<File>,
    head: Option<EntryId>,
    next_entry_seq: u64,
}

impl SessionJournal {
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn head(&self) -> Option<&EntryId> {
        self.head.as_ref()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 追加消息并 `flush` 落盘。
    pub fn append_message(&mut self, message: &Message) -> Result<EntryId, OopsError> {
        self.append_kind(EntryKind::Message {
            message: message.clone(),
        })
    }

    /// 追加压缩摘要节点并 `flush` 落盘。
    pub fn append_compaction(
        &mut self,
        summary: &str,
        kept_from_entry_id: Option<EntryId>,
    ) -> Result<EntryId, OopsError> {
        self.append_kind(EntryKind::Compaction {
            summary: summary.to_owned(),
            kept_from_entry_id,
        })
    }

    fn append_kind(&mut self, kind: EntryKind) -> Result<EntryId, OopsError> {
        let entry_id = EntryId::new(format!("e-{}", self.next_entry_seq));
        let entry = SessionEntry {
            id: entry_id.clone(),
            parent_id: self.head.clone(),
            timestamp_ms: unix_millis(),
            kind,
        };
        self.write_record(&JournalRecord::Entry(entry))?;
        self.head = Some(entry_id.clone());
        self.next_entry_seq += 1;
        Ok(entry_id)
    }

    pub fn list_tree(&self) -> Result<Vec<BranchNode>, OopsError> {
        let entries = read_entries_from_path(&self.path)?;
        Ok(entries
            .into_iter()
            .map(|entry| {
                let is_head = self.head.as_ref() == Some(&entry.id);
                let (role, preview, is_compaction) = match &entry.kind {
                    EntryKind::Message { message } => {
                        (Some(message.role), summarize_message(message), false)
                    }
                    EntryKind::Compaction { summary, .. } => {
                        (None, first_line_preview(summary, 60), true)
                    }
                };
                BranchNode {
                    id: entry.id,
                    parent_id: entry.parent_id,
                    role,
                    preview,
                    is_head,
                    is_compaction,
                }
            })
            .collect())
    }

    /// 回放当前活动分支，保留每条消息对应的真实 `EntryId`（合成摘要消息为 `None`）。
    pub fn replay_active_branch_with_ids(
        &self,
    ) -> Result<Vec<(Message, Option<EntryId>)>, OopsError> {
        let entries = read_entries_from_path(&self.path)?;
        Ok(replay_entries_with_ids(&entries, self.head.as_ref()))
    }

    /// 切换活动分支头指针到 `target`，后续追加将从该节点分叉。
    pub fn checkout(
        &mut self,
        target: &EntryId,
    ) -> Result<(Vec<Message>, Vec<Option<EntryId>>), OopsError> {
        let entries = read_entries_from_path(&self.path)?;
        if !entries.iter().any(|e| &e.id == target) {
            return Err(OopsError::Config(format!("unknown entry id `{target}`")));
        }
        let pairs = replay_entries_with_ids(&entries, Some(target));
        // 禁止停在未闭合的 Assistant(ToolUse) 节点，避免留下悬空工具调用。
        if pairs
            .last()
            .is_some_and(|(msg, _)| has_unclosed_tool_use(msg))
        {
            return Err(OopsError::Config(format!(
                "cannot checkout entry `{target}`: unclosed assistant tool_use without tool_result"
            )));
        }
        self.head = Some(target.clone());
        let (messages, entry_ids) = pairs.into_iter().unzip();
        Ok((messages, entry_ids))
    }

    fn write_record(&mut self, record: &JournalRecord) -> Result<(), OopsError> {
        let mut line = serde_json::to_string(record).map_err(|err| {
            OopsError::Internal(format!("failed to serialize session record: {err}"))
        })?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.flush())
            .and_then(|()| self.writer.get_ref().sync_data())
            .map_err(|err| {
                OopsError::Io(format!(
                    "failed to flush session {}: {err}",
                    self.path.display()
                ))
            })
    }
}

struct ParsedJournal {
    header: Option<SessionHeader>,
    entries: Vec<SessionEntry>,
    valid_end_offset: u64,
    truncated_tail: bool,
}

fn parse_journal_file(
    path: &Path,
    not_found_session_id: Option<&SessionId>,
) -> Result<ParsedJournal, OopsError> {
    let read_file = File::open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound
            && let Some(id) = not_found_session_id
        {
            OopsError::Config(format!("session `{id}` not found"))
        } else {
            OopsError::Io(format!("failed to open {}: {err}", path.display()))
        }
    })?;

    let mut reader = BufReader::new(read_file);
    let mut header: Option<SessionHeader> = None;
    let mut entries: Vec<SessionEntry> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut line_no: usize = 0;
    let mut offset: u64 = 0;
    let mut valid_end_offset: u64 = 0;
    let mut pending_corrupt: Option<(usize, String)> = None;

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).map_err(|err| {
            OopsError::Io(format!(
                "failed reading session line {}: {err}",
                line_no + 1
            ))
        })?;
        if n == 0 {
            break;
        }
        line_no += 1;
        let line_start = offset;
        offset = offset.saturating_add(n as u64);

        if buf.iter().all(|b| b.is_ascii_whitespace()) {
            if pending_corrupt.is_none() {
                valid_end_offset = offset;
            }
            continue;
        }

        let parsed_record = std::str::from_utf8(&buf)
            .map_err(|err| err.to_string())
            .and_then(|line| {
                serde_json::from_str::<JournalRecord>(line).map_err(|err| err.to_string())
            });

        match parsed_record {
            Ok(record) => {
                if let Some((bad_line, bad_err)) = pending_corrupt {
                    return Err(OopsError::Protocol(format!(
                        "corrupt session record at line {bad_line}: {bad_err}"
                    )));
                }
                match record {
                    JournalRecord::Header(h) => {
                        if h.schema_version != SESSION_SCHEMA_VERSION {
                            return Err(OopsError::Protocol(format!(
                                "unsupported session schema version {}",
                                h.schema_version
                            )));
                        }
                        validate_session_id(&h.session_id)?;
                        header = Some(h);
                    }
                    JournalRecord::Entry(entry) => entries.push(entry),
                }
                valid_end_offset = offset;
            }
            Err(err_msg) => {
                if let Some((bad_line, bad_err)) = pending_corrupt {
                    return Err(OopsError::Protocol(format!(
                        "corrupt session record at line {bad_line}: {bad_err}"
                    )));
                }
                valid_end_offset = line_start;
                pending_corrupt = Some((line_no, err_msg));
            }
        }
    }

    Ok(ParsedJournal {
        header,
        entries,
        valid_end_offset,
        truncated_tail: pending_corrupt.is_some(),
    })
}

fn compute_next_entry_seq(entries: &[SessionEntry]) -> u64 {
    let max_seq = entries
        .iter()
        .filter_map(|e| e.id.as_str().strip_prefix("e-")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    max_seq.max(entries.len() as u64).saturating_add(1)
}

fn resolve_data_home(xdg: Option<&OsStr>, home: Option<PathBuf>) -> Result<PathBuf, OopsError> {
    if let Some(raw) = xdg
        && let Some(s) = raw.to_str()
    {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                return Ok(path);
            }
        }
    }
    home.ok_or_else(|| OopsError::Io("failed to locate user home directory".into()))
        .map(|h| h.join(".local").join("share"))
}

fn has_unclosed_tool_use(message: &Message) -> bool {
    message.role == Role::Assistant
        && message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
}

fn replay_active_branch(entries: &[SessionEntry], leaf: Option<&EntryId>) -> Vec<Message> {
    replay_entries_with_ids(entries, leaf)
        .into_iter()
        .map(|(msg, _)| msg)
        .collect()
}

fn replay_entries_with_ids(
    entries: &[SessionEntry],
    leaf: Option<&EntryId>,
) -> Vec<(Message, Option<EntryId>)> {
    let Some(mut cursor) = leaf.cloned() else {
        return Vec::new();
    };
    let by_id: HashMap<&EntryId, &SessionEntry> = entries.iter().map(|e| (&e.id, e)).collect();

    let mut branch: Vec<&SessionEntry> = Vec::new();
    let mut visited: HashSet<&EntryId> = HashSet::new();
    while let Some(entry) = by_id.get(&cursor).copied() {
        if !visited.insert(&entry.id) {
            break;
        }
        branch.push(entry);
        match &entry.parent_id {
            Some(parent) => cursor = parent.clone(),
            None => break,
        }
    }
    branch.reverse();

    let latest_compaction = branch
        .iter()
        .rposition(|e| matches!(e.kind, EntryKind::Compaction { .. }));

    let Some(comp_idx) = latest_compaction else {
        return branch
            .into_iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Message { message } => Some((message.clone(), Some(e.id.clone()))),
                EntryKind::Compaction { .. } => None,
            })
            .collect();
    };

    let (summary, kept_from) = match &branch[comp_idx].kind {
        EntryKind::Compaction {
            summary,
            kept_from_entry_id,
        } => (summary.as_str(), kept_from_entry_id.as_ref()),
        EntryKind::Message { .. } => unreachable!(),
    };

    let mut tail_msgs = Vec::new();
    let mut tail_ids = Vec::new();
    if let Some(kept_id) = kept_from
        && let Some(start_idx) = branch[..comp_idx].iter().position(|e| &e.id == kept_id)
    {
        for entry in &branch[start_idx..comp_idx] {
            if let EntryKind::Message { message } = &entry.kind {
                tail_msgs.push(message.clone());
                tail_ids.push(Some(entry.id.clone()));
            }
        }
    }
    for entry in &branch[comp_idx + 1..] {
        if let EntryKind::Message { message } = &entry.kind {
            tail_msgs.push(message.clone());
            tail_ids.push(Some(entry.id.clone()));
        }
    }

    let kept_count = tail_ids.len();
    let compacted = crate::compact::build_compacted_history(summary, tail_msgs);
    let synthetic_prefix = compacted.len().saturating_sub(kept_count);
    let mut out = Vec::with_capacity(compacted.len());
    let mut msg_iter = compacted.into_iter();
    for _ in 0..synthetic_prefix {
        if let Some(msg) = msg_iter.next() {
            out.push((msg, None));
        }
    }
    for (msg, id) in msg_iter.zip(tail_ids) {
        out.push((msg, id));
    }
    out
}

fn read_entries_from_path(path: &Path) -> Result<Vec<SessionEntry>, OopsError> {
    Ok(parse_journal_file(path, None)?.entries)
}

fn summarize_message(message: &Message) -> String {
    for block in &message.content {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                return first_line_preview(text, 60);
            }
            ContentBlock::ToolUse { name, .. } => return format!("[tool_use:{name}]"),
            ContentBlock::ToolResult { .. } => return "[tool_result]".to_owned(),
            _ => {}
        }
    }
    "(empty)".to_owned()
}

fn first_line_preview(raw: &str, max_chars: usize) -> String {
    let line = raw.lines().next().unwrap_or("").trim();
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() || raw.lines().count() > 1 {
        format!("{head}...")
    } else {
        head
    }
}

fn validate_session_id(id: &SessionId) -> Result<(), OopsError> {
    let raw = id.as_str();
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(OopsError::Config(format!("invalid session id `{raw}`")));
    }
    Ok(())
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use oops_proto::ContentBlock;

    use super::*;

    fn temp_dirs(tag: &str) -> (PathBuf, WorkspaceRoot, SessionStore) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("oops-sess-{tag}-{nanos}"));
        let repo = base.join("repo");
        let data = base.join("data");
        fs::create_dir_all(&repo).unwrap();
        let ws = WorkspaceRoot::new(&repo).unwrap();
        let store = SessionStore::new(data);
        (base, ws, store)
    }

    #[test]
    fn create_append_flush_and_reopen_restores_messages() {
        let (base, ws, store) = temp_dirs("roundtrip");
        let mut journal = store.create(&ws, "test-model").unwrap();
        assert!(!journal.path().starts_with(ws.path()));

        let e1 = journal.append_message(&Message::user_text("hi")).unwrap();
        let e2 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "hello".into(),
            }]))
            .unwrap();
        assert_eq!(journal.head(), Some(&e2));
        let id = journal.session_id().clone();
        drop(journal);

        let (reopened, history) = store.open(&ws, &id).unwrap();
        assert_eq!(reopened.head(), Some(&e2));
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], Message::user_text("hi"));
        assert_eq!(e1, EntryId::new("e-1"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn replays_only_active_branch_via_parent_links() {
        let entries = vec![
            SessionEntry {
                id: EntryId::new("e-1"),
                parent_id: None,
                timestamp_ms: 1,
                kind: EntryKind::Message {
                    message: Message::user_text("root"),
                },
            },
            SessionEntry {
                id: EntryId::new("e-2"),
                parent_id: Some(EntryId::new("e-1")),
                timestamp_ms: 2,
                kind: EntryKind::Message {
                    message: Message::user_text("abandoned branch"),
                },
            },
            SessionEntry {
                id: EntryId::new("e-3"),
                parent_id: Some(EntryId::new("e-1")),
                timestamp_ms: 3,
                kind: EntryKind::Message {
                    message: Message::user_text("active branch"),
                },
            },
        ];

        let history = replay_active_branch(&entries, Some(&EntryId::new("e-3")));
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
        let (base, ws, store) = temp_dirs("compact");
        let mut journal = store.create(&ws, "test-model").unwrap();
        let _e1 = journal
            .append_message(&Message::user_text("old 1"))
            .unwrap();
        let _e2 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "old 2".into(),
            }]))
            .unwrap();
        let e3 = journal
            .append_message(&Message::user_text("recent 1"))
            .unwrap();
        let _e4 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "recent 2".into(),
            }]))
            .unwrap();
        let _c = journal
            .append_compaction("earlier summary", Some(e3))
            .unwrap();
        let _e6 = journal
            .append_message(&Message::user_text("after"))
            .unwrap();
        let id = journal.session_id().clone();
        let path = journal.path().to_path_buf();
        drop(journal);

        let line_count = fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(line_count, 7);

        let (_, history) = store.open(&ws, &id).unwrap();
        assert_eq!(history.len(), 5);
        assert!(matches!(
            &history[0].content[0],
            ContentBlock::Text { text } if text.contains("earlier summary")
        ));
        assert_eq!(history[2], Message::user_text("recent 1"));
        assert_eq!(history[4], Message::user_text("after"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn checkout_forks_from_earlier_entry_without_losing_original_branch() {
        let (base, ws, store) = temp_dirs("fork");
        let mut journal = store.create(&ws, "test-model").unwrap();
        let e1 = journal.append_message(&Message::user_text("root")).unwrap();
        let _e2 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "branch A".into(),
            }]))
            .unwrap();

        let (fork_msgs, fork_ids) = journal.checkout(&e1).unwrap();
        assert_eq!(fork_msgs, vec![Message::user_text("root")]);
        assert_eq!(fork_ids, vec![Some(e1.clone())]);
        let e3 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "branch B".into(),
            }]))
            .unwrap();

        let tree = journal.list_tree().unwrap();
        assert_eq!(tree.len(), 3);
        assert_eq!(tree[1].parent_id, Some(e1.clone()));
        assert_eq!(tree[2].parent_id, Some(e1));
        assert!(tree[2].is_head);
        assert_eq!(tree[2].id, e3);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tolerates_single_truncated_trailing_line_and_rejects_midfile_corruption() {
        let (base, ws, store) = temp_dirs("truncated_tail");
        let mut journal = store.create(&ws, "test-model").unwrap();
        let e1 = journal.append_message(&Message::user_text("ok 1")).unwrap();
        let id = journal.session_id().clone();
        let path = journal.path().to_path_buf();
        drop(journal);

        // 追加半截残行（模拟崩溃中断，不含换行符）。
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"record":"entry","id":"e-2","broken"#)
            .unwrap();
        drop(f);

        let (mut reopened, msgs) = store.open(&ws, &id).unwrap();
        assert_eq!(msgs, vec![Message::user_text("ok 1")]);
        assert_eq!(reopened.head(), Some(&e1));

        // 截断修复后继续追加应写入干净的新行并可再次重开。
        let e2 = reopened
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "ok 2".into(),
            }]))
            .unwrap();
        assert_eq!(e2, EntryId::new("e-2"));
        drop(reopened);

        let (_, msgs2) = store.open(&ws, &id).unwrap();
        assert_eq!(msgs2.len(), 2);

        // 文件中间损坏仍必须报错。
        let mut raw = fs::read_to_string(&path).unwrap();
        raw.push_str("{broken mid line\n");
        raw.push_str(
            r#"{"record":"entry","id":"e-3","parent_id":"e-2","timestamp_ms":1,"kind":{"type":"message","message":{"role":"user","content":[{"type":"text","text":"tail"}]}}}"#,
        );
        raw.push('\n');
        fs::write(&path, raw).unwrap();
        assert!(matches!(store.open(&ws, &id), Err(OopsError::Protocol(_))));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cycle_detection_stops_without_duplicating_messages() {
        let entries = vec![
            SessionEntry {
                id: EntryId::new("e-1"),
                parent_id: Some(EntryId::new("e-2")),
                timestamp_ms: 1,
                kind: EntryKind::Message {
                    message: Message::user_text("a"),
                },
            },
            SessionEntry {
                id: EntryId::new("e-2"),
                parent_id: Some(EntryId::new("e-1")),
                timestamp_ms: 2,
                kind: EntryKind::Message {
                    message: Message::assistant(vec![ContentBlock::Text { text: "b".into() }]),
                },
            },
        ];

        let msgs = replay_active_branch(&entries, Some(&EntryId::new("e-2")));
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn next_entry_seq_uses_max_existing_seq_plus_one() {
        let (base, ws, store) = temp_dirs("seq_gap");
        let journal = store.create(&ws, "test-model").unwrap();
        let id = journal.session_id().clone();
        let path = journal.path().to_path_buf();
        drop(journal);

        // 手动写入跳跃序号 e-10。
        let gap_entry = JournalRecord::Entry(SessionEntry {
            id: EntryId::new("e-10"),
            parent_id: None,
            timestamp_ms: 1,
            kind: EntryKind::Message {
                message: Message::user_text("jumped"),
            },
        });
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{}", serde_json::to_string(&gap_entry).unwrap()).unwrap();
        drop(f);

        let (mut reopened, _) = store.open(&ws, &id).unwrap();
        let next = reopened
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "after gap".into(),
            }]))
            .unwrap();
        assert_eq!(next, EntryId::new("e-11"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn session_id_includes_pid_and_xdg_data_home_requires_absolute_path() {
        let (base, ws, store) = temp_dirs("pid_xdg");
        let journal = store.create(&ws, "test-model").unwrap();
        let pid_segment = format!("-{}-", std::process::id());
        assert!(
            journal.session_id().as_str().contains(&pid_segment),
            "expected pid segment {pid_segment} in {}",
            journal.session_id()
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

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn replay_active_branch_with_ids_preserves_ids_across_compaction_and_checkout() {
        let (base, ws, store) = temp_dirs("replay_ids");
        let mut journal = store.create(&ws, "test-model").unwrap();
        let e1 = journal.append_message(&Message::user_text("u1")).unwrap();
        let _e2 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "a1".into(),
            }]))
            .unwrap();
        let e3 = journal.append_message(&Message::user_text("u2")).unwrap();
        let e4 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "a2".into(),
            }]))
            .unwrap();
        let _c = journal.append_compaction("sum", Some(e3.clone())).unwrap();
        let e6 = journal.append_message(&Message::user_text("u3")).unwrap();
        let id = journal.session_id().clone();
        drop(journal);

        let (mut reopened, _) = store.open(&ws, &id).unwrap();
        let pairs = reopened.replay_active_branch_with_ids().unwrap();
        assert_eq!(pairs.len(), 5);
        assert_eq!(pairs[0].1, None);
        assert_eq!(pairs[1].1, None);
        assert_eq!(pairs[2], (Message::user_text("u2"), Some(e3.clone())));
        assert_eq!(pairs[3].1, Some(e4.clone()));
        assert_eq!(pairs[4], (Message::user_text("u3"), Some(e6)));

        let (msgs, ids) = reopened.checkout(&e4).unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(ids[0], Some(e1));
        assert_eq!(ids[2], Some(e3));
        assert_eq!(ids[3], Some(e4));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn checkout_rejects_unclosed_assistant_tool_use_entry() {
        let (base, ws, store) = temp_dirs("checkout_tool_use");
        let mut journal = store.create(&ws, "test-model").unwrap();
        let _e1 = journal.append_message(&Message::user_text("run")).unwrap();
        let e2 = journal
            .append_message(&Message::assistant(vec![ContentBlock::ToolUse {
                id: oops_proto::ToolCallId::new("c1"),
                name: "read".into(),
                input_json: "{}".into(),
            }]))
            .unwrap();
        let e3 = journal
            .append_message(&Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: oops_proto::ToolCallId::new("c1"),
                    content: "ok".into(),
                    is_error: false,
                }],
            })
            .unwrap();
        let e4 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "done".into(),
            }]))
            .unwrap();

        let err = journal.checkout(&e2).unwrap_err();
        assert!(matches!(err, OopsError::Config(_)));
        assert_eq!(journal.head(), Some(&e4));

        // 停在已闭合的最终文本节点允许 checkout。
        assert!(journal.checkout(&e4).is_ok());
        assert_eq!(journal.head(), Some(&e4));
        // 停在 ToolResult 节点后的 e4 也正常，验证 e3 已使用。
        assert_eq!(e3, EntryId::new("e-3"));

        let _ = fs::remove_dir_all(&base);
    }
}

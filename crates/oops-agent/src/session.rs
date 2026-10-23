use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_proto::{
    BranchNode, ContentBlock, EntryId, EntryKind, JournalRecord, Message, OopsError,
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
        let base = if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg)
        } else {
            dirs::home_dir()
                .ok_or_else(|| OopsError::Io("failed to locate user home directory".into()))?
                .join(".local")
                .join("share")
        };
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
        let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let session_id = SessionId::new(format!("sess-{now_ms}-{seq}"));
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

        let read_file = File::open(&path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                OopsError::Config(format!("session `{session_id}` not found"))
            } else {
                OopsError::Io(format!("failed to open {}: {err}", path.display()))
            }
        })?;

        let mut header: Option<SessionHeader> = None;
        let mut entries: Vec<SessionEntry> = Vec::new();

        for (idx, line_res) in BufReader::new(read_file).lines().enumerate() {
            let line = line_res.map_err(|err| {
                OopsError::Io(format!("failed reading session line {}: {err}", idx + 1))
            })?;
            if line.trim().is_empty() {
                continue;
            }
            let record: JournalRecord = serde_json::from_str(&line).map_err(|err| {
                OopsError::Protocol(format!("corrupt session record at line {}: {err}", idx + 1))
            })?;
            match record {
                JournalRecord::Header(h) => {
                    if h.schema_version != SESSION_SCHEMA_VERSION {
                        return Err(OopsError::Protocol(format!(
                            "unsupported session schema version {}",
                            h.schema_version
                        )));
                    }
                    header = Some(h);
                }
                JournalRecord::Entry(entry) => entries.push(entry),
            }
        }

        let header = header.ok_or_else(|| {
            OopsError::Protocol(format!("session `{session_id}` is missing header record"))
        })?;
        let head = entries.last().map(|e| e.id.clone());
        let next_entry_seq = (entries.len() as u64) + 1;
        let messages = replay_active_branch(&entries, head.as_ref());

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

    /// 追加消息并同步 `flush` 落盘，调用方可在返回后安全向外发送完成事件。
    pub fn append_message(&mut self, message: &Message) -> Result<EntryId, OopsError> {
        self.append_kind(EntryKind::Message {
            message: message.clone(),
        })
    }

    /// 追加压缩摘要节点并同步 `flush`，不删除任何历史记录。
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

    /// 切换活动分支头指针到已有节点；后续追加将自然形成新分支而不改写历史。
    pub fn checkout(
        &mut self,
        target: &EntryId,
    ) -> Result<(Vec<Message>, Vec<Option<EntryId>>), OopsError> {
        let entries = read_entries_from_path(&self.path)?;
        if !entries.iter().any(|e| &e.id == target) {
            return Err(OopsError::Config(format!("unknown entry id `{target}`")));
        }
        self.head = Some(target.clone());
        let messages = replay_active_branch(&entries, Some(target));
        let entry_ids = vec![None; messages.len()];
        Ok((messages, entry_ids))
    }

    fn write_record(&mut self, record: &JournalRecord) -> Result<(), OopsError> {
        let line = serde_json::to_string(record).map_err(|err| {
            OopsError::Internal(format!("failed to serialize session record: {err}"))
        })?;
        writeln!(self.writer, "{line}")
            .and_then(|()| self.writer.flush())
            .map_err(|err| {
                OopsError::Io(format!(
                    "failed to flush session {}: {err}",
                    self.path.display()
                ))
            })
    }
}

fn replay_active_branch(entries: &[SessionEntry], leaf: Option<&EntryId>) -> Vec<Message> {
    let Some(mut cursor) = leaf.cloned() else {
        return Vec::new();
    };
    let by_id: HashMap<&EntryId, &SessionEntry> = entries.iter().map(|e| (&e.id, e)).collect();

    let mut branch: Vec<&SessionEntry> = Vec::new();
    let mut visited = 0usize;
    while let Some(entry) = by_id.get(&cursor).copied() {
        branch.push(entry);
        visited += 1;
        if visited > entries.len() {
            break;
        }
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
                EntryKind::Message { message } => Some(message.clone()),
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

    let mut kept_tail = Vec::new();
    if let Some(kept_id) = kept_from
        && let Some(start_idx) = branch[..comp_idx].iter().position(|e| &e.id == kept_id)
    {
        for entry in &branch[start_idx..comp_idx] {
            if let EntryKind::Message { message } = &entry.kind {
                kept_tail.push(message.clone());
            }
        }
    }
    for entry in &branch[comp_idx + 1..] {
        if let EntryKind::Message { message } = &entry.kind {
            kept_tail.push(message.clone());
        }
    }

    crate::compact::build_compacted_history(summary, kept_tail)
}

fn read_entries_from_path(path: &Path) -> Result<Vec<SessionEntry>, OopsError> {
    let file = File::open(path)
        .map_err(|err| OopsError::Io(format!("failed to open {}: {err}", path.display())))?;
    let mut entries = Vec::new();
    for (idx, line_res) in BufReader::new(file).lines().enumerate() {
        let line = line_res.map_err(|err| {
            OopsError::Io(format!("failed reading session line {}: {err}", idx + 1))
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let record: JournalRecord = serde_json::from_str(&line).map_err(|err| {
            OopsError::Protocol(format!("corrupt session record at line {}: {err}", idx + 1))
        })?;
        if let JournalRecord::Entry(entry) = record {
            entries.push(entry);
        }
    }
    Ok(entries)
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

        // 原始历史行未被删改：1 条 header + 6 条 entry。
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

        let (fork_msgs, _) = journal.checkout(&e1).unwrap();
        assert_eq!(fork_msgs, vec![Message::user_text("root")]);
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
}

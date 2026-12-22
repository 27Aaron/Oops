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

use crate::compact::{
    build_compacted_history, estimate_messages_tokens, select_compaction_split, should_auto_compact,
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
    ) -> Result<SessionTimeline, OopsError> {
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
        Ok(SessionTimeline::from_journal(journal, Vec::new()))
    }

    pub fn open(
        &self,
        workspace: &WorkspaceRoot,
        session_id: &SessionId,
    ) -> Result<SessionTimeline, OopsError> {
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
        let pairs = replay_entries_with_ids(&parsed.entries, head.as_ref());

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
        Ok(SessionTimeline::from_journal(journal, pairs))
    }

    fn workspace_dir(&self, workspace: &WorkspaceRoot) -> PathBuf {
        let hash = fnv1a_64(workspace.path().to_string_lossy().as_bytes());
        self.root_dir.join(format!("{hash:016x}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionResult {
    pub entry_id: Option<EntryId>,
    pub kept_messages: usize,
}

/// 统一管理活跃分支消息、真实 `EntryId` 对齐、树状 JSONL 落盘与压缩提交。
#[derive(Default)]
pub struct SessionTimeline {
    journal: Option<SessionJournal>,
    messages: Vec<Message>,
    entry_ids: Vec<Option<EntryId>>,
    last_input_tokens: u64,
}

impl SessionTimeline {
    pub fn in_memory(messages: Vec<Message>) -> Self {
        let len = messages.len();
        Self {
            journal: None,
            messages,
            entry_ids: vec![None; len],
            last_input_tokens: 0,
        }
    }

    fn from_journal(journal: SessionJournal, pairs: Vec<(Message, Option<EntryId>)>) -> Self {
        let (messages, entry_ids) = pairs.into_iter().unzip();
        Self {
            journal: Some(journal),
            messages,
            entry_ids,
            last_input_tokens: 0,
        }
    }

    pub fn has_journal(&self) -> bool {
        self.journal.is_some()
    }

    pub fn session_id(&self) -> Option<&SessionId> {
        self.journal.as_ref().map(|j| &j.session_id)
    }

    pub fn head(&self) -> Option<&EntryId> {
        self.journal.as_ref().and_then(|j| j.head.as_ref())
    }

    pub fn path(&self) -> Option<&Path> {
        self.journal.as_ref().map(|j| j.path.as_path())
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn record_input_tokens(&mut self, input_tokens: u64) {
        if input_tokens > 0 {
            self.last_input_tokens = input_tokens;
        }
    }

    pub fn should_auto_compact(&self, context_window: u64) -> bool {
        should_auto_compact(&self.messages, self.last_input_tokens, context_window)
    }

    pub fn select_compaction_split(&self, keep_recent_tokens: u64) -> Option<usize> {
        select_compaction_split(&self.messages, keep_recent_tokens)
    }

    /// 暂存首步 user 消息到内存（尚未落盘），防止首轮中途取消留下悬空 user 记录。
    pub(crate) fn stage_user(&mut self, message: Message) {
        self.messages.push(message);
        self.entry_ids.push(None);
    }

    pub(crate) fn unstage_user(&mut self) {
        self.messages.pop();
        self.entry_ids.pop();
    }

    /// 成对落盘已暂存的首步 user 与其 assistant 回复，确保 flush 后再返回。
    pub(crate) fn commit_staged_user_and_assistant(
        &mut self,
        assistant: Message,
    ) -> Result<(), OopsError> {
        let staged_user = self
            .messages
            .last()
            .cloned()
            .ok_or_else(|| OopsError::Internal("no staged user message to commit".into()))?;
        match self.persist_message(&staged_user) {
            Ok(entry_id) => {
                if let Some(slot) = self.entry_ids.last_mut() {
                    *slot = entry_id;
                }
            }
            Err(err) => {
                self.unstage_user();
                return Err(err);
            }
        }
        self.append_assistant(assistant)
    }

    pub(crate) fn append_assistant(&mut self, assistant: Message) -> Result<(), OopsError> {
        match self.persist_message(&assistant) {
            Ok(entry_id) => {
                self.push(assistant, entry_id);
                Ok(())
            }
            Err(err) => {
                // 保持内存历史以 Assistant 结尾，避免后续 Prompt 触发连续 User。
                if self.messages.last().is_some_and(|m| m.role == Role::User) {
                    self.push(
                        synthetic_assistant_message("[turn aborted due to persistence error]"),
                        None,
                    );
                }
                Err(err)
            }
        }
    }

    pub(crate) fn append_tool_result_or_close(
        &mut self,
        result_msg: Message,
    ) -> Result<(), OopsError> {
        match self.persist_message(&result_msg) {
            Ok(entry_id) => {
                self.push(result_msg, entry_id);
                Ok(())
            }
            Err(err) => {
                // 落盘失败时在内存补齐 ToolResult 与合成 Assistant，防止残留悬空 ToolUse。
                self.push(result_msg, None);
                self.push(
                    synthetic_assistant_message("[turn aborted due to persistence error]"),
                    None,
                );
                Err(err)
            }
        }
    }

    pub(crate) fn close_trailing_user(&mut self, note: impl Into<String>) -> Result<(), OopsError> {
        if !self.messages.last().is_some_and(|m| m.role == Role::User) {
            return Ok(());
        }
        let closing = synthetic_assistant_message(note);
        match self.persist_message(&closing) {
            Ok(entry_id) => {
                self.push(closing, entry_id);
                Ok(())
            }
            Err(err) => {
                self.push(closing, None);
                Err(err)
            }
        }
    }

    /// 追加单条消息并 `flush` 落盘。
    pub fn append_message(&mut self, message: Message) -> Result<Option<EntryId>, OopsError> {
        let entry_id = self.persist_message(&message)?;
        self.push(message, entry_id.clone());
        Ok(entry_id)
    }

    /// 先落盘 `Compaction` 节点并 `flush`，再重建对齐的活跃历史。
    pub fn commit_compaction(
        &mut self,
        split: usize,
        summary: &str,
    ) -> Result<CompactionResult, OopsError> {
        if split > self.messages.len() {
            return Err(OopsError::Internal("compaction split out of bounds".into()));
        }
        let kept_from = self.entry_ids.get(split).cloned().flatten();
        let entry_id = if let Some(j) = self.journal.as_mut() {
            Some(j.append_compaction(summary, kept_from)?)
        } else {
            None
        };

        let kept_tail = self.messages.split_off(split);
        let kept_entry_ids = self.entry_ids.split_off(split);
        let kept_messages = kept_tail.len();
        let (compacted_msgs, compacted_ids) =
            rebuild_compacted_pairs(summary, kept_tail, kept_entry_ids);

        self.last_input_tokens = estimate_messages_tokens(&compacted_msgs);
        self.messages = compacted_msgs;
        self.entry_ids = compacted_ids;

        Ok(CompactionResult {
            entry_id,
            kept_messages,
        })
    }

    pub fn list_tree(&self) -> Result<(SessionId, Option<EntryId>, Vec<BranchNode>), OopsError> {
        let Some(j) = self.journal.as_ref() else {
            return Err(OopsError::Config("session persistence is disabled".into()));
        };
        let nodes = j.list_tree()?;
        Ok((j.session_id.clone(), j.head.clone(), nodes))
    }

    /// 切换活动分支头指针到 `target`，重算活跃消息与 token 估算，后续追加将从该节点分叉。
    pub fn checkout(&mut self, target: &EntryId) -> Result<usize, OopsError> {
        let Some(j) = self.journal.as_mut() else {
            return Err(OopsError::Config("session persistence is disabled".into()));
        };
        let (messages, entry_ids) = j.checkout(target)?;
        let count = messages.len();
        self.last_input_tokens = estimate_messages_tokens(&messages);
        self.messages = messages;
        self.entry_ids = entry_ids;
        Ok(count)
    }

    fn push(&mut self, message: Message, entry_id: Option<EntryId>) {
        self.messages.push(message);
        self.entry_ids.push(entry_id);
    }

    fn persist_message(&mut self, message: &Message) -> Result<Option<EntryId>, OopsError> {
        if let Some(j) = self.journal.as_mut() {
            return Ok(Some(j.append_message(message)?));
        }
        Ok(None)
    }
}

fn synthetic_assistant_message(text: impl Into<String>) -> Message {
    Message::assistant(vec![ContentBlock::Text { text: text.into() }])
}

fn rebuild_compacted_pairs(
    summary: &str,
    kept_tail: Vec<Message>,
    kept_entry_ids: Vec<Option<EntryId>>,
) -> (Vec<Message>, Vec<Option<EntryId>>) {
    let kept_count = kept_entry_ids.len();
    let compacted_msgs = build_compacted_history(summary, kept_tail);
    let synthetic_prefix = compacted_msgs.len().saturating_sub(kept_count);
    let mut new_ids = vec![None; synthetic_prefix];
    new_ids.extend(kept_entry_ids);
    (compacted_msgs, new_ids)
}

struct SessionJournal {
    session_id: SessionId,
    path: PathBuf,
    writer: BufWriter<File>,
    head: Option<EntryId>,
    next_entry_seq: u64,
}

impl SessionJournal {
    fn append_message(&mut self, message: &Message) -> Result<EntryId, OopsError> {
        self.append_kind(EntryKind::Message {
            message: message.clone(),
        })
    }

    fn append_compaction(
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

    fn list_tree(&self) -> Result<Vec<BranchNode>, OopsError> {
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

    /// 切换活动分支头指针到 `target`，后续追加将从该节点分叉。
    fn checkout(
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

    let (compacted, ids) = rebuild_compacted_pairs(summary, tail_msgs, tail_ids);
    compacted.into_iter().zip(ids).collect()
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
        let mut timeline = store.create(&ws, "test-model").unwrap();
        assert!(!timeline.path().unwrap().starts_with(ws.path()));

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

        let history: Vec<Message> = replay_entries_with_ids(&entries, Some(&EntryId::new("e-3")))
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
        let (base, ws, store) = temp_dirs("compact");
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

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn checkout_forks_from_earlier_entry_without_losing_original_branch() {
        let (base, ws, store) = temp_dirs("fork");
        let mut timeline = store.create(&ws, "test-model").unwrap();
        let e1 = timeline
            .append_message(Message::user_text("root"))
            .unwrap()
            .unwrap();
        let _e2 = timeline
            .append_message(Message::assistant(vec![ContentBlock::Text {
                text: "branch A".into(),
            }]))
            .unwrap();

        let count = timeline.checkout(&e1).unwrap();
        assert_eq!(count, 1);
        assert_eq!(timeline.messages(), &[Message::user_text("root")]);
        assert_eq!(timeline.entry_ids, vec![Some(e1.clone())]);
        let e3 = timeline
            .append_message(Message::assistant(vec![ContentBlock::Text {
                text: "branch B".into(),
            }]))
            .unwrap()
            .unwrap();

        let (_, _, tree) = timeline.list_tree().unwrap();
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
        let mut timeline = store.create(&ws, "test-model").unwrap();
        let e1 = timeline
            .append_message(Message::user_text("ok 1"))
            .unwrap()
            .unwrap();
        let id = timeline.session_id().unwrap().clone();
        let path = timeline.path().unwrap().to_path_buf();
        drop(timeline);

        // 追加半截残行（模拟崩溃中断，不含换行符）。
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"record":"entry","id":"e-2","broken"#)
            .unwrap();
        drop(f);

        let mut reopened = store.open(&ws, &id).unwrap();
        assert_eq!(reopened.messages(), &[Message::user_text("ok 1")]);
        assert_eq!(reopened.head(), Some(&e1));

        // 截断修复后继续追加应写入干净的新行并可再次重开。
        let e2 = reopened
            .append_message(Message::assistant(vec![ContentBlock::Text {
                text: "ok 2".into(),
            }]))
            .unwrap()
            .unwrap();
        assert_eq!(e2, EntryId::new("e-2"));
        drop(reopened);

        let reopened2 = store.open(&ws, &id).unwrap();
        assert_eq!(reopened2.messages().len(), 2);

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

        let msgs = replay_entries_with_ids(&entries, Some(&EntryId::new("e-2")));
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn next_entry_seq_uses_max_existing_seq_plus_one() {
        let (base, ws, store) = temp_dirs("seq_gap");
        let timeline = store.create(&ws, "test-model").unwrap();
        let id = timeline.session_id().unwrap().clone();
        let path = timeline.path().unwrap().to_path_buf();
        drop(timeline);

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

        let mut reopened = store.open(&ws, &id).unwrap();
        let next = reopened
            .append_message(Message::assistant(vec![ContentBlock::Text {
                text: "after gap".into(),
            }]))
            .unwrap()
            .unwrap();
        assert_eq!(next, EntryId::new("e-11"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn session_id_includes_pid_and_xdg_data_home_requires_absolute_path() {
        let (base, ws, store) = temp_dirs("pid_xdg");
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

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn open_and_checkout_preserve_ids_across_compaction_in_single_pass() {
        let (base, ws, store) = temp_dirs("replay_ids");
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

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn checkout_rejects_unclosed_assistant_tool_use_entry() {
        let (base, ws, store) = temp_dirs("checkout_tool_use");
        let mut timeline = store.create(&ws, "test-model").unwrap();
        let _e1 = timeline.append_message(Message::user_text("run")).unwrap();
        let e2 = timeline
            .append_message(Message::assistant(vec![ContentBlock::ToolUse {
                id: oops_proto::ToolCallId::new("c1"),
                name: "read".into(),
                input_json: "{}".into(),
            }]))
            .unwrap()
            .unwrap();
        let e3 = timeline
            .append_message(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: oops_proto::ToolCallId::new("c1"),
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

        let err = timeline.checkout(&e2).unwrap_err();
        assert!(matches!(err, OopsError::Config(_)));
        assert_eq!(timeline.head(), Some(&e4));

        assert!(timeline.checkout(&e4).is_ok());
        assert_eq!(timeline.head(), Some(&e4));
        assert_eq!(e3, EntryId::new("e-3"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn in_memory_timeline_maintains_staged_turn_alternation_and_disables_tree_ops() {
        let mut timeline = SessionTimeline::in_memory(Vec::new());
        assert!(!timeline.has_journal());
        assert!(matches!(timeline.list_tree(), Err(OopsError::Config(_))));
        assert!(matches!(
            timeline.checkout(&EntryId::new("e-1")),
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
}

mod fork;
mod summary;

pub use fork::fork_session;
pub use summary::{inspect_session, latest_session_for_workspace, list_sessions};

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_proto::{
    EntryId, HistoryItem, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalPayload, ProviderKind,
    ReasoningEffort, SessionId, ThinkingBlock, TokenUsage, ToolKind, TurnId,
};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

use crate::AgentError;
use crate::llm::{Message, ToolCallRequest, strip_thinking_signatures};

const MAX_LOCAL_SHELL_CONTEXT_BYTES: usize = 8 * 1024;

/// Formats a user-initiated local shell execution as bounded `Message::User` context for subsequent turns.
#[must_use]
pub(crate) fn format_local_shell_context(command: &str, ok: bool, output: &str) -> Message {
    let status = if ok { "succeeded" } else { "failed" };
    let bounded_output = if output.len() <= MAX_LOCAL_SHELL_CONTEXT_BYTES {
        output.to_string()
    } else {
        let mut cut = MAX_LOCAL_SHELL_CONTEXT_BYTES;
        while cut > 0 && !output.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}\n[truncated for model context]", &output[..cut])
    };
    Message::User {
        content: format!(
            "[Local shell command executed by user]\n$ {command}\nStatus: {status}\n{bounded_output}"
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: SessionId,
    pub provider: Option<ProviderKind>,
    pub model: String,
    pub workspace_root: Option<String>,
    pub created_at_epoch_secs: Option<u64>,
    pub updated_at_epoch_secs: u64,
    pub completed_turns: usize,
    /// Sanitized single-line preview of the first user prompt.
    pub first_prompt: Option<String>,
}

/// Returns `$XDG_DATA_HOME/oops/sessions` when set, otherwise `$HOME/.oops/sessions`.
pub fn default_sessions_dir() -> Result<PathBuf, AgentError> {
    resolve_xdg_sessions_dir(|key| std::env::var(key).ok())
}

fn resolve_xdg_sessions_dir(
    env_get: impl Fn(&str) -> Option<String>,
) -> Result<PathBuf, AgentError> {
    if let Some(xdg) = env_get("XDG_DATA_HOME").filter(|v| !v.trim().is_empty()) {
        return Ok(PathBuf::from(xdg).join("oops").join("sessions"));
    }
    env_get("HOME")
        .filter(|v| !v.trim().is_empty())
        .map(|home| PathBuf::from(home).join(".oops").join("sessions"))
        .ok_or(AgentError::SessionsDirUnavailable)
}

/// Returns `<sessions_dir>/<session_id>.jsonl`; path containment relies on [`SessionId`] validation.
#[must_use]
pub fn journal_path(sessions_dir: &Path, session_id: &SessionId) -> PathBuf {
    sessions_dir.join(format!("{session_id}.jsonl"))
}

pub(crate) struct SessionJournal {
    path: PathBuf,
    file: fs::File,
    head_id: Option<EntryId>,
    needs_leading_newline: bool,
    poisoned: bool,
    #[cfg(test)]
    fail_on_tool_result: bool,
    #[cfg(test)]
    fail_on_context_compacted: bool,
    #[cfg(test)]
    fail_on_local_shell: bool,
    #[cfg(test)]
    fail_on_session_rewound: bool,
    #[cfg(test)]
    inject_partial_write: bool,
    #[cfg(test)]
    inject_rollback_failure: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct CompletedTurn {
    pub(crate) turn_id: TurnId,
    pub(crate) messages: Vec<Message>,
    pub(crate) history_items: Vec<HistoryItem>,
}

pub(crate) fn strip_provider_specific_signatures(turns: &mut [CompletedTurn]) {
    for turn in turns {
        strip_thinking_signatures(&mut turn.messages);
    }
}

pub(crate) fn rebuild_history_items(
    compaction_summary: &Option<String>,
    turns: &[CompletedTurn],
) -> Vec<HistoryItem> {
    let mut items = Vec::new();
    if let Some(summary) = compaction_summary {
        items.push(HistoryItem::Compacted {
            summary: summary.clone(),
        });
    }
    for turn in turns {
        items.extend(turn.history_items.iter().cloned());
    }
    items
}

pub(crate) struct JournalReplay {
    pub(crate) compaction_summary: Option<String>,
    pub(crate) active_turns: Vec<CompletedTurn>,
    pub(crate) transcript: Vec<HistoryItem>,
    pub(crate) active_provider: Option<ProviderKind>,
    pub(crate) last_config_change: Option<(ProviderKind, String)>,
    pub(crate) last_reasoning_effort: Option<Option<ReasoningEffort>>,
    pub(crate) session_usage: TokenUsage,
    pub(crate) todo_items: Vec<oops_proto::TodoItem>,
}

impl SessionJournal {
    #[cfg(test)]
    pub(crate) async fn create(
        sessions_dir: &Path,
        session_id: &SessionId,
        provider: ProviderKind,
        model: &str,
        workspace_root: &Path,
    ) -> Result<Self, AgentError> {
        Self::create_with_parent(
            sessions_dir,
            session_id,
            provider,
            model,
            workspace_root,
            None,
        )
        .await
    }

    pub(crate) async fn create_with_parent(
        sessions_dir: &Path,
        session_id: &SessionId,
        provider: ProviderKind,
        model: &str,
        workspace_root: &Path,
        parent_session_id: Option<SessionId>,
    ) -> Result<Self, AgentError> {
        fs::create_dir_all(sessions_dir)
            .await
            .map_err(|source| AgentError::JournalIo {
                path: sessions_dir.to_path_buf(),
                source,
            })?;

        let path = journal_path(sessions_dir, session_id);
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|source| AgentError::JournalIo {
                path: path.clone(),
                source,
            })?;

        let mut journal = Self {
            path,
            file,
            head_id: None,
            needs_leading_newline: false,
            poisoned: false,
            #[cfg(test)]
            fail_on_tool_result: false,
            #[cfg(test)]
            fail_on_context_compacted: false,
            #[cfg(test)]
            fail_on_local_shell: false,
            #[cfg(test)]
            fail_on_session_rewound: false,
            #[cfg(test)]
            inject_partial_write: false,
            #[cfg(test)]
            inject_rollback_failure: false,
        };

        journal
            .append(JournalPayload::SessionCreated {
                session_id: session_id.clone(),
                model: model.to_string(),
                provider: Some(provider),
                workspace_root: Some(workspace_root.display().to_string()),
                created_at_epoch_secs: Some(now_epoch_secs()),
                parent_session_id,
            })
            .await?;

        Ok(journal)
    }

    #[cfg(test)]
    pub(crate) fn set_fail_on_tool_result(&mut self, fail: bool) {
        self.fail_on_tool_result = fail;
    }

    #[cfg(test)]
    pub(crate) fn set_fail_on_context_compacted(&mut self, fail: bool) {
        self.fail_on_context_compacted = fail;
    }

    #[cfg(test)]
    pub(crate) fn set_fail_on_local_shell(&mut self, fail: bool) {
        self.fail_on_local_shell = fail;
    }

    #[cfg(test)]
    pub(crate) fn set_fail_on_session_rewound(&mut self, fail: bool) {
        self.fail_on_session_rewound = fail;
    }

    pub(crate) async fn open_existing(
        sessions_dir: &Path,
        session_id: &SessionId,
    ) -> Result<(Self, JournalReplay), AgentError> {
        let path = journal_path(sessions_dir, session_id);
        let content = match fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(AgentError::SessionNotFound {
                    session_id: session_id.clone(),
                });
            }
            Err(source) => {
                return Err(AgentError::JournalIo { path, source });
            }
        };

        let (head_id, replay) = parse_and_replay(session_id, &content)?;
        let needs_leading_newline = !content.ends_with('\n');

        let file = OpenOptions::new()
            .write(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|source| AgentError::JournalIo {
                path: path.clone(),
                source,
            })?;

        Ok((
            Self {
                path,
                file,
                head_id: Some(head_id),
                needs_leading_newline,
                poisoned: false,
                #[cfg(test)]
                fail_on_tool_result: false,
                #[cfg(test)]
                fail_on_context_compacted: false,
                #[cfg(test)]
                fail_on_local_shell: false,
                #[cfg(test)]
                fail_on_session_rewound: false,
                #[cfg(test)]
                inject_partial_write: false,
                #[cfg(test)]
                inject_rollback_failure: false,
            },
            replay,
        ))
    }

    pub(crate) async fn append(&mut self, payload: JournalPayload) -> Result<EntryId, AgentError> {
        if self.poisoned {
            return Err(AgentError::JournalIo {
                path: self.path.clone(),
                source: std::io::Error::other(
                    "journal is poisoned after unrecoverable write failure",
                ),
            });
        }

        #[cfg(test)]
        if self.fail_on_tool_result && matches!(payload, JournalPayload::ToolResult { .. }) {
            return Err(AgentError::JournalIo {
                path: self.path.clone(),
                source: std::io::Error::other("injected tool_result write failure"),
            });
        }
        #[cfg(test)]
        if self.fail_on_context_compacted
            && matches!(payload, JournalPayload::ContextCompacted { .. })
        {
            return Err(AgentError::JournalIo {
                path: self.path.clone(),
                source: std::io::Error::other("injected context_compacted write failure"),
            });
        }
        #[cfg(test)]
        if self.fail_on_local_shell && matches!(payload, JournalPayload::LocalShell { .. }) {
            return Err(AgentError::JournalIo {
                path: self.path.clone(),
                source: std::io::Error::other("injected local_shell write failure"),
            });
        }
        #[cfg(test)]
        if self.fail_on_session_rewound && matches!(payload, JournalPayload::SessionRewound { .. })
        {
            return Err(AgentError::JournalIo {
                path: self.path.clone(),
                source: std::io::Error::other("injected session_rewound write failure"),
            });
        }

        let id = EntryId::generate();
        let entry = JournalEntry {
            version: JOURNAL_SCHEMA_VERSION,
            id: id.clone(),
            parent_id: self.head_id.clone(),
            payload,
        };

        let json = serde_json::to_string(&entry).map_err(|err| AgentError::JournalIo {
            path: self.path.clone(),
            source: std::io::Error::other(err),
        })?;
        let mut line = String::with_capacity(json.len() + 2);
        if self.needs_leading_newline {
            line.push('\n');
        }
        line.push_str(&json);
        line.push('\n');

        let prev_len = self
            .file
            .metadata()
            .await
            .map_err(|source| AgentError::JournalIo {
                path: self.path.clone(),
                source,
            })?
            .len();

        if let Err(source) = self.write_and_sync(line.as_bytes()).await {
            if self.rollback_to(prev_len).await.is_err() {
                self.poisoned = true;
            }
            return Err(AgentError::JournalIo {
                path: self.path.clone(),
                source,
            });
        }

        self.needs_leading_newline = false;
        self.head_id = Some(id.clone());
        Ok(id)
    }

    async fn write_and_sync(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        if self.inject_partial_write {
            self.inject_partial_write = false;
            let split = (bytes.len() / 2).max(1);
            self.file.write_all(&bytes[..split]).await?;
            self.file.flush().await?;
            return Err(std::io::Error::other("injected partial write failure"));
        }

        self.file.write_all(bytes).await?;
        self.file.flush().await?;
        self.file.sync_data().await?;
        Ok(())
    }

    async fn rollback_to(&mut self, prev_len: u64) -> std::io::Result<()> {
        #[cfg(test)]
        if self.inject_rollback_failure {
            self.inject_rollback_failure = false;
            return Err(std::io::Error::other("injected truncate failure"));
        }

        self.file.set_len(prev_len).await?;
        self.file.sync_data().await?;
        Ok(())
    }
}

struct JournalChainValidator {
    seen_ids: HashSet<EntryId>,
    parsed_count: usize,
}

impl JournalChainValidator {
    fn new() -> Self {
        Self {
            seen_ids: HashSet::new(),
            parsed_count: 0,
        }
    }

    fn validate_entry(
        &mut self,
        expected_session_id: &SessionId,
        line_no: usize,
        entry: &JournalEntry,
    ) -> Result<(), AgentError> {
        if entry.version == 0 || entry.version > JOURNAL_SCHEMA_VERSION {
            return Err(AgentError::CorruptedJournal {
                session_id: expected_session_id.clone(),
                line: line_no,
                message: format!("unsupported journal entry version `{}`", entry.version),
            });
        }

        if self.seen_ids.contains(&entry.id) {
            return Err(AgentError::CorruptedJournal {
                session_id: expected_session_id.clone(),
                line: line_no,
                message: format!("duplicate entry id `{}`", entry.id),
            });
        }

        if self.parsed_count == 0 {
            if entry.parent_id.is_some() {
                return Err(AgentError::CorruptedJournal {
                    session_id: expected_session_id.clone(),
                    line: line_no,
                    message: "root journal entry must have parent_id = null".to_string(),
                });
            }
            match &entry.payload {
                JournalPayload::SessionCreated { session_id, .. }
                    if session_id == expected_session_id => {}
                JournalPayload::SessionCreated { session_id, .. } => {
                    return Err(AgentError::CorruptedJournal {
                        session_id: expected_session_id.clone(),
                        line: line_no,
                        message: format!(
                            "root session_id `{session_id}` does not match requested session"
                        ),
                    });
                }
                _ => {
                    return Err(AgentError::CorruptedJournal {
                        session_id: expected_session_id.clone(),
                        line: line_no,
                        message: "first journal entry must be `session_created`".to_string(),
                    });
                }
            }
        } else {
            if matches!(entry.payload, JournalPayload::SessionCreated { .. }) {
                return Err(AgentError::CorruptedJournal {
                    session_id: expected_session_id.clone(),
                    line: line_no,
                    message: "duplicate `session_created` entry".to_string(),
                });
            }
            let Some(parent_id) = &entry.parent_id else {
                return Err(AgentError::CorruptedJournal {
                    session_id: expected_session_id.clone(),
                    line: line_no,
                    message: "non-root journal entry is missing parent_id".to_string(),
                });
            };
            if !self.seen_ids.contains(parent_id) {
                return Err(AgentError::CorruptedJournal {
                    session_id: expected_session_id.clone(),
                    line: line_no,
                    message: format!("parent_id `{parent_id}` references an unknown entry"),
                });
            }
        }

        self.seen_ids.insert(entry.id.clone());
        self.parsed_count += 1;
        Ok(())
    }
}

#[derive(Default)]
struct PendingTurn {
    messages: Vec<Message>,
    items: Vec<HistoryItem>,
    mentions_expanded: bool,
}

fn parse_and_replay(
    expected_session_id: &SessionId,
    content: &str,
) -> Result<(EntryId, JournalReplay), AgentError> {
    let mut validator = JournalChainValidator::new();
    let mut head_id: Option<EntryId> = None;
    let mut pending: HashMap<TurnId, PendingTurn> = HashMap::new();
    let mut compaction_summary: Option<String> = None;
    let mut active_turns: Vec<(CompletedTurn, bool)> = Vec::new();
    let mut transcript: Vec<HistoryItem> = Vec::new();
    let mut active_provider: Option<ProviderKind> = None;
    let mut last_config_change: Option<(ProviderKind, String)> = None;
    let mut last_reasoning_effort: Option<Option<ReasoningEffort>> = None;
    let mut session_usage = TokenUsage::default();
    let mut todo_items: Vec<oops_proto::TodoItem> = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if raw_line.trim().is_empty() {
            continue;
        }

        let entry: JournalEntry =
            serde_json::from_str(raw_line).map_err(|err| AgentError::CorruptedJournal {
                session_id: expected_session_id.clone(),
                line: line_no,
                message: err.to_string(),
            })?;

        validator.validate_entry(expected_session_id, line_no, &entry)?;

        match entry.payload {
            JournalPayload::SessionCreated { provider, .. } => {
                active_provider = provider;
            }
            JournalPayload::UserMessage {
                turn_id,
                content,
                mentions_expanded,
            } => {
                let entry = pending.entry(turn_id).or_default();
                entry.mentions_expanded |= mentions_expanded;
                entry.messages.push(Message::User {
                    content: content.clone(),
                });
                entry.items.push(HistoryItem::User { content });
            }
            JournalPayload::AssistantMessage {
                turn_id,
                content,
                thinking_blocks,
                tool_calls,
            } => {
                let calls = tool_calls
                    .into_iter()
                    .map(|tc| ToolCallRequest {
                        id: tc.id,
                        name: tc.name,
                        arguments_json: tc.arguments_json,
                    })
                    .collect();
                let entry = pending.entry(turn_id).or_default();
                for block in &thinking_blocks {
                    if let ThinkingBlock::Thinking { text, .. } = block
                        && !text.is_empty()
                    {
                        entry.items.push(HistoryItem::Thinking {
                            content: text.clone(),
                        });
                    }
                }
                if !content.is_empty() {
                    entry.items.push(HistoryItem::Assistant {
                        content: content.clone(),
                    });
                }
                entry.messages.push(Message::Assistant {
                    content,
                    thinking_blocks,
                    tool_calls: calls,
                });
            }
            JournalPayload::ToolResult {
                turn_id,
                tool_call_id,
                tool_name,
                ok,
                output,
            } => {
                let entry = pending.entry(turn_id).or_default();
                entry.messages.push(Message::Tool {
                    tool_call_id: tool_call_id.clone(),
                    ok,
                    content: output.clone(),
                });
                let tool = match tool_name.as_str() {
                    "read" => ToolKind::Read,
                    "ls" => ToolKind::Ls,
                    "glob" => ToolKind::Glob,
                    "grep" => ToolKind::Grep,
                    "write" => ToolKind::Write,
                    "edit" => ToolKind::Edit,
                    "bash" => ToolKind::Bash,
                    "todo_write" => ToolKind::TodoWrite,
                    "web_fetch" => ToolKind::WebFetch,
                    "web_search" => ToolKind::WebSearch,
                    "subagent" => ToolKind::Subagent,
                    other if other.starts_with("mcp__") => ToolKind::Mcp,
                    _ => ToolKind::Unknown,
                };
                entry.items.push(HistoryItem::Tool {
                    tool_call_id,
                    tool,
                    summary: tool_name,
                    ok,
                    output,
                });
            }
            JournalPayload::TurnCompleted { turn_id, usage } => {
                if let Some(u) = usage {
                    session_usage.accumulate(u);
                }
                if let Some(done) = pending.remove(&turn_id) {
                    active_turns.push((
                        CompletedTurn {
                            turn_id,
                            messages: done.messages,
                            history_items: done.items.clone(),
                        },
                        done.mentions_expanded,
                    ));
                    transcript.extend(done.items);
                }
            }
            JournalPayload::TurnFailed { turn_id, .. } => {
                pending.remove(&turn_id);
            }
            JournalPayload::ConfigChanged { provider, model } => {
                if active_provider != Some(provider) {
                    for (turn, _) in &mut active_turns {
                        strip_thinking_signatures(&mut turn.messages);
                    }
                    active_provider = Some(provider);
                    last_reasoning_effort = None;
                }
                last_config_change = Some((provider, model));
            }
            JournalPayload::ReasoningEffortChanged { effort } => {
                last_reasoning_effort = Some(effort);
            }
            JournalPayload::ContextCompacted {
                summary,
                preserved_turn_ids,
            } => {
                let keep: HashSet<TurnId> = preserved_turn_ids.into_iter().collect();
                active_turns.retain(|(turn, _)| keep.contains(&turn.turn_id));
                for (turn, _) in &mut active_turns {
                    strip_thinking_signatures(&mut turn.messages);
                }
                compaction_summary = Some(summary.clone());
                transcript.push(HistoryItem::Compacted { summary });
            }
            JournalPayload::LocalShell {
                command,
                ok,
                output,
            } => {
                let item = HistoryItem::LocalShell {
                    command: command.clone(),
                    ok,
                    output: output.clone(),
                };
                active_turns.push((
                    CompletedTurn {
                        turn_id: TurnId::from(&entry.id),
                        messages: vec![format_local_shell_context(&command, ok, &output)],
                        history_items: vec![item.clone()],
                    },
                    false,
                ));
                transcript.push(item);
            }
            JournalPayload::SessionRewound {
                target_turn_id,
                scope,
            } => {
                if scope != oops_proto::RewindScope::FilesOnly
                    && let Some(pos) = active_turns
                        .iter()
                        .position(|(turn, _)| turn.turn_id == target_turn_id)
                {
                    active_turns.truncate(pos + 1);
                    let retained: Vec<CompletedTurn> =
                        active_turns.iter().map(|(t, _)| t.clone()).collect();
                    transcript = rebuild_history_items(&compaction_summary, &retained);
                }
            }
            JournalPayload::TodoListUpdated { items } => {
                todo_items = items;
            }
        }

        head_id = Some(entry.id);
    }

    let Some(last_id) = head_id else {
        return Err(AgentError::CorruptedJournal {
            session_id: expected_session_id.clone(),
            line: 1,
            message: "journal file is empty".to_string(),
        });
    };

    // When a persisted UserMessage was expanded with `@path` context at runtime, replaying
    // its raw prompt changes the outbound wire prefix for that turn and all subsequent turns.
    if let Some(first_expanded) = active_turns.iter().position(|(_, expanded)| *expanded) {
        for (turn, _) in &mut active_turns[first_expanded..] {
            strip_thinking_signatures(&mut turn.messages);
        }
    }
    let active_turns = active_turns.into_iter().map(|(turn, _)| turn).collect();

    Ok((
        last_id,
        JournalReplay {
            compaction_summary,
            active_turns,
            transcript,
            active_provider,
            last_config_change,
            last_reasoning_effort,
            session_usage,
            todo_items,
        },
    ))
}

/// Removes the session journal and any associated checkpoint snapshots, returning
/// [`AgentError::SessionNotFound`] if the journal is missing.
pub async fn delete_session(sessions_dir: &Path, session_id: &SessionId) -> Result<(), AgentError> {
    let path = journal_path(sessions_dir, session_id);
    match fs::remove_file(&path).await {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(AgentError::SessionNotFound {
                session_id: session_id.clone(),
            });
        }
        Err(source) => return Err(AgentError::JournalIo { path, source }),
    }
    let cp_dir = crate::checkpoint::checkpoints_dir(sessions_dir, session_id);
    if let Err(source) = fs::remove_dir_all(&cp_dir).await
        && source.kind() != ErrorKind::NotFound
    {
        return Err(AgentError::JournalIo {
            path: cp_dir,
            source,
        });
    }
    Ok(())
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;

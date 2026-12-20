use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_proto::{
    EntryId, HistoryItem, JournalEntry, JournalPayload, ProviderKind, SessionId, ToolKind, TurnId,
};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

use crate::AgentError;
use crate::llm::{Message, ToolCallRequest};

const PROMPT_PREVIEW_CHARS: usize = 80;

/// Concise summary of a persisted session journal discovered on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// Validated identifier of the session.
    pub session_id: SessionId,
    /// Active provider protocol (when recorded in `v0.2+` journals).
    pub provider: Option<ProviderKind>,
    /// Active model identifier recorded for the session.
    pub model: String,
    /// Canonicalized workspace root path (when recorded in `v0.2+` journals).
    pub workspace_root: Option<String>,
    /// Unix epoch timestamp (seconds) when the session was created.
    pub created_at_epoch_secs: Option<u64>,
    /// Unix epoch timestamp (seconds) when the journal file was last modified.
    pub updated_at_epoch_secs: u64,
    /// Number of completed turns persisted in the journal.
    pub completed_turns: usize,
    /// Sanitized single-line preview of the first user prompt, if any.
    pub first_prompt: Option<String>,
}

/// Resolves the default XDG sessions directory (`$XDG_DATA_HOME/oops/sessions`
/// or `$HOME/.local/share/oops/sessions`).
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
        .map(|home| {
            PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("oops")
                .join("sessions")
        })
        .ok_or(AgentError::SessionsDirUnavailable)
}

/// Returns the canonical journal file path for `session_id` inside `sessions_dir`.
///
/// Safety relies on [`SessionId`] rejecting empty values, `.`, `..`, and path separators.
#[must_use]
pub fn journal_path(sessions_dir: &Path, session_id: &SessionId) -> PathBuf {
    sessions_dir.join(format!("{session_id}.jsonl"))
}

/// Actor-owned append-only JSONL journal for a single session.
pub(crate) struct SessionJournal {
    path: PathBuf,
    file: fs::File,
    head_id: Option<EntryId>,
    #[cfg(test)]
    fail_on_tool_result: bool,
}

/// A single completed conversation turn grouped with its durable [`TurnId`].
#[derive(Debug, Clone)]
pub(crate) struct CompletedTurn {
    pub(crate) turn_id: TurnId,
    pub(crate) messages: Vec<Message>,
}

/// Reconstructed state returned when opening an existing session journal.
pub(crate) struct JournalReplay {
    pub(crate) compaction_summary: Option<String>,
    pub(crate) active_turns: Vec<CompletedTurn>,
    pub(crate) transcript: Vec<HistoryItem>,
    pub(crate) last_config_change: Option<(ProviderKind, String)>,
}

impl SessionJournal {
    /// Creates a brand-new session journal file and durably writes the root `SessionCreated` entry.
    pub(crate) async fn create(
        sessions_dir: &Path,
        session_id: &SessionId,
        provider: ProviderKind,
        model: &str,
        workspace_root: &Path,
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
            #[cfg(test)]
            fail_on_tool_result: false,
        };

        journal
            .append(JournalPayload::SessionCreated {
                session_id: session_id.clone(),
                model: model.to_string(),
                provider: Some(provider),
                workspace_root: Some(workspace_root.display().to_string()),
                created_at_epoch_secs: Some(now_epoch_secs()),
            })
            .await?;

        Ok(journal)
    }

    #[cfg(test)]
    pub(crate) fn set_fail_on_tool_result(&mut self, fail: bool) {
        self.fail_on_tool_result = fail;
    }

    /// Validates an existing JSONL journal, reconstructs completed conversation turns
    /// for both LLM context and frontend transcript replay, and opens the file in
    /// append-only mode without modifying prior bytes.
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

        let file = OpenOptions::new()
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
                #[cfg(test)]
                fail_on_tool_result: false,
            },
            replay,
        ))
    }

    /// Appends a single JSONL record and flushes + syncs it durably before returning.
    pub(crate) async fn append(&mut self, payload: JournalPayload) -> Result<EntryId, AgentError> {
        #[cfg(test)]
        if self.fail_on_tool_result && matches!(payload, JournalPayload::ToolResult { .. }) {
            return Err(AgentError::JournalIo {
                path: self.path.clone(),
                source: std::io::Error::other("injected tool_result write failure"),
            });
        }

        let id = EntryId::generate();
        let entry = JournalEntry {
            id: id.clone(),
            parent_id: self.head_id.clone(),
            payload,
        };

        let mut line = serde_json::to_string(&entry).map_err(|err| AgentError::JournalIo {
            path: self.path.clone(),
            source: std::io::Error::other(err),
        })?;
        line.push('\n');

        self.file
            .write_all(line.as_bytes())
            .await
            .map_err(|source| AgentError::JournalIo {
                path: self.path.clone(),
                source,
            })?;
        self.file
            .flush()
            .await
            .map_err(|source| AgentError::JournalIo {
                path: self.path.clone(),
                source,
            })?;
        self.file
            .sync_data()
            .await
            .map_err(|source| AgentError::JournalIo {
                path: self.path.clone(),
                source,
            })?;

        self.head_id = Some(id.clone());
        Ok(id)
    }
}

fn parse_and_replay(
    expected_session_id: &SessionId,
    content: &str,
) -> Result<(EntryId, JournalReplay), AgentError> {
    let mut seen_ids: HashSet<EntryId> = HashSet::new();
    let mut head_id: Option<EntryId> = None;
    let mut pending: HashMap<TurnId, (Vec<Message>, Vec<HistoryItem>)> = HashMap::new();
    let mut compaction_summary: Option<String> = None;
    let mut active_turns: Vec<CompletedTurn> = Vec::new();
    let mut transcript: Vec<HistoryItem> = Vec::new();
    let mut active_provider: Option<ProviderKind> = None;
    let mut last_config_change: Option<(ProviderKind, String)> = None;
    let mut parsed_count: usize = 0;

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

        if seen_ids.contains(&entry.id) {
            return Err(AgentError::CorruptedJournal {
                session_id: expected_session_id.clone(),
                line: line_no,
                message: format!("duplicate entry id `{}`", entry.id),
            });
        }

        if parsed_count == 0 {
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
            if !seen_ids.contains(parent_id) {
                return Err(AgentError::CorruptedJournal {
                    session_id: expected_session_id.clone(),
                    line: line_no,
                    message: format!("parent_id `{parent_id}` references an unknown entry"),
                });
            }
        }

        seen_ids.insert(entry.id.clone());

        match entry.payload {
            JournalPayload::SessionCreated { provider, .. } => {
                active_provider = provider;
            }
            JournalPayload::UserMessage { turn_id, content } => {
                let (msgs, items) = pending.entry(turn_id).or_default();
                msgs.push(Message::User {
                    content: content.clone(),
                });
                items.push(HistoryItem::User { content });
            }
            JournalPayload::AssistantMessage {
                turn_id,
                content,
                thinking,
                thinking_signature,
                redacted_thinking,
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
                let (msgs, items) = pending.entry(turn_id).or_default();
                if let Some(thought) = thinking.as_ref().filter(|s| !s.is_empty()) {
                    items.push(HistoryItem::Thinking {
                        content: thought.clone(),
                    });
                }
                if !content.is_empty() {
                    items.push(HistoryItem::Assistant {
                        content: content.clone(),
                    });
                }
                msgs.push(Message::Assistant {
                    content,
                    thinking,
                    thinking_signature,
                    redacted_thinking,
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
                let (msgs, items) = pending.entry(turn_id).or_default();
                msgs.push(Message::Tool {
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
                    _ => ToolKind::Unknown,
                };
                items.push(HistoryItem::Tool {
                    tool_call_id,
                    tool,
                    summary: tool_name,
                    ok,
                    output,
                });
            }
            JournalPayload::TurnCompleted { turn_id } => {
                if let Some((messages, items)) = pending.remove(&turn_id) {
                    active_turns.push(CompletedTurn { turn_id, messages });
                    transcript.extend(items);
                }
            }
            JournalPayload::TurnFailed { turn_id, .. } => {
                pending.remove(&turn_id);
            }
            JournalPayload::ConfigChanged { provider, model } => {
                if active_provider != Some(provider) {
                    for turn in &mut active_turns {
                        for msg in &mut turn.messages {
                            if let Message::Assistant {
                                thinking_signature,
                                redacted_thinking,
                                ..
                            } = msg
                            {
                                *thinking_signature = None;
                                redacted_thinking.clear();
                            }
                        }
                    }
                    active_provider = Some(provider);
                }
                last_config_change = Some((provider, model));
            }
            JournalPayload::ContextCompacted {
                summary,
                preserved_turn_ids,
            } => {
                let keep: HashSet<TurnId> = preserved_turn_ids.into_iter().collect();
                active_turns.retain(|turn| keep.contains(&turn.turn_id));
                compaction_summary = Some(summary.clone());
                transcript.push(HistoryItem::Compacted { summary });
            }
        }

        head_id = Some(entry.id);
        parsed_count += 1;
    }

    let Some(last_id) = head_id else {
        return Err(AgentError::CorruptedJournal {
            session_id: expected_session_id.clone(),
            line: 1,
            message: "journal file is empty".to_string(),
        });
    };

    Ok((
        last_id,
        JournalReplay {
            compaction_summary,
            active_turns,
            transcript,
            last_config_change,
        },
    ))
}

/// Lists persisted session summaries under `sessions_dir`, sorted by most recent modification.
///
/// When `workspace_filter` is `Some`, only sessions matching that canonicalized workspace root
/// are returned. Returns an empty list if `sessions_dir` does not exist yet.
pub async fn list_sessions(
    sessions_dir: &Path,
    workspace_filter: Option<&Path>,
) -> Result<Vec<SessionSummary>, AgentError> {
    let canonical_filter = match workspace_filter {
        Some(ws) => {
            let resolved = fs::canonicalize(ws)
                .await
                .unwrap_or_else(|_| ws.to_path_buf());
            Some(resolved.display().to_string())
        }
        None => None,
    };

    let mut read_dir = match fs::read_dir(sessions_dir).await {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(AgentError::JournalIo {
                path: sessions_dir.to_path_buf(),
                source,
            });
        }
    };

    let mut summaries = Vec::new();
    while let Some(entry) = read_dir
        .next_entry()
        .await
        .map_err(|source| AgentError::JournalIo {
            path: sessions_dir.to_path_buf(),
            source,
        })?
    {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext != "jsonl" {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(session_id) = SessionId::parse(stem) else {
            continue;
        };
        let Ok(summary) = read_session_summary(&path, &session_id).await else {
            continue;
        };
        if let Some(expected_ws) = &canonical_filter
            && summary.workspace_root.as_deref() != Some(expected_ws.as_str())
        {
            continue;
        }
        summaries.push(summary);
    }

    summaries.sort_by(|a, b| {
        b.updated_at_epoch_secs
            .cmp(&a.updated_at_epoch_secs)
            .then_with(|| b.session_id.as_str().cmp(a.session_id.as_str()))
    });

    Ok(summaries)
}

/// Inspects a single persisted session journal by validated [`SessionId`].
pub async fn inspect_session(
    sessions_dir: &Path,
    session_id: &SessionId,
) -> Result<SessionSummary, AgentError> {
    let path = journal_path(sessions_dir, session_id);
    read_session_summary(&path, session_id).await
}

/// Returns the most recently updated session matching `workspace_root`, if any.
pub async fn latest_session_for_workspace(
    sessions_dir: &Path,
    workspace_root: &Path,
) -> Result<Option<SessionSummary>, AgentError> {
    let sessions = list_sessions(sessions_dir, Some(workspace_root)).await?;
    Ok(sessions.into_iter().next())
}

/// Deletes a persisted session journal identified by a validated [`SessionId`].
pub async fn delete_session(sessions_dir: &Path, session_id: &SessionId) -> Result<(), AgentError> {
    let path = journal_path(sessions_dir, session_id);
    match fs::remove_file(&path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Err(AgentError::SessionNotFound {
            session_id: session_id.clone(),
        }),
        Err(source) => Err(AgentError::JournalIo { path, source }),
    }
}

async fn read_session_summary(
    path: &Path,
    expected_id: &SessionId,
) -> Result<SessionSummary, AgentError> {
    let meta = match fs::metadata(path).await {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(AgentError::SessionNotFound {
                session_id: expected_id.clone(),
            });
        }
        Err(source) => {
            return Err(AgentError::JournalIo {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let updated_at_epoch_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let content = fs::read_to_string(path)
        .await
        .map_err(|source| AgentError::JournalIo {
            path: path.to_path_buf(),
            source,
        })?;

    summarize_journal_content(expected_id, &content, updated_at_epoch_secs)
}

fn summarize_journal_content(
    expected_id: &SessionId,
    content: &str,
    modified_epoch_secs: u64,
) -> Result<SessionSummary, AgentError> {
    let mut provider: Option<ProviderKind> = None;
    let mut model: Option<String> = None;
    let mut workspace_root: Option<String> = None;
    let mut created_at_epoch_secs: Option<u64> = None;
    let mut completed_turns: usize = 0;
    let mut first_prompt: Option<String> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let entry: JournalEntry =
            serde_json::from_str(trimmed).map_err(|err| AgentError::CorruptedJournal {
                session_id: expected_id.clone(),
                line: line_no,
                message: format!("invalid JSON entry: {err}"),
            })?;

        match entry.payload {
            JournalPayload::SessionCreated {
                session_id,
                model: root_model,
                provider: root_provider,
                workspace_root: root_ws,
                created_at_epoch_secs: root_created,
            } => {
                if &session_id != expected_id {
                    return Err(AgentError::CorruptedJournal {
                        session_id: expected_id.clone(),
                        line: line_no,
                        message: "session_created session_id mismatch".to_string(),
                    });
                }
                model = Some(root_model);
                provider = root_provider;
                workspace_root = root_ws;
                created_at_epoch_secs = root_created;
            }
            JournalPayload::UserMessage { content, .. } => {
                if first_prompt.is_none() {
                    let preview = sanitize_prompt_preview(&content);
                    if !preview.is_empty() {
                        first_prompt = Some(preview);
                    }
                }
            }
            JournalPayload::TurnCompleted { .. } => {
                completed_turns = completed_turns.saturating_add(1);
            }
            JournalPayload::ConfigChanged {
                provider: next_provider,
                model: next_model,
            } => {
                provider = Some(next_provider);
                model = Some(next_model);
            }
            JournalPayload::AssistantMessage { .. }
            | JournalPayload::ToolResult { .. }
            | JournalPayload::TurnFailed { .. }
            | JournalPayload::ContextCompacted { .. } => {}
        }
    }

    let Some(model) = model else {
        return Err(AgentError::CorruptedJournal {
            session_id: expected_id.clone(),
            line: 1,
            message: "missing session_created root record".to_string(),
        });
    };

    Ok(SessionSummary {
        session_id: expected_id.clone(),
        provider,
        model,
        workspace_root,
        created_at_epoch_secs,
        updated_at_epoch_secs: if modified_epoch_secs > 0 {
            modified_epoch_secs
        } else {
            created_at_epoch_secs.unwrap_or(0)
        },
        completed_turns,
        first_prompt,
    })
}

fn sanitize_prompt_preview(raw: &str) -> String {
    let collapsed: String = raw
        .chars()
        .map(|ch| match ch {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let trimmed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(PROMPT_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn resolves_xdg_data_home_before_home_fallback() {
        let env = HashMap::from([("XDG_DATA_HOME", "/custom/data"), ("HOME", "/home/tester")]);
        let dir = resolve_xdg_sessions_dir(|k| env.get(k).map(|v| (*v).to_string()))
            .expect("xdg data home");
        assert_eq!(dir, PathBuf::from("/custom/data/oops/sessions"));

        let home_only = HashMap::from([("HOME", "/home/tester")]);
        let fallback = resolve_xdg_sessions_dir(|k| home_only.get(k).map(|v| (*v).to_string()))
            .expect("home fallback");
        assert_eq!(
            fallback,
            PathBuf::from("/home/tester/.local/share/oops/sessions")
        );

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

        // Legacy v0.1 journal omitting provider/workspace_root/created_at_epoch_secs.
        let v1_id = SessionId::parse("legacy-v1").expect("id");
        let v1_content = concat!(
            "{\"id\":\"e1\",\"parent_id\":null,\"payload\":{\"type\":\"session_created\",\"session_id\":\"legacy-v1\",\"model\":\"gpt-4o-mini\"}}\n",
            "{\"id\":\"e2\",\"parent_id\":\"e1\",\"payload\":{\"type\":\"user_message\",\"turn_id\":\"t1\",\"content\":\"legacy prompt\"}}\n",
            "{\"id\":\"e3\",\"parent_id\":\"e2\",\"payload\":{\"type\":\"turn_completed\",\"turn_id\":\"t1\"}}\n"
        );
        fs::write(journal_path(dir.path(), &v1_id), v1_content)
            .await
            .expect("write v1");

        // v0.2 sessions for ws_a and ws_b.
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
        })
        .await
        .expect("append user");
        j_a.append(JournalPayload::TurnCompleted { turn_id: turn_a })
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

        // Unfiltered list returns all 3 sessions (legacy v1 + both v2).
        let all = list_sessions(dir.path(), None).await.expect("list all");
        assert_eq!(all.len(), 3);

        // Workspace-filtered list returns only ws_a's session.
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

        // Latest session resolution matches ws_a.
        let latest = latest_session_for_workspace(dir.path(), ws_a.path())
            .await
            .expect("latest a")
            .expect("some latest");
        assert_eq!(latest.session_id, id_a);

        // Inspect legacy v1 session works without metadata fields.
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

        // Delete removes journal and subsequent delete returns SessionNotFound.
        delete_session(dir.path(), &id_b).await.expect("delete b");
        let missing = delete_session(dir.path(), &id_b).await.unwrap_err();
        assert!(matches!(missing, AgentError::SessionNotFound { .. }));
    }
}

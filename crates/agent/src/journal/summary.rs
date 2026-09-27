use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use oops_proto::{JournalEntry, JournalPayload, ProviderKind, SessionId};
use tokio::fs;

use super::{JournalChainValidator, SessionSummary, journal_path};
use crate::AgentError;

const PROMPT_PREVIEW_CHARS: usize = 80;

/// Lists session summaries sorted newest-first; filters by canonicalized `workspace_filter` when set.
/// Returns an empty list if `sessions_dir` does not exist.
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
        let Ok((summary, updated_at)) = read_session_summary(&path, &session_id).await else {
            continue;
        };
        if let Some(expected_ws) = &canonical_filter
            && summary.workspace_root.as_deref() != Some(expected_ws.as_str())
        {
            continue;
        }
        summaries.push((summary, updated_at));
    }

    summaries.sort_by(|(a, a_mtime), (b, b_mtime)| {
        b_mtime
            .cmp(a_mtime)
            .then_with(|| b.session_id.as_str().cmp(a.session_id.as_str()))
    });

    Ok(summaries.into_iter().map(|(summary, _)| summary).collect())
}

pub async fn inspect_session(
    sessions_dir: &Path,
    session_id: &SessionId,
) -> Result<SessionSummary, AgentError> {
    let path = journal_path(sessions_dir, session_id);
    read_session_summary(&path, session_id)
        .await
        .map(|(summary, _)| summary)
}

pub async fn latest_session_for_workspace(
    sessions_dir: &Path,
    workspace_root: &Path,
) -> Result<Option<SessionSummary>, AgentError> {
    let sessions = list_sessions(sessions_dir, Some(workspace_root)).await?;
    Ok(sessions.into_iter().next())
}

async fn read_session_summary(
    path: &Path,
    expected_id: &SessionId,
) -> Result<(SessionSummary, Duration), AgentError> {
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
    let modified_since_epoch = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or(Duration::ZERO);

    let content = fs::read_to_string(path)
        .await
        .map_err(|source| AgentError::JournalIo {
            path: path.to_path_buf(),
            source,
        })?;

    summarize_journal_content(expected_id, &content, modified_since_epoch)
}

fn summarize_journal_content(
    expected_id: &SessionId,
    content: &str,
    modified_since_epoch: Duration,
) -> Result<(SessionSummary, Duration), AgentError> {
    let mut validator = JournalChainValidator::new();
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

        validator.validate_entry(expected_id, line_no, &entry)?;

        match entry.payload {
            JournalPayload::SessionCreated {
                model: root_model,
                provider: root_provider,
                workspace_root: root_ws,
                created_at_epoch_secs: root_created,
                ..
            } => {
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
            | JournalPayload::ReasoningEffortChanged { .. }
            | JournalPayload::ContextCompacted { .. }
            | JournalPayload::LocalShell { .. }
            | JournalPayload::SessionRewound { .. }
            | JournalPayload::TodoListUpdated { .. } => {}
        }
    }

    let Some(model) = model else {
        return Err(AgentError::CorruptedJournal {
            session_id: expected_id.clone(),
            line: 1,
            message: "missing session_created root record".to_string(),
        });
    };

    let effective_mtime = if !modified_since_epoch.is_zero() {
        modified_since_epoch
    } else {
        Duration::from_secs(created_at_epoch_secs.unwrap_or(0))
    };

    Ok((
        SessionSummary {
            session_id: expected_id.clone(),
            provider,
            model,
            workspace_root,
            created_at_epoch_secs,
            updated_at_epoch_secs: effective_mtime.as_secs(),
            completed_turns,
            first_prompt,
        },
        effective_mtime,
    ))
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

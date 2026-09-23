use std::io::ErrorKind;
use std::path::Path;

use oops_proto::{JournalEntry, JournalPayload, SessionId};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

use crate::AgentError;
use crate::journal::{journal_path, parse_and_replay};

/// Copies an existing validated session journal into a brand-new session ID without mutating the
/// source journal file.
pub async fn fork_session(
    sessions_dir: &Path,
    source_session_id: &SessionId,
) -> Result<SessionId, AgentError> {
    let source_path = journal_path(sessions_dir, source_session_id);
    let content = match fs::read_to_string(&source_path).await {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(AgentError::SessionNotFound {
                session_id: source_session_id.clone(),
            });
        }
        Err(source) => {
            return Err(AgentError::JournalIo {
                path: source_path,
                source,
            });
        }
    };

    // Validate the full source chain before writing anything.
    let _ = parse_and_replay(source_session_id, &content)?;

    let forked_id = SessionId::generate();
    let mut out = String::with_capacity(content.len() + 64);
    let mut replaced_root = false;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !replaced_root {
            let mut root_entry: JournalEntry =
                serde_json::from_str(trimmed).map_err(|err| AgentError::CorruptedJournal {
                    session_id: source_session_id.clone(),
                    line: 1,
                    message: err.to_string(),
                })?;
            if let JournalPayload::SessionCreated {
                ref mut session_id, ..
            } = root_entry.payload
            {
                *session_id = forked_id.clone();
            }
            let encoded =
                serde_json::to_string(&root_entry).map_err(|err| AgentError::JournalIo {
                    path: source_path.clone(),
                    source: std::io::Error::other(err),
                })?;
            out.push_str(&encoded);
            out.push('\n');
            replaced_root = true;
        } else {
            out.push_str(trimmed);
            out.push('\n');
        }
    }

    fs::create_dir_all(sessions_dir)
        .await
        .map_err(|source| AgentError::JournalIo {
            path: sessions_dir.to_path_buf(),
            source,
        })?;
    let dest_path = journal_path(sessions_dir, &forked_id);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&dest_path)
        .await
        .map_err(|source| AgentError::JournalIo {
            path: dest_path.clone(),
            source,
        })?;
    file.write_all(out.as_bytes())
        .await
        .map_err(|source| AgentError::JournalIo {
            path: dest_path.clone(),
            source,
        })?;
    file.flush().await.map_err(|source| AgentError::JournalIo {
        path: dest_path.clone(),
        source,
    })?;
    file.sync_data()
        .await
        .map_err(|source| AgentError::JournalIo {
            path: dest_path,
            source,
        })?;

    Ok(forked_id)
}

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use oops_proto::{CheckpointSummary, EntryId, SessionId, TurnId};
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::tools::{ExpectedFileState, PreparedMutation};
use crate::workspace::Workspace;

const MAX_CHECKPOINT_BLOB_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PROMPT_PREVIEW_CHARS: usize = 80;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileSnapshotEntry {
    rel_path: String,
    existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TurnCheckpoint {
    turn_id: TurnId,
    prompt_preview: String,
    #[serde(default)]
    files: Vec<FileSnapshotEntry>,
    #[serde(default)]
    ran_bash: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct CheckpointManifest {
    #[serde(default)]
    turns: Vec<TurnCheckpoint>,
}

/// Outcome of restoring workspace files back to a checkpoint.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RewindFileReport {
    pub(crate) restored_files: Vec<String>,
    pub(crate) removed_files: Vec<String>,
    pub(crate) bash_side_effect_warning: bool,
}

enum PreparedFileOp {
    Restore {
        rel_path: String,
        verified_target: PathBuf,
        bytes: Vec<u8>,
    },
    Remove {
        rel_path: String,
        verified_target: PathBuf,
    },
}

/// Validated, preloaded file rewind plan ready to execute after durable journal persistence.
pub(crate) struct PreparedFileRewind {
    target_pos: usize,
    bash_side_effect_warning: bool,
    operations: Vec<PreparedFileOp>,
}

/// Pure local file snapshot store for `/rewind`, stored alongside the session journal.
///
/// Never invokes `git` or modifies the user's git index, stash, or commit history.
pub(crate) struct CheckpointStore {
    root_dir: PathBuf,
    manifest: CheckpointManifest,
}

#[must_use]
pub(crate) fn checkpoints_dir(sessions_dir: &Path, session_id: &SessionId) -> PathBuf {
    sessions_dir.join(format!("{session_id}.checkpoints"))
}

/// Lists all recorded turn checkpoints for `session_id` from disk (returns empty if none).
#[must_use]
pub fn list_session_checkpoints(
    sessions_dir: &Path,
    session_id: &SessionId,
) -> Vec<CheckpointSummary> {
    let store = CheckpointStore::open_sync(sessions_dir, session_id);
    store.list_checkpoints()
}

impl CheckpointStore {
    #[must_use]
    pub(crate) fn open_sync(sessions_dir: &Path, session_id: &SessionId) -> Self {
        let root_dir = checkpoints_dir(sessions_dir, session_id);
        let manifest_path = root_dir.join("manifest.json");
        let manifest = std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<CheckpointManifest>(&raw).ok())
            .unwrap_or_default();
        Self { root_dir, manifest }
    }

    pub(crate) async fn record_pre_image(
        &mut self,
        turn_id: &TurnId,
        prompt_preview: &str,
        workspace: &Workspace,
        mutation: &PreparedMutation,
    ) {
        let rel_path = mutation.relative_display.clone();
        if rel_path.is_empty() {
            return;
        }
        // Only snapshot files strictly inside the primary workspace root.
        if !mutation.resolved_target.starts_with(workspace.root()) {
            return;
        }

        let turn_idx = self.ensure_turn_entry(turn_id, prompt_preview);
        if self.manifest.turns[turn_idx]
            .files
            .iter()
            .any(|e| e.rel_path == rel_path)
        {
            // Keep the first pre-image captured for this file in this turn.
            return;
        }

        let entry = match &mutation.expected_state {
            ExpectedFileState::Missing => FileSnapshotEntry {
                rel_path,
                existed: false,
                blob_name: None,
            },
            ExpectedFileState::ExactBytes(bytes) => {
                let Ok(blob_name) = self.write_blob(bytes).await else {
                    return;
                };
                FileSnapshotEntry {
                    rel_path,
                    existed: true,
                    blob_name: Some(blob_name),
                }
            }
            ExpectedFileState::OversizedFingerprint { .. } => {
                let Ok(bytes) = crate::tools::read_file_bytes_bounded(
                    &mutation.resolved_target,
                    MAX_CHECKPOINT_BLOB_BYTES,
                )
                .await
                else {
                    return;
                };
                let Ok(blob_name) = self.write_blob(&bytes).await else {
                    return;
                };
                FileSnapshotEntry {
                    rel_path,
                    existed: true,
                    blob_name: Some(blob_name),
                }
            }
        };

        self.manifest.turns[turn_idx].files.push(entry);
        let _ = self.save_manifest().await;
    }

    pub(crate) async fn mark_bash_executed(&mut self, turn_id: &TurnId, prompt_preview: &str) {
        let turn_idx = self.ensure_turn_entry(turn_id, prompt_preview);
        if !self.manifest.turns[turn_idx].ran_bash {
            self.manifest.turns[turn_idx].ran_bash = true;
            let _ = self.save_manifest().await;
        }
    }

    pub(crate) async fn register_completed_turn(&mut self, turn_id: &TurnId, prompt_preview: &str) {
        self.ensure_turn_entry(turn_id, prompt_preview);
        let _ = self.save_manifest().await;
    }

    #[must_use]
    pub(crate) fn list_checkpoints(&self) -> Vec<CheckpointSummary> {
        let total = self.manifest.turns.len();
        let mut out = Vec::with_capacity(total);
        for (idx, turn) in self.manifest.turns.iter().enumerate() {
            let after = &self.manifest.turns[idx + 1..];
            let mut modified_after: Vec<String> = Vec::new();
            let mut had_bash_after = false;
            for later in after {
                if later.ran_bash {
                    had_bash_after = true;
                }
                for file in &later.files {
                    if !modified_after.contains(&file.rel_path) {
                        modified_after.push(file.rel_path.clone());
                    }
                }
            }
            out.push(CheckpointSummary {
                turn_id: turn.turn_id.clone(),
                turn_index: idx + 1,
                prompt_preview: turn.prompt_preview.clone(),
                modified_files_after: modified_after,
                had_bash_after,
            });
        }
        out
    }

    #[must_use]
    pub(crate) fn had_bash_after(&self, target_turn_id: &TurnId) -> bool {
        let Some(pos) = self
            .manifest
            .turns
            .iter()
            .position(|t| &t.turn_id == target_turn_id)
        else {
            return false;
        };
        self.manifest.turns[pos + 1..].iter().any(|t| t.ran_bash)
    }

    /// Validates targets and preloads snapshot blobs for turns strictly after `target_turn_id`
    /// without mutating workspace files or the checkpoint manifest.
    pub(crate) async fn prepare_rewind_files_after(
        &self,
        target_turn_id: &TurnId,
        workspace: &Workspace,
    ) -> Result<PreparedFileRewind, String> {
        let Some(pos) = self
            .manifest
            .turns
            .iter()
            .position(|t| &t.turn_id == target_turn_id)
        else {
            return Err(format!("unknown checkpoint turn `{target_turn_id}`"));
        };

        let after = &self.manifest.turns[pos + 1..];
        let bash_side_effect_warning = after.iter().any(|t| t.ran_bash);

        // Walk newest -> oldest so the earliest pre-image after `target_turn_id` wins.
        let mut earliest_snapshots: BTreeMap<String, FileSnapshotEntry> = BTreeMap::new();
        for turn in after.iter().rev() {
            for entry in turn.files.iter().rev() {
                earliest_snapshots.insert(entry.rel_path.clone(), entry.clone());
            }
        }

        let mut operations = Vec::with_capacity(earliest_snapshots.len());
        for (rel_path, entry) in earliest_snapshots {
            let verified_target =
                workspace
                    .resolve_write_target(&rel_path)
                    .await
                    .map_err(|err| {
                        format!("refused to rewind `{rel_path}` outside workspace: {err}")
                    })?;

            if entry.existed {
                let Some(blob_name) = &entry.blob_name else {
                    return Err(format!(
                        "checkpoint snapshot for `{rel_path}` is missing its blob reference"
                    ));
                };
                let blob_path = self.root_dir.join("blobs").join(blob_name);
                let bytes = fs::read(&blob_path).await.map_err(|err| {
                    format!("failed to read snapshot blob for `{rel_path}`: {err}")
                })?;
                operations.push(PreparedFileOp::Restore {
                    rel_path,
                    verified_target,
                    bytes,
                });
            } else {
                operations.push(PreparedFileOp::Remove {
                    rel_path,
                    verified_target,
                });
            }
        }

        Ok(PreparedFileRewind {
            target_pos: pos,
            bash_side_effect_warning,
            operations,
        })
    }

    /// Applies a previously validated [`PreparedFileRewind`] to the workspace and optionally
    /// truncates the checkpoint manifest.
    pub(crate) async fn apply_prepared_rewind(
        &mut self,
        prepared: PreparedFileRewind,
        workspace: &Workspace,
        truncate_manifest: bool,
    ) -> Result<RewindFileReport, String> {
        let mut report = RewindFileReport {
            restored_files: Vec::new(),
            removed_files: Vec::new(),
            bash_side_effect_warning: prepared.bash_side_effect_warning,
        };

        for op in prepared.operations {
            match op {
                PreparedFileOp::Restore {
                    rel_path,
                    verified_target,
                    bytes,
                } => {
                    workspace
                        .write_verified_bytes(&verified_target, true, &bytes)
                        .await
                        .map_err(|err| format!("failed to restore `{rel_path}`: {err}"))?;
                    report.restored_files.push(rel_path);
                }
                PreparedFileOp::Remove {
                    rel_path,
                    verified_target,
                } => match fs::remove_file(&verified_target).await {
                    Ok(()) => report.removed_files.push(rel_path),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(format!("failed to remove created file `{rel_path}`: {err}"));
                    }
                },
            }
        }

        if truncate_manifest {
            self.manifest.turns.truncate(prepared.target_pos + 1);
            let _ = self.save_manifest().await;
        }

        Ok(report)
    }

    pub(crate) async fn truncate_after(&mut self, target_turn_id: &TurnId) {
        if let Some(pos) = self
            .manifest
            .turns
            .iter()
            .position(|t| &t.turn_id == target_turn_id)
        {
            self.manifest.turns.truncate(pos + 1);
            let _ = self.save_manifest().await;
        }
    }

    fn ensure_turn_entry(&mut self, turn_id: &TurnId, prompt_preview: &str) -> usize {
        if let Some(idx) = self
            .manifest
            .turns
            .iter()
            .position(|t| &t.turn_id == turn_id)
        {
            return idx;
        }
        let preview = compact_preview(prompt_preview);
        self.manifest.turns.push(TurnCheckpoint {
            turn_id: turn_id.clone(),
            prompt_preview: preview,
            files: Vec::new(),
            ran_bash: false,
        });
        self.manifest.turns.len() - 1
    }

    async fn write_blob(&self, bytes: &[u8]) -> std::io::Result<String> {
        let blobs_dir = self.root_dir.join("blobs");
        fs::create_dir_all(&blobs_dir).await?;
        let name = format!("{}.blob", EntryId::generate());
        let path = blobs_dir.join(&name);
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await?;
        Ok(name)
    }

    async fn save_manifest(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.root_dir).await?;
        let rendered = serde_json::to_vec_pretty(&self.manifest)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let tmp = self
            .root_dir
            .join(format!(".manifest-{}.tmp", EntryId::generate()));
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .await?;
        file.write_all(&rendered).await?;
        file.flush().await?;
        file.sync_data().await?;
        drop(file);
        fs::rename(&tmp, self.root_dir.join("manifest.json")).await?;
        Ok(())
    }
}

pub(crate) fn compact_preview(raw: &str) -> String {
    let single_line = raw
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("");
    let cleaned = sanitize_preview_controls(single_line);
    let mut out: String = cleaned.chars().take(MAX_PROMPT_PREVIEW_CHARS).collect();
    if cleaned.chars().count() > MAX_PROMPT_PREVIEW_CHARS {
        out.push('…');
    }
    out
}

fn sanitize_preview_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if let Some(&next) = chars.peek() {
                if next == '[' {
                    let _ = chars.next();
                    while let Some(&c) = chars.peek() {
                        let _ = chars.next();
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                    continue;
                } else if next == ']' {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                    continue;
                }
            }
            continue;
        }
        if ch == '\u{009b}' {
            while let Some(&c) = chars.peek() {
                let _ = chars.next();
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\t' | '\r' | '\n') {
                out.push(' ');
            }
            continue;
        }
        out.push(ch);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_preview_strips_ansi_and_control_sequences() {
        let dirty = "\x1b[31mred\x1b[0m \x1b]0;evil-title\x07\u{009b}2Jhello\tworld\x08";
        let clean = compact_preview(dirty);
        assert_eq!(clean, "red hello world");
        assert!(!clean.chars().any(char::is_control));
    }
}

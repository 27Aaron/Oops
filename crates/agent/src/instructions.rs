use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use oops_proto::MAX_INSTRUCTIONS_BYTES;
use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::AgentError;
use crate::workspace::Workspace;

/// Resolves the default user-global instructions path (`$XDG_CONFIG_HOME/oops/AGENTS.md`
/// or `$HOME/.config/oops/AGENTS.md`).
#[must_use]
pub fn default_global_instructions_path() -> Option<PathBuf> {
    resolve_xdg_instructions_path(|key| std::env::var(key).ok())
}

fn resolve_xdg_instructions_path(env_get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = env_get("XDG_CONFIG_HOME").filter(|v| !v.trim().is_empty()) {
        return Some(PathBuf::from(xdg).join("oops").join("AGENTS.md"));
    }
    env_get("HOME")
        .filter(|v| !v.trim().is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("oops")
                .join("AGENTS.md")
        })
}

/// Composes the session-immutable system prompt prefix in deterministic order:
///
/// 1. Base system prompt (`base_prompt`)
/// 2. Optional user-global `AGENTS.md` (`global_path`)
/// 3. Optional `<workspace>/AGENTS.md`
/// 4. Optional `<workspace>/.oops/AGENTS.md`
///
/// Workspace instruction files are validated against the canonicalized `Workspace` boundary,
/// rejecting traversal, symlink escapes, directories, non-regular files, and non-UTF-8 content.
/// Valid UTF-8 files exceeding [`MAX_INSTRUCTIONS_BYTES`] are deterministically truncated on a
/// UTF-8 character boundary.
pub(crate) async fn compose_system_prompt(
    base_prompt: &str,
    global_path: Option<&Path>,
    workspace: &Workspace,
) -> Result<String, AgentError> {
    let mut sections: Vec<String> = Vec::with_capacity(4);
    if !base_prompt.trim().is_empty() {
        sections.push(base_prompt.to_string());
    }

    if let Some(path) = global_path
        && let Some(content) = read_optional_global_file(path, "global AGENTS.md").await?
    {
        sections.push(format!("## User Instructions (`AGENTS.md`)\n\n{content}"));
    }

    if let Some(content) = read_optional_workspace_file(workspace, "AGENTS.md", "AGENTS.md").await?
    {
        sections.push(format!(
            "## Workspace Instructions (`AGENTS.md`)\n\n{content}"
        ));
    }

    if let Some(content) =
        read_optional_workspace_file(workspace, ".oops/AGENTS.md", ".oops/AGENTS.md").await?
    {
        sections.push(format!(
            "## Local Workspace Instructions (`.oops/AGENTS.md`)\n\n{content}"
        ));
    }

    if sections.is_empty() {
        return Ok(base_prompt.to_string());
    }

    Ok(sections.join("\n\n"))
}

async fn read_optional_global_file(
    path: &Path,
    label: &'static str,
) -> Result<Option<String>, AgentError> {
    let meta = match fs::metadata(path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(AgentError::InvalidInstructions {
                label,
                reason: format!("failed to inspect file: {}", err.kind()),
            });
        }
    };

    if meta.is_dir() {
        return Err(AgentError::InvalidInstructions {
            label,
            reason: "expected a regular file, found a directory".to_string(),
        });
    }
    if !meta.is_file() {
        return Err(AgentError::InvalidInstructions {
            label,
            reason: "must be a regular file".to_string(),
        });
    }

    read_bounded_utf8(path, label).await
}

async fn read_optional_workspace_file(
    workspace: &Workspace,
    rel_path: &str,
    label: &'static str,
) -> Result<Option<String>, AgentError> {
    let candidate = workspace.root().join(rel_path);
    match fs::symlink_metadata(&candidate).await {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(AgentError::InvalidInstructions {
                label,
                reason: format!("failed to inspect file: {}", err.kind()),
            });
        }
    }

    // Re-resolve strictly through `Workspace` to reject symlink escapes,
    // dangling symlinks, directories, and non-regular files (such as FIFOs).
    let canonical = workspace
        .resolve_existing_file(rel_path)
        .await
        .map_err(|reason| AgentError::InvalidInstructions { label, reason })?;

    read_bounded_utf8(&canonical, label).await
}

async fn read_bounded_utf8(path: &Path, label: &'static str) -> Result<Option<String>, AgentError> {
    let file = fs::File::open(path)
        .await
        .map_err(|err| AgentError::InvalidInstructions {
            label,
            reason: format!("failed to open file: {}", err.kind()),
        })?;

    let mut buf = Vec::new();
    file.take((MAX_INSTRUCTIONS_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .await
        .map_err(|err| AgentError::InvalidInstructions {
            label,
            reason: format!("failed to read file: {}", err.kind()),
        })?;

    let truncated = buf.len() > MAX_INSTRUCTIONS_BYTES;
    let slice = if truncated {
        &buf[..MAX_INSTRUCTIONS_BYTES]
    } else {
        &buf[..]
    };

    let valid_text = match std::str::from_utf8(slice) {
        Ok(text) => text,
        Err(err) if truncated && err.error_len().is_none() => {
            // A multi-byte UTF-8 sequence straddled the 32 KiB cap; slice back to the last valid char.
            std::str::from_utf8(&slice[..err.valid_up_to()]).map_err(|_| {
                AgentError::InvalidInstructions {
                    label,
                    reason: "must be valid UTF-8 text".to_string(),
                }
            })?
        }
        Err(_) => {
            return Err(AgentError::InvalidInstructions {
                label,
                reason: "must be valid UTF-8 text".to_string(),
            });
        }
    };

    let trimmed = valid_text.trim();
    if trimmed.is_empty() && !truncated {
        return Ok(None);
    }

    if truncated {
        Ok(Some(format!(
            "{trimmed}\n[truncated at {MAX_INSTRUCTIONS_BYTES} bytes]"
        )))
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_xdg_config_home_before_home_fallback() {
        let with_xdg = resolve_xdg_instructions_path(|k| match k {
            "XDG_CONFIG_HOME" => Some("/custom/config".to_string()),
            "HOME" => Some("/home/user".to_string()),
            _ => None,
        });
        assert_eq!(
            with_xdg,
            Some(PathBuf::from("/custom/config/oops/AGENTS.md"))
        );

        let with_home = resolve_xdg_instructions_path(|k| match k {
            "XDG_CONFIG_HOME" => Some("   ".to_string()),
            "HOME" => Some("/home/user".to_string()),
            _ => None,
        });
        assert_eq!(
            with_home,
            Some(PathBuf::from("/home/user/.config/oops/AGENTS.md"))
        );

        let neither = resolve_xdg_instructions_path(|_| None);
        assert_eq!(neither, None);
    }
}

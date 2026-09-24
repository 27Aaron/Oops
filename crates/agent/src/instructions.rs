use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use oops_proto::MAX_INSTRUCTIONS_BYTES;
use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::AgentError;
use crate::workspace::Workspace;

/// Returns user-level global `AGENTS.md` path: prefers `$HOME/.oops/AGENTS.md`, then
/// `$XDG_CONFIG_HOME/oops/AGENTS.md` or `$HOME/.config/oops/AGENTS.md`.
#[must_use]
pub fn default_global_instructions_path() -> Option<PathBuf> {
    resolve_global_instructions_path(|key| std::env::var(key).ok(), |p| p.exists())
}

/// Lists existing configuration files that contribute to layered config resolution, in precedence order.
#[must_use]
pub fn active_config_paths(workspace_root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(3);
    if let Some(xdg) = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        candidates.push(PathBuf::from(xdg).join("oops").join("config.toml"));
    } else if let Some(home) = std::env::var("HOME").ok().filter(|v| !v.trim().is_empty()) {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("oops")
                .join("config.toml"),
        );
    }
    if let Some(home) = std::env::var("HOME").ok().filter(|v| !v.trim().is_empty()) {
        let dot_oops = PathBuf::from(home).join(".oops").join("config.toml");
        if !candidates.contains(&dot_oops) {
            candidates.push(dot_oops);
        }
    }
    candidates.push(workspace_root.join(".oops").join("config.toml"));
    candidates.into_iter().filter(|p| p.is_file()).collect()
}

/// Lists existing startup `AGENTS.md` files loaded into the static system prompt, in load order.
#[must_use]
pub fn active_instruction_paths(workspace_root: &Path, global_path: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(3);
    if let Some(global) = global_path
        && global.is_file()
    {
        paths.push(global.to_path_buf());
    }
    let root_agents = workspace_root.join("AGENTS.md");
    if root_agents.is_file() {
        paths.push(root_agents);
    }
    let local_agents = workspace_root.join(".oops").join("AGENTS.md");
    if local_agents.is_file() {
        paths.push(local_agents);
    }
    paths
}

fn resolve_global_instructions_path(
    env_get: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let dot_oops = env_get("HOME")
        .filter(|v| !v.trim().is_empty())
        .map(|home| PathBuf::from(home).join(".oops").join("AGENTS.md"));
    if let Some(ref p) = dot_oops
        && exists(p)
    {
        return Some(p.clone());
    }

    let xdg_path = resolve_xdg_instructions_path(&env_get);
    if let Some(ref p) = xdg_path
        && (env_get("XDG_CONFIG_HOME").is_some_and(|v| !v.trim().is_empty()) || exists(p))
    {
        return Some(p.clone());
    }

    dot_oops.or(xdg_path)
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

/// Discovers any not-yet-loaded subdirectory `AGENTS.md` files along the ancestor chain from
/// `workspace.root()` (exclusive) down to `accessed_target`'s directory (inclusive).
///
/// Strictly ignores `CLAUDE.md`. Each subdirectory is marked in `loaded_dirs` so it is injected at
/// most once per session.
pub(crate) async fn discover_subdir_instructions(
    workspace: &Workspace,
    accessed_rel_path: &str,
    loaded_dirs: &mut HashSet<PathBuf>,
) -> Vec<(String, String)> {
    let trimmed = accessed_rel_path.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Vec::new();
    }
    let candidate = workspace.root().join(trimmed);
    let Ok(canonical) = fs::canonicalize(&candidate).await else {
        return Vec::new();
    };
    if !canonical.starts_with(workspace.root()) {
        return Vec::new();
    }

    let leaf_dir = match fs::metadata(&canonical).await {
        Ok(meta) if meta.is_dir() => canonical.as_path(),
        Ok(_) => canonical.parent().unwrap_or(workspace.root()),
        Err(_) => return Vec::new(),
    };
    let Ok(rel_dir) = leaf_dir.strip_prefix(workspace.root()) else {
        return Vec::new();
    };

    let mut chain = Vec::new();
    let mut cur = workspace.root().to_path_buf();
    for comp in rel_dir.components() {
        cur.push(comp.as_os_str());
        chain.push(cur.clone());
    }

    let mut discovered = Vec::new();
    for dir in chain {
        if !loaded_dirs.insert(dir.clone()) {
            continue;
        }
        let rel_agents = workspace.display_relative(&dir.join("AGENTS.md"));
        if let Ok(Some(content)) =
            read_optional_workspace_file(workspace, &rel_agents, "subdir AGENTS.md").await
        {
            discovered.push((rel_agents, content));
        }
    }
    discovered
}

/// Appends discovered subdirectory `AGENTS.md` blocks to a tool's model-facing message text so
/// they land strictly in the dynamic message tail without mutating the static system prefix.
#[must_use]
pub(crate) fn format_scoped_instructions_suffix(discovered: &[(String, String)]) -> String {
    let mut out = String::new();
    for (rel_path, content) in discovered {
        out.push_str(&format!(
            "\n\n<scoped_instructions path=\"{rel_path}\">\n{content}\n</scoped_instructions>"
        ));
    }
    out
}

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
    // Check symlink_metadata first so missing files return Ok(None) while dangling symlinks still fail validation below.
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
            // Truncation split a multi-byte UTF-8 sequence; trim to the last complete char.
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

        let prefers_dot_oops = resolve_global_instructions_path(
            |k| match k {
                "HOME" => Some("/home/user".to_string()),
                _ => None,
            },
            |p| p == Path::new("/home/user/.oops/AGENTS.md"),
        );
        assert_eq!(
            prefers_dot_oops,
            Some(PathBuf::from("/home/user/.oops/AGENTS.md"))
        );
    }
}

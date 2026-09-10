use std::path::{Component, Path, PathBuf};

use tokio::fs;

use crate::AgentError;

/// Bounded local project root enforcing path safety for all filesystem operations.
#[derive(Debug, Clone)]
pub(crate) struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// Validates and canonicalizes the workspace root directory.
    pub(crate) async fn new(root: &Path) -> Result<Self, AgentError> {
        let canonical =
            fs::canonicalize(root)
                .await
                .map_err(|_| AgentError::InvalidWorkspaceRoot {
                    path: root.to_path_buf(),
                })?;
        let meta =
            fs::metadata(&canonical)
                .await
                .map_err(|_| AgentError::InvalidWorkspaceRoot {
                    path: root.to_path_buf(),
                })?;
        if !meta.is_dir() {
            return Err(AgentError::InvalidWorkspaceRoot {
                path: root.to_path_buf(),
            });
        }
        Ok(Self { root: canonical })
    }

    /// Returns the canonicalized workspace root path.
    #[must_use]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves an existing file path strictly inside the canonicalized workspace root.
    ///
    /// Rejects `..` traversal, symlink escapes outside the workspace, and directories.
    pub(crate) async fn resolve_existing_file(&self, raw_path: &str) -> Result<PathBuf, String> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("path must not be empty".to_string());
        }

        let candidate = self.root.join(trimmed);
        let canonical = fs::canonicalize(&candidate)
            .await
            .map_err(|err| format!("failed to resolve `{trimmed}`: {err}"))?;

        if !canonical.starts_with(&self.root) {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        let meta = fs::metadata(&canonical)
            .await
            .map_err(|err| format!("failed to inspect `{trimmed}`: {err}"))?;
        if meta.is_dir() {
            return Err(format!("path `{trimmed}` is a directory, expected a file"));
        }
        if !meta.is_file() {
            return Err(format!(
                "path `{trimmed}` is not a regular file and cannot be read"
            ));
        }

        Ok(canonical)
    }

    /// Resolves a target file path for creation or overwrite strictly inside the workspace root.
    ///
    /// Rejects lexical traversal outside the workspace, directories, symlinks pointing outside
    /// the workspace (including symlinked parent directories), and dangling symlinks.
    pub(crate) async fn resolve_write_target(&self, raw_path: &str) -> Result<PathBuf, String> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("path must not be empty".to_string());
        }

        let candidate = self.root.join(trimmed);
        let normalized = normalize_lexical(&candidate)?;
        if !normalized.starts_with(&self.root) {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        let rel = normalized
            .strip_prefix(&self.root)
            .map_err(|_| format!("path `{trimmed}` escapes workspace boundary"))?;
        if rel.as_os_str().is_empty() {
            return Err("target path cannot be the workspace root directory".to_string());
        }

        let mut current = self.root.clone();
        for comp in rel.components() {
            let Component::Normal(seg) = comp else {
                return Err(format!("path `{trimmed}` contains an invalid component"));
            };
            current.push(seg);

            match fs::symlink_metadata(&current).await {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let target = fs::canonicalize(&current).await.map_err(|_| {
                        format!("path `{trimmed}` contains a symlink that cannot be verified inside workspace")
                    })?;
                    if !target.starts_with(&self.root) {
                        return Err(format!(
                            "path `{trimmed}` escapes workspace boundary via symlink"
                        ));
                    }
                    current = target;
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("failed to inspect `{trimmed}`: {err}")),
            }
        }

        if let Ok(meta) = fs::metadata(&current).await {
            if meta.is_dir() {
                return Err(format!("path `{trimmed}` is a directory, expected a file"));
            }
            if !meta.is_file() {
                return Err(format!(
                    "path `{trimmed}` is not a regular file and cannot be written"
                ));
            }
        }

        Ok(current)
    }

    /// Re-validates `raw_path` against symlink escapes and writes `content` inside
    /// the workspace, creating missing parent directories as needed.
    pub(crate) async fn write_file(&self, raw_path: &str, content: &str) -> Result<(), String> {
        let target = self.resolve_write_target(raw_path).await?;
        if !target.starts_with(&self.root) {
            return Err("target path escapes workspace boundary".to_string());
        }
        if let Some(parent) = target.parent()
            && parent != self.root
        {
            fs::create_dir_all(parent)
                .await
                .map_err(|err| format!("failed to create parent directory: {err}"))?;
        }
        fs::write(&target, content.as_bytes())
            .await
            .map_err(|err| format!("failed to write file: {err}"))
    }

    /// Resolves an existing directory path strictly inside the canonicalized workspace root.
    ///
    /// When `raw_path` is `None` or empty, returns the canonicalized workspace root itself.
    /// Rejects `..` traversal, symlink escapes outside the workspace, and non-directories.
    pub(crate) async fn resolve_existing_dir(
        &self,
        raw_path: Option<&str>,
    ) -> Result<PathBuf, String> {
        let Some(trimmed) = raw_path.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self.root.clone());
        };

        let candidate = self.root.join(trimmed);
        let canonical = fs::canonicalize(&candidate)
            .await
            .map_err(|err| format!("failed to resolve `{trimmed}`: {err}"))?;

        if !canonical.starts_with(&self.root) {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        let meta = fs::metadata(&canonical)
            .await
            .map_err(|err| format!("failed to inspect `{trimmed}`: {err}"))?;
        if !meta.is_dir() {
            return Err(format!(
                "path `{trimmed}` is not a directory, expected a directory"
            ));
        }

        Ok(canonical)
    }

    /// Resolves an existing regular file or directory strictly inside the workspace root.
    ///
    /// When `raw_path` is `None` or empty, returns the canonicalized workspace root itself.
    /// Rejects `..` traversal, symlink escapes outside the workspace, and special files (FIFOs).
    pub(crate) async fn resolve_existing_entry(
        &self,
        raw_path: Option<&str>,
    ) -> Result<PathBuf, String> {
        let Some(trimmed) = raw_path.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self.root.clone());
        };

        let candidate = self.root.join(trimmed);
        let canonical = fs::canonicalize(&candidate)
            .await
            .map_err(|err| format!("failed to resolve `{trimmed}`: {err}"))?;

        if !canonical.starts_with(&self.root) {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        let meta = fs::metadata(&canonical)
            .await
            .map_err(|err| format!("failed to inspect `{trimmed}`: {err}"))?;
        if !(meta.is_dir() || meta.is_file()) {
            return Err(format!(
                "path `{trimmed}` is not a regular file or directory"
            ));
        }

        Ok(canonical)
    }

    /// Formats a resolved workspace path relative to the workspace root for UI/diff display.
    #[must_use]
    pub(crate) fn display_relative(&self, resolved: &Path) -> String {
        display_relative_posix(&self.root, resolved)
    }
}

/// Formats `resolved` relative to `root` using forward `/` separators.
#[must_use]
pub(crate) fn display_relative_posix(root: &Path, resolved: &Path) -> String {
    match resolved.strip_prefix(root) {
        Ok(rel) => {
            let mut parts = Vec::new();
            for comp in rel.components() {
                if let Component::Normal(seg) = comp {
                    parts.push(seg.to_string_lossy());
                }
            }
            if parts.is_empty() {
                ".".to_string()
            } else {
                parts.join("/")
            }
        }
        Err(_) => resolved.to_string_lossy().into_owned(),
    }
}

fn normalize_lexical(path: &Path) -> Result<PathBuf, String> {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {
                    return Err("path escapes root directory".to_string());
                }
                _ => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    Ok(out)
}

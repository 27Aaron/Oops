use std::path::{Component, Path, PathBuf};

use tokio::fs;

use crate::AgentError;

#[derive(Debug, Clone)]
pub(crate) struct Workspace {
    root: PathBuf,
}

impl Workspace {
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

    #[must_use]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) async fn resolve_existing_file(&self, raw_path: &str) -> Result<PathBuf, String> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("path must not be empty".to_string());
        }

        let canonical = self.resolve_existing_canonical(trimmed).await?;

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

    async fn resolve_existing_canonical(&self, trimmed: &str) -> Result<PathBuf, String> {
        let candidate = self.root.join(trimmed);
        let normalized = normalize_lexical(&candidate)
            .map_err(|_| format!("path `{trimmed}` escapes workspace boundary"))?;
        if !normalized.starts_with(&self.root) {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        let canonical = fs::canonicalize(&candidate)
            .await
            .map_err(|err| format!("failed to resolve `{trimmed}`: {err}"))?;
        if !canonical.starts_with(&self.root) {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        Ok(canonical)
    }

    pub(crate) async fn resolve_write_target(&self, raw_path: &str) -> Result<PathBuf, String> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("path must not be empty".to_string());
        }

        let candidate = self.root.join(trimmed);
        let normalized = normalize_lexical(&candidate)
            .map_err(|_| format!("path `{trimmed}` escapes workspace boundary"))?;
        if !normalized.starts_with(&self.root) {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        let rel = normalized
            .strip_prefix(&self.root)
            .map_err(|_| format!("path `{trimmed}` escapes workspace boundary"))?;
        self.resolve_write_components(rel, trimmed).await
    }

    async fn resolve_write_components(&self, rel: &Path, display: &str) -> Result<PathBuf, String> {
        if rel.as_os_str().is_empty() {
            return Err("target path cannot be the workspace root directory".to_string());
        }

        let mut current = self.root.clone();
        for comp in rel.components() {
            let Component::Normal(seg) = comp else {
                return Err(format!("path `{display}` contains an invalid component"));
            };
            current.push(seg);

            match fs::symlink_metadata(&current).await {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let target = fs::canonicalize(&current).await.map_err(|_| {
                        format!("path `{display}` contains a symlink that cannot be verified inside workspace")
                    })?;
                    if !target.starts_with(&self.root) {
                        return Err(format!(
                            "path `{display}` escapes workspace boundary via symlink"
                        ));
                    }
                    current = target;
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("failed to inspect `{display}`: {err}")),
            }
        }

        if let Ok(meta) = fs::metadata(&current).await {
            if meta.is_dir() {
                return Err(format!("path `{display}` is a directory, expected a file"));
            }
            if !meta.is_file() {
                return Err(format!(
                    "path `{display}` is not a regular file and cannot be written"
                ));
            }
        }

        Ok(current)
    }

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

    /// Writes `content` to an already canonically resolved workspace file,
    /// re-checking each path component against symlinks and non-regular files.
    pub(crate) async fn write_canonical_file(
        &self,
        canonical_target: &Path,
        content: &str,
    ) -> Result<(), String> {
        let rel = canonical_target
            .strip_prefix(&self.root)
            .map_err(|_| "target path escapes workspace boundary".to_string())?;
        let display = self.display_relative(canonical_target);
        let verified = self.resolve_write_components(rel, &display).await?;
        if !verified.starts_with(&self.root) {
            return Err("target path escapes workspace boundary".to_string());
        }
        if verified != canonical_target {
            return Err(format!(
                "file `{display}` changed target on disk before writing; re-read and retry"
            ));
        }
        fs::write(&verified, content.as_bytes())
            .await
            .map_err(|err| format!("failed to write file: {err}"))
    }

    pub(crate) async fn resolve_existing_dir(
        &self,
        raw_path: Option<&str>,
    ) -> Result<PathBuf, String> {
        let Some(trimmed) = raw_path.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self.root.clone());
        };

        let canonical = self.resolve_existing_canonical(trimmed).await?;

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

    pub(crate) async fn resolve_existing_entry(
        &self,
        raw_path: Option<&str>,
    ) -> Result<PathBuf, String> {
        let Some(trimmed) = raw_path.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self.root.clone());
        };

        let canonical = self.resolve_existing_canonical(trimmed).await?;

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

    #[must_use]
    pub(crate) fn display_relative(&self, resolved: &Path) -> String {
        display_relative_posix(&self.root, resolved)
    }
}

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

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn resolve_existing_returns_uniform_boundary_error_for_outside_paths() {
        let outer = TempDir::new().expect("outer");
        let ws_dir = TempDir::new().expect("ws");
        let existing_file = outer.path().join("exists.txt");
        let missing_file = outer.path().join("missing.txt");
        let type_probe = existing_file.join("child");
        let locked_dir = outer.path().join("locked");
        std::fs::write(&existing_file, "secret\n").expect("write outside");
        std::fs::create_dir_all(&locked_dir).expect("mkdir locked");
        std::fs::write(locked_dir.join("hidden.txt"), "secret\n").expect("write locked");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");
        }

        let ws = Workspace::new(ws_dir.path()).await.expect("workspace");
        let locked_probe = locked_dir.join("hidden.txt");
        let cases = [
            existing_file.to_string_lossy().into_owned(),
            missing_file.to_string_lossy().into_owned(),
            type_probe.to_string_lossy().into_owned(),
            locked_probe.to_string_lossy().into_owned(),
            "../does-not-exist".to_string(),
            "../../../../../../etc/shadow".to_string(),
        ];

        for raw in &cases {
            let expected = format!("path `{raw}` escapes workspace boundary");
            assert_eq!(ws.resolve_existing_file(raw).await.unwrap_err(), expected);
            assert_eq!(
                ws.resolve_existing_dir(Some(raw)).await.unwrap_err(),
                expected
            );
            assert_eq!(
                ws.resolve_existing_entry(Some(raw)).await.unwrap_err(),
                expected
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o700))
                .expect("restore permissions");
        }
    }
}

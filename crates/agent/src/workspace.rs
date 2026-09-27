use std::path::{Component, Path, PathBuf};

use oops_proto::EntryId;
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::AgentError;

#[derive(Debug, Clone)]
pub(crate) struct Workspace {
    root: PathBuf,
    additional_dirs: Vec<PathBuf>,
    /// Non-canonical lexical aliases (e.g. macOS `/tmp/...` -> `/private/tmp/...`) for configured roots.
    lexical_aliases: Vec<(PathBuf, PathBuf)>,
}

impl Workspace {
    pub(crate) async fn new(root: &Path) -> Result<Self, AgentError> {
        Self::with_additional_dirs(root, &[]).await
    }

    pub(crate) async fn with_additional_dirs(
        root: &Path,
        additional_dirs: &[PathBuf],
    ) -> Result<Self, AgentError> {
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

        let mut lexical_aliases = Vec::new();
        record_lexical_alias(root, &canonical, &mut lexical_aliases);

        let mut canonical_extras = Vec::with_capacity(additional_dirs.len());
        for dir in additional_dirs {
            let extra =
                fs::canonicalize(dir)
                    .await
                    .map_err(|_| AgentError::InvalidWorkspaceRoot {
                        path: dir.to_path_buf(),
                    })?;
            let extra_meta =
                fs::metadata(&extra)
                    .await
                    .map_err(|_| AgentError::InvalidWorkspaceRoot {
                        path: dir.to_path_buf(),
                    })?;
            if !extra_meta.is_dir() {
                return Err(AgentError::InvalidWorkspaceRoot {
                    path: dir.to_path_buf(),
                });
            }
            record_lexical_alias(dir, &extra, &mut lexical_aliases);
            if extra != canonical && !canonical_extras.contains(&extra) {
                canonical_extras.push(extra);
            }
        }

        Ok(Self {
            root: canonical,
            additional_dirs: canonical_extras,
            lexical_aliases,
        })
    }

    #[must_use]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub(crate) fn allowed_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::with_capacity(1 + self.additional_dirs.len());
        roots.push(self.root.clone());
        roots.extend(self.additional_dirs.iter().cloned());
        roots
    }

    fn containing_root(&self, path: &Path) -> Option<&Path> {
        if path.starts_with(&self.root) {
            return Some(&self.root);
        }
        self.additional_dirs
            .iter()
            .find(|dir| path.starts_with(dir))
            .map(PathBuf::as_path)
    }

    fn is_within_allowed_roots(&self, path: &Path) -> bool {
        self.containing_root(path).is_some()
    }

    /// Maps a lexically normalized candidate path to `(canonical_base_root, remapped_path)` when
    /// it falls inside a canonical root or a configured non-canonical root alias (such as `/tmp`
    /// on macOS). Lexical `..` escapes are already folded before matching.
    fn match_allowed_lexical(&self, normalized: &Path) -> Option<(&Path, PathBuf)> {
        if let Some(base) = self.containing_root(normalized) {
            return Some((base, normalized.to_path_buf()));
        }
        for (alias, canonical) in &self.lexical_aliases {
            if let Ok(rel) = normalized.strip_prefix(alias) {
                return Some((canonical.as_path(), canonical.join(rel)));
            }
        }
        None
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
        if self.match_allowed_lexical(&normalized).is_none() {
            return Err(format!("path `{trimmed}` escapes workspace boundary"));
        }

        let canonical = fs::canonicalize(&candidate)
            .await
            .map_err(|err| format!("failed to resolve `{trimmed}`: {err}"))?;
        if !self.is_within_allowed_roots(&canonical) {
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
        let (base_root, remapped) = self
            .match_allowed_lexical(&normalized)
            .ok_or_else(|| format!("path `{trimmed}` escapes workspace boundary"))?;
        let base_root = base_root.to_path_buf();

        let rel = remapped
            .strip_prefix(&base_root)
            .map_err(|_| format!("path `{trimmed}` escapes workspace boundary"))?;
        self.resolve_write_components(&base_root, rel, trimmed)
            .await
    }

    async fn resolve_write_components(
        &self,
        base_root: &Path,
        rel: &Path,
        display: &str,
    ) -> Result<PathBuf, String> {
        if rel.as_os_str().is_empty() {
            return Err("target path cannot be the workspace root directory".to_string());
        }

        let mut current = base_root.to_path_buf();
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
                    if !self.is_within_allowed_roots(&target) {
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

    /// Writes UTF-8 `content` to a previously resolved workspace target.
    pub(crate) async fn write_verified_target(
        &self,
        expected_target: &Path,
        create_parents: bool,
        content: &str,
    ) -> Result<(), String> {
        self.write_verified_bytes(expected_target, create_parents, content.as_bytes())
            .await
    }

    /// Writes raw `bytes` to a previously resolved workspace target, re-validating
    /// every path component against symlinks and non-regular files.
    pub(crate) async fn write_verified_bytes(
        &self,
        expected_target: &Path,
        create_parents: bool,
        bytes: &[u8],
    ) -> Result<(), String> {
        let base_root = self
            .containing_root(expected_target)
            .ok_or_else(|| "target path escapes workspace boundary".to_string())?
            .to_path_buf();
        let rel = expected_target
            .strip_prefix(&base_root)
            .map_err(|_| "target path escapes workspace boundary".to_string())?;
        let display = self.display_relative(expected_target);
        let verified = self
            .resolve_write_components(&base_root, rel, &display)
            .await?;
        if !self.is_within_allowed_roots(&verified) {
            return Err("target path escapes workspace boundary".to_string());
        }
        if verified != expected_target {
            return Err(format!(
                "file `{display}` changed target on disk before writing; re-read and retry"
            ));
        }
        if create_parents
            && let Some(parent) = verified.parent()
            && parent != base_root
        {
            fs::create_dir_all(parent)
                .await
                .map_err(|err| format!("failed to create parent directory: {err}"))?;
        }
        atomic_write_file(&verified, bytes).await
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

fn record_lexical_alias(raw: &Path, canonical: &Path, aliases: &mut Vec<(PathBuf, PathBuf)>) {
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(raw)
    } else {
        return;
    };
    if let Ok(norm) = normalize_lexical(&abs)
        && norm != canonical
        && !aliases.iter().any(|(existing, _)| existing == &norm)
    {
        aliases.push((norm, canonical.to_path_buf()));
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

/// Writes `bytes` via a sibling temporary file + `sync_data` + `rename` to prevent partial-write
/// corruption, preserving existing file permissions on overwrite.
async fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "target path has no parent directory".to_string())?;
    let existing_perms = fs::metadata(target).await.ok().map(|m| m.permissions());

    let tmp_name = format!(".oops-write-{}.tmp", EntryId::generate());
    let tmp_path = parent.join(tmp_name);

    let write_res: std::io::Result<()> = async {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .await?;
        if let Some(perms) = existing_perms {
            file.set_permissions(perms).await?;
        }
        file.write_all(bytes).await?;
        file.flush().await?;
        file.sync_data().await?;
        drop(file);
        fs::rename(&tmp_path, target).await?;
        Ok(())
    }
    .await;

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(format!("failed to write file: {err}"));
    }
    Ok(())
}

/// Resolves (and optionally creates) a nested subdirectory under `workspace_root` while
/// verifying every path component stays strictly within the canonicalized workspace root.
pub fn ensure_contained_subdir(
    workspace_root: &Path,
    relative_components: &[&str],
    create: bool,
) -> Result<PathBuf, String> {
    let canonical_root = std::fs::canonicalize(workspace_root)
        .map_err(|err| format!("failed to canonicalize workspace root: {err}"))?;
    let mut current = canonical_root.clone();

    for component in relative_components {
        if component.is_empty()
            || *component == "."
            || *component == ".."
            || component.contains(['/', '\\'])
        {
            return Err(format!(
                "invalid workspace subdirectory segment `{component}`"
            ));
        }
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let resolved = std::fs::canonicalize(&current).map_err(|_| {
                        format!(
                            "workspace path `{}` escapes workspace boundary",
                            relative_components.join("/")
                        )
                    })?;
                    if !resolved.starts_with(&canonical_root) {
                        return Err(format!(
                            "workspace path `{}` escapes workspace boundary",
                            relative_components.join("/")
                        ));
                    }
                    let target_meta = std::fs::metadata(&resolved).map_err(|err| {
                        format!(
                            "failed to inspect `{}`: {err}",
                            relative_components.join("/")
                        )
                    })?;
                    if !target_meta.is_dir() {
                        return Err(format!(
                            "workspace path `{}` is not a directory",
                            relative_components.join("/")
                        ));
                    }
                    current = resolved;
                } else if !meta.is_dir() {
                    return Err(format!(
                        "workspace path `{}` is not a directory",
                        relative_components.join("/")
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Err(format!(
                        "workspace path `{}` does not exist",
                        relative_components.join("/")
                    ));
                }
                std::fs::create_dir(&current).map_err(|create_err| {
                    format!(
                        "failed to create workspace directory `{}`: {create_err}",
                        relative_components.join("/")
                    )
                })?;
            }
            Err(err) => {
                return Err(format!(
                    "failed to inspect workspace path `{}`: {err}",
                    relative_components.join("/")
                ));
            }
        }
    }

    let canonical_dir = std::fs::canonicalize(&current)
        .map_err(|err| format!("failed to canonicalize workspace directory: {err}"))?;
    if !canonical_dir.starts_with(&canonical_root) {
        return Err(format!(
            "workspace path `{}` escapes workspace boundary",
            relative_components.join("/")
        ));
    }
    Ok(canonical_dir)
}

/// Verifies that an existing file path (if present) does not escape `workspace_root` via symlink.
pub(crate) fn verify_contained_existing_file(
    workspace_root: &Path,
    target: &Path,
) -> Result<(), String> {
    let canonical_root = std::fs::canonicalize(workspace_root)
        .map_err(|err| format!("failed to canonicalize workspace root: {err}"))?;
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let resolved = std::fs::canonicalize(target)
                    .map_err(|_| "target file escapes workspace boundary".to_string())?;
                if !resolved.starts_with(&canonical_root) {
                    return Err("target file escapes workspace boundary".to_string());
                }
                let target_meta = std::fs::metadata(&resolved)
                    .map_err(|err| format!("failed to inspect target file: {err}"))?;
                if !target_meta.is_file() {
                    return Err("target path is not a regular file".to_string());
                }
            } else if !meta.is_file() {
                return Err("target path is not a regular file".to_string());
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to inspect target file: {err}")),
    }
}

/// Reads a regular UTF-8 file up to `max_bytes`, optionally enforcing canonical containment
/// inside `containment_root` to prevent symlink escapes, special-file hangs, or unbounded reads.
pub fn read_bounded_regular_file(
    path: &Path,
    containment_root: Option<&Path>,
    max_bytes: usize,
) -> Result<String, String> {
    use std::io::Read;

    let resolved = if let Some(root) = containment_root {
        let canonical_root = std::fs::canonicalize(root)
            .map_err(|err| format!("failed to canonicalize workspace root: {err}"))?;
        let canonical_path = std::fs::canonicalize(path)
            .map_err(|_| "file path escapes workspace boundary or does not exist".to_string())?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err("file path escapes workspace boundary".to_string());
        }
        canonical_path
    } else {
        path.to_path_buf()
    };

    let meta =
        std::fs::metadata(&resolved).map_err(|err| format!("failed to inspect file: {err}"))?;
    if !meta.is_file() {
        return Err("path is not a regular file".to_string());
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!("file exceeds maximum size ({max_bytes} bytes)"));
    }

    let file =
        std::fs::File::open(&resolved).map_err(|err| format!("failed to open file: {err}"))?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read file: {err}"))?;
    if buf.len() > max_bytes {
        return Err(format!("file exceeds maximum size ({max_bytes} bytes)"));
    }
    String::from_utf8(buf).map_err(|_| "file is not valid UTF-8".to_string())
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

    #[tokio::test]
    async fn additional_dirs_allow_whitelisted_paths_and_reject_unauthorized_siblings_and_escapes()
    {
        let parent = TempDir::new().expect("parent");
        let primary = parent.path().join("primary");
        let allowed = parent.path().join("allowed-extra");
        let forbidden = parent.path().join("forbidden-sibling");
        std::fs::create_dir_all(&primary).expect("mkdir primary");
        std::fs::create_dir_all(&allowed).expect("mkdir allowed");
        std::fs::create_dir_all(&forbidden).expect("mkdir forbidden");
        std::fs::write(allowed.join("shared.txt"), "ok\n").expect("write allowed");
        std::fs::write(forbidden.join("secret.txt"), "nope\n").expect("write forbidden");

        let ws = Workspace::with_additional_dirs(&primary, std::slice::from_ref(&allowed))
            .await
            .expect("workspace with extra dir");

        let resolved_abs = ws
            .resolve_existing_file(&allowed.join("shared.txt").to_string_lossy())
            .await
            .expect("absolute allowed file");
        assert!(resolved_abs.ends_with("shared.txt"));

        let resolved_rel = ws
            .resolve_existing_file("../allowed-extra/shared.txt")
            .await
            .expect("relative allowed file");
        assert_eq!(resolved_rel, resolved_abs);

        let new_file = allowed.join("nested").join("created.txt");
        let write_target = ws
            .resolve_write_target(&new_file.to_string_lossy())
            .await
            .expect("write target in allowed dir");
        ws.write_verified_target(&write_target, true, "hello extra\n")
            .await
            .expect("write inside allowed dir");
        assert_eq!(
            std::fs::read_to_string(&new_file).expect("read written"),
            "hello extra\n"
        );

        let forbidden_path = forbidden.join("secret.txt").to_string_lossy().into_owned();
        assert!(
            ws.resolve_existing_file(&forbidden_path)
                .await
                .unwrap_err()
                .contains("escapes workspace boundary")
        );
        assert!(
            ws.resolve_write_target(&forbidden.join("new.txt").to_string_lossy())
                .await
                .unwrap_err()
                .contains("escapes workspace boundary")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let escape_link = allowed.join("escape_link.txt");
            symlink(forbidden.join("secret.txt"), &escape_link).expect("symlink escape");
            assert!(
                ws.resolve_existing_file(&escape_link.to_string_lossy())
                    .await
                    .unwrap_err()
                    .contains("escapes workspace boundary")
            );
            assert!(
                ws.resolve_write_target(&escape_link.to_string_lossy())
                    .await
                    .unwrap_err()
                    .contains("escapes workspace boundary")
            );
        }

        // Invalid or non-directory additional_dir fails Workspace construction.
        let invalid =
            Workspace::with_additional_dirs(&primary, &[parent.path().join("does-not-exist")])
                .await;
        assert!(matches!(
            invalid,
            Err(AgentError::InvalidWorkspaceRoot { .. })
        ));
    }

    #[tokio::test]
    async fn atomic_write_replaces_file_preserves_permissions_and_leaves_no_temp_files() {
        let dir = TempDir::new().expect("ws");
        let target_path = dir.path().join("script.sh");
        std::fs::write(&target_path, "#!/bin/sh\necho old\n").expect("seed file");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }

        let ws = Workspace::new(dir.path()).await.expect("workspace");
        let resolved = ws
            .resolve_write_target("script.sh")
            .await
            .expect("resolve target");
        ws.write_verified_target(&resolved, false, "#!/bin/sh\necho new\n")
            .await
            .expect("atomic overwrite");

        assert_eq!(
            std::fs::read_to_string(&target_path).expect("read overwritten"),
            "#!/bin/sh\necho new\n"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target_path)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755, "overwrite must preserve existing permissions");
        }

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .expect("readdir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["script.sh".to_string()]);
    }
}

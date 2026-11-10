use std::fs;
use std::path::{Component, Path, PathBuf};

use oops_proto::OopsError;

/// 工作区边界守卫：所有文件与命令路径必须落在此规范化根目录内。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    root: PathBuf,
    /// 记录原始逻辑根路径（如根目录经 symlink 访问时的前缀），用于接受对应的合法绝对路径。
    original_root: Option<PathBuf>,
}

impl WorkspaceRoot {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, OopsError> {
        let raw_input = root.as_ref();
        let canonical = fs::canonicalize(raw_input).map_err(|err| {
            OopsError::Io(format!(
                "failed to resolve workspace root {}: {err}",
                raw_input.display()
            ))
        })?;
        if !canonical.is_dir() {
            return Err(OopsError::Config(format!(
                "workspace root is not a directory: {}",
                canonical.display()
            )));
        }
        let raw_abs = if raw_input.is_absolute() {
            raw_input.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(raw_input))
                .unwrap_or_else(|_| raw_input.to_path_buf())
        };
        let original_root = lexical_normalize(&raw_abs)
            .ok()
            .filter(|p| p.is_absolute() && p != &canonical);
        Ok(Self {
            root: canonical,
            original_root,
        })
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    /// 解析已存在的目标路径，规范化后校验其位于工作区内（拒绝 symlink 逃逸）。
    pub fn resolve_existing(&self, raw: &str) -> Result<PathBuf, OopsError> {
        let candidate = self.join_candidate(raw)?;
        let canonical = fs::canonicalize(&candidate)
            .map_err(|err| OopsError::Tool(format!("failed to resolve path `{raw}`: {err}")))?;
        self.ensure_inside(&canonical, raw)?;
        Ok(canonical)
    }

    /// 解析写入目标路径：允许末段文件或父目录尚未创建，但所有已存在祖先不可经 symlink 逃出工作区。
    pub fn resolve_for_write(&self, raw: &str) -> Result<PathBuf, OopsError> {
        let candidate = self.join_candidate(raw)?;
        let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
        let mut current = candidate.as_path();

        let existing_ancestor = loop {
            match fs::canonicalize(current) {
                Ok(canonical) => break canonical,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // 悬空符号链接会使 canonicalize 返回 NotFound，需用 lstat 阻断写逃逸。
                    match fs::symlink_metadata(current) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            return Err(OopsError::PermissionDenied(format!(
                                "path `{raw}` targets or traverses a dangling symlink"
                            )));
                        }
                        Ok(_) => {
                            return Err(OopsError::Tool(format!(
                                "failed to inspect path `{raw}`: path changed during resolution"
                            )));
                        }
                        Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(meta_err) => {
                            return Err(OopsError::Tool(format!(
                                "failed to inspect path `{raw}`: {meta_err}"
                            )));
                        }
                    }

                    let Some(name) = current.file_name() else {
                        return Err(OopsError::PermissionDenied(format!(
                            "path `{raw}` escapes workspace root"
                        )));
                    };
                    missing_tail.push(name.to_os_string());
                    current = current.parent().ok_or_else(|| {
                        OopsError::PermissionDenied(format!("path `{raw}` escapes workspace root"))
                    })?;
                }
                Err(err) => {
                    return Err(OopsError::Tool(format!(
                        "failed to inspect path `{raw}`: {err}"
                    )));
                }
            }
        };

        self.ensure_inside(&existing_ancestor, raw)?;

        let mut resolved = existing_ancestor;
        for segment in missing_tail.into_iter().rev() {
            resolved.push(segment);
        }
        self.ensure_inside(&resolved, raw)?;
        Ok(resolved)
    }

    pub fn display_relative(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.root)
            .ok()
            .or_else(|| {
                self.original_root
                    .as_deref()
                    .and_then(|orig| abs.strip_prefix(orig).ok())
            })
            .unwrap_or(abs)
            .to_string_lossy()
            .into_owned()
    }

    fn join_candidate(&self, raw: &str) -> Result<PathBuf, OopsError> {
        if raw.trim().is_empty() {
            return Err(OopsError::Tool("path must not be empty".into()));
        }
        let path = Path::new(raw);
        let normalized = if path.is_absolute() {
            let norm = lexical_normalize(path)?;
            if norm.starts_with(&self.root) {
                norm
            } else if let Some(orig) = &self.original_root
                && let Ok(rel) = norm.strip_prefix(orig)
            {
                if rel.as_os_str().is_empty() {
                    self.root.clone()
                } else {
                    self.root.join(rel)
                }
            } else {
                return Err(OopsError::PermissionDenied(format!(
                    "path `{raw}` escapes workspace root"
                )));
            }
        } else {
            lexical_normalize(&self.root.join(path))?
        };
        // 先做词法边界拦截，避免后续探测工作区外的路径存在性。
        self.ensure_inside(&normalized, raw)?;
        Ok(normalized)
    }

    fn ensure_inside(&self, path: &Path, raw: &str) -> Result<(), OopsError> {
        if path.starts_with(&self.root) {
            Ok(())
        } else {
            Err(OopsError::PermissionDenied(format!(
                "path `{raw}` escapes workspace root"
            )))
        }
    }
}

fn lexical_normalize(path: &Path) -> Result<PathBuf, OopsError> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(OopsError::PermissionDenied(
                        "path traverses above filesystem root".into(),
                    ));
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_workspace(tag: &str) -> (PathBuf, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("oops-ws-{tag}-{nanos}"));
        let ws = base.join("repo");
        let outside = base.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        (base, ws)
    }

    #[test]
    fn allows_relative_and_nested_new_paths() {
        let (base, ws) = temp_workspace("ok");
        fs::write(ws.join("a.txt"), "hi").unwrap();
        let guard = WorkspaceRoot::new(&ws).unwrap();

        let existing = guard.resolve_existing("a.txt").unwrap();
        assert_eq!(guard.display_relative(&existing), "a.txt");

        let new_file = guard.resolve_for_write("sub/dir/b.txt").unwrap();
        assert!(new_file.ends_with("sub/dir/b.txt"));
        assert!(new_file.starts_with(guard.path()));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_parent_traversal_and_outside_absolute_path() {
        let (base, ws) = temp_workspace("traversal");
        let outside_file = base.join("outside/secret.txt");
        fs::write(&outside_file, "nope").unwrap();
        let guard = WorkspaceRoot::new(&ws).unwrap();

        assert!(matches!(
            guard.resolve_existing("../outside/secret.txt"),
            Err(OopsError::PermissionDenied(_))
        ));
        assert!(matches!(
            guard.resolve_for_write("../outside/new.txt"),
            Err(OopsError::PermissionDenied(_))
        ));
        assert!(matches!(
            guard.resolve_existing(outside_file.to_str().unwrap()),
            Err(OopsError::PermissionDenied(_))
        ));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_symlink_escape_for_read_and_write() {
        let (base, ws) = temp_workspace("symlink");
        let outside_dir = base.join("outside");
        let outside_file = outside_dir.join("secret.txt");
        fs::write(&outside_file, "secret").unwrap();

        symlink(&outside_file, ws.join("link_file")).unwrap();
        symlink(&outside_dir, ws.join("link_dir")).unwrap();

        let guard = WorkspaceRoot::new(&ws).unwrap();

        assert!(matches!(
            guard.resolve_existing("link_file"),
            Err(OopsError::PermissionDenied(_))
        ));
        assert!(matches!(
            guard.resolve_for_write("link_file"),
            Err(OopsError::PermissionDenied(_))
        ));
        assert!(matches!(
            guard.resolve_for_write("link_dir/nested/pwn.txt"),
            Err(OopsError::PermissionDenied(_))
        ));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_dangling_symlink_writes_including_chains() {
        let (base, ws) = temp_workspace("dangling");
        let outside_new = base.join("outside/new.txt");
        let outside_missing_dir = base.join("outside/missing_dir");

        symlink(&outside_new, ws.join("dangling_file")).unwrap();
        symlink(ws.join("dangling_file"), ws.join("dangling_hop1")).unwrap();
        symlink(ws.join("dangling_hop1"), ws.join("dangling_hop2")).unwrap();
        symlink(&outside_missing_dir, ws.join("dangling_dir")).unwrap();

        let guard = WorkspaceRoot::new(&ws).unwrap();

        assert!(matches!(
            guard.resolve_for_write("dangling_file"),
            Err(OopsError::PermissionDenied(_))
        ));
        assert!(matches!(
            guard.resolve_for_write("dangling_hop2"),
            Err(OopsError::PermissionDenied(_))
        ));
        assert!(matches!(
            guard.resolve_for_write("dangling_dir/sub/pwn.txt"),
            Err(OopsError::PermissionDenied(_))
        ));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn allows_absolute_paths_via_symlinked_workspace_root() {
        let (base, ws) = temp_workspace("symlink-root");
        let link_root = base.join("repo-link");
        symlink(&ws, &link_root).unwrap();
        fs::write(ws.join("hello.txt"), "world").unwrap();
        fs::write(base.join("outside/secret.txt"), "nope").unwrap();

        let guard = WorkspaceRoot::new(&link_root).unwrap();

        let via_link = guard
            .resolve_existing(link_root.join("hello.txt").to_str().unwrap())
            .unwrap();
        assert_eq!(guard.display_relative(&via_link), "hello.txt");

        let via_canonical = guard
            .resolve_existing(ws.join("hello.txt").to_str().unwrap())
            .unwrap();
        assert_eq!(via_link, via_canonical);

        let write_via_link = guard
            .resolve_for_write(link_root.join("sub/new.txt").to_str().unwrap())
            .unwrap();
        assert!(write_via_link.starts_with(guard.path()));
        assert!(write_via_link.ends_with("sub/new.txt"));

        assert!(matches!(
            guard.resolve_existing(link_root.join("../outside/secret.txt").to_str().unwrap()),
            Err(OopsError::PermissionDenied(_))
        ));

        let _ = fs::remove_dir_all(&base);
    }
}

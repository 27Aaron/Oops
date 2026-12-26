use std::fs;
use std::path::{Component, Path, PathBuf};

use oops_proto::OopsError;

/// 工作区边界守卫：所有目标路径必须落在该规范化根目录内。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    root: PathBuf,
    /// 根目录经 symlink 访问时保存原始逻辑前缀，以兼容对应的合法绝对路径。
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
        let original_root = lexical_normalize(&raw_abs).ok().filter(|p| {
            p.is_absolute()
                && p != &canonical
                && fs::canonicalize(p).ok().as_ref() == Some(&canonical)
        });
        Ok(Self {
            root: canonical,
            original_root,
        })
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    /// 解析已存在路径并校验其规范化物理路径位于工作区内（目标缺失返回 `Tool` 错误，越界返回 `PermissionDenied`）。
    pub fn resolve_existing(&self, raw: &str) -> Result<PathBuf, OopsError> {
        let candidate = self.join_candidate(raw)?;
        let canonical = fs::canonicalize(&candidate)
            .map_err(|err| OopsError::Tool(format!("failed to resolve path `{raw}`: {err}")))?;
        self.ensure_inside(&canonical, raw)?;
        Ok(canonical)
    }

    /// 解析写入路径：允许末段文件或父目录尚未存在，但已存在祖先不得经 symlink 逃出工作区。
    pub fn resolve_for_write(&self, raw: &str) -> Result<PathBuf, OopsError> {
        let candidate = self.join_candidate(raw)?;
        let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
        let mut current = candidate.as_path();

        let existing_ancestor = loop {
            match fs::canonicalize(current) {
                Ok(canonical) => break canonical,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // canonicalize 对悬空符号链接返回 NotFound，须再用 lstat 阻断写逃逸。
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
                resolve_via_parent_symlinks(&self.root, &norm, raw)?
            }
        } else {
            lexical_normalize(&self.root.join(path))?
        };
        // 先做词法边界校验，避免探测工作区外路径是否存在。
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

fn resolve_via_parent_symlinks(root: &Path, norm: &Path, raw: &str) -> Result<PathBuf, OopsError> {
    // 兼容父目录自身为符号链接（如 macOS `/tmp -> /private/tmp`）的合法工作区绝对路径，且不暴露工作区外路径存在性。
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = norm;

    loop {
        match fs::symlink_metadata(current) {
            Ok(meta) => {
                if let Ok(canon) = fs::canonicalize(current) {
                    if canon.starts_with(root) {
                        let mut out = canon;
                        for seg in missing_tail.into_iter().rev() {
                            out.push(seg);
                        }
                        return Ok(out);
                    }
                    break;
                }
                if !meta.file_type().is_symlink() {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => break,
        }

        let Some(name) = current.file_name() else {
            break;
        };
        missing_tail.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent;
    }

    Err(OopsError::PermissionDenied(format!(
        "path `{raw}` escapes workspace root"
    )))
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

    use super::*;
    use crate::test_support::TestDir;

    fn temp_workspace(tag: &str) -> (TestDir, PathBuf) {
        let base = TestDir::new(tag);
        let ws = base.join("repo");
        let outside = base.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        (base, ws)
    }

    #[test]
    fn allows_relative_and_nested_new_paths() {
        let (_base, ws) = temp_workspace("ok");
        fs::write(ws.join("a.txt"), "hi").unwrap();
        let guard = WorkspaceRoot::new(&ws).unwrap();

        let existing = guard.resolve_existing("a.txt").unwrap();
        assert_eq!(guard.display_relative(&existing), "a.txt");

        let new_file = guard.resolve_for_write("sub/dir/b.txt").unwrap();
        assert!(new_file.ends_with("sub/dir/b.txt"));
        assert!(new_file.starts_with(guard.path()));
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
    }

    #[test]
    fn rejects_forged_original_root_via_symlink_parent_dotdot() {
        let (base, ws) = temp_workspace("forged-orig");
        let outside = base.join("outside");
        let decoy = outside.join("repo");
        fs::create_dir_all(&decoy).unwrap();
        fs::write(decoy.join("secret.txt"), "decoy-secret").unwrap();
        fs::write(ws.join("ok.txt"), "ok").unwrap();

        // sub/to_deep -> base/nested/deep，使 sub/to_deep/../../repo 物理指向 base/repo (ws)，
        // 但词法折叠后会指向 outside/repo (decoy)。
        let deep = base.join("nested/deep");
        let sub = outside.join("sub");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(&sub).unwrap();
        symlink(&deep, sub.join("to_deep")).unwrap();

        let forged_root_arg = sub.join("to_deep").join("..").join("..").join("repo");
        assert_eq!(
            fs::canonicalize(&forged_root_arg).unwrap(),
            fs::canonicalize(&ws).unwrap()
        );
        assert_eq!(lexical_normalize(&forged_root_arg).unwrap(), decoy);

        let guard = WorkspaceRoot::new(&forged_root_arg).unwrap();
        assert!(
            matches!(
                guard.resolve_existing(decoy.join("secret.txt").to_str().unwrap()),
                Err(OopsError::PermissionDenied(_))
            ),
            "must not accept decoy path via unverified lexical original_root"
        );
    }
}

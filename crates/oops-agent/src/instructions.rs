use std::fs::{self, File};
use std::io::{self, Read};

use oops_proto::OopsError;

use crate::workspace::WorkspaceRoot;

const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;

/// 读取工作区根目录的 `AGENTS.md`（受限读取 32KB 并区分不存在与 I/O、编码、越界错误）。
pub fn try_load_workspace_instructions(
    workspace: &WorkspaceRoot,
) -> Result<Option<String>, OopsError> {
    let raw_path = workspace.path().join("AGENTS.md");
    match fs::symlink_metadata(&raw_path) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(OopsError::Io(format!("failed to inspect AGENTS.md: {err}")));
        }
    }

    let canonical = workspace.resolve_existing("AGENTS.md")?;
    let meta = fs::metadata(&canonical)
        .map_err(|err| OopsError::Io(format!("failed to inspect AGENTS.md: {err}")))?;
    if !meta.is_file() {
        return Ok(None);
    }

    let file = File::open(&canonical)
        .map_err(|err| OopsError::Io(format!("failed to open AGENTS.md: {err}")))?;

    let mut buf = Vec::new();
    file.take((MAX_INSTRUCTIONS_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|err| OopsError::Io(format!("failed to read AGENTS.md: {err}")))?;

    let hit_limit = buf.len() > MAX_INSTRUCTIONS_BYTES;
    let text = decode_bounded_utf8(&buf, hit_limit)?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if !hit_limit && trimmed.len() <= MAX_INSTRUCTIONS_BYTES {
        Ok(Some(trimmed.to_owned()))
    } else {
        let mut cut = trimmed.len().min(MAX_INSTRUCTIONS_BYTES);
        while cut > 0 && !trimmed.is_char_boundary(cut) {
            cut -= 1;
        }
        Ok(Some(format!(
            "{}\n[AGENTS.md truncated at {cut} bytes]",
            &trimmed[..cut],
        )))
    }
}

/// 仅因受限读取在末尾劈开多字节 UTF-8 时回退到合法边界；其余非法字节一律报错。
fn decode_bounded_utf8(buf: &[u8], hit_limit: bool) -> Result<&str, OopsError> {
    match std::str::from_utf8(buf) {
        Ok(text) => Ok(text),
        Err(err) if hit_limit && err.error_len().is_none() => {
            std::str::from_utf8(&buf[..err.valid_up_to()])
                .map_err(|e| OopsError::Io(format!("AGENTS.md is not valid UTF-8: {e}")))
        }
        Err(err) => Err(OopsError::Io(format!(
            "AGENTS.md is not valid UTF-8: {err}"
        ))),
    }
}

/// 读取工作区根目录的 `AGENTS.md`（超过 32KB 时截断，出错时回退为 `None`）。
pub fn load_workspace_instructions(workspace: &WorkspaceRoot) -> Option<String> {
    try_load_workspace_instructions(workspace).ok().flatten()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_ws(tag: &str) -> (PathBuf, WorkspaceRoot) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-inst-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let ws = WorkspaceRoot::new(&dir).unwrap();
        (dir, ws)
    }

    #[test]
    fn loads_agents_md_and_ignores_claude_md() {
        let (dir, ws) = temp_ws("only_agents");
        fs::write(dir.join("CLAUDE.md"), "should be ignored").unwrap();
        assert_eq!(try_load_workspace_instructions(&ws).unwrap(), None);
        assert_eq!(load_workspace_instructions(&ws), None);

        fs::write(dir.join("AGENTS.md"), "# Rules\nAlways test.").unwrap();
        assert_eq!(
            try_load_workspace_instructions(&ws).unwrap().as_deref(),
            Some("# Rules\nAlways test.")
        );
        assert_eq!(
            load_workspace_instructions(&ws).as_deref(),
            Some("# Rules\nAlways test.")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strips_utf8_bom_and_handles_empty_files() {
        let (dir, ws) = temp_ws("bom_empty");

        fs::write(dir.join("AGENTS.md"), "\u{feff}# Rules\nKeep it clean.\n").unwrap();
        assert_eq!(
            try_load_workspace_instructions(&ws).unwrap().as_deref(),
            Some("# Rules\nKeep it clean.")
        );

        fs::write(dir.join("AGENTS.md"), "").unwrap();
        assert_eq!(try_load_workspace_instructions(&ws).unwrap(), None);

        fs::write(dir.join("AGENTS.md"), "\u{feff}   \n\t  ").unwrap();
        assert_eq!(try_load_workspace_instructions(&ws).unwrap(), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncates_multibyte_utf8_above_32kb_with_actual_cut_bytes() {
        let (dir, ws) = temp_ws("trunc_utf8");

        // 12000 * 3 = 36000 bytes; 32768 is not a multiple of 3, so cut must be 32766.
        let content = "中".repeat(12_000);
        fs::write(dir.join("AGENTS.md"), &content).unwrap();
        let loaded = try_load_workspace_instructions(&ws).unwrap().unwrap();
        assert!(loaded.ends_with("\n[AGENTS.md truncated at 32766 bytes]"));
        let prefix = loaded
            .strip_suffix("\n[AGENTS.md truncated at 32766 bytes]")
            .unwrap();
        assert_eq!(prefix.len(), 32_766);

        // 1 ASCII byte + repeated 3-byte chars causes take(32769) to split a UTF-8 char at the end.
        let split_end = format!("a{}", "中".repeat(12_000));
        fs::write(dir.join("AGENTS.md"), &split_end).unwrap();
        let loaded_split = try_load_workspace_instructions(&ws).unwrap().unwrap();
        assert!(loaded_split.ends_with("\n[AGENTS.md truncated at 32767 bytes]"));
        let prefix_split = loaded_split
            .strip_suffix("\n[AGENTS.md truncated at 32767 bytes]")
            .unwrap();
        assert_eq!(prefix_split.len(), 32_767);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn surfaces_invalid_utf8_symlink_escape_and_ignores_directory() {
        let (dir, ws) = temp_ws("errors");

        fs::write(dir.join("AGENTS.md"), [0xff, 0xfe, b'x']).unwrap();
        let err = try_load_workspace_instructions(&ws).unwrap_err();
        assert!(matches!(err, OopsError::Io(ref msg) if msg.contains("UTF-8")));
        assert_eq!(load_workspace_instructions(&ws), None);

        fs::remove_file(dir.join("AGENTS.md")).unwrap();
        fs::create_dir(dir.join("AGENTS.md")).unwrap();
        assert_eq!(try_load_workspace_instructions(&ws).unwrap(), None);

        fs::remove_dir(dir.join("AGENTS.md")).unwrap();
        let outside = dir.parent().unwrap().join(format!(
            "oops-inst-outside-{}.md",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&outside, "secret outside rules").unwrap();
        symlink(&outside, dir.join("AGENTS.md")).unwrap();
        let err = try_load_workspace_instructions(&ws).unwrap_err();
        assert!(matches!(err, OopsError::PermissionDenied(_)));
        assert_eq!(load_workspace_instructions(&ws), None);

        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn surfaces_permission_error_on_unreadable_agents_md() {
        let (dir, ws) = temp_ws("perm");
        let path = dir.join("AGENTS.md");
        fs::write(&path, "secret rules").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

        if File::open(&path).is_err() {
            let err = try_load_workspace_instructions(&ws).unwrap_err();
            assert!(matches!(err, OopsError::Io(_)));
            assert_eq!(load_workspace_instructions(&ws), None);
        }

        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
        let _ = fs::remove_dir_all(&dir);
    }
}

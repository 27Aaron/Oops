use std::fs;

use crate::workspace::WorkspaceRoot;

const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;

/// 仅加载工作区根目录的 `AGENTS.md`（刻意忽略 `CLAUDE.md`），静态拼接以保持 Prompt Cache 稳定。
pub fn load_workspace_instructions(workspace: &WorkspaceRoot) -> Option<String> {
    let path = workspace.resolve_existing("AGENTS.md").ok()?;
    if !path.is_file() {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= MAX_INSTRUCTIONS_BYTES {
        Some(trimmed.to_owned())
    } else {
        let mut cut = MAX_INSTRUCTIONS_BYTES;
        while cut > 0 && !trimmed.is_char_boundary(cut) {
            cut -= 1;
        }
        Some(format!(
            "{}\n[AGENTS.md truncated at {} bytes]",
            &trimmed[..cut],
            MAX_INSTRUCTIONS_BYTES
        ))
    }
}

#[cfg(test)]
mod tests {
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
        assert_eq!(load_workspace_instructions(&ws), None);

        fs::write(dir.join("AGENTS.md"), "# Rules\nAlways test.").unwrap();
        assert_eq!(
            load_workspace_instructions(&ws).as_deref(),
            Some("# Rules\nAlways test.")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

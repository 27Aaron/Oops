use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use oops_proto::EntryId;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Maximum draft size read back from an external editor (512 KiB).
pub(super) const MAX_EDITOR_DRAFT_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EditorCommand {
    pub(super) program: String,
    pub(super) args: Vec<String>,
}

/// Resolves the external editor from `$VISUAL`, then `$EDITOR`, then the platform default.
pub(super) fn resolve_editor_command() -> Result<EditorCommand, String> {
    resolve_editor_command_from(|key| std::env::var(key).ok())
}

pub(super) fn resolve_editor_command_from(
    env_get: impl Fn(&str) -> Option<String>,
) -> Result<EditorCommand, String> {
    if let Some(visual) = env_get("VISUAL").filter(|v| !v.trim().is_empty()) {
        return parse_editor_command(&visual);
    }
    if let Some(editor) = env_get("EDITOR").filter(|v| !v.trim().is_empty()) {
        return parse_editor_command(&editor);
    }
    #[cfg(windows)]
    let fallback = "notepad";
    #[cfg(not(windows))]
    let fallback = "vi";

    parse_editor_command(fallback)
}

/// Parses an editor command string into program + arguments with basic POSIX quote handling.
pub(super) fn parse_editor_command(raw: &str) -> Result<EditorCommand, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        chars.next();
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                } else {
                    current.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err("dangling trailing backslash in editor command".to_string());
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                c => {
                    in_token = true;
                    current.push(c);
                }
            },
        }
    }

    if quote.is_some() {
        return Err("unterminated quote in editor command".to_string());
    }
    if in_token {
        tokens.push(current);
    }

    let mut iter = tokens.into_iter();
    let Some(program) = iter.next().filter(|p| !p.is_empty()) else {
        return Err("editor command must not be empty".to_string());
    };
    Ok(EditorCommand {
        program,
        args: iter.collect(),
    })
}

/// Private temporary `.md` draft file removed unconditionally on [`Drop`].
pub(super) struct TempDraftFile {
    path: PathBuf,
}

impl TempDraftFile {
    pub(super) fn create(initial_content: &str) -> Result<Self, String> {
        Self::create_in(&std::env::temp_dir(), initial_content)
    }

    pub(super) fn create_in(dir: &Path, initial_content: &str) -> Result<Self, String> {
        let unique = EntryId::generate();
        let pid = std::process::id();
        let path = dir.join(format!("oops-draft-{pid}-{unique}.md"));

        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts
            .open(&path)
            .map_err(|err| format!("failed to create temporary draft file: {err}"))?;
        let guard = Self { path };

        file.write_all(initial_content.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|err| format!("failed to write temporary draft file: {err}"))?;
        Ok(guard)
    }

    #[must_use]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDraftFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Writes `initial_draft` to a private temp `.md` file, invokes `cmd`, reads back edits, and cleans up.
pub(super) async fn edit_draft_with_editor(
    cmd: &EditorCommand,
    initial_draft: &str,
) -> Result<String, String> {
    let draft = TempDraftFile::create(initial_draft)?;
    let status = Command::new(&cmd.program)
        .args(&cmd.args)
        .arg(draft.path())
        .status()
        .await
        .map_err(|err| format!("failed to launch `{}`: {err}", cmd.program))?;

    if !status.success() {
        let detail = match status.code() {
            Some(code) => format!("exit status {code}"),
            None => "terminated by signal".to_string(),
        };
        return Err(format!("`{}` aborted ({detail})", cmd.program));
    }

    let file = tokio::fs::File::open(draft.path())
        .await
        .map_err(|err| format!("failed to read temporary draft file: {err}"))?;
    let mut bytes = Vec::new();
    file.take((MAX_EDITOR_DRAFT_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| format!("failed to read temporary draft file: {err}"))?;

    if bytes.len() > MAX_EDITOR_DRAFT_BYTES {
        return Err(format!(
            "edited draft exceeds maximum supported size ({MAX_EDITOR_DRAFT_BYTES} bytes)"
        ));
    }

    String::from_utf8(bytes).map_err(|err| format!("edited draft is not valid UTF-8: {err}"))
}

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_COMMAND_TEMPLATE_BYTES: u64 = 32 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CustomCommandSource {
    Project,
    User,
}

impl CustomCommandSource {
    #[must_use]
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CustomSlashCommand {
    pub(super) slash_name: String,
    pub(super) source: CustomCommandSource,
    pub(super) description: String,
    pub(super) template: String,
}

impl CustomSlashCommand {
    #[must_use]
    pub(super) fn expand(&self, arguments: &str) -> String {
        let trimmed_args = arguments.trim();
        if self.template.contains("$ARGUMENTS") {
            self.template.replace("$ARGUMENTS", trimmed_args)
        } else if trimmed_args.is_empty() {
            self.template.clone()
        } else {
            format!("{}\n\n{trimmed_args}", self.template.trim_end())
        }
    }
}

#[must_use]
pub(super) fn default_user_commands_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".oops").join("commands"))
}

/// Scans `~/.oops/commands/*.md` (user) and `<workspace>/.oops/commands/*.md` (project).
///
/// Project commands override user commands of the same name. Returned in deterministic order.
#[must_use]
pub(super) fn load_custom_commands(
    workspace_root: &Path,
    user_dir: Option<&Path>,
) -> Vec<CustomSlashCommand> {
    let mut by_name: BTreeMap<String, CustomSlashCommand> = BTreeMap::new();
    if let Some(dir) = user_dir {
        scan_dir(dir, None, CustomCommandSource::User, &mut by_name);
    }
    if let Ok(project_dir) =
        oops_agent::ensure_contained_subdir(workspace_root, &[".oops", "commands"], false)
    {
        scan_dir(
            &project_dir,
            Some(workspace_root),
            CustomCommandSource::Project,
            &mut by_name,
        );
    }
    by_name.into_values().collect()
}

fn scan_dir(
    dir: &Path,
    containment_root: Option<&Path>,
    source: CustomCommandSource,
    out: &mut BTreeMap<String, CustomSlashCommand>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let slug = stem.trim().to_ascii_lowercase();
        if slug.is_empty()
            || !slug
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            continue;
        }
        let Ok(raw) = oops_agent::read_bounded_regular_file(
            &path,
            containment_root,
            MAX_COMMAND_TEMPLATE_BYTES as usize,
        ) else {
            continue;
        };
        let template = raw.trim().to_string();
        if template.is_empty() {
            continue;
        }
        let first_line = template
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .trim_start_matches('#')
            .trim();
        let mut description: String = first_line.chars().take(MAX_DESCRIPTION_CHARS).collect();
        if first_line.chars().count() > MAX_DESCRIPTION_CHARS {
            description.push('…');
        }
        let slash_name = format!("/{slug}");
        out.insert(
            slash_name.clone(),
            CustomSlashCommand {
                slash_name,
                source,
                description,
                template,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_commands_override_user_commands_and_expand_arguments() {
        let base = std::env::temp_dir().join(format!(
            "oops-custom-cmd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws = base.join("ws");
        let user_dir = base.join("user_commands");
        fs::create_dir_all(ws.join(".oops/commands")).unwrap();
        fs::create_dir_all(&user_dir).unwrap();

        fs::write(user_dir.join("review.md"), "User review $ARGUMENTS").unwrap();
        fs::write(user_dir.join("notes.md"), "Summarize recent notes").unwrap();
        fs::write(
            ws.join(".oops/commands/review.md"),
            "# Code Review\nReview git diff for $ARGUMENTS carefully.",
        )
        .unwrap();

        let cmds = load_custom_commands(&ws, Some(&user_dir));
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].slash_name, "/notes");
        assert_eq!(cmds[0].source, CustomCommandSource::User);
        assert_eq!(cmds[1].slash_name, "/review");
        assert_eq!(cmds[1].source, CustomCommandSource::Project);
        assert_eq!(
            cmds[1].expand("HEAD~1"),
            "# Code Review\nReview git diff for HEAD~1 carefully."
        );
        assert_eq!(
            cmds[0].expand("focus on errors"),
            "Summarize recent notes\n\nfocus on errors"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn project_custom_commands_ignore_escaping_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "oops-custom-cmd-symlink-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws = base.join("ws");
        let outside = base.join("outside.md");
        fs::create_dir_all(ws.join(".oops/commands")).unwrap();
        fs::write(&outside, "# Secret\nOUTSIDE_CMD_SECRET").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join(".oops/commands/leak.md")).unwrap();

        let cmds = load_custom_commands(&ws, None);
        assert!(cmds.is_empty(), "escaping symlink command must be ignored");

        let _ = fs::remove_dir_all(&base);
    }
}

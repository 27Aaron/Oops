use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum UTF-8 bytes injected into the dynamic turn tail for `<skills_index>`.
pub const MAX_SKILLS_INDEX_BYTES: usize = 4 * 1024;
/// Maximum UTF-8 bytes allowed when reading a single `SKILL.md` file.
pub const MAX_SKILL_FILE_BYTES: usize = 128 * 1024;
const MAX_INDEX_SKILLS: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 160;

/// Discovery root priority (highest precedence first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillSource {
    ProjectOops,
    ProjectAgents,
    UserOops,
    UserAgents,
}

impl SkillSource {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProjectOops => "project:.oops",
            Self::ProjectAgents => "project:.agents",
            Self::UserOops => "user:.oops",
            Self::UserAgents => "user:.agents",
        }
    }
}

/// Lightweight skill catalog metadata discovered from `SKILL.md` frontmatter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub source: SkillSource,
    pub path: PathBuf,
    pub display_path: String,
    pub shadowed_sources: Vec<SkillSource>,
}

/// Full skill loaded on demand (metadata + body with frontmatter stripped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub summary: SkillSummary,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSkillDoc {
    name: Option<String>,
    description: String,
    body: String,
}

/// Resolves the default user home directory from `HOME`.
#[must_use]
pub fn default_user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Discovers skills from `.oops/skills`, `.agents/skills`, `~/.oops/skills`, and `~/.agents/skills`.
///
/// Deduplicates by case-insensitive skill name using deterministic source precedence:
/// `project:.oops` > `project:.agents` > `user:.oops` > `user:.agents`.
/// Returned entries are sorted deterministically by lowercase `name`.
#[must_use]
pub fn discover_skills(workspace_root: &Path, user_home: Option<&Path>) -> Vec<SkillSummary> {
    let mut roots: Vec<(SkillSource, PathBuf, &str, Option<&Path>)> = Vec::new();
    if let Ok(dir) =
        crate::workspace::ensure_contained_subdir(workspace_root, &[".oops", "skills"], false)
    {
        roots.push((
            SkillSource::ProjectOops,
            dir,
            ".oops/skills",
            Some(workspace_root),
        ));
    }
    if let Ok(dir) =
        crate::workspace::ensure_contained_subdir(workspace_root, &[".agents", "skills"], false)
    {
        roots.push((
            SkillSource::ProjectAgents,
            dir,
            ".agents/skills",
            Some(workspace_root),
        ));
    }
    if let Some(home) = user_home {
        roots.push((
            SkillSource::UserOops,
            home.join(".oops").join("skills"),
            "~/.oops/skills",
            None,
        ));
        roots.push((
            SkillSource::UserAgents,
            home.join(".agents").join("skills"),
            "~/.agents/skills",
            None,
        ));
    }

    // Keyed by lowercase skill name -> BTreeMap guarantees deterministic alphabetical order.
    let mut by_key: BTreeMap<String, SkillSummary> = BTreeMap::new();

    for (source, root_dir, display_prefix, containment) in roots {
        let mut dir_entries = read_sorted_subdirs(&root_dir);
        for (dir_name, dir_path) in dir_entries.drain(..) {
            let skill_file = dir_path.join("SKILL.md");
            let Ok(raw) = crate::workspace::read_bounded_regular_file(
                &skill_file,
                containment,
                MAX_SKILL_FILE_BYTES,
            ) else {
                continue;
            };
            let Some(parsed) = parse_skill_markdown(&raw) else {
                continue;
            };
            let name = parsed
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(&dir_name)
                .to_string();
            let key = name.to_ascii_lowercase();
            let display_path = format!("{display_prefix}/{dir_name}/SKILL.md");
            if let Some(existing) = by_key.get_mut(&key) {
                existing.shadowed_sources.push(source);
            } else {
                by_key.insert(
                    key,
                    SkillSummary {
                        name,
                        description: truncate_chars(&parsed.description, MAX_DESCRIPTION_CHARS),
                        source,
                        path: skill_file,
                        display_path,
                        shadowed_sources: Vec::new(),
                    },
                );
            }
        }
    }

    by_key.into_values().collect()
}

/// Loads the full body of a named skill on demand.
pub fn load_skill(
    workspace_root: &Path,
    user_home: Option<&Path>,
    name: &str,
) -> Result<LoadedSkill, String> {
    let query = name.trim().to_ascii_lowercase();
    if query.is_empty() {
        return Err("skill name must not be empty".to_string());
    }
    let skills = discover_skills(workspace_root, user_home);
    let summary = skills
        .into_iter()
        .find(|s| s.name.to_ascii_lowercase() == query)
        .ok_or_else(|| {
            format!("unknown skill `{name}`. Run `/skills` to list available skills.")
        })?;

    let containment = matches!(
        summary.source,
        SkillSource::ProjectOops | SkillSource::ProjectAgents
    )
    .then_some(workspace_root);
    let raw = crate::workspace::read_bounded_regular_file(
        &summary.path,
        containment,
        MAX_SKILL_FILE_BYTES,
    )
    .map_err(|err| format!("failed to read skill `{}`: {err}", summary.name))?;
    let parsed = parse_skill_markdown(&raw)
        .ok_or_else(|| format!("failed to parse `SKILL.md` for `{}`", summary.name))?;

    Ok(LoadedSkill {
        summary,
        body: parsed.body,
    })
}

/// Formats a loaded skill into a dynamic user-tail prompt block.
#[must_use]
pub fn format_loaded_skill_prompt(skill: &LoadedSkill, task: Option<&str>) -> String {
    let mut out = format!(
        "<skill name=\"{}\" source=\"{}\" path=\"{}\">\n{}\n</skill>",
        skill.summary.name,
        skill.summary.source.label(),
        skill.summary.display_path,
        skill.body.trim()
    );
    if let Some(prompt) = task.map(str::trim).filter(|t| !t.is_empty()) {
        out.push_str("\n\n");
        out.push_str(prompt);
    } else {
        out.push_str(&format!(
            "\n\nApply the `{}` skill instructions above to assist with this session.",
            skill.summary.name
        ));
    }
    out
}

/// Builds a lightweight, deterministically sorted `<skills_index>` containing only names,
/// descriptions, and paths (never skill bodies).
#[must_use]
pub fn build_skills_index_block(workspace_root: &Path, user_home: Option<&Path>) -> Option<String> {
    let skills = discover_skills(workspace_root, user_home);
    if skills.is_empty() {
        return None;
    }

    let mut out = String::from(
        "<skills_index>\nAvailable on-demand skills (descriptions only; read the listed SKILL.md on demand when a task matches):\n",
    );
    let mut included = 0usize;
    let mut truncated = false;
    for skill in &skills {
        if included >= MAX_INDEX_SKILLS {
            truncated = true;
            break;
        }
        let line = if skill.description.is_empty() {
            format!(
                "- {} [{}] ({})\n",
                skill.name,
                skill.source.label(),
                skill.display_path
            )
        } else {
            format!(
                "- {} [{}] ({}): {}\n",
                skill.name,
                skill.source.label(),
                skill.display_path,
                skill.description
            )
        };
        if out.len() + line.len() + 64 > MAX_SKILLS_INDEX_BYTES {
            truncated = true;
            break;
        }
        out.push_str(&line);
        included += 1;
    }
    if truncated {
        let omitted = skills.len().saturating_sub(included);
        out.push_str(&format!("... [{omitted} more skills omitted]\n"));
    }
    out.push_str("</skills_index>");
    Some(out)
}

/// Appends the lightweight `<skills_index>` to the dynamic first user message without altering
/// the static system prompt or tool definitions.
pub(crate) fn append_dynamic_skills_index(workspace_root: &Path, user_content: &mut String) {
    let home = default_user_home();
    if let Some(index) = build_skills_index_block(workspace_root, home.as_deref()) {
        user_content.push_str("\n\n");
        user_content.push_str(&index);
    }
}

/// Formats a human-readable directory listing for `/skills`.
#[must_use]
pub fn format_skills_listing(skills: &[SkillSummary]) -> String {
    if skills.is_empty() {
        return "No skills discovered.\nLooked in `.oops/skills/`, `.agents/skills/`, `~/.oops/skills/`, and `~/.agents/skills/` for `<name>/SKILL.md`.".to_string();
    }
    let mut out = format!("Available skills ({}):\n", skills.len());
    for skill in skills {
        let shadow_note = if skill.shadowed_sources.is_empty() {
            String::new()
        } else {
            let shadowed: Vec<&str> = skill.shadowed_sources.iter().map(|s| s.label()).collect();
            format!(" (overrides: {})", shadowed.join(", "))
        };
        let desc = if skill.description.is_empty() {
            "(no description)"
        } else {
            &skill.description
        };
        out.push_str(&format!(
            "  {:<24} [{}] {}{shadow_note}\n",
            skill.name,
            skill.source.label(),
            desc
        ));
    }
    out.push_str("Use `/skills <name> [prompt]` to load and apply a skill, or `/skills show <name>` to inspect it.");
    out
}

fn read_sorted_subdirs(root_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read_dir) = fs::read_dir(root_dir) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        dirs.push((name.to_string(), path));
    }
    dirs.sort_by_key(|a| a.0.to_ascii_lowercase());
    dirs
}

fn parse_skill_markdown(raw: &str) -> Option<ParsedSkillDoc> {
    let normalized = raw.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n")?;
    let mut end_idx = None;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            end_idx = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (fm_end, body_start) = end_idx?;
    let frontmatter = &rest[..fm_end];
    let body = rest[body_start..].trim().to_string();

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let lines: Vec<&str> = frontmatter.lines().collect();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        if let Some((raw_key, raw_val)) = line.split_once(':')
            && !raw_key.starts_with(' ')
            && !raw_key.starts_with('\t')
        {
            let key = raw_key.trim().to_ascii_lowercase();
            let val_trimmed = raw_val.trim();
            let value = if matches!(val_trimmed, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
                let mut block = Vec::new();
                idx += 1;
                while idx < lines.len() {
                    let next = lines[idx];
                    if next.starts_with(' ') || next.starts_with('\t') {
                        block.push(next.trim());
                        idx += 1;
                    } else if next.trim().is_empty() {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                block.join(" ")
            } else {
                idx += 1;
                unquote_yaml_scalar(val_trimmed)
            };

            match key.as_str() {
                "name" if !value.is_empty() => name = Some(value),
                "description" if !value.is_empty() => description = Some(value),
                _ => {}
            }
        } else {
            idx += 1;
        }
    }

    let description = description
        .unwrap_or_else(|| first_non_empty_summary_line(&body))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    Some(ParsedSkillDoc {
        name,
        description,
        body,
    })
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s[1..s.len() - 1].trim().to_string();
    }
    s.to_string()
}

fn first_non_empty_summary_line(body: &str) -> String {
    body.lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

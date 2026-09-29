use oops_proto::{
    BackgroundTaskAction, Command, McpAction, PermissionMode, PermissionRuleBucket, ProviderKind,
    ReasoningEffort,
};

use crate::tui::markdown::{ExtractedCodeBlock, extract_code_blocks};
use crate::tui::status::{format_cost_summary, format_permissions_summary, format_status_summary};

use super::{AppEffect, AppState, TranscriptItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum SlashArgMode {
    None,
    Optional,
    Required,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) struct SlashCommandSpec {
    pub(in crate::tui) name: &'static str,
    pub(in crate::tui) aliases: &'static [&'static str],
    pub(in crate::tui) arg_hint: Option<&'static str>,
    pub(in crate::tui) description: &'static str,
    pub(in crate::tui) arg_mode: SlashArgMode,
}

pub(in crate::tui) const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/help",
        aliases: &[],
        arg_hint: None,
        description: "Show slash commands and keyboard shortcuts",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/model",
        aliases: &[],
        arg_hint: Some("<name|provider:model> [effort]"),
        description: "Switch model, named profile, or provider:model in place",
        arg_mode: SlashArgMode::Required,
    },
    SlashCommandSpec {
        name: "/provider",
        aliases: &[],
        arg_hint: Some("<kind> [model]"),
        description: "Switch provider (openai_chat | openai_responses | anthropic)",
        arg_mode: SlashArgMode::Required,
    },
    SlashCommandSpec {
        name: "/effort",
        aliases: &[],
        arg_hint: Some("<off|low|medium|high>"),
        description: "Switch reasoning effort in place",
        arg_mode: SlashArgMode::Required,
    },
    SlashCommandSpec {
        name: "/plan",
        aliases: &[],
        arg_hint: Some("[task]"),
        description: "Enter read-only Plan Mode and optionally plan a task",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/mode",
        aliases: &[],
        arg_hint: Some("[plan|default|accept-edits|bypass]"),
        description: "Show or switch active permission mode",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/permissions",
        aliases: &[],
        arg_hint: Some("[allow|ask|deny <rule>]"),
        description: "View active permission rules or persist a project rule",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/rewind",
        aliases: &[],
        arg_hint: None,
        description: "Rewind conversation and/or files to a prior checkpoint",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/tasks",
        aliases: &[],
        arg_hint: Some("[status|output|kill <id>]"),
        description: "List, inspect, or kill background bash tasks",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/memory",
        aliases: &[],
        arg_hint: Some("[add <name> <text>|show <name>|delete <name>|clear]"),
        description: "Inspect, save, or clear persistent project/user memories",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/skills",
        aliases: &[],
        arg_hint: Some("[show <name>|<name> [prompt]]"),
        description: "List or load on-demand SKILL.md instructions",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/mcp",
        aliases: &[],
        arg_hint: Some("[status|reload]"),
        description: "Inspect connected MCP servers/tools or reload connections",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/sessions",
        aliases: &["/resume"],
        arg_hint: None,
        description: "Pick and switch to a saved workspace session",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/status",
        aliases: &[],
        arg_hint: None,
        description: "Show active runtime settings and cumulative token/cache usage",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/cost",
        aliases: &[],
        arg_hint: None,
        description: "Show per-model token usage and estimated USD cost",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/copy",
        aliases: &[],
        arg_hint: None,
        description: "Copy latest assistant reply or code block to clipboard (OSC 52)",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/paste-image",
        aliases: &[],
        arg_hint: None,
        description: "Attach an image from the system clipboard to the prompt",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/compact",
        aliases: &[],
        arg_hint: Some("[focus]"),
        description: "Compact older turns into a summary",
        arg_mode: SlashArgMode::Optional,
    },
    SlashCommandSpec {
        name: "/clear",
        aliases: &[],
        arg_hint: None,
        description: "Start a fresh session (preserves prior session)",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/exit",
        aliases: &["/quit"],
        arg_hint: None,
        description: "Exit the interactive TUI cleanly",
        arg_mode: SlashArgMode::None,
    },
];

pub(in crate::tui) const SHORTCUT_HELP_ROWS: &[(&str, &str)] = &[
    ("Enter", "Send prompt or accept completion"),
    (
        "Shift+Enter / Alt+Enter / Ctrl+J / \\+Enter",
        "Insert newline in composer",
    ),
    ("↑ / ↓", "Move lines or recall prompt history"),
    ("Ctrl+A / Ctrl+E / Home / End", "Move to line start / end"),
    ("Ctrl+Home / Ctrl+End", "Move to document start / end"),
    (
        "Alt+←/→ / Alt+B/F / Ctrl+←/→",
        "Move by word (code/path aware)",
    ),
    (
        "Ctrl+W / Alt+Backspace / Alt+D",
        "Delete word back / forward",
    ),
    ("Ctrl+U / Ctrl+K", "Delete to line start / end"),
    ("Ctrl+S", "Stash or restore composer draft"),
    ("Ctrl+G", "Edit current draft in external $VISUAL / $EDITOR"),
    ("Esc", "Cancel active turn or pop queued prompt to edit"),
    (
        "/cmd & @path",
        "Slash command and workspace path completion",
    ),
    (
        "!command",
        "Enter local shell mode on empty input (Tab for shell history)",
    ),
    (
        "Tab / Shift+Tab / Ctrl+P / Ctrl+N",
        "Navigate & accept completion",
    ),
    ("?", "Open or close this help overlay (on empty input)"),
    (
        "Alt+↑/↓ / Alt+Home/End / PgUp/PgDn",
        "Scroll conversation transcript",
    ),
    (
        "Shift+Tab",
        "Cycle permission mode (default / accept-edits / plan)",
    ),
    ("Ctrl+T", "Toggle tool, thinking, and compaction blocks"),
    ("Ctrl+L", "Force full terminal redraw"),
    (
        "Ctrl+C / Ctrl+D",
        "Cancel turn, clear draft, or quit when idle",
    ),
];

/// Strongly typed `/memory` subcommand parsed from user input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum MemoryAction {
    List,
    Add { name: String, content: String },
    Show { name: String },
    Delete { name: String },
    Clear,
}

/// Strongly typed `/skills` subcommand parsed from user input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum SkillsAction {
    List,
    Show { name: String },
    Run { name: String, task: Option<String> },
}

#[must_use]
pub(in crate::tui) fn find_command_spec(cmd: &str) -> Option<&'static SlashCommandSpec> {
    let lower = cmd.to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .find(|spec| spec.name == lower || spec.aliases.iter().any(|&alias| alias == lower))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum SlashAction {
    Help,
    Status,
    Cost,
    Copy,
    PasteImage,
    Clear,
    Rewind,
    Tasks(BackgroundTaskAction),
    Memory(MemoryAction),
    Skills(SkillsAction),
    Mcp(McpAction),
    Sessions,
    SwitchModel {
        target: String,
        effort: Option<Option<ReasoningEffort>>,
    },
    SwitchProvider {
        provider: ProviderKind,
        model: Option<String>,
    },
    SwitchEffort(Option<ReasoningEffort>),
    Plan(Option<String>),
    SwitchMode(Option<PermissionMode>),
    Permissions(Option<(PermissionRuleBucket, String)>),
    Compact(Option<String>),
    Exit,
    Invalid(String),
}

#[must_use]
pub(in crate::tui) fn parse_slash_command(input: &str) -> Option<SlashAction> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next()?.to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();

    Some(match cmd.as_str() {
        "/help" => SlashAction::Help,
        "/status" => SlashAction::Status,
        "/cost" => SlashAction::Cost,
        "/copy" => SlashAction::Copy,
        "/paste-image" => SlashAction::PasteImage,
        "/clear" => SlashAction::Clear,
        "/exit" | "/quit" => SlashAction::Exit,
        "/rewind" => SlashAction::Rewind,
        "/tasks" => match rest.as_slice() {
            [] => SlashAction::Tasks(BackgroundTaskAction::List),
            [action, id] => match action.to_ascii_lowercase().as_str() {
                "status" => SlashAction::Tasks(BackgroundTaskAction::Status {
                    task_id: (*id).to_string(),
                }),
                "output" => SlashAction::Tasks(BackgroundTaskAction::Output {
                    task_id: (*id).to_string(),
                }),
                "kill" => SlashAction::Tasks(BackgroundTaskAction::Kill {
                    task_id: (*id).to_string(),
                }),
                _ => SlashAction::Invalid("Usage: /tasks [status|output|kill <task_id>]".to_string()),
            },
            _ => SlashAction::Invalid("Usage: /tasks [status|output|kill <task_id>]".to_string()),
        },
        "/memory" => parse_memory_action(trimmed["/memory".len()..].trim()),
        "/skills" => parse_skills_action(trimmed["/skills".len()..].trim()),
        "/mcp" => {
            let sub = trimmed["/mcp".len()..].trim().to_ascii_lowercase();
            match sub.as_str() {
                "" | "status" | "list" => SlashAction::Mcp(McpAction::Status),
                "reload" | "reconnect" => SlashAction::Mcp(McpAction::Reload),
                _ => SlashAction::Invalid("Usage: /mcp [status|reload]".to_string()),
            }
        }
        "/sessions" | "/resume" => SlashAction::Sessions,
        "/plan" => {
            let task = trimmed["/plan".len()..].trim();
            SlashAction::Plan((!task.is_empty()).then(|| task.to_string()))
        }
        "/mode" => match rest.as_slice() {
            [] => SlashAction::SwitchMode(None),
            [raw_mode] => match PermissionMode::parse(raw_mode) {
                Ok(mode) => SlashAction::SwitchMode(Some(mode)),
                Err(_) => SlashAction::Invalid(
                    "Unknown permission mode. Expected `plan`, `default`, `accept-edits`, or `bypass`."
                        .to_string(),
                ),
            },
            _ => SlashAction::Invalid(
                "Usage: /mode [plan|default|accept-edits|bypass]".to_string(),
            ),
        },
        "/permissions" => {
            let tail = trimmed["/permissions".len()..].trim();
            if tail.is_empty() {
                SlashAction::Permissions(None)
            } else if let Some((bucket, rule)) = tail.split_once(char::is_whitespace) {
                let rule_trimmed = rule.trim();
                match PermissionRuleBucket::parse(bucket) {
                    Ok(parsed_bucket) if !rule_trimmed.is_empty() => {
                        SlashAction::Permissions(Some((parsed_bucket, rule_trimmed.to_string())))
                    }
                    _ => SlashAction::Invalid(
                        "Usage: /permissions [allow|ask|deny <rule>]".to_string(),
                    ),
                }
            } else {
                SlashAction::Invalid("Usage: /permissions [allow|ask|deny <rule>]".to_string())
            }
        }
        "/compact" => {
            let focus = trimmed["/compact".len()..].trim();
            SlashAction::Compact((!focus.is_empty()).then(|| focus.to_string()))
        }
        "/model" => match rest.as_slice() {
            [target] if !target.trim().is_empty() => SlashAction::SwitchModel {
                target: (*target).to_string(),
                effort: None,
            },
            [target, raw_effort] if !target.trim().is_empty() => {
                match parse_effort_arg(raw_effort) {
                    Ok(effort) => SlashAction::SwitchModel {
                        target: (*target).to_string(),
                        effort: Some(effort),
                    },
                    Err(_) => SlashAction::Invalid(
                        "Usage: /model <model|profile|provider:model> [off|low|medium|high]"
                            .to_string(),
                    ),
                }
            }
            _ => SlashAction::Invalid(
                "Usage: /model <model|profile|provider:model> [off|low|medium|high]".to_string(),
            ),
        },
        "/provider" => match rest.as_slice() {
            [raw_provider] => match ProviderKind::parse(raw_provider) {
                Ok(provider) => SlashAction::SwitchProvider {
                    provider,
                    model: None,
                },
                Err(_) => SlashAction::Invalid(
                    "Unknown provider. Expected `openai_chat`, `openai_responses`, or `anthropic`."
                        .to_string(),
                ),
            },
            [raw_provider, model] if !model.trim().is_empty() => {
                match ProviderKind::parse(raw_provider) {
                    Ok(provider) => SlashAction::SwitchProvider {
                        provider,
                        model: Some((*model).to_string()),
                    },
                    Err(_) => SlashAction::Invalid(
                        "Unknown provider. Expected `openai_chat`, `openai_responses`, or `anthropic`."
                            .to_string(),
                    ),
                }
            }
            _ => SlashAction::Invalid(
                "Usage: /provider <openai_chat|openai_responses|anthropic> [model]".to_string(),
            ),
        },
        "/effort" => match rest.as_slice() {
            [raw] => match parse_effort_arg(raw) {
                Ok(effort) => SlashAction::SwitchEffort(effort),
                Err(_) => SlashAction::Invalid(
                    "Unknown reasoning effort. Expected `off`, `low`, `medium`, or `high`."
                        .to_string(),
                ),
            },
            _ => SlashAction::Invalid("Usage: /effort <off|low|medium|high>".to_string()),
        },
        other => {
            if let Some(suggestion) = suggest_closest_command(other) {
                SlashAction::Invalid(format!(
                    "Unknown command `{other}`. Did you mean `{suggestion}`? Run `/help` to list available commands."
                ))
            } else {
                SlashAction::Invalid(format!(
                    "Unknown command `{other}`. Run `/help` to list available commands."
                ))
            }
        }
    })
}

fn parse_memory_action(args: &str) -> SlashAction {
    if args.is_empty() || args.eq_ignore_ascii_case("list") {
        return SlashAction::Memory(MemoryAction::List);
    }

    let mut parts = args.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    match sub.as_str() {
        "add" | "save" => {
            let mut add_parts = rest.splitn(2, char::is_whitespace);
            let name = add_parts.next().unwrap_or("").trim();
            let content = add_parts.next().unwrap_or("").trim();
            if name.is_empty() || content.is_empty() {
                return SlashAction::Invalid("Usage: /memory add <name> <content>".to_string());
            }
            SlashAction::Memory(MemoryAction::Add {
                name: name.to_string(),
                content: content.to_string(),
            })
        }
        "show" | "read" => {
            if rest.is_empty() {
                return SlashAction::Invalid("Usage: /memory show <name>".to_string());
            }
            SlashAction::Memory(MemoryAction::Show {
                name: rest.to_string(),
            })
        }
        "delete" | "rm" => {
            if rest.is_empty() {
                return SlashAction::Invalid("Usage: /memory delete <name>".to_string());
            }
            SlashAction::Memory(MemoryAction::Delete {
                name: rest.to_string(),
            })
        }
        "clear" => SlashAction::Memory(MemoryAction::Clear),
        _ => SlashAction::Invalid(
            "Usage: /memory [list | add <name> <content> | show <name> | delete <name> | clear]"
                .to_string(),
        ),
    }
}

fn parse_skills_action(args: &str) -> SlashAction {
    if args.is_empty() || args.eq_ignore_ascii_case("list") {
        return SlashAction::Skills(SkillsAction::List);
    }

    let mut parts = args.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();

    if first.eq_ignore_ascii_case("show") || first.eq_ignore_ascii_case("read") {
        if rest.is_empty() {
            return SlashAction::Invalid("Usage: /skills show <name>".to_string());
        }
        return SlashAction::Skills(SkillsAction::Show {
            name: rest.to_string(),
        });
    }

    SlashAction::Skills(SkillsAction::Run {
        name: first.to_string(),
        task: (!rest.is_empty()).then(|| rest.to_string()),
    })
}

fn suggest_closest_command(input: &str) -> Option<&'static str> {
    let query = input.trim().to_ascii_lowercase();
    let query_bare = query.strip_prefix('/').unwrap_or(&query);
    if query_bare.is_empty() {
        return None;
    }

    let mut best: Option<(&'static str, usize)> = None;
    for spec in SLASH_COMMANDS {
        for &candidate in std::iter::once(&spec.name).chain(spec.aliases.iter()) {
            let cand_bare = candidate.strip_prefix('/').unwrap_or(candidate);
            let dist = levenshtein(query_bare, cand_bare);
            let max_dist = if cand_bare.len() <= 4 { 2 } else { 3 };
            if dist <= max_dist && best.is_none_or(|(_, best_d)| dist < best_d) {
                best = Some((candidate, dist));
            }
        }
    }
    best.map(|(name, _)| name)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

fn parse_effort_arg(raw: &str) -> Result<Option<ReasoningEffort>, ()> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Ok(None),
        other => ReasoningEffort::parse(other).map(Some).map_err(|_| ()),
    }
}

#[must_use]
pub(in crate::tui) fn help_text() -> String {
    let mut out = String::from("Slash commands:\n");
    for spec in SLASH_COMMANDS {
        let mut left = spec.name.to_string();
        if let Some(hint) = spec.arg_hint {
            left.push(' ');
            left.push_str(hint);
        }
        let alias_note = if spec.aliases.is_empty() {
            String::new()
        } else {
            format!(" (alias: {})", spec.aliases.join(", "))
        };
        out.push_str(&format!("  {left:<36} {}{alias_note}\n", spec.description));
    }
    out.push_str("Shortcuts:\n");
    for (keys, desc) in SHORTCUT_HELP_ROWS {
        out.push_str(&format!("  {keys:<42} {desc}\n"));
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

impl AppState {
    pub(super) fn try_expand_custom_command(&self, input: &str) -> Option<String> {
        let trimmed = input.trim();
        if !trimmed.starts_with('/') {
            return None;
        }
        let cmd_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let cmd_lower = trimmed[..cmd_end].to_ascii_lowercase();
        if find_command_spec(&cmd_lower).is_some() {
            return None;
        }
        let custom = self
            .runtime
            .custom_commands
            .iter()
            .find(|c| c.slash_name == cmd_lower)?;
        let args = trimmed[cmd_end..].trim();
        Some(custom.expand(args))
    }

    pub(super) fn handle_slash_action(&mut self, action: SlashAction) -> Vec<AppEffect> {
        match action {
            SlashAction::Help => {
                let mut text = help_text();
                let custom_rows: Vec<&crate::tui::custom_commands::CustomSlashCommand> = self
                    .runtime
                    .custom_commands
                    .iter()
                    .filter(|c| find_command_spec(&c.slash_name).is_none())
                    .collect();
                if !custom_rows.is_empty() {
                    text.push_str("\nCustom commands:\n");
                    for c in custom_rows {
                        text.push_str(&format!(
                            "  {:<28} [{}] {}\n",
                            c.slash_name,
                            c.source.label(),
                            c.description
                        ));
                    }
                    if text.ends_with('\n') {
                        text.pop();
                    }
                }
                self.push_notice(text);
                Vec::new()
            }
            SlashAction::Status => {
                self.push_notice(format_status_summary(self));
                Vec::new()
            }
            SlashAction::Cost => {
                self.push_notice(format_cost_summary(self));
                Vec::new()
            }
            SlashAction::Copy => self.handle_copy_slash(),
            SlashAction::PasteImage => vec![AppEffect::PasteClipboardImage],
            SlashAction::Clear => vec![AppEffect::ClearSession],
            SlashAction::Rewind => vec![AppEffect::OpenRewindPicker],
            SlashAction::Tasks(action) => {
                vec![AppEffect::SendCommand(Command::BackgroundTaskAction {
                    action,
                })]
            }
            SlashAction::Memory(action) => vec![AppEffect::MemoryCommand(action)],
            SlashAction::Skills(action) => vec![AppEffect::SkillsCommand(action)],
            SlashAction::Mcp(action) => vec![AppEffect::SendCommand(Command::McpAction { action })],
            SlashAction::Sessions => vec![AppEffect::OpenSessionsPicker],
            SlashAction::SwitchModel { target, effort } => {
                self.resolve_switch_model_effects(&target, effort)
            }
            SlashAction::SwitchProvider { provider, model } => {
                vec![AppEffect::SendCommand(Command::SwitchProvider {
                    provider,
                    model,
                })]
            }
            SlashAction::SwitchEffort(effort) => {
                vec![AppEffect::SendCommand(Command::SwitchReasoningEffort {
                    effort,
                })]
            }
            SlashAction::Plan(task) => {
                let mut effects = vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
                    mode: PermissionMode::Plan,
                })];
                if let Some(prompt) = task {
                    effects.extend(self.dispatch_prompt(prompt));
                }
                effects
            }
            SlashAction::SwitchMode(Some(mode)) => {
                vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
                    mode,
                })]
            }
            SlashAction::SwitchMode(None) => {
                self.push_notice(format!(
                    "Current permission mode: {} (options: plan | default | accept-edits | bypass)",
                    self.runtime.permission_mode.as_str()
                ));
                Vec::new()
            }
            SlashAction::Permissions(None) => {
                self.push_notice(format_permissions_summary(self));
                Vec::new()
            }
            SlashAction::Permissions(Some((bucket, rule))) => {
                vec![AppEffect::SendCommand(Command::AddPermissionRule {
                    bucket,
                    rule,
                })]
            }
            SlashAction::Compact(focus) => {
                self.turn.busy = true;
                self.view.follow_tail = true;
                vec![AppEffect::SendCommand(Command::Compact { focus })]
            }
            SlashAction::Exit => vec![AppEffect::Quit],
            SlashAction::Invalid(msg) => {
                self.push_error(msg);
                Vec::new()
            }
        }
    }

    fn handle_copy_slash(&mut self) -> Vec<AppEffect> {
        let Some(latest_reply) = self
            .view
            .transcript
            .iter()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::Assistant(text) if !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            })
        else {
            self.push_notice(
                "Nothing to copy yet (no assistant reply in this session).".to_string(),
            );
            return Vec::new();
        };

        let blocks = extract_code_blocks(&latest_reply);
        if blocks.is_empty() {
            return vec![AppEffect::CopyToClipboard {
                label: "latest assistant reply".to_string(),
                content: latest_reply,
            }];
        }

        let mut entries = Vec::with_capacity(blocks.len() + 1);
        let line_count = latest_reply.lines().count();
        entries.push(ExtractedCodeBlock {
            label: format!("Full assistant reply ({line_count} lines)"),
            content: latest_reply,
        });
        entries.extend(blocks);
        self.modals.open_copy(entries);
        Vec::new()
    }

    fn resolve_switch_model_effects(
        &mut self,
        target: &str,
        explicit_effort: Option<Option<ReasoningEffort>>,
    ) -> Vec<AppEffect> {
        let mut effects = Vec::new();
        let mut profile_effort: Option<Option<ReasoningEffort>> = None;

        if let Some(profile) = self.runtime.model_profiles.get(target).cloned() {
            if let Some(provider) = profile.provider {
                effects.push(AppEffect::SendCommand(Command::SwitchProvider {
                    provider,
                    model: Some(profile.model),
                }));
            } else {
                effects.push(AppEffect::SendCommand(Command::SwitchModel {
                    model: profile.model,
                }));
            }
            if profile.reasoning_effort.is_some() {
                profile_effort = Some(profile.reasoning_effort);
            }
        } else if let Some((raw_provider, raw_model)) = target.split_once(':')
            && let Ok(provider) = ProviderKind::parse(raw_provider)
        {
            let model = raw_model.trim();
            if model.is_empty() {
                self.push_error(
                    "Usage: /model <model|profile|provider:model> [off|low|medium|high]"
                        .to_string(),
                );
                return Vec::new();
            }
            effects.push(AppEffect::SendCommand(Command::SwitchProvider {
                provider,
                model: Some(model.to_string()),
            }));
        } else {
            effects.push(AppEffect::SendCommand(Command::SwitchModel {
                model: target.to_string(),
            }));
        }

        if let Some(effort) = explicit_effort.or(profile_effort) {
            effects.push(AppEffect::SendCommand(Command::SwitchReasoningEffort {
                effort,
            }));
        }

        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_parser_covers_invalid_commands_aliases_and_case_insensitivity() {
        assert_eq!(parse_slash_command("plain prompt"), None);
        assert_eq!(parse_slash_command("/HELP"), Some(SlashAction::Help));
        assert_eq!(parse_slash_command("/resume"), Some(SlashAction::Sessions));
        assert_eq!(
            parse_slash_command("/compact"),
            Some(SlashAction::Compact(None))
        );
        assert_eq!(
            parse_slash_command("/COMPACT   keep API paths  "),
            Some(SlashAction::Compact(Some("keep API paths".to_string())))
        );
        assert_eq!(
            parse_slash_command("/provider openai_responses"),
            Some(SlashAction::SwitchProvider {
                provider: ProviderKind::OpenaiResponses,
                model: None,
            })
        );
        assert!(matches!(
            parse_slash_command("/model"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /model")
        ));
        assert!(matches!(
            parse_slash_command("/model a b"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /model")
        ));
        assert!(matches!(
            parse_slash_command("/provider unknown_backend"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Unknown provider")
        ));
        assert!(matches!(
            parse_slash_command("/provider unknown_backend gpt-5"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Unknown provider")
        ));
        assert!(matches!(
            parse_slash_command("/provider"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /provider")
        ));
        assert!(matches!(
            parse_slash_command("/provider anthropic m1 extra"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /provider")
        ));
        assert_eq!(
            parse_slash_command("/effort high"),
            Some(SlashAction::SwitchEffort(Some(ReasoningEffort::High)))
        );
        assert_eq!(
            parse_slash_command("/effort off"),
            Some(SlashAction::SwitchEffort(None))
        );
        assert!(matches!(
            parse_slash_command("/effort"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /effort")
        ));
        assert!(matches!(
            parse_slash_command("/effort turbo"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Unknown reasoning effort")
        ));
        assert_eq!(
            parse_slash_command("/memory"),
            Some(SlashAction::Memory(MemoryAction::List))
        );
        assert_eq!(
            parse_slash_command("/memory add prefs always run clippy"),
            Some(SlashAction::Memory(MemoryAction::Add {
                name: "prefs".to_string(),
                content: "always run clippy".to_string(),
            }))
        );
        assert_eq!(
            parse_slash_command("/memory show prefs"),
            Some(SlashAction::Memory(MemoryAction::Show {
                name: "prefs".to_string(),
            }))
        );
        assert_eq!(
            parse_slash_command("/memory delete prefs"),
            Some(SlashAction::Memory(MemoryAction::Delete {
                name: "prefs".to_string(),
            }))
        );
        assert_eq!(
            parse_slash_command("/memory clear"),
            Some(SlashAction::Memory(MemoryAction::Clear))
        );
        assert!(matches!(
            parse_slash_command("/memory add onlyname"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /memory add")
        ));
        assert_eq!(
            parse_slash_command("/skills"),
            Some(SlashAction::Skills(SkillsAction::List))
        );
        assert_eq!(
            parse_slash_command("/skills show release"),
            Some(SlashAction::Skills(SkillsAction::Show {
                name: "release".to_string(),
            }))
        );
        assert_eq!(
            parse_slash_command("/skills release cut 0.2.0"),
            Some(SlashAction::Skills(SkillsAction::Run {
                name: "release".to_string(),
                task: Some("cut 0.2.0".to_string()),
            }))
        );
        assert!(matches!(
            parse_slash_command("/skills show"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Usage: /skills show")
        ));
        assert!(matches!(
            parse_slash_command("/unknown"),
            Some(SlashAction::Invalid(msg)) if msg.contains("Unknown command `/unknown`")
        ));
    }
}

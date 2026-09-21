use oops_proto::{ProviderKind, ReasoningEffort};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlashArgMode {
    None,
    Optional,
    Required,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SlashCommandSpec {
    pub(super) name: &'static str,
    pub(super) aliases: &'static [&'static str],
    pub(super) arg_hint: Option<&'static str>,
    pub(super) description: &'static str,
    pub(super) arg_mode: SlashArgMode,
}

pub(super) const SLASH_COMMANDS: &[SlashCommandSpec] = &[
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
        arg_hint: Some("<name>"),
        description: "Switch active model in place",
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
        name: "/sessions",
        aliases: &["/resume"],
        arg_hint: None,
        description: "Pick and switch to a saved workspace session",
        arg_mode: SlashArgMode::None,
    },
    SlashCommandSpec {
        name: "/status",
        aliases: &["/cost"],
        arg_hint: None,
        description: "Show active runtime settings and cumulative token/cache usage",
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
];

pub(super) const SHORTCUT_HELP_ROWS: &[(&str, &str)] = &[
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
    ("Esc (empty input)", "Pop last queued prompt back to edit"),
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
    ("Ctrl+T", "Toggle tool, thinking, and compaction blocks"),
    ("Ctrl+L", "Force full terminal redraw"),
    (
        "Ctrl+C / Ctrl+D",
        "Cancel turn, clear draft, or quit when idle",
    ),
];

#[must_use]
pub(super) fn find_command_spec(cmd: &str) -> Option<&'static SlashCommandSpec> {
    let lower = cmd.to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .find(|spec| spec.name == lower || spec.aliases.iter().any(|&alias| alias == lower))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlashAction {
    Help,
    Status,
    Copy,
    Clear,
    Sessions,
    SwitchModel(String),
    SwitchProvider {
        provider: ProviderKind,
        model: Option<String>,
    },
    SwitchEffort(Option<ReasoningEffort>),
    Compact(Option<String>),
    Invalid(String),
}

#[must_use]
pub(super) fn parse_slash_command(input: &str) -> Option<SlashAction> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next()?.to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();

    Some(match cmd.as_str() {
        "/help" => SlashAction::Help,
        "/status" | "/cost" => SlashAction::Status,
        "/copy" => SlashAction::Copy,
        "/clear" => SlashAction::Clear,
        "/sessions" | "/resume" => SlashAction::Sessions,
        "/compact" => {
            let focus = trimmed["/compact".len()..].trim();
            SlashAction::Compact((!focus.is_empty()).then(|| focus.to_string()))
        }
        "/model" => match rest.as_slice() {
            [model] if !model.trim().is_empty() => SlashAction::SwitchModel((*model).to_string()),
            _ => SlashAction::Invalid("Usage: /model <model-name>".to_string()),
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
            [raw] => match raw.trim().to_ascii_lowercase().as_str() {
                "off" | "none" => SlashAction::SwitchEffort(None),
                other => match ReasoningEffort::parse(other) {
                    Ok(effort) => SlashAction::SwitchEffort(Some(effort)),
                    Err(_) => SlashAction::Invalid(
                        "Unknown reasoning effort. Expected `off`, `low`, `medium`, or `high`."
                            .to_string(),
                    ),
                },
            },
            _ => SlashAction::Invalid("Usage: /effort <off|low|medium|high>".to_string()),
        },
        other => SlashAction::Invalid(format!(
            "Unknown command `{other}`. Run `/help` to list available commands."
        )),
    })
}

#[must_use]
pub(super) fn help_text() -> String {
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

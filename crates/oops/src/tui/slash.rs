use oops_proto::{ProviderKind, ReasoningEffort};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlashAction {
    Help,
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
    concat!(
        "Slash commands:\n",
        "  /help                                  Show commands and shortcuts\n",
        "  /model <name>                          Switch active model in place\n",
        "  /provider <kind> [model]               Switch provider (openai_chat | openai_responses | anthropic)\n",
        "  /effort <off|low|medium|high>          Switch reasoning effort in place\n",
        "  /sessions                              Pick and switch to a saved workspace session\n",
        "  /compact [focus]                       Compact older turns into a summary\n",
        "  /clear                                 Start a fresh session (preserves prior session)\n",
        "Shortcuts:\n",
        "  Enter send | Shift+Enter / Alt+Enter / Ctrl+J / \\+Enter newline | ↑/↓ lines & history\n",
        "  Ctrl+A/E line bounds | Alt+←/→ word jump | Ctrl+W/Alt+D/Ctrl+U/K edit | @path complete\n",
        "  Alt+↑/↓, Alt+Home/End & PgUp/PgDn scroll | Ctrl+T toggle | Ctrl+L redraw | Ctrl+C/D cancel/quit"
    )
    .to_string()
}

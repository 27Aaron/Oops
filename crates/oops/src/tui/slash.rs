use oops_proto::ProviderKind;

/// Parsed TUI slash command entered in the prompt composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashAction {
    /// Display concise command and keybinding help in the transcript.
    Help,
    /// Start a brand-new session while preserving the previous session journal on disk.
    Clear,
    /// Open the interactive workspace session picker modal.
    Sessions,
    /// Hot-switch the active model identifier in place.
    SwitchModel(String),
    /// Hot-switch the active provider protocol (and optional model) in place.
    SwitchProvider {
        provider: ProviderKind,
        model: Option<String>,
    },
    /// Compact older conversation turns into a structured summary with optional focus hint.
    Compact(Option<String>),
    /// Malformed or unrecognized slash command with actionable usage text.
    Invalid(String),
}

/// Parses a submitted composer input if it starts with `/`; returns `None` for normal prompts.
#[must_use]
pub fn parse_slash_command(input: &str) -> Option<SlashAction> {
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
        other => SlashAction::Invalid(format!(
            "Unknown command `{other}`. Run `/help` to list available commands."
        )),
    })
}

/// Returns concise built-in help text for `/help`.
#[must_use]
pub fn help_text() -> String {
    concat!(
        "Slash commands:\n",
        "  /help                                  Show commands and shortcuts\n",
        "  /model <name>                          Switch active model in place\n",
        "  /provider <kind> [model]               Switch provider (openai_chat | openai_responses | anthropic)\n",
        "  /sessions                              Pick and switch to a saved workspace session\n",
        "  /compact [focus]                       Compact older turns into a summary\n",
        "  /clear                                 Start a fresh session (preserves prior session)\n",
        "Shortcuts:\n",
        "  Enter send | Shift+Enter / Ctrl+J newline | ↑/↓ multi-line & history | @path complete\n",
        "  Alt+↑/↓ & PgUp/PgDn scroll | Ctrl+T toggle tools/thinking/summaries | Ctrl+C cancel/quit"
    )
    .to_string()
}

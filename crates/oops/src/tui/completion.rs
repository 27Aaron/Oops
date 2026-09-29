use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{PermissionMode, ProviderKind, ReasoningEffort};

use crate::tui::app::slash::{SLASH_COMMANDS, SlashArgMode, SlashCommandSpec, find_command_spec};
use crate::tui::composer::Composer;

const MAX_COMPLETION_RESULTS: usize = 40;

/// Result of routing a key event through an open [`CompletionPopup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompletionKeyAction {
    /// Key is not handled by the popup; keep popup open and route to composer.
    Ignored,
    /// Selection moved inside the popup; keep popup open.
    KeepOpen,
    /// User explicitly dismissed the popup with `Esc`.
    Dismissed(CompletionKind, usize),
    /// User accepted an item and inserted its replacement into the composer.
    Accepted { reopen: bool, submit: bool },
    /// Popup closed without inserting; fall through so composer handles `Enter`.
    CloseAndFallThrough,
    /// Popup closed and consumed the key (e.g., `Tab` on empty result list).
    CloseConsumed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderProfileSummary {
    pub(super) provider: ProviderKind,
    pub(super) model: String,
    pub(super) has_api_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompletionKind {
    SlashCommand,
    SlashArg { command: &'static str },
    FileMention,
    ShellHistory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompletionItem {
    pub(super) insert_text: String,
    pub(super) label: String,
    pub(super) detail: Option<String>,
    pub(super) submit_on_enter: bool,
    pub(super) reopen_after_insert: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompletionPopup {
    pub(super) kind: CompletionKind,
    pub(super) replace_start: usize,
    pub(super) replace_end: usize,
    pub(super) query: String,
    pub(super) title: String,
    pub(super) empty_hint: &'static str,
    pub(super) items: Vec<CompletionItem>,
    pub(super) selected: usize,
    pub(super) navigated: bool,
}

impl CompletionPopup {
    #[must_use]
    pub(super) fn selected_item(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }

    pub(super) fn select_prev(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.navigated = true;
        if self.selected == 0 {
            self.selected = self.items.len() - 1;
        } else {
            self.selected -= 1;
        }
    }

    pub(super) fn select_next(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.navigated = true;
        self.selected = (self.selected + 1) % self.items.len();
    }

    /// Handles popup navigation, dismissal, and item acceptance/insertion.
    pub(super) fn handle_key(
        &mut self,
        key: KeyEvent,
        composer: &mut Composer,
    ) -> CompletionKeyAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        if ctrl && !alt && !super_key {
            return match key.code {
                KeyCode::Char('p' | 'P') => {
                    self.select_prev();
                    CompletionKeyAction::KeepOpen
                }
                KeyCode::Char('n' | 'N') => {
                    self.select_next();
                    CompletionKeyAction::KeepOpen
                }
                _ => CompletionKeyAction::Ignored,
            };
        }

        let is_enter = match key.code {
            KeyCode::Esc => {
                return CompletionKeyAction::Dismissed(self.kind.clone(), self.replace_start);
            }
            KeyCode::BackTab => {
                self.select_prev();
                return CompletionKeyAction::KeepOpen;
            }
            KeyCode::Up if !alt => {
                self.select_prev();
                return CompletionKeyAction::KeepOpen;
            }
            KeyCode::Down if !alt => {
                self.select_next();
                return CompletionKeyAction::KeepOpen;
            }
            KeyCode::Tab if shift => {
                self.select_prev();
                return CompletionKeyAction::KeepOpen;
            }
            KeyCode::Tab if !alt && !ctrl => false,
            KeyCode::Enter if !shift && !alt && !ctrl => true,
            _ => return CompletionKeyAction::Ignored,
        };

        let is_mention = matches!(self.kind, CompletionKind::FileMention);
        let is_shell_history = matches!(self.kind, CompletionKind::ShellHistory);
        if is_shell_history && is_enter && !composer.is_empty() && !self.navigated {
            return CompletionKeyAction::CloseAndFallThrough;
        }
        if let Some(selected) = self.selected_item().cloned() {
            let start = self.replace_start;
            let end = self.replace_end.min(composer.cursor_byte());
            let is_dir_mention = is_mention && selected.insert_text.ends_with('/');
            let replacement = if is_enter && is_dir_mention {
                format!("{} ", selected.insert_text)
            } else if is_enter && selected.submit_on_enter {
                selected.insert_text.trim_end().to_string()
            } else {
                selected.insert_text
            };
            composer.replace_range(start, end, &replacement);
            return CompletionKeyAction::Accepted {
                reopen: selected.reopen_after_insert && !(is_enter && is_dir_mention),
                submit: is_enter && selected.submit_on_enter,
            };
        }
        if is_enter {
            // Fall through on Enter so unmatched `/typo`, custom `/model`, or raw `@` submits normally.
            CompletionKeyAction::CloseAndFallThrough
        } else {
            CompletionKeyAction::CloseConsumed
        }
    }
}

pub(super) struct CompletionContext<'a> {
    pub(super) active_provider: ProviderKind,
    pub(super) active_model: &'a str,
    pub(super) active_effort: Option<ReasoningEffort>,
    pub(super) active_mode: PermissionMode,
    pub(super) provider_profiles: &'a [ProviderProfileSummary],
    pub(super) custom_commands: &'a [crate::tui::custom_commands::CustomSlashCommand],
    pub(super) recent_models: &'a [String],
    pub(super) workspace_files: &'a [String],
}

#[must_use]
pub(super) fn build_completion_popup(
    composer: &Composer,
    ctx: &CompletionContext<'_>,
) -> Option<CompletionPopup> {
    if composer.is_shell_mode() {
        return build_shell_history_completion(composer);
    }
    if let Some(slash_popup) = build_slash_completion(composer, ctx) {
        return Some(slash_popup);
    }
    build_mention_completion(composer, ctx.workspace_files)
}

fn build_shell_history_completion(composer: &Composer) -> Option<CompletionPopup> {
    let history = composer.shell_history();
    if history.is_empty() {
        return None;
    }
    let cursor = composer.cursor_byte();
    let prefix = &composer.text()[..cursor];
    if prefix.contains('\n') {
        return None;
    }

    let query = prefix.trim();
    let mut scored: Vec<(i32, usize, &str)> = Vec::new();
    if query.is_empty() {
        for (recency, cmd) in history.iter().rev().enumerate() {
            scored.push((10_000 - recency as i32, recency, cmd.as_str()));
        }
    } else {
        let query_lower = query.to_ascii_lowercase();
        let query_chars: Vec<char> = query_lower.chars().collect();
        for (recency, cmd) in history.iter().rev().enumerate() {
            let cmd_lower = cmd.to_ascii_lowercase();
            let base = if cmd_lower == query_lower {
                Some(12_000)
            } else if cmd_lower.starts_with(&query_lower) {
                Some(8_000 - cmd.len() as i32)
            } else if cmd_lower.contains(&query_lower) {
                Some(4_000 - cmd.len() as i32)
            } else {
                fuzzy_score(&cmd_lower, &query_chars)
            };
            if let Some(score) = base {
                scored.push((score - recency as i32, recency, cmd.as_str()));
            }
        }
    }

    if scored.is_empty() {
        return None;
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let items: Vec<CompletionItem> = scored
        .into_iter()
        .take(MAX_COMPLETION_RESULTS)
        .map(|(_, _, cmd)| CompletionItem {
            insert_text: cmd.to_string(),
            label: format!(
                "! {}",
                crate::terminal_text::sanitize_command_line(cmd, false)
            ),
            detail: Some("history".to_string()),
            submit_on_enter: false,
            reopen_after_insert: false,
        })
        .collect();

    let title = if query.is_empty() {
        " ! shell history (Tab: insert, Enter: run, Esc: close) ".to_string()
    } else {
        format!(" ! {query} (Tab: insert, Enter: run, Esc: close) ")
    };

    Some(CompletionPopup {
        kind: CompletionKind::ShellHistory,
        replace_start: 0,
        replace_end: cursor,
        query: query.to_string(),
        title,
        empty_hint: "  No matching shell history",
        items,
        selected: 0,
        navigated: false,
    })
}

fn build_slash_completion(
    composer: &Composer,
    ctx: &CompletionContext<'_>,
) -> Option<CompletionPopup> {
    let cursor = composer.cursor_byte();
    let prefix = &composer.text()[..cursor];
    if prefix.contains('\n') {
        return None;
    }

    let leading_ws = prefix.len() - prefix.trim_start().len();
    let trimmed = &prefix[leading_ws..];
    if !trimmed.starts_with('/') {
        return None;
    }

    if let Some(ws_rel) = trimmed.find(char::is_whitespace) {
        let cmd_token = &trimmed[..ws_rel];
        let spec = find_command_spec(cmd_token)?;
        let after_cmd_start = leading_ws + ws_rel;
        let after_cmd = &prefix[after_cmd_start..];
        return build_slash_arg_completion(spec, after_cmd_start, after_cmd, cursor, ctx);
    }

    let query = &trimmed[1..];
    let items = match_slash_commands(query, ctx.custom_commands);
    let title = if query.is_empty() {
        " / commands (Tab: complete, Enter: run, Esc: close) ".to_string()
    } else {
        format!(" /{query} (Tab: complete, Enter: run, Esc: close) ")
    };

    Some(CompletionPopup {
        kind: CompletionKind::SlashCommand,
        replace_start: leading_ws,
        replace_end: cursor,
        query: query.to_string(),
        title,
        empty_hint: "  No matching slash command (run /help)",
        items,
        selected: 0,
        navigated: false,
    })
}

fn match_slash_commands(
    query: &str,
    custom_commands: &[crate::tui::custom_commands::CustomSlashCommand],
) -> Vec<CompletionItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        let mut items: Vec<CompletionItem> = SLASH_COMMANDS
            .iter()
            .map(|spec| slash_spec_to_item(spec, false))
            .collect();
        for custom in custom_commands {
            if find_command_spec(&custom.slash_name).is_none() {
                items.push(custom_cmd_to_item(custom, false));
            }
        }
        return items;
    }

    let query_lower = trimmed.to_ascii_lowercase();
    let query_chars: Vec<char> = query_lower.chars().collect();
    let mut scored: Vec<(i32, usize, CompletionItem)> = Vec::new();

    for (idx, spec) in SLASH_COMMANDS.iter().enumerate() {
        let mut best: Option<i32> = None;
        let mut exact = false;
        let primary = spec.name.trim_start_matches('/');
        if primary == query_lower {
            best = Some(10_000);
            exact = true;
        } else if primary.starts_with(&query_lower) {
            best = Some(5_000 - primary.len() as i32);
        } else if let Some(score) = fuzzy_score(primary, &query_chars) {
            best = Some(score);
        }

        for alias in spec.aliases {
            let alias_name = alias.trim_start_matches('/');
            if alias_name == query_lower {
                best = Some(best.map_or(9_500, |b| b.max(9_500)));
                exact = true;
            } else if alias_name.starts_with(&query_lower) {
                let s = 4_500 - alias_name.len() as i32;
                best = Some(best.map_or(s, |b| b.max(s)));
            } else if let Some(score) = fuzzy_score(alias_name, &query_chars) {
                best = Some(best.map_or(score, |b| b.max(score)));
            }
        }

        if let Some(score) = best {
            scored.push((score, idx, slash_spec_to_item(spec, exact)));
        }
    }

    let base_idx = SLASH_COMMANDS.len();
    for (offset, custom) in custom_commands.iter().enumerate() {
        if find_command_spec(&custom.slash_name).is_some() {
            continue;
        }
        let primary = custom.slash_name.trim_start_matches('/');
        let (best, exact) = if primary == query_lower {
            (Some(9_800), true)
        } else if primary.starts_with(&query_lower) {
            (Some(4_800 - primary.len() as i32), false)
        } else {
            (fuzzy_score(primary, &query_chars), false)
        };
        if let Some(score) = best {
            scored.push((score, base_idx + offset, custom_cmd_to_item(custom, exact)));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

fn custom_cmd_to_item(
    custom: &crate::tui::custom_commands::CustomSlashCommand,
    exact: bool,
) -> CompletionItem {
    let has_args = custom.template.contains("$ARGUMENTS");
    let (insert_text, submit_on_enter) = if has_args && !exact {
        (format!("{} ", custom.slash_name), false)
    } else {
        (custom.slash_name.clone(), true)
    };
    CompletionItem {
        insert_text,
        label: if has_args {
            format!("{} [args]", custom.slash_name)
        } else {
            custom.slash_name.clone()
        },
        detail: Some(format!(
            "[{}] {}",
            custom.source.label(),
            custom.description
        )),
        submit_on_enter,
        reopen_after_insert: false,
    }
}

fn slash_spec_to_item(spec: &SlashCommandSpec, exact_query: bool) -> CompletionItem {
    let mut label = spec.name.to_string();
    if let Some(hint) = spec.arg_hint {
        label.push(' ');
        label.push_str(hint);
    }
    let detail = if spec.aliases.is_empty() {
        Some(spec.description.to_string())
    } else {
        Some(format!(
            "{} (alias: {})",
            spec.description,
            spec.aliases.join(", ")
        ))
    };

    let (insert_text, submit_on_enter, reopen_after_insert) = match spec.arg_mode {
        SlashArgMode::None => (spec.name.to_string(), true, false),
        SlashArgMode::Optional => {
            if exact_query {
                (spec.name.to_string(), true, false)
            } else {
                (format!("{} ", spec.name), false, false)
            }
        }
        SlashArgMode::Required => (format!("{} ", spec.name), false, true),
    };

    CompletionItem {
        insert_text,
        label,
        detail,
        submit_on_enter,
        reopen_after_insert,
    }
}

fn build_slash_arg_completion(
    spec: &'static SlashCommandSpec,
    after_cmd_start: usize,
    after_cmd: &str,
    cursor: usize,
    ctx: &CompletionContext<'_>,
) -> Option<CompletionPopup> {
    let leading_ws = after_cmd.len() - after_cmd.trim_start().len();
    let arg_region_start = after_cmd_start + leading_ws;
    let arg_region = &after_cmd[leading_ws..];

    match spec.name {
        "/provider" => build_provider_arg_completion(arg_region_start, arg_region, cursor, ctx),
        "/model" => {
            if arg_region.contains(char::is_whitespace) {
                return None;
            }
            let items = build_model_candidates(ctx.active_provider, arg_region, ctx);
            Some(CompletionPopup {
                kind: CompletionKind::SlashArg { command: "/model" },
                replace_start: arg_region_start,
                replace_end: cursor,
                query: arg_region.to_string(),
                title: " /model <name> (Tab/Enter: select, or type any model) ".to_string(),
                empty_hint: "  Press Enter to switch to custom model",
                items,
                selected: 0,
                navigated: false,
            })
        }
        "/effort" => {
            if arg_region.contains(char::is_whitespace) {
                return None;
            }
            let tiers: &[(&str, Option<ReasoningEffort>, &str)] = &[
                ("off", None, "Disable explicit reasoning effort"),
                ("low", Some(ReasoningEffort::Low), "Light reasoning budget"),
                (
                    "medium",
                    Some(ReasoningEffort::Medium),
                    "Balanced reasoning budget",
                ),
                ("high", Some(ReasoningEffort::High), "Deep reasoning budget"),
            ];
            let q = arg_region.trim().to_ascii_lowercase();
            let q_chars: Vec<char> = q.chars().collect();
            let mut items = Vec::new();
            for &(name, level, desc) in tiers {
                if !q.is_empty() && !name.starts_with(&q) && fuzzy_score(name, &q_chars).is_none() {
                    continue;
                }
                let active_tag = if ctx.active_effort == level {
                    " [active]"
                } else {
                    ""
                };
                items.push(CompletionItem {
                    insert_text: name.to_string(),
                    label: name.to_string(),
                    detail: Some(format!("{desc}{active_tag}")),
                    submit_on_enter: true,
                    reopen_after_insert: false,
                });
            }
            Some(CompletionPopup {
                kind: CompletionKind::SlashArg { command: "/effort" },
                replace_start: arg_region_start,
                replace_end: cursor,
                query: arg_region.to_string(),
                title: " /effort <off|low|medium|high> (Tab/Enter: apply) ".to_string(),
                empty_hint: "  Expected: off, low, medium, or high",
                items,
                selected: 0,
                navigated: false,
            })
        }
        "/mode" => {
            if arg_region.contains(char::is_whitespace) {
                return None;
            }
            let modes: &[(&str, PermissionMode, &str)] = &[
                ("plan", PermissionMode::Plan, "Read-only planning mode"),
                (
                    "default",
                    PermissionMode::Default,
                    "Auto-allow reads, prompt on mutations & shell",
                ),
                (
                    "accept-edits",
                    PermissionMode::AcceptEdits,
                    "Auto-allow workspace writes/edits, prompt on shell",
                ),
                (
                    "bypass",
                    PermissionMode::Bypass,
                    "Bypass interactive approvals",
                ),
            ];
            let q = arg_region.trim().to_ascii_lowercase();
            let q_chars: Vec<char> = q.chars().collect();
            let mut items = Vec::new();
            for &(name, mode, desc) in modes {
                if !q.is_empty() && !name.starts_with(&q) && fuzzy_score(name, &q_chars).is_none() {
                    continue;
                }
                let active_tag = if ctx.active_mode == mode {
                    " [active]"
                } else {
                    ""
                };
                items.push(CompletionItem {
                    insert_text: name.to_string(),
                    label: name.to_string(),
                    detail: Some(format!("{desc}{active_tag}")),
                    submit_on_enter: true,
                    reopen_after_insert: false,
                });
            }
            Some(CompletionPopup {
                kind: CompletionKind::SlashArg { command: "/mode" },
                replace_start: arg_region_start,
                replace_end: cursor,
                query: arg_region.to_string(),
                title: " /mode <plan|default|accept-edits|bypass> (Tab/Enter: apply) ".to_string(),
                empty_hint: "  Expected: plan, default, accept-edits, or bypass",
                items,
                selected: 0,
                navigated: false,
            })
        }
        _ => None,
    }
}

fn build_provider_arg_completion(
    arg_region_start: usize,
    arg_region: &str,
    cursor: usize,
    ctx: &CompletionContext<'_>,
) -> Option<CompletionPopup> {
    if let Some(ws_rel) = arg_region.find(char::is_whitespace) {
        let raw_provider = &arg_region[..ws_rel];
        let target_provider = ProviderKind::parse(raw_provider).ok()?;
        let rest = &arg_region[ws_rel..];
        let rest_ws = rest.len() - rest.trim_start().len();
        let model_query = &rest[rest_ws..];
        if model_query.contains(char::is_whitespace) {
            return None;
        }
        let model_start = arg_region_start + ws_rel + rest_ws;
        let items = build_model_candidates(target_provider, model_query, ctx);
        return Some(CompletionPopup {
            kind: CompletionKind::SlashArg {
                command: "/provider",
            },
            replace_start: model_start,
            replace_end: cursor,
            query: model_query.to_string(),
            title: format!(" /provider {raw_provider} [model] (Tab/Enter: select) "),
            empty_hint: "  Press Enter to switch with custom model",
            items,
            selected: 0,
            navigated: false,
        });
    }

    let kinds = [
        ProviderKind::OpenaiChat,
        ProviderKind::OpenaiResponses,
        ProviderKind::Anthropic,
    ];
    let q = arg_region.trim().to_ascii_lowercase();
    let q_chars: Vec<char> = q.chars().collect();

    let mut items = Vec::new();
    for kind in kinds {
        let name = kind.as_str();
        if !q.is_empty() && !name.starts_with(&q) && fuzzy_score(name, &q_chars).is_none() {
            continue;
        }
        let detail = ctx
            .provider_profiles
            .iter()
            .find(|p| p.provider == kind)
            .map(|profile| {
                let key_state = if profile.has_api_key {
                    "key set"
                } else {
                    "no key"
                };
                let active_tag = if kind == ctx.active_provider {
                    " [active]"
                } else {
                    ""
                };
                format!("{} ({key_state}){active_tag}", profile.model)
            })
            .or_else(|| (kind == ctx.active_provider).then(|| "[active]".to_string()));
        items.push(CompletionItem {
            insert_text: format!("{name} "),
            label: name.to_string(),
            detail,
            submit_on_enter: true,
            reopen_after_insert: true,
        });
    }

    Some(CompletionPopup {
        kind: CompletionKind::SlashArg {
            command: "/provider",
        },
        replace_start: arg_region_start,
        replace_end: cursor,
        query: arg_region.to_string(),
        title: " /provider <kind> [model] (Tab: pick model, Enter: switch) ".to_string(),
        empty_hint: "  Expected: openai_chat, openai_responses, or anthropic",
        items,
        selected: 0,
        navigated: false,
    })
}

fn build_model_candidates(
    target_provider: ProviderKind,
    query: &str,
    ctx: &CompletionContext<'_>,
) -> Vec<CompletionItem> {
    let mut candidates: Vec<(String, String)> = Vec::new();
    let mut push_unique = |model: &str, tag: String| {
        if !model.trim().is_empty() && !candidates.iter().any(|(m, _)| m == model) {
            candidates.push((model.to_string(), tag));
        }
    };

    if target_provider == ctx.active_provider {
        push_unique(ctx.active_model, "active".to_string());
    }
    if let Some(profile) = ctx
        .provider_profiles
        .iter()
        .find(|p| p.provider == target_provider)
    {
        push_unique(&profile.model, "profile default".to_string());
    }
    for model in ctx.recent_models {
        push_unique(model, "recent".to_string());
    }

    let q = query.trim().to_ascii_lowercase();
    let q_chars: Vec<char> = q.chars().collect();
    let mut items = Vec::new();
    for (model, tag) in candidates {
        if !q.is_empty()
            && !model.to_ascii_lowercase().contains(&q)
            && fuzzy_score(&model, &q_chars).is_none()
        {
            continue;
        }
        items.push(CompletionItem {
            insert_text: model.clone(),
            label: model,
            detail: Some(tag),
            submit_on_enter: true,
            reopen_after_insert: false,
        });
    }
    items
}

fn build_mention_completion(
    composer: &Composer,
    workspace_files: &[String],
) -> Option<CompletionPopup> {
    let (at_byte, query) = composer.active_mention_query()?;
    let matches = fuzzy_match_paths(workspace_files, query);
    let title = if query.is_empty() {
        " @path (Tab/Enter: insert, Esc: close) ".to_string()
    } else {
        format!(" @{query} (Tab/Enter: insert, Esc: close) ")
    };

    let items = matches
        .into_iter()
        .map(|path| {
            let is_dir = path.ends_with('/');
            CompletionItem {
                insert_text: if is_dir {
                    format!("@{path}")
                } else {
                    format!("@{path} ")
                },
                label: format!("@{path}"),
                detail: is_dir.then(|| "dir".to_string()),
                submit_on_enter: false,
                reopen_after_insert: is_dir,
            }
        })
        .collect();

    Some(CompletionPopup {
        kind: CompletionKind::FileMention,
        replace_start: at_byte,
        replace_end: composer.cursor_byte(),
        query: query.to_string(),
        title,
        empty_hint: "  No matching workspace files",
        items,
        selected: 0,
        navigated: false,
    })
}

#[must_use]
pub(super) fn fuzzy_match_paths(candidates: &[String], query: &str) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return candidates
            .iter()
            .take(MAX_COMPLETION_RESULTS)
            .cloned()
            .collect();
    }

    let query_lower: Vec<char> = trimmed.to_ascii_lowercase().chars().collect();
    let mut scored: Vec<(i32, &str)> = candidates
        .iter()
        .filter_map(|path| fuzzy_score(path, &query_lower).map(|score| (score, path.as_str())))
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(MAX_COMPLETION_RESULTS)
        .map(|(_, path)| path.to_string())
        .collect()
}

pub(super) fn fuzzy_score(candidate: &str, query: &[char]) -> Option<i32> {
    let lower_chars: Vec<char> = candidate.to_ascii_lowercase().chars().collect();
    let mut q_idx = 0usize;
    let mut score: i32 = 0;
    let mut prev_matched = false;
    let file_name_start = candidate
        .rfind('/')
        .map(|pos| candidate[..=pos].chars().count())
        .unwrap_or(0);

    for (idx, &ch) in lower_chars.iter().enumerate() {
        if q_idx < query.len() && ch == query[q_idx] {
            score += 10;
            if prev_matched {
                score += 8;
            }
            if idx == 0
                || idx == file_name_start
                || matches!(lower_chars[idx - 1], '/' | '_' | '-' | '.')
            {
                score += 12;
            }
            if idx >= file_name_start {
                score += 4;
            }
            q_idx += 1;
            prev_matched = true;
        } else {
            prev_matched = false;
        }
    }

    if q_idx != query.len() {
        return None;
    }

    let len_penalty = i32::try_from(lower_chars.len()).unwrap_or(i32::MAX / 4);
    Some(score * 4 - len_penalty)
}

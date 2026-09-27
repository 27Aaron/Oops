use std::collections::BTreeMap;

use oops_proto::{
    ModelPricing, ProviderKind, ReasoningEffort, SessionId, TokenUsage, lookup_model_pricing,
};

use crate::tui::app::AppState;

/// Computes total estimated USD cost across all recorded `(provider, model)` entries.
///
/// Returns `(total_usd, has_unpriced_models)`.
#[must_use]
pub(super) fn estimate_session_cost(
    per_model: &BTreeMap<(ProviderKind, String), TokenUsage>,
    overrides: &BTreeMap<String, ModelPricing>,
) -> (f64, bool) {
    let mut total = 0.0;
    let mut has_unpriced = false;
    for ((_, model), usage) in per_model {
        if usage.is_empty() {
            continue;
        }
        if let Some(pricing) = lookup_model_pricing(model, overrides) {
            total += pricing.estimate_cost_usd(*usage);
        } else {
            has_unpriced = true;
        }
    }
    (total, has_unpriced)
}

#[must_use]
pub(super) fn format_usd(amount: f64) -> String {
    if amount == 0.0 {
        "$0.0000".to_string()
    } else if amount < 0.01 {
        format!("${amount:.4}")
    } else {
        format!("${amount:.3}")
    }
}

#[must_use]
pub(super) fn format_status_summary(app: &AppState) -> String {
    let effort = app.reasoning_effort.map_or("off", ReasoningEffort::as_str);
    let session_str = app
        .session_id
        .as_ref()
        .map_or("starting", SessionId::as_str);
    let yolo_str = if app.yolo { "enabled" } else { "disabled" };

    let mut lines = vec![
        format!("Provider / Model : {}:{}", app.provider_label, app.model),
        format!("Reasoning Effort : {effort}"),
        format!("Permission Mode  : {}", app.permission_mode.as_str()),
        format!("Workspace        : {}", app.workspace_label),
        format!("Session          : {session_str}"),
        format!("Approval Bypass  : {yolo_str}"),
    ];

    let cfg_list = if app.config_sources.is_empty() {
        "none (using defaults/env)".to_string()
    } else {
        app.config_sources.join(", ")
    };
    lines.push(format!("Config Files     : {cfg_list}"));

    let inst_list = if app.loaded_instructions.is_empty() {
        "none".to_string()
    } else {
        app.loaded_instructions.join(", ")
    };
    lines.push(format!("Instructions     : {inst_list}"));

    if let Some(step) = app.latest_step_usage
        && !step.is_empty()
    {
        let step_hit = cache_hit_pct(step.cache_read_tokens, step.input_tokens);
        lines.push(format!(
            "Latest Step      : {} ctx ({} in, {} out, {}% cache hit)",
            step.context_tokens(),
            step.input_tokens,
            step.output_tokens,
            step_hit
        ));
    }

    if app.session_usage.is_empty() {
        lines.push("Session Usage    : no model usage recorded yet".to_string());
    } else {
        let u = app.session_usage;
        let hit = cache_hit_pct(u.cache_read_tokens, u.input_tokens);
        let (usd, has_unpriced) = estimate_session_cost(&app.per_model_usage, &app.model_pricing);
        let cost_note = if app.per_model_usage.is_empty() {
            String::new()
        } else if has_unpriced {
            format!(", est. {}+", format_usd(usd))
        } else {
            format!(", est. {}", format_usd(usd))
        };
        lines.push(format!(
            "Session Usage    : {} in / {} out (cache read: {}, cache write: {}, {}% hit{cost_note})",
            u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens, hit
        ));
    }

    lines.join("\n")
}

#[must_use]
pub(super) fn format_cost_summary(app: &AppState) -> String {
    if app.per_model_usage.is_empty() && app.session_usage.is_empty() {
        return "Session Cost: no model usage recorded yet.".to_string();
    }

    let mut lines = vec!["Session Cost Breakdown:".to_string()];
    let mut total_usd = 0.0;
    let mut any_unpriced = false;

    if app.per_model_usage.is_empty() {
        let u = app.session_usage;
        let cost_str = match lookup_model_pricing(&app.model, &app.model_pricing) {
            Some(p) => {
                let usd = p.estimate_cost_usd(u);
                total_usd += usd;
                format_usd(usd)
            }
            None => {
                any_unpriced = true;
                "n/a".to_string()
            }
        };
        lines.push(format!(
            "  {}:{} — {} in / {} out (cache read: {}, write: {}) | est. {cost_str}",
            app.provider_label,
            app.model,
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens
        ));
    } else {
        let mut accounted_in = 0u64;
        let mut accounted_out = 0u64;
        let mut accounted_cache_read = 0u64;
        let mut accounted_cache_write = 0u64;
        for ((provider, model), usage) in &app.per_model_usage {
            accounted_in = accounted_in.saturating_add(usage.input_tokens);
            accounted_out = accounted_out.saturating_add(usage.output_tokens);
            accounted_cache_read = accounted_cache_read.saturating_add(usage.cache_read_tokens);
            accounted_cache_write = accounted_cache_write.saturating_add(usage.cache_write_tokens);
            let cost_str = match lookup_model_pricing(model, &app.model_pricing) {
                Some(p) => {
                    let usd = p.estimate_cost_usd(*usage);
                    total_usd += usd;
                    format_usd(usd)
                }
                None => {
                    any_unpriced = true;
                    "n/a".to_string()
                }
            };
            let hit = cache_hit_pct(usage.cache_read_tokens, usage.input_tokens);
            lines.push(format!(
                "  {}:{} — {} in / {} out (cache read: {}, write: {}, {}% hit) | est. {cost_str}",
                provider_name(*provider),
                model,
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                hit
            ));
        }
        let prior = oops_proto::TokenUsage {
            input_tokens: app.session_usage.input_tokens.saturating_sub(accounted_in),
            output_tokens: app
                .session_usage
                .output_tokens
                .saturating_sub(accounted_out),
            cache_read_tokens: app
                .session_usage
                .cache_read_tokens
                .saturating_sub(accounted_cache_read),
            cache_write_tokens: app
                .session_usage
                .cache_write_tokens
                .saturating_sub(accounted_cache_write),
        };
        if !prior.is_empty() {
            any_unpriced = true;
            lines.push(format!(
                "  (resumed prior turns) — {} in / {} out (cache read: {}, write: {}) | est. n/a",
                prior.input_tokens,
                prior.output_tokens,
                prior.cache_read_tokens,
                prior.cache_write_tokens
            ));
        }
    }

    let u = app.session_usage;
    let total_label = if any_unpriced {
        format!(
            "{}+ (some models unpriced; configure [model_pricing.<name>])",
            format_usd(total_usd)
        )
    } else {
        format_usd(total_usd)
    };
    lines.push(format!(
        "Total            : {} in / {} out (cache read: {}, write: {}) | est. {total_label}",
        u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens
    ));
    lines.join("\n")
}

#[must_use]
pub(super) fn format_permissions_summary(app: &AppState) -> String {
    let mut lines = vec![
        format!("Permission Mode  : {}", app.permission_mode.as_str()),
        format!(
            "Allow Rules      : {}",
            format_rule_list(&app.permission_rules.allow)
        ),
        format!(
            "Ask Rules        : {}",
            format_rule_list(&app.permission_rules.ask)
        ),
        format!(
            "Deny Rules       : {}",
            format_rule_list(&app.permission_rules.deny)
        ),
        "Precedence       : deny > ask > allow > mode default".to_string(),
        "Manage           : /permissions <allow|ask|deny> <rule>  (persists to .oops/config.toml)"
            .to_string(),
    ];
    if app.yolo {
        lines.push("Note             : --yolo / bypass mode is active".to_string());
    }
    lines.join("\n")
}

fn format_rule_list(rules: &[String]) -> String {
    if rules.is_empty() {
        "none".to_string()
    } else {
        rules.join(", ")
    }
}

#[must_use]
pub(super) fn format_rewind_notice(
    target_turn_id: &oops_proto::TurnId,
    scope: oops_proto::RewindScope,
    restored_files: &[String],
    removed_files: &[String],
    bash_side_effect_warning: bool,
) -> String {
    let scope_label = match scope {
        oops_proto::RewindScope::ConversationOnly => "conversation only",
        oops_proto::RewindScope::FilesOnly => "files only",
        oops_proto::RewindScope::Both => "conversation + files",
    };
    let mut lines = vec![format!(
        "Rewound session to checkpoint `{target_turn_id}` ({scope_label})."
    )];
    if !restored_files.is_empty() {
        lines.push(format!("Restored files   : {}", restored_files.join(", ")));
    }
    if !removed_files.is_empty() {
        lines.push(format!("Removed created  : {}", removed_files.join(", ")));
    }
    if bash_side_effect_warning {
        lines.push(
            "Warning          : `bash` commands executed after this checkpoint are NOT automatically reverted."
                .to_string(),
        );
    }
    lines.join("\n")
}

fn cache_hit_pct(cache_read: u64, input_tokens: u64) -> u64 {
    if input_tokens == 0 {
        return 0;
    }
    cache_read
        .saturating_mul(100)
        .checked_div(input_tokens)
        .unwrap_or(0)
        .min(100)
}

fn provider_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenaiChat => "openai_chat",
        ProviderKind::OpenaiResponses => "openai_responses",
        ProviderKind::Anthropic => "anthropic",
    }
}

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    HookDefinition, McpServerConfig, ModelPricing, ModelProfileLayer, PermissionMode,
    PermissionRules, ProtoError, ResolvedModelProfile, SandboxConfig, SandboxConfigLayer,
    WebSearchConfig, WebSearchConfigLayer,
};

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-4o-mini";
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-20250514";
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_MAX_RETRIES: u32 = 3;
pub const MAX_ALLOWED_RETRIES: u32 = 20;
pub const DEFAULT_MAX_TOOL_STEPS: usize = 32;
pub const MAX_ALLOWED_TOOL_STEPS: usize = 256;
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_BASH_TIMEOUT_SECS: u64 = 30;
/// Per-stream byte cap (stdout and stderr separately).
pub const DEFAULT_BASH_MAX_OUTPUT_BYTES: usize = 32 * 1024;
pub const DEFAULT_SYSTEM_PROMPT: &str =
    "You are Oops, a concise and accurate terminal coding assistant.";
/// Per-file UTF-8 byte cap for loaded `AGENTS.md` files.
pub const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;

/// Redacted in `Debug` and `Display`; omits `Serialize` to prevent accidental persistence.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Rejects empty or whitespace-only values.
    pub fn new(value: impl Into<String>) -> Result<Self, ProtoError> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(ProtoError::InvalidConfig {
                field: "api_key",
                reason: "must not be empty or whitespace",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    /// Case-insensitive parser for `low`, `medium`, and `high`.
    pub fn parse(value: &str) -> Result<Self, ProtoError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            _ => Err(ProtoError::InvalidConfig {
                field: "reasoning_effort",
                reason: "expected one of `low`, `medium`, or `high`",
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    OpenaiChat,
    /// OpenAI Responses API (`store = false`).
    OpenaiResponses,
    Anthropic,
}

impl ProviderKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenaiChat => "openai_chat",
            Self::OpenaiResponses => "openai_responses",
            Self::Anthropic => "anthropic",
        }
    }

    pub fn parse(value: &str) -> Result<Self, ProtoError> {
        match value.trim() {
            "openai_chat" => Ok(Self::OpenaiChat),
            "openai_responses" => Ok(Self::OpenaiResponses),
            "anthropic" => Ok(Self::Anthropic),
            _ => Err(ProtoError::InvalidConfig {
                field: "provider",
                reason: "expected one of `openai_chat`, `openai_responses`, or `anthropic`",
            }),
        }
    }
}

/// Per-provider overrides under `[providers.<kind>]` in `config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderProfileLayer {
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// Optional lighter/faster model used for compaction and lightweight exploration tasks.
    pub fast_model: Option<String>,
    pub api_key: Option<SecretString>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Partial configuration layer merged by [`Config::resolve`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigLayer {
    pub provider: Option<ProviderKind>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// Optional lighter/faster model used for compaction and lightweight exploration tasks.
    pub fast_model: Option<String>,
    pub api_key: Option<SecretString>,
    pub timeout_secs: Option<u64>,
    /// Pre-stream retries on transient HTTP/connection errors (`0` disables, max [`MAX_ALLOWED_RETRIES`]).
    pub max_retries: Option<u32>,
    /// Maximum tool execution steps allowed in a single turn (max [`MAX_ALLOWED_TOOL_STEPS`]).
    pub max_tool_steps: Option<usize>,
    pub max_response_bytes: Option<usize>,
    pub bash_timeout_secs: Option<u64>,
    /// Cap per stream (stdout and stderr separately).
    pub bash_max_output_bytes: Option<usize>,
    pub system_prompt: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Context token threshold for automatic compaction (`None` disables).
    pub auto_compact_tokens: Option<u64>,
    /// Active permission admission mode.
    pub permission_mode: Option<PermissionMode>,
    /// Fine-grained allow/ask/deny rules under `[permissions]`.
    #[serde(default)]
    pub permissions: PermissionRules,
    #[serde(default)]
    pub providers: BTreeMap<ProviderKind, ProviderProfileLayer>,
    /// Named model profiles under `[model_profiles.<name>]` (e.g. `main`, `fast`).
    #[serde(default)]
    pub model_profiles: BTreeMap<String, ModelProfileLayer>,
    /// Optional per-model USD-per-1M-token pricing overrides under `[model_pricing.<model>]`.
    #[serde(default)]
    pub model_pricing: BTreeMap<String, ModelPricing>,
    /// Optional pluggable web search backend under `[web_search]`.
    #[serde(default)]
    pub web_search: Option<WebSearchConfigLayer>,
    /// Lifecycle hooks under `[[hooks]]`.
    #[serde(default)]
    pub hooks: Vec<HookDefinition>,
    /// MCP server declarations under `[mcp_servers.<name>]`.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// OS-level bash sandbox policy under `[sandbox]`.
    #[serde(default)]
    pub sandbox: Option<SandboxConfigLayer>,
}

/// Resolved per-provider profile retained for runtime switching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProviderProfile {
    pub base_url: String,
    pub model: String,
    /// Optional lighter/faster model used for compaction and lightweight exploration tasks.
    pub fast_model: Option<String>,
    pub api_key: Option<SecretString>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Validated runtime configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub provider: ProviderKind,
    /// Validated `http://` or `https://` URL without a trailing slash.
    pub base_url: String,
    pub model: String,
    /// Optional lighter/faster model used for compaction and lightweight exploration tasks.
    pub fast_model: Option<String>,
    pub api_key: Option<SecretString>,
    pub timeout_secs: u64,
    /// Pre-stream retries on transient HTTP/connection errors (`0` disables).
    pub max_retries: u32,
    /// Maximum tool execution steps allowed in a single turn.
    pub max_tool_steps: usize,
    pub max_response_bytes: usize,
    pub bash_timeout_secs: u64,
    /// Cap per stream (stdout and stderr separately).
    pub bash_max_output_bytes: usize,
    pub system_prompt: String,
    /// `None` omits explicit thinking/reasoning parameters.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Context token threshold for automatic compaction (`None` disables).
    pub auto_compact_tokens: Option<u64>,
    /// Active permission admission mode.
    pub permission_mode: PermissionMode,
    /// Merged fine-grained allow/ask/deny permission rules.
    pub permissions: PermissionRules,
    /// Retained profiles keyed by provider for in-place switching.
    pub provider_profiles: BTreeMap<ProviderKind, ResolvedProviderProfile>,
    /// Validated named model profiles (e.g. `main`, `fast`).
    pub model_profiles: BTreeMap<String, ResolvedModelProfile>,
    /// Custom per-model pricing overrides for `/cost` estimation.
    pub model_pricing: BTreeMap<String, ModelPricing>,
    /// Optional configured web search backend.
    pub web_search: Option<WebSearchConfig>,
    /// Merged lifecycle hooks.
    pub hooks: Vec<HookDefinition>,
    /// Merged MCP server declarations.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// Resolved OS-level bash sandbox settings.
    pub sandbox: SandboxConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: ProviderKind::default(),
            base_url: DEFAULT_OPENAI_BASE_URL.to_string(),
            model: DEFAULT_OPENAI_MODEL.to_string(),
            fast_model: None,
            api_key: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_retries: DEFAULT_MAX_RETRIES,
            max_tool_steps: DEFAULT_MAX_TOOL_STEPS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            bash_timeout_secs: DEFAULT_BASH_TIMEOUT_SECS,
            bash_max_output_bytes: DEFAULT_BASH_MAX_OUTPUT_BYTES,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            reasoning_effort: None,
            auto_compact_tokens: None,
            permission_mode: PermissionMode::default(),
            permissions: PermissionRules::default(),
            provider_profiles: default_provider_profiles(),
            model_profiles: BTreeMap::new(),
            model_pricing: BTreeMap::new(),
            web_search: None,
            hooks: Vec::new(),
            mcp_servers: BTreeMap::new(),
            sandbox: SandboxConfig::default(),
        }
    }
}

fn default_provider_profile(kind: ProviderKind) -> ResolvedProviderProfile {
    match kind {
        ProviderKind::Anthropic => ResolvedProviderProfile {
            base_url: DEFAULT_ANTHROPIC_BASE_URL.to_string(),
            model: DEFAULT_ANTHROPIC_MODEL.to_string(),
            fast_model: None,
            api_key: None,
            reasoning_effort: None,
        },
        ProviderKind::OpenaiChat | ProviderKind::OpenaiResponses => ResolvedProviderProfile {
            base_url: DEFAULT_OPENAI_BASE_URL.to_string(),
            model: DEFAULT_OPENAI_MODEL.to_string(),
            fast_model: None,
            api_key: None,
            reasoning_effort: None,
        },
    }
}

fn default_provider_profiles() -> BTreeMap<ProviderKind, ResolvedProviderProfile> {
    let mut map = BTreeMap::new();
    for kind in [
        ProviderKind::OpenaiChat,
        ProviderKind::OpenaiResponses,
        ProviderKind::Anthropic,
    ] {
        map.insert(kind, default_provider_profile(kind));
    }
    map
}

impl Config {
    /// Merges layers in order (later overrides earlier) and validates all invariants.
    pub fn resolve(layers: impl IntoIterator<Item = ConfigLayer>) -> Result<Self, ProtoError> {
        let layers: Vec<ConfigLayer> = layers.into_iter().collect();
        let active_provider = layers
            .iter()
            .rev()
            .find_map(|layer| layer.provider)
            .unwrap_or_default();

        let mut resolved = Self {
            provider: active_provider,
            ..Self::default()
        };
        let mut current_provider = ProviderKind::default();
        let mut merged_web_search = WebSearchConfigLayer::default();

        for layer in &layers {
            if let Some(provider) = layer.provider {
                current_provider = provider;
            }
            if let Some(timeout_secs) = layer.timeout_secs {
                resolved.timeout_secs = timeout_secs;
            }
            if let Some(max_retries) = layer.max_retries {
                resolved.max_retries = max_retries;
            }
            if let Some(max_tool_steps) = layer.max_tool_steps {
                resolved.max_tool_steps = max_tool_steps;
            }
            if let Some(max_response_bytes) = layer.max_response_bytes {
                resolved.max_response_bytes = max_response_bytes;
            }
            if let Some(bash_timeout_secs) = layer.bash_timeout_secs {
                resolved.bash_timeout_secs = bash_timeout_secs;
            }
            if let Some(bash_max_output_bytes) = layer.bash_max_output_bytes {
                resolved.bash_max_output_bytes = bash_max_output_bytes;
            }
            if let Some(system_prompt) = &layer.system_prompt {
                resolved.system_prompt = system_prompt.clone();
            }
            if let Some(reasoning_effort) = layer.reasoning_effort {
                for profile in resolved.provider_profiles.values_mut() {
                    profile.reasoning_effort = Some(reasoning_effort);
                }
            }
            if let Some(auto_compact_tokens) = layer.auto_compact_tokens {
                resolved.auto_compact_tokens = Some(auto_compact_tokens);
            }
            if let Some(permission_mode) = layer.permission_mode {
                resolved.permission_mode = permission_mode;
            }
            resolved.permissions.merge_from(&layer.permissions);

            if layer.base_url.is_some()
                || layer.model.is_some()
                || layer.fast_model.is_some()
                || layer.api_key.is_some()
            {
                let entry = resolved
                    .provider_profiles
                    .entry(current_provider)
                    .or_insert_with(|| default_provider_profile(current_provider));
                if let Some(base_url) = &layer.base_url {
                    entry.base_url = base_url.clone();
                }
                if let Some(model) = &layer.model {
                    entry.model = model.clone();
                }
                if let Some(fast_model) = &layer.fast_model {
                    entry.fast_model = Some(fast_model.clone());
                }
                if let Some(api_key) = &layer.api_key {
                    entry.api_key = Some(api_key.clone());
                }
            }

            for (kind, profile_layer) in &layer.providers {
                let entry = resolved
                    .provider_profiles
                    .entry(*kind)
                    .or_insert_with(|| default_provider_profile(*kind));
                if let Some(base_url) = &profile_layer.base_url {
                    entry.base_url = base_url.clone();
                }
                if let Some(model) = &profile_layer.model {
                    entry.model = model.clone();
                }
                if let Some(fast_model) = &profile_layer.fast_model {
                    entry.fast_model = Some(fast_model.clone());
                }
                if let Some(api_key) = &profile_layer.api_key {
                    entry.api_key = Some(api_key.clone());
                }
                if let Some(reasoning_effort) = profile_layer.reasoning_effort {
                    entry.reasoning_effort = Some(reasoning_effort);
                }
            }

            for (name, profile) in &layer.model_profiles {
                let key = name.trim();
                let model = profile.model.trim();
                if key.is_empty() || model.is_empty() {
                    return Err(ProtoError::InvalidConfig {
                        field: "model_profiles",
                        reason: "profile name and model must not be empty",
                    });
                }
                resolved.model_profiles.insert(
                    key.to_string(),
                    ResolvedModelProfile {
                        provider: profile.provider,
                        model: model.to_string(),
                        reasoning_effort: profile.reasoning_effort,
                    },
                );
            }

            for (model_key, pricing) in &layer.model_pricing {
                let key = model_key.trim();
                if key.is_empty() {
                    return Err(ProtoError::InvalidConfig {
                        field: "model_pricing",
                        reason: "model name key must not be empty",
                    });
                }
                resolved.model_pricing.insert(key.to_string(), *pricing);
            }

            if let Some(ws) = &layer.web_search {
                ws.clone().merge_into(&mut merged_web_search);
            }

            for hook in &layer.hooks {
                hook.validate()?;
                resolved.hooks.push(hook.clone());
            }

            for (name, server) in &layer.mcp_servers {
                server.validate(name)?;
                resolved.mcp_servers.insert(name.clone(), server.clone());
            }

            if let Some(sandbox_layer) = &layer.sandbox {
                resolved.sandbox.apply_layer(sandbox_layer);
            }
        }

        resolved.web_search = merged_web_search.resolve()?;

        for profile in resolved.provider_profiles.values_mut() {
            validate_and_normalize_profile(&mut profile.base_url, &mut profile.model)?;
            if let Some(fast) = &mut profile.fast_model {
                let trimmed = fast.trim();
                if trimmed.is_empty() {
                    return Err(ProtoError::InvalidConfig {
                        field: "fast_model",
                        reason: "must not be empty",
                    });
                }
                *fast = trimmed.to_string();
            }
        }

        let active_profile = resolved
            .provider_profiles
            .get(&active_provider)
            .cloned()
            .unwrap_or_else(|| default_provider_profile(active_provider));
        resolved.base_url = active_profile.base_url;
        resolved.model = active_profile.model;
        resolved.fast_model = resolve_fast_model(
            active_provider,
            active_profile.fast_model,
            &resolved.model_profiles,
        );
        resolved.api_key = active_profile.api_key;
        resolved.reasoning_effort = active_profile.reasoning_effort;

        resolved.validate()?;
        Ok(resolved)
    }

    /// Updates the active model and its retained provider profile.
    pub fn switch_model(&mut self, model: impl Into<String>) -> Result<(), ProtoError> {
        let candidate = model.into();
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return Err(ProtoError::InvalidConfig {
                field: "model",
                reason: "must not be empty",
            });
        }
        self.model = trimmed.to_string();
        if let Some(profile) = self.provider_profiles.get_mut(&self.provider) {
            profile.model = self.model.clone();
        }
        Ok(())
    }

    /// Updates the active reasoning effort and its retained provider profile.
    pub fn switch_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.reasoning_effort = effort;
        if let Some(profile) = self.provider_profiles.get_mut(&self.provider) {
            profile.reasoning_effort = effort;
        }
    }

    /// Switches the active provider atomically using retained profiles; leaves `self` unchanged on error.
    pub fn switch_provider(
        &mut self,
        provider: ProviderKind,
        model_override: Option<String>,
    ) -> Result<(), ProtoError> {
        let mut next = self.clone();
        let profile = next
            .provider_profiles
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| default_provider_profile(provider));
        next.provider = provider;
        next.base_url = profile.base_url;
        next.model = match model_override {
            Some(m) => m,
            None => profile.model,
        };
        let profile_fast_model = profile.fast_model.clone();
        next.fast_model = resolve_fast_model(provider, profile.fast_model, &next.model_profiles);
        next.api_key = profile.api_key;
        next.reasoning_effort = profile.reasoning_effort;
        next.validate()?;
        next.provider_profiles.insert(
            provider,
            ResolvedProviderProfile {
                base_url: next.base_url.clone(),
                model: next.model.clone(),
                fast_model: profile_fast_model,
                api_key: next.api_key.clone(),
                reasoning_effort: next.reasoning_effort,
            },
        );
        *self = next;
        Ok(())
    }

    fn validate(&mut self) -> Result<(), ProtoError> {
        validate_and_normalize_profile(&mut self.base_url, &mut self.model)?;

        if self.timeout_secs == 0 {
            return Err(ProtoError::InvalidConfig {
                field: "timeout_secs",
                reason: "must be greater than zero",
            });
        }

        if self.max_retries > MAX_ALLOWED_RETRIES {
            return Err(ProtoError::InvalidConfig {
                field: "max_retries",
                reason: "must be at most 20",
            });
        }

        if self.max_tool_steps == 0 || self.max_tool_steps > MAX_ALLOWED_TOOL_STEPS {
            return Err(ProtoError::InvalidConfig {
                field: "max_tool_steps",
                reason: "must be between 1 and 256",
            });
        }

        if self.max_response_bytes == 0 {
            return Err(ProtoError::InvalidConfig {
                field: "max_response_bytes",
                reason: "must be greater than zero",
            });
        }

        if self.bash_timeout_secs == 0 {
            return Err(ProtoError::InvalidConfig {
                field: "bash_timeout_secs",
                reason: "must be greater than zero",
            });
        }

        if self.bash_max_output_bytes == 0 {
            return Err(ProtoError::InvalidConfig {
                field: "bash_max_output_bytes",
                reason: "must be greater than zero",
            });
        }

        if self.auto_compact_tokens == Some(0) {
            return Err(ProtoError::InvalidConfig {
                field: "auto_compact_tokens",
                reason: "must be greater than zero",
            });
        }

        if let Some(fast_model) = &mut self.fast_model {
            let trimmed = fast_model.trim();
            if trimmed.is_empty() {
                return Err(ProtoError::InvalidConfig {
                    field: "fast_model",
                    reason: "must not be empty",
                });
            }
            *fast_model = trimmed.to_string();
        }

        self.permissions.validate()?;

        Ok(())
    }
}

fn validate_and_normalize_profile(
    base_url: &mut String,
    model: &mut String,
) -> Result<(), ProtoError> {
    let trimmed_url = base_url.trim().trim_end_matches('/');
    if !(trimmed_url.starts_with("https://") || trimmed_url.starts_with("http://")) {
        return Err(ProtoError::InvalidConfig {
            field: "base_url",
            reason: "must start with `http://` or `https://`",
        });
    }
    let host_part = trimmed_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    if host_part.is_empty() || host_part.starts_with('/') {
        return Err(ProtoError::InvalidConfig {
            field: "base_url",
            reason: "must include a valid host",
        });
    }
    *base_url = trimmed_url.to_string();

    let trimmed_model = model.trim();
    if trimmed_model.is_empty() {
        return Err(ProtoError::InvalidConfig {
            field: "model",
            reason: "must not be empty",
        });
    }
    *model = trimmed_model.to_string();
    Ok(())
}

fn resolve_fast_model(
    provider: ProviderKind,
    profile_fast_model: Option<String>,
    model_profiles: &BTreeMap<String, ResolvedModelProfile>,
) -> Option<String> {
    profile_fast_model.or_else(|| {
        model_profiles
            .get("fast")
            .filter(|p| p.provider.is_none() || p.provider == Some(provider))
            .map(|p| p.model.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_redacts_debug_and_display_and_config_debug() {
        let raw_key = "sk-live-super-secret-value-999";
        let secret = SecretString::new(raw_key).expect("valid secret");
        assert_eq!(secret.expose(), raw_key);
        assert!(!format!("{secret:?}").contains(raw_key));
        assert!(!format!("{secret}").contains(raw_key));

        let config = Config::resolve([ConfigLayer {
            api_key: Some(secret),
            ..ConfigLayer::default()
        }])
        .expect("resolve config");
        let debug_repr = format!("{config:?}");
        assert!(!debug_repr.contains(raw_key));
        assert!(debug_repr.contains("[REDACTED]"));
    }

    #[test]
    fn resolve_applies_layer_precedence_and_normalizes_base_url() {
        let user_layer = ConfigLayer {
            base_url: Some("https://user.example.com/v1/".to_string()),
            model: Some("user-model".to_string()),
            timeout_secs: Some(60),
            ..ConfigLayer::default()
        };
        let repo_layer = ConfigLayer {
            model: Some("repo-model".to_string()),
            max_response_bytes: Some(4096),
            ..ConfigLayer::default()
        };
        let env_layer = ConfigLayer {
            api_key: Some(SecretString::new("sk-env").expect("secret")),
            model: Some("env-model".to_string()),
            ..ConfigLayer::default()
        };

        let resolved = Config::resolve([user_layer, repo_layer, env_layer]).expect("valid config");
        assert_eq!(resolved.base_url, "https://user.example.com/v1");
        assert_eq!(resolved.model, "env-model");
        assert_eq!(resolved.timeout_secs, 60);
        assert_eq!(resolved.max_response_bytes, 4096);
        assert_eq!(
            resolved.api_key.as_ref().map(SecretString::expose),
            Some("sk-env")
        );
    }

    #[test]
    fn config_layer_rejects_unknown_toml_keys() {
        let err =
            toml::from_str::<ConfigLayer>("model = \"gpt-4o\"\nunknown_flag = true").unwrap_err();
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn resolve_rejects_invalid_url_empty_model_and_zero_limits() {
        let bad_url = Config::resolve([ConfigLayer {
            base_url: Some("ftp://example.com".to_string()),
            ..ConfigLayer::default()
        }]);
        assert_eq!(
            bad_url,
            Err(ProtoError::InvalidConfig {
                field: "base_url",
                reason: "must start with `http://` or `https://`",
            })
        );

        let bad_model = Config::resolve([ConfigLayer {
            model: Some("   ".to_string()),
            ..ConfigLayer::default()
        }]);
        assert!(matches!(
            bad_model,
            Err(ProtoError::InvalidConfig { field: "model", .. })
        ));

        let bad_timeout = Config::resolve([ConfigLayer {
            timeout_secs: Some(0),
            ..ConfigLayer::default()
        }]);
        assert!(matches!(
            bad_timeout,
            Err(ProtoError::InvalidConfig {
                field: "timeout_secs",
                ..
            })
        ));

        let zero_retries = Config::resolve([ConfigLayer {
            max_retries: Some(0),
            ..ConfigLayer::default()
        }])
        .expect("zero retries disables retry cleanly");
        assert_eq!(zero_retries.max_retries, 0);

        let excessive_retries = Config::resolve([ConfigLayer {
            max_retries: Some(MAX_ALLOWED_RETRIES + 1),
            ..ConfigLayer::default()
        }]);
        assert!(matches!(
            excessive_retries,
            Err(ProtoError::InvalidConfig {
                field: "max_retries",
                ..
            })
        ));

        let zero_compact = Config::resolve([ConfigLayer {
            auto_compact_tokens: Some(0),
            ..ConfigLayer::default()
        }]);
        assert!(matches!(
            zero_compact,
            Err(ProtoError::InvalidConfig {
                field: "auto_compact_tokens",
                ..
            })
        ));
    }

    #[test]
    fn multi_provider_profiles_select_active_provider_and_reject_unknown_keys() {
        let toml_text = r#"
provider = "openai_chat"

[providers.openai_chat]
base_url = "http://127.0.0.1:8000/v1"
model = "chat-model"
api_key = "sk-chat"

[providers.anthropic]
base_url = "http://127.0.0.1:8000/v1"
model = "ant-model"
api_key = "sk-ant"
"#;

        let file_layer: ConfigLayer = toml::from_str(toml_text).expect("parse multi-provider toml");

        let chat_cfg = Config::resolve([file_layer.clone()]).expect("resolve chat");
        assert_eq!(chat_cfg.provider, ProviderKind::OpenaiChat);
        assert_eq!(chat_cfg.model, "chat-model");
        assert_eq!(
            chat_cfg.api_key.as_ref().map(SecretString::expose),
            Some("sk-chat")
        );

        let ant_cfg = Config::resolve([
            file_layer,
            ConfigLayer {
                provider: Some(ProviderKind::Anthropic),
                ..ConfigLayer::default()
            },
        ])
        .expect("resolve anthropic");
        assert_eq!(ant_cfg.provider, ProviderKind::Anthropic);
        assert_eq!(ant_cfg.model, "ant-model");
        assert_eq!(
            ant_cfg.api_key.as_ref().map(SecretString::expose),
            Some("sk-ant")
        );

        let bad = toml::from_str::<ConfigLayer>(
            "[providers.anthropic]\nmodel = \"m\"\nunknown_field = true\n",
        );
        assert!(bad.is_err());

        let ant_default = Config::resolve([ConfigLayer {
            provider: Some(ProviderKind::Anthropic),
            ..ConfigLayer::default()
        }])
        .expect("resolve anthropic defaults");
        assert_eq!(ant_default.base_url, DEFAULT_ANTHROPIC_BASE_URL);
        assert_eq!(ant_default.model, DEFAULT_ANTHROPIC_MODEL);
    }

    #[test]
    fn flat_top_level_fields_do_not_leak_across_providers() {
        let flat_openai = ConfigLayer {
            provider: Some(ProviderKind::OpenaiChat),
            base_url: Some("https://openai-proxy.example/v1".to_string()),
            model: Some("gpt-4.1".to_string()),
            api_key: Some(SecretString::new("sk-openai-only").expect("secret")),
            ..ConfigLayer::default()
        };

        let switched_to_anthropic = Config::resolve([
            flat_openai.clone(),
            ConfigLayer {
                provider: Some(ProviderKind::Anthropic),
                ..ConfigLayer::default()
            },
        ])
        .expect("resolve switched anthropic");
        assert_eq!(switched_to_anthropic.provider, ProviderKind::Anthropic);
        assert_eq!(switched_to_anthropic.base_url, DEFAULT_ANTHROPIC_BASE_URL);
        assert_eq!(switched_to_anthropic.model, DEFAULT_ANTHROPIC_MODEL);
        assert_eq!(switched_to_anthropic.api_key, None);
        let retained_openai = switched_to_anthropic
            .provider_profiles
            .get(&ProviderKind::OpenaiChat)
            .expect("retained openai profile");
        assert_eq!(retained_openai.base_url, "https://openai-proxy.example/v1");
        assert_eq!(retained_openai.model, "gpt-4.1");
        assert_eq!(
            retained_openai.api_key.as_ref().map(SecretString::expose),
            Some("sk-openai-only")
        );

        let flat_anthropic = ConfigLayer {
            provider: Some(ProviderKind::Anthropic),
            api_key: Some(SecretString::new("sk-ant-only").expect("secret")),
            ..ConfigLayer::default()
        };
        let switched_to_openai = Config::resolve([
            flat_anthropic,
            ConfigLayer {
                provider: Some(ProviderKind::OpenaiChat),
                ..ConfigLayer::default()
            },
        ])
        .expect("resolve switched openai");
        assert_eq!(switched_to_openai.provider, ProviderKind::OpenaiChat);
        assert_eq!(switched_to_openai.base_url, DEFAULT_OPENAI_BASE_URL);
        assert_eq!(switched_to_openai.model, DEFAULT_OPENAI_MODEL);
        assert_eq!(switched_to_openai.api_key, None);

        let implicit_default_openai = ConfigLayer {
            api_key: Some(SecretString::new("sk-default-oai").expect("secret")),
            base_url: Some("https://default-oai.example/v1".to_string()),
            model: Some("gpt-custom".to_string()),
            ..ConfigLayer::default()
        };
        let overridden = Config::resolve([
            implicit_default_openai,
            ConfigLayer {
                provider: Some(ProviderKind::Anthropic),
                ..ConfigLayer::default()
            },
        ])
        .expect("resolve overridden implicit default");
        assert_eq!(overridden.provider, ProviderKind::Anthropic);
        assert_eq!(overridden.base_url, DEFAULT_ANTHROPIC_BASE_URL);
        assert_eq!(overridden.model, DEFAULT_ANTHROPIC_MODEL);
        assert_eq!(overridden.api_key, None);
    }

    #[test]
    fn resolve_validates_and_normalizes_inactive_provider_profiles() {
        let bad_scheme: ConfigLayer = toml::from_str(
            r#"
provider = "openai_chat"
[providers.anthropic]
base_url = "ftp://invalid.example/v1"
"#,
        )
        .expect("parse toml");
        assert_eq!(
            Config::resolve([bad_scheme]),
            Err(ProtoError::InvalidConfig {
                field: "base_url",
                reason: "must start with `http://` or `https://`",
            })
        );

        let missing_host: ConfigLayer = toml::from_str(
            r#"
provider = "openai_chat"
[providers.anthropic]
base_url = "https://"
"#,
        )
        .expect("parse toml");
        assert!(matches!(
            Config::resolve([missing_host]),
            Err(ProtoError::InvalidConfig {
                field: "base_url",
                ..
            })
        ));

        let blank_model: ConfigLayer = toml::from_str(
            r#"
provider = "openai_chat"
[providers.openai_responses]
model = "   "
"#,
        )
        .expect("parse toml");
        assert_eq!(
            Config::resolve([blank_model]),
            Err(ProtoError::InvalidConfig {
                field: "model",
                reason: "must not be empty",
            })
        );

        let valid_inactive: ConfigLayer = toml::from_str(
            r#"
provider = "openai_chat"
[providers.anthropic]
base_url = "  https://ant.example/v1/  "
model = "  claude-sonnet-4  "
"#,
        )
        .expect("parse toml");
        let resolved = Config::resolve([valid_inactive]).expect("resolve valid inactive");
        let ant = resolved
            .provider_profiles
            .get(&ProviderKind::Anthropic)
            .expect("anthropic profile");
        assert_eq!(ant.base_url, "https://ant.example/v1");
        assert_eq!(ant.model, "claude-sonnet-4");
    }
}

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::ProtoError;

/// Default base URL for OpenAI Chat Completions and Responses endpoints.
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// Default base URL for Anthropic Messages API endpoints.
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
/// Default model identifier for OpenAI providers when none is configured.
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-4o-mini";
/// Default model identifier for Anthropic providers when none is configured.
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-20250514";
/// Default HTTP request timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Default maximum pre-stream retry attempts on transient HTTP/network failures.
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// Maximum allowed pre-stream retry attempts to prevent unbounded retry loops.
pub const MAX_ALLOWED_RETRIES: u32 = 20;
/// Default maximum response stream payload in bytes (8 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Default `bash` command execution timeout in seconds.
pub const DEFAULT_BASH_TIMEOUT_SECS: u64 = 30;
/// Default maximum stdout/stderr capture size per `bash` stream in bytes (32 KiB).
pub const DEFAULT_BASH_MAX_OUTPUT_BYTES: usize = 32 * 1024;
/// Default stable system prompt prefix for Oops sessions.
pub const DEFAULT_SYSTEM_PROMPT: &str =
    "You are Oops, a concise and accurate terminal coding assistant.";
/// Maximum number of UTF-8 bytes loaded per `AGENTS.md` instruction file (32 KiB).
pub const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;

/// Secret string wrapper that redacts its contents in `Debug` and `Display`.
///
/// Intentionally does not implement `Serialize` so credentials cannot be
/// accidentally written into logs, journals, or exported configs.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Validates and wraps a non-empty secret value.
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

    /// Explicitly exposes the raw secret value for outbound authentication headers.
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

/// Optional reasoning / extended-thinking effort tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// Lower reasoning token budget / faster responses.
    Low,
    /// Balanced reasoning token budget.
    Medium,
    /// Higher reasoning token budget for deep analysis.
    High,
}

impl ReasoningEffort {
    /// Parses a reasoning effort string from config or environment variables.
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

    /// Returns the canonical lowercase string label (`low`, `medium`, or `high`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Supported model wire protocols.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// OpenAI Chat Completions (and compatible endpoints).
    #[default]
    OpenaiChat,
    /// OpenAI Responses API (`store = false` by default).
    OpenaiResponses,
    /// Anthropic Messages API.
    Anthropic,
}

impl ProviderKind {
    /// Parses a provider protocol name from an environment variable or flag.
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

/// Per-provider connection overrides under `[providers.<kind>]` in `config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderProfileLayer {
    /// Base URL for this provider protocol (must use `http://` or `https://`).
    pub base_url: Option<String>,
    /// Target model identifier for this provider.
    pub model: Option<String>,
    /// Optional API key for this provider (redacted in debug/display output).
    pub api_key: Option<SecretString>,
    /// Optional reasoning/thinking effort tier for this provider.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Partial configuration layer loaded from a config file or environment variables.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigLayer {
    /// Model protocol to use.
    pub provider: Option<ProviderKind>,
    /// Base URL for the model API (must use `http://` or `https://`).
    pub base_url: Option<String>,
    /// Target model identifier.
    pub model: Option<String>,
    /// Optional API key (redacted in debug/display output).
    pub api_key: Option<SecretString>,
    /// Request timeout in seconds.
    pub timeout_secs: Option<u64>,
    /// Maximum pre-stream retry attempts on transient HTTP or connection errors (`0` disables).
    pub max_retries: Option<u32>,
    /// Maximum response stream payload in bytes.
    pub max_response_bytes: Option<usize>,
    /// Default timeout in seconds for `bash` tool executions.
    pub bash_timeout_secs: Option<u64>,
    /// Maximum captured bytes per stdout/stderr stream for `bash` tool executions.
    pub bash_max_output_bytes: Option<usize>,
    /// Stable system prompt prefix for the session.
    pub system_prompt: Option<String>,
    /// Optional reasoning/thinking effort tier (unset by default for broad model compatibility).
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional context occupancy token threshold triggering automatic compaction (`None` disables).
    pub auto_compact_tokens: Option<u64>,
    /// Per-provider overrides keyed by [`ProviderKind`].
    #[serde(default)]
    pub providers: BTreeMap<ProviderKind, ProviderProfileLayer>,
}

/// Fully resolved per-provider connection profile retained for runtime hot switching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProviderProfile {
    /// Normalized base URL without trailing slash.
    pub base_url: String,
    /// Non-empty model identifier.
    pub model: String,
    /// Optional redacted API key.
    pub api_key: Option<SecretString>,
    /// Optional reasoning/thinking effort tier.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Validated, fully resolved runtime configuration for Oops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Model protocol to use.
    pub provider: ProviderKind,
    /// Normalized base URL without trailing slash.
    pub base_url: String,
    /// Non-empty model identifier.
    pub model: String,
    /// Optional redacted API key.
    pub api_key: Option<SecretString>,
    /// Request timeout in seconds (strictly positive).
    pub timeout_secs: u64,
    /// Maximum pre-stream retry attempts on transient HTTP or connection errors.
    pub max_retries: u32,
    /// Maximum response stream payload in bytes (strictly positive).
    pub max_response_bytes: usize,
    /// Default timeout in seconds for `bash` tool executions (strictly positive).
    pub bash_timeout_secs: u64,
    /// Maximum captured bytes per stdout/stderr stream for `bash` executions (strictly positive).
    pub bash_max_output_bytes: usize,
    /// Stable system prompt prefix for the session.
    pub system_prompt: String,
    /// Optional reasoning/thinking effort tier (`None` disables explicit thinking parameters).
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional context occupancy token threshold triggering automatic compaction (`None` disables).
    pub auto_compact_tokens: Option<u64>,
    /// Retained resolved profiles keyed by [`ProviderKind`] for in-place runtime hot switching.
    pub provider_profiles: BTreeMap<ProviderKind, ResolvedProviderProfile>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: ProviderKind::default(),
            base_url: DEFAULT_OPENAI_BASE_URL.to_string(),
            model: DEFAULT_OPENAI_MODEL.to_string(),
            api_key: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_retries: DEFAULT_MAX_RETRIES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            bash_timeout_secs: DEFAULT_BASH_TIMEOUT_SECS,
            bash_max_output_bytes: DEFAULT_BASH_MAX_OUTPUT_BYTES,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            reasoning_effort: None,
            auto_compact_tokens: None,
            provider_profiles: default_provider_profiles(),
        }
    }
}

fn default_provider_profile(kind: ProviderKind) -> ResolvedProviderProfile {
    match kind {
        ProviderKind::Anthropic => ResolvedProviderProfile {
            base_url: DEFAULT_ANTHROPIC_BASE_URL.to_string(),
            model: DEFAULT_ANTHROPIC_MODEL.to_string(),
            api_key: None,
            reasoning_effort: None,
        },
        ProviderKind::OpenaiChat | ProviderKind::OpenaiResponses => ResolvedProviderProfile {
            base_url: DEFAULT_OPENAI_BASE_URL.to_string(),
            model: DEFAULT_OPENAI_MODEL.to_string(),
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
    /// Merges ordered configuration layers (later layers override earlier ones)
    /// and validates all domain invariants.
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
        let mut base_url_overridden = false;
        let mut model_overridden = false;

        for layer in &layers {
            if let Some(base_url) = &layer.base_url {
                resolved.base_url = base_url.clone();
                base_url_overridden = true;
            }
            if let Some(model) = &layer.model {
                resolved.model = model.clone();
                model_overridden = true;
            }
            if let Some(api_key) = &layer.api_key {
                resolved.api_key = Some(api_key.clone());
            }
            if let Some(timeout_secs) = layer.timeout_secs {
                resolved.timeout_secs = timeout_secs;
            }
            if let Some(max_retries) = layer.max_retries {
                resolved.max_retries = max_retries;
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
                resolved.reasoning_effort = Some(reasoning_effort);
                for profile in resolved.provider_profiles.values_mut() {
                    profile.reasoning_effort = Some(reasoning_effort);
                }
            }
            if let Some(auto_compact_tokens) = layer.auto_compact_tokens {
                resolved.auto_compact_tokens = Some(auto_compact_tokens);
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
                if let Some(api_key) = &profile_layer.api_key {
                    entry.api_key = Some(api_key.clone());
                }
                if let Some(reasoning_effort) = profile_layer.reasoning_effort {
                    entry.reasoning_effort = Some(reasoning_effort);
                }
            }

            if let Some(profile) = layer.providers.get(&active_provider) {
                if let Some(base_url) = &profile.base_url {
                    resolved.base_url = base_url.clone();
                    base_url_overridden = true;
                }
                if let Some(model) = &profile.model {
                    resolved.model = model.clone();
                    model_overridden = true;
                }
                if let Some(api_key) = &profile.api_key {
                    resolved.api_key = Some(api_key.clone());
                }
                if let Some(reasoning_effort) = profile.reasoning_effort {
                    resolved.reasoning_effort = Some(reasoning_effort);
                }
            }
        }

        if resolved.provider == ProviderKind::Anthropic {
            if !base_url_overridden {
                resolved.base_url = DEFAULT_ANTHROPIC_BASE_URL.to_string();
            }
            if !model_overridden {
                resolved.model = DEFAULT_ANTHROPIC_MODEL.to_string();
            }
        }

        resolved.validate()?;
        resolved.provider_profiles.insert(
            resolved.provider,
            ResolvedProviderProfile {
                base_url: resolved.base_url.clone(),
                model: resolved.model.clone(),
                api_key: resolved.api_key.clone(),
                reasoning_effort: resolved.reasoning_effort,
            },
        );
        for profile in resolved.provider_profiles.values_mut() {
            let trimmed_url = profile.base_url.trim().trim_end_matches('/');
            if !trimmed_url.is_empty() {
                profile.base_url = trimmed_url.to_string();
            }
            let trimmed_model = profile.model.trim();
            if !trimmed_model.is_empty() {
                profile.model = trimmed_model.to_string();
            }
        }
        Ok(resolved)
    }

    /// Updates the active model identifier in place and keeps the active provider profile synced.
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

    /// Switches the active provider in place using retained multi-provider profiles and
    /// an optional explicit model override, validating all invariants atomically.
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
        next.api_key = profile.api_key;
        next.reasoning_effort = profile.reasoning_effort;
        next.validate()?;
        next.provider_profiles.insert(
            provider,
            ResolvedProviderProfile {
                base_url: next.base_url.clone(),
                model: next.model.clone(),
                api_key: next.api_key.clone(),
                reasoning_effort: next.reasoning_effort,
            },
        );
        *self = next;
        Ok(())
    }

    fn validate(&mut self) -> Result<(), ProtoError> {
        let trimmed_url = self.base_url.trim().trim_end_matches('/');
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
        self.base_url = trimmed_url.to_string();

        let trimmed_model = self.model.trim();
        if trimmed_model.is_empty() {
            return Err(ProtoError::InvalidConfig {
                field: "model",
                reason: "must not be empty",
            });
        }
        self.model = trimmed_model.to_string();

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

        Ok(())
    }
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

        // Default selects openai_chat profile
        let chat_cfg = Config::resolve([file_layer.clone()]).expect("resolve chat");
        assert_eq!(chat_cfg.provider, ProviderKind::OpenaiChat);
        assert_eq!(chat_cfg.model, "chat-model");
        assert_eq!(
            chat_cfg.api_key.as_ref().map(SecretString::expose),
            Some("sk-chat")
        );

        // Overriding provider in a later layer switches to the anthropic profile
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

        // Unknown key inside a provider profile must still be rejected
        let bad = toml::from_str::<ConfigLayer>(
            "[providers.anthropic]\nmodel = \"m\"\nunknown_field = true\n",
        );
        assert!(bad.is_err());

        // Selecting Anthropic without an explicit model uses Anthropic defaults.
        let ant_default = Config::resolve([ConfigLayer {
            provider: Some(ProviderKind::Anthropic),
            ..ConfigLayer::default()
        }])
        .expect("resolve anthropic defaults");
        assert_eq!(ant_default.base_url, DEFAULT_ANTHROPIC_BASE_URL);
        assert_eq!(ant_default.model, DEFAULT_ANTHROPIC_MODEL);
    }
}

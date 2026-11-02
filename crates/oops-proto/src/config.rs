use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::secret::SecretString;

pub const DEFAULT_MAX_TOKENS: u32 = 8192;
pub const DEFAULT_MAX_TURNS: usize = 50;
pub const DEFAULT_MAX_RETRIES: usize = 3;
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[default]
    Anthropic,
    #[serde(
        rename = "openai-responses",
        alias = "openai_responses",
        alias = "open-ai-responses"
    )]
    OpenAiResponses,
    #[serde(rename = "openai-chat", alias = "openai_chat", alias = "open-ai-chat")]
    OpenAiChat,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiChat => "openai-chat",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Ok(Self::Anthropic),
            "openai-responses" | "openai_responses" => Ok(Self::OpenAiResponses),
            "openai-chat" | "openai_chat" => Ok(Self::OpenAiChat),
            other => Err(format!(
                "invalid provider `{other}` (expected anthropic, openai-responses, or openai-chat)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingConfig {
    pub budget_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfile {
    #[serde(default)]
    pub provider: ProviderKind,
    #[serde(default)]
    pub base_url: Option<String>,
    pub model: String,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_context_window")]
    pub context_window: u64,
    #[serde(default)]
    pub thinking: Option<ThinkingConfig>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<SecretString>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub default_profile: Option<String>,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,
    #[serde(default)]
    pub profiles: BTreeMap<String, ModelProfile>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            default_profile: None,
            max_turns: DEFAULT_MAX_TURNS,
            max_retries: DEFAULT_MAX_RETRIES,
            profiles: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProviderConfig {
    pub profile_name: Option<String>,
    pub provider: ProviderKind,
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub context_window: u64,
    pub thinking: Option<ThinkingConfig>,
    pub api_key: SecretString,
    pub max_turns: usize,
    pub max_retries: usize,
}

const fn default_max_tokens() -> u32 {
    DEFAULT_MAX_TOKENS
}

const fn default_context_window() -> u64 {
    DEFAULT_CONTEXT_WINDOW
}

const fn default_max_turns() -> usize {
    DEFAULT_MAX_TURNS
}

const fn default_max_retries() -> usize {
    DEFAULT_MAX_RETRIES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::REDACTED;

    #[test]
    fn provider_kind_parse_display_and_serde_aliases() {
        assert_eq!(ProviderKind::default(), ProviderKind::Anthropic);
        assert_eq!(ProviderKind::Anthropic.to_string(), "anthropic");
        assert_eq!(
            ProviderKind::OpenAiResponses.to_string(),
            "openai-responses"
        );
        assert_eq!(ProviderKind::OpenAiChat.to_string(), "openai-chat");

        assert_eq!(
            ProviderKind::from_str(" ANTHROPIC ").unwrap(),
            ProviderKind::Anthropic
        );
        assert_eq!(
            ProviderKind::from_str("openai-responses").unwrap(),
            ProviderKind::OpenAiResponses
        );
        assert_eq!(
            ProviderKind::from_str("openai_responses").unwrap(),
            ProviderKind::OpenAiResponses
        );
        assert_eq!(
            ProviderKind::from_str("openai-chat").unwrap(),
            ProviderKind::OpenAiChat
        );
        assert_eq!(
            ProviderKind::from_str("openai_chat").unwrap(),
            ProviderKind::OpenAiChat
        );
        assert!(ProviderKind::from_str("gemini").is_err());

        assert_eq!(
            serde_json::from_str::<ProviderKind>("\"openai-responses\"").unwrap(),
            ProviderKind::OpenAiResponses
        );
        assert_eq!(
            serde_json::from_str::<ProviderKind>("\"openai_responses\"").unwrap(),
            ProviderKind::OpenAiResponses
        );
        assert_eq!(
            serde_json::from_str::<ProviderKind>("\"openai-chat\"").unwrap(),
            ProviderKind::OpenAiChat
        );
        assert_eq!(
            serde_json::from_str::<ProviderKind>("\"openai_chat\"").unwrap(),
            ProviderKind::OpenAiChat
        );
        assert_eq!(
            serde_json::to_string(&ProviderKind::OpenAiResponses).unwrap(),
            "\"openai-responses\""
        );
        assert_eq!(
            serde_json::to_string(&ProviderKind::OpenAiChat).unwrap(),
            "\"openai-chat\""
        );
    }

    #[test]
    fn app_config_and_model_profile_defaults_and_redaction() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.default_profile, None);
        assert_eq!(cfg.max_turns, DEFAULT_MAX_TURNS);
        assert_eq!(cfg.max_retries, DEFAULT_MAX_RETRIES);
        assert!(cfg.profiles.is_empty());

        let profile: ModelProfile = serde_json::from_str(
            r#"{"model":"claude-sonnet-4","api_key":"sk-secret","thinking":{"budget_tokens":2048}}"#,
        )
        .unwrap();
        assert_eq!(profile.provider, ProviderKind::Anthropic);
        assert_eq!(profile.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(profile.context_window, DEFAULT_CONTEXT_WINDOW);
        assert_eq!(
            profile.thinking,
            Some(ThinkingConfig {
                budget_tokens: 2048
            })
        );
        assert_eq!(profile.api_key.as_ref().unwrap().expose(), "sk-secret");

        let serialized = serde_json::to_string(&profile).unwrap();
        assert!(!serialized.contains("sk-secret"));
        assert!(serialized.contains(REDACTED));
    }
}

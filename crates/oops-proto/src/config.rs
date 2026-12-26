use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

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
#[serde(deny_unknown_fields)]
pub struct ThinkingConfig {
    pub budget_tokens: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn thinking_config_roundtrips_and_rejects_unknown_fields() {
        let cfg = ThinkingConfig {
            budget_tokens: 2048,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(serde_json::from_str::<ThinkingConfig>(&json).unwrap(), cfg);
        assert!(
            serde_json::from_str::<ThinkingConfig>(r#"{"budget_tokens":1024,"extra":true}"#)
                .is_err()
        );
    }
}

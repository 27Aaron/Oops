use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::id::ToolCallId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolUse {
        id: ToolCallId,
        name: String,
        input_json: String,
    },
    ToolResult {
        tool_use_id: ToolCallId,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::Assistant,
            content,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema_json: String,
}

/// 回合终止原因：统一序列化为字符串，未知值兜底保留为 `Unknown`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    MaxTurns,
    StopSequence,
    Cancelled,
    Unknown(String),
}

impl StopReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::MaxTokens => "max_tokens",
            Self::MaxTurns => "max_turns",
            Self::StopSequence => "stop_sequence",
            Self::Cancelled => "cancelled",
            Self::Unknown(raw) => raw.as_str(),
        }
    }
}

impl Serialize for StopReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for StopReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "end_turn" => Self::EndTurn,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "max_turns" => Self::MaxTurns,
            "stop_sequence" => Self::StopSequence,
            "cancelled" => Self::Cancelled,
            _ => Self::Unknown(raw),
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
}

impl TokenUsage {
    pub fn accumulate(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .saturating_add(other.cache_read_input_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .saturating_add(other.cache_creation_input_tokens);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_roundtrips_json() {
        let msg = Message::assistant(vec![
            ContentBlock::Thinking {
                text: "plan".into(),
                signature: Some("sig".into()),
            },
            ContentBlock::ToolUse {
                id: ToolCallId::from_index(1),
                name: "read".into(),
                input_json: r#"{"path":"README.md"}"#.into(),
            },
        ]);
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, msg);

        let user = Message::user_text("hello");
        assert_eq!(user.role, Role::User);
        let user_json = serde_json::to_string(&user).unwrap();
        assert_eq!(serde_json::from_str::<Message>(&user_json).unwrap(), user);
    }

    #[test]
    fn stop_reason_serializes_and_deserializes_as_plain_string() {
        let cases = [
            (StopReason::EndTurn, "\"end_turn\""),
            (StopReason::ToolUse, "\"tool_use\""),
            (StopReason::MaxTokens, "\"max_tokens\""),
            (StopReason::MaxTurns, "\"max_turns\""),
            (StopReason::StopSequence, "\"stop_sequence\""),
            (StopReason::Cancelled, "\"cancelled\""),
            (
                StopReason::Unknown("content_filter".into()),
                "\"content_filter\"",
            ),
        ];

        for (reason, expected_json) in cases {
            let json = serde_json::to_string(&reason).unwrap();
            assert_eq!(json, expected_json);
            let decoded: StopReason = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, reason);
        }

        let unknown: StopReason = serde_json::from_str("\"refusal\"").unwrap();
        assert_eq!(unknown, StopReason::Unknown("refusal".into()));
        assert_eq!(unknown.as_str(), "refusal");

        assert!(serde_json::from_str::<StopReason>(r#"{"unknown":"x"}"#).is_err());
        assert!(serde_json::from_str::<StopReason>("42").is_err());
    }

    #[test]
    fn token_usage_accumulate_saturates_on_overflow() {
        let mut usage = TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_input_tokens: 10,
            cache_creation_input_tokens: 5,
        };
        usage.accumulate(TokenUsage {
            input_tokens: 25,
            output_tokens: 75,
            cache_read_input_tokens: 20,
            cache_creation_input_tokens: 15,
        });
        assert_eq!(
            usage,
            TokenUsage {
                input_tokens: 125,
                output_tokens: 125,
                cache_read_input_tokens: 30,
                cache_creation_input_tokens: 20,
            }
        );

        usage.accumulate(TokenUsage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cache_read_input_tokens: u64::MAX,
            cache_creation_input_tokens: u64::MAX,
        });
        assert_eq!(
            usage,
            TokenUsage {
                input_tokens: u64::MAX,
                output_tokens: u64::MAX,
                cache_read_input_tokens: u64::MAX,
                cache_creation_input_tokens: u64::MAX,
            }
        );
    }

    #[test]
    fn content_block_optional_fields_default_on_deserialize() {
        let thinking: ContentBlock =
            serde_json::from_str(r#"{"type":"thinking","text":"hmm"}"#).unwrap();
        assert_eq!(
            thinking,
            ContentBlock::Thinking {
                text: "hmm".into(),
                signature: None,
            }
        );
        assert!(
            !serde_json::to_string(&thinking)
                .unwrap()
                .contains("signature")
        );

        let tool_result: ContentBlock =
            serde_json::from_str(r#"{"type":"tool_result","tool_use_id":"c1","content":"ok"}"#)
                .unwrap();
        assert_eq!(
            tool_result,
            ContentBlock::ToolResult {
                tool_use_id: ToolCallId::parse("c1").unwrap(),
                content: "ok".into(),
                is_error: false,
            }
        );

        let spec = ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema_json: r#"{"type":"object"}"#.into(),
        };
        let encoded = serde_json::to_string(&spec).unwrap();
        assert_eq!(serde_json::from_str::<ToolSpec>(&encoded).unwrap(), spec);
    }
}

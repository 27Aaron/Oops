use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    EntryId, ProviderKind, ReasoningEffort, RewindScope, SessionId, TodoItem, TokenUsage,
    ToolCallId, TurnId,
};

/// Lightweight metadata summary for a persisted session journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSummary {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_epoch_secs: Option<u64>,
    pub updated_at_epoch_secs: u64,
    pub completed_turns: usize,
    /// Sanitized single-line preview of the first user prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments_json: String,
}

/// Ordered extended-thinking block persisted in a session journal and replayed to providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ThinkingBlock {
    Thinking {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    Redacted {
        data: String,
    },
}

/// Current JSONL session journal record schema version.
pub const JOURNAL_SCHEMA_VERSION: u32 = 1;

const fn default_journal_version() -> u32 {
    JOURNAL_SCHEMA_VERSION
}

/// Append-only JSONL node in a session journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalEntry {
    #[serde(default = "default_journal_version")]
    pub version: u32,
    pub id: EntryId,
    /// `None` only for the root session entry.
    pub parent_id: Option<EntryId>,
    pub payload: JournalPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JournalPayload {
    SessionCreated {
        session_id: SessionId,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<ProviderKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at_epoch_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<SessionId>,
    },
    /// Persisted before the turn begins executing.
    UserMessage {
        turn_id: TurnId,
        content: String,
        /// True when runtime `@path` pre-injection expanded the outbound user prompt beyond raw `content`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mentions_expanded: bool,
    },
    /// Persisted before continuing with tools or completing the turn.
    AssistantMessage {
        turn_id: TurnId,
        content: String,
        /// Ordered thinking and redacted thinking blocks preserved for signed provider replay.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thinking_blocks: Vec<ThinkingBlock>,
        #[serde(default)]
        tool_calls: Vec<RecordedToolCall>,
    },
    ToolResult {
        turn_id: TurnId,
        tool_call_id: ToolCallId,
        tool_name: String,
        ok: bool,
        output: String,
    },
    TurnCompleted {
        turn_id: TurnId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },
    TurnFailed {
        turn_id: TurnId,
        reason: String,
    },
    ConfigChanged {
        provider: ProviderKind,
        model: String,
    },
    /// Appended when the user changes reasoning effort in place (`None` means `off`).
    ReasoningEffortChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<ReasoningEffort>,
    },
    /// Appended without mutating prior entries; `summary` anchors outbound model context and `preserved_turn_ids` remain verbatim.
    ContextCompacted {
        summary: String,
        #[serde(default)]
        preserved_turn_ids: Vec<TurnId>,
    },
    /// Appended after a user-initiated local shell command completes and before emitting completion.
    LocalShell {
        command: String,
        ok: bool,
        output: String,
    },
    /// Appended when a session rewinds conversation and/or files to a prior checkpoint turn.
    SessionRewound {
        target_turn_id: TurnId,
        scope: RewindScope,
    },
    /// Appended when the structured task list is updated via `todo_write`.
    TodoListUpdated {
        items: Vec<TodoItem>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum RawJournalPayload {
    SessionCreated {
        session_id: SessionId,
        model: String,
        #[serde(default)]
        provider: Option<ProviderKind>,
        #[serde(default)]
        workspace_root: Option<String>,
        #[serde(default)]
        created_at_epoch_secs: Option<u64>,
        #[serde(default)]
        parent_session_id: Option<SessionId>,
    },
    UserMessage {
        turn_id: TurnId,
        content: String,
        #[serde(default)]
        mentions_expanded: bool,
    },
    AssistantMessage {
        turn_id: TurnId,
        content: String,
        #[serde(default)]
        thinking_blocks: Vec<ThinkingBlock>,
        #[serde(default)]
        thinking: Option<String>,
        #[serde(default)]
        thinking_signature: Option<String>,
        #[serde(default)]
        redacted_thinking: Vec<String>,
        #[serde(default)]
        tool_calls: Vec<RecordedToolCall>,
    },
    ToolResult {
        turn_id: TurnId,
        tool_call_id: ToolCallId,
        tool_name: String,
        ok: bool,
        output: String,
    },
    TurnCompleted {
        turn_id: TurnId,
        #[serde(default)]
        usage: Option<TokenUsage>,
    },
    TurnFailed {
        turn_id: TurnId,
        reason: String,
    },
    ConfigChanged {
        provider: ProviderKind,
        model: String,
    },
    ReasoningEffortChanged {
        #[serde(default)]
        effort: Option<ReasoningEffort>,
    },
    ContextCompacted {
        summary: String,
        #[serde(default)]
        preserved_turn_ids: Vec<TurnId>,
    },
    LocalShell {
        command: String,
        ok: bool,
        output: String,
    },
    SessionRewound {
        target_turn_id: TurnId,
        scope: RewindScope,
    },
    TodoListUpdated {
        items: Vec<TodoItem>,
    },
}

impl From<RawJournalPayload> for JournalPayload {
    fn from(raw: RawJournalPayload) -> Self {
        match raw {
            RawJournalPayload::SessionCreated {
                session_id,
                model,
                provider,
                workspace_root,
                created_at_epoch_secs,
                parent_session_id,
            } => Self::SessionCreated {
                session_id,
                model,
                provider,
                workspace_root,
                created_at_epoch_secs,
                parent_session_id,
            },
            RawJournalPayload::UserMessage {
                turn_id,
                content,
                mentions_expanded,
            } => Self::UserMessage {
                turn_id,
                content,
                mentions_expanded,
            },
            RawJournalPayload::AssistantMessage {
                turn_id,
                content,
                thinking_blocks,
                thinking,
                thinking_signature,
                redacted_thinking,
                tool_calls,
            } => {
                let resolved_blocks = if !thinking_blocks.is_empty() {
                    thinking_blocks
                } else {
                    let mut migrated = Vec::new();
                    let text = thinking.unwrap_or_default();
                    let sig = thinking_signature.filter(|s| !s.is_empty());
                    if !text.is_empty() || sig.is_some() {
                        migrated.push(ThinkingBlock::Thinking {
                            text,
                            signature: sig,
                        });
                    }
                    for data in redacted_thinking {
                        if !data.is_empty() {
                            migrated.push(ThinkingBlock::Redacted { data });
                        }
                    }
                    migrated
                };
                Self::AssistantMessage {
                    turn_id,
                    content,
                    thinking_blocks: resolved_blocks,
                    tool_calls,
                }
            }
            RawJournalPayload::ToolResult {
                turn_id,
                tool_call_id,
                tool_name,
                ok,
                output,
            } => Self::ToolResult {
                turn_id,
                tool_call_id,
                tool_name,
                ok,
                output,
            },
            RawJournalPayload::TurnCompleted { turn_id, usage } => {
                Self::TurnCompleted { turn_id, usage }
            }
            RawJournalPayload::TurnFailed { turn_id, reason } => {
                Self::TurnFailed { turn_id, reason }
            }
            RawJournalPayload::ConfigChanged { provider, model } => {
                Self::ConfigChanged { provider, model }
            }
            RawJournalPayload::ReasoningEffortChanged { effort } => {
                Self::ReasoningEffortChanged { effort }
            }
            RawJournalPayload::ContextCompacted {
                summary,
                preserved_turn_ids,
            } => Self::ContextCompacted {
                summary,
                preserved_turn_ids,
            },
            RawJournalPayload::LocalShell {
                command,
                ok,
                output,
            } => Self::LocalShell {
                command,
                ok,
                output,
            },
            RawJournalPayload::SessionRewound {
                target_turn_id,
                scope,
            } => Self::SessionRewound {
                target_turn_id,
                scope,
            },
            RawJournalPayload::TodoListUpdated { items } => Self::TodoListUpdated { items },
        }
    }
}

impl<'de> Deserialize<'de> for JournalPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        RawJournalPayload::deserialize(deserializer).map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_entry_round_trips_with_explicit_type_tag() {
        let entry = JournalEntry {
            version: JOURNAL_SCHEMA_VERSION,
            id: EntryId::parse("entry-2").expect("valid entry id"),
            parent_id: Some(EntryId::parse("entry-1").expect("valid parent id")),
            payload: JournalPayload::AssistantMessage {
                turn_id: TurnId::parse("turn-1").expect("valid turn id"),
                content: String::new(),
                thinking_blocks: vec![
                    ThinkingBlock::Redacted {
                        data: "opaque_1".to_string(),
                    },
                    ThinkingBlock::Thinking {
                        text: "step by step".to_string(),
                        signature: Some("sig_abc".to_string()),
                    },
                ],
                tool_calls: vec![RecordedToolCall {
                    id: ToolCallId::parse("call-1").expect("valid call id"),
                    name: "read".to_string(),
                    arguments_json: r#"{"path":"README.md"}"#.to_string(),
                }],
            },
        };

        let json = serde_json::to_string(&entry).expect("serialize journal entry");
        assert!(json.contains("\"version\":1"));
        assert!(json.contains("\"parent_id\":\"entry-1\""));
        assert!(json.contains("\"type\":\"assistant_message\""));
        assert!(json.contains("\"thinking_blocks\""));

        let decoded: JournalEntry = serde_json::from_str(&json).expect("deserialize journal entry");
        assert_eq!(decoded, entry);

        let local_shell = JournalEntry {
            version: JOURNAL_SCHEMA_VERSION,
            id: EntryId::parse("entry-3").expect("valid entry id"),
            parent_id: Some(EntryId::parse("entry-2").expect("valid parent id")),
            payload: JournalPayload::LocalShell {
                command: "git status --short".to_string(),
                ok: true,
                output: "exit_code: 0\n--- stdout ---\nM Cargo.toml\n".to_string(),
            },
        };
        let ls_json = serde_json::to_string(&local_shell).expect("serialize local shell entry");
        assert!(ls_json.contains("\"type\":\"local_shell\""));
        assert_eq!(
            serde_json::from_str::<JournalEntry>(&ls_json).expect("deserialize local shell entry"),
            local_shell
        );
    }

    #[test]
    fn assistant_message_without_tool_calls_remains_backwards_compatible() {
        let legacy_root = r#"{"id":"e1","parent_id":null,"payload":{"type":"session_created","session_id":"s1","model":"gpt-4o-mini"}}"#;
        let decoded_root: JournalEntry =
            serde_json::from_str(legacy_root).expect("deserialize legacy session_created");
        assert!(matches!(
            decoded_root.payload,
            JournalPayload::SessionCreated {
                provider: None,
                workspace_root: None,
                created_at_epoch_secs: None,
                ..
            }
        ));

        let legacy = r#"{"id":"e2","parent_id":"e1","payload":{"type":"assistant_message","turn_id":"t1","content":"hi"}}"#;
        let decoded: JournalEntry =
            serde_json::from_str(legacy).expect("deserialize legacy assistant_message");
        assert!(matches!(
            decoded.payload,
            JournalPayload::AssistantMessage {
                thinking_blocks,
                tool_calls,
                ..
            } if tool_calls.is_empty() && thinking_blocks.is_empty()
        ));

        let legacy_flat_thinking = r#"{"id":"e3","parent_id":"e2","payload":{"type":"assistant_message","turn_id":"t1","content":"done","thinking":"plan first","thinking_signature":"sig-legacy","redacted_thinking":["blob-a","blob-b"],"tool_calls":[]}}"#;
        let decoded_flat: JournalEntry = serde_json::from_str(legacy_flat_thinking)
            .expect("deserialize legacy flat thinking fields");
        assert_eq!(
            decoded_flat.payload,
            JournalPayload::AssistantMessage {
                turn_id: TurnId::parse("t1").expect("turn id"),
                content: "done".to_string(),
                thinking_blocks: vec![
                    ThinkingBlock::Thinking {
                        text: "plan first".to_string(),
                        signature: Some("sig-legacy".to_string()),
                    },
                    ThinkingBlock::Redacted {
                        data: "blob-a".to_string(),
                    },
                    ThinkingBlock::Redacted {
                        data: "blob-b".to_string(),
                    },
                ],
                tool_calls: Vec::new(),
            }
        );
        let legacy_empty_signed = r#"{"id":"e4","parent_id":"e3","payload":{"type":"assistant_message","turn_id":"t1","content":"","thinking_signature":"sig-only","tool_calls":[]}}"#;
        let decoded_empty: JournalEntry = serde_json::from_str(legacy_empty_signed)
            .expect("deserialize legacy signed empty thinking");
        assert_eq!(
            decoded_empty.payload,
            JournalPayload::AssistantMessage {
                turn_id: TurnId::parse("t1").expect("turn id"),
                content: String::new(),
                thinking_blocks: vec![ThinkingBlock::Thinking {
                    text: String::new(),
                    signature: Some("sig-only".to_string()),
                }],
                tool_calls: Vec::new(),
            }
        );
        let legacy_user = r#"{"id":"e5","parent_id":"e4","payload":{"type":"user_message","turn_id":"t2","content":"plain"}}"#;
        let decoded_user: JournalEntry =
            serde_json::from_str(legacy_user).expect("deserialize legacy user_message");
        assert_eq!(
            decoded_user.payload,
            JournalPayload::UserMessage {
                turn_id: TurnId::parse("t2").expect("turn id"),
                content: "plain".to_string(),
                mentions_expanded: false,
            }
        );
        let serialized_plain = serde_json::to_string(&decoded_user).expect("serialize plain user");
        assert!(!serialized_plain.contains("mentions_expanded"));

        let expanded_user = JournalEntry {
            version: JOURNAL_SCHEMA_VERSION,
            id: EntryId::parse("e6").expect("id"),
            parent_id: Some(EntryId::parse("e5").expect("parent")),
            payload: JournalPayload::UserMessage {
                turn_id: TurnId::parse("t3").expect("turn id"),
                content: "check @README.md".to_string(),
                mentions_expanded: true,
            },
        };
        let serialized_expanded =
            serde_json::to_string(&expanded_user).expect("serialize expanded user");
        assert!(serialized_expanded.contains("\"mentions_expanded\":true"));
        assert_eq!(
            serde_json::from_str::<JournalEntry>(&serialized_expanded)
                .expect("round-trip expanded user"),
            expanded_user
        );
    }

    #[test]
    fn journal_entry_rejects_unknown_fields() {
        let raw = r#"{"id":"e1","parent_id":null,"payload":{"type":"turn_completed","turn_id":"t1"},"extra":1}"#;
        assert!(serde_json::from_str::<JournalEntry>(raw).is_err());

        let raw_payload = r#"{"id":"e1","parent_id":null,"payload":{"type":"turn_completed","turn_id":"t1","extra":1}}"#;
        assert!(serde_json::from_str::<JournalEntry>(raw_payload).is_err());

        let raw_block = r#"{"id":"e1","parent_id":null,"payload":{"type":"assistant_message","turn_id":"t1","content":"x","thinking_blocks":[{"type":"thinking","text":"t","extra":1}]}}"#;
        assert!(serde_json::from_str::<JournalEntry>(raw_block).is_err());
    }
}

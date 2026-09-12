use serde::{Deserialize, Serialize};

use crate::{EntryId, ProviderKind, SessionId, ToolCallId, TurnId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments_json: String,
}

/// Append-only JSONL node in a session journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalEntry {
    pub id: EntryId,
    /// `None` only for the root session entry.
    pub parent_id: Option<EntryId>,
    pub payload: JournalPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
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
    },
    /// Persisted before the turn begins executing.
    UserMessage {
        turn_id: TurnId,
        content: String,
    },
    /// Persisted before continuing with tools or completing the turn.
    AssistantMessage {
        turn_id: TurnId,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        /// Provider cryptographic signature authenticating `thinking` for replay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking_signature: Option<String>,
        /// Opaque redacted thinking blocks preserved for signed provider replay.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    },
    TurnFailed {
        turn_id: TurnId,
        reason: String,
    },
    ConfigChanged {
        provider: ProviderKind,
        model: String,
    },
    /// Appended without mutating prior entries; `summary` anchors outbound model context and `preserved_turn_ids` remain verbatim.
    ContextCompacted {
        summary: String,
        #[serde(default)]
        preserved_turn_ids: Vec<TurnId>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_entry_round_trips_with_explicit_type_tag() {
        let entry = JournalEntry {
            id: EntryId::parse("entry-2").expect("valid entry id"),
            parent_id: Some(EntryId::parse("entry-1").expect("valid parent id")),
            payload: JournalPayload::AssistantMessage {
                turn_id: TurnId::parse("turn-1").expect("valid turn id"),
                content: String::new(),
                thinking: Some("step by step".to_string()),
                thinking_signature: Some("sig_abc".to_string()),
                redacted_thinking: vec!["opaque_1".to_string()],
                tool_calls: vec![RecordedToolCall {
                    id: ToolCallId::parse("call-1").expect("valid call id"),
                    name: "read".to_string(),
                    arguments_json: r#"{"path":"README.md"}"#.to_string(),
                }],
            },
        };

        let json = serde_json::to_string(&entry).expect("serialize journal entry");
        assert!(json.contains("\"parent_id\":\"entry-1\""));
        assert!(json.contains("\"type\":\"assistant_message\""));

        let decoded: JournalEntry = serde_json::from_str(&json).expect("deserialize journal entry");
        assert_eq!(decoded, entry);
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
                thinking: None,
                thinking_signature: None,
                redacted_thinking,
                tool_calls,
                ..
            } if tool_calls.is_empty() && redacted_thinking.is_empty()
        ));
    }

    #[test]
    fn journal_entry_rejects_unknown_fields() {
        let raw = r#"{"id":"e1","parent_id":null,"payload":{"type":"turn_completed","turn_id":"t1"},"extra":1}"#;
        assert!(serde_json::from_str::<JournalEntry>(raw).is_err());

        let raw_payload = r#"{"id":"e1","parent_id":null,"payload":{"type":"turn_completed","turn_id":"t1","extra":1}}"#;
        assert!(serde_json::from_str::<JournalEntry>(raw_payload).is_err());
    }
}

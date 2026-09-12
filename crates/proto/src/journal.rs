use serde::{Deserialize, Serialize};

use crate::{EntryId, ProviderKind, SessionId, ToolCallId, TurnId};

/// Durable tool call record stored inside an assistant journal entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedToolCall {
    /// Identifier assigned to the tool call by the provider.
    pub id: ToolCallId,
    /// Stable tool name requested by the model.
    pub name: String,
    /// Raw JSON arguments string supplied by the model.
    pub arguments_json: String,
}

/// Durable append-only JSONL record representing a node in a session journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalEntry {
    /// Unique identifier for this journal node.
    pub id: EntryId,
    /// Parent node identifier (`None` only for the root session entry).
    pub parent_id: Option<EntryId>,
    /// Typed event payload recorded at this node.
    pub payload: JournalPayload,
}

/// Typed durable payloads persisted inside a [`JournalEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum JournalPayload {
    /// Root record written when a session journal is initialized.
    SessionCreated {
        /// Identifier of the session owning this journal.
        session_id: SessionId,
        /// Configured model identifier at session creation.
        model: String,
        /// Optional provider protocol active when the session was created.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<ProviderKind>,
        /// Optional canonicalized workspace root path associated with this session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_root: Option<String>,
        /// Optional Unix epoch timestamp (seconds) when the session was created.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at_epoch_secs: Option<u64>,
    },
    /// User prompt persisted before the turn begins executing.
    UserMessage {
        /// Identifier of the turn started by this prompt.
        turn_id: TurnId,
        /// Prompt text submitted by the user.
        content: String,
    },
    /// Assistant step output (text, optional thinking/signatures, and/or tool calls)
    /// persisted before continuing or completing.
    AssistantMessage {
        /// Identifier of the turn that produced this response.
        turn_id: TurnId,
        /// Accumulated assistant text for this model step.
        content: String,
        /// Optional reasoning/thinking text emitted during this model step.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        /// Optional provider cryptographic signature authenticating `thinking` for replay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking_signature: Option<String>,
        /// Optional opaque redacted thinking payloads required for signed provider replay.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        redacted_thinking: Vec<String>,
        /// Tool calls requested by the assistant in this step.
        #[serde(default)]
        tool_calls: Vec<RecordedToolCall>,
    },
    /// Result of executing (or rejecting/denying) a tool call.
    ToolResult {
        /// Identifier of the active turn.
        turn_id: TurnId,
        /// Identifier matching the originating [`RecordedToolCall`].
        tool_call_id: ToolCallId,
        /// Name of the tool that was invoked.
        tool_name: String,
        /// Whether the tool succeeded.
        ok: bool,
        /// Bounded textual result returned to the model.
        output: String,
    },
    /// Durable marker indicating a turn completed cleanly.
    TurnCompleted {
        /// Identifier of the completed turn.
        turn_id: TurnId,
    },
    /// Durable marker indicating a turn failed or was cancelled.
    TurnFailed {
        /// Identifier of the failed turn.
        turn_id: TurnId,
        /// Sanitized failure reason (never containing secret material).
        reason: String,
    },
    /// Durable marker recording an in-place provider or model change within the session.
    ConfigChanged {
        /// Provider protocol active from this point forward.
        provider: ProviderKind,
        /// Model identifier active from this point forward.
        model: String,
    },
    /// Durable marker recording context compaction without mutating prior journal entries.
    ContextCompacted {
        /// Structured conversation summary replacing older turns in outbound model context.
        summary: String,
        /// Completed turn identifiers retained verbatim after the summary.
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

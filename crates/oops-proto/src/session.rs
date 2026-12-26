use serde::{Deserialize, Serialize};

use crate::id::{EntryId, SessionId};
use crate::message::{Message, Role};

pub const SESSION_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchNode {
    pub id: EntryId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<EntryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    pub preview: String,
    pub is_head: bool,
    pub is_compaction: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHeader {
    pub schema_version: u32,
    pub session_id: SessionId,
    pub cwd: String,
    pub model: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    Message {
        message: Message,
    },
    Compaction {
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept_from_entry_id: Option<EntryId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: EntryId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<EntryId>,
    pub timestamp_ms: u64,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum JournalRecord {
    Header(SessionHeader),
    Entry(SessionEntry),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_records_and_branch_node_roundtrip_json() {
        let header = JournalRecord::Header(SessionHeader {
            schema_version: SESSION_SCHEMA_VERSION,
            session_id: SessionId::parse("sess-100-1").unwrap(),
            cwd: "/workspace".into(),
            model: "claude-sonnet-4".into(),
            created_at_ms: 1_700_000_000_000,
        });
        let header_json = serde_json::to_string(&header).unwrap();
        assert!(header_json.contains("\"record\":\"header\""));
        assert_eq!(
            serde_json::from_str::<JournalRecord>(&header_json).unwrap(),
            header
        );

        let msg_entry = JournalRecord::Entry(SessionEntry {
            id: EntryId::parse("e1").unwrap(),
            parent_id: None,
            timestamp_ms: 1_700_000_000_100,
            kind: EntryKind::Message {
                message: Message::user_text("hello"),
            },
        });
        let msg_json = serde_json::to_string(&msg_entry).unwrap();
        assert!(msg_json.contains("\"record\":\"entry\""));
        assert!(!msg_json.contains("parent_id"));
        assert_eq!(
            serde_json::from_str::<JournalRecord>(&msg_json).unwrap(),
            msg_entry
        );

        let compact_entry = JournalRecord::Entry(SessionEntry {
            id: EntryId::parse("e2").unwrap(),
            parent_id: Some(EntryId::parse("e1").unwrap()),
            timestamp_ms: 1_700_000_000_200,
            kind: EntryKind::Compaction {
                summary: "short summary".into(),
                kept_from_entry_id: Some(EntryId::parse("e1").unwrap()),
            },
        });
        let compact_json = serde_json::to_string(&compact_entry).unwrap();
        assert_eq!(
            serde_json::from_str::<JournalRecord>(&compact_json).unwrap(),
            compact_entry
        );

        let node = BranchNode {
            id: EntryId::parse("e2").unwrap(),
            parent_id: Some(EntryId::parse("e1").unwrap()),
            role: Some(Role::Assistant),
            preview: "summary".into(),
            is_head: true,
            is_compaction: true,
        };
        let node_json = serde_json::to_string(&node).unwrap();
        assert_eq!(
            serde_json::from_str::<BranchNode>(&node_json).unwrap(),
            node
        );
    }

    #[test]
    fn session_header_rejects_unsafe_session_id() {
        let bad = r#"{"record":"header","schema_version":1,"session_id":"../pwn","cwd":"/","model":"m","created_at_ms":1}"#;
        assert!(serde_json::from_str::<JournalRecord>(bad).is_err());
    }
}

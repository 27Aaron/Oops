use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

fn validate_non_empty(raw: &str, kind: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err(format!("{kind} must not be empty"));
    }
    Ok(())
}

/// 仅允许安全文件名字符，防止 `SessionId` 在持久化路径中产生目录穿越或注入控制字符。
fn validate_session_id(raw: &str, kind: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err(format!("{kind} must not be empty"));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "{kind} contains invalid characters (allowed: ASCII letters, digits, '-', '_')"
        ));
    }
    Ok(())
}

macro_rules! string_id {
    ($name:ident, $validator:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn parse(value: impl Into<String>) -> Result<Self, String> {
                let raw = value.into();
                $validator(&raw, stringify!($name))?;
                Ok(Self(raw))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(raw).map_err(serde::de::Error::custom)
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl TryFrom<String> for $name {
            type Error = String;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = String;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::parse(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(SessionId, validate_session_id);
string_id!(TurnId, validate_non_empty);
string_id!(EntryId, validate_non_empty);
string_id!(ToolCallId, validate_non_empty);

impl SessionId {
    pub fn from_parts(now_ms: u64, pid: u32, seq: u64) -> Self {
        Self(format!("sess-{now_ms}-{pid}-{seq}"))
    }
}

impl TurnId {
    pub fn from_seq(seq: u64) -> Self {
        Self(format!("turn-{seq}"))
    }
}

impl EntryId {
    pub fn from_seq(seq: u64) -> Self {
        Self(format!("e-{seq}"))
    }
}

impl ToolCallId {
    pub fn from_index(index: usize) -> Self {
        Self(format!("call_{index}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_roundtrip_and_display() {
        let sess = SessionId::try_from("sess-123_abc").unwrap();
        assert_eq!(sess.as_str(), "sess-123_abc");
        assert_eq!(sess.to_string(), "sess-123_abc");
        let encoded = serde_json::to_string(&sess).unwrap();
        assert_eq!(encoded, "\"sess-123_abc\"");
        assert_eq!(serde_json::from_str::<SessionId>(&encoded).unwrap(), sess);

        let generated = SessionId::from_parts(1700, 42, 1);
        assert_eq!(generated.as_str(), "sess-1700-42-1");

        let turn = TurnId::try_from("turn-1".to_owned()).unwrap();
        assert_eq!(turn, TurnId::from_seq(1));
        assert_eq!(
            serde_json::from_str::<TurnId>(&serde_json::to_string(&turn).unwrap()).unwrap(),
            turn
        );
        let entry = EntryId::parse("e-1").unwrap();
        assert_eq!(entry, EntryId::from_seq(1));
        assert_eq!(
            serde_json::from_str::<EntryId>(&serde_json::to_string(&entry).unwrap()).unwrap(),
            entry
        );
        let call = ToolCallId::parse("call_1").unwrap();
        assert_eq!(call, ToolCallId::from_index(1));
        assert_eq!(
            serde_json::from_str::<ToolCallId>(&serde_json::to_string(&call).unwrap()).unwrap(),
            call
        );
    }

    #[test]
    fn ids_reject_empty_and_whitespace_across_parse_and_deserialize() {
        for raw in ["", "   ", "\t\n"] {
            assert!(SessionId::parse(raw).is_err());
            assert!(TurnId::parse(raw).is_err());
            assert!(EntryId::parse(raw).is_err());
            assert!(ToolCallId::parse(raw).is_err());
            assert!(raw.parse::<SessionId>().is_err());
            assert!(raw.parse::<ToolCallId>().is_err());

            let json = serde_json::to_string(raw).unwrap();
            assert!(serde_json::from_str::<SessionId>(&json).is_err());
            assert!(serde_json::from_str::<TurnId>(&json).is_err());
            assert!(serde_json::from_str::<EntryId>(&json).is_err());
            assert!(serde_json::from_str::<ToolCallId>(&json).is_err());
        }
    }

    #[test]
    fn session_id_rejects_unsafe_characters_across_parse_and_deserialize() {
        let invalid = [
            "../escape",
            "a/b",
            "a\\b",
            "sess..1",
            "sess 1",
            "sess\n1",
            "sess\u{0000}1",
            "会话1",
        ];
        for raw in invalid {
            assert!(
                SessionId::parse(raw).is_err(),
                "expected SessionId::parse to reject {raw:?}"
            );
            let json = serde_json::to_string(raw).unwrap();
            assert!(
                serde_json::from_str::<SessionId>(&json).is_err(),
                "expected SessionId::deserialize to reject {json}"
            );
        }
    }
}

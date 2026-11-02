use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

fn validate_non_empty(raw: &str, kind: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err(format!("{kind} must not be empty"));
    }
    Ok(())
}

/// 仅允许安全文件名字符，防止 `SessionId` 在持久化路径中产生穿越或控制字符注入。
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
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                $validator(&raw, stringify!($name)).map_err(serde::de::Error::custom)?;
                Ok(Self(raw))
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_roundtrip_and_display() {
        let sess = SessionId::from("sess-123_abc");
        assert_eq!(sess.as_str(), "sess-123_abc");
        assert_eq!(sess.to_string(), "sess-123_abc");
        let encoded = serde_json::to_string(&sess).unwrap();
        assert_eq!(encoded, "\"sess-123_abc\"");
        assert_eq!(serde_json::from_str::<SessionId>(&encoded).unwrap(), sess);

        let turn = TurnId::from("turn-1".to_owned());
        assert_eq!(
            serde_json::from_str::<TurnId>(&serde_json::to_string(&turn).unwrap()).unwrap(),
            turn
        );
        let entry = EntryId::new("e1");
        assert_eq!(
            serde_json::from_str::<EntryId>(&serde_json::to_string(&entry).unwrap()).unwrap(),
            entry
        );
        let call = ToolCallId::new("call_1");
        assert_eq!(
            serde_json::from_str::<ToolCallId>(&serde_json::to_string(&call).unwrap()).unwrap(),
            call
        );
    }

    #[test]
    fn ids_reject_empty_and_whitespace_on_deserialize() {
        for raw in ["\"\"", "\"   \"", "\"\\t\\n\""] {
            assert!(serde_json::from_str::<SessionId>(raw).is_err());
            assert!(serde_json::from_str::<TurnId>(raw).is_err());
            assert!(serde_json::from_str::<EntryId>(raw).is_err());
            assert!(serde_json::from_str::<ToolCallId>(raw).is_err());
        }
    }

    #[test]
    fn session_id_rejects_unsafe_characters_on_deserialize() {
        let invalid = [
            "\"../escape\"",
            "\"a/b\"",
            "\"a\\\\b\"",
            "\"sess..1\"",
            "\"sess 1\"",
            "\"sess\\n1\"",
            "\"sess\\u00001\"",
            "\"会话1\"",
        ];
        for raw in invalid {
            assert!(
                serde_json::from_str::<SessionId>(raw).is_err(),
                "expected SessionId to reject {raw}"
            );
        }
    }
}

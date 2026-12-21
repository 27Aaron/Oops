use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::ProtoError;

fn validate_id(kind: &'static str, value: String) -> Result<String, ProtoError> {
    if value.is_empty()
        || matches!(value.as_str(), "." | "..")
        || value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(ProtoError::InvalidId { kind });
    }
    Ok(value)
}

macro_rules! define_id {
    ($name:ident, $kind:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Generates a random UUID v4 identifier.
            #[must_use]
            pub fn generate() -> Self {
                Self(Uuid::new_v4().to_string())
            }

            /// Rejects empty strings, `.`/`..`, whitespace, control characters, and path separators.
            pub fn parse(value: impl Into<String>) -> Result<Self, ProtoError> {
                validate_id($kind, value.into()).map(Self)
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let raw = String::deserialize(deserializer)?;
                Self::parse(raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

define_id!(
    SessionId,
    "session",
    "Unique identifier for an Oops session."
);
define_id!(
    TurnId,
    "turn",
    "Unique identifier for a single user prompt turn."
);
define_id!(
    ToolCallId,
    "tool_call",
    "Unique identifier for a single tool invocation."
);
define_id!(
    EntryId,
    "entry",
    "Unique identifier for a durable journal entry node."
);

impl From<&EntryId> for TurnId {
    fn from(entry_id: &EntryId) -> Self {
        Self(entry_id.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rejects_empty_whitespace_control_and_path_separator_ids() {
        for invalid in [
            "",
            ".",
            "..",
            "turn 1",
            "\t",
            "../escape",
            "a/b",
            "a\\b",
            "bad\x1bid",
            "null\0byte",
        ] {
            assert_eq!(
                SessionId::parse(invalid),
                Err(ProtoError::InvalidId { kind: "session" }),
                "expected invalid session id for {invalid:?}"
            );
        }
        assert_eq!(
            TurnId::parse("turn 1"),
            Err(ProtoError::InvalidId { kind: "turn" })
        );
        assert_eq!(
            ToolCallId::parse("\t"),
            Err(ProtoError::InvalidId { kind: "tool_call" })
        );
    }

    #[test]
    fn deserialize_enforces_id_invariant() {
        let err = serde_json::from_str::<SessionId>("\"bad id\"").unwrap_err();
        assert!(err.to_string().contains("invalid session identifier"));

        let ok = serde_json::from_str::<SessionId>("\"sess-01\"").expect("valid id");
        assert_eq!(ok.as_str(), "sess-01");
    }
}

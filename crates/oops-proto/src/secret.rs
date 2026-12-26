use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const REDACTED: &str = "[REDACTED]";

/// 敏感字符串：`Debug` 与 `Serialize` 均输出 `[REDACTED]`，反序列化拒绝该占位符。
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == REDACTED {
            return Err(serde::de::Error::custom(
                "refusing to deserialize redacted placeholder as secret",
            ));
        }
        Ok(Self(value))
    }
}

#[cfg(test)]
mod tests {
    use super::{REDACTED, SecretString};

    #[test]
    fn redacts_debug_and_serialize() {
        let secret = SecretString::new("sk-top-secret");
        assert_eq!(format!("{secret:?}"), REDACTED);
        assert_eq!(
            serde_json::to_string(&secret).unwrap(),
            format!("\"{REDACTED}\"")
        );
        assert_eq!(secret.expose(), "sk-top-secret");
    }

    #[test]
    fn deserializes_secret_and_rejects_redacted_placeholder() {
        let decoded: SecretString = serde_json::from_str("\"sk-real-key\"").unwrap();
        assert_eq!(decoded.expose(), "sk-real-key");
        assert!(!decoded.is_empty());

        let err = serde_json::from_str::<SecretString>(&format!("\"{REDACTED}\"")).unwrap_err();
        assert!(err.to_string().contains("redacted"));

        assert!(SecretString::from("").is_empty());
        assert_eq!(SecretString::from("abc".to_owned()).expose(), "abc");
    }
}

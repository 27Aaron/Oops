use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    #[default]
    Default,
    #[serde(alias = "auto_edit")]
    AutoEdit,
    Yolo,
}

impl PermissionMode {
    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::AutoEdit,
            Self::AutoEdit => Self::Yolo,
            Self::Yolo => Self::Default,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AutoEdit => "auto-edit",
            Self::Yolo => "yolo",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" => Ok(Self::Default),
            "auto-edit" | "auto_edit" => Ok(Self::AutoEdit),
            "yolo" => Ok(Self::Yolo),
            other => Err(format!(
                "invalid permission mode `{other}` (expected default, auto-edit, or yolo)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalPreview {
    Diff {
        path: String,
        unified_diff: String,
    },
    Command {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
    },
    Generic {
        summary: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_mode_cycle_parse_and_serde() {
        assert_eq!(PermissionMode::default(), PermissionMode::Default);
        assert_eq!(PermissionMode::Default.next(), PermissionMode::AutoEdit);
        assert_eq!(PermissionMode::AutoEdit.next(), PermissionMode::Yolo);
        assert_eq!(PermissionMode::Yolo.next(), PermissionMode::Default);

        assert_eq!(PermissionMode::AutoEdit.as_str(), "auto-edit");
        assert_eq!(PermissionMode::AutoEdit.to_string(), "auto-edit");

        assert_eq!(
            PermissionMode::from_str("default").unwrap(),
            PermissionMode::Default
        );
        assert_eq!(
            PermissionMode::from_str(" Auto-Edit ").unwrap(),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            PermissionMode::from_str("auto_edit").unwrap(),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            PermissionMode::from_str("YOLO").unwrap(),
            PermissionMode::Yolo
        );
        assert!(PermissionMode::from_str("unsafe").is_err());

        assert_eq!(
            serde_json::to_string(&PermissionMode::AutoEdit).unwrap(),
            "\"auto-edit\""
        );
        assert_eq!(
            serde_json::from_str::<PermissionMode>("\"auto-edit\"").unwrap(),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            serde_json::from_str::<PermissionMode>("\"auto_edit\"").unwrap(),
            PermissionMode::AutoEdit
        );
    }

    #[test]
    fn approval_preview_roundtrips_with_kind_tag() {
        let diff = ApprovalPreview::Diff {
            path: "src/lib.rs".into(),
            unified_diff: "@@ -1 +1 @@".into(),
        };
        let diff_json = serde_json::to_string(&diff).unwrap();
        assert!(diff_json.contains("\"kind\":\"diff\""));
        assert_eq!(
            serde_json::from_str::<ApprovalPreview>(&diff_json).unwrap(),
            diff
        );

        let cmd = ApprovalPreview::Command {
            command: "cargo test".into(),
            workdir: None,
        };
        let cmd_json = serde_json::to_string(&cmd).unwrap();
        assert!(cmd_json.contains("\"kind\":\"command\""));
        assert!(!cmd_json.contains("workdir"));
        assert_eq!(
            serde_json::from_str::<ApprovalPreview>(&cmd_json).unwrap(),
            cmd
        );

        let generic = ApprovalPreview::Generic {
            summary: "custom".into(),
        };
        let gen_json = serde_json::to_string(&generic).unwrap();
        assert_eq!(
            serde_json::from_str::<ApprovalPreview>(&gen_json).unwrap(),
            generic
        );
    }
}

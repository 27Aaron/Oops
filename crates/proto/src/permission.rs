use serde::{Deserialize, Serialize};

use crate::ProtoError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Read-only planning mode: denies mutating tools and shell execution at runtime.
    Plan,
    /// Default mode: auto-allows workspace read-only tools and prompts for mutations/shell.
    #[default]
    Default,
    /// Auto-approves workspace file mutations (`write`/`edit`); still prompts for `bash`.
    AcceptEdits,
    /// Bypasses interactive approvals (explicit CLI flag only).
    Bypass,
}

impl PermissionMode {
    /// Case-insensitive parser for `plan` (`read-only`), `default`, `accept-edits`, and `bypass`.
    pub fn parse(value: &str) -> Result<Self, ProtoError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "plan" | "read-only" | "read_only" => Ok(Self::Plan),
            "default" => Ok(Self::Default),
            "accept-edits" | "accept_edits" => Ok(Self::AcceptEdits),
            "bypass" => Ok(Self::Bypass),
            _ => Err(ProtoError::InvalidConfig {
                field: "permission_mode",
                reason: "expected one of `plan`, `default`, `accept-edits`, or `bypass`",
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Default => "default",
            Self::AcceptEdits => "accept-edits",
            Self::Bypass => "bypass",
        }
    }

    /// Cycles interactive modes without accidentally enabling `bypass`.
    #[must_use]
    pub const fn cycle_next(self) -> Self {
        match self {
            Self::Default => Self::AcceptEdits,
            Self::AcceptEdits => Self::Plan,
            Self::Plan | Self::Bypass => Self::Default,
        }
    }
}

/// Permission rule bucket under `[permissions]` (`allow`, `ask`, or `deny`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRuleBucket {
    Allow,
    Ask,
    Deny,
}

impl PermissionRuleBucket {
    pub fn parse(value: &str) -> Result<Self, ProtoError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "ask" => Ok(Self::Ask),
            "deny" => Ok(Self::Deny),
            _ => Err(ProtoError::InvalidConfig {
                field: "permissions",
                reason: "expected permission bucket `allow`, `ask`, or `deny`",
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// Fine-grained tool permission rules under `[permissions]` in `config.toml`.
///
/// Rules use `tool` or `tool(pattern)` syntax (e.g. `write(src/**/*.rs)`, `bash(git status)`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionRules {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

impl PermissionRules {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.ask.is_empty() && self.deny.is_empty()
    }

    /// Appends rules from `other`, preserving order and skipping exact duplicates.
    pub fn merge_from(&mut self, other: &Self) {
        extend_unique(&mut self.allow, &other.allow);
        extend_unique(&mut self.ask, &other.ask);
        extend_unique(&mut self.deny, &other.deny);
    }

    /// Inserts a trimmed rule into `bucket` if not already present; returns `true` if inserted.
    pub fn insert_unique(&mut self, bucket: PermissionRuleBucket, rule: &str) -> bool {
        let trimmed = rule.trim();
        let target = match bucket {
            PermissionRuleBucket::Allow => &mut self.allow,
            PermissionRuleBucket::Ask => &mut self.ask,
            PermissionRuleBucket::Deny => &mut self.deny,
        };
        if target.iter().any(|existing| existing == trimmed) {
            return false;
        }
        target.push(trimmed.to_string());
        true
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        for rule in self
            .allow
            .iter()
            .chain(self.ask.iter())
            .chain(self.deny.iter())
        {
            validate_permission_rule_syntax(rule)?;
        }
        Ok(())
    }
}

fn extend_unique(dst: &mut Vec<String>, src: &[String]) {
    for item in src {
        let trimmed = item.trim();
        if !dst.iter().any(|existing| existing == trimmed) {
            dst.push(trimmed.to_string());
        }
    }
}

fn validate_permission_rule_syntax(raw: &str) -> Result<(), ProtoError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProtoError::InvalidConfig {
            field: "permissions",
            reason: "rule must not be empty",
        });
    }
    let tool_part = match trimmed.split_once('(') {
        Some((tool, rest)) => {
            let Some(inner) = rest.strip_suffix(')') else {
                return Err(ProtoError::InvalidConfig {
                    field: "permissions",
                    reason: "rule with `(` must end with `)`",
                });
            };
            if inner.trim().is_empty() {
                return Err(ProtoError::InvalidConfig {
                    field: "permissions",
                    reason: "rule pattern inside `(...)` must not be empty",
                });
            }
            tool.trim()
        }
        None => trimmed,
    };
    let tool_lower = tool_part.to_ascii_lowercase();
    let valid_tool = tool_lower == "*"
        || crate::ToolKind::parse_name(&tool_lower).is_some()
        || tool_lower.starts_with("mcp__");
    if !valid_tool {
        return Err(ProtoError::InvalidConfig {
            field: "permissions",
            reason: "unknown tool name in permission rule",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_mode_parses_cycles_and_validates_rules() {
        assert_eq!(PermissionMode::parse("plan"), Ok(PermissionMode::Plan));
        assert_eq!(PermissionMode::parse("read-only"), Ok(PermissionMode::Plan));
        assert_eq!(
            PermissionMode::parse("default"),
            Ok(PermissionMode::Default)
        );
        assert_eq!(
            PermissionMode::parse("accept-edits"),
            Ok(PermissionMode::AcceptEdits)
        );
        assert_eq!(PermissionMode::parse("BYPASS"), Ok(PermissionMode::Bypass));
        assert_eq!(
            PermissionMode::Default.cycle_next(),
            PermissionMode::AcceptEdits
        );
        assert_eq!(
            PermissionMode::AcceptEdits.cycle_next(),
            PermissionMode::Plan
        );
        assert_eq!(PermissionMode::Plan.cycle_next(), PermissionMode::Default);
        assert_eq!(PermissionMode::Bypass.cycle_next(), PermissionMode::Default);
        assert!(matches!(
            PermissionMode::parse("unknown"),
            Err(ProtoError::InvalidConfig {
                field: "permission_mode",
                ..
            })
        ));

        let valid = PermissionRules {
            allow: vec![
                "bash(git status)".to_string(),
                "write(src/**/*.rs)".to_string(),
            ],
            ask: vec!["bash(cargo publish*)".to_string()],
            deny: vec!["read(.env*)".to_string(), "mcp__fs__delete".to_string()],
        };
        assert_eq!(valid.validate(), Ok(()));

        for bad in ["", "write(", "write()", "unknown_tool(foo)"] {
            let rules = PermissionRules {
                deny: vec![bad.to_string()],
                ..PermissionRules::default()
            };
            assert!(
                matches!(
                    rules.validate(),
                    Err(ProtoError::InvalidConfig {
                        field: "permissions",
                        ..
                    })
                ),
                "expected invalid rule error for `{bad}`"
            );
        }
    }
}

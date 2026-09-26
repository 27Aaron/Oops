use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ProtoError;

/// Lifecycle events supported by user/project Hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HookEvent {
    #[serde(alias = "pre_tool_use")]
    PreToolUse,
    #[serde(alias = "post_tool_use")]
    PostToolUse,
    #[serde(alias = "session_start")]
    SessionStart,
    #[serde(alias = "session_end")]
    SessionEnd,
    #[serde(alias = "stop")]
    Stop,
}

impl HookEvent {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::Stop => "Stop",
        }
    }
}

/// Declarative hook entry under `[[hooks]]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookDefinition {
    pub event: HookEvent,
    /// Optional tool-name or glob matcher (used for `PreToolUse` / `PostToolUse`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// Shell command executed via `bash -c`, receiving event JSON on stdin.
    pub command: String,
    /// Optional execution timeout in seconds (defaults to 15s, max 120s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl HookDefinition {
    pub(crate) fn validate(&self) -> Result<(), ProtoError> {
        if self.command.trim().is_empty() {
            return Err(ProtoError::InvalidConfig {
                field: "hooks.command",
                reason: "must not be empty",
            });
        }
        if matches!(self.timeout_secs, Some(0)) {
            return Err(ProtoError::InvalidConfig {
                field: "hooks.timeout_secs",
                reason: "must be greater than zero",
            });
        }
        Ok(())
    }
}

/// Declarative MCP server entry under `[mcp_servers.<name>]` in `config.toml`.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Stdio transport: executable command to spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Stdio transport: command arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Stdio transport: extra environment variables.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Streamable HTTP transport: server endpoint URL (`http://` or `https://`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Streamable HTTP transport: extra request headers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Optional per-request timeout in seconds (defaults to 30s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_env: BTreeMap<&str, &str> = self
            .env
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let redacted_headers: BTreeMap<&str, &str> = self
            .headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        f.debug_struct("McpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &redacted_env)
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

impl McpServerConfig {
    pub(crate) fn validate(&self, server_name: &str) -> Result<(), ProtoError> {
        if server_name.is_empty()
            || !server_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(ProtoError::InvalidConfig {
                field: "mcp_servers",
                reason: "server name must use only ASCII letters, digits, `-`, or `_` without whitespace",
            });
        }
        let has_cmd = self
            .command
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty());
        let has_url = self.url.as_deref().is_some_and(|u| !u.trim().is_empty());
        if has_cmd == has_url {
            return Err(ProtoError::InvalidConfig {
                field: "mcp_servers",
                reason: "each MCP server must set exactly one of `command` (stdio) or `url` (http)",
            });
        }
        if let Some(url) = &self.url {
            let trimmed = url.trim();
            if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
                return Err(ProtoError::InvalidConfig {
                    field: "mcp_servers.url",
                    reason: "must start with `http://` or `https://`",
                });
            }
        }
        if matches!(self.timeout_secs, Some(0)) {
            return Err(ProtoError::InvalidConfig {
                field: "mcp_servers.timeout_secs",
                reason: "must be greater than zero",
            });
        }
        Ok(())
    }
}

/// Optional TOML layer for `[sandbox]` settings in `config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfigLayer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_network: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_on_missing: Option<bool>,
}

/// Resolved OS-level `bash` sandbox configuration (`bwrap` on Linux, `sandbox-exec` on macOS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    /// Whether OS-level `bash` sandboxing is enabled (defaults to `false`).
    pub enabled: bool,
    /// Whether outbound network access is permitted inside sandboxed `bash` (defaults to `true`).
    pub allow_network: bool,
    /// Whether missing sandbox binaries fall back with a warning instead of failing closed (defaults to `false`).
    pub fallback_on_missing: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_network: true,
            fallback_on_missing: false,
        }
    }
}

impl SandboxConfig {
    /// Applies non-`None` fields from a config layer onto this resolved sandbox config.
    pub fn apply_layer(&mut self, layer: &SandboxConfigLayer) {
        if let Some(enabled) = layer.enabled {
            self.enabled = enabled;
        }
        if let Some(allow_network) = layer.allow_network {
            self.allow_network = allow_network;
        }
        if let Some(fallback_on_missing) = layer.fallback_on_missing {
            self.fallback_on_missing = fallback_on_missing;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_server_config_debug_redacts_env_and_headers() {
        let mut env = BTreeMap::new();
        env.insert(
            "API_TOKEN".to_string(),
            "super-secret-env-token".to_string(),
        );
        let mut headers = BTreeMap::new();
        headers.insert(
            "X-API-Key".to_string(),
            "super-secret-header-key".to_string(),
        );
        let srv = McpServerConfig {
            url: Some("https://mcp.example/rpc".to_string()),
            env,
            headers,
            ..McpServerConfig::default()
        };
        let rendered = format!("{srv:?}");
        assert!(!rendered.contains("super-secret-env-token"));
        assert!(!rendered.contains("super-secret-header-key"));
        assert!(rendered.contains("API_TOKEN"));
        assert!(rendered.contains("X-API-Key"));
        assert!(rendered.contains("[REDACTED]"));
    }
}

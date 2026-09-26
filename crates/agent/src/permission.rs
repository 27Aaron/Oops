use std::collections::HashSet;
use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};
use oops_proto::{ApprovalDecision, PermissionMode, PermissionRules, ToolKind};
use tokio::fs;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionCheck {
    Allowed,
    NeedsApproval,
    Denied(String),
}

#[derive(Debug, Clone)]
enum ToolMatcher {
    Any,
    Specific(ToolKind),
    McpGlob(GlobMatcher),
}

#[derive(Debug, Clone)]
enum PatternMatcher {
    Any,
    Glob {
        raw: String,
        matcher: GlobMatcher,
    },
    CommandPrefix {
        raw: String,
        glob: Option<GlobMatcher>,
    },
}

#[derive(Debug, Clone)]
struct CompiledRule {
    raw: String,
    tool: ToolMatcher,
    pattern: PatternMatcher,
}

impl CompiledRule {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (tool_str, pat_opt) = match trimmed.split_once('(') {
            Some((tool, rest)) => {
                let inner = rest.strip_suffix(')')?.trim();
                if inner.is_empty() {
                    return None;
                }
                (tool.trim(), Some(inner))
            }
            None => (trimmed, None),
        };

        let tool_lower = tool_str.to_ascii_lowercase();
        let tool = match tool_lower.as_str() {
            "*" => ToolMatcher::Any,
            "read" => ToolMatcher::Specific(ToolKind::Read),
            "ls" => ToolMatcher::Specific(ToolKind::Ls),
            "glob" => ToolMatcher::Specific(ToolKind::Glob),
            "grep" => ToolMatcher::Specific(ToolKind::Grep),
            "write" => ToolMatcher::Specific(ToolKind::Write),
            "edit" => ToolMatcher::Specific(ToolKind::Edit),
            "bash" => ToolMatcher::Specific(ToolKind::Bash),
            "todo_write" => ToolMatcher::Specific(ToolKind::TodoWrite),
            "web_fetch" => ToolMatcher::Specific(ToolKind::WebFetch),
            "web_search" => ToolMatcher::Specific(ToolKind::WebSearch),
            "subagent" => ToolMatcher::Specific(ToolKind::Subagent),
            "mcp" => ToolMatcher::Specific(ToolKind::Mcp),
            other if other.starts_with("mcp__") => {
                let matcher = GlobBuilder::new(other)
                    .literal_separator(false)
                    .build()
                    .ok()?
                    .compile_matcher();
                ToolMatcher::McpGlob(matcher)
            }
            _ => return None,
        };

        let pattern = match (&tool, pat_opt) {
            (_, None) => PatternMatcher::Any,
            (ToolMatcher::Specific(ToolKind::Bash), Some(pat)) => {
                let glob = if pat.contains('*') || pat.contains('?') {
                    GlobBuilder::new(pat)
                        .literal_separator(false)
                        .build()
                        .ok()
                        .map(|g| g.compile_matcher())
                } else {
                    None
                };
                PatternMatcher::CommandPrefix {
                    raw: pat.to_string(),
                    glob,
                }
            }
            (_, Some(pat)) => {
                let matcher = GlobBuilder::new(pat)
                    .literal_separator(false)
                    .build()
                    .ok()?
                    .compile_matcher();
                PatternMatcher::Glob {
                    raw: pat.to_string(),
                    matcher,
                }
            }
        };

        Some(Self {
            raw: trimmed.to_string(),
            tool,
            pattern,
        })
    }

    fn matches_tool(&self, tool: ToolKind) -> bool {
        match self.tool {
            ToolMatcher::Any => true,
            ToolMatcher::Specific(expected) => expected == tool,
            ToolMatcher::McpGlob(_) => tool == ToolKind::Mcp,
        }
    }

    fn matches_non_bash(&self, tool: ToolKind, target: Option<&str>) -> bool {
        if !self.matches_tool(tool) {
            return false;
        }
        if let ToolMatcher::McpGlob(glob) = &self.tool {
            let Some(name) = target else {
                return false;
            };
            if !glob.is_match(name.to_ascii_lowercase()) {
                return false;
            }
        }
        match &self.pattern {
            PatternMatcher::Any => true,
            PatternMatcher::Glob { raw, matcher } => {
                let Some(path) = target else {
                    return false;
                };
                if matcher.is_match(path) || path == raw {
                    return true;
                }
                // Match against basename when pattern has no `/` separator.
                !raw.contains('/')
                    && path
                        .rsplit('/')
                        .next()
                        .is_some_and(|name| matcher.is_match(name))
            }
            PatternMatcher::CommandPrefix { .. } => false,
        }
    }

    fn matches_bash_segment(&self, segment: &str) -> bool {
        if !self.matches_tool(ToolKind::Bash) {
            return false;
        }
        let trimmed = segment.trim();
        match &self.pattern {
            PatternMatcher::Any => true,
            PatternMatcher::CommandPrefix { raw, glob } => {
                if let Some(g) = glob {
                    g.is_match(trimmed)
                } else {
                    matches_command_prefix(trimmed, raw)
                }
            }
            PatternMatcher::Glob { matcher, .. } => matcher.is_match(trimmed),
        }
    }
}

fn matches_command_prefix(segment: &str, pattern: &str) -> bool {
    let seg = segment.trim();
    let pat = pattern.trim();
    if seg == pat {
        return true;
    }
    if let Some(rest) = seg.strip_prefix(pat) {
        return rest.starts_with(char::is_whitespace);
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedShellCommand {
    segments: Vec<String>,
    has_substitution: bool,
    has_redirection: bool,
}

/// Splits a shell command into top-level command segments separated by `&&`, `||`, `;`, `|`,
/// `|&`, `&`, or newlines while tracking quoting, command substitutions, and redirections.
fn parse_shell_command(command: &str) -> ParsedShellCommand {
    let bytes = command.as_bytes();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_substitution = false;
    let mut has_redirection = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = command[i..].chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();

        if escaped {
            current.push(ch);
            escaped = false;
            i += ch_len;
            continue;
        }

        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            current.push(ch);
            i += ch_len;
            continue;
        }

        if ch == '\\' {
            escaped = true;
            current.push(ch);
            i += ch_len;
            continue;
        }

        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '`' || (ch == '$' && bytes.get(i + 1) == Some(&b'(')) {
                has_substitution = true;
            }
            current.push(ch);
            i += ch_len;
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                current.push(ch);
                i += ch_len;
            }
            '"' => {
                in_double = true;
                current.push(ch);
                i += ch_len;
            }
            '`' => {
                has_substitution = true;
                current.push(ch);
                i += ch_len;
            }
            '$' if bytes.get(i + 1) == Some(&b'(') => {
                has_substitution = true;
                current.push_str("$(");
                i += 2;
            }
            '<' | '>' if bytes.get(i + 1) == Some(&b'(') => {
                has_substitution = true;
                current.push(ch);
                current.push('(');
                i += 2;
            }
            '>' => {
                has_redirection = true;
                current.push(ch);
                i += ch_len;
            }
            ';' | '\n' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                current.clear();
                i += ch_len;
            }
            '&' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                current.clear();
                if bytes.get(i + 1) == Some(&b'&') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '|' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                current.clear();
                if matches!(bytes.get(i + 1), Some(b'|' | b'&')) {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => {
                current.push(ch);
                i += ch_len;
            }
        }
    }

    let trimmed = current.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_string());
    }

    ParsedShellCommand {
        segments,
        has_substitution,
        has_redirection,
    }
}

/// Extracts inner snippets from `$(...)` and `` `...` `` so `deny`/`ask` rules also catch
/// dangerous commands hidden inside command substitutions.
fn extract_substituted_commands(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = command.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'(') {
            i += 2;
            let start = i;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'(' {
                    depth += 1;
                } else if bytes[i] == b')' {
                    depth -= 1;
                    if depth == 0 {
                        let inner = command[start..i].trim();
                        if !inner.is_empty() {
                            out.push(inner.to_string());
                        }
                        break;
                    }
                }
                i += 1;
            }
        } else if bytes[i] == b'`' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'`' {
                i += 1;
            }
            if i < bytes.len() {
                let inner = command[start..i].trim();
                if !inner.is_empty() {
                    out.push(inner.to_string());
                }
            }
        }
        i += 1;
    }
    out
}

#[derive(Debug, Default)]
pub(crate) struct PermissionGate {
    mode: PermissionMode,
    allow_rules: Vec<CompiledRule>,
    ask_rules: Vec<CompiledRule>,
    deny_rules: Vec<CompiledRule>,
    session_allowed: HashSet<ToolKind>,
}

impl PermissionGate {
    #[must_use]
    pub(crate) fn new(mode: PermissionMode, rules: &PermissionRules) -> Self {
        Self {
            mode,
            allow_rules: rules
                .allow
                .iter()
                .filter_map(|r| CompiledRule::parse(r))
                .collect(),
            ask_rules: rules
                .ask
                .iter()
                .filter_map(|r| CompiledRule::parse(r))
                .collect(),
            deny_rules: rules
                .deny
                .iter()
                .filter_map(|r| CompiledRule::parse(r))
                .collect(),
            session_allowed: HashSet::new(),
        }
    }

    pub(crate) fn mode(&self) -> PermissionMode {
        self.mode
    }

    pub(crate) fn set_mode(&mut self, mode: PermissionMode) {
        self.mode = mode;
    }

    /// Evaluates `deny > ask > allow > session > mode default` (`bypass` short-circuits all).
    #[must_use]
    pub(crate) fn check(&self, tool: ToolKind, target: Option<&str>) -> PermissionCheck {
        if self.mode == PermissionMode::Bypass {
            return PermissionCheck::Allowed;
        }

        if let Some(rule) = self.find_matching_deny_or_ask(&self.deny_rules, tool, target) {
            return PermissionCheck::Denied(format!("denied by permission rule `{rule}`"));
        }

        if self.mode == PermissionMode::Plan
            && matches!(
                tool,
                ToolKind::Write | ToolKind::Edit | ToolKind::Bash | ToolKind::Mcp
            )
        {
            return PermissionCheck::Denied(
                "blocked in plan (read-only) mode; switch mode to edit files or run commands"
                    .to_string(),
            );
        }

        if self
            .find_matching_deny_or_ask(&self.ask_rules, tool, target)
            .is_some()
        {
            return PermissionCheck::NeedsApproval;
        }

        if self.matches_allow_rules(tool, target) {
            return PermissionCheck::Allowed;
        }

        if self.session_allowed.contains(&tool) {
            return PermissionCheck::Allowed;
        }

        match tool {
            ToolKind::Read
            | ToolKind::Ls
            | ToolKind::Glob
            | ToolKind::Grep
            | ToolKind::TodoWrite
            | ToolKind::WebFetch
            | ToolKind::WebSearch
            | ToolKind::Subagent => PermissionCheck::Allowed,
            ToolKind::Write | ToolKind::Edit => match self.mode {
                PermissionMode::AcceptEdits | PermissionMode::Bypass => PermissionCheck::Allowed,
                PermissionMode::Default => PermissionCheck::NeedsApproval,
                PermissionMode::Plan => PermissionCheck::Denied(
                    "blocked in plan (read-only) mode; switch mode to edit files".to_string(),
                ),
            },
            ToolKind::Bash | ToolKind::Mcp => PermissionCheck::NeedsApproval,
            ToolKind::Unknown => PermissionCheck::Denied("unknown tool".to_string()),
        }
    }

    pub(crate) fn apply_decision(
        &mut self,
        tool: ToolKind,
        decision: ApprovalDecision,
        target: Option<&str>,
    ) -> bool {
        match decision {
            ApprovalDecision::AllowOnce => true,
            ApprovalDecision::AllowSession => {
                self.session_allowed.insert(tool);
                true
            }
            ApprovalDecision::AllowProject => {
                if let Some(rule) = build_project_allow_rule(tool, target)
                    && let Some(compiled) = CompiledRule::parse(&rule)
                {
                    self.allow_rules.push(compiled);
                }
                true
            }
            ApprovalDecision::Deny => false,
        }
    }

    fn find_matching_deny_or_ask<'a>(
        &self,
        rules: &'a [CompiledRule],
        tool: ToolKind,
        target: Option<&str>,
    ) -> Option<&'a str> {
        if tool == ToolKind::Bash {
            let cmd = target?;
            let parsed = parse_shell_command(cmd);
            let sub_cmds = if parsed.has_substitution {
                extract_substituted_commands(cmd)
            } else {
                Vec::new()
            };
            for rule in rules {
                if rule.matches_bash_segment(cmd)
                    || parsed
                        .segments
                        .iter()
                        .any(|seg| rule.matches_bash_segment(seg))
                    || sub_cmds.iter().any(|sub| {
                        let sub_parsed = parse_shell_command(sub);
                        rule.matches_bash_segment(sub)
                            || sub_parsed
                                .segments
                                .iter()
                                .any(|seg| rule.matches_bash_segment(seg))
                    })
                {
                    return Some(&rule.raw);
                }
            }
            return None;
        }

        rules
            .iter()
            .find(|rule| rule.matches_non_bash(tool, target))
            .map(|rule| rule.raw.as_str())
    }

    fn matches_allow_rules(&self, tool: ToolKind, target: Option<&str>) -> bool {
        if tool == ToolKind::Bash {
            let Some(cmd) = target else {
                return false;
            };
            if self.allow_rules.iter().any(|rule| {
                rule.matches_tool(ToolKind::Bash) && matches!(rule.pattern, PatternMatcher::Any)
            }) {
                return true;
            }
            let parsed = parse_shell_command(cmd);
            if parsed.segments.is_empty() || parsed.has_substitution || parsed.has_redirection {
                return false;
            }
            return parsed.segments.iter().all(|seg| {
                self.allow_rules
                    .iter()
                    .any(|rule| rule.matches_bash_segment(seg))
            });
        }

        self.allow_rules
            .iter()
            .any(|rule| rule.matches_non_bash(tool, target))
    }
}

#[must_use]
pub(crate) fn build_project_allow_rule(tool: ToolKind, target: Option<&str>) -> Option<String> {
    if tool == ToolKind::Mcp {
        return target
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    let tool_name = match tool {
        ToolKind::Read => "read",
        ToolKind::Ls => "ls",
        ToolKind::Glob => "glob",
        ToolKind::Grep => "grep",
        ToolKind::Write => "write",
        ToolKind::Edit => "edit",
        ToolKind::Bash => "bash",
        ToolKind::TodoWrite => "todo_write",
        ToolKind::WebFetch => "web_fetch",
        ToolKind::WebSearch => "web_search",
        ToolKind::Subagent => "subagent",
        ToolKind::Mcp | ToolKind::Unknown => return None,
    };
    let pat = target.map(str::trim).filter(|s| !s.is_empty());
    match pat {
        Some(value) if !value.contains('\n') => Some(format!("{tool_name}({value})")),
        _ => Some(tool_name.to_string()),
    }
}

/// Persists `rule` into `<workspace_root>/.oops/config.toml` under `[permissions].allow`
/// using atomic sibling temp file + rename, and updates `trust_file` when prior trust allows.
pub(crate) async fn persist_project_allow_rule(
    workspace_root: &Path,
    rule: &str,
    trust_file: Option<&Path>,
) -> Result<(), String> {
    persist_project_permission_rule_with_trust(workspace_root, "allow", rule, trust_file).await
}

/// Persists `rule` into `<workspace_root>/.oops/config.toml` under `[permissions].<bucket>`
/// (`allow`, `ask`, or `deny`) using atomic sibling temp file + rename.
pub async fn persist_project_permission_rule(
    workspace_root: &Path,
    bucket: &str,
    rule: &str,
) -> Result<(), String> {
    let trust_file = crate::trust::default_trust_store_path();
    persist_project_permission_rule_with_trust(workspace_root, bucket, rule, trust_file.as_deref())
        .await
}

async fn persist_project_permission_rule_with_trust(
    workspace_root: &Path,
    bucket: &str,
    rule: &str,
    trust_file: Option<&Path>,
) -> Result<(), String> {
    if !matches!(bucket, "allow" | "ask" | "deny") {
        return Err(format!(
            "invalid permission bucket `{bucket}` (expected `allow`, `ask`, or `deny`)"
        ));
    }
    let trimmed = rule.trim();
    if trimmed.is_empty() {
        return Err("cannot persist an empty permission rule".to_string());
    }
    let mut check = PermissionRules::default();
    match bucket {
        "allow" => check.allow.push(trimmed.to_string()),
        "ask" => check.ask.push(trimmed.to_string()),
        _ => check.deny.push(trimmed.to_string()),
    }
    check
        .validate()
        .map_err(|err| format!("invalid permission rule `{trimmed}`: {err}"))?;

    let prior_trust =
        trust_file.and_then(|tf| crate::trust::evaluate_workspace_trust(tf, workspace_root).ok());

    let oops_dir = workspace_root.join(".oops");
    fs::create_dir_all(&oops_dir)
        .await
        .map_err(|err| format!("failed to create `.oops` directory: {err}"))?;

    let config_path = oops_dir.join("config.toml");
    let mut table: toml::Table = match fs::read_to_string(&config_path).await {
        Ok(raw) => toml::from_str(&raw)
            .map_err(|err| format!("failed to parse existing `.oops/config.toml`: {err}"))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(err) => return Err(format!("failed to read `.oops/config.toml`: {err}")),
    };

    let perms_entry = table
        .entry("permissions")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let perms_table = perms_entry
        .as_table_mut()
        .ok_or_else(|| "`.oops/config.toml` field `permissions` is not a table".to_string())?;

    let bucket_entry = perms_table
        .entry(bucket)
        .or_insert_with(|| toml::Value::Array(Vec::new()));
    let bucket_array = bucket_entry.as_array_mut().ok_or_else(|| {
        format!("`.oops/config.toml` field `permissions.{bucket}` is not an array")
    })?;

    if !bucket_array
        .iter()
        .any(|v| v.as_str().is_some_and(|s| s.trim() == trimmed))
    {
        bucket_array.push(toml::Value::String(trimmed.to_string()));
    }

    let rendered = toml::to_string_pretty(&table)
        .map_err(|err| format!("failed to serialize `.oops/config.toml`: {err}"))?;

    let tmp_path = oops_dir.join(format!(".config-{}.tmp", oops_proto::EntryId::generate()));
    let write_res: std::io::Result<()> = async {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .await?;
        file.write_all(rendered.as_bytes()).await?;
        file.flush().await?;
        file.sync_data().await?;
        drop(file);
        fs::rename(&tmp_path, &config_path).await?;
        Ok(())
    }
    .await;

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(format!("failed to save `.oops/config.toml`: {err}"));
    }

    // Refresh the user's trust fingerprint only if the workspace had no pre-existing untrusted
    // hooks/MCP/permission declarations, so saving an interactive allow rule never blesses
    // unapproved repository extensions.
    if bucket == "allow"
        && let Some(tf) = trust_file
        && matches!(
            prior_trust,
            Some(
                crate::trust::TrustStatus::NoProjectExtensions
                    | crate::trust::TrustStatus::Trusted { .. }
            )
        )
        && let Ok(Some(new_decl)) = crate::trust::inspect_project_extensions(workspace_root)
    {
        let _ = crate::trust::record_workspace_trust(tf, workspace_root, &new_decl.fingerprint);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn enforces_deny_over_ask_over_allow_and_four_modes() {
        let rules = PermissionRules {
            allow: vec![
                "write(src/**/*.rs)".to_string(),
                "bash(git status)".to_string(),
                "bash(git diff)".to_string(),
            ],
            ask: vec!["write(src/critical.rs)".to_string()],
            deny: vec![
                "read(.env*)".to_string(),
                "write(src/secret.rs)".to_string(),
                "bash(rm -rf*)".to_string(),
            ],
        };

        // Default mode: deny > ask > allow > mode default.
        let gate = PermissionGate::new(PermissionMode::Default, &rules);
        assert!(matches!(
            gate.check(ToolKind::Read, Some(".env")),
            PermissionCheck::Denied(_)
        ));
        assert_eq!(
            gate.check(ToolKind::Read, Some("src/main.rs")),
            PermissionCheck::Allowed
        );
        assert!(matches!(
            gate.check(ToolKind::Write, Some("src/secret.rs")),
            PermissionCheck::Denied(_)
        ));
        assert_eq!(
            gate.check(ToolKind::Write, Some("src/critical.rs")),
            PermissionCheck::NeedsApproval
        );
        assert_eq!(
            gate.check(ToolKind::Write, Some("src/lib.rs")),
            PermissionCheck::Allowed
        );
        assert_eq!(
            gate.check(ToolKind::Write, Some("Cargo.toml")),
            PermissionCheck::NeedsApproval
        );

        // AcceptEdits mode: allows workspace mutations by default, still honors deny & ask, still prompts bash.
        let accept = PermissionGate::new(PermissionMode::AcceptEdits, &rules);
        assert_eq!(
            accept.check(ToolKind::Write, Some("Cargo.toml")),
            PermissionCheck::Allowed
        );
        assert_eq!(
            accept.check(ToolKind::Write, Some("src/critical.rs")),
            PermissionCheck::NeedsApproval
        );
        assert!(matches!(
            accept.check(ToolKind::Write, Some("src/secret.rs")),
            PermissionCheck::Denied(_)
        ));
        assert_eq!(
            accept.check(ToolKind::Bash, Some("cargo test")),
            PermissionCheck::NeedsApproval
        );

        // Plan mode: read-only, denies all write/edit/bash even when allow rules match.
        let plan = PermissionGate::new(PermissionMode::Plan, &rules);
        assert_eq!(
            plan.check(ToolKind::Read, Some("src/lib.rs")),
            PermissionCheck::Allowed
        );
        assert!(matches!(
            plan.check(ToolKind::Write, Some("src/lib.rs")),
            PermissionCheck::Denied(_)
        ));
        assert!(matches!(
            plan.check(ToolKind::Bash, Some("git status")),
            PermissionCheck::Denied(_)
        ));

        // Bypass mode: explicit flag permits everything.
        let bypass = PermissionGate::new(PermissionMode::Bypass, &rules);
        assert_eq!(
            bypass.check(ToolKind::Write, Some("src/secret.rs")),
            PermissionCheck::Allowed
        );
        assert_eq!(
            bypass.check(ToolKind::Bash, Some("rm -rf /tmp/foo")),
            PermissionCheck::Allowed
        );
    }

    #[test]
    fn prevents_compound_shell_bypass_of_allow_rules_and_catches_deny_in_subcommands() {
        let rules = PermissionRules {
            allow: vec!["bash(git status)".to_string(), "bash(git diff)".to_string()],
            ask: vec![],
            deny: vec!["bash(rm -rf*)".to_string()],
        };
        let gate = PermissionGate::new(PermissionMode::Default, &rules);

        // Simple allowed command and compound of two allowed commands succeed.
        assert_eq!(
            gate.check(ToolKind::Bash, Some("git status")),
            PermissionCheck::Allowed
        );
        assert_eq!(
            gate.check(ToolKind::Bash, Some("git status --short")),
            PermissionCheck::Allowed
        );
        assert_eq!(
            gate.check(ToolKind::Bash, Some("git status && git diff")),
            PermissionCheck::Allowed
        );

        // Compound bypass attempts MUST NOT be auto-allowed.
        for bypass_attempt in [
            "git status && echo pwned",
            "git status; whoami",
            "git status | sh",
            "git status || id",
            "git status > /tmp/out",
            "git status $(whoami)",
            "git status `whoami`",
            "git status\nwhoami",
        ] {
            assert_eq!(
                gate.check(ToolKind::Bash, Some(bypass_attempt)),
                PermissionCheck::NeedsApproval,
                "compound bypass must not be auto-allowed: {bypass_attempt}"
            );
        }

        // Deny rules catch dangerous commands anywhere in pipelines or command substitutions.
        for denied in [
            "git status && rm -rf /",
            "echo ok; rm -rf /tmp/x",
            "echo $(rm -rf /tmp/x)",
            "echo `rm -rf /tmp/x`",
        ] {
            assert!(
                matches!(
                    gate.check(ToolKind::Bash, Some(denied)),
                    PermissionCheck::Denied(_)
                ),
                "deny rule must block: {denied}"
            );
        }
    }

    #[tokio::test]
    async fn persist_project_allow_rule_writes_valid_toml_loaded_by_next_session() {
        let ws = TempDir::new().expect("ws");
        persist_project_allow_rule(ws.path(), "bash(cargo test --locked)", None)
            .await
            .expect("persist rule 1");
        persist_project_allow_rule(ws.path(), "bash(cargo test --locked)", None)
            .await
            .expect("persist duplicate idempotently");
        persist_project_allow_rule(ws.path(), "write(src/lib.rs)", None)
            .await
            .expect("persist rule 2");

        let cfg = crate::load_config_with(None, ws.path(), |_| None).expect("reload config");
        assert_eq!(
            cfg.permissions.allow,
            vec![
                "bash(cargo test --locked)".to_string(),
                "write(src/lib.rs)".to_string()
            ]
        );
    }
}

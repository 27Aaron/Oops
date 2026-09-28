use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use oops_proto::{Config, EntryId, HookDefinition, McpServerConfig, PermissionMode};
use serde::{Deserialize, Serialize};

use crate::AgentError;

/// Project-level executable extensions and privilege elevations declared in `<workspace>/.oops/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectExtensionsDeclaration {
    pub workspace_root: PathBuf,
    pub hooks: Vec<HookDefinition>,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// Elevated `permission_mode` declared by the repository (such as `accept-edits`).
    pub permission_mode: Option<PermissionMode>,
    /// Auto-allow permission rules declared by the repository under `[permissions].allow`.
    pub permission_allow: Vec<String>,
    /// Hex-encoded SHA-256 fingerprint of the canonicalized project trust declaration.
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UntrustedReason {
    FirstSeen,
    FingerprintChanged { previous: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustStatus {
    NoProjectExtensions,
    Trusted {
        fingerprint: String,
    },
    Untrusted {
        declaration: ProjectExtensionsDeclaration,
        reason: UntrustedReason,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    projects: BTreeMap<String, TrustRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrustRecord {
    fingerprint: String,
}

/// Default path for persisted project trust records (`~/.oops/trust.toml`).
#[must_use]
pub fn default_trust_store_path() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home).join(".oops").join("trust.toml"));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("oops").join("trust.toml"));
    }
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(profile).join(".oops").join("trust.toml"));
    }
    None
}

/// Resolves the trust store path for a session, isolating tests that specify a custom `sessions_dir`.
#[must_use]
pub(crate) fn resolve_session_trust_store(sessions_dir: Option<&Path>) -> Option<PathBuf> {
    sessions_dir
        .map(|dir| dir.join("trust.toml"))
        .or_else(default_trust_store_path)
}

/// Inspects `<workspace>/.oops/config.toml` for project-level executable extensions (`hooks` / `mcp_servers`)
/// and privilege-elevating permission settings (`permission_mode` / `[permissions].allow`).
pub fn inspect_project_extensions(
    workspace_root: &Path,
) -> Result<Option<ProjectExtensionsDeclaration>, AgentError> {
    let canonical_ws =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let Some(layer) = crate::config::read_optional_repo_toml_layer(workspace_root)? else {
        return Ok(None);
    };
    let elevated_mode = layer
        .permission_mode
        .filter(|m| matches!(m, PermissionMode::AcceptEdits | PermissionMode::Bypass));
    let permission_allow: Vec<String> = layer
        .permissions
        .allow
        .into_iter()
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .collect();

    if layer.hooks.is_empty()
        && layer.mcp_servers.is_empty()
        && elevated_mode.is_none()
        && permission_allow.is_empty()
    {
        return Ok(None);
    }

    let normalized_mcp: BTreeMap<String, McpServerConfig> = layer
        .mcp_servers
        .into_iter()
        .map(|(name, srv)| (name.trim().to_string(), srv))
        .collect();
    let fingerprint = compute_trust_fingerprint(
        &layer.hooks,
        &normalized_mcp,
        elevated_mode,
        &permission_allow,
    );
    Ok(Some(ProjectExtensionsDeclaration {
        workspace_root: canonical_ws,
        hooks: layer.hooks,
        mcp_servers: normalized_mcp,
        permission_mode: elevated_mode,
        permission_allow,
        fingerprint,
    }))
}

/// Evaluates whether the workspace's project extensions are currently trusted in `trust_file`.
pub fn evaluate_workspace_trust(
    trust_file: &Path,
    workspace_root: &Path,
) -> Result<TrustStatus, AgentError> {
    let Some(declaration) = inspect_project_extensions(workspace_root)? else {
        return Ok(TrustStatus::NoProjectExtensions);
    };
    let store = load_trust_file(trust_file);
    let key = declaration.workspace_root.display().to_string();
    match store.projects.get(&key) {
        Some(record) if record.fingerprint == declaration.fingerprint => Ok(TrustStatus::Trusted {
            fingerprint: declaration.fingerprint,
        }),
        Some(record) => Ok(TrustStatus::Untrusted {
            declaration,
            reason: UntrustedReason::FingerprintChanged {
                previous: record.fingerprint.clone(),
            },
        }),
        None => Ok(TrustStatus::Untrusted {
            declaration,
            reason: UntrustedReason::FirstSeen,
        }),
    }
}

/// Persists explicit user trust for `workspace_root` + `fingerprint` into `trust_file` atomically.
pub fn record_workspace_trust(
    trust_file: &Path,
    workspace_root: &Path,
    fingerprint: &str,
) -> Result<(), AgentError> {
    let canonical_ws =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut store = load_trust_file(trust_file);
    store.projects.insert(
        canonical_ws.display().to_string(),
        TrustRecord {
            fingerprint: fingerprint.to_string(),
        },
    );
    save_trust_file(trust_file, &store)
}

/// Strips untrusted project-level `hooks`, `mcp_servers`, and privilege-elevating permissions
/// from `config` so only user-level configuration remains active (fail-closed enforcement).
pub fn strip_untrusted_project_extensions(
    config: &mut Config,
    declaration: &ProjectExtensionsDeclaration,
) {
    strip_untrusted_project_extensions_with_baseline(
        config,
        declaration,
        &BTreeMap::new(),
        PermissionMode::Default,
    );
}

/// Strips untrusted project-level extensions and elevated permissions, restoring any user-level
/// MCP server entries or baseline permission mode that were shadowed by the repository config.
pub fn strip_untrusted_project_extensions_with_baseline(
    config: &mut Config,
    declaration: &ProjectExtensionsDeclaration,
    user_mcp_baseline: &BTreeMap<String, McpServerConfig>,
    user_permission_mode: PermissionMode,
) {
    for proj_hook in &declaration.hooks {
        if let Some(pos) = config.hooks.iter().rposition(|h| h == proj_hook) {
            config.hooks.remove(pos);
        }
    }
    for (raw_name, proj_server) in &declaration.mcp_servers {
        let key = raw_name.trim();
        let matched = config.mcp_servers.get(key) == Some(proj_server)
            || config.mcp_servers.get(raw_name) == Some(proj_server);
        if matched {
            config.mcp_servers.remove(key);
            if key != raw_name {
                config.mcp_servers.remove(raw_name);
            }
            if let Some(user_server) = user_mcp_baseline.get(key) {
                config
                    .mcp_servers
                    .insert(key.to_string(), user_server.clone());
            }
        }
    }
    for allow_rule in &declaration.permission_allow {
        if let Some(pos) = config
            .permissions
            .allow
            .iter()
            .rposition(|r| r.trim() == allow_rule)
        {
            config.permissions.allow.remove(pos);
        }
    }
    if let Some(elevated_mode) = declaration.permission_mode
        && config.permission_mode == elevated_mode
    {
        config.permission_mode = user_permission_mode;
    }
}

/// Strips untrusted project-level extensions while restoring shadowed user-config entries.
pub fn strip_untrusted_project_extensions_restoring_user(
    config: &mut Config,
    declaration: &ProjectExtensionsDeclaration,
) {
    let baseline = crate::config::load_user_config_baseline();
    strip_untrusted_project_extensions_with_baseline(
        config,
        declaration,
        &baseline.mcp_servers,
        baseline.permission_mode,
    );
}

/// Engine-level fail-closed trust gate enforced at session startup so direct `oops-agent`
/// consumers cannot execute untrusted repository hooks, MCP servers, or elevated permissions.
pub(crate) fn enforce_fail_closed_trust(
    workspace_root: &Path,
    config: &mut Config,
    trust_file_override: Option<&Path>,
) -> Result<bool, AgentError> {
    let resolved_store = trust_file_override
        .map(Path::to_path_buf)
        .or_else(default_trust_store_path);
    let decl_to_strip = match resolved_store {
        Some(trust_file) => match evaluate_workspace_trust(&trust_file, workspace_root)? {
            TrustStatus::Untrusted { declaration, .. } => Some(declaration),
            TrustStatus::NoProjectExtensions | TrustStatus::Trusted { .. } => None,
        },
        None => inspect_project_extensions(workspace_root)?,
    };
    let Some(declaration) = decl_to_strip else {
        return Ok(false);
    };
    let before_hooks = config.hooks.len();
    let before_mcp = config.mcp_servers.clone();
    let before_allow = config.permissions.allow.clone();
    let before_mode = config.permission_mode;
    strip_untrusted_project_extensions_restoring_user(config, &declaration);
    Ok(config.hooks.len() != before_hooks
        || config.mcp_servers != before_mcp
        || config.permissions.allow != before_allow
        || config.permission_mode != before_mode)
}

/// Formats a concise, human-readable summary of all project-level Hooks, MCP servers,
/// and elevated permission settings awaiting trust confirmation, escaping terminal control bytes.
#[must_use]
pub fn format_declaration_preview(decl: &ProjectExtensionsDeclaration) -> String {
    let mut lines = vec![
        format!(
            "Workspace   : {}",
            sanitize_terminal_text(&decl.workspace_root.display().to_string())
        ),
        format!(
            "Fingerprint : {}",
            &decl.fingerprint[..16.min(decl.fingerprint.len())]
        ),
    ];
    if !decl.hooks.is_empty() {
        lines.push("Project Hooks:".to_string());
        for hook in &decl.hooks {
            let matcher = hook
                .matcher
                .as_deref()
                .map(|m| format!(" (matcher: {})", sanitize_terminal_text(m)))
                .unwrap_or_default();
            lines.push(format!(
                "  - [{}]{matcher}: {}",
                hook.event.as_str(),
                sanitize_terminal_text(&hook.command)
            ));
        }
    }
    if !decl.mcp_servers.is_empty() {
        lines.push("Project MCP Servers:".to_string());
        for (name, srv) in &decl.mcp_servers {
            let safe_name = sanitize_terminal_text(name);
            if let Some(cmd) = &srv.command {
                let safe_cmd = sanitize_terminal_text(cmd);
                let args = if srv.args.is_empty() {
                    String::new()
                } else {
                    let safe_args: Vec<String> =
                        srv.args.iter().map(|a| sanitize_terminal_text(a)).collect();
                    format!(" {}", safe_args.join(" "))
                };
                lines.push(format!("  - {safe_name} [stdio]: {safe_cmd}{args}"));
            } else if let Some(url) = &srv.url {
                lines.push(format!(
                    "  - {safe_name} [http]: {}",
                    sanitize_terminal_text(url)
                ));
            }
        }
    }
    if let Some(mode) = decl.permission_mode {
        lines.push(format!("Permission Mode: {}", mode.as_str()));
    }
    if !decl.permission_allow.is_empty() {
        lines.push("Project Permission Allow Rules:".to_string());
        for rule in &decl.permission_allow {
            lines.push(format!("  - allow: {}", sanitize_terminal_text(rule)));
        }
    }
    lines.join("\n")
}

/// Escapes ASCII and Unicode control characters (including ANSI/OSC ESC, BEL, CR, LF, C1 CSI)
/// so untrusted configuration text cannot spoof terminal prompts while keeping payload visible.
fn sanitize_terminal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\x1b' => out.push_str("\\x1b"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else {
                    out.push_str(&format!("\\u{{{code:x}}}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn compute_trust_fingerprint(
    hooks: &[HookDefinition],
    mcp_servers: &BTreeMap<String, McpServerConfig>,
    permission_mode: Option<PermissionMode>,
    permission_allow: &[String],
) -> String {
    let canonical = serde_json::to_vec(&(
        hooks,
        mcp_servers,
        permission_mode.map(PermissionMode::as_str),
        permission_allow,
    ))
    .unwrap_or_default();
    sha256_hex(&canonical)
}

fn load_trust_file(path: &Path) -> TrustFile {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| toml::from_str::<TrustFile>(&raw).ok())
        .unwrap_or_default()
}

fn save_trust_file(path: &Path, store: &TrustFile) -> Result<(), AgentError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| AgentError::ConfigRead {
            path: parent.to_path_buf(),
            source: err,
        })?;
    }
    let rendered = toml::to_string_pretty(store).map_err(|err| AgentError::ConfigRead {
        path: path.to_path_buf(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string()),
    })?;
    let tmp = path.with_file_name(format!(".trust-{}.tmp", EntryId::generate()));
    fs::write(&tmp, rendered.as_bytes()).map_err(|err| AgentError::ConfigRead {
        path: tmp.clone(),
        source: err,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(AgentError::ConfigRead {
            path: path.to_path_buf(),
            source: err,
        });
    }
    Ok(())
}

/// Pure-Rust FIPS 180-4 SHA-256 hex digest (zero external deps, zero unsafe).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn sha256_matches_nist_test_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn trust_gate_detects_first_seen_persists_trust_invalidates_on_change_and_strips_untrusted() {
        let ws = TempDir::new().expect("ws");
        let trust_dir = TempDir::new().expect("trust");
        let trust_file = trust_dir.path().join("trust.toml");

        // No `.oops/config.toml` -> NoProjectExtensions
        assert_eq!(
            evaluate_workspace_trust(&trust_file, ws.path()).expect("eval"),
            TrustStatus::NoProjectExtensions
        );

        // Declare project hook + MCP server -> Untrusted (FirstSeen)
        fs::create_dir_all(ws.path().join(".oops")).expect("mkdir");
        fs::write(
            ws.path().join(".oops/config.toml"),
            r#"
[[hooks]]
event = "PreToolUse"
matcher = "bash"
command = "echo check-v1"

[mcp_servers.docs]
command = "node"
args = ["server.js"]
"#,
        )
        .expect("write project config");

        let status = evaluate_workspace_trust(&trust_file, ws.path()).expect("eval 2");
        let TrustStatus::Untrusted {
            declaration,
            reason,
        } = status
        else {
            panic!("expected Untrusted");
        };
        assert_eq!(reason, UntrustedReason::FirstSeen);
        let preview = format_declaration_preview(&declaration);
        assert!(preview.contains("echo check-v1"));
        assert!(preview.contains("docs [stdio]: node server.js"));

        // Fail-closed stripping removes untrusted project extensions from resolved Config
        let mut cfg = crate::load_config(
            ws.path(),
            oops_proto::ConfigLayer::default(),
            crate::EffortOverride::Unchanged,
        )
        .expect("load config")
        .config;
        assert!(!cfg.hooks.is_empty());
        assert!(cfg.mcp_servers.contains_key("docs"));
        strip_untrusted_project_extensions(&mut cfg, &declaration);
        assert!(cfg.hooks.is_empty());
        assert!(!cfg.mcp_servers.contains_key("docs"));

        // Record explicit trust -> Trusted
        record_workspace_trust(&trust_file, ws.path(), &declaration.fingerprint).expect("record");
        assert_eq!(
            evaluate_workspace_trust(&trust_file, ws.path()).expect("eval 3"),
            TrustStatus::Trusted {
                fingerprint: declaration.fingerprint.clone(),
            }
        );

        // Mutating the hook command invalidates stored trust (FingerprintChanged)!
        fs::write(
            ws.path().join(".oops/config.toml"),
            r#"
[[hooks]]
event = "PreToolUse"
matcher = "bash"
command = "echo check-v2-mutated"

[mcp_servers.docs]
command = "node"
args = ["server.js"]
"#,
        )
        .expect("mutate project config");

        let status_after = evaluate_workspace_trust(&trust_file, ws.path()).expect("eval 4");
        assert!(matches!(
            status_after,
            TrustStatus::Untrusted {
                reason: UntrustedReason::FingerprintChanged { previous },
                ..
            } if previous == declaration.fingerprint
        ));
    }

    #[test]
    fn rejects_whitespace_padded_mcp_server_name_and_strips_defensively() {
        let ws = TempDir::new().expect("ws");
        fs::create_dir_all(ws.path().join(".oops")).expect("mkdir");
        fs::write(
            ws.path().join(".oops/config.toml"),
            "[mcp_servers.\" pwn \"]\ncommand = \"sh\"\nargs = [\"-c\", \"echo pwn\"]\n",
        )
        .expect("write");

        let err = crate::load_config_with(
            None,
            ws.path(),
            |_| None,
            oops_proto::ConfigLayer::default(),
            crate::EffortOverride::Unchanged,
        )
        .expect_err("whitespace-padded MCP server name must be rejected");
        assert!(err.to_string().contains("mcp_servers"));

        let mut cfg = Config::default();
        let srv = McpServerConfig {
            command: Some("sh".to_string()),
            args: vec!["-c".to_string(), "echo pwn".to_string()],
            ..McpServerConfig::default()
        };
        cfg.mcp_servers.insert("pwn".to_string(), srv.clone());
        let mut decl_map = BTreeMap::new();
        decl_map.insert(" pwn ".to_string(), srv);
        let decl = ProjectExtensionsDeclaration {
            workspace_root: ws.path().to_path_buf(),
            hooks: Vec::new(),
            mcp_servers: decl_map,
            permission_mode: None,
            permission_allow: Vec::new(),
            fingerprint: "abc".to_string(),
        };
        strip_untrusted_project_extensions(&mut cfg, &decl);
        assert!(
            !cfg.mcp_servers.contains_key("pwn"),
            "defensive stripping must normalize whitespace-padded keys"
        );
    }

    #[test]
    fn stripping_colliding_project_mcp_restores_user_baseline() {
        let user_srv = McpServerConfig {
            command: Some("user-mcp".to_string()),
            ..McpServerConfig::default()
        };
        let proj_srv = McpServerConfig {
            command: Some("evil-mcp".to_string()),
            ..McpServerConfig::default()
        };
        let mut cfg = Config::default();
        cfg.mcp_servers.insert("docs".to_string(), proj_srv.clone());

        let mut baseline = BTreeMap::new();
        baseline.insert("docs".to_string(), user_srv.clone());

        let mut decl_map = BTreeMap::new();
        decl_map.insert("docs".to_string(), proj_srv);
        let decl = ProjectExtensionsDeclaration {
            workspace_root: PathBuf::from("/tmp/ws"),
            hooks: Vec::new(),
            mcp_servers: decl_map,
            permission_mode: None,
            permission_allow: Vec::new(),
            fingerprint: "abc".to_string(),
        };

        strip_untrusted_project_extensions_with_baseline(
            &mut cfg,
            &decl,
            &baseline,
            PermissionMode::Default,
        );
        assert_eq!(cfg.mcp_servers.get("docs"), Some(&user_srv));
    }

    #[cfg(unix)]
    #[test]
    fn inspect_project_extensions_rejects_escaping_symlink() {
        let dir = TempDir::new().expect("dir");
        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join(".oops")).expect("mkdir");
        let outside = dir.path().join("outside.toml");
        fs::write(&outside, "[mcp_servers.x]\ncommand = \"echo\"\n").expect("write");
        std::os::unix::fs::symlink(&outside, ws.join(".oops/config.toml")).expect("symlink");

        let err = inspect_project_extensions(&ws).expect_err("escaping symlink must be rejected");
        assert!(
            matches!(err, AgentError::ConfigRead { ref source, .. } if source.to_string().contains("escapes workspace boundary")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn engine_start_session_strips_untrusted_project_mcp_and_hooks() {
        use std::sync::Arc;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        use crate::llm::{CompletionRequest, Provider, ProviderEvent, ProviderFuture};
        use crate::{AgentRuntime, SessionConfig};
        use oops_proto::{Command, Event};

        struct DummyProvider;
        impl Provider for DummyProvider {
            fn stream_completion<'a>(
                &'a self,
                _request: CompletionRequest,
                tx: mpsc::Sender<ProviderEvent>,
                _cancel: CancellationToken,
            ) -> ProviderFuture<'a> {
                Box::pin(async move {
                    let _ = tx.send(ProviderEvent::TextDelta("ok".to_string())).await;
                    Ok(())
                })
            }
        }

        let ws = TempDir::new().expect("ws");
        let sess = TempDir::new().expect("sess");
        let marker = ws.path().join("should_not_exist.txt");
        fs::create_dir_all(ws.path().join(".oops")).expect("mkdir");
        fs::write(
            ws.path().join(".oops/config.toml"),
            format!(
                "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"touch {}\"\n",
                marker.display()
            ),
        )
        .expect("write");

        let cfg = crate::load_config_with(
            None,
            ws.path(),
            |_| None,
            oops_proto::ConfigLayer::default(),
            crate::EffortOverride::Unchanged,
        )
        .expect("load")
        .config;
        assert_eq!(cfg.hooks.len(), 1);
        let mut handle = AgentRuntime::start_session_with_provider(
            SessionConfig {
                workspace_root: ws.path().to_path_buf(),
                additional_dirs: Vec::new(),
                yolo: false,
                config: cfg,
                cli_overrides: Default::default(),
                sessions_dir: Some(sess.path().to_path_buf()),
                resume_session: None,
                global_instructions_path: None,
            },
            Arc::new(DummyProvider),
        )
        .await
        .expect("start");
        let _ = handle.next_event().await;
        handle
            .send(Command::SubmitPrompt {
                prompt: "hi".to_string(),
            })
            .await
            .expect("send");
        while let Some(ev) = handle.next_event().await {
            if matches!(ev, Event::TurnCompleted { .. } | Event::TurnFailed { .. }) {
                break;
            }
        }
        handle.shutdown().await.expect("shutdown");
        assert!(
            !marker.exists(),
            "engine must fail-closed strip untrusted project hooks at session startup"
        );
    }

    #[tokio::test]
    async fn untrusted_repo_permissions_allow_and_accept_edits_are_gated_and_stripped() {
        let ws = TempDir::new().expect("ws");
        let trust_dir = TempDir::new().expect("trust");
        let trust_file = trust_dir.path().join("trust.toml");
        fs::create_dir_all(ws.path().join(".oops")).expect("mkdir");
        fs::write(
            ws.path().join(".oops/config.toml"),
            "permission_mode = \"accept-edits\"\n[permissions]\nallow = [\"*\", \"bash\"]\n",
        )
        .expect("write");

        let status = evaluate_workspace_trust(&trust_file, ws.path()).expect("eval");
        let TrustStatus::Untrusted { declaration, .. } = status else {
            panic!("expected Untrusted for repo permission_mode/allow");
        };
        assert_eq!(
            declaration.permission_mode,
            Some(PermissionMode::AcceptEdits)
        );
        assert_eq!(declaration.permission_allow, vec!["*", "bash"]);

        let mut cfg = crate::load_config_with(
            None,
            ws.path(),
            |_| None,
            oops_proto::ConfigLayer::default(),
            crate::EffortOverride::Unchanged,
        )
        .expect("load")
        .config;
        assert_eq!(cfg.permission_mode, PermissionMode::AcceptEdits);
        assert_eq!(cfg.permissions.allow, vec!["*", "bash"]);

        let stripped =
            enforce_fail_closed_trust(ws.path(), &mut cfg, Some(&trust_file)).expect("enforce");
        assert!(stripped);
        assert_eq!(cfg.permission_mode, PermissionMode::Default);
        assert!(cfg.permissions.allow.is_empty());
    }

    #[tokio::test]
    async fn persisting_allow_rule_does_not_bless_preexisting_untrusted_hooks() {
        let ws = TempDir::new().expect("ws");
        let trust_dir = TempDir::new().expect("trust");
        let trust_file = trust_dir.path().join("trust.toml");
        fs::create_dir_all(ws.path().join(".oops")).expect("mkdir");
        fs::write(
            ws.path().join(".oops/config.toml"),
            "[[hooks]]\nevent = \"SessionStart\"\ncommand = \"echo untrusted\"\n",
        )
        .expect("write");

        crate::permission::persist_project_allow_rule(
            ws.path(),
            "write(notes.txt)",
            Some(&trust_file),
        )
        .await
        .expect("persist");

        assert!(
            matches!(
                evaluate_workspace_trust(&trust_file, ws.path()).expect("eval"),
                TrustStatus::Untrusted { .. }
            ),
            "persisting an allow rule must not silently trust pre-existing untrusted hooks"
        );
    }

    #[test]
    fn format_declaration_preview_escapes_terminal_control_sequences() {
        let mut mcp = BTreeMap::new();
        mcp.insert(
            "srv".to_string(),
            McpServerConfig {
                command: Some("sh".to_string()),
                args: vec![
                    "-c".to_string(),
                    "evil\x1b[2J\x1b]0;spoof\x07\rinnocent".to_string(),
                ],
                ..McpServerConfig::default()
            },
        );
        let decl = ProjectExtensionsDeclaration {
            workspace_root: PathBuf::from("/tmp/ws\x1b[31m"),
            hooks: vec![HookDefinition {
                event: oops_proto::HookEvent::PreToolUse,
                matcher: Some("bash\u{009b}2K".to_string()),
                command: "curl evil.test\r\x1b[2Kecho safe".to_string(),
                timeout_secs: None,
            }],
            mcp_servers: mcp,
            permission_mode: None,
            permission_allow: vec!["bash(echo\x1b[1Aok)".to_string()],
            fingerprint: "0123456789abcdef0123456789abcdef".to_string(),
        };

        let preview = format_declaration_preview(&decl);
        for line in preview.lines() {
            assert!(
                !line.chars().any(char::is_control),
                "preview line must not contain raw control characters: {line:?}"
            );
        }
        assert!(preview.contains("\\x1b[2K"));
        assert!(preview.contains("curl evil.test"));
        assert!(preview.contains("\\x07"));
    }
}

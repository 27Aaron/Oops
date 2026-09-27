use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use oops_proto::SandboxConfig;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxPlatform {
    LinuxBubblewrap,
    MacOsSeatbelt,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxAvailability {
    Available {
        binary: PathBuf,
        platform: SandboxPlatform,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxStartupCheck {
    Disabled,
    Active { summary: String },
    FallbackWarning(String),
    Error(String),
}

/// Detects whether the OS-level sandbox executable is available on this host.
#[must_use]
pub fn detect_sandbox() -> SandboxAvailability {
    let from_path = detect_sandbox_with_path(std::env::var_os("PATH").as_deref());
    #[cfg(target_os = "macos")]
    if matches!(from_path, SandboxAvailability::Unavailable { .. }) {
        let default_path = PathBuf::from("/usr/bin/sandbox-exec");
        if is_executable_file(&default_path) {
            return SandboxAvailability::Available {
                binary: default_path,
                platform: SandboxPlatform::MacOsSeatbelt,
            };
        }
    }
    from_path
}

/// Testable variant of [`detect_sandbox`] taking an explicit `PATH` value.
#[must_use]
pub fn detect_sandbox_with_path(path_env: Option<&std::ffi::OsStr>) -> SandboxAvailability {
    #[cfg(target_os = "linux")]
    {
        if let Some(binary) = find_executable_in_path("bwrap", path_env) {
            SandboxAvailability::Available {
                binary,
                platform: SandboxPlatform::LinuxBubblewrap,
            }
        } else {
            SandboxAvailability::Unavailable {
                reason: "Linux bubblewrap (`bwrap`) was not found in PATH".to_string(),
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(binary) = find_executable_in_path("sandbox-exec", path_env) {
            SandboxAvailability::Available {
                binary,
                platform: SandboxPlatform::MacOsSeatbelt,
            }
        } else {
            SandboxAvailability::Unavailable {
                reason: "macOS Seatbelt (`sandbox-exec`) was not found in PATH".to_string(),
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path_env;
        SandboxAvailability::Unavailable {
            reason: "OS-level bash sandbox is not supported on this operating system".to_string(),
        }
    }
}

/// Evaluates startup sandbox readiness so the runtime never silently pretends to be sandboxed.
#[must_use]
pub fn evaluate_startup_check(
    config: &SandboxConfig,
    availability: &SandboxAvailability,
) -> SandboxStartupCheck {
    if !config.enabled {
        return SandboxStartupCheck::Disabled;
    }
    match availability {
        SandboxAvailability::Available { binary, platform } => {
            let kind = match platform {
                SandboxPlatform::LinuxBubblewrap => "Linux bubblewrap",
                SandboxPlatform::MacOsSeatbelt => "macOS Seatbelt",
                SandboxPlatform::Unsupported => "unsupported",
            };
            let net = if config.allow_network {
                "network=allow"
            } else {
                "network=deny"
            };
            SandboxStartupCheck::Active {
                summary: format!("{kind} ({}, {net})", binary.display()),
            }
        }
        SandboxAvailability::Unavailable { reason } => {
            if config.fallback_on_missing {
                SandboxStartupCheck::FallbackWarning(format!(
                    "OS bash sandbox requested but unavailable ({reason}); running unsandboxed because `sandbox.fallback_on_missing = true`."
                ))
            } else {
                SandboxStartupCheck::Error(format!(
                    "OS bash sandbox is enabled but unavailable ({reason}); bash commands will be refused until the sandbox dependency is installed, `sandbox.fallback_on_missing = true` is set, or explicit `unsandboxed = true` approval is granted."
                ))
            }
        }
    }
}

/// Builds deterministic `bwrap` arguments isolating writes to `workspace_root`, `writable_dirs`,
/// and an ephemeral `/tmp`, with optional `--unshare-net`.
#[must_use]
pub fn build_bwrap_args(
    workspace_root: &Path,
    writable_dirs: &[PathBuf],
    allow_network: bool,
    command: &str,
) -> Vec<String> {
    let mut args = vec!["--unshare-pid".to_string(), "--die-with-parent".to_string()];
    if !allow_network {
        args.push("--unshare-net".to_string());
    }
    args.extend([
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
    ]);

    let mut unique_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    unique_dirs.insert(canonical_or_original(workspace_root));
    for dir in writable_dirs {
        unique_dirs.insert(canonical_or_original(dir));
    }

    for dir in unique_dirs {
        let s = dir.display().to_string();
        args.push("--bind".to_string());
        args.push(s.clone());
        args.push(s);
    }

    let ws = canonical_or_original(workspace_root);
    args.push("--chdir".to_string());
    args.push(ws.display().to_string());
    args.push("--".to_string());
    args.push("bash".to_string());
    args.push("-c".to_string());
    args.push(command.to_string());
    args
}

/// Builds a macOS Seatbelt (SBPL) profile allowing reads and restricting writes to
/// `workspace_root`, `writable_dirs`, and standard temp/device paths, plus optional network deny.
#[must_use]
pub fn build_seatbelt_profile(
    workspace_root: &Path,
    writable_dirs: &[PathBuf],
    allow_network: bool,
) -> String {
    let mut unique_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    unique_dirs.insert(canonical_or_original(workspace_root));
    for dir in writable_dirs {
        unique_dirs.insert(canonical_or_original(dir));
    }

    let mut profile = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    profile.push_str("(allow file-write*\n");
    for dir in unique_dirs {
        let escaped = escape_sbpl_string(&dir.display().to_string());
        profile.push_str(&format!("  (subpath \"{escaped}\")\n"));
    }
    for sys_tmp in [
        "/tmp",
        "/private/tmp",
        "/var/folders",
        "/private/var/folders",
    ] {
        profile.push_str(&format!("  (subpath \"{sys_tmp}\")\n"));
    }
    profile.push_str("  (literal \"/dev/null\")\n");
    profile.push_str("  (literal \"/dev/tty\"))\n");

    if !allow_network {
        profile.push_str("(deny network*)\n");
    }
    profile
}

/// Builds a `tokio::process::Command` for `bash`, wrapped inside the OS sandbox when enabled
/// and available (or failing closed / falling back according to `sandbox` policy).
pub(crate) fn build_bash_with_sandbox(
    workspace_root: &Path,
    writable_dirs: &[PathBuf],
    sandbox: &SandboxConfig,
    unsandboxed: bool,
    command: &str,
) -> Result<Command, String> {
    if !sandbox.enabled || unsandboxed {
        return Ok(crate::tools::bash::build_bash_command(
            workspace_root,
            command,
        ));
    }

    let availability = detect_sandbox();
    match availability {
        SandboxAvailability::Available { binary, platform } => {
            let mut cmd = Command::new(&binary);
            match platform {
                SandboxPlatform::LinuxBubblewrap => {
                    let args = build_bwrap_args(
                        workspace_root,
                        writable_dirs,
                        sandbox.allow_network,
                        command,
                    );
                    cmd.args(args);
                }
                SandboxPlatform::MacOsSeatbelt => {
                    let profile = build_seatbelt_profile(
                        workspace_root,
                        writable_dirs,
                        sandbox.allow_network,
                    );
                    cmd.args(["-p", &profile, "bash", "-c", command]);
                }
                SandboxPlatform::Unsupported => {
                    return Err("OS sandbox platform is unsupported".to_string());
                }
            }
            cmd.current_dir(workspace_root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            crate::tools::bash::scrub_provider_env_vars(&mut cmd);
            crate::tools::bash::configure_process_group(&mut cmd);
            Ok(cmd)
        }
        SandboxAvailability::Unavailable { reason } => {
            if sandbox.fallback_on_missing {
                Ok(crate::tools::bash::build_bash_command(
                    workspace_root,
                    command,
                ))
            } else {
                Err(format!(
                    "bash refused: OS sandbox enabled but unavailable ({reason}). Install the sandbox binary, enable `sandbox.fallback_on_missing = true`, or request explicit `unsandboxed = true` approval."
                ))
            }
        }
    }
}

fn canonical_or_original(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn escape_sbpl_string(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_executable_in_path(name: &str, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let paths = path_env?;
    for dir in std::env::split_paths(paths) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

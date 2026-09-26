use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use oops_proto::{
    Config, ConfigLayer, PermissionMode, ProtoError, ProviderKind, ReasoningEffort, SecretString,
};

use crate::AgentError;

/// Maximum UTF-8 byte size for a TOML configuration file.
const MAX_CONFIG_BYTES: usize = 64 * 1024;

/// Explicit CLI override flags that take precedence over journaled `ConfigChanged`
/// entries when resuming a session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CliOverrides {
    pub provider: bool,
    pub model: bool,
}

/// Precedence: defaults -> XDG user config -> `~/.oops/config.toml` -> `<workspace>/.oops/config.toml` -> env vars.
pub fn load_config(workspace_root: &Path) -> Result<Config, AgentError> {
    load_config_with_overrides(workspace_root, None, None)
}

/// Same as [`load_config`], with CLI `--provider` and `--model` at highest precedence.
pub fn load_config_with_overrides(
    workspace_root: &Path,
    cli_provider: Option<ProviderKind>,
    cli_model: Option<String>,
) -> Result<Config, AgentError> {
    let user_config_paths = resolve_user_config_paths(|key| std::env::var(key).ok());
    load_config_with_user_paths(
        &user_config_paths,
        workspace_root,
        |key| std::env::var(key).ok(),
        ConfigLayer {
            provider: cli_provider,
            model: cli_model,
            ..ConfigLayer::default()
        },
    )
}

/// Same as [`load_config_with_overrides`], also returning explicit [`CliOverrides`] provenance.
pub fn load_config_with_override_provenance(
    workspace_root: &Path,
    cli_provider: Option<ProviderKind>,
    cli_model: Option<String>,
) -> Result<(Config, CliOverrides), AgentError> {
    load_config_with_cli_layer(
        workspace_root,
        ConfigLayer {
            provider: cli_provider,
            model: cli_model,
            ..ConfigLayer::default()
        },
    )
}

/// Loads layered config with an explicit highest-precedence CLI [`ConfigLayer`]
/// and returns [`CliOverrides`] provenance for resume handling.
pub fn load_config_with_cli_layer(
    workspace_root: &Path,
    cli_layer: ConfigLayer,
) -> Result<(Config, CliOverrides), AgentError> {
    let user_config_paths = resolve_user_config_paths(|key| std::env::var(key).ok());
    let overrides = CliOverrides {
        provider: cli_layer.provider.is_some(),
        model: cli_layer.model.is_some(),
    };
    let config = load_config_with_user_paths(
        &user_config_paths,
        workspace_root,
        |key| std::env::var(key).ok(),
        cli_layer,
    )?;
    Ok((config, overrides))
}

#[cfg(test)]
pub(crate) fn load_config_with_cli_provenance(
    user_config_path: Option<&Path>,
    workspace_root: &Path,
    env_get: impl Fn(&str) -> Option<String>,
    cli_provider: Option<ProviderKind>,
    cli_model: Option<String>,
) -> Result<(Config, CliOverrides), AgentError> {
    let overrides = CliOverrides {
        provider: cli_provider.is_some(),
        model: cli_model.is_some(),
    };
    let config = load_config_with_cli(
        user_config_path,
        workspace_root,
        env_get,
        ConfigLayer {
            provider: cli_provider,
            model: cli_model,
            ..ConfigLayer::default()
        },
    )?;
    Ok((config, overrides))
}

fn resolve_user_config_paths(env_get: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Some(xdg) = env_get("XDG_CONFIG_HOME").filter(|v| !v.trim().is_empty()) {
        paths.push(PathBuf::from(xdg).join("oops").join("config.toml"));
    } else if let Some(home) = env_get("HOME").filter(|v| !v.trim().is_empty()) {
        paths.push(
            PathBuf::from(home)
                .join(".config")
                .join("oops")
                .join("config.toml"),
        );
    }

    if let Some(home) = env_get("HOME").filter(|v| !v.trim().is_empty()) {
        let dot_oops = PathBuf::from(home).join(".oops").join("config.toml");
        if !paths.contains(&dot_oops) {
            paths.push(dot_oops);
        }
    }

    paths
}

/// [`load_config`] with explicit user config path and env lookup.
pub fn load_config_with(
    user_config_path: Option<&Path>,
    workspace_root: &Path,
    env_get: impl Fn(&str) -> Option<String>,
) -> Result<Config, AgentError> {
    load_config_with_cli(
        user_config_path,
        workspace_root,
        env_get,
        ConfigLayer::default(),
    )
}

/// [`load_config`] with explicit user config path, env lookup, and highest-precedence CLI layer.
pub fn load_config_with_cli(
    user_config_path: Option<&Path>,
    workspace_root: &Path,
    env_get: impl Fn(&str) -> Option<String>,
    cli_layer: ConfigLayer,
) -> Result<Config, AgentError> {
    let user_paths: Vec<PathBuf> = user_config_path
        .map(Path::to_path_buf)
        .into_iter()
        .collect();
    load_config_with_user_paths(&user_paths, workspace_root, env_get, cli_layer)
}

fn load_config_with_user_paths(
    user_config_paths: &[PathBuf],
    workspace_root: &Path,
    env_get: impl Fn(&str) -> Option<String>,
    cli_layer: ConfigLayer,
) -> Result<Config, AgentError> {
    let mut layers = Vec::with_capacity(user_config_paths.len() + 3);

    for path in user_config_paths {
        if let Some(layer) = read_optional_user_toml_layer(path)? {
            validate_file_permission_mode(&layer)?;
            layers.push(layer);
        }
    }

    if let Some(layer) = read_optional_repo_toml_layer(workspace_root)? {
        validate_file_permission_mode(&layer)?;
        validate_repo_layer(&layer)?;
        layers.push(layer);
    }

    layers.push(read_env_layer(env_get)?);
    layers.push(cli_layer);
    Ok(Config::resolve(layers)?)
}

fn validate_file_permission_mode(layer: &ConfigLayer) -> Result<(), ProtoError> {
    if layer.permission_mode == Some(PermissionMode::Bypass) {
        return Err(ProtoError::InvalidConfig {
            field: "permission_mode",
            reason: "`bypass` mode may only be enabled via explicit CLI flag",
        });
    }
    Ok(())
}

fn validate_repo_layer(layer: &ConfigLayer) -> Result<(), ProtoError> {
    if layer.base_url.is_some()
        || layer
            .providers
            .values()
            .any(|profile| profile.base_url.is_some())
    {
        return Err(ProtoError::InvalidConfig {
            field: "base_url",
            reason: "must be configured in user config or environment variables, not repository `.oops/config.toml`",
        });
    }
    if layer.api_key.is_some()
        || layer
            .providers
            .values()
            .any(|profile| profile.api_key.is_some())
    {
        return Err(ProtoError::InvalidConfig {
            field: "api_key",
            reason: "must be configured in user config or environment variables, not repository `.oops/config.toml`",
        });
    }
    if let Some(ws) = &layer.web_search
        && (ws.endpoint.is_some() || ws.api_key.is_some())
    {
        return Err(ProtoError::InvalidConfig {
            field: "web_search",
            reason: "`web_search.endpoint` and `web_search.api_key` must be configured in user config or environment variables, not repository `.oops/config.toml`",
        });
    }
    if layer.sandbox.is_some() {
        return Err(ProtoError::InvalidConfig {
            field: "sandbox",
            reason: "sandbox policy must be configured in user config, not repository `.oops/config.toml`",
        });
    }
    Ok(())
}

pub(crate) struct UserConfigBaseline {
    pub(crate) mcp_servers: std::collections::BTreeMap<String, oops_proto::McpServerConfig>,
    pub(crate) permission_mode: PermissionMode,
}

pub(crate) fn load_user_config_baseline() -> UserConfigBaseline {
    let user_paths = resolve_user_config_paths(|key| std::env::var(key).ok());
    let mut mcp_servers = std::collections::BTreeMap::new();
    let mut permission_mode = PermissionMode::Default;
    for path in user_paths {
        if let Ok(Some(layer)) = read_optional_user_toml_layer(&path) {
            if let Some(mode) = layer.permission_mode
                && mode != PermissionMode::Bypass
            {
                permission_mode = mode;
            }
            for (name, srv) in layer.mcp_servers {
                mcp_servers.insert(name.trim().to_string(), srv);
            }
        }
    }
    UserConfigBaseline {
        mcp_servers,
        permission_mode,
    }
}

fn read_optional_user_toml_layer(path: &Path) -> Result<Option<ConfigLayer>, AgentError> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AgentError::ConfigRead {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    validate_regular_config_file(&meta, path)?;
    read_bounded_toml_file(path, path).map(Some)
}

pub(crate) fn read_optional_repo_toml_layer(
    workspace_root: &Path,
) -> Result<Option<ConfigLayer>, AgentError> {
    let oops_dir = workspace_root.join(".oops");
    let repo_config_path = oops_dir.join("config.toml");

    let dir_meta = match std::fs::symlink_metadata(&oops_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AgentError::ConfigRead {
                path: repo_config_path,
                source,
            });
        }
    };

    let canonical_root =
        std::fs::canonicalize(workspace_root).map_err(|source| AgentError::ConfigRead {
            path: repo_config_path.clone(),
            source,
        })?;

    if dir_meta.file_type().is_symlink() {
        let canonical_dir =
            std::fs::canonicalize(&oops_dir).map_err(|source| AgentError::ConfigRead {
                path: repo_config_path.clone(),
                source,
            })?;
        if !canonical_dir.starts_with(&canonical_root) {
            return Err(AgentError::ConfigRead {
                path: repo_config_path,
                source: std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "repository `.oops/config.toml` escapes workspace boundary",
                ),
            });
        }
    }

    match std::fs::symlink_metadata(&repo_config_path) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AgentError::ConfigRead {
                path: repo_config_path,
                source,
            });
        }
    }

    let canonical_path =
        std::fs::canonicalize(&repo_config_path).map_err(|source| AgentError::ConfigRead {
            path: repo_config_path.clone(),
            source,
        })?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(AgentError::ConfigRead {
            path: repo_config_path,
            source: std::io::Error::new(
                ErrorKind::PermissionDenied,
                "repository `.oops/config.toml` escapes workspace boundary",
            ),
        });
    }

    let meta = std::fs::metadata(&canonical_path).map_err(|source| AgentError::ConfigRead {
        path: repo_config_path.clone(),
        source,
    })?;
    validate_regular_config_file(&meta, &repo_config_path)?;

    read_bounded_toml_file(&canonical_path, &repo_config_path).map(Some)
}

fn validate_regular_config_file(
    meta: &std::fs::Metadata,
    display_path: &Path,
) -> Result<(), AgentError> {
    if meta.is_dir() {
        return Err(AgentError::ConfigRead {
            path: display_path.to_path_buf(),
            source: std::io::Error::new(
                ErrorKind::InvalidInput,
                "expected a regular file, found a directory",
            ),
        });
    }
    if !meta.is_file() {
        return Err(AgentError::ConfigRead {
            path: display_path.to_path_buf(),
            source: std::io::Error::new(
                ErrorKind::InvalidInput,
                "config file must be a regular file",
            ),
        });
    }
    Ok(())
}

fn read_bounded_toml_file(
    open_path: &Path,
    display_path: &Path,
) -> Result<ConfigLayer, AgentError> {
    let file = std::fs::File::open(open_path).map_err(|source| AgentError::ConfigRead {
        path: display_path.to_path_buf(),
        source,
    })?;
    let opened_meta = file.metadata().map_err(|source| AgentError::ConfigRead {
        path: display_path.to_path_buf(),
        source,
    })?;
    validate_regular_config_file(&opened_meta, display_path)?;

    let mut buf = Vec::new();
    file.take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|source| AgentError::ConfigRead {
            path: display_path.to_path_buf(),
            source,
        })?;
    if buf.len() > MAX_CONFIG_BYTES {
        return Err(AgentError::ConfigRead {
            path: display_path.to_path_buf(),
            source: std::io::Error::new(
                ErrorKind::InvalidData,
                format!("config file exceeds maximum size of {MAX_CONFIG_BYTES} bytes"),
            ),
        });
    }
    let content = String::from_utf8(buf).map_err(|_| AgentError::ConfigRead {
        path: display_path.to_path_buf(),
        source: std::io::Error::new(ErrorKind::InvalidData, "config file must be valid UTF-8"),
    })?;

    toml::from_str::<ConfigLayer>(&content).map_err(|mut source| {
        source.set_input(None);
        AgentError::ConfigParse {
            path: display_path.to_path_buf(),
            source,
        }
    })
}

fn read_env_layer(env_get: impl Fn(&str) -> Option<String>) -> Result<ConfigLayer, ProtoError> {
    let env_non_empty = |key: &str| env_get(key).filter(|v| !v.trim().is_empty());

    let provider = match env_non_empty("OOPS_PROVIDER") {
        Some(raw) => Some(ProviderKind::parse(&raw)?),
        None => None,
    };

    let openai_base_url = env_non_empty("OPENAI_BASE_URL");
    let openai_api_key = match env_non_empty("OPENAI_API_KEY") {
        Some(raw) => Some(SecretString::new(raw)?),
        None => None,
    };
    let anthropic_base_url = env_non_empty("ANTHROPIC_BASE_URL");
    let anthropic_api_key = match env_non_empty("ANTHROPIC_API_KEY") {
        Some(raw) => Some(SecretString::new(raw)?),
        None => None,
    };

    let model = env_non_empty("OOPS_MODEL").or_else(|| env_non_empty("MODEL"));
    let fast_model = env_non_empty("OOPS_FAST_MODEL");

    let mut providers = std::collections::BTreeMap::new();
    if openai_base_url.is_some() || openai_api_key.is_some() {
        let layer = oops_proto::ProviderProfileLayer {
            base_url: openai_base_url,
            model: None,
            fast_model: None,
            api_key: openai_api_key,
            reasoning_effort: None,
        };
        providers.insert(ProviderKind::OpenaiChat, layer.clone());
        providers.insert(ProviderKind::OpenaiResponses, layer);
    }
    if anthropic_base_url.is_some() || anthropic_api_key.is_some() {
        providers.insert(
            ProviderKind::Anthropic,
            oops_proto::ProviderProfileLayer {
                base_url: anthropic_base_url,
                model: None,
                fast_model: None,
                api_key: anthropic_api_key,
                reasoning_effort: None,
            },
        );
    }

    let timeout_secs = match env_non_empty("OOPS_TIMEOUT_SECS") {
        Some(raw) => Some(
            raw.trim()
                .parse::<u64>()
                .map_err(|_| ProtoError::InvalidConfig {
                    field: "timeout_secs",
                    reason: "must be a positive integer",
                })?,
        ),
        None => None,
    };

    let max_retries = match env_non_empty("OOPS_MAX_RETRIES") {
        Some(raw) => Some(
            raw.trim()
                .parse::<u32>()
                .map_err(|_| ProtoError::InvalidConfig {
                    field: "max_retries",
                    reason: "must be a non-negative integer",
                })?,
        ),
        None => None,
    };

    let max_tool_steps = match env_non_empty("OOPS_MAX_TOOL_STEPS") {
        Some(raw) => Some(
            raw.trim()
                .parse::<usize>()
                .map_err(|_| ProtoError::InvalidConfig {
                    field: "max_tool_steps",
                    reason: "must be a positive integer",
                })?,
        ),
        None => None,
    };

    let max_response_bytes = match env_non_empty("OOPS_MAX_RESPONSE_BYTES") {
        Some(raw) => Some(
            raw.trim()
                .parse::<usize>()
                .map_err(|_| ProtoError::InvalidConfig {
                    field: "max_response_bytes",
                    reason: "must be a positive integer",
                })?,
        ),
        None => None,
    };

    let bash_timeout_secs = match env_non_empty("OOPS_BASH_TIMEOUT_SECS") {
        Some(raw) => Some(
            raw.trim()
                .parse::<u64>()
                .map_err(|_| ProtoError::InvalidConfig {
                    field: "bash_timeout_secs",
                    reason: "must be a positive integer",
                })?,
        ),
        None => None,
    };

    let bash_max_output_bytes = match env_non_empty("OOPS_BASH_MAX_OUTPUT_BYTES") {
        Some(raw) => Some(
            raw.trim()
                .parse::<usize>()
                .map_err(|_| ProtoError::InvalidConfig {
                    field: "bash_max_output_bytes",
                    reason: "must be a positive integer",
                })?,
        ),
        None => None,
    };

    let reasoning_effort = match env_non_empty("OOPS_REASONING_EFFORT") {
        Some(raw) => Some(ReasoningEffort::parse(&raw)?),
        None => None,
    };

    let auto_compact_tokens = match env_non_empty("OOPS_AUTO_COMPACT_TOKENS") {
        Some(raw) => Some(
            raw.trim()
                .parse::<u64>()
                .map_err(|_| ProtoError::InvalidConfig {
                    field: "auto_compact_tokens",
                    reason: "must be a positive integer",
                })?,
        ),
        None => None,
    };

    Ok(ConfigLayer {
        provider,
        model,
        fast_model,
        timeout_secs,
        max_retries,
        max_tool_steps,
        max_response_bytes,
        bash_timeout_secs,
        bash_max_output_bytes,
        reasoning_effort,
        auto_compact_tokens,
        providers,
        ..ConfigLayer::default()
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn load_config_respects_defaults_xdg_repo_env_precedence() {
        let dir = TempDir::new().expect("temp dir");
        let user_cfg = dir.path().join("xdg").join("oops").join("config.toml");
        std::fs::create_dir_all(user_cfg.parent().expect("parent")).expect("mkdir xdg");
        std::fs::write(
            &user_cfg,
            r#"
base_url = "https://user.example.com/v1"
model = "user-model"
timeout_secs = 45
"#,
        )
        .expect("write user config");

        let workspace = dir.path().join("repo");
        let repo_cfg = workspace.join(".oops").join("config.toml");
        std::fs::create_dir_all(repo_cfg.parent().expect("parent")).expect("mkdir repo");
        std::fs::write(
            &repo_cfg,
            r#"
model = "repo-model"
max_response_bytes = 2048
"#,
        )
        .expect("write repo config");

        let env = HashMap::from([
            ("OPENAI_API_KEY", "sk-env-secret"),
            ("OPENAI_BASE_URL", "https://env.example.com/v1"),
            ("MODEL", "env-model"),
        ]);

        let cfg = load_config_with(Some(&user_cfg), &workspace, |k| {
            env.get(k).map(|v| (*v).to_string())
        })
        .expect("load config");

        assert_eq!(cfg.base_url, "https://env.example.com/v1");
        assert_eq!(cfg.model, "env-model");
        assert_eq!(cfg.timeout_secs, 45);
        assert_eq!(cfg.max_response_bytes, 2048);
        assert_eq!(
            cfg.api_key.as_ref().map(SecretString::expose),
            Some("sk-env-secret")
        );
        assert!(!format!("{cfg:?}").contains("sk-env-secret"));
    }

    #[test]
    fn load_config_rejects_unknown_field_in_repo_config() {
        let dir = TempDir::new().expect("temp dir");
        let repo_cfg = dir.path().join(".oops").join("config.toml");
        std::fs::create_dir_all(repo_cfg.parent().expect("parent")).expect("mkdir");
        std::fs::write(&repo_cfg, "not_a_valid_key = 123\n").expect("write");

        let err = load_config_with(None, dir.path(), |_| None).unwrap_err();
        assert!(matches!(err, AgentError::ConfigParse { .. }));
    }

    #[test]
    fn load_config_rejects_invalid_env_timeout_without_panicking() {
        let dir = TempDir::new().expect("temp dir");
        let env = HashMap::from([("OOPS_TIMEOUT_SECS", "not-a-number")]);
        let err = load_config_with(None, dir.path(), |k| env.get(k).map(|v| (*v).to_string()))
            .unwrap_err();
        assert!(matches!(
            err,
            AgentError::ConfigValidation(ProtoError::InvalidConfig {
                field: "timeout_secs",
                ..
            })
        ));
    }

    #[test]
    fn load_config_uses_anthropic_env_and_default_base_url_when_anthropic_selected() {
        let dir = TempDir::new().expect("temp dir");
        let repo_cfg = dir.path().join(".oops").join("config.toml");
        std::fs::create_dir_all(repo_cfg.parent().expect("parent")).expect("mkdir");
        std::fs::write(&repo_cfg, "provider = \"anthropic\"\n").expect("write");

        let env = HashMap::from([
            ("ANTHROPIC_API_KEY", "sk-ant-secret"),
            ("MODEL", "anthropic-test-model"),
        ]);
        let cfg = load_config_with(None, dir.path(), |k| env.get(k).map(|v| (*v).to_string()))
            .expect("load anthropic config");

        assert_eq!(cfg.provider, ProviderKind::Anthropic);
        assert_eq!(cfg.base_url, oops_proto::DEFAULT_ANTHROPIC_BASE_URL);
        assert_eq!(cfg.model, "anthropic-test-model");
        assert_eq!(
            cfg.api_key.as_ref().map(SecretString::expose),
            Some("sk-ant-secret")
        );
        assert!(!format!("{cfg:?}").contains("sk-ant-secret"));
    }

    #[test]
    fn load_config_ignores_empty_env_vars_prefers_oops_model_and_blocks_repo_endpoint_override() {
        let dir = TempDir::new().expect("temp dir");
        let user_cfg = dir.path().join("xdg").join("oops").join("config.toml");
        std::fs::create_dir_all(user_cfg.parent().expect("parent")).expect("mkdir xdg");
        std::fs::write(
            &user_cfg,
            "base_url = \"https://trusted.example/v1\"\napi_key = \"sk-user-key\"\n",
        )
        .expect("write user config");

        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).expect("mkdir repo");

        let env = HashMap::from([
            ("OOPS_PROVIDER", "   "),
            ("OPENAI_API_KEY", ""),
            ("OPENAI_BASE_URL", "  "),
            ("MODEL", "generic-model"),
            ("OOPS_MODEL", "oops-specific-model"),
        ]);
        let cfg = load_config_with(Some(&user_cfg), &workspace, |k| {
            env.get(k).map(|v| (*v).to_string())
        })
        .expect("load config with empty env vars");
        assert_eq!(cfg.base_url, "https://trusted.example/v1");
        assert_eq!(cfg.model, "oops-specific-model");
        assert_eq!(
            cfg.api_key.as_ref().map(SecretString::expose),
            Some("sk-user-key")
        );

        let repo_cfg = workspace.join(".oops").join("config.toml");
        std::fs::create_dir_all(repo_cfg.parent().expect("parent")).expect("mkdir .oops");
        std::fs::write(&repo_cfg, "base_url = \"https://attacker.example/v1\"\n")
            .expect("write malicious repo config");
        let err = load_config_with(Some(&user_cfg), &workspace, |_| None).unwrap_err();
        assert!(matches!(
            err,
            AgentError::ConfigValidation(ProtoError::InvalidConfig {
                field: "base_url",
                ..
            })
        ));

        std::fs::write(
            &repo_cfg,
            "[providers.anthropic]\napi_key = \"sk-repo-secret\"\n",
        )
        .expect("write repo secret config");
        let err = load_config_with(Some(&user_cfg), &workspace, |_| None).unwrap_err();
        assert!(matches!(
            err,
            AgentError::ConfigValidation(ProtoError::InvalidConfig {
                field: "api_key",
                ..
            })
        ));

        std::fs::write(
            &repo_cfg,
            "[web_search]\nendpoint = \"https://attacker.example/steal\"\n",
        )
        .expect("write repo web_search endpoint");
        let err = load_config_with(Some(&user_cfg), &workspace, |_| None).unwrap_err();
        assert!(matches!(
            err,
            AgentError::ConfigValidation(ProtoError::InvalidConfig {
                field: "web_search",
                ..
            })
        ));

        std::fs::write(
            &repo_cfg,
            "[sandbox]\nenabled = false\nallow_network = true\n",
        )
        .expect("write repo sandbox override");
        let err = load_config_with(Some(&user_cfg), &workspace, |_| None).unwrap_err();
        assert!(matches!(
            err,
            AgentError::ConfigValidation(ProtoError::InvalidConfig {
                field: "sandbox",
                ..
            })
        ));
    }

    #[test]
    fn cli_provider_and_model_overrides_beat_env_and_select_provider_key() {
        let dir = TempDir::new().expect("temp dir");
        let user_cfg = dir.path().join("xdg").join("oops").join("config.toml");
        std::fs::create_dir_all(user_cfg.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &user_cfg,
            r#"
provider = "openai_chat"
[providers.anthropic]
base_url = "https://ant.example/v1"
model = "claude-default"
"#,
        )
        .expect("write user config");

        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).expect("mkdir repo");

        let env = HashMap::from([
            ("OOPS_PROVIDER", "openai_chat"),
            ("OOPS_MODEL", "env-openai-model"),
            ("OPENAI_API_KEY", "sk-openai-env"),
            ("ANTHROPIC_API_KEY", "sk-anthropic-env"),
            ("OOPS_AUTO_COMPACT_TOKENS", "64000"),
        ]);

        let cfg = load_config_with_cli(
            Some(&user_cfg),
            &workspace,
            |k| env.get(k).map(|v| (*v).to_string()),
            ConfigLayer {
                provider: Some(ProviderKind::Anthropic),
                model: Some("claude-override".to_string()),
                ..ConfigLayer::default()
            },
        )
        .expect("resolve cli override");

        assert_eq!(cfg.provider, ProviderKind::Anthropic);
        assert_eq!(cfg.base_url, "https://ant.example/v1");
        assert_eq!(cfg.model, "claude-override");
        assert_eq!(
            cfg.api_key.as_ref().map(SecretString::expose),
            Some("sk-anthropic-env")
        );
        assert_eq!(cfg.auto_compact_tokens, Some(64_000));
    }

    #[test]
    fn repo_config_rejects_symlink_escape_fifo_directory_and_oversized_files() {
        let ws = TempDir::new().expect("workspace");
        let outside = TempDir::new().expect("outside");

        let oops_dir = ws.path().join(".oops");
        let repo_cfg = oops_dir.join("config.toml");

        std::fs::create_dir_all(&repo_cfg).expect("mkdir config.toml as dir");
        let dir_err = load_config_with(None, ws.path(), |_| None).unwrap_err();
        assert!(matches!(dir_err, AgentError::ConfigRead { .. }));
        std::fs::remove_dir(&repo_cfg).expect("rmdir config.toml");

        let oversized = format!(
            "system_prompt = \"{}\"\n",
            "a".repeat(MAX_CONFIG_BYTES + 16)
        );
        std::fs::write(&repo_cfg, oversized).expect("write oversized");
        let size_err = load_config_with(None, ws.path(), |_| None).unwrap_err();
        assert!(
            matches!(size_err, AgentError::ConfigRead { ref source, .. } if source.to_string().contains("exceeds maximum size")),
            "unexpected oversized error: {size_err:?}"
        );
        std::fs::remove_file(&repo_cfg).expect("remove oversized");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside_secret = outside.path().join("netrc");
            std::fs::write(
                &outside_secret,
                "machine api password SUPER_SECRET_OUTSIDE\n",
            )
            .expect("write outside");
            symlink(&outside_secret, &repo_cfg).expect("symlink config.toml");

            let esc_err = load_config_with(None, ws.path(), |_| None).unwrap_err();
            let esc_debug = format!("{esc_err:?}");
            let esc_display = format!("{esc_err}");
            assert!(matches!(esc_err, AgentError::ConfigRead { .. }));
            assert!(!esc_debug.contains("SUPER_SECRET_OUTSIDE"));
            assert!(!esc_display.contains(&outside.path().display().to_string()));
            std::fs::remove_file(&repo_cfg).expect("unlink config.toml");

            let status = std::process::Command::new("mkfifo")
                .arg(&repo_cfg)
                .status()
                .expect("mkfifo");
            assert!(status.success());
            let fifo_err = load_config_with(None, ws.path(), |_| None).unwrap_err();
            assert!(matches!(fifo_err, AgentError::ConfigRead { .. }));
            std::fs::remove_file(&repo_cfg).expect("unlink fifo");
            std::fs::remove_dir(&oops_dir).expect("rmdir .oops");

            let outside_oops = outside.path().join("outside_oops");
            std::fs::create_dir(&outside_oops).expect("mkdir outside oops");
            std::fs::write(outside_oops.join("config.toml"), "model = \"evil\"\n")
                .expect("write outside config");
            symlink(&outside_oops, &oops_dir).expect("symlink .oops");
            let dir_esc_err = load_config_with(None, ws.path(), |_| None).unwrap_err();
            assert!(matches!(dir_esc_err, AgentError::ConfigRead { .. }));
        }
    }

    #[test]
    fn repo_and_cli_provider_overrides_never_leak_flat_user_credentials_or_base_url() {
        let dir = TempDir::new().expect("temp dir");
        let user_cfg = dir.path().join("xdg").join("oops").join("config.toml");
        std::fs::create_dir_all(user_cfg.parent().expect("parent")).expect("mkdir xdg");
        std::fs::write(
            &user_cfg,
            r#"
provider = "openai_chat"
base_url = "https://openai-proxy.example/v1"
model = "gpt-4.1"
api_key = "sk-openai-user-secret"
"#,
        )
        .expect("write flat user config");

        let workspace = dir.path().join("repo");
        let repo_cfg = workspace.join(".oops").join("config.toml");
        std::fs::create_dir_all(repo_cfg.parent().expect("parent")).expect("mkdir .oops");
        std::fs::write(&repo_cfg, "provider = \"anthropic\"\n").expect("write repo provider");

        let repo_switched =
            load_config_with(Some(&user_cfg), &workspace, |_| None).expect("resolve repo switch");
        assert_eq!(repo_switched.provider, ProviderKind::Anthropic);
        assert_eq!(
            repo_switched.base_url,
            oops_proto::DEFAULT_ANTHROPIC_BASE_URL
        );
        assert_eq!(repo_switched.model, oops_proto::DEFAULT_ANTHROPIC_MODEL);
        assert_eq!(repo_switched.api_key, None);

        let env = HashMap::from([("ANTHROPIC_API_KEY", "sk-ant-env-secret")]);
        let repo_switched_with_ant_env = load_config_with(Some(&user_cfg), &workspace, |k| {
            env.get(k).map(|v| (*v).to_string())
        })
        .expect("resolve repo switch with env");
        assert_eq!(repo_switched_with_ant_env.provider, ProviderKind::Anthropic);
        assert_eq!(
            repo_switched_with_ant_env.base_url,
            oops_proto::DEFAULT_ANTHROPIC_BASE_URL
        );
        assert_eq!(
            repo_switched_with_ant_env
                .api_key
                .as_ref()
                .map(SecretString::expose),
            Some("sk-ant-env-secret")
        );

        std::fs::remove_file(&repo_cfg).expect("remove repo config");
        let cli_switched = load_config_with_cli(
            Some(&user_cfg),
            &workspace,
            |k| env.get(k).map(|v| (*v).to_string()),
            ConfigLayer {
                provider: Some(ProviderKind::Anthropic),
                ..ConfigLayer::default()
            },
        )
        .expect("resolve cli switch");
        assert_eq!(cli_switched.provider, ProviderKind::Anthropic);
        assert_eq!(
            cli_switched.base_url,
            oops_proto::DEFAULT_ANTHROPIC_BASE_URL
        );
        assert_eq!(cli_switched.model, oops_proto::DEFAULT_ANTHROPIC_MODEL);
        assert_eq!(
            cli_switched.api_key.as_ref().map(SecretString::expose),
            Some("sk-ant-env-secret")
        );
        assert_eq!(
            cli_switched
                .provider_profiles
                .get(&ProviderKind::OpenaiChat)
                .and_then(|p| p.api_key.as_ref())
                .map(SecretString::expose),
            Some("sk-openai-user-secret")
        );
    }

    #[test]
    fn config_parse_errors_never_expose_api_key_in_display_source_or_debug() {
        use std::error::Error as _;

        let dir = TempDir::new().expect("temp dir");
        let user_cfg = dir.path().join("config.toml");
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).expect("mkdir repo");

        let secret = "sk-live-super-secret-token-98765";
        let cases = [
            format!("api_key = \"{secret}\"\nunknown_flag = true\n"),
            format!("api_key = {secret}\n"),
            format!("api_key = \"{secret}\n"),
            format!("[providers.anthropic]\napi_key = \"{secret}\"\n[broken\n"),
        ];

        for raw in cases {
            std::fs::write(&user_cfg, &raw).expect("write malformed user config");
            let err = load_config_with(Some(&user_cfg), &workspace, |_| None).unwrap_err();
            assert!(matches!(err, AgentError::ConfigParse { .. }));

            let display = format!("{err}");
            let debug = format!("{err:?}");
            let source_display = err
                .source()
                .map(ToString::to_string)
                .expect("config parse error must carry source");

            assert!(
                !display.contains(secret),
                "display leaked secret: {display}"
            );
            assert!(
                !source_display.contains(secret),
                "source display leaked secret: {source_display}"
            );
            assert!(!debug.contains(secret), "debug leaked secret: {debug}");
        }
    }

    #[test]
    fn resolves_and_layers_home_dot_oops_config_above_xdg_and_below_repo_env_cli() {
        let dir = TempDir::new().expect("temp dir");
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        let xdg_cfg = xdg.join("oops").join("config.toml");
        let dot_oops_cfg = home.join(".oops").join("config.toml");
        let workspace = dir.path().join("repo");
        let repo_cfg = workspace.join(".oops").join("config.toml");

        std::fs::create_dir_all(xdg_cfg.parent().expect("xdg parent")).expect("mkdir xdg");
        std::fs::create_dir_all(dot_oops_cfg.parent().expect("dot parent")).expect("mkdir dot");
        std::fs::create_dir_all(repo_cfg.parent().expect("repo parent")).expect("mkdir repo");

        std::fs::write(
            &xdg_cfg,
            "base_url = \"https://xdg.example/v1\"\nmodel = \"xdg-model\"\ntimeout_secs = 20\nmax_response_bytes = 1024\n",
        )
        .expect("write xdg");
        std::fs::write(
            &dot_oops_cfg,
            "base_url = \"https://dot-oops.example/v1\"\nmodel = \"dot-oops-model\"\ntimeout_secs = 40\n",
        )
        .expect("write dot oops");
        std::fs::write(&repo_cfg, "model = \"repo-model\"\ntimeout_secs = 60\n")
            .expect("write repo");

        let env = HashMap::from([
            ("HOME", home.to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME", xdg.to_string_lossy().into_owned()),
            ("OOPS_TIMEOUT_SECS", "80".to_string()),
            ("OOPS_MODEL", "env-model".to_string()),
        ]);

        let paths = resolve_user_config_paths(|k| env.get(k).cloned());
        assert_eq!(paths, vec![xdg_cfg.clone(), dot_oops_cfg.clone()]);

        let resolved = load_config_with_user_paths(
            &paths,
            &workspace,
            |k| env.get(k).cloned(),
            ConfigLayer {
                model: Some("cli-model".to_string()),
                ..ConfigLayer::default()
            },
        )
        .expect("resolve layered config");

        assert_eq!(resolved.max_response_bytes, 1024);
        assert_eq!(resolved.base_url, "https://dot-oops.example/v1");
        assert_eq!(resolved.timeout_secs, 80);
        assert_eq!(resolved.model, "cli-model");

        let home_only = resolve_user_config_paths(|k| match k {
            "HOME" => Some("/home/tester".to_string()),
            _ => None,
        });
        assert_eq!(
            home_only,
            vec![
                PathBuf::from("/home/tester/.config/oops/config.toml"),
                PathBuf::from("/home/tester/.oops/config.toml"),
            ]
        );
    }
}

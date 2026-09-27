use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use oops_proto::{
    Config, ConfigLayer, PermissionMode, ProtoError, ProviderKind, ReasoningEffort, SecretString,
};

use crate::AgentError;

/// Maximum UTF-8 byte size for a TOML configuration file.
const MAX_CONFIG_BYTES: usize = 64 * 1024;

/// Explicit CLI override flags that take precedence over journaled `ConfigChanged`
/// and `ReasoningEffortChanged` entries when resuming a session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CliOverrides {
    pub provider: bool,
    pub model: bool,
    pub effort: bool,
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
        effort: cli_layer.reasoning_effort.is_some(),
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
        effort: false,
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
mod tests;

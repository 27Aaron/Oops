use std::path::{Path, PathBuf};

use oops_proto::{Config, ConfigLayer, ProtoError, ProviderKind, ReasoningEffort, SecretString};

use crate::AgentError;

/// Loads Oops configuration using strict precedence:
/// defaults -> XDG user config -> repo `.oops/config.toml` -> environment variables.
pub fn load_config(workspace_root: &Path) -> Result<Config, AgentError> {
    load_config_with_overrides(workspace_root, None, None)
}

/// Loads Oops configuration with optional highest-precedence CLI `--provider` and `--model` overrides.
pub fn load_config_with_overrides(
    workspace_root: &Path,
    cli_provider: Option<ProviderKind>,
    cli_model: Option<String>,
) -> Result<Config, AgentError> {
    let user_config_path = resolve_xdg_config_path(|key| std::env::var(key).ok());
    load_config_with_cli(
        user_config_path.as_deref(),
        workspace_root,
        |key| std::env::var(key).ok(),
        ConfigLayer {
            provider: cli_provider,
            model: cli_model,
            ..ConfigLayer::default()
        },
    )
}

fn resolve_xdg_config_path(env_get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = env_get("XDG_CONFIG_HOME").filter(|v| !v.trim().is_empty()) {
        return Some(PathBuf::from(xdg).join("oops").join("config.toml"));
    }
    env_get("HOME")
        .filter(|v| !v.trim().is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("oops")
                .join("config.toml")
        })
}

/// Pure testable config loader seam allowing isolated temp paths and env lookups.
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

/// Pure testable config loader seam supporting highest-precedence CLI override layers.
pub fn load_config_with_cli(
    user_config_path: Option<&Path>,
    workspace_root: &Path,
    env_get: impl Fn(&str) -> Option<String>,
    cli_layer: ConfigLayer,
) -> Result<Config, AgentError> {
    let mut layers = Vec::with_capacity(4);

    if let Some(path) = user_config_path
        && let Some(layer) = read_optional_toml_layer(path)?
    {
        layers.push(layer);
    }

    let repo_config_path = workspace_root.join(".oops").join("config.toml");
    if let Some(layer) = read_optional_toml_layer(&repo_config_path)? {
        validate_repo_layer(&layer)?;
        layers.push(layer);
    }

    let file_provider = layers
        .iter()
        .rev()
        .find_map(|layer| layer.provider)
        .unwrap_or_default();
    let effective_provider_hint = cli_layer.provider.unwrap_or(file_provider);

    layers.push(read_env_layer(
        effective_provider_hint,
        cli_layer.provider,
        env_get,
    )?);
    layers.push(cli_layer);
    Ok(Config::resolve(layers)?)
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
    Ok(())
}

fn read_optional_toml_layer(path: &Path) -> Result<Option<ConfigLayer>, AgentError> {
    let content = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AgentError::ConfigRead {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let layer =
        toml::from_str::<ConfigLayer>(&content).map_err(|source| AgentError::ConfigParse {
            path: path.to_path_buf(),
            source,
        })?;

    Ok(Some(layer))
}

fn read_env_layer(
    fallback_provider: ProviderKind,
    cli_provider_override: Option<ProviderKind>,
    env_get: impl Fn(&str) -> Option<String>,
) -> Result<ConfigLayer, ProtoError> {
    let env_non_empty = |key: &str| env_get(key).filter(|v| !v.trim().is_empty());

    let provider = match env_non_empty("OOPS_PROVIDER") {
        Some(raw) => Some(ProviderKind::parse(&raw)?),
        None => None,
    };
    let effective_provider = cli_provider_override
        .or(provider)
        .unwrap_or(fallback_provider);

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

    let (base_url, api_key) = match effective_provider {
        ProviderKind::Anthropic => (anthropic_base_url.clone(), anthropic_api_key.clone()),
        ProviderKind::OpenaiChat | ProviderKind::OpenaiResponses => {
            (openai_base_url.clone(), openai_api_key.clone())
        }
    };
    let model = env_non_empty("OOPS_MODEL").or_else(|| env_non_empty("MODEL"));

    let mut providers = std::collections::BTreeMap::new();
    if openai_base_url.is_some() || openai_api_key.is_some() {
        let layer = oops_proto::ProviderProfileLayer {
            base_url: openai_base_url,
            model: None,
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
        base_url,
        model,
        api_key,
        timeout_secs,
        max_retries,
        max_response_bytes,
        bash_timeout_secs,
        bash_max_output_bytes,
        system_prompt: None,
        reasoning_effort,
        auto_compact_tokens,
        providers,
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

        // Empty env vars must not fail startup or clobber file values; OOPS_MODEL overrides MODEL.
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

        // Repository config must not redirect `base_url` or supply `api_key`.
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
}

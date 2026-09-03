use std::path::{Path, PathBuf};

use oops_proto::{Config, ConfigLayer, ProtoError, ProviderKind, SecretString};

use crate::AgentError;

/// Loads Oops configuration using strict precedence:
/// defaults -> XDG user config -> repo `.oops/config.toml` -> environment variables.
pub fn load_config(workspace_root: &Path) -> Result<Config, AgentError> {
    let user_config_path = resolve_xdg_config_path(|key| std::env::var(key).ok());
    load_config_with(user_config_path.as_deref(), workspace_root, |key| {
        std::env::var(key).ok()
    })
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
    let mut layers = Vec::with_capacity(3);

    if let Some(path) = user_config_path
        && let Some(layer) = read_optional_toml_layer(path)?
    {
        layers.push(layer);
    }

    let repo_config_path = workspace_root.join(".oops").join("config.toml");
    if let Some(layer) = read_optional_toml_layer(&repo_config_path)? {
        layers.push(layer);
    }

    let file_provider = layers
        .iter()
        .rev()
        .find_map(|layer| layer.provider)
        .unwrap_or_default();

    layers.push(read_env_layer(file_provider, env_get)?);
    Ok(Config::resolve(layers)?)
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
    env_get: impl Fn(&str) -> Option<String>,
) -> Result<ConfigLayer, ProtoError> {
    let provider = match env_get("OOPS_PROVIDER") {
        Some(raw) => Some(ProviderKind::parse(&raw)?),
        None => None,
    };
    let effective_provider = provider.unwrap_or(fallback_provider);

    let (base_url, raw_api_key) = match effective_provider {
        ProviderKind::Anthropic => (env_get("ANTHROPIC_BASE_URL"), env_get("ANTHROPIC_API_KEY")),
        ProviderKind::OpenaiChat | ProviderKind::OpenaiResponses => {
            (env_get("OPENAI_BASE_URL"), env_get("OPENAI_API_KEY"))
        }
    };
    let model = env_get("MODEL");

    let api_key = match raw_api_key {
        Some(raw) => Some(SecretString::new(raw)?),
        None => None,
    };

    let timeout_secs = match env_get("OOPS_TIMEOUT_SECS") {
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

    let max_response_bytes = match env_get("OOPS_MAX_RESPONSE_BYTES") {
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

    let bash_timeout_secs = match env_get("OOPS_BASH_TIMEOUT_SECS") {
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

    let bash_max_output_bytes = match env_get("OOPS_BASH_MAX_OUTPUT_BYTES") {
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

    Ok(ConfigLayer {
        provider,
        base_url,
        model,
        api_key,
        timeout_secs,
        max_response_bytes,
        bash_timeout_secs,
        bash_max_output_bytes,
        system_prompt: None,
        providers: Default::default(),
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
}

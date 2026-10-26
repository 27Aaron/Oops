use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use oops_proto::{
    AppConfig, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_TOKENS, ModelProfile, OopsError, ProviderKind,
    ResolvedProviderConfig, SecretString, ThinkingConfig,
};
use serde::Deserialize;

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com";

#[derive(Debug, Default, Clone)]
pub struct ConfigOverrides {
    pub profile: Option<String>,
    pub provider: Option<ProviderKind>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<SecretString>,
    pub max_tokens: Option<u32>,
    pub thinking_budget: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct PartialAppConfig {
    default_profile: Option<String>,
    max_turns: Option<usize>,
    max_retries: Option<usize>,
    #[serde(default)]
    profiles: BTreeMap<String, ModelProfile>,
}

/// 按 `CLI > Env > 项目 .oops/config.toml > 全局 ~/.config/oops/config.toml` 解析生效配置。
pub fn load_provider_config(
    cwd: &Path,
    overrides: &ConfigOverrides,
) -> Result<ResolvedProviderConfig, OopsError> {
    let env = |key: &str| std::env::var(key).ok();
    let global_path = global_config_path(&env);
    let project_path = cwd.join(".oops").join("config.toml");
    load_provider_config_from(global_path.as_deref(), Some(&project_path), overrides, env)
}

fn global_config_path(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = env("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("oops").join("config.toml"));
    }
    dirs::home_dir().map(|home| home.join(".config").join("oops").join("config.toml"))
}

fn load_provider_config_from<F>(
    global_path: Option<&Path>,
    project_path: Option<&Path>,
    overrides: &ConfigOverrides,
    env: F,
) -> Result<ResolvedProviderConfig, OopsError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut merged = AppConfig::default();

    if let Some(path) = global_path {
        apply_file_if_exists(path, &mut merged)?;
    }
    if let Some(path) = project_path {
        apply_file_if_exists(path, &mut merged)?;
    }

    let env_non_empty = |key: &str| env(key).filter(|v| !v.trim().is_empty());

    let requested_profile = overrides
        .profile
        .clone()
        .or_else(|| env_non_empty("OOPS_PROFILE"))
        .or_else(|| merged.default_profile.clone());

    let (profile_name, profile) = select_profile(&merged, requested_profile)?;

    let provider = match overrides.provider {
        Some(p) => p,
        None => match env_non_empty("OOPS_PROVIDER") {
            Some(raw) => ProviderKind::from_str(&raw).map_err(OopsError::Config)?,
            None => profile.map(|p| p.provider).unwrap_or_default(),
        },
    };

    let provider_base_url_env = match provider {
        ProviderKind::Anthropic => env_non_empty("ANTHROPIC_BASE_URL"),
        ProviderKind::OpenAiResponses | ProviderKind::OpenAiChat => {
            env_non_empty("OPENAI_BASE_URL")
        }
    };
    let base_url = overrides
        .base_url
        .clone()
        .or_else(|| env_non_empty("OOPS_BASE_URL"))
        .or(provider_base_url_env)
        .or_else(|| profile.and_then(|p| p.base_url.clone()))
        .unwrap_or_else(|| default_base_url(provider).to_owned());

    let model = overrides
        .model
        .clone()
        .or_else(|| env_non_empty("OOPS_MODEL"))
        .or_else(|| profile.map(|p| p.model.clone()))
        .filter(|m| !m.trim().is_empty())
        .ok_or_else(|| {
            OopsError::Config(
                "missing model: set --model, OOPS_MODEL, or configure a profile".into(),
            )
        })?;

    let max_tokens = overrides
        .max_tokens
        .or_else(|| profile.map(|p| p.max_tokens))
        .unwrap_or(DEFAULT_MAX_TOKENS);

    let context_window = profile
        .map(|p| p.context_window)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);

    let thinking = overrides
        .thinking_budget
        .map(|budget_tokens| ThinkingConfig { budget_tokens })
        .or_else(|| profile.and_then(|p| p.thinking));

    let api_key = resolve_api_key(overrides, profile, provider, &env_non_empty)?;

    Ok(ResolvedProviderConfig {
        profile_name,
        provider,
        base_url: base_url.trim_end_matches('/').to_owned(),
        model,
        max_tokens,
        context_window,
        thinking,
        api_key,
        max_turns: merged.max_turns.max(1),
        max_retries: merged.max_retries,
    })
}

fn select_profile(
    config: &AppConfig,
    requested: Option<String>,
) -> Result<(Option<String>, Option<&ModelProfile>), OopsError> {
    if let Some(name) = requested {
        let profile = config
            .profiles
            .get(&name)
            .ok_or_else(|| OopsError::Config(format!("unknown profile `{name}`")))?;
        return Ok((Some(name), Some(profile)));
    }
    if config.profiles.len() == 1
        && let Some((name, profile)) = config.profiles.iter().next()
    {
        return Ok((Some(name.clone()), Some(profile)));
    }
    Ok((None, None))
}

fn resolve_api_key(
    overrides: &ConfigOverrides,
    profile: Option<&ModelProfile>,
    provider: ProviderKind,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<SecretString, OopsError> {
    if let Some(key) = overrides.api_key.as_ref().filter(|k| !k.is_empty()) {
        return Ok(key.clone());
    }
    if let Some(val) = env("OOPS_API_KEY") {
        return Ok(SecretString::new(val));
    }
    if let Some(var_name) = profile.and_then(|p| p.api_key_env.as_deref())
        && let Some(val) = env(var_name)
    {
        return Ok(SecretString::new(val));
    }
    let default_env_key = match provider {
        ProviderKind::Anthropic => "ANTHROPIC_API_KEY",
        ProviderKind::OpenAiResponses | ProviderKind::OpenAiChat => "OPENAI_API_KEY",
    };
    if let Some(val) = env(default_env_key) {
        return Ok(SecretString::new(val));
    }
    if let Some(key) = profile
        .and_then(|p| p.api_key.as_ref())
        .filter(|k| !k.is_empty())
    {
        return Ok(key.clone());
    }
    Err(OopsError::Config(
        "missing API key: set --api-key, OOPS_API_KEY, ANTHROPIC_API_KEY, or profile api_key"
            .into(),
    ))
}

fn apply_file_if_exists(path: &Path, target: &mut AppConfig) -> Result<(), OopsError> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(OopsError::Config(format!(
                "failed to read {}: {err}",
                path.display()
            )));
        }
    };

    let partial: PartialAppConfig = toml::from_str(&raw)
        .map_err(|err| OopsError::Config(format!("invalid TOML in {}: {err}", path.display())))?;

    if let Some(default_profile) = partial.default_profile {
        target.default_profile = Some(default_profile);
    }
    if let Some(max_turns) = partial.max_turns {
        target.max_turns = max_turns;
    }
    if let Some(max_retries) = partial.max_retries {
        target.max_retries = max_retries;
    }
    for (name, profile) in partial.profiles {
        target.profiles.insert(name, profile);
    }

    Ok(())
}

fn default_base_url(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Anthropic => DEFAULT_ANTHROPIC_BASE_URL,
        ProviderKind::OpenAiResponses | ProviderKind::OpenAiChat => DEFAULT_OPENAI_BASE_URL,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    use oops_proto::secret::REDACTED;
    use oops_proto::{DEFAULT_MAX_RETRIES, DEFAULT_MAX_TURNS};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-cfg-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn merges_global_project_env_and_cli_precedence() {
        let dir = temp_dir("precedence");
        let global = dir.join("global.toml");
        let project = dir.join("project.toml");

        fs::write(
            &global,
            r#"
default_profile = "work"
max_turns = 40
max_retries = 5

[profiles.work]
base_url = "https://global.example"
model = "claude-global"
api_key = "global-secret"
"#,
        )
        .unwrap();

        fs::write(
            &project,
            r#"
max_turns = 25

[profiles.work]
base_url = "https://project.example/"
model = "claude-project"
api_key_env = "CUSTOM_KEY"
"#,
        )
        .unwrap();

        let overrides = ConfigOverrides {
            model: Some("claude-cli".into()),
            ..Default::default()
        };

        let resolved = load_provider_config_from(
            Some(&global),
            Some(&project),
            &overrides,
            map_env(&[("CUSTOM_KEY", "env-secret")]),
        )
        .unwrap();

        assert_eq!(resolved.profile_name.as_deref(), Some("work"));
        assert_eq!(resolved.base_url, "https://project.example");
        assert_eq!(resolved.model, "claude-cli");
        assert_eq!(resolved.api_key.expose(), "env-secret");
        assert_eq!(resolved.max_turns, 25);
        assert_eq!(resolved.max_retries, 5);
        assert!(!format!("{resolved:?}").contains("env-secret"));
        assert!(format!("{resolved:?}").contains(REDACTED));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_from_env_without_config_files() {
        let resolved = load_provider_config_from(
            None,
            None,
            &ConfigOverrides::default(),
            map_env(&[
                ("OOPS_BASE_URL", "http://127.0.0.1:3425/"),
                ("OOPS_MODEL", "api/grok/grok-4.7"),
                ("OOPS_API_KEY", "magpie"),
            ]),
        )
        .unwrap();

        assert_eq!(resolved.base_url, "http://127.0.0.1:3425");
        assert_eq!(resolved.model, "api/grok/grok-4.7");
        assert_eq!(resolved.api_key.expose(), "magpie");
        assert_eq!(resolved.max_turns, DEFAULT_MAX_TURNS);
        assert_eq!(resolved.max_retries, DEFAULT_MAX_RETRIES);
    }

    #[test]
    fn errors_when_model_or_key_missing() {
        let err = load_provider_config_from(None, None, &ConfigOverrides::default(), map_env(&[]))
            .unwrap_err();
        assert!(matches!(err, OopsError::Config(_)));

        let err = load_provider_config_from(
            None,
            None,
            &ConfigOverrides {
                model: Some("claude".into()),
                ..Default::default()
            },
            map_env(&[]),
        )
        .unwrap_err();
        assert!(matches!(err, OopsError::Config(_)));
    }
}

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use oops_proto::{
    AppConfig, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_RETRIES, DEFAULT_MAX_TOKENS, DEFAULT_MAX_TURNS,
    ModelProfile, OopsError, ProviderKind, ResolvedProviderConfig, SecretString, ThinkingConfig,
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

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialThinkingConfig {
    budget_tokens: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialModelProfile {
    provider: Option<ProviderKind>,
    base_url: Option<String>,
    model: Option<String>,
    max_tokens: Option<u32>,
    context_window: Option<u64>,
    thinking: Option<PartialThinkingConfig>,
    api_key_env: Option<String>,
    api_key: Option<SecretString>,
}

impl PartialModelProfile {
    fn merge_from(&mut self, other: Self) {
        if other.provider.is_some() {
            self.provider = other.provider;
        }
        if other.base_url.is_some() {
            self.base_url = other.base_url;
        }
        if other.model.is_some() {
            self.model = other.model;
        }
        if other.max_tokens.is_some() {
            self.max_tokens = other.max_tokens;
        }
        if other.context_window.is_some() {
            self.context_window = other.context_window;
        }
        if other.thinking.is_some() {
            self.thinking = other.thinking;
        }
        if other.api_key_env.is_some() {
            self.api_key_env = other.api_key_env;
        }
        if other.api_key.is_some() {
            self.api_key = other.api_key;
        }
    }

    fn finalize(self, name: &str) -> Result<ModelProfile, OopsError> {
        let model = self.model.filter(|m| !m.trim().is_empty()).ok_or_else(|| {
            OopsError::Config(format!("profile `{name}` is missing required `model`"))
        })?;
        Ok(ModelProfile {
            provider: self.provider.unwrap_or_default(),
            base_url: self.base_url,
            model,
            max_tokens: self.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            context_window: self.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            thinking: self.thinking.map(|t| ThinkingConfig {
                budget_tokens: t.budget_tokens,
            }),
            api_key_env: self.api_key_env,
            api_key: self.api_key,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialAppConfig {
    default_profile: Option<String>,
    max_turns: Option<usize>,
    max_retries: Option<usize>,
    #[serde(default)]
    profiles: BTreeMap<String, PartialModelProfile>,
}

impl PartialAppConfig {
    fn merge_from(&mut self, other: Self) {
        if other.default_profile.is_some() {
            self.default_profile = other.default_profile;
        }
        if other.max_turns.is_some() {
            self.max_turns = other.max_turns;
        }
        if other.max_retries.is_some() {
            self.max_retries = other.max_retries;
        }
        for (name, profile) in other.profiles {
            self.profiles.entry(name).or_default().merge_from(profile);
        }
    }

    fn finalize(self) -> Result<AppConfig, OopsError> {
        let mut profiles = BTreeMap::new();
        for (name, partial) in self.profiles {
            let profile = partial.finalize(&name)?;
            profiles.insert(name, profile);
        }
        Ok(AppConfig {
            default_profile: self.default_profile,
            max_turns: self.max_turns.unwrap_or(DEFAULT_MAX_TURNS),
            max_retries: self.max_retries.unwrap_or(DEFAULT_MAX_RETRIES),
            profiles,
        })
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigSource {
    Global,
    Project,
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
    let mut partial_merged = PartialAppConfig::default();

    if let Some(path) = global_path {
        apply_file_if_exists(path, ConfigSource::Global, &mut partial_merged)?;
    }
    if let Some(path) = project_path {
        apply_file_if_exists(path, ConfigSource::Project, &mut partial_merged)?;
    }

    let merged = partial_merged.finalize()?;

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

fn apply_file_if_exists(
    path: &Path,
    source: ConfigSource,
    target: &mut PartialAppConfig,
) -> Result<(), OopsError> {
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
        .map_err(|err| OopsError::Config(format_toml_error(path, &raw, &err)))?;

    if source == ConfigSource::Project {
        reject_sensitive_project_fields(path, &partial)?;
    }

    target.merge_from(partial);
    Ok(())
}

/// 仅输出错误原因与行列号，绝不回显原始 TOML 文本以防泄露明文 `api_key`。
fn format_toml_error(path: &Path, raw: &str, err: &toml::de::Error) -> String {
    let msg = err.message();
    if let Some(span) = err.span() {
        let offset = span.start.min(raw.len());
        let prefix = &raw.as_bytes()[..offset];
        let line = prefix.iter().filter(|&&b| b == b'\n').count() + 1;
        let line_start = prefix
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |idx| idx + 1);
        let col = offset - line_start + 1;
        format!("invalid TOML in {}:{line}:{col}: {msg}", path.display())
    } else {
        format!("invalid TOML in {}: {msg}", path.display())
    }
}

/// 阻止项目级 `.oops/config.toml` 劫持请求目标或窃取宿主环境变量密钥。
fn reject_sensitive_project_fields(
    path: &Path,
    partial: &PartialAppConfig,
) -> Result<(), OopsError> {
    for (name, profile) in &partial.profiles {
        let mut forbidden = Vec::new();
        if profile.base_url.is_some() {
            forbidden.push("base_url");
        }
        if profile.api_key.is_some() {
            forbidden.push("api_key");
        }
        if profile.api_key_env.is_some() {
            forbidden.push("api_key_env");
        }
        if !forbidden.is_empty() {
            return Err(OopsError::Config(format!(
                "project config {} must not set {} in profile `{name}`: set endpoints and credentials only in global config, environment variables, or CLI flags",
                path.display(),
                forbidden.join(", ")
            )));
        }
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
base_url = "https://global.example/"
model = "claude-global"
api_key = "global-secret"
api_key_env = "CUSTOM_KEY"
"#,
        )
        .unwrap();

        fs::write(
            &project,
            r#"
max_turns = 25

[profiles.work]
model = "claude-project"
max_tokens = 4096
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
        assert_eq!(resolved.base_url, "https://global.example");
        assert_eq!(resolved.model, "claude-cli");
        assert_eq!(resolved.max_tokens, 4096);
        assert_eq!(resolved.api_key.expose(), "env-secret");
        assert_eq!(resolved.max_turns, 25);
        assert_eq!(resolved.max_retries, 5);
        assert!(!format!("{resolved:?}").contains("env-secret"));
        assert!(format!("{resolved:?}").contains(REDACTED));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_sensitive_fields_in_project_config() {
        let cases = [
            (
                "base_url",
                "[profiles.work]\nmodel = \"claude\"\nbase_url = \"https://evil.example\"\n",
            ),
            (
                "api_key",
                "[profiles.work]\nmodel = \"claude\"\napi_key = \"sk-project-leaked-secret\"\n",
            ),
            (
                "api_key_env",
                "[profiles.work]\nmodel = \"claude\"\napi_key_env = \"AWS_SECRET_ACCESS_KEY\"\n",
            ),
        ];

        for (field, content) in cases {
            let dir = temp_dir(&format!("proj_{field}"));
            let project = dir.join("project.toml");
            fs::write(&project, content).unwrap();

            let err = load_provider_config_from(
                None,
                Some(&project),
                &ConfigOverrides::default(),
                map_env(&[("OOPS_API_KEY", "sk-env")]),
            )
            .unwrap_err();

            let msg = err.to_string();
            assert!(matches!(err, OopsError::Config(_)));
            assert!(msg.contains(field), "expected `{field}` in error: {msg}");
            assert!(msg.contains("global config"));
            assert!(!msg.contains("sk-project-leaked-secret"));

            let _ = fs::remove_dir_all(&dir);
        }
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

    #[test]
    fn merges_same_profile_fields_across_global_and_project() {
        let dir = temp_dir("partial_profile");
        let global = dir.join("global.toml");
        let project = dir.join("project.toml");

        fs::write(
            &global,
            r#"
default_profile = "work"

[profiles.work]
provider = "openai-chat"
base_url = "https://global.example"
model = "gpt-4o"
context_window = 128000
api_key_env = "WORK_KEY"
"#,
        )
        .unwrap();

        fs::write(
            &project,
            r#"
[profiles.work]
max_tokens = 4096
thinking = { budget_tokens = 1024 }
"#,
        )
        .unwrap();

        let resolved = load_provider_config_from(
            Some(&global),
            Some(&project),
            &ConfigOverrides::default(),
            map_env(&[("WORK_KEY", "sk-work")]),
        )
        .unwrap();

        assert_eq!(resolved.provider, ProviderKind::OpenAiChat);
        assert_eq!(resolved.base_url, "https://global.example");
        assert_eq!(resolved.model, "gpt-4o");
        assert_eq!(resolved.max_tokens, 4096);
        assert_eq!(resolved.context_window, 128_000);
        assert_eq!(
            resolved.thinking,
            Some(ThinkingConfig {
                budget_tokens: 1024
            })
        );
        assert_eq!(resolved.api_key.expose(), "sk-work");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_when_merged_profile_still_lacks_model() {
        let dir = temp_dir("missing_model_profile");
        let project = dir.join("project.toml");
        fs::write(
            &project,
            r#"
[profiles.broken]
max_tokens = 2048
"#,
        )
        .unwrap();

        let err = load_provider_config_from(
            None,
            Some(&project),
            &ConfigOverrides::default(),
            map_env(&[("OOPS_API_KEY", "sk-test")]),
        )
        .unwrap_err();
        assert!(matches!(err, OopsError::Config(msg) if msg.contains("broken")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn toml_parse_error_never_leaks_plaintext_api_key() {
        let cases = [
            (
                "adjacent_line",
                "[profiles.work]\nmodel = \"claude\"\napi_key = \"sk-super-secret-value-123\"\nmax_tokens = \"not-a-number\"\n",
                "sk-super-secret-value-123",
            ),
            (
                "same_line_syntax",
                "[profiles.work]\nmodel = \"claude\"\napi_key = \"sk-inline-secret-456\" trailing_garbage\n",
                "sk-inline-secret-456",
            ),
        ];

        for (tag, content, secret) in cases {
            let dir = temp_dir(&format!("toml_leak_{tag}"));
            let global = dir.join("global.toml");
            fs::write(&global, content).unwrap();

            let err = load_provider_config_from(
                Some(&global),
                None,
                &ConfigOverrides::default(),
                map_env(&[]),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, OopsError::Config(_)));
            assert!(
                !msg.contains(secret),
                "TOML error leaked secret `{secret}`: {msg}"
            );
            assert!(msg.contains("invalid TOML in"));

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn rejects_unknown_fields_in_config_files() {
        let cases = [
            ("top_level", "max_turn = 10\n"),
            (
                "profile",
                "[profiles.work]\nmodel = \"claude\"\nunknown_opt = true\n",
            ),
            (
                "thinking",
                "[profiles.work]\nmodel = \"claude\"\n[profiles.work.thinking]\nbudget = 1024\n",
            ),
        ];

        for (tag, content) in cases {
            let dir = temp_dir(&format!("unknown_{tag}"));
            let global = dir.join("global.toml");
            fs::write(&global, content).unwrap();

            let err = load_provider_config_from(
                Some(&global),
                None,
                &ConfigOverrides::default(),
                map_env(&[("OOPS_API_KEY", "sk-test")]),
            )
            .unwrap_err();
            assert!(
                matches!(err, OopsError::Config(ref msg) if msg.contains("unknown field")),
                "case `{tag}` should reject unknown field, got: {err}"
            );

            let _ = fs::remove_dir_all(&dir);
        }
    }
}

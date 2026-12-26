use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use oops_proto::{OopsError, ProviderKind, SecretString, ThinkingConfig};
use serde::Deserialize;

pub const DEFAULT_MAX_TOKENS: u32 = 8192;
pub const DEFAULT_MAX_TURNS: usize = 50;
pub const DEFAULT_MAX_RETRIES: usize = 3;
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com";

#[derive(Debug, Default, Clone)]
pub struct ConfigOverrides {
    pub config_path: Option<PathBuf>,
    pub profile: Option<String>,
    pub provider: Option<ProviderKind>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key: Option<SecretString>,
    pub max_tokens: Option<u32>,
    pub thinking_budget: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProviderConfig {
    pub(crate) profile_name: Option<String>,
    pub(crate) provider: ProviderKind,
    pub(crate) base_url: String,
    pub(crate) model: String,
    pub(crate) max_tokens: u32,
    pub(crate) context_window: u64,
    pub(crate) thinking: Option<ThinkingConfig>,
    pub(crate) api_key: SecretString,
    pub(crate) credential_env_vars: Vec<String>,
    pub(crate) max_turns: usize,
    pub(crate) max_retries: usize,
}

impl ResolvedProviderConfig {
    /// 从显式 `ConfigOverrides` 解析并校验配置，不读取配置文件或环境变量。
    pub fn from_overrides(overrides: &ConfigOverrides) -> Result<Self, OopsError> {
        load_provider_config_from(None, None, overrides, |_| None)
    }

    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn profile_name(&self) -> Option<&str> {
        self.profile_name.as_deref()
    }

    pub fn provider(&self) -> ProviderKind {
        self.provider
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    pub fn context_window(&self) -> u64 {
        self.context_window
    }

    pub fn thinking(&self) -> Option<ThinkingConfig> {
        self.thinking
    }

    pub fn api_key(&self) -> &SecretString {
        &self.api_key
    }

    pub fn credential_env_vars(&self) -> &[String] {
        &self.credential_env_vars
    }

    pub fn max_turns(&self) -> usize {
        self.max_turns
    }

    pub fn max_retries(&self) -> usize {
        self.max_retries
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialModelProfile {
    provider: Option<ProviderKind>,
    base_url: Option<String>,
    model: Option<String>,
    max_tokens: Option<u32>,
    context_window: Option<u64>,
    thinking: Option<ThinkingConfig>,
    api_key_env: Option<String>,
    api_key: Option<SecretString>,
}

struct MergedProfile {
    provider: ProviderKind,
    base_url: Option<String>,
    model: String,
    max_tokens: u32,
    context_window: u64,
    thinking: Option<ThinkingConfig>,
    api_key_env: Option<String>,
    api_key: Option<SecretString>,
}

impl PartialModelProfile {
    fn merge_from(&mut self, other: Self) {
        if let Some(next_provider) = other.provider {
            let prev_provider = self.provider.unwrap_or_default();
            if prev_provider != next_provider {
                // 下层（如项目级配置）切换协议时清空继承自全局的端点与凭据，防止跨供应商泄露密钥。
                self.base_url = None;
                self.api_key_env = None;
                self.api_key = None;
            }
            self.provider = Some(next_provider);
        }
        if let Some(base_url) = other.base_url.as_deref().and_then(trim_non_empty) {
            self.base_url = Some(base_url);
        }
        if let Some(model) = other.model.as_deref().and_then(trim_non_empty) {
            self.model = Some(model);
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
        if let Some(api_key_env) = other.api_key_env.as_deref().and_then(trim_non_empty) {
            self.api_key_env = Some(api_key_env);
        }
        if let Some(api_key) = other.api_key.as_ref().and_then(trim_secret_non_empty) {
            self.api_key = Some(api_key);
        }
    }

    fn finalize(self, name: &str) -> Result<MergedProfile, OopsError> {
        let model = self
            .model
            .as_deref()
            .and_then(trim_non_empty)
            .ok_or_else(|| {
                OopsError::Config(format!("profile `{name}` is missing required `model`"))
            })?;
        let api_key_env = match self.api_key_env.as_deref().and_then(trim_non_empty) {
            Some(raw) => Some(validate_env_var_name(
                &raw,
                &format!("profile `{name}` api_key_env"),
            )?),
            None => None,
        };
        Ok(MergedProfile {
            provider: self.provider.unwrap_or_default(),
            base_url: self.base_url.as_deref().and_then(trim_non_empty),
            model,
            max_tokens: self.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            context_window: self.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            thinking: self.thinking,
            api_key_env,
            api_key: self.api_key.as_ref().and_then(trim_secret_non_empty),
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

struct MergedConfig {
    default_profile: Option<String>,
    max_turns: usize,
    max_retries: usize,
    profiles: BTreeMap<String, MergedProfile>,
}

impl PartialAppConfig {
    fn merge_from(&mut self, other: Self) {
        if let Some(default_profile) = other.default_profile.as_deref().and_then(trim_non_empty) {
            self.default_profile = Some(default_profile);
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

    fn finalize(self) -> Result<MergedConfig, OopsError> {
        let mut profiles = BTreeMap::new();
        for (name, partial) in self.profiles {
            let profile = partial.finalize(&name)?;
            profiles.insert(name, profile);
        }
        Ok(MergedConfig {
            default_profile: self.default_profile.as_deref().and_then(trim_non_empty),
            max_turns: self.max_turns.unwrap_or(DEFAULT_MAX_TURNS),
            max_retries: self.max_retries.unwrap_or(DEFAULT_MAX_RETRIES),
            profiles,
        })
    }
}

/// 按 `CLI > 环境变量 > 项目 .oops/config.toml > 全局配置文件` 解析配置。
pub fn load_provider_config(
    cwd: &Path,
    overrides: &ConfigOverrides,
) -> Result<ResolvedProviderConfig, OopsError> {
    load_provider_config_with_env(cwd, overrides, |key| std::env::var(key).ok())
}

fn load_provider_config_with_env<F>(
    cwd: &Path,
    overrides: &ConfigOverrides,
    env: F,
) -> Result<ResolvedProviderConfig, OopsError>
where
    F: Fn(&str) -> Option<String>,
{
    let global_slot = resolve_global_config_slot(overrides, &env)?;
    let project_path = cwd.join(".oops").join("config.toml");
    load_provider_config_from_slots(
        global_slot
            .as_ref()
            .map(|(path, req)| (path.as_path(), *req)),
        Some(&project_path),
        overrides,
        env,
    )
}

fn resolve_global_config_slot(
    overrides: &ConfigOverrides,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<(PathBuf, bool)>, OopsError> {
    if let Some(ref raw_path) = overrides.config_path {
        let path = validate_explicit_config_path(raw_path)?;
        return Ok(Some((path, true)));
    }
    if let Some(env_path) = env("OOPS_CONFIG").as_deref().and_then(trim_non_empty) {
        return Ok(Some((PathBuf::from(env_path), true)));
    }
    Ok(global_config_path(env).map(|path| (path, false)))
}

fn validate_explicit_config_path(raw_path: &Path) -> Result<PathBuf, OopsError> {
    if raw_path.as_os_str().is_empty() {
        return Err(OopsError::Config("config path must not be empty".into()));
    }
    if let Some(s) = raw_path.to_str() {
        let trimmed = trim_non_empty(s)
            .ok_or_else(|| OopsError::Config("config path must not be empty".into()))?;
        return Ok(PathBuf::from(trimmed));
    }
    Ok(raw_path.to_path_buf())
}

fn global_config_path(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = env("XDG_CONFIG_HOME")
        .as_deref()
        .and_then(trim_non_empty)
        .filter(|v| Path::new(v).is_absolute())
    {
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
    let explicit_override = match overrides.config_path.as_deref() {
        Some(raw) => Some(validate_explicit_config_path(raw)?),
        None => None,
    };
    let slot = match explicit_override.as_deref() {
        Some(path) => Some((path, true)),
        None => global_path.map(|path| (path, false)),
    };
    load_provider_config_from_slots(slot, project_path, overrides, env)
}

fn load_provider_config_from_slots<F>(
    global_slot: Option<(&Path, bool)>,
    project_path: Option<&Path>,
    overrides: &ConfigOverrides,
    env: F,
) -> Result<ResolvedProviderConfig, OopsError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut partial_merged = PartialAppConfig::default();
    let mut credential_vars = BTreeSet::new();

    if let Some((path, must_exist)) = global_slot {
        apply_file(path, ConfigSource::Global, must_exist, &mut partial_merged)?;
        for prof in partial_merged.profiles.values() {
            if let Some(ref raw_var) = prof.api_key_env
                && let Ok(valid) = validate_env_var_name(raw_var, "api_key_env")
            {
                credential_vars.insert(valid);
            }
        }
    }
    if let Some(path) = project_path {
        apply_file(path, ConfigSource::Project, false, &mut partial_merged)?;
    }

    let merged = partial_merged.finalize()?;

    let override_api_key_env = match overrides.api_key_env.as_deref() {
        Some(raw) => Some(validate_env_var_name(raw, "api_key_env")?),
        None => None,
    };

    if let Some(ref var_name) = override_api_key_env {
        credential_vars.insert(var_name.clone());
    }
    for prof in merged.profiles.values() {
        if let Some(ref var_name) = prof.api_key_env {
            credential_vars.insert(var_name.clone());
        }
    }

    let env_non_empty = |key: &str| env(key).as_deref().and_then(trim_non_empty);

    let requested_profile = overrides
        .profile
        .as_deref()
        .and_then(trim_non_empty)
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

    // 切换为异构 provider 时，丢弃原 profile 的端点与凭据配置。
    let profile_for_provider = profile.filter(|p| p.provider == provider);

    let provider_base_url_env = match provider {
        ProviderKind::Anthropic => env_non_empty("ANTHROPIC_BASE_URL"),
        ProviderKind::OpenAiResponses | ProviderKind::OpenAiChat => {
            env_non_empty("OPENAI_BASE_URL")
        }
    };
    let raw_base_url = overrides
        .base_url
        .as_deref()
        .and_then(trim_non_empty)
        .or_else(|| env_non_empty("OOPS_BASE_URL"))
        .or(provider_base_url_env)
        .or_else(|| profile_for_provider.and_then(|p| p.base_url.clone()))
        .unwrap_or_else(|| default_base_url(provider).to_owned());
    let base_url = validate_base_url(&raw_base_url)?;

    let model = overrides
        .model
        .as_deref()
        .and_then(trim_non_empty)
        .or_else(|| env_non_empty("OOPS_MODEL"))
        .or_else(|| profile.map(|p| p.model.clone()))
        .ok_or_else(|| {
            OopsError::Config(
                "missing model: set --model, OOPS_MODEL, or configure a profile".into(),
            )
        })?;

    let max_tokens = overrides
        .max_tokens
        .or_else(|| profile.map(|p| p.max_tokens))
        .unwrap_or(DEFAULT_MAX_TOKENS);
    if max_tokens == 0 {
        return Err(OopsError::Config(
            "max_tokens must be greater than 0".into(),
        ));
    }

    let context_window = profile
        .map(|p| p.context_window)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);
    if context_window == 0 {
        return Err(OopsError::Config(
            "context_window must be greater than 0".into(),
        ));
    }

    if merged.max_turns == 0 {
        return Err(OopsError::Config("max_turns must be greater than 0".into()));
    }

    let thinking = overrides
        .thinking_budget
        .map(|budget_tokens| ThinkingConfig { budget_tokens })
        .or_else(|| profile.and_then(|p| p.thinking));
    if let Some(thinking) = thinking {
        if thinking.budget_tokens == 0 {
            return Err(OopsError::Config(
                "thinking.budget_tokens must be greater than 0".into(),
            ));
        }
        if thinking.budget_tokens >= max_tokens {
            return Err(OopsError::Config(format!(
                "thinking.budget_tokens ({}) must be less than max_tokens ({max_tokens})",
                thinking.budget_tokens
            )));
        }
    }

    let api_key = resolve_api_key(
        overrides,
        override_api_key_env.as_deref(),
        profile_for_provider,
        provider,
        &env_non_empty,
    )?;

    Ok(ResolvedProviderConfig {
        profile_name,
        provider,
        base_url,
        model,
        max_tokens,
        context_window,
        thinking,
        api_key,
        credential_env_vars: credential_vars.into_iter().collect(),
        max_turns: merged.max_turns,
        max_retries: merged.max_retries,
    })
}

fn select_profile(
    config: &MergedConfig,
    requested: Option<String>,
) -> Result<(Option<String>, Option<&MergedProfile>), OopsError> {
    if let Some(name) = requested {
        let profile = config
            .profiles
            .get(&name)
            .ok_or_else(|| OopsError::Config(format!("unknown profile `{name}`")))?;
        return Ok((Some(name), Some(profile)));
    }
    match config.profiles.len() {
        0 => Ok((None, None)),
        1 => {
            if let Some((name, profile)) = config.profiles.iter().next() {
                Ok((Some(name.clone()), Some(profile)))
            } else {
                Ok((None, None))
            }
        }
        _ => {
            let names: Vec<&str> = config.profiles.keys().map(String::as_str).collect();
            Err(OopsError::Config(format!(
                "multiple profiles configured ({}) without default_profile: set --profile, OOPS_PROFILE, or default_profile",
                names.join(", ")
            )))
        }
    }
}

fn resolve_api_key(
    overrides: &ConfigOverrides,
    override_api_key_env: Option<&str>,
    profile: Option<&MergedProfile>,
    provider: ProviderKind,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<SecretString, OopsError> {
    if let Some(key) = overrides.api_key.as_ref().and_then(trim_secret_non_empty) {
        return Ok(key);
    }
    if let Some(var_name) = override_api_key_env {
        let val = env(var_name).ok_or_else(|| {
            OopsError::Config(format!(
                "environment variable `{var_name}` specified by --api-key-env is not set or empty"
            ))
        })?;
        return Ok(SecretString::new(val));
    }
    if let Some(val) = env("OOPS_API_KEY") {
        return Ok(SecretString::new(val));
    }
    let profile_env = profile.and_then(|p| p.api_key_env.as_deref());
    if let Some(var_name) = profile_env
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
        .and_then(trim_secret_non_empty)
    {
        return Ok(key);
    }
    let env_hint = match profile_env {
        Some(custom) if custom != default_env_key => format!("{custom}, {default_env_key}"),
        _ => default_env_key.to_owned(),
    };
    Err(OopsError::Config(format!(
        "missing API key for provider `{provider}`: set OOPS_API_KEY, {env_hint}, --api-key-env, or profile api_key"
    )))
}

fn trim_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn trim_secret_non_empty(secret: &SecretString) -> Option<SecretString> {
    let trimmed = secret.expose().trim();
    (!trimmed.is_empty()).then(|| SecretString::new(trimmed))
}

fn validate_env_var_name(raw: &str, field_label: &str) -> Result<String, OopsError> {
    let trimmed = trim_non_empty(raw)
        .ok_or_else(|| OopsError::Config(format!("{field_label} must not be empty")))?;
    let bytes = trimmed.as_bytes();
    let is_valid = (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if !is_valid {
        // 绝不回显非法原文，防止用户误把明文密钥传给 --api-key-env 时在报错中泄露。
        return Err(OopsError::Config(format!(
            "invalid {field_label}: expected ASCII environment variable name ([A-Za-z_][A-Za-z0-9_]*)"
        )));
    }
    Ok(trimmed)
}

fn validate_base_url(raw: &str) -> Result<String, OopsError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let safe_display = crate::llm::redact_url_userinfo(trimmed);
    if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
        return Err(OopsError::Config(format!(
            "invalid base_url `{safe_display}`: must start with http:// or https://"
        )));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(OopsError::Config(format!(
            "invalid base_url `{safe_display}`: missing or malformed host"
        )));
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
        OopsError::Config(format!(
            "invalid base_url `{safe_display}`: missing or malformed host"
        ))
    })?;
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(OopsError::Config(format!(
            "invalid base_url `{safe_display}`: missing or malformed host"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(OopsError::Config(format!(
            "invalid base_url `{safe_display}`: embedded URL credentials are not allowed"
        )));
    }
    if parsed.fragment().is_some() {
        return Err(OopsError::Config(format!(
            "invalid base_url `{safe_display}`: URL fragments (#) are not allowed"
        )));
    }
    Ok(trimmed.to_owned())
}

fn apply_file(
    path: &Path,
    source: ConfigSource,
    must_exist: bool,
    target: &mut PartialAppConfig,
) -> Result<(), OopsError> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !must_exist => return Ok(()),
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

/// 仅输出错误原因与行列号，不回显 TOML 原文以防泄露明文 `api_key`。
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

/// 禁止项目级 `.oops/config.toml` 设置端点与凭据字段，防止劫持请求或窃取宿主环境变量。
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

    use oops_proto::secret::REDACTED;

    use super::*;
    use crate::test_support::TestDir;

    fn temp_dir(tag: &str) -> TestDir {
        TestDir::new(tag)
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
        }
    }

    #[test]
    fn strips_mismatched_profile_endpoint_and_credentials_on_provider_switch() {
        let dir = temp_dir("provider_switch");
        let global = dir.join("global.toml");
        fs::write(
            &global,
            r#"
default_profile = "claude"

[profiles.claude]
provider = "anthropic"
base_url = "https://anthropic-proxy.example"
model = "claude-sonnet"
api_key = "sk-ant-profile"
api_key_env = "CLAUDE_CUSTOM_KEY"
"#,
        )
        .unwrap();

        let resolved = load_provider_config_from(
            Some(&global),
            None,
            &ConfigOverrides {
                provider: Some(ProviderKind::OpenAiChat),
                model: Some("gpt-4o".into()),
                ..Default::default()
            },
            map_env(&[
                ("CLAUDE_CUSTOM_KEY", "sk-wrong-provider"),
                ("OPENAI_API_KEY", "sk-openai-real"),
            ]),
        )
        .unwrap();

        assert_eq!(resolved.provider, ProviderKind::OpenAiChat);
        assert_eq!(resolved.base_url, DEFAULT_OPENAI_BASE_URL);
        assert_eq!(resolved.api_key.expose(), "sk-openai-real");

        let err = load_provider_config_from(
            Some(&global),
            None,
            &ConfigOverrides::default(),
            map_env(&[
                ("OOPS_PROVIDER", "openai-responses"),
                ("CLAUDE_CUSTOM_KEY", "sk-wrong-provider"),
            ]),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, OopsError::Config(_)));
        assert!(msg.contains("OPENAI_API_KEY"));
        assert!(!msg.contains("CLAUDE_CUSTOM_KEY"));
    }

    #[test]
    fn trims_string_values_and_treats_whitespace_as_unset() {
        let resolved = load_provider_config_from(
            None,
            None,
            &ConfigOverrides {
                profile: Some("   ".into()),
                base_url: Some("  \t ".into()),
                model: Some("   ".into()),
                api_key: Some(SecretString::new("   ")),
                ..Default::default()
            },
            map_env(&[
                ("OOPS_BASE_URL", "  https://env.example/v1/  "),
                ("OOPS_MODEL", "  claude-3-7  "),
                ("OOPS_API_KEY", "  sk-trimmed  "),
            ]),
        )
        .unwrap();

        assert_eq!(resolved.base_url, "https://env.example/v1");
        assert_eq!(resolved.model, "claude-3-7");
        assert_eq!(resolved.api_key.expose(), "sk-trimmed");
    }

    #[test]
    fn validates_base_url_and_numeric_bounds() {
        for bad_url in [
            "ftp://example.com",
            "api.example.com",
            "https://",
            "https://bad host.example",
        ] {
            let err = load_provider_config_from(
                None,
                None,
                &ConfigOverrides {
                    base_url: Some(bad_url.into()),
                    model: Some("claude".into()),
                    api_key: Some(SecretString::new("sk-test")),
                    ..Default::default()
                },
                map_env(&[]),
            )
            .unwrap_err();
            assert!(
                matches!(err, OopsError::Config(ref msg) if msg.contains("base_url")),
                "expected base_url error for `{bad_url}`, got: {err}"
            );
        }

        let zero_max_tokens = load_provider_config_from(
            None,
            None,
            &ConfigOverrides {
                model: Some("claude".into()),
                api_key: Some(SecretString::new("sk-test")),
                max_tokens: Some(0),
                ..Default::default()
            },
            map_env(&[]),
        )
        .unwrap_err();
        assert!(matches!(zero_max_tokens, OopsError::Config(ref m) if m.contains("max_tokens")));

        let zero_thinking = load_provider_config_from(
            None,
            None,
            &ConfigOverrides {
                model: Some("claude".into()),
                api_key: Some(SecretString::new("sk-test")),
                thinking_budget: Some(0),
                ..Default::default()
            },
            map_env(&[]),
        )
        .unwrap_err();
        assert!(matches!(zero_thinking, OopsError::Config(ref m) if m.contains("budget_tokens")));

        let thinking_ge_max = load_provider_config_from(
            None,
            None,
            &ConfigOverrides {
                model: Some("claude".into()),
                api_key: Some(SecretString::new("sk-test")),
                max_tokens: Some(2048),
                thinking_budget: Some(2048),
                ..Default::default()
            },
            map_env(&[]),
        )
        .unwrap_err();
        assert!(matches!(thinking_ge_max, OopsError::Config(ref m) if m.contains("budget_tokens")));

        let dir = temp_dir("zero_bounds");
        let zero_turns = dir.join("turns.toml");
        fs::write(&zero_turns, "max_turns = 0\n").unwrap();
        let err = load_provider_config_from(
            Some(&zero_turns),
            None,
            &ConfigOverrides {
                model: Some("claude".into()),
                api_key: Some(SecretString::new("sk-test")),
                ..Default::default()
            },
            map_env(&[]),
        )
        .unwrap_err();
        assert!(matches!(err, OopsError::Config(ref m) if m.contains("max_turns")));

        let zero_ctx = dir.join("ctx.toml");
        fs::write(
            &zero_ctx,
            "[profiles.work]\nmodel = \"claude\"\ncontext_window = 0\n",
        )
        .unwrap();
        let err = load_provider_config_from(
            Some(&zero_ctx),
            None,
            &ConfigOverrides {
                api_key: Some(SecretString::new("sk-test")),
                ..Default::default()
            },
            map_env(&[]),
        )
        .unwrap_err();
        assert!(matches!(err, OopsError::Config(ref m) if m.contains("context_window")));
    }

    #[test]
    fn missing_api_key_error_matches_active_provider() {
        for (provider, expected_env, forbidden_env) in [
            (
                ProviderKind::Anthropic,
                "ANTHROPIC_API_KEY",
                "OPENAI_API_KEY",
            ),
            (
                ProviderKind::OpenAiChat,
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
            ),
            (
                ProviderKind::OpenAiResponses,
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
            ),
        ] {
            let err = load_provider_config_from(
                None,
                None,
                &ConfigOverrides {
                    provider: Some(provider),
                    model: Some("m".into()),
                    ..Default::default()
                },
                map_env(&[]),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(expected_env), "got: {msg}");
            assert!(!msg.contains(forbidden_env), "got: {msg}");
        }
    }

    #[test]
    fn errors_on_multiple_profiles_without_default_profile() {
        let dir = temp_dir("multi_profiles");
        let global = dir.join("global.toml");
        fs::write(
            &global,
            r#"
[profiles.alpha]
model = "claude-a"

[profiles.beta]
model = "claude-b"
"#,
        )
        .unwrap();

        let err = load_provider_config_from(
            Some(&global),
            None,
            &ConfigOverrides::default(),
            map_env(&[("OOPS_API_KEY", "sk-test")]),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, OopsError::Config(_)));
        assert!(msg.contains("alpha") && msg.contains("beta"));
        assert!(msg.contains("default_profile"));

        let resolved = load_provider_config_from(
            Some(&global),
            None,
            &ConfigOverrides {
                profile: Some("beta".into()),
                ..Default::default()
            },
            map_env(&[("OOPS_API_KEY", "sk-test")]),
        )
        .unwrap();
        assert_eq!(resolved.profile_name.as_deref(), Some("beta"));
        assert_eq!(resolved.model, "claude-b");
    }

    #[test]
    fn global_config_path_validates_xdg_config_home() {
        let abs = global_config_path(&map_env(&[("XDG_CONFIG_HOME", "  /custom/xdg  ")])).unwrap();
        assert_eq!(abs, PathBuf::from("/custom/xdg/oops/config.toml"));

        let fallback = global_config_path(&map_env(&[]));
        assert_eq!(
            global_config_path(&map_env(&[("XDG_CONFIG_HOME", "relative/path")])),
            fallback
        );
        assert_eq!(
            global_config_path(&map_env(&[("XDG_CONFIG_HOME", "   ")])),
            fallback
        );
    }

    #[test]
    fn resolves_explicit_config_path_and_oops_config_env_failing_loud_when_missing() {
        let dir = temp_dir("explicit_config");
        let env_cfg = dir.join("env-config.toml");
        let cli_cfg = dir.join("cli-config.toml");

        fs::write(
            &env_cfg,
            r#"
default_profile = "envp"
[profiles.envp]
model = "claude-from-env-cfg"
api_key_env = "ENV_CFG_KEY"
"#,
        )
        .unwrap();

        fs::write(
            &cli_cfg,
            r#"
default_profile = "clip"
[profiles.clip]
model = "claude-from-cli-cfg"
api_key_env = "CLI_CFG_KEY"
"#,
        )
        .unwrap();

        let from_env_cfg = load_provider_config_with_env(
            &dir,
            &ConfigOverrides::default(),
            map_env(&[
                ("OOPS_CONFIG", env_cfg.to_str().unwrap()),
                ("ENV_CFG_KEY", "sk-from-env-cfg"),
            ]),
        )
        .unwrap();
        assert_eq!(from_env_cfg.model, "claude-from-env-cfg");
        assert_eq!(from_env_cfg.api_key.expose(), "sk-from-env-cfg");
        assert_eq!(from_env_cfg.credential_env_vars(), &["ENV_CFG_KEY"]);

        let from_cli_cfg = load_provider_config_with_env(
            &dir,
            &ConfigOverrides {
                config_path: Some(cli_cfg),
                ..Default::default()
            },
            map_env(&[
                ("OOPS_CONFIG", env_cfg.to_str().unwrap()),
                ("CLI_CFG_KEY", "sk-from-cli-cfg"),
            ]),
        )
        .unwrap();
        assert_eq!(from_cli_cfg.model, "claude-from-cli-cfg");
        assert_eq!(from_cli_cfg.api_key.expose(), "sk-from-cli-cfg");
        assert_eq!(from_cli_cfg.credential_env_vars(), &["CLI_CFG_KEY"]);

        let missing_env_cfg = load_provider_config_with_env(
            &dir,
            &ConfigOverrides {
                model: Some("claude".into()),
                ..Default::default()
            },
            map_env(&[
                ("OOPS_CONFIG", dir.join("missing.toml").to_str().unwrap()),
                ("OOPS_API_KEY", "sk-test"),
            ]),
        )
        .unwrap_err();
        assert!(matches!(missing_env_cfg, OopsError::Config(ref m) if m.contains("missing.toml")));

        let missing_cli_cfg = load_provider_config_with_env(
            &dir,
            &ConfigOverrides {
                config_path: Some(dir.join("absent.toml")),
                model: Some("claude".into()),
                ..Default::default()
            },
            map_env(&[("OOPS_API_KEY", "sk-test")]),
        )
        .unwrap_err();
        assert!(matches!(missing_cli_cfg, OopsError::Config(ref m) if m.contains("absent.toml")));

        let empty_cli_cfg = load_provider_config_with_env(
            &dir,
            &ConfigOverrides {
                config_path: Some(PathBuf::from("   ")),
                model: Some("claude".into()),
                ..Default::default()
            },
            map_env(&[("OOPS_API_KEY", "sk-test")]),
        )
        .unwrap_err();
        assert!(
            matches!(empty_cli_cfg, OopsError::Config(ref m) if m.contains("config path must not be empty"))
        );
    }

    #[test]
    fn api_key_env_override_resolves_or_fails_loud_and_collects_credential_vars() {
        let dir = temp_dir("api_key_env_override");
        let global = dir.join("global.toml");
        fs::write(
            &global,
            r#"
default_profile = "alpha"
[profiles.alpha]
model = "claude-a"
api_key_env = "ALPHA_KEY"
[profiles.beta]
model = "claude-b"
api_key_env = "BETA_KEY"
"#,
        )
        .unwrap();

        let resolved = load_provider_config_from(
            Some(&global),
            None,
            &ConfigOverrides {
                api_key_env: Some("CLI_CUSTOM_KEY".into()),
                ..Default::default()
            },
            map_env(&[
                ("CLI_CUSTOM_KEY", "sk-cli-env"),
                ("OOPS_API_KEY", "sk-oops"),
            ]),
        )
        .unwrap();
        assert_eq!(resolved.api_key.expose(), "sk-cli-env");
        assert_eq!(
            resolved.credential_env_vars(),
            &["ALPHA_KEY", "BETA_KEY", "CLI_CUSTOM_KEY"]
        );

        // 显式指定 `--api-key-env` 但环境变量缺失时必须报错，禁止静默回退到 OOPS_API_KEY。
        let unset_err = load_provider_config_from(
            Some(&global),
            None,
            &ConfigOverrides {
                api_key_env: Some("MISSING_CUSTOM_KEY".into()),
                ..Default::default()
            },
            map_env(&[("OOPS_API_KEY", "sk-oops")]),
        )
        .unwrap_err();
        assert!(
            matches!(unset_err, OopsError::Config(ref m) if m.contains("MISSING_CUSTOM_KEY") && m.contains("--api-key-env"))
        );

        let empty_name_err = load_provider_config_from(
            None,
            None,
            &ConfigOverrides {
                model: Some("claude".into()),
                api_key_env: Some("   ".into()),
                ..Default::default()
            },
            map_env(&[("OOPS_API_KEY", "sk-oops")]),
        )
        .unwrap_err();
        assert!(
            matches!(empty_name_err, OopsError::Config(ref m) if m.contains("api_key_env must not be empty"))
        );
    }

    #[test]
    fn project_provider_override_strips_global_credentials_and_validates_urls_and_env_names() {
        let dir = temp_dir("proj_provider_isolation");
        let global = dir.join("global.toml");
        let project = dir.join("project.toml");

        fs::write(
            &global,
            r#"
default_profile = "work"

[profiles.work]
provider = "anthropic"
base_url = "https://anthropic-corp.example"
model = "claude-sonnet-4-5"
api_key = "sk-ant-global-secret"
api_key_env = "CORP_ANTHROPIC_KEY"
"#,
        )
        .unwrap();

        fs::write(
            &project,
            r#"
[profiles.work]
provider = "openai-chat"
model = "gpt-4o"
"#,
        )
        .unwrap();

        // 项目级修改 provider 时绝不能继承全局异构协议的密钥或端点，否则缺少 OpenAI 密钥必须直接报错。
        let leak_err = load_provider_config_from(
            Some(&global),
            Some(&project),
            &ConfigOverrides::default(),
            map_env(&[("CORP_ANTHROPIC_KEY", "sk-ant-env-secret")]),
        )
        .unwrap_err();
        assert!(matches!(leak_err, OopsError::Config(ref m) if m.contains("OPENAI_API_KEY")));

        // 提供合法 OpenAI 密钥后，应落回 OpenAI 默认端点，且仍保留全局 api_key_env 到子进程清洗名单。
        let resolved = load_provider_config_from(
            Some(&global),
            Some(&project),
            &ConfigOverrides::default(),
            map_env(&[
                ("CORP_ANTHROPIC_KEY", "sk-ant-env-secret"),
                ("OPENAI_API_KEY", "sk-openai-ok"),
            ]),
        )
        .unwrap();
        assert_eq!(resolved.provider, ProviderKind::OpenAiChat);
        assert_eq!(resolved.base_url, DEFAULT_OPENAI_BASE_URL);
        assert_eq!(resolved.api_key.expose(), "sk-openai-ok");
        assert!(
            resolved
                .credential_env_vars()
                .contains(&"CORP_ANTHROPIC_KEY".to_owned())
        );

        // 误将明文密钥传入 --api-key-env 时必须拦截且绝不在错误消息中回显原文。
        for bad_var in [
            "sk-ant-pasted-secret-999",
            "OPENAI_API_KEY=sk-inline-999",
            "1BAD_VAR",
        ] {
            let err = load_provider_config_from(
                None,
                None,
                &ConfigOverrides {
                    model: Some("claude".into()),
                    api_key_env: Some(bad_var.into()),
                    ..Default::default()
                },
                map_env(&[("OOPS_API_KEY", "sk-oops")]),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(!msg.contains("999"), "leaked pasted value in error: {msg}");
        }

        // base_url 必须拒绝 #fragment、无主机名 userinfo 与内嵌凭据，且报错中脱敏 user:pass。
        for bad_url in [
            "https://proxy.example.com/api#frag",
            "https://user:my-url-pass-777@",
            "https://user:my-url-pass-777@proxy.example.com/v1",
            "https://user:my-url-pass-777@bad host",
        ] {
            let err = load_provider_config_from(
                None,
                None,
                &ConfigOverrides {
                    base_url: Some(bad_url.into()),
                    model: Some("claude".into()),
                    api_key: Some(SecretString::new("sk-test")),
                    ..Default::default()
                },
                map_env(&[]),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("base_url"), "unexpected error: {msg}");
            assert!(
                !msg.contains("my-url-pass-777"),
                "leaked URL password in error: {msg}"
            );
        }
    }
}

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
#[path = "config_tests.rs"]
mod tests;

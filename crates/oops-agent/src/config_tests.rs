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

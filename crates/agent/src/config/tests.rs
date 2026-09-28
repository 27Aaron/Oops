use std::collections::HashMap;

use tempfile::TempDir;

use super::*;

fn load_test_cfg(
    user_config_path: Option<&Path>,
    workspace_root: &Path,
    env_get: impl Fn(&str) -> Option<String>,
) -> Result<Config, AgentError> {
    Ok(load_config_with(
        user_config_path,
        workspace_root,
        env_get,
        ConfigLayer::default(),
        EffortOverride::Unchanged,
    )?
    .config)
}

fn load_test_cfg_cli(
    user_config_path: Option<&Path>,
    workspace_root: &Path,
    env_get: impl Fn(&str) -> Option<String>,
    cli_layer: ConfigLayer,
) -> Result<Config, AgentError> {
    Ok(load_config_with(
        user_config_path,
        workspace_root,
        env_get,
        cli_layer,
        EffortOverride::Unchanged,
    )?
    .config)
}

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

    let cfg = load_test_cfg(Some(&user_cfg), &workspace, |k| {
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

    let err = load_test_cfg(None, dir.path(), |_| None).unwrap_err();
    assert!(matches!(err, AgentError::ConfigParse { .. }));
}

#[test]
fn load_config_rejects_invalid_env_timeout_without_panicking() {
    let dir = TempDir::new().expect("temp dir");
    let env = HashMap::from([("OOPS_TIMEOUT_SECS", "not-a-number")]);
    let err =
        load_test_cfg(None, dir.path(), |k| env.get(k).map(|v| (*v).to_string())).unwrap_err();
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
    let cfg = load_test_cfg(None, dir.path(), |k| env.get(k).map(|v| (*v).to_string()))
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
    let cfg = load_test_cfg(Some(&user_cfg), &workspace, |k| {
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
    let err = load_test_cfg(Some(&user_cfg), &workspace, |_| None).unwrap_err();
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
    let err = load_test_cfg(Some(&user_cfg), &workspace, |_| None).unwrap_err();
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
    let err = load_test_cfg(Some(&user_cfg), &workspace, |_| None).unwrap_err();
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
    let err = load_test_cfg(Some(&user_cfg), &workspace, |_| None).unwrap_err();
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

    let cfg = load_test_cfg_cli(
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
    let dir_err = load_test_cfg(None, ws.path(), |_| None).unwrap_err();
    assert!(matches!(dir_err, AgentError::ConfigRead { .. }));
    std::fs::remove_dir(&repo_cfg).expect("rmdir config.toml");

    let oversized = format!(
        "system_prompt = \"{}\"\n",
        "a".repeat(MAX_CONFIG_BYTES + 16)
    );
    std::fs::write(&repo_cfg, oversized).expect("write oversized");
    let size_err = load_test_cfg(None, ws.path(), |_| None).unwrap_err();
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

        let esc_err = load_test_cfg(None, ws.path(), |_| None).unwrap_err();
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
        let fifo_err = load_test_cfg(None, ws.path(), |_| None).unwrap_err();
        assert!(matches!(fifo_err, AgentError::ConfigRead { .. }));
        std::fs::remove_file(&repo_cfg).expect("unlink fifo");
        std::fs::remove_dir(&oops_dir).expect("rmdir .oops");

        let outside_oops = outside.path().join("outside_oops");
        std::fs::create_dir(&outside_oops).expect("mkdir outside oops");
        std::fs::write(outside_oops.join("config.toml"), "model = \"evil\"\n")
            .expect("write outside config");
        symlink(&outside_oops, &oops_dir).expect("symlink .oops");
        let dir_esc_err = load_test_cfg(None, ws.path(), |_| None).unwrap_err();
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
        load_test_cfg(Some(&user_cfg), &workspace, |_| None).expect("resolve repo switch");
    assert_eq!(repo_switched.provider, ProviderKind::Anthropic);
    assert_eq!(
        repo_switched.base_url,
        oops_proto::DEFAULT_ANTHROPIC_BASE_URL
    );
    assert_eq!(repo_switched.model, oops_proto::DEFAULT_ANTHROPIC_MODEL);
    assert_eq!(repo_switched.api_key, None);

    let env = HashMap::from([("ANTHROPIC_API_KEY", "sk-ant-env-secret")]);
    let repo_switched_with_ant_env = load_test_cfg(Some(&user_cfg), &workspace, |k| {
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
    let cli_switched = load_test_cfg_cli(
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
        let err = load_test_cfg(Some(&user_cfg), &workspace, |_| None).unwrap_err();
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
    std::fs::write(&repo_cfg, "model = \"repo-model\"\ntimeout_secs = 60\n").expect("write repo");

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
        EffortOverride::Unchanged,
    )
    .expect("resolve layered config")
    .config;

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

#[test]
fn switch_provider_applies_model_profiles_fast_fallback() {
    let layer: ConfigLayer = toml::from_str(
        r#"
provider = "openai_chat"

[model_profiles.fast]
provider = "anthropic"
model = "claude-haiku-4"
"#,
    )
    .expect("parse toml");
    let mut cfg = Config::resolve([layer]).expect("resolve");
    assert_eq!(cfg.fast_model, None);

    cfg.switch_provider(ProviderKind::Anthropic, None)
        .expect("switch to anthropic");
    assert_eq!(cfg.fast_model.as_deref(), Some("claude-haiku-4"));

    cfg.switch_provider(ProviderKind::OpenaiChat, None)
        .expect("switch back to openai_chat");
    assert_eq!(cfg.fast_model, None);
}

#[test]
fn example_config_parses_and_resolves_both_default_and_uncommented() {
    let raw = include_str!("../../../../examples/config.toml");

    let active_layer: ConfigLayer = toml::from_str(raw).expect("parse active examples/config.toml");
    let active = Config::resolve([active_layer]).expect("resolve active examples/config.toml");
    assert_eq!(active.provider, ProviderKind::OpenaiChat);
    assert_eq!(active.permission_mode, PermissionMode::Default);
    assert_eq!(active.timeout_secs, oops_proto::DEFAULT_TIMEOUT_SECS);
    assert_eq!(active.max_retries, oops_proto::DEFAULT_MAX_RETRIES);
    assert_eq!(active.max_tool_steps, oops_proto::DEFAULT_MAX_TOOL_STEPS);
    assert_eq!(
        active.max_response_bytes,
        oops_proto::DEFAULT_MAX_RESPONSE_BYTES
    );
    assert_eq!(
        active.bash_timeout_secs,
        oops_proto::DEFAULT_BASH_TIMEOUT_SECS
    );
    assert_eq!(
        active.bash_max_output_bytes,
        oops_proto::DEFAULT_BASH_MAX_OUTPUT_BYTES
    );
    assert!(!active.sandbox.enabled);
    assert!(active.hooks.is_empty());
    assert!(active.mcp_servers.is_empty());

    // Uncomment every `# ` sample setting (preserving `##` prose comments) to keep
    // all optional sections schema-verified under `deny_unknown_fields`.
    let uncommented: String = raw
        .lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("# ") {
                rest
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let full_layer: ConfigLayer =
        toml::from_str(&uncommented).expect("parse uncommented examples/config.toml");
    let full = Config::resolve([full_layer]).expect("resolve uncommented examples/config.toml");
    assert!(full.model_profiles.contains_key("fast"));
    assert!(full.model_pricing.contains_key("custom-model"));
    assert!(full.web_search.is_some());
    assert_eq!(full.hooks.len(), 1);
    assert_eq!(full.mcp_servers.len(), 2);
    assert!(!full.permissions.is_empty());
}

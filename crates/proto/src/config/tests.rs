use super::*;

#[test]
fn secret_string_redacts_debug_and_display_and_config_debug() {
    let raw_key = "sk-live-super-secret-value-999";
    let secret = SecretString::new(raw_key).expect("valid secret");
    assert_eq!(secret.expose(), raw_key);
    assert!(!format!("{secret:?}").contains(raw_key));
    assert!(!format!("{secret}").contains(raw_key));

    let config = Config::resolve([ConfigLayer {
        api_key: Some(secret),
        ..ConfigLayer::default()
    }])
    .expect("resolve config");
    let debug_repr = format!("{config:?}");
    assert!(!debug_repr.contains(raw_key));
    assert!(debug_repr.contains("[REDACTED]"));
}

#[test]
fn resolve_applies_layer_precedence_and_normalizes_base_url() {
    let user_layer = ConfigLayer {
        base_url: Some("https://user.example.com/v1/".to_string()),
        model: Some("user-model".to_string()),
        timeout_secs: Some(60),
        ..ConfigLayer::default()
    };
    let repo_layer = ConfigLayer {
        model: Some("repo-model".to_string()),
        max_response_bytes: Some(4096),
        ..ConfigLayer::default()
    };
    let env_layer = ConfigLayer {
        api_key: Some(SecretString::new("sk-env").expect("secret")),
        model: Some("env-model".to_string()),
        ..ConfigLayer::default()
    };

    let resolved = Config::resolve([user_layer, repo_layer, env_layer]).expect("valid config");
    assert_eq!(resolved.base_url, "https://user.example.com/v1");
    assert_eq!(resolved.model, "env-model");
    assert_eq!(resolved.timeout_secs, 60);
    assert_eq!(resolved.max_response_bytes, 4096);
    assert_eq!(
        resolved.api_key.as_ref().map(SecretString::expose),
        Some("sk-env")
    );
}

#[test]
fn config_layer_rejects_unknown_toml_keys() {
    let err = toml::from_str::<ConfigLayer>("model = \"gpt-4o\"\nunknown_flag = true").unwrap_err();
    assert!(err.to_string().contains("unknown field"));
}

#[test]
fn resolve_rejects_invalid_url_empty_model_and_zero_limits() {
    let bad_url = Config::resolve([ConfigLayer {
        base_url: Some("ftp://example.com".to_string()),
        ..ConfigLayer::default()
    }]);
    assert_eq!(
        bad_url,
        Err(ProtoError::InvalidConfig {
            field: "base_url",
            reason: "must start with `http://` or `https://`",
        })
    );

    let bad_model = Config::resolve([ConfigLayer {
        model: Some("   ".to_string()),
        ..ConfigLayer::default()
    }]);
    assert!(matches!(
        bad_model,
        Err(ProtoError::InvalidConfig { field: "model", .. })
    ));

    let bad_timeout = Config::resolve([ConfigLayer {
        timeout_secs: Some(0),
        ..ConfigLayer::default()
    }]);
    assert!(matches!(
        bad_timeout,
        Err(ProtoError::InvalidConfig {
            field: "timeout_secs",
            ..
        })
    ));

    let zero_retries = Config::resolve([ConfigLayer {
        max_retries: Some(0),
        ..ConfigLayer::default()
    }])
    .expect("zero retries disables retry cleanly");
    assert_eq!(zero_retries.max_retries, 0);

    let excessive_retries = Config::resolve([ConfigLayer {
        max_retries: Some(MAX_ALLOWED_RETRIES + 1),
        ..ConfigLayer::default()
    }]);
    assert!(matches!(
        excessive_retries,
        Err(ProtoError::InvalidConfig {
            field: "max_retries",
            ..
        })
    ));

    let zero_compact = Config::resolve([ConfigLayer {
        auto_compact_tokens: Some(0),
        ..ConfigLayer::default()
    }]);
    assert!(matches!(
        zero_compact,
        Err(ProtoError::InvalidConfig {
            field: "auto_compact_tokens",
            ..
        })
    ));
}

#[test]
fn multi_provider_profiles_select_active_provider_and_reject_unknown_keys() {
    let toml_text = r#"
provider = "openai_chat"

[providers.openai_chat]
base_url = "http://127.0.0.1:8000/v1"
model = "chat-model"
api_key = "sk-chat"

[providers.anthropic]
base_url = "http://127.0.0.1:8000/v1"
model = "ant-model"
api_key = "sk-ant"
"#;

    let file_layer: ConfigLayer = toml::from_str(toml_text).expect("parse multi-provider toml");

    let chat_cfg = Config::resolve([file_layer.clone()]).expect("resolve chat");
    assert_eq!(chat_cfg.provider, ProviderKind::OpenaiChat);
    assert_eq!(chat_cfg.model, "chat-model");
    assert_eq!(
        chat_cfg.api_key.as_ref().map(SecretString::expose),
        Some("sk-chat")
    );

    let ant_cfg = Config::resolve([
        file_layer,
        ConfigLayer {
            provider: Some(ProviderKind::Anthropic),
            ..ConfigLayer::default()
        },
    ])
    .expect("resolve anthropic");
    assert_eq!(ant_cfg.provider, ProviderKind::Anthropic);
    assert_eq!(ant_cfg.model, "ant-model");
    assert_eq!(
        ant_cfg.api_key.as_ref().map(SecretString::expose),
        Some("sk-ant")
    );

    let bad = toml::from_str::<ConfigLayer>(
        "[providers.anthropic]\nmodel = \"m\"\nunknown_field = true\n",
    );
    assert!(bad.is_err());

    let ant_default = Config::resolve([ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        ..ConfigLayer::default()
    }])
    .expect("resolve anthropic defaults");
    assert_eq!(ant_default.base_url, DEFAULT_ANTHROPIC_BASE_URL);
    assert_eq!(ant_default.model, DEFAULT_ANTHROPIC_MODEL);
}

#[test]
fn flat_top_level_fields_do_not_leak_across_providers() {
    let flat_openai = ConfigLayer {
        provider: Some(ProviderKind::OpenaiChat),
        base_url: Some("https://openai-proxy.example/v1".to_string()),
        model: Some("gpt-4.1".to_string()),
        api_key: Some(SecretString::new("sk-openai-only").expect("secret")),
        ..ConfigLayer::default()
    };

    let switched_to_anthropic = Config::resolve([
        flat_openai.clone(),
        ConfigLayer {
            provider: Some(ProviderKind::Anthropic),
            ..ConfigLayer::default()
        },
    ])
    .expect("resolve switched anthropic");
    assert_eq!(switched_to_anthropic.provider, ProviderKind::Anthropic);
    assert_eq!(switched_to_anthropic.base_url, DEFAULT_ANTHROPIC_BASE_URL);
    assert_eq!(switched_to_anthropic.model, DEFAULT_ANTHROPIC_MODEL);
    assert_eq!(switched_to_anthropic.api_key, None);
    let retained_openai = switched_to_anthropic
        .provider_profiles
        .get(&ProviderKind::OpenaiChat)
        .expect("retained openai profile");
    assert_eq!(retained_openai.base_url, "https://openai-proxy.example/v1");
    assert_eq!(retained_openai.model, "gpt-4.1");
    assert_eq!(
        retained_openai.api_key.as_ref().map(SecretString::expose),
        Some("sk-openai-only")
    );

    let flat_anthropic = ConfigLayer {
        provider: Some(ProviderKind::Anthropic),
        api_key: Some(SecretString::new("sk-ant-only").expect("secret")),
        ..ConfigLayer::default()
    };
    let switched_to_openai = Config::resolve([
        flat_anthropic,
        ConfigLayer {
            provider: Some(ProviderKind::OpenaiChat),
            ..ConfigLayer::default()
        },
    ])
    .expect("resolve switched openai");
    assert_eq!(switched_to_openai.provider, ProviderKind::OpenaiChat);
    assert_eq!(switched_to_openai.base_url, DEFAULT_OPENAI_BASE_URL);
    assert_eq!(switched_to_openai.model, DEFAULT_OPENAI_MODEL);
    assert_eq!(switched_to_openai.api_key, None);

    let implicit_default_openai = ConfigLayer {
        api_key: Some(SecretString::new("sk-default-oai").expect("secret")),
        base_url: Some("https://default-oai.example/v1".to_string()),
        model: Some("gpt-custom".to_string()),
        ..ConfigLayer::default()
    };
    let overridden = Config::resolve([
        implicit_default_openai,
        ConfigLayer {
            provider: Some(ProviderKind::Anthropic),
            ..ConfigLayer::default()
        },
    ])
    .expect("resolve overridden implicit default");
    assert_eq!(overridden.provider, ProviderKind::Anthropic);
    assert_eq!(overridden.base_url, DEFAULT_ANTHROPIC_BASE_URL);
    assert_eq!(overridden.model, DEFAULT_ANTHROPIC_MODEL);
    assert_eq!(overridden.api_key, None);
}

#[test]
fn resolve_validates_and_normalizes_inactive_provider_profiles() {
    let bad_scheme: ConfigLayer = toml::from_str(
        r#"
provider = "openai_chat"
[providers.anthropic]
base_url = "ftp://invalid.example/v1"
"#,
    )
    .expect("parse toml");
    assert_eq!(
        Config::resolve([bad_scheme]),
        Err(ProtoError::InvalidConfig {
            field: "base_url",
            reason: "must start with `http://` or `https://`",
        })
    );

    let missing_host: ConfigLayer = toml::from_str(
        r#"
provider = "openai_chat"
[providers.anthropic]
base_url = "https://"
"#,
    )
    .expect("parse toml");
    assert!(matches!(
        Config::resolve([missing_host]),
        Err(ProtoError::InvalidConfig {
            field: "base_url",
            ..
        })
    ));

    let blank_model: ConfigLayer = toml::from_str(
        r#"
provider = "openai_chat"
[providers.openai_responses]
model = "   "
"#,
    )
    .expect("parse toml");
    assert_eq!(
        Config::resolve([blank_model]),
        Err(ProtoError::InvalidConfig {
            field: "model",
            reason: "must not be empty",
        })
    );

    let valid_inactive: ConfigLayer = toml::from_str(
        r#"
provider = "openai_chat"
[providers.anthropic]
base_url = "  https://ant.example/v1/  "
model = "  claude-sonnet-4  "
"#,
    )
    .expect("parse toml");
    let resolved = Config::resolve([valid_inactive]).expect("resolve valid inactive");
    let ant = resolved
        .provider_profiles
        .get(&ProviderKind::Anthropic)
        .expect("anthropic profile");
    assert_eq!(ant.base_url, "https://ant.example/v1");
    assert_eq!(ant.model, "claude-sonnet-4");
}

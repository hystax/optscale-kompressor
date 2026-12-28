use std::time::Duration;

use super::env::EnvEffect;
use super::policy::{
    CacheTtl, ColdRecompact, FrozenPrefix, PromptCacheKey, PromptCacheRetention, ToolsOrder,
};
use super::storage::RefsBackend;
use super::*;

#[test]
fn the_frozen_prefix_setting_can_be_set_from_the_environment() {
    // `apply_proxy_field` ignores keys it does not know, silently, so a
    // field added to the struct is not reachable from `KOMPRESSOR__*`
    // until it is added here too. This one was not: the override was
    // accepted and did nothing, and the run it was meant to configure came
    // back as a control that looked like a failed experiment.
    let mut config = Config::default();
    assert_eq!(config.proxy.frozen_prefix, FrozenPrefix::Marker);
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__FROZEN_PREFIX".into(),
        "first_seen".into(),
    )]);
    assert_eq!(config.proxy.frozen_prefix, FrozenPrefix::FirstSeen);
    config.apply_env(&[("KOMPRESSOR__PROXY__FROZEN_PREFIX".into(), "marker".into())]);
    assert_eq!(config.proxy.frozen_prefix, FrozenPrefix::Marker);
}

#[test]
fn retrieve_replay_is_off_by_default_and_set_per_provider_or_from_the_environment() {
    let mut config = Config::default();
    assert!(!config.proxy.retrieve_replay);
    config.apply_env(&[("KOMPRESSOR__PROXY__RETRIEVE_REPLAY".into(), "true".into())]);
    assert!(config.proxy.retrieve_replay);

    let parsed: Config =
        toml::from_str("[proxy.providers.anthropic]\nretrieve_replay = true\n").expect("parses");
    assert!(!parsed.proxy.retrieve_replay);
    assert!(
        parsed
            .for_provider("anthropic")
            .expect("anthropic has overrides")
            .proxy
            .retrieve_replay
    );
    assert!(parsed.for_provider("openai").is_none());
}

#[test]
fn the_prefix_stabilisers_are_off_by_default_and_set_per_provider_or_from_the_environment() {
    let mut config = Config::default();
    assert_eq!(config.proxy.prompt_cache_key, PromptCacheKey::Client);
    assert_eq!(config.proxy.tools_order, ToolsOrder::Client);
    assert!(!config.proxy.sticky_beta);
    assert!(config.proxy.reasoning_elide_models.is_empty());
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__REASONING_ELIDE_MODELS".into(),
        "deepseek-reasoner, kimi-k2*,".into(),
    )]);
    assert_eq!(
        config.proxy.reasoning_elide_models,
        ["deepseek-reasoner", "kimi-k2*"]
    );
    let listed: Config =
        toml::from_str("[proxy]\nreasoning_elide_models = [\"glm-4.6\"]\n").unwrap();
    assert_eq!(listed.proxy.reasoning_elide_models, ["glm-4.6"]);
    assert!(!config.proxy.tools_defer);
    assert_eq!(config.proxy.tools_defer_min_tools, 12);
    config.apply_env(&[
        ("KOMPRESSOR__PROXY__TOOLS_DEFER".into(), "true".into()),
        (
            "KOMPRESSOR__PROXY__TOOLS_DEFER_MIN_TOOLS".into(),
            "20".into(),
        ),
        (
            "KOMPRESSOR__PROXY__TOOLS_DEFER_KEEP".into(),
            "Bash, Read".into(),
        ),
    ]);
    assert!(config.proxy.tools_defer);
    assert_eq!(config.proxy.tools_defer_min_tools, 20);
    assert_eq!(config.proxy.tools_defer_keep, ["Bash", "Read"]);
    let deferring: Config =
        toml::from_str("[proxy.providers.anthropic]\ntools_defer = true\n").unwrap();
    assert!(!deferring.proxy.tools_defer);
    assert!(
        deferring
            .for_provider("anthropic")
            .unwrap()
            .proxy
            .tools_defer
    );
    assert!(!config.proxy.tools_compact);
    config.apply_env(&[("KOMPRESSOR__PROXY__TOOLS_COMPACT".into(), "true".into())]);
    assert!(config.proxy.tools_compact);
    let per_provider: Config =
        toml::from_str("[proxy.providers.openai]\ntools_compact = true\n").unwrap();
    assert!(!per_provider.proxy.tools_compact);
    assert!(
        per_provider
            .for_provider("openai")
            .expect("openai has overrides")
            .proxy
            .tools_compact
    );

    config.apply_env(&[
        (
            "KOMPRESSOR__PROXY__PROMPT_CACHE_KEY".into(),
            "conversation".into(),
        ),
        ("KOMPRESSOR__PROXY__TOOLS_ORDER".into(), "pinned".into()),
        ("KOMPRESSOR__PROXY__STICKY_BETA".into(), "true".into()),
    ]);
    assert_eq!(config.proxy.prompt_cache_key, PromptCacheKey::Conversation);
    assert_eq!(config.proxy.tools_order, ToolsOrder::Pinned);
    assert!(config.proxy.sticky_beta);
    // A typo leaves the setting alone.
    config.apply_env(&[("KOMPRESSOR__PROXY__TOOLS_ORDER".into(), "sorted".into())]);
    assert_eq!(config.proxy.tools_order, ToolsOrder::Pinned);

    let parsed: Config = toml::from_str(
        "[proxy.providers.anthropic]\nsticky_beta = true\ntools_order = \"pinned\"\n\
             [proxy.providers.openai]\nprompt_cache_key = \"conversation\"\n",
    )
    .unwrap();
    assert!(
        !parsed.proxy.sticky_beta,
        "the deployment default is untouched"
    );
    let anthropic = parsed
        .for_provider("anthropic")
        .expect("anthropic has overrides");
    assert!(anthropic.proxy.sticky_beta);
    assert_eq!(anthropic.proxy.tools_order, ToolsOrder::Pinned);
    assert_eq!(anthropic.proxy.prompt_cache_key, PromptCacheKey::Client);
    let openai = parsed.for_provider("openai").expect("openai has overrides");
    assert_eq!(openai.proxy.prompt_cache_key, PromptCacheKey::Conversation);
    assert!(!openai.proxy.sticky_beta);

    assert!(toml::from_str::<Config>("[proxy]\ntools_order = \"sorted\"\n").is_err());
}

#[test]
fn the_read_decisions_are_off_by_default_and_set_per_provider_or_from_the_environment() {
    let mut config = Config::default();
    assert!(!config.proxy.superseded_reads && !config.proxy.matured_reads);
    assert_eq!(
        (
            config.proxy.matured_quiesce_turns,
            config.proxy.matured_max_hold_turns,
            config.proxy.matured_min_bytes
        ),
        (5, 25, 2_048)
    );
    config.apply_env(&[
        ("KOMPRESSOR__PROXY__SUPERSEDED_READS".into(), "true".into()),
        ("KOMPRESSOR__PROXY__MATURED_READS".into(), "true".into()),
        (
            "KOMPRESSOR__PROXY__MATURED_QUIESCE_TURNS".into(),
            "8".into(),
        ),
        (
            "KOMPRESSOR__PROXY__MATURED_MAX_HOLD_TURNS".into(),
            "40".into(),
        ),
        ("KOMPRESSOR__PROXY__MATURED_MIN_BYTES".into(), "4096".into()),
    ]);
    assert!(config.proxy.superseded_reads && config.proxy.matured_reads);
    assert_eq!(
        (
            config.proxy.matured_quiesce_turns,
            config.proxy.matured_max_hold_turns,
            config.proxy.matured_min_bytes
        ),
        (8, 40, 4_096)
    );
    // Not a number: left alone.
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__MATURED_QUIESCE_TURNS".into(),
        "soon".into(),
    )]);
    assert_eq!(config.proxy.matured_quiesce_turns, 8);
    assert!(config.validate().is_ok());
    // Zero turns is no wait at all, and is refused.
    config.proxy.matured_quiesce_turns = 0;
    assert!(config.validate().is_err());

    let parsed: Config = toml::from_str(
        "[proxy.providers.anthropic]\nsuperseded_reads = true\nmatured_reads = true\n",
    )
    .unwrap();
    assert!(!parsed.proxy.matured_reads);
    let anthropic = parsed
        .for_provider("anthropic")
        .expect("anthropic has overrides");
    assert!(anthropic.proxy.superseded_reads && anthropic.proxy.matured_reads);
}

#[test]
fn cold_recompaction_is_off_by_default_and_set_per_provider_or_from_the_environment() {
    let mut config = Config::default();
    assert_eq!(config.proxy.cold_recompact, ColdRecompact::Off);
    assert_eq!(config.proxy.cold_recompact_margin, Duration::from_secs(60));

    config.apply_env(&[
        (
            "KOMPRESSOR__PROXY__COLD_RECOMPACT".into(),
            "predicted".into(),
        ),
        (
            "KOMPRESSOR__PROXY__COLD_RECOMPACT_MARGIN".into(),
            "2m".into(),
        ),
    ]);
    assert_eq!(config.proxy.cold_recompact, ColdRecompact::Predicted);
    assert_eq!(config.proxy.cold_recompact_margin, Duration::from_secs(120));
    // A typo leaves the setting alone.
    config.apply_env(&[("KOMPRESSOR__PROXY__COLD_RECOMPACT".into(), "always".into())]);
    assert_eq!(config.proxy.cold_recompact, ColdRecompact::Predicted);

    let parsed: Config =
        toml::from_str("[proxy.providers.anthropic]\ncold_recompact = \"observed\"\n").unwrap();
    assert_eq!(parsed.proxy.cold_recompact, ColdRecompact::Off);
    let anthropic = parsed
        .for_provider("anthropic")
        .expect("anthropic has overrides");
    assert_eq!(anthropic.proxy.cold_recompact, ColdRecompact::Observed);
    assert!(toml::from_str::<Config>("[proxy]\ncold_recompact = \"always\"\n").is_err());
}

#[test]
fn prompt_cache_retention_is_off_by_default_and_set_per_provider_or_from_the_environment() {
    let mut config = Config::default();
    assert_eq!(
        config.proxy.prompt_cache_retention,
        PromptCacheRetention::Default
    );
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__PROMPT_CACHE_RETENTION".into(),
        "24h".into(),
    )]);
    assert_eq!(
        config.proxy.prompt_cache_retention,
        PromptCacheRetention::Extended
    );
    // A typo changes nothing: it is what the provider is asked to store.
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__PROMPT_CACHE_RETENTION".into(),
        "1d".into(),
    )]);
    assert_eq!(
        config.proxy.prompt_cache_retention,
        PromptCacheRetention::Extended
    );

    let parsed: Config =
        toml::from_str("[proxy.providers.openai]\nprompt_cache_retention = \"24h\"\n")
            .expect("parses");
    assert_eq!(
        parsed.proxy.prompt_cache_retention,
        PromptCacheRetention::Default
    );
    let openai = parsed.for_provider("openai").expect("openai has overrides");
    assert_eq!(
        openai.proxy.prompt_cache_retention,
        PromptCacheRetention::Extended
    );
    assert!(parsed.for_provider("anthropic").is_none());
    assert!(toml::from_str::<Config>("[proxy]\nprompt_cache_retention = \"12h\"\n").is_err());
}

#[test]
fn the_cache_ttl_setting_can_be_set_from_the_environment_and_a_typo_changes_nothing() {
    let mut config = Config::default();
    assert_eq!(config.proxy.cache_ttl, CacheTtl::Default);
    config.apply_env(&[("KOMPRESSOR__PROXY__CACHE_TTL".into(), "adaptive".into())]);
    assert_eq!(config.proxy.cache_ttl, CacheTtl::Adaptive);
    config.apply_env(&[("KOMPRESSOR__PROXY__CACHE_TTL".into(), "1h".into())]);
    assert_eq!(config.proxy.cache_ttl, CacheTtl::OneHour);
    // It changes what the provider bills, so an unknown value is ignored
    // rather than read as any of the three.
    config.apply_env(&[("KOMPRESSOR__PROXY__CACHE_TTL".into(), "60m".into())]);
    assert_eq!(config.proxy.cache_ttl, CacheTtl::OneHour);
    let parsed: Config = toml::from_str("[proxy]\ncache_ttl = \"1h\"\n").expect("parses");
    assert_eq!(parsed.proxy.cache_ttl, CacheTtl::OneHour);
}

#[test]
fn keep_warm_is_on_by_default_and_reachable_from_the_environment() {
    let mut config = Config::default();
    assert!(config.proxy.cache_keep_warm);
    assert_eq!(
        config.proxy.cache_keep_warm_interval,
        Duration::from_secs(270)
    );
    assert_eq!(config.proxy.cache_keep_warm_max_pings, 11);
    assert_eq!(config.proxy.cache_keep_warm_background_pings, 4);
    config.apply_env(&[("KOMPRESSOR__PROXY__CACHE_KEEP_WARM".into(), "false".into())]);
    assert!(!config.proxy.cache_keep_warm);
    config.apply_env(&[
        ("KOMPRESSOR__PROXY__CACHE_KEEP_WARM".into(), "true".into()),
        (
            "KOMPRESSOR__PROXY__CACHE_KEEP_WARM_INTERVAL".into(),
            "4m".into(),
        ),
        (
            "KOMPRESSOR__PROXY__CACHE_KEEP_WARM_MAX_PINGS".into(),
            "5".into(),
        ),
    ]);
    assert!(config.proxy.cache_keep_warm);
    assert_eq!(
        config.proxy.cache_keep_warm_interval,
        Duration::from_secs(240)
    );
    assert_eq!(config.proxy.cache_keep_warm_max_pings, 5);
    assert_eq!(config.proxy.cache_keep_warm_background_pings, 4);
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__CACHE_KEEP_WARM_BACKGROUND_PINGS".into(),
        "0".into(),
    )]);
    assert_eq!(config.proxy.cache_keep_warm_background_pings, 0);
    assert_eq!(config.proxy.cache_keep_warm_max_conversations, 1_024);
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__CACHE_KEEP_WARM_MAX_CONVERSATIONS".into(),
        "2".into(),
    )]);
    assert_eq!(config.proxy.cache_keep_warm_max_conversations, 2);
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__CACHE_KEEP_WARM".into(),
        "false".into(),
    )]);
    let anthropic = config.for_provider("anthropic").expect("scoped");
    assert!(!anthropic.proxy.cache_keep_warm, "the provider table wins");
    assert!(config.proxy.cache_keep_warm, "and changes nothing else");
}

#[test]
fn the_learned_stop_is_on_by_default_and_can_be_turned_off() {
    let config = Config::default();
    assert!(config.proxy.cache_keep_warm_learned_stop);

    let file: Config = toml::from_str("[proxy]\ncache_keep_warm_learned_stop = false\n").unwrap();
    assert!(!file.proxy.cache_keep_warm_learned_stop);

    let mut environment = Config::default();
    environment.apply_env(&[(
        "KOMPRESSOR__PROXY__CACHE_KEEP_WARM_LEARNED_STOP".into(),
        "false".into(),
    )]);
    assert!(!environment.proxy.cache_keep_warm_learned_stop);
}

#[test]
fn zero_token_pings_are_on_by_default_and_can_be_turned_off_every_way() {
    let config = Config::default();
    assert!(config.proxy.cache_keep_warm_zero_tokens);
    assert!(
        config
            .redacted_toml()
            .contains("cache_keep_warm_zero_tokens = true")
    );

    let file: Config = toml::from_str("[proxy]\ncache_keep_warm_zero_tokens = false\n").unwrap();
    assert!(!file.proxy.cache_keep_warm_zero_tokens);

    let mut environment = Config::default();
    environment.apply_env(&[(
        "KOMPRESSOR__PROXY__CACHE_KEEP_WARM_ZERO_TOKENS".into(),
        "false".into(),
    )]);
    assert!(!environment.proxy.cache_keep_warm_zero_tokens);

    let provider: Config =
        toml::from_str("[proxy.providers.anthropic]\ncache_keep_warm_zero_tokens = false\n")
            .unwrap();
    assert!(provider.proxy.cache_keep_warm_zero_tokens);
    let anthropic = provider.for_provider("anthropic").expect("scoped");
    assert!(!anthropic.proxy.cache_keep_warm_zero_tokens);
}

#[test]
fn a_keep_warm_interval_the_cache_would_not_survive_is_rejected() {
    for interval in [Duration::ZERO, Duration::from_secs(300)] {
        let mut config = Config::default();
        config.proxy.cache_keep_warm_interval = interval;
        assert!(config.validate().is_err(), "{interval:?}");
    }
    assert!(Config::default().validate().is_ok());
}

#[test]
fn an_unreadable_frozen_prefix_leaves_the_default_standing() {
    // This setting changes what the provider is billed for. A typo must
    // not turn it on, and must not turn it off either.
    let mut config = Config::default();
    config.apply_env(&[(
        "KOMPRESSOR__PROXY__FROZEN_PREFIX".into(),
        "first-seen".into(),
    )]);
    assert_eq!(config.proxy.frozen_prefix, FrozenPrefix::Marker);
    config.proxy.frozen_prefix = FrozenPrefix::FirstSeen;
    config.apply_env(&[("KOMPRESSOR__PROXY__FROZEN_PREFIX".into(), "nonsense".into())]);
    assert_eq!(config.proxy.frozen_prefix, FrozenPrefix::FirstSeen);
}

#[test]
fn the_structured_environment_form_overlays_a_file() {
    let mut config = Config::default();
    config.apply_env(&[
        ("KOMPRESSOR__ENGINE__MODE".into(), "aggressive".into()),
        ("KOMPRESSOR__SERVER__LISTEN".into(), "0.0.0.0:9000".into()),
        ("KOMPRESSOR__REFS__BACKEND".into(), "memory".into()),
    ]);
    assert_eq!(config.engine.mode, kompressor_engine::Mode::Aggressive);
    assert_eq!(config.server.listen, "0.0.0.0:9000");
    assert_eq!(config.refs.backend, RefsBackend::Memory);
}

/// One test rather than four, because `discover` reads process-global
/// environment and a working directory: split across parallel tests they
/// would race each other.

#[test]
fn the_flat_environment_names_still_work() {
    // an existing deployment's environment has to keep meaning what it meant
    let mut config = Config::default();
    config.apply_env(&[
        ("KOMPRESSOR_MODE".into(), "lossless".into()),
        ("KOMPRESSOR_MAX_ARRAY_ITEMS".into(), "25".into()),
        ("KOMPRESSOR_PROTECTED_ROLES".into(), "assistant,tool".into()),
        ("KOMPRESSOR_MIN_TOKENS".into(), "900".into()),
        ("KOMPRESSOR_TIMEOUT".into(), "5s".into()),
    ]);
    assert_eq!(config.engine.mode, kompressor_engine::Mode::Lossless);
    assert_eq!(config.engine.max_array_items, 25);
    assert_eq!(config.engine.protected_roles, vec!["assistant", "tool"]);
    assert_eq!(
        config.proxy.min_tokens, 900,
        "a plugin knob, not an engine one"
    );
    assert_eq!(config.proxy.compress_timeout, Duration::from_secs(5));
}

/// Reproduced in the 2026-11-11 review through `check-config`: the flat
/// spelling set *after* the structured one won. Both orders are checked,
/// because one favourable ordering is all a single-pass overlay needs to
/// pass.
#[test]
fn the_structured_spelling_wins_in_either_order() {
    let structured = (
        "KOMPRESSOR__ENGINE__MAX_ARRAY_ITEMS".to_string(),
        "7".to_string(),
    );
    let flat = ("KOMPRESSOR_MAX_ARRAY_ITEMS".to_string(), "25".to_string());
    for vars in [
        vec![structured.clone(), flat.clone()],
        vec![flat.clone(), structured.clone()],
    ] {
        let mut config = Config::default();
        config.apply_env(&vars);
        assert_eq!(config.engine.max_array_items, 7, "order {vars:?}");
    }

    // The same holds for a setting that lives outside the engine section.
    let structured = (
        "KOMPRESSOR__PROXY__MIN_TOKENS".to_string(),
        "300".to_string(),
    );
    let flat = ("KOMPRESSOR_MIN_TOKENS".to_string(), "900".to_string());
    for vars in [
        vec![structured.clone(), flat.clone()],
        vec![flat.clone(), structured.clone()],
    ] {
        let mut config = Config::default();
        config.apply_env(&vars);
        assert_eq!(config.proxy.min_tokens, 300, "order {vars:?}");
    }
}

/// The shared engine permit is set per deployment as often as any listen
/// address, now that it bounds the proxy too.
#[test]
fn the_engine_permit_is_reachable_from_the_environment() {
    let mut config = Config::default();
    config.apply_env(&[
        (
            "KOMPRESSOR__SERVER__MAX_INFLIGHT_COMPRESSIONS".into(),
            "1".into(),
        ),
        ("KOMPRESSOR__SERVER__QUEUE_TIMEOUT".into(), "250ms".into()),
    ]);
    assert_eq!(config.server.max_inflight_compressions, 1);
    assert_eq!(config.server.inflight_limit(), 1);
    assert_eq!(config.server.queue_timeout, Duration::from_millis(250));
    config.apply_env(&[(
        "KOMPRESSOR__SERVER__MAX_INFLIGHT_COMPRESSIONS".into(),
        "lots".into(),
    )]);
    assert_eq!(
        config.server.max_inflight_compressions, 1,
        "unreadable: ignored"
    );
}

/// A structured value its setting cannot read leaves the flat one in
/// force, rather than reverting the setting to its default.
#[test]
fn an_unreadable_structured_value_leaves_the_flat_one_in_force() {
    let mut config = Config::default();
    config.apply_env(&[
        ("KOMPRESSOR__ENGINE__MAX_ARRAY_ITEMS".into(), "many".into()),
        ("KOMPRESSOR_MAX_ARRAY_ITEMS".into(), "25".into()),
    ]);
    assert_eq!(config.engine.max_array_items, 25);
}

#[test]
fn an_empty_environment_value_does_not_override() {
    let mut config = Config::default();
    let before = config.engine.max_array_items;
    config.apply_env(&[("KOMPRESSOR_MAX_ARRAY_ITEMS".into(), String::new())]);
    assert_eq!(config.engine.max_array_items, before);
}

/// A mistyped value used to be ignored without a trace; the record says
/// which variables changed a setting and which did not, by name alone.
#[test]
fn what_each_environment_variable_did_is_on_record() {
    let mut config = Config::default();
    config.apply_env(&[
        ("PATH".into(), "/usr/bin".into()),
        (
            "KOMPRESSOR__PROXY__COLD_RECOMPACT".into(),
            "predicted".into(),
        ),
        ("KOMPRESSOR__PROXY__CACHE_KEEP_WARM".into(), "treu".into()),
        ("KOMPRESSOR__PROXY__RETRIEVE_TOOOL".into(), "always".into()),
        ("KOMPRESSOR__ENGINE__MAX_ARRAY_ITEMS".into(), String::new()),
        ("KOMPRESSOR_MAX_ARRAY_ITEMS".into(), "7".into()),
        (
            "KOMPRESSOR_CONFIG".into(),
            "/etc/kompressor/config.toml".into(),
        ),
        ("KOMPRESSOR__AUTH__MODE".into(), "apikeys?".into()),
    ]);
    let effect = |name: &str| {
        let found: Vec<EnvEffect> = config
            .env
            .iter()
            .filter(|one| one.name == name)
            .map(|one| one.effect)
            .collect();
        assert_eq!(found.len(), 1, "{name}: {:?}", config.env);
        found[0]
    };
    assert_eq!(config.env.len(), 7, "only this service's variables");
    assert_eq!(
        effect("KOMPRESSOR__PROXY__COLD_RECOMPACT"),
        EnvEffect::Applied
    );
    assert_eq!(effect("KOMPRESSOR_MAX_ARRAY_ITEMS"), EnvEffect::Applied);
    assert_eq!(
        effect("KOMPRESSOR__PROXY__CACHE_KEEP_WARM"),
        EnvEffect::NoEffect
    );
    assert_eq!(
        effect("KOMPRESSOR__PROXY__RETRIEVE_TOOOL"),
        EnvEffect::NoEffect
    );
    assert_eq!(
        effect("KOMPRESSOR__ENGINE__MAX_ARRAY_ITEMS"),
        EnvEffect::NoEffect
    );
    assert_eq!(effect("KOMPRESSOR_CONFIG"), EnvEffect::Elsewhere);
    // Refused, which stops the server: it did something.
    assert_eq!(effect("KOMPRESSOR__AUTH__MODE"), EnvEffect::Applied);
    let text = toml::to_string(&config).expect("toml");
    assert!(!text.contains("KOMPRESSOR"), "the record is not a setting");
}

#[test]
fn a_socks5_proxy_comes_from_a_file_or_the_environment_and_its_password_never_shows() {
    let from_file: Config = toml::from_str(
        "[network]\nsocks5 = \"socks5h://proxy:1080\"\nsocks5_username = \"u\"\nsocks5_password = \"filepass\"\nno_proxy = [\".internal\"]\n",
    )
    .expect("parses");
    from_file.validate().expect("valid");
    assert!(!from_file.redacted_toml().contains("filepass"));
    assert!(!format!("{from_file:?}").contains("filepass"));

    let mut config = Config::default();
    assert!(config.network.outbound().unwrap().is_direct());
    config.apply_env(&[
        (
            "KOMPRESSOR__NETWORK__SOCKS5".into(),
            "socks5h://u:urlpass@proxy:1080".into(),
        ),
        (
            "KOMPRESSOR__NETWORK__SOCKS5_PASSWORD".into(),
            "hunter2".into(),
        ),
        (
            "KOMPRESSOR__NETWORK__NO_PROXY".into(),
            "minio.internal, 10.0.0.0/8,".into(),
        ),
    ]);
    config.validate().expect("valid");
    assert_eq!(config.network.no_proxy, ["minio.internal", "10.0.0.0/8"]);
    let route = config.network.outbound().unwrap();
    assert_eq!(route.describe().unwrap(), "socks5h://proxy:1080 as u");
    assert!(!route.proxies("minio.internal"));
    let shown = config.redacted_toml();
    assert!(shown.contains("[network]"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
    assert!(!shown.contains("urlpass"), "{shown}");
    assert!(
        shown.contains("socks5_password = \"<redacted>\""),
        "{shown}"
    );
    assert!(
        shown.contains("socks5 = \"socks5h://u:<redacted>@proxy:1080\""),
        "{shown}"
    );

    // A proxy address that is not one stops the service rather than
    // leaving it to try a direct route.
    config.network.socks5 = "http://proxy:3128".into();
    assert!(config.validate().is_err());
}

#[test]
fn the_log_settings_still_come_from_the_environment() {
    let mut config = Config::default();
    config.apply_env(&[
        ("KOMPRESSOR__LOG__LEVEL".into(), "debug".into()),
        ("KOMPRESSOR__LOG__FORMAT".into(), "json".into()),
        ("KOMPRESSOR__LOG__PAYLOADS".into(), "true".into()),
    ]);
    assert_eq!(config.log.level, "debug");
    assert_eq!(config.log.format, "json");
    assert!(config.log.payloads);
}

#[test]
fn the_deadline_for_a_cached_conversation_is_reachable_from_the_environment() {
    let mut config = Config::default();
    assert_eq!(
        config.proxy.compress_timeout_cached,
        Duration::from_secs(10)
    );
    let key = "KOMPRESSOR__PROXY__COMPRESS_TIMEOUT_CACHED";
    config.apply_env(&[(key.into(), "20s".into())]);
    assert_eq!(
        config.proxy.compress_timeout_cached,
        Duration::from_secs(20)
    );
    // A typo leaves the setting alone.
    config.apply_env(&[(key.into(), "soon".into())]);
    assert_eq!(
        config.proxy.compress_timeout_cached,
        Duration::from_secs(20)
    );
}

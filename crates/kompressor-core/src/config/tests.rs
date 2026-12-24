use std::path::PathBuf;
use std::time::Duration;

use super::env::EnvEffect;
use super::load::{merge_toml, overlay_dir};
use super::mcp::McpServerConfig;
use super::policy::{CacheTtl, FrozenPrefix, RetrieveTool};
use super::server::{ApiKey, AuthConfig, AuthMode};
use super::storage::RefsBackend;
use super::upstream::{SubscriptionUpstream, Upstream};
use super::*;

#[test]
fn mcp_servers_are_none_by_default() {
    assert!(Config::default().mcp.servers.is_empty());
}

#[test]
fn an_mcp_server_entry_takes_defaults_for_what_it_does_not_name() {
    let config: Config = toml::from_str(
        "[[mcp.servers]]\nname = \"fs\"\ncommand = \"npx\"\n\
             args = [\"-y\", \"@modelcontextprotocol/server-filesystem\"]\n\
             [mcp.servers.env]\nFS_ROOT = \"/srv\"\n\
             [[mcp.servers]]\nname = \"wiki\"\ncommand = \"wiki-mcp\"\ncompress = false\n",
    )
    .expect("parses");
    config.validate().expect("valid");
    let [fs, wiki] = config.mcp.servers.as_slice() else {
        panic!("two servers: {:?}", config.mcp.servers);
    };
    assert_eq!(fs.name, "fs");
    assert_eq!(fs.command.as_deref(), Some("npx"));
    assert_eq!(fs.args, ["-y", "@modelcontextprotocol/server-filesystem"]);
    assert_eq!(fs.env.get("FS_ROOT").map(String::as_str), Some("/srv"));
    assert_eq!(fs.url, None);
    assert!(fs.compress, "compressing is the default");
    assert!(!wiki.compress);
    assert!(wiki.args.is_empty() && wiki.env.is_empty());
    assert_eq!(fs.startup_timeout, Duration::from_secs(60));
    // The rest of `[mcp]` is untouched by naming servers.
    assert_eq!(config.mcp.path, "/mcp");
}

#[test]
fn an_mcp_server_startup_timeout_is_a_duration_above_zero() {
    let config: Config = toml::from_str(
        "[[mcp.servers]]\nname = \"fs\"\ncommand = \"npx\"\nstartup_timeout = \"5s\"\n",
    )
    .expect("parses");
    assert_eq!(
        config.mcp.servers[0].startup_timeout,
        Duration::from_secs(5)
    );
    config.validate().expect("valid");

    let zero: Config = toml::from_str(
        "[[mcp.servers]]\nname = \"fs\"\ncommand = \"npx\"\nstartup_timeout = \"0s\"\n",
    )
    .expect("parses");
    let error = zero
        .validate()
        .expect_err("a zero timeout fails every server");
    assert!(error.to_string().contains("startup_timeout"), "{error}");
}

#[test]
fn an_mcp_server_list_timeout_is_a_duration_above_zero() {
    let config: Config = toml::from_str(
        "[[mcp.servers]]\nname = \"fs\"\ncommand = \"npx\"\nlist_timeout = \"2s\"\n",
    )
    .expect("parses");
    assert_eq!(config.mcp.servers[0].list_timeout, Duration::from_secs(2));
    assert_eq!(
        McpServerConfig::default().list_timeout,
        Duration::from_secs(10)
    );
    config.validate().expect("valid");

    let zero: Config = toml::from_str(
        "[[mcp.servers]]\nname = \"fs\"\ncommand = \"npx\"\nlist_timeout = \"0s\"\n",
    )
    .expect("parses");
    let error = zero.validate().expect_err("zero lists nothing");
    assert!(error.to_string().contains("list_timeout"), "{error}");
}

#[test]
fn a_misspelt_mcp_server_key_is_refused() {
    assert!(
        toml::from_str::<Config>("[[mcp.servers]]\nname = \"fs\"\ncomand = \"npx\"\n").is_err()
    );
}

#[test]
fn a_zero_purge_interval_is_rejected() {
    let mut config = Config::default();
    config.refs.purge_interval = Duration::ZERO;
    assert!(config.validate().is_err());
}

#[test]
fn provider_overrides_read_from_a_file_apply_to_that_provider_only() {
    let config: Config = toml::from_str(
        "[proxy]\ncache_ttl = \"default\"\n\
             [proxy.providers.anthropic]\ncache_ttl = \"adaptive\"\nfrozen_prefix = \"first_seen\"\n\
             [proxy.providers.anthropic.engine]\nenable_code_aware = false\n",
    )
    .expect("parses");
    config.validate().expect("valid");
    let anthropic = config.for_provider("anthropic").expect("named");
    assert_eq!(anthropic.proxy.cache_ttl, CacheTtl::Adaptive);
    assert_eq!(anthropic.proxy.frozen_prefix, FrozenPrefix::FirstSeen);
    assert!(!anthropic.engine.enable_code_aware);
    assert_eq!(
        anthropic.proxy.retrieve_tool, config.proxy.retrieve_tool,
        "what it does not name it inherits"
    );
    assert!(
        config.for_provider("openai").is_none(),
        "openai keeps the defaults"
    );
    assert!(config.engine.enable_code_aware);
    assert_eq!(config.proxy.cache_ttl, CacheTtl::Default);
}

#[test]
fn a_provider_this_build_does_not_know_is_rejected() {
    let config: Config =
        toml::from_str("[proxy.providers.antrhopic]\ncache_ttl = \"1h\"\n").expect("parses");
    assert!(
        config.validate().is_err(),
        "a typo must not silently do nothing"
    );
    assert!(
        toml::from_str::<Config>("[proxy.providers.anthropic]\ncache_tll = \"1h\"\n").is_err(),
        "nor a misspelt setting"
    );
}

#[test]
fn provider_overrides_can_be_set_from_the_environment() {
    let mut config = Config::default();
    config.apply_env(&[
        (
            "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__CACHE_TTL".into(),
            "adaptive".into(),
        ),
        (
            "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__FROZEN_PREFIX".into(),
            "first_seen".into(),
        ),
        (
            "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__RETRIEVE_TOOL".into(),
            "Always".into(),
        ),
        (
            "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__MIN_TOKENS".into(),
            "1000".into(),
        ),
        (
            "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__ENGINE__ENABLE_CODE_AWARE".into(),
            "false".into(),
        ),
        (
            "KOMPRESSOR__PROXY__PROVIDERS__OPENAI__COMPRESS".into(),
            "false".into(),
        ),
    ]);
    config.validate().expect("valid");
    let anthropic = config.for_provider("anthropic").unwrap();
    assert_eq!(anthropic.proxy.cache_ttl, CacheTtl::Adaptive);
    assert_eq!(anthropic.proxy.frozen_prefix, FrozenPrefix::FirstSeen);
    assert_eq!(anthropic.proxy.retrieve_tool, RetrieveTool::Always);
    assert_eq!(anthropic.proxy.min_tokens, 1000);
    assert!(!anthropic.engine.enable_code_aware);
    assert!(anthropic.proxy.compress);
    let openai = config.for_provider("openai").unwrap();
    assert!(!openai.proxy.compress);
    assert!(openai.engine.enable_code_aware);
    assert_eq!(openai.proxy.cache_ttl, CacheTtl::Default);
}

#[test]
fn an_unreadable_provider_override_changes_nothing() {
    let mut config = Config::default();
    config.apply_env(&[
        (
            "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__CACHE_TTL".into(),
            "60m".into(),
        ),
        (
            "KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__NOT_A_SETTING".into(),
            "1".into(),
        ),
        (
            "KOMPRESSOR__PROXY__PROVIDERS__GEMINI__CACHE_TTL".into(),
            "1h".into(),
        ),
    ]);
    assert!(!config.proxy.providers.contains_key("gemini"));
    let anthropic = config
        .for_provider("anthropic")
        .unwrap_or_else(|| config.clone());
    assert_eq!(anthropic.proxy.cache_ttl, CacheTtl::Default);
    config.validate().expect("still valid");
}

#[test]
fn the_retrieve_tool_can_be_set_from_the_environment() {
    // Needed to test `retrieve_tool = "always"` against the cache break the
    // `auto` injection causes: the tool appears in `tools` the turn the
    // first handle is minted, and `tools` precedes every cached message.
    // The override was accepted and ignored before this arm existed.
    let mut config = Config::default();
    assert_eq!(config.proxy.retrieve_tool, RetrieveTool::Auto);
    config.apply_env(&[("KOMPRESSOR__PROXY__RETRIEVE_TOOL".into(), "always".into())]);
    assert_eq!(config.proxy.retrieve_tool, RetrieveTool::Always);
    config.apply_env(&[("KOMPRESSOR__PROXY__RETRIEVE_TOOL".into(), "never".into())]);
    assert_eq!(config.proxy.retrieve_tool, RetrieveTool::Never);
    config.apply_env(&[("KOMPRESSOR__PROXY__RETRIEVE_TOOL".into(), "nonsense".into())]);
    assert_eq!(
        config.proxy.retrieve_tool,
        RetrieveTool::Never,
        "an unreadable value leaves the setting standing"
    );
}

#[test]
fn an_unknown_proxy_setting_changes_nothing() {
    // The trap, asserted. `_ => {}` swallowed two real mistakes in one
    // session; the arm now warns, and this pins the other half — a name
    // this build does not read must not quietly alter something adjacent.
    let mut config = Config::default();
    let before = (
        config.proxy.retrieve_tool,
        config.proxy.frozen_prefix,
        config.proxy.enabled,
        config.proxy.min_tokens,
    );
    config.apply_env(&[
        ("KOMPRESSOR__PROXY__RETRIEVE_TOOOL".into(), "always".into()),
        (
            "KOMPRESSOR__PROXY__FROZEN-PREFIX".into(),
            "first_seen".into(),
        ),
        ("KOMPRESSOR__PROXY__NOT_A_SETTING".into(), "1".into()),
    ]);
    assert_eq!(
        (
            config.proxy.retrieve_tool,
            config.proxy.frozen_prefix,
            config.proxy.enabled,
            config.proxy.min_tokens,
        ),
        before
    );
}

/// An environment holding exactly `vars`, so the lookup can be tested
/// without `set_var`, which this crate's `forbid(unsafe_code)` rules out.
fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> {
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.into())
}

#[test]
fn xdg_config_home_outranks_the_home_directory() {
    let env = env_of(&[
        ("XDG_CONFIG_HOME", "/xdg"),
        ("HOME", "/home/u"),
        ("USERPROFILE", "/profile"),
    ]);
    assert_eq!(
        Config::user_config_in(env),
        Some(PathBuf::from("/xdg/kompressor/config.toml"))
    );
}

/// An empty `XDG_CONFIG_HOME` is unset, not a relative `kompressor/`.
#[test]
fn an_empty_xdg_config_home_is_ignored() {
    let env = env_of(&[("XDG_CONFIG_HOME", ""), ("HOME", "/home/u")]);
    let found = Config::user_config_in(env).expect("a home to fall back on");
    assert!(found.is_absolute() || cfg!(windows), "{found:?}");
    assert!(found.ends_with(".config/kompressor/config.toml"));
}

/// PowerShell and cmd leave `HOME` unset. Reading only `HOME`, the
/// per-user file was never found there.
#[cfg(windows)]
#[test]
fn on_windows_the_user_config_is_under_the_profile() {
    let env = env_of(&[("USERPROFILE", r"C:\Users\u")]);
    assert_eq!(
        Config::user_config_in(env),
        Some(PathBuf::from(r"C:\Users\u\.config\kompressor\config.toml"))
    );
}

#[cfg(unix)]
#[test]
fn on_unix_the_user_config_is_under_home() {
    let env = env_of(&[("HOME", "/home/u"), ("USERPROFILE", "/elsewhere")]);
    assert_eq!(
        Config::user_config_in(env),
        Some(PathBuf::from("/home/u/.config/kompressor/config.toml"))
    );
}

#[test]
fn with_no_home_at_all_there_is_no_user_config() {
    assert_eq!(Config::user_config_in(env_of(&[])), None);
}

#[cfg(windows)]
#[test]
fn the_windows_system_config_is_under_program_data() {
    let env = env_of(&[("ProgramData", r"C:\ProgramData")]);
    assert_eq!(
        Config::system_path_in(env),
        Some(PathBuf::from(r"C:\ProgramData\kompressor\config.toml"))
    );
    assert_eq!(Config::system_path_in(env_of(&[])), None);
}

#[cfg(unix)]
#[test]
fn the_unix_system_config_is_under_etc() {
    assert_eq!(
        Config::system_path_in(env_of(&[])),
        Some(PathBuf::from("/etc/kompressor/config.toml"))
    );
}

#[test]
fn the_defaults_are_a_working_single_tenant_deployment() {
    let config = Config::default();
    assert!(config.validate().is_ok());
    assert_eq!(config.auth.mode, AuthMode::None);
    assert_eq!(config.engine.mode, kompressor_engine::Mode::Recoverable);
    assert!(!config.log.payloads, "fragments are not logged by default");
    assert_eq!(Upstream::default().api_family, "auto");
}

#[test]
fn upstream_url_validation_checks_the_actual_host_and_subscription_target() {
    let mut config = Config::default();
    config.proxy.upstreams.push(Upstream {
        name: "provider".into(),
        base_url: "http://localhost.example.com".into(),
        ..Default::default()
    });
    assert!(config.validate().is_err());
    config.proxy.upstreams[0].base_url = "http://[::1]:9000".into();
    assert!(config.validate().is_ok());
    config.proxy.upstreams[0].subscription = Some(SubscriptionUpstream {
        base_url: "http://remote.example.com".into(),
        ..Default::default()
    });
    assert!(config.validate().is_err());
    config.proxy.upstreams[0]
        .subscription
        .as_mut()
        .unwrap()
        .base_url = "https://remote.example.com".into();
    assert!(config.validate().is_ok());
}

#[test]
fn api_key_auth_with_no_keys_is_refused() {
    let config = Config {
        auth: AuthConfig {
            mode: AuthMode::ApiKeys,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(config.validate().is_err());
}

#[test]
fn a_plaintext_upstream_is_refused_unless_it_is_deliberate() {
    let mut config = Config::default();
    config.proxy.upstreams.push(Upstream {
        name: "remote".into(),
        base_url: "http://api.example.com".into(),
        ..Default::default()
    });
    assert!(config.validate().is_err(), "credentials would go in clear");

    config.proxy.allow_insecure_upstream = true;
    assert!(config.validate().is_ok());

    // a local model server is the case this exception exists for
    config.proxy.allow_insecure_upstream = false;
    config.proxy.upstreams[0].base_url = "http://127.0.0.1:11434".into();
    assert!(config.validate().is_ok());
}

#[test]
fn rendering_the_config_never_reveals_a_credential() {
    let mut config = Config::default();
    config.auth.secret = "cluster-secret".into();
    config.auth.mode = AuthMode::ApiKeys;
    config.auth.keys.push(ApiKey {
        key: "sk-real-key".into(),
        tenant: "team-a".into(),
        ..Default::default()
    });
    config.proxy.upstreams.push(Upstream {
        name: "openai".into(),
        base_url: "https://api.openai.com".into(),
        headers: [(
            "Authorization".to_string(),
            "Bearer sk-upstream".to_string(),
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    });
    let rendered = config.redacted_toml();
    assert!(!rendered.contains("sk-real-key"));
    assert!(!rendered.contains("cluster-secret"));
    assert!(!rendered.contains("sk-upstream"));
    assert!(rendered.contains("team-a"), "non-secret fields survive");
}

#[test]
fn rendering_the_config_never_reveals_a_fronted_servers_environment() {
    let config: Config = toml::from_str(
        "[[mcp.servers]]\nname = \"gh\"\ncommand = \"gh-mcp\"\n\
         [mcp.servers.env]\nGITHUB_TOKEN = \"ghp_not_for_printing\"\n",
    )
    .unwrap();
    let rendered = config.redacted_toml();
    assert!(!rendered.contains("ghp_not_for_printing"), "{rendered}");
    assert!(
        rendered.contains("GITHUB_TOKEN") && rendered.contains("gh-mcp"),
        "what is not secret survives: {rendered}"
    );
}

#[test]
fn an_api_key_must_name_a_tenant_of_its_own() {
    let keyed = |keys: Vec<ApiKey>| {
        let mut config = Config::default();
        config.auth.mode = AuthMode::ApiKeys;
        config.auth.keys = keys;
        config
    };
    let key = |key: &str, tenant: &str| ApiKey {
        key: key.into(),
        tenant: tenant.into(),
        ..Default::default()
    };
    assert!(
        keyed(vec![key("k1", "team-a"), key("k2", "team-b")])
            .validate()
            .is_ok()
    );

    // The empty tenant is the anonymous namespace, shared with every caller
    // that presents no key at all.
    for tenant in ["", "  "] {
        let error = keyed(vec![key("k1", tenant)]).validate().unwrap_err();
        assert!(error.to_string().contains("no tenant"), "{error}");
    }

    // Lookup is first-match: the second entry's traffic was the first's.
    let error = keyed(vec![key("k1", "team-a"), key("k1", "team-b")])
        .validate()
        .unwrap_err();
    assert!(error.to_string().contains("team-b"), "{error}");

    // Two keys for one tenant is rotation, and stays legal.
    assert!(
        keyed(vec![key("k1", "team-a"), key("k2", "team-a")])
            .validate()
            .is_ok()
    );
}

#[test]
fn a_toml_file_round_trips() {
    let config = Config::default();
    let text = toml::to_string_pretty(&config).unwrap();
    let parsed: Config = toml::from_str(&text).unwrap();
    assert_eq!(parsed.engine.mode, config.engine.mode);
    assert_eq!(
        parsed.proxy.retrieve_max_rounds,
        config.proxy.retrieve_max_rounds
    );
}

/// `KOMPRESSOR__AUTH__MODE=api-keys` used to be ignored without a word,
/// leaving `none` in force: the server came up serving everyone as the
/// anonymous tenant. An auth mode that cannot be read is now an error at
/// validation, and the common spellings are understood.
#[test]
fn an_unreadable_auth_mode_in_the_environment_stops_the_server() {
    let env = |value: &str| {
        let mut config = Config::default();
        config.apply_env(&[("KOMPRESSOR__AUTH__MODE".into(), value.into())]);
        config
    };
    for spelling in ["api_keys", "API_KEYS", "api-keys", "ApiKeys"] {
        assert_eq!(env(spelling).auth.mode, AuthMode::ApiKeys, "{spelling}");
    }
    assert_eq!(env("none").auth.mode, AuthMode::None);
    assert!(env("none").validate().is_ok());

    for typo in ["api_key", "keys", "on", "true", "nonee"] {
        let config = env(typo);
        let error = config.validate().expect_err(typo).to_string();
        assert!(
            error.contains("auth.mode") && error.contains(typo),
            "{error}"
        );
    }

    // The environment can also turn a file's `api_keys` off, explicitly.
    let mut config = Config::default();
    config.auth.mode = AuthMode::ApiKeys;
    config.apply_env(&[("KOMPRESSOR__AUTH__MODE".into(), "none".into())]);
    assert_eq!(config.auth.mode, AuthMode::None);
}

/// The same for the fragment store: a misspelt `memory` kept SQLite, and
/// fragments the operator wanted held in memory were written to disk.
#[test]
fn an_unreadable_refs_backend_in_the_environment_stops_the_server() {
    let env = |value: &str| {
        let mut config = Config::default();
        config.apply_env(&[("KOMPRESSOR__REFS__BACKEND".into(), value.into())]);
        config
    };
    assert_eq!(env("memory").refs.backend, RefsBackend::Memory);
    assert_eq!(env("Memory").refs.backend, RefsBackend::Memory);
    assert_eq!(env("sqlite").refs.backend, RefsBackend::Sqlite);
    assert!(env("sqlite").validate().is_ok());
    let error = env("ephemeral").validate().unwrap_err().to_string();
    assert!(
        error.contains("refs.backend") && error.contains("ephemeral"),
        "{error}"
    );
}

/// The refusals never reach a file or the fingerprint of a configuration.
#[test]
fn refused_overrides_are_not_part_of_the_serialised_configuration() {
    let mut config = Config::default();
    config.apply_env(&[("KOMPRESSOR__AUTH__MODE".into(), "bogus".into())]);
    let text = toml::to_string(&config).unwrap();
    assert!(
        !text.contains("refused_env") && !text.contains("bogus"),
        "{text}"
    );
}

#[test]
fn an_unknown_key_in_a_config_file_is_an_error_not_a_silent_typo() {
    let text = "[engine]\nmax_array_itemz = 5\n";
    assert!(toml::from_str::<Config>(text).is_err());
}

#[test]
fn the_statistics_listener_is_off_until_a_file_or_the_environment_names_it() {
    assert!(Config::default().server.stats_listen.is_empty());
    let from_file: Config =
        toml::from_str("[server]\nstats_listen = \"127.0.0.1:8818\"\n").expect("parses");
    assert_eq!(from_file.server.stats_listen, "127.0.0.1:8818");
    let mut config = Config::default();
    config.apply_env(&[(
        "KOMPRESSOR__SERVER__STATS_LISTEN".into(),
        "0.0.0.0:9000".into(),
    )]);
    assert_eq!(config.server.stats_listen, "0.0.0.0:9000");
}

#[test]
fn backup_over_http_is_off_until_a_file_or_the_environment_turns_it_on() {
    assert!(!Config::default().maintenance.backup);
    let from_file: Config = toml::from_str("[maintenance]\nbackup = true\n").expect("parses");
    assert!(from_file.maintenance.backup);
    let mut config = Config::default();
    config.apply_env(&[("KOMPRESSOR__MAINTENANCE__BACKUP".into(), "true".into())]);
    assert!(config.maintenance.backup);
    assert!(toml::from_str::<Config>("[maintenance]\nbackups = true\n").is_err());
}

#[test]
fn scheduled_backups_need_a_directory_and_are_off_without_one() {
    use std::path::Path;
    let config = Config::default();
    assert_eq!(
        config.maintenance.schedule(),
        None,
        "no directory, no schedule"
    );
    assert!(!config.maintenance.actions);
    assert!(!config.maintenance.erase, "nothing is erased by default");
    assert_eq!(
        config.maintenance.optimize_every,
        Duration::from_secs(24 * 3_600),
        "the planner's figures are refreshed daily"
    );
    assert_eq!(
        config.stats.context_retention_days, 0,
        "kept with the request"
    );
    assert_eq!(config.maintenance.backup_keep, 7);

    let config: Config = toml::from_str(
        "[maintenance]\nbackup_dir = \"/var/lib/kompressor/backups\"\nbackup_every = \"6h\"\nbackup_keep = 3\nactions = true\n",
    )
    .expect("parses");
    config.validate().expect("valid");
    assert_eq!(
        config.maintenance.schedule(),
        Some((
            Path::new("/var/lib/kompressor/backups"),
            Duration::from_secs(6 * 3_600)
        ))
    );
    assert_eq!(config.maintenance.backup_keep, 3);
    assert!(config.maintenance.actions);

    // A directory with the interval set to zero is a place for manual
    // backups, not a schedule.
    let mut manual = config.clone();
    manual.maintenance.backup_every = Duration::ZERO;
    assert_eq!(manual.maintenance.schedule(), None);
    manual.validate().expect("valid");
    // Faster than a backup can be taken is a mistake, not a schedule.
    let mut hasty = config.clone();
    hasty.maintenance.backup_every = Duration::from_secs(5);
    let error = hasty.validate().expect_err("refused").to_string();
    assert!(error.contains("maintenance.backup_every"), "{error}");

    let mut env = Config::default();
    env.apply_env(&[
        (
            "KOMPRESSOR__MAINTENANCE__BACKUP_DIR".into(),
            "/srv/b".into(),
        ),
        ("KOMPRESSOR__MAINTENANCE__BACKUP_EVERY".into(), "12h".into()),
        ("KOMPRESSOR__MAINTENANCE__BACKUP_KEEP".into(), "0".into()),
        ("KOMPRESSOR__MAINTENANCE__ACTIONS".into(), "true".into()),
        ("KOMPRESSOR__MAINTENANCE__ERASE".into(), "true".into()),
        (
            "KOMPRESSOR__MAINTENANCE__OPTIMIZE_EVERY".into(),
            "6h".into(),
        ),
        ("KOMPRESSOR__STATS__RETENTION_DAYS".into(), "30".into()),
        (
            "KOMPRESSOR__STATS__CONTEXT_RETENTION_DAYS".into(),
            "7".into(),
        ),
    ]);
    assert_eq!(
        env.maintenance.optimize_every,
        Duration::from_secs(6 * 3_600)
    );
    assert_eq!(env.stats.retention_days, 30);
    assert_eq!(env.stats.context_retention_days, 7);
    assert_eq!(
        env.maintenance.schedule(),
        Some((Path::new("/srv/b"), Duration::from_secs(12 * 3_600)))
    );
    assert_eq!(env.maintenance.backup_keep, 0);
    assert!(env.maintenance.actions);
    assert!(env.maintenance.erase);
}

#[test]
fn the_age_a_backup_may_reach_follows_the_schedule_unless_it_is_set() {
    let mut config = Config::default();
    assert_eq!(config.maintenance.max_age(), None, "no backups asked for");
    config.maintenance.backup_dir = PathBuf::from("/srv/b");
    assert_eq!(
        config.maintenance.max_age(),
        Some(Duration::from_secs(2 * 24 * 3_600)),
        "one missed daily backup"
    );
    config.maintenance.backup_max_age = Duration::from_secs(3_600);
    assert_eq!(
        config.maintenance.max_age(),
        Some(Duration::from_secs(3_600))
    );
    // Held to an age with no schedule: someone else takes them.
    let alone: Config = toml::from_str("[maintenance]\nbackup_max_age = \"7days\"\n").unwrap();
    assert_eq!(alone.maintenance.schedule(), None);
    assert_eq!(
        alone.maintenance.max_age(),
        Some(Duration::from_secs(7 * 86_400))
    );
    let mut env = Config::default();
    env.apply_env(&[(
        "KOMPRESSOR__MAINTENANCE__BACKUP_MAX_AGE".into(),
        "36h".into(),
    )]);
    assert_eq!(
        env.maintenance.max_age(),
        Some(Duration::from_secs(36 * 3_600))
    );
}

#[test]
fn a_loaded_configuration_remembers_its_file() {
    assert_eq!(Config::default().source, None);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k.toml");
    std::fs::write(&path, "[stats]\nenabled = false\n").unwrap();
    let config = Config::load(Some(&path)).unwrap();
    assert_eq!(config.source.as_deref(), Some(path.as_path()));
    assert!(!toml::to_string(&config).unwrap().contains("source"));
}

#[test]
fn the_ref_browser_is_off_until_a_file_or_the_environment_turns_it_on() {
    assert!(!Config::default().refs.browse);
    let from_file: Config = toml::from_str("[refs]\nbrowse = true\n").expect("parses");
    assert!(from_file.refs.browse);
    let mut config = Config::default();
    config.apply_env(&[("KOMPRESSOR__REFS__BROWSE".into(), "true".into())]);
    assert!(config.refs.browse);
}

#[test]
fn the_off_site_copy_is_off_by_default_and_set_from_a_file_or_the_environment() {
    assert!(!Config::default().maintenance.s3.enabled);
    let from_file: Config = toml::from_str(
        "[maintenance.s3]\nenabled = true\nbucket = \"b\"\naccess_key_id = \"k\"\nsecret_access_key = \"s\"\nkeep = 3\n",
    )
    .expect("parses");
    assert!(from_file.maintenance.s3.enabled);
    assert_eq!(from_file.maintenance.s3.keep, 3);
    assert_eq!(from_file.maintenance.s3.location(), "s3://b/kompressor/");
    assert!(from_file.validate().is_ok());
    assert!(toml::from_str::<Config>("[maintenance.s3]\nbuckets = \"x\"\n").is_err());

    let mut config = Config::default();
    config.apply_env(&[
        ("KOMPRESSOR__MAINTENANCE__S3__ENABLED".into(), "true".into()),
        (
            "KOMPRESSOR__MAINTENANCE__S3__BUCKET".into(),
            "env-bucket".into(),
        ),
        (
            "KOMPRESSOR__MAINTENANCE__S3__ENDPOINT".into(),
            "http://minio:9000".into(),
        ),
        (
            "KOMPRESSOR__MAINTENANCE__S3__ACCESS_KEY_ID".into(),
            "k".into(),
        ),
        (
            "KOMPRESSOR__MAINTENANCE__S3__SECRET_ACCESS_KEY".into(),
            "s".into(),
        ),
        ("KOMPRESSOR__MAINTENANCE__S3__KEEP".into(), "5".into()),
        (
            "KOMPRESSOR__MAINTENANCE__S3__PATH_STYLE".into(),
            "false".into(),
        ),
    ]);
    let s3 = &config.maintenance.s3;
    assert!(s3.enabled && !s3.path_style);
    assert_eq!(
        (s3.bucket.as_str(), s3.endpoint.as_str(), s3.keep),
        ("env-bucket", "http://minio:9000", 5)
    );
    assert!(config.validate().is_ok());
    assert!(
        config.env.iter().all(|o| o.effect == EnvEffect::Applied),
        "every variable did something: {:?}",
        config.env
    );
}

#[test]
fn an_off_site_copy_that_cannot_work_stops_the_service_from_starting() {
    let mut config = Config::default();
    config.maintenance.s3.enabled = true;
    let error = config.validate().expect_err("no bucket").to_string();
    assert!(error.contains("maintenance.s3.bucket"), "{error}");
    // Off, the same settings are nobody's business.
    config.maintenance.s3.enabled = false;
    assert!(config.validate().is_ok());
}

#[test]
fn the_s3_secret_key_is_never_shown() {
    let mut config = Config::default();
    config.maintenance.s3.secret_access_key = "wJalrXUtnFEMI-secret".into();
    config.maintenance.s3.access_key_id = "AKIAEXAMPLE".into();
    let rendered = config.redacted_toml();
    assert!(!rendered.contains("wJalrXUtnFEMI-secret"), "{rendered}");
    assert!(rendered.contains("<redacted>"));
    assert!(!format!("{config:?}").contains("wJalrXUtnFEMI-secret"));
}

#[test]
fn the_overlay_directory_is_named_after_the_files_stem() {
    use std::path::Path;
    assert_eq!(
        overlay_dir(Path::new("/etc/kompressor/config.toml")),
        Path::new("/etc/kompressor/config.d")
    );
    assert_eq!(
        overlay_dir(Path::new("kompressor.toml")),
        Path::new("kompressor.d")
    );
}

#[test]
fn an_overlay_merges_tables_and_named_arrays_and_replaces_the_rest() {
    let mut base: toml::Table = r#"
            [server]
            listen = "127.0.0.1:18817"
            [proxy]
            tools_order = "client"
            [[proxy.upstreams]]
            name = "openai"
            path_prefix = "/v1"
            base_url = "https://gateway.example"
        "#
    .parse()
    .unwrap();
    let overlay: toml::Table = r#"
            [server]
            stats_listen = "127.0.0.1:8818"
            [[proxy.upstreams]]
            name = "openai"
            forward_auth = true
            [[proxy.upstreams]]
            name = "anthropic"
            path_prefix = "/v1/messages"
            base_url = "https://api.anthropic.com"
        "#
    .parse()
    .unwrap();
    merge_toml(&mut base, overlay);
    let config = Config::from_table(base).expect("merged config deserializes");
    assert_eq!(
        config.server.listen, "127.0.0.1:18817",
        "kept from the base"
    );
    assert_eq!(config.server.stats_listen, "127.0.0.1:8818");
    assert_eq!(config.proxy.upstreams.len(), 2, "appended, not replaced");
    let openai = &config.proxy.upstreams[0];
    assert_eq!(
        openai.base_url, "https://gateway.example",
        "the user's gateway survives"
    );
    assert!(openai.forward_auth);
    assert_eq!(config.proxy.upstreams[1].name, "anthropic");
}

#[test]
fn only_an_absent_overlay_directory_is_optional() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("config.toml");
    std::fs::write(&base, "").unwrap();
    assert!(Config::read_layered(&base).unwrap().1.is_empty());
    std::fs::write(overlay_dir(&base), "wrong file type").unwrap();
    let err = Config::read_layered(&base).unwrap_err();
    assert!(err.to_string().contains("config.d"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_broken_overlay_link_cannot_silently_drop_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("config.toml");
    std::fs::write(&base, "").unwrap();
    std::fs::create_dir(overlay_dir(&base)).unwrap();
    let link = overlay_dir(&base).join("20-routing.toml");
    std::os::unix::fs::symlink("missing", &link).unwrap();
    let err = Config::read_layered(&base).unwrap_err();
    assert!(err.to_string().contains("20-routing.toml"), "{err}");
}

#[test]
fn overlays_are_read_in_name_order_and_reported() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("config.toml");
    std::fs::write(&base, "[engine]\nmode = \"aggressive\"\n").unwrap();
    let d = dir.path().join("config.d");
    std::fs::create_dir(&d).unwrap();
    std::fs::write(d.join("90-last.toml"), "[engine]\nmode = \"lossless\"\n").unwrap();
    std::fs::write(
        d.join("50-setup.toml"),
        "[engine]\nmode = \"recoverable\"\n",
    )
    .unwrap();
    std::fs::write(d.join("99-ignored.toml.bak"), "not toml at all [").unwrap();
    let config = Config::load(Some(&base)).unwrap();
    assert_eq!(config.engine.mode, kompressor_engine::types::Mode::Lossless);
    assert_eq!(
        config.overlays,
        vec![d.join("50-setup.toml"), d.join("90-last.toml")]
    );
}

#[test]
fn a_typo_in_an_overlay_is_refused_and_names_the_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("config.toml");
    std::fs::write(&base, "").unwrap();
    std::fs::create_dir(dir.path().join("config.d")).unwrap();
    std::fs::write(
        dir.path().join("config.d/50-setup.toml"),
        "[proxy.providers.anthropic]\ncache_tll = \"1h\"\n",
    )
    .unwrap();
    let error = Config::load(Some(&base)).unwrap_err().to_string();
    assert!(error.contains("50-setup.toml"), "{error}");
}

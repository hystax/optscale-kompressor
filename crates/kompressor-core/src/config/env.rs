//! `KOMPRESSOR__…` variables over what the files said.

use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;

use super::Config;
use super::policy::{
    CacheTtl, ColdRecompact, ElisionGate, FrozenPrefix, GuardMode, PromptCacheKey,
    PromptCacheRetention, RetrieveExecution, RetrieveTool, ToolsOrder,
};
use super::providers::PROVIDERS;
use super::server::AuthMode;
use super::storage::RefsBackend;

/// One `KOMPRESSOR_*` variable the process was started with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EnvOverride {
    /// The variable's name, as it was spelt.
    pub name: String,
    pub effect: EnvEffect,
}

/// What a `KOMPRESSOR_*` variable did to the configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvEffect {
    /// It changed a setting from what the file and the defaults gave.
    Applied,
    /// It changed nothing: the name is not a setting, the value could not be
    /// read, or the value is the one already in force. The three cannot be
    /// told apart here, and the first two are the ones worth a look.
    NoEffect,
    /// Not a setting: read somewhere else, for something else.
    Elsewhere,
}

/// `KOMPRESSOR_*` variables that are not settings and are read where they are
/// used: the file to load, `wrap`'s home, the capture files, the build's
/// commit, and the credentials `mcp serve` takes its tenant from.
const ENV_READ_ELSEWHERE: [&str; 8] = [
    "CONFIG",
    "HOME",
    "BODY_CAPTURE",
    "WS_CAPTURE",
    "GIT_COMMIT",
    "API_KEY",
    "SECRET",
    "TENANT",
];

impl Config {
    /// Overlay environment variables. Split out from [`Config::load`] so it can
    /// be tested without touching the process environment.
    ///
    /// The structured form wins where both spellings name one setting, and it
    /// wins whatever order the variables arrive in. That takes two passes:
    /// every flat `KOMPRESSOR_<FIELD>` first, then every structured
    /// `KOMPRESSOR__SECTION__KEY`. One pass in arrival order let whichever came
    /// *later* in the process environment win — `KOMPRESSOR__ENGINE__MAX_ARRAY_ITEMS=7`
    /// then `KOMPRESSOR_MAX_ARRAY_ITEMS=25` resolved to 25, the reverse to 7,
    /// and `check-config` accepted both without a word.
    ///
    /// Within one spelling the later variable wins, as it always did. A
    /// structured value the setting cannot parse is ignored where its parser
    /// ignores it, which leaves the flat value (or the file's) in force rather
    /// than the default.
    pub fn apply_env(&mut self, vars: &[(String, String)]) {
        let named = || {
            vars.iter()
                .filter_map(|(key, value)| Some((key, key.strip_prefix("KOMPRESSOR_")?, value)))
        };
        // What each variable did is read off the configuration itself, before
        // and after: the parsers below ignore what they cannot read in a dozen
        // different ways, and this sees all of them.
        let mut before = self.settings();
        let mut apply = |config: &mut Config, name: &String, apply: &dyn Fn(&mut Config)| {
            let refused = config.refused_env.len();
            apply(config);
            let after = config.settings();
            let changed = after != before || config.refused_env.len() != refused;
            before = after;
            config.env.push(EnvOverride {
                name: name.clone(),
                effect: if changed {
                    EnvEffect::Applied
                } else {
                    EnvEffect::NoEffect
                },
            });
        };
        for (name, rest, value) in named().filter(|(_, rest, _)| !rest.starts_with('_')) {
            if ENV_READ_ELSEWHERE.contains(&rest) {
                self.env.push(EnvOverride {
                    name: name.clone(),
                    effect: EnvEffect::Elsewhere,
                });
            } else if value.is_empty() {
                apply(self, name, &|_| {});
            } else {
                apply(self, name, &|config| config.apply_flat(rest, value));
            }
        }
        for (name, rest, value) in named() {
            if let Some(rest) = rest.strip_prefix('_') {
                if value.is_empty() {
                    apply(self, name, &|_| {});
                } else {
                    apply(self, name, &|config| config.apply_structured(rest, value));
                }
            }
        }
    }

    /// `KOMPRESSOR__HOOKS__CURSOR__*`.
    fn apply_hooks_field(&mut self, field: &str, value: &str) {
        let Some(field) = field.strip_prefix("cursor__") else {
            return;
        };
        let cursor = &mut self.hooks.cursor;
        let list = |value: &str| -> Vec<String> {
            value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(String::from)
                .collect()
        };
        match field {
            "enabled" => {
                cursor.enabled = parse_bool_setting("hooks.cursor.enabled", value, cursor.enabled)
            }
            "shadow" => {
                cursor.shadow = parse_bool_setting("hooks.cursor.shadow", value, cursor.shadow)
            }
            "deadline" => {
                if let Some(d) = parse_duration(value) {
                    cursor.deadline = d;
                }
            }
            "mcp__enabled" => {
                cursor.mcp.enabled =
                    parse_bool_setting("hooks.cursor.mcp.enabled", value, cursor.mcp.enabled)
            }
            "mcp__skip_tools" => cursor.mcp.skip_tools = list(value),
            "shell__enabled" => {
                cursor.shell.enabled =
                    parse_bool_setting("hooks.cursor.shell.enabled", value, cursor.shell.enabled)
            }
            "shell__only_when_approved" => {
                cursor.shell.only_when_approved = parse_bool_setting(
                    "hooks.cursor.shell.only_when_approved",
                    value,
                    cursor.shell.only_when_approved,
                )
            }
            "shell__skip" => cursor.shell.skip = list(value),
            "shell__max_capture_bytes" => {
                if let Ok(bytes) = value.parse() {
                    cursor.shell.max_capture_bytes = bytes;
                }
            }
            _ => {}
        }
    }

    /// Every setting as one value, for telling whether something changed any.
    fn settings(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }

    fn apply_structured(&mut self, key: &str, value: &str) {
        let lower = key.to_ascii_lowercase();
        let mut parts = lower.splitn(2, "__");
        let (Some(section), Some(field)) = (parts.next(), parts.next()) else {
            return;
        };
        match section {
            "server" => match field {
                "listen" => self.server.listen = value.to_string(),
                "api_listen" => self.server.api_listen = value.to_string(),
                "mcp_listen" => self.server.mcp_listen = value.to_string(),
                "proxy_listen" => self.server.proxy_listen = value.to_string(),
                "stats_listen" => self.server.stats_listen = value.to_string(),
                // The engine permit every surface shares, proxy included, so
                // it is worth setting per deployment without a file.
                "max_inflight_compressions" => {
                    if let Ok(v) = value.parse() {
                        self.server.max_inflight_compressions = v;
                    }
                }
                "queue_timeout" => {
                    if let Some(d) = parse_duration(value) {
                        self.server.queue_timeout = d;
                    }
                }
                _ => {}
            },
            "auth" => match field {
                // Not "leave the setting standing", which is the rule for the
                // tuning knobs. The setting left standing here is usually
                // `none`: an operator who wrote `api-keys` or `apikeys` got a
                // server that started, validated, and served every caller as
                // the anonymous tenant. An unreadable auth mode stops the
                // server instead (see `validate`).
                "mode" => match value.to_ascii_lowercase().replace('-', "_").as_str() {
                    "api_keys" | "apikeys" => self.auth.mode = AuthMode::ApiKeys,
                    "none" => self.auth.mode = AuthMode::None,
                    _ => self.refused_env.push(format!(
                        "auth.mode cannot be {value:?}: expected none or api_keys"
                    )),
                },
                "secret" => self.auth.secret = value.to_string(),
                _ => {}
            },
            "maintenance" => match field {
                "backup" => {
                    self.maintenance.backup =
                        parse_bool_setting("maintenance.backup", value, self.maintenance.backup)
                }
                "actions" => {
                    self.maintenance.actions =
                        parse_bool_setting("maintenance.actions", value, self.maintenance.actions)
                }
                "erase" => {
                    self.maintenance.erase =
                        parse_bool_setting("maintenance.erase", value, self.maintenance.erase)
                }
                "backup_dir" => self.maintenance.backup_dir = PathBuf::from(value),
                "backup_every" => {
                    if let Some(every) = parse_duration(value) {
                        self.maintenance.backup_every = every;
                    }
                }
                "backup_keep" => {
                    if let Ok(keep) = value.parse() {
                        self.maintenance.backup_keep = keep;
                    }
                }
                "backup_max_age" => {
                    if let Some(age) = parse_duration(value) {
                        self.maintenance.backup_max_age = age;
                    }
                }
                "optimize_every" => {
                    if let Some(every) = parse_duration(value) {
                        self.maintenance.optimize_every = every;
                    }
                }
                "s3__enabled" => {
                    self.maintenance.s3.enabled = parse_bool_setting(
                        "maintenance.s3.enabled",
                        value,
                        self.maintenance.s3.enabled,
                    )
                }
                "s3__path_style" => {
                    self.maintenance.s3.path_style = parse_bool_setting(
                        "maintenance.s3.path_style",
                        value,
                        self.maintenance.s3.path_style,
                    )
                }
                "s3__keep" => {
                    if let Ok(keep) = value.parse() {
                        self.maintenance.s3.keep = keep;
                    }
                }
                "s3__endpoint" => self.maintenance.s3.endpoint = value.to_string(),
                "s3__region" => self.maintenance.s3.region = value.to_string(),
                "s3__bucket" => self.maintenance.s3.bucket = value.to_string(),
                "s3__prefix" => self.maintenance.s3.prefix = value.to_string(),
                "s3__access_key_id" => self.maintenance.s3.access_key_id = value.to_string(),
                "s3__secret_access_key" => {
                    self.maintenance.s3.secret_access_key = value.to_string()
                }
                _ => {}
            },
            "refs" => match field {
                "path" => self.refs.path = PathBuf::from(value),
                // Refused when unreadable, for the same reason as `auth.mode`:
                // the backend left standing is SQLite, so asking for an
                // in-memory store with a misspelt name wrote every fragment
                // to disk.
                "backend" => match value.to_ascii_lowercase().as_str() {
                    "memory" => self.refs.backend = RefsBackend::Memory,
                    "sqlite" => self.refs.backend = RefsBackend::Sqlite,
                    "redis" => self.refs.backend = RefsBackend::Redis,
                    _ => self.refused_env.push(format!(
                        "refs.backend cannot be {value:?}: expected sqlite, memory or redis"
                    )),
                },
                "redis_url" => self.refs.redis_url = value.to_string(),
                "redis_prefix" => self.refs.redis_prefix = value.to_string(),
                "redis_timeout" => match parse_duration(value) {
                    Some(timeout) => self.refs.redis_timeout = timeout,
                    None => self.refused_env.push(format!(
                        "refs.redis_timeout cannot be {value:?}: not a duration"
                    )),
                },
                "redis_pool" => {
                    if let Ok(pool) = value.parse() {
                        self.refs.redis_pool = pool;
                    }
                }
                "browse" => {
                    self.refs.browse = parse_bool_setting("refs.browse", value, self.refs.browse)
                }
                "recent_cache_bytes" => {
                    if let Ok(bytes) = value.parse() {
                        self.refs.recent_cache_bytes = bytes;
                    }
                }
                _ => {}
            },
            "stats" => match field {
                "path" => self.stats.path = PathBuf::from(value),
                "retention_days" => {
                    if let Ok(days) = value.parse() {
                        self.stats.retention_days = days;
                    }
                }
                "context_retention_days" => {
                    if let Ok(days) = value.parse() {
                        self.stats.context_retention_days = days;
                    }
                }
                "enabled" => {
                    self.stats.enabled =
                        parse_bool_setting("stats.enabled", value, self.stats.enabled)
                }
                _ => {}
            },
            "log" => self.log.apply_env(field, value),
            "network" => self.network.apply_env(field, value),
            "engine" => self.apply_engine_field(field, value),
            "proxy" => self.apply_proxy_field(field, value),
            "hooks" => self.apply_hooks_field(field, value),
            _ => {}
        }
    }

    /// The flat `KOMPRESSOR_<FIELD>` names, accepted alongside the sectioned
    /// `KOMPRESSOR__SECTION__KEY` ones.
    fn apply_flat(&mut self, key: &str, value: &str) {
        let field = key.to_ascii_lowercase();
        match field.as_str() {
            // these two belonged to the proxy plugin rather than the engine
            "min_tokens" => {
                if let Ok(v) = value.parse() {
                    self.proxy.min_tokens = v;
                }
            }
            "timeout" => {
                if let Some(d) = parse_duration(value) {
                    self.proxy.compress_timeout = d;
                }
            }
            "enabled" => {
                // the kill switch: off means "forward unchanged"
                if parse_bool(value) == Some(false) {
                    self.proxy.enabled = false;
                }
            }
            "redis_url" => {
                tracing::warn!(
                    "KOMPRESSOR_REDIS_URL is set but this build stores fragments in sqlite; \
                     set refs.path instead"
                );
            }
            "log_compressed" => {
                // deprecated, and superseded by log.payloads
                self.log.payloads = parse_bool_setting("log.payloads", value, self.log.payloads);
                tracing::warn!("KOMPRESSOR_LOG_COMPRESSED is deprecated; use log.payloads");
            }
            "mcp_port" => {
                if value.parse::<u16>().is_ok() {
                    self.server.mcp_listen = format!("0.0.0.0:{value}");
                }
            }
            other => self.apply_engine_field(other, value),
        }
    }

    fn apply_engine_field(&mut self, field: &str, value: &str) {
        let e = &mut self.engine;
        macro_rules! num {
            ($target:expr) => {
                if let Ok(v) = value.parse() {
                    $target = v;
                }
            };
        }
        macro_rules! flag {
            ($target:expr) => {{
                $target = parse_bool_setting(field, value, $target);
            }};
        }
        match field {
            "mode" => {
                if let Ok(v) = value.parse() {
                    e.mode = v;
                }
            }
            "min_compress_chars" => num!(e.min_compress_chars),
            "max_array_items" => num!(e.max_array_items),
            "max_field_chars" => num!(e.max_field_chars),
            "keep_tail_lines" => num!(e.keep_tail_lines),
            "ref_ttl_seconds" => num!(e.ref_ttl_seconds),
            "ref_max_lifetime_multiplier" => num!(e.ref_max_lifetime_multiplier),
            "max_ref_bytes" => num!(e.max_ref_bytes),
            "max_compress_bytes" => num!(e.max_compress_bytes),
            "min_elision_saving_chars" => num!(e.min_elision_saving_chars),
            "search_max_files" => num!(e.search_max_files),
            "diff_max_files" => num!(e.diff_max_files),
            "code_max_body_lines" => num!(e.code_max_body_lines),
            "min_nested_chars" => num!(e.min_nested_chars),
            "max_nested_depth" => num!(e.max_nested_depth),
            "enable_smart_crusher" => flag!(e.enable_smart_crusher),
            "enable_search_compressor" => flag!(e.enable_search_compressor),
            "enable_log_compressor" => flag!(e.enable_log_compressor),
            "enable_diff_compressor" => flag!(e.enable_diff_compressor),
            "enable_tabular_compressor" => flag!(e.enable_tabular_compressor),
            "enable_listing_compressor" => flag!(e.enable_listing_compressor),
            "enable_code_aware" => flag!(e.enable_code_aware),
            "enable_mixed_content" => flag!(e.enable_mixed_content),
            "enable_config_sections" => flag!(e.enable_config_sections),
            "enable_config_compressor" => flag!(e.enable_config_compressor),
            "enable_nested_routing" => flag!(e.enable_nested_routing),
            "enable_redraw_fold" => flag!(e.enable_redraw_fold),
            "enable_build_templates" => flag!(e.enable_build_templates),
            "enable_runtime_frame_collapse" => flag!(e.enable_runtime_frame_collapse),
            "keep_test_totals" => flag!(e.keep_test_totals),
            "enable_json_csv" => flag!(e.enable_json_csv),
            "protect_tool_error_chars" => num!(e.protect_tool_error_chars),
            "enable_gutter_aware_detection" => flag!(e.enable_gutter_aware_detection),
            "enable_lossy_key_factoring" => flag!(e.enable_lossy_key_factoring),
            "enable_stale_read" => flag!(e.enable_stale_read),
            "enable_fold_fallback" => flag!(e.enable_fold_fallback),
            "log_markers_in_place" => flag!(e.log_markers_in_place),
            "enable_line_gutter" => flag!(e.enable_line_gutter),
            // Added late and forgotten here, which is the failure mode this
            // list has: an option that exists in `EngineOptions` and cannot be
            // set from the environment is one no benchmark arm can turn off.
            "enable_cross_turn_dedup" => flag!(e.enable_cross_turn_dedup),
            "enable_html_compressor" => flag!(e.enable_html_compressor),
            "enable_normalised_text_fold" => flag!(e.enable_normalised_text_fold),
            "enable_tabular_ratio" => flag!(e.enable_tabular_ratio),
            "enable_code_budget" => flag!(e.enable_code_budget),
            "max_line_chars" => num!(e.max_line_chars),
            "long_line_tail_chars" => num!(e.long_line_tail_chars),
            "enable_reversible_folds" => flag!(e.enable_reversible_folds),
            "crossturn_renumbered" => flag!(e.crossturn_renumbered),
            "code_keep_docstring_line" => flag!(e.code_keep_docstring_line),
            "enable_preamble_aware_detection" => flag!(e.enable_preamble_aware_detection),
            "strict_lossless" => flag!(e.strict_lossless),
            "protected_roles" => {
                e.protected_roles = value
                    .split(',')
                    .map(|r| r.trim().to_ascii_lowercase())
                    .filter(|r| !r.is_empty())
                    .collect();
            }
            _ => {}
        }
    }

    /// One `KOMPRESSOR__PROXY__PROVIDERS__<name>__<setting>` override.
    fn apply_provider_override(&mut self, provider: &str, value: &str) {
        let rest = &provider["providers__".len()..];
        let Some((name, setting)) = rest.split_once("__") else {
            tracing::warn!(
                key = provider,
                "KOMPRESSOR__PROXY__PROVIDERS__ needs a provider and a setting"
            );
            return;
        };
        if !PROVIDERS.contains(&name) {
            tracing::warn!(
                provider = name,
                known = ?PROVIDERS,
                "KOMPRESSOR__PROXY__PROVIDERS__* names a provider this build does not know; ignored"
            );
            return;
        }
        let overrides = self.proxy.providers.entry(name.to_string()).or_default();
        if let Err(error) = overrides.set_from_env(setting, value) {
            tracing::warn!(
                provider = name,
                setting,
                value,
                %error,
                "KOMPRESSOR__PROXY__PROVIDERS__* could not be applied; it has been ignored"
            );
        }
    }

    fn apply_proxy_field(&mut self, field: &str, value: &str) {
        match field {
            "min_tokens" => {
                if let Ok(v) = value.parse() {
                    self.proxy.min_tokens = v;
                }
            }
            // A typo leaves the guard as it was rather than turning it off.
            "guard_thinking" => {
                self.proxy.guard_thinking =
                    GuardMode::parse(value).unwrap_or(self.proxy.guard_thinking);
            }
            "guard_upstream_body" => {
                self.proxy.guard_upstream_body =
                    GuardMode::parse(value).unwrap_or(self.proxy.guard_upstream_body);
            }
            "retrieve_max_rounds" => {
                if let Ok(v) = value.parse() {
                    self.proxy.retrieve_max_rounds = v;
                }
            }
            "retrieve_execution" => {
                self.proxy.retrieve_execution = if value.eq_ignore_ascii_case("client") {
                    RetrieveExecution::Client
                } else {
                    RetrieveExecution::Server
                };
            }
            "retrieve_tool" => {
                self.proxy.retrieve_tool = match value.to_ascii_lowercase().as_str() {
                    "always" => RetrieveTool::Always,
                    "never" => RetrieveTool::Never,
                    "auto" => RetrieveTool::Auto,
                    _ => self.proxy.retrieve_tool,
                };
            }
            "frozen_prefix" => {
                // Unrecognised values leave the default standing rather than
                // guessing. This is the setting that decides what the provider
                // is billed for, so a typo must not quietly turn it on.
                self.proxy.frozen_prefix = if value.eq_ignore_ascii_case("first_seen") {
                    FrozenPrefix::FirstSeen
                } else if value.eq_ignore_ascii_case("marker") {
                    FrozenPrefix::Marker
                } else {
                    self.proxy.frozen_prefix
                };
            }
            "cache_ttl" => {
                // Unrecognised values leave the setting alone, for the reason
                // `frozen_prefix` does: it changes what the provider bills.
                self.proxy.cache_ttl = match value.to_ascii_lowercase().as_str() {
                    "default" => CacheTtl::Default,
                    "1h" => CacheTtl::OneHour,
                    "adaptive" => CacheTtl::Adaptive,
                    _ => self.proxy.cache_ttl,
                };
            }
            "prompt_cache_retention" => {
                // A typo leaves the setting alone, as `cache_ttl` does.
                self.proxy.prompt_cache_retention = match value.to_ascii_lowercase().as_str() {
                    "default" => PromptCacheRetention::Default,
                    "24h" => PromptCacheRetention::Extended,
                    _ => self.proxy.prompt_cache_retention,
                };
            }
            "prompt_cache_key" => {
                self.proxy.prompt_cache_key = match value.to_ascii_lowercase().as_str() {
                    "client" => PromptCacheKey::Client,
                    "conversation" => PromptCacheKey::Conversation,
                    _ => self.proxy.prompt_cache_key,
                };
            }
            "tools_order" => {
                self.proxy.tools_order = match value.to_ascii_lowercase().as_str() {
                    "client" => ToolsOrder::Client,
                    "pinned" => ToolsOrder::Pinned,
                    _ => self.proxy.tools_order,
                };
            }
            "cold_recompact" => {
                // A typo leaves the setting alone: it changes what is rewritten.
                self.proxy.cold_recompact = match value.to_ascii_lowercase().as_str() {
                    "off" => ColdRecompact::Off,
                    "observed" => ColdRecompact::Observed,
                    "predicted" => ColdRecompact::Predicted,
                    _ => self.proxy.cold_recompact,
                };
            }
            "compress_timeout_cached" => {
                set_duration(&mut self.proxy.compress_timeout_cached, field, value);
            }
            "cold_recompact_margin" => {
                set_duration(&mut self.proxy.cold_recompact_margin, field, value);
            }
            "superseded_reads" => {
                self.proxy.superseded_reads = parse_bool_setting(
                    "proxy.superseded_reads",
                    value,
                    self.proxy.superseded_reads,
                );
            }
            "matured_reads" => {
                self.proxy.matured_reads =
                    parse_bool_setting("proxy.matured_reads", value, self.proxy.matured_reads);
            }
            "matured_quiesce_turns" => {
                if let Ok(turns) = value.parse() {
                    self.proxy.matured_quiesce_turns = turns;
                }
            }
            "matured_max_hold_turns" => {
                if let Ok(turns) = value.parse() {
                    self.proxy.matured_max_hold_turns = turns;
                }
            }
            "matured_min_bytes" => {
                if let Ok(bytes) = value.parse() {
                    self.proxy.matured_min_bytes = bytes;
                }
            }
            "reasoning_elide_models" => {
                self.proxy.reasoning_elide_models = value
                    .split(',')
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            "tools_compact" => {
                self.proxy.tools_compact =
                    parse_bool_setting("proxy.tools_compact", value, self.proxy.tools_compact);
            }
            "tools_defer" => {
                self.proxy.tools_defer =
                    parse_bool_setting("proxy.tools_defer", value, self.proxy.tools_defer);
            }
            "tools_defer_min_tools" => {
                if let Ok(v) = value.parse() {
                    self.proxy.tools_defer_min_tools = v;
                }
            }
            "tools_defer_keep" => {
                self.proxy.tools_defer_keep = value
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            "output_shaping" => {
                self.proxy.output_shaping =
                    parse_bool_setting("proxy.output_shaping", value, self.proxy.output_shaping);
            }
            "output_shaping_holdout_pct" => {
                if let Ok(v) = value.parse() {
                    self.proxy.output_shaping_holdout_pct = v;
                }
            }
            "output_shaping_text" => self.proxy.output_shaping_text = value.to_string(),
            "sticky_beta" => {
                self.proxy.sticky_beta =
                    parse_bool_setting("proxy.sticky_beta", value, self.proxy.sticky_beta);
            }
            "retrieve_replay" => {
                self.proxy.retrieve_replay =
                    parse_bool_setting("proxy.retrieve_replay", value, self.proxy.retrieve_replay);
            }
            "cache_keep_warm" => {
                self.proxy.cache_keep_warm =
                    parse_bool_setting("proxy.cache_keep_warm", value, self.proxy.cache_keep_warm);
            }
            "cache_keep_warm_zero_tokens" => {
                self.proxy.cache_keep_warm_zero_tokens = parse_bool_setting(
                    "proxy.cache_keep_warm_zero_tokens",
                    value,
                    self.proxy.cache_keep_warm_zero_tokens,
                );
            }
            "cache_keep_warm_interval" => {
                set_duration(&mut self.proxy.cache_keep_warm_interval, field, value);
            }
            "cache_keep_warm_max_pings" => {
                if let Ok(v) = value.parse() {
                    self.proxy.cache_keep_warm_max_pings = v;
                }
            }
            "cache_keep_warm_background_pings" => {
                if let Ok(v) = value.parse() {
                    self.proxy.cache_keep_warm_background_pings = v;
                }
            }
            "cache_keep_warm_learned_stop" => {
                self.proxy.cache_keep_warm_learned_stop = parse_bool_setting(
                    "proxy.cache_keep_warm_learned_stop",
                    value,
                    self.proxy.cache_keep_warm_learned_stop,
                );
            }
            "cache_keep_warm_background_prior" => {
                self.proxy.cache_keep_warm_background_prior = parse_bool_setting(
                    "proxy.cache_keep_warm_background_prior",
                    value,
                    self.proxy.cache_keep_warm_background_prior,
                );
            }
            "cache_keep_warm_one_hour" => {
                self.proxy.cache_keep_warm_one_hour = parse_bool_setting(
                    "proxy.cache_keep_warm_one_hour",
                    value,
                    self.proxy.cache_keep_warm_one_hour,
                );
            }
            "cache_keep_warm_one_hour_delay" => {
                set_duration(&mut self.proxy.cache_keep_warm_one_hour_delay, field, value);
            }
            "cache_keep_warm_max_conversations" => {
                if let Ok(v) = value.parse() {
                    self.proxy.cache_keep_warm_max_conversations = v;
                }
            }
            "retrieve_attach_siblings" => {
                self.proxy.retrieve_attach_siblings = parse_bool_setting(
                    "proxy.retrieve_attach_siblings",
                    value,
                    self.proxy.retrieve_attach_siblings,
                );
            }
            // Unrecognised values leave the gate standing: it decides what is
            // elided, so a typo must not quietly change it.
            "elision_gate" => match value.to_ascii_lowercase().replace('-', "_").as_str() {
                "fixed" => self.proxy.elision_gate = ElisionGate::Fixed,
                "net_cost" => self.proxy.elision_gate = ElisionGate::NetCost,
                _ => tracing::warn!(
                    value,
                    "KOMPRESSOR__PROXY__ELISION_GATE is not fixed or net_cost; ignored"
                ),
            },
            "net_cost_gate__expected_reads" => {
                if let Ok(v) = value.parse() {
                    self.proxy.net_cost_gate.expected_reads = v;
                }
            }
            "net_cost_gate__output_cost_tokens" => {
                if let Ok(v) = value.parse() {
                    self.proxy.net_cost_gate.output_cost_tokens = v;
                }
            }
            "net_cost_gate__fetch_probability" => {
                if let Ok(v) = value.parse() {
                    self.proxy.net_cost_gate.fetch_probability = v;
                }
            }
            "enabled" => {
                self.proxy.enabled = parse_bool_setting("proxy.enabled", value, self.proxy.enabled);
            }
            "compress" => {
                self.proxy.compress =
                    parse_bool_setting("proxy.compress", value, self.proxy.compress);
            }
            // Reachable from the environment on purpose: the situation it is
            // for — a client that stopped falling back to HTTPS — is one where
            // every wrapped session is silently uncompressed, and waiting for a
            // config-file edit to reach every deployment is the wrong shape of
            // fix for that.
            "websocket_relay" => {
                self.proxy.websocket_relay =
                    parse_bool_setting("proxy.websocket_relay", value, self.proxy.websocket_relay);
            }
            "state_path" => self.proxy.state_path = value.to_string(),
            "state_save_interval" => {
                set_duration(&mut self.proxy.state_save_interval, field, value);
            }
            // Reachable from the environment because it is the rollback.
            "state_load" => {
                self.proxy.state_load =
                    parse_bool_setting("proxy.state_load", value, self.proxy.state_load);
            }
            provider if provider.starts_with("providers__") => {
                self.apply_provider_override(provider, value);
            }
            // A field on `ProxyConfig` is not reachable from `KOMPRESSOR__*`
            // until it is added above, and the arm that used to be here
            // swallowed the difference. Twice, measurably: a run meant to test
            // `frozen_prefix` came back as a control, and the command meant to
            // set `retrieve_tool` would have left it on `auto`. A setting that
            // is accepted and ignored is worse than one that is rejected.
            other => tracing::warn!(
                key = other,
                value,
                "KOMPRESSOR__PROXY__* names a setting this build does not read; \
                 it has been ignored"
            ),
        }
    }
}

/// A boolean from the environment, saying so when it is not one.
///
/// The silent version of this is a trap this project has already paid for: a
/// setting accepted and quietly ignored cost four Harbor runs that were read as
/// tests of a feature which was never on. An unknown *key* has warned since
/// then; an unparseable *value* for a known key did not, so
/// `KOMPRESSOR__PROXY__WEBSOCKET_RELAY=enabled` left the relay off and said
/// nothing — and the run looked exactly like one where the relay was on and
/// simply never triggered.
///
/// Keeping the previous value is still the right behaviour. Refusing to start
/// over a malformed override would turn a typo into an outage, which is the
/// opposite trade from the one the proxy makes everywhere else. The fix is that
/// it is now audible.
pub(super) fn parse_bool_setting(key: &str, value: &str, current: bool) -> bool {
    match parse_bool(value) {
        Some(parsed) => parsed,
        None => {
            tracing::warn!(
                key,
                value,
                keeping = current,
                "not a boolean; expected one of 1/true/yes/on or 0/false/no/off. \
                 The setting was ignored, not applied"
            );
            current
        }
    }
}

pub(super) fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Set a `proxy.*` duration, or warn and leave it alone when `value` is not one.
fn set_duration(setting: &mut Duration, field: &str, value: &str) {
    match parse_duration(value) {
        Some(parsed) => *setting = parsed,
        None => tracing::warn!(
            field,
            value,
            "not a duration; the proxy setting was ignored"
        ),
    }
}

fn parse_duration(value: &str) -> Option<Duration> {
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    humantime_serde::re::humantime::parse_duration(value).ok()
}

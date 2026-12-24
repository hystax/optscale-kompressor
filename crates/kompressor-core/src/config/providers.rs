//! `[proxy.providers.*]`: what one provider overrides.

use kompressor_engine::EngineOptionsPatch;
use serde::{Deserialize, Serialize};

use super::Config;
use super::env::parse_bool;
use super::policy::{
    CacheTtl, ColdRecompact, FrozenPrefix, PromptCacheKey, PromptCacheRetention, RetrieveTool,
    ToolsOrder,
};

/// The providers [`ProxyConfig::providers`] may name: the API family a request
/// arrives as, not the upstream it is sent to, so a mount renamed or split in
/// two still gets its provider's settings.
///
/// [`ProxyConfig::providers`]: super::ProxyConfig::providers
pub const PROVIDERS: &[&str] = &["anthropic", "openai"];

/// What one provider's traffic does differently from the deployment default.
///
/// Every field is optional and an absent one inherits. It exists because the
/// settings that pay are not the same on every provider: on Claude Code against
/// Claude Opus 5.5, eliding function bodies cost more in retrieval rounds than
/// it saved and the one-hour cache TTL is Anthropic's field alone, while the
/// Codex traffic the defaults were measured on has neither problem. One
/// deployment serving both had to pick one set for both.
///
/// ```toml
/// [proxy.providers.anthropic]
/// cache_ttl = "adaptive"
/// frozen_prefix = "first_seen"
///
/// [proxy.providers.anthropic.engine]
/// enable_code_aware = false
/// ```
///
/// From the environment, `KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__CACHE_TTL`
/// and `KOMPRESSOR__PROXY__PROVIDERS__ANTHROPIC__ENGINE__ENABLE_CODE_AWARE`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderOverrides {
    /// `false` forwards this provider's traffic uncompressed, measured as the
    /// control arm is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compress: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrieve_tool: Option<RetrieveTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen_prefix: Option<FrozenPrefix>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<CacheTtl>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_retention: Option<PromptCacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<PromptCacheKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_order: Option<ToolsOrder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sticky_beta: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrieve_replay: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_compact: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cold_recompact: Option<ColdRecompact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_reads: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matured_reads: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_keep_warm: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_keep_warm_zero_tokens: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_read: Option<bool>,
    /// Engine options, any of `[engine]`'s that a request may override.
    #[serde(skip_serializing_if = "patch_is_empty")]
    pub engine: EngineOptionsPatch,
}

fn patch_is_empty(patch: &EngineOptionsPatch) -> bool {
    toml::Value::try_from(patch)
        .ok()
        .and_then(|value| value.as_table().map(toml::map::Map::is_empty))
        .unwrap_or(true)
}

impl ProviderOverrides {
    /// `base` with these overrides applied.
    pub(super) fn applied_to(&self, base: &Config) -> Config {
        let mut out = base.clone();
        let proxy = &mut out.proxy;
        macro_rules! set {
            ($($field:ident),* $(,)?) => { $(if let Some(v) = self.$field { proxy.$field = v; })* };
        }
        set!(
            compress,
            min_tokens,
            retrieve_tool,
            frozen_prefix,
            cache_ttl,
            prompt_cache_retention,
            prompt_cache_key,
            tools_order,
            sticky_beta,
            retrieve_replay,
            tools_compact,
            cold_recompact,
            superseded_reads,
            matured_reads,
            cache_keep_warm,
            cache_keep_warm_zero_tokens,
            stale_read
        );
        out.engine = out.engine.merged(&self.engine);
        out
    }

    /// Set one field from its environment spelling, `cache_ttl` or
    /// `engine__enable_code_aware`, through the same serde names the file uses.
    ///
    /// A value is tried as an integer, then a boolean, then a string, and the
    /// first one the field accepts is kept, so `KOMPRESSOR__…__MIN_TOKENS=0`
    /// and `…__ENGINE__ENABLE_CODE_AWARE=false` both mean what they say.
    pub(super) fn set_from_env(&mut self, field: &str, value: &str) -> Result<(), String> {
        let path: Vec<&str> = field.split("__").collect();
        let lowered = value.to_ascii_lowercase();
        let mut candidates = Vec::new();
        if let Ok(n) = value.parse::<i64>() {
            candidates.push(toml::Value::Integer(n));
        }
        if let Some(b) = parse_bool(value) {
            candidates.push(toml::Value::Boolean(b));
        }
        candidates.push(toml::Value::String(lowered));
        candidates.push(toml::Value::String(value.to_string()));
        let mut last = String::new();
        for candidate in candidates {
            let mut table = toml::Value::try_from(&*self).map_err(|e| e.to_string())?;
            let mut node = &mut table;
            for key in &path[..path.len() - 1] {
                node = node
                    .as_table_mut()
                    .ok_or("not a table")?
                    .entry(key.to_string())
                    .or_insert_with(|| toml::Value::Table(Default::default()));
            }
            node.as_table_mut()
                .ok_or("not a table")?
                .insert(path[path.len() - 1].to_string(), candidate);
            match table.try_into::<ProviderOverrides>() {
                Ok(parsed) => {
                    *self = parsed;
                    return Ok(());
                }
                Err(error) => last = error.to_string(),
            }
        }
        Err(last)
    }
}

impl Config {
    /// This configuration as one provider's traffic sees it: `self` with
    /// `proxy.providers.<provider>` applied, or `None` when it sets nothing.
    pub fn for_provider(&self, provider: &str) -> Option<Config> {
        self.proxy
            .providers
            .get(provider)
            .map(|overrides| overrides.applied_to(self))
    }
}

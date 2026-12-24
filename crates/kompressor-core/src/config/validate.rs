//! What a configuration must satisfy before anything starts.

use std::time::Duration;

use super::Config;
use super::providers::PROVIDERS;
use super::server::AuthMode;
use crate::error::ConfigError;

impl Config {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(refused) = self.refused_env.first() {
            return Err(ConfigError::Invalid(format!(
                "environment override refused: {refused}"
            )));
        }
        // Zero would mature a read on the turn after it was made, which is
        // the case the setting exists to wait out.
        if self.proxy.matured_quiesce_turns == 0 || self.proxy.matured_max_hold_turns == 0 {
            return Err(ConfigError::Invalid(
                "proxy.matured_quiesce_turns and proxy.matured_max_hold_turns must be at least 1"
                    .into(),
            ));
        }
        if self.refs.purge_interval.is_zero() {
            return Err(ConfigError::Invalid(
                "refs.purge_interval must be greater than zero".into(),
            ));
        }
        if let Some((_, every)) = self.maintenance.schedule()
            && every < Duration::from_secs(60)
        {
            return Err(ConfigError::Invalid(
                "maintenance.backup_every must be at least one minute (or zero for none)".into(),
            ));
        }
        if self.maintenance.s3.enabled
            && let Some(problem) = self.maintenance.s3.problem()
        {
            return Err(ConfigError::Invalid(problem));
        }
        for server in &self.mcp.servers {
            for (key, value) in [
                ("startup_timeout", server.startup_timeout),
                ("list_timeout", server.list_timeout),
            ] {
                if value.is_zero() {
                    return Err(ConfigError::Invalid(format!(
                        "mcp.servers {:?}: {key} must be greater than zero",
                        server.name
                    )));
                }
            }
        }
        self.engine
            .validate()
            .map_err(|e| ConfigError::Invalid(format!("engine: {e}")))?;
        if self.auth.mode == AuthMode::ApiKeys && self.auth.keys.is_empty() {
            return Err(ConfigError::Invalid(
                "auth.mode is api_keys but no keys are configured, so nothing could authenticate"
                    .into(),
            ));
        }
        for key in &self.auth.keys {
            if key.key.is_empty() {
                return Err(ConfigError::Invalid(
                    "an auth key has an empty value".into(),
                ));
            }
        }
        if self.auth.mode == AuthMode::ApiKeys {
            // The empty tenant is the anonymous one: the namespace the proxy
            // files every missing or unknown credential under. A key entry
            // whose `tenant` line was forgotten put a paying tenant's fragments
            // there, where a handle alone retrieves them.
            let mut seen = std::collections::HashSet::new();
            for key in &self.auth.keys {
                if key.tenant.trim().is_empty() {
                    return Err(ConfigError::Invalid(
                        "an auth key has no tenant; the empty tenant is the anonymous one, \
                         shared with every caller that presents no key"
                            .into(),
                    ));
                }
                // Lookup takes the first match, so the second of two entries
                // sharing a key value silently became the first one's tenant.
                if !seen.insert(key.key.as_str()) {
                    return Err(ConfigError::Invalid(format!(
                        "the auth key for tenant {:?} is also another entry's key; \
                         each key must name exactly one tenant",
                        key.tenant
                    )));
                }
            }
        }
        for upstream in &self.proxy.upstreams {
            validate_upstream_url(
                &upstream.base_url,
                &upstream.name,
                self.proxy.allow_insecure_upstream,
            )?;
            if let Some(subscription) = &upstream.subscription {
                validate_upstream_url(
                    &subscription.base_url,
                    &format!("{} subscription", upstream.name),
                    self.proxy.allow_insecure_upstream,
                )?;
            }
            if !matches!(
                upstream.api_family.to_ascii_lowercase().as_str(),
                "auto" | "openai" | "anthropic" | "passthrough"
            ) {
                return Err(ConfigError::Invalid(format!(
                    "upstream {:?} has unknown api_family {:?}",
                    upstream.name, upstream.api_family
                )));
            }
        }
        // Checked whether or not the feature is on, so turning it on for one
        // provider later cannot meet an interval nobody looked at.
        if self.proxy.cache_keep_warm_interval.is_zero()
            || self.proxy.cache_keep_warm_interval >= Duration::from_secs(300)
        {
            return Err(ConfigError::Invalid(
                "proxy.cache_keep_warm_interval must be above zero and below the provider's \
                 five-minute cache TTL, or the entry lapses between pings"
                    .into(),
            ));
        }
        if self.retrieve.max_retrieve_chars == 0 {
            return Err(ConfigError::Invalid(
                "retrieve.max_retrieve_chars must be positive".into(),
            ));
        }
        for (name, overrides) in &self.proxy.providers {
            if !PROVIDERS.contains(&name.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "proxy.providers.{name} names no provider this build knows; use one of {PROVIDERS:?}"
                )));
            }
            overrides
                .applied_to(self)
                .engine
                .validate()
                .map_err(|e| ConfigError::Invalid(format!("proxy.providers.{name}.engine: {e}")))?;
        }
        Ok(())
    }
}

fn validate_upstream_url(value: &str, name: &str, allow_insecure: bool) -> Result<(), ConfigError> {
    let url = url::Url::parse(value).map_err(|error| {
        ConfigError::Invalid(format!(
            "upstream {name:?} has invalid base_url {value:?}: {error}"
        ))
    })?;
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => Ok(()),
        "http" if allow_insecure || loopback => Ok(()),
        "http" => Err(ConfigError::Invalid(format!(
            "upstream {name:?} is plaintext ({value}); set proxy.allow_insecure_upstream if that is deliberate"
        ))),
        _ => Err(ConfigError::Invalid(format!(
            "upstream {name:?} must use http or https: {value}"
        ))),
    }
}

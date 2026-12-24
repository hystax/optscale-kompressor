//! Who may do what here.

use crate::api::authenticate;
use crate::error::ApiError;
use crate::state::ServerState;
use axum::http::HeaderMap;
use kompressor_core::auth::Identity;
use kompressor_core::config::{AuthMode, Config};
use serde::Serialize;

/// Whether something is on, and whether this caller may use it.
#[derive(Debug, Serialize)]
pub(super) struct Grant {
    pub(super) enabled: bool,
    allowed: bool,
    /// Why not, when it may not.
    pub(super) reason: Option<String>,
}

/// Something the page can do that is not every caller's to do.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Wanted {
    /// Take or fetch a backup: `maintenance.backup`.
    Backup,
    /// Check, checkpoint, vacuum or optimize a database:
    /// `maintenance.actions`.
    Action,
    /// Delete every statistic: `maintenance.erase`.
    Erase,
    /// Read where a database's bytes are. No setting: it reads nothing out,
    /// but it reads every page, so not for any tenant to ask.
    Space,
}

impl Wanted {
    pub(super) fn enabled(self, config: &Config) -> bool {
        match self {
            Wanted::Backup => config.maintenance.backup,
            Wanted::Action => config.maintenance.actions,
            Wanted::Erase => config.maintenance.erase,
            Wanted::Space => true,
        }
    }
}

/// Why this caller may not do `wanted`, or `None` when it may.
///
/// `trusted` is whether it presented the shared secret.
pub(super) fn refusal(wanted: Wanted, config: &Config, trusted: bool) -> Option<String> {
    if !wanted.enabled(config) {
        return Some(match wanted {
            Wanted::Backup => "backup over HTTP is off on this deployment; set \
                 maintenance.backup = true (or KOMPRESSOR__MAINTENANCE__BACKUP=true) to turn \
                 it on, or run `kompressor backup` on the host"
                .to_string(),
            Wanted::Action => "maintenance actions over HTTP are off on this deployment; set \
                 maintenance.actions = true (or KOMPRESSOR__MAINTENANCE__ACTIONS=true) to turn \
                 them on; `kompressor db check` and `kompressor db checkpoint` on the host need \
                 no setting"
                .to_string(),
            Wanted::Erase => "erasing the statistics over HTTP is off on this deployment; set \
                 maintenance.erase = true (or KOMPRESSOR__MAINTENANCE__ERASE=true) to turn it on"
                .to_string(),
            Wanted::Space => unreachable!("reading the space breakdown has no setting"),
        });
    }
    if config.auth.mode != AuthMode::None && !trusted {
        return Some(match wanted {
            Wanted::Backup => "a backup holds every tenant's data, so a tenant's key does not \
                 unlock it: present the shared secret (x-kompressor-secret)"
                .to_string(),
            Wanted::Action | Wanted::Space => "this works on every tenant's database, so a \
                 tenant's key does not unlock it: present the shared secret (x-kompressor-secret)"
                .to_string(),
            Wanted::Erase => "this deletes every tenant's statistics, so a tenant's key does \
                 not unlock it: present the shared secret (x-kompressor-secret)"
                .to_string(),
        });
    }
    None
}

pub(super) fn grant(wanted: Wanted, config: &Config, trusted: bool) -> Grant {
    let reason = refusal(wanted, config, trusted);
    Grant {
        enabled: wanted.enabled(config),
        allowed: reason.is_none(),
        reason,
    }
}

/// Authenticate, and refuse a caller who may not do `wanted`: 404 with how
/// to turn it on when it is off, 403 when it is on and not this caller's.
pub(super) fn permit(
    state: &ServerState,
    headers: &HeaderMap,
    wanted: Wanted,
) -> Result<Identity, ApiError> {
    let identity = authenticate(state, headers)?;
    let config = state.core.config();
    match refusal(wanted, config, identity.trusted) {
        None => Ok(identity),
        Some(reason) if !wanted.enabled(config) => Err(ApiError::NotFound(reason)),
        Some(_) => {
            tracing::warn!(tenant = %identity.tenant.as_str(), "a maintenance request was refused");
            Err(ApiError::Forbidden)
        }
    }
}

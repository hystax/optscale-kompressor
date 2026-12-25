//! Deleting data.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use kompressor_stats::MaintenanceEvent;
use kompressor_stats::purge::{PurgeKind, PurgeScope};
use serde::Deserialize;

use super::database::{STATS_DB, alone, busy, named};
use super::permit::{Wanted, permit};
use super::{Slot, bytes, record, work};
use crate::error::ApiError;
use crate::middleware::json_response;
use crate::state::ServerState;

/// What an erase must be asked for with, word for word.
pub(crate) const ERASE_PHRASE: &str = "nuke all stats";

#[derive(Debug, Deserialize)]
pub(super) struct EraseRequest {
    confirm: String,
}

/// `POST /v1/maintenance/statistics/erase`: delete every statistic.
pub(super) async fn erase(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let identity = permit(&state, &headers, Wanted::Erase)?;
    let asked = serde_json::from_slice::<EraseRequest>(&body)
        .ok()
        .is_some_and(|request| request.confirm == ERASE_PHRASE);
    if !asked {
        return Err(ApiError::Invalid(format!(
            "this deletes every statistic for every tenant and cannot be undone; to go ahead, \
             send {{\"confirm\": \"{ERASE_PHRASE}\"}}"
        )));
    }
    let (name, path) = named(state.core.config(), STATS_DB)?;
    let Some(slot) = Slot::take(&state) else {
        return Ok(busy());
    };
    let core = state.core.clone();
    let started = std::time::Instant::now();
    let erased = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        alone(&core, name, move || kompressor_stats::schema::erase(&path))
    })
    .await
    .map_err(|error| ApiError::Internal(format!("erase: {error}")))?
    .and_then(|done| done.map_err(|error| error.to_string()))
    .map_err(|error| {
        record(
            &state,
            MaintenanceEvent {
                ok: false,
                error: Some(error.clone()),
                ..work("erase", name, &identity, started)
            },
        );
        ApiError::Internal(format!("erase: {error}"))
    })?;
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    record(
        &state,
        MaintenanceEvent {
            bytes_before: bytes(erased.bytes_before),
            bytes_after: bytes(erased.bytes_after),
            detail: Some(
                serde_json::json!({"rows": erased.rows, "tables": erased.tables}).to_string(),
            ),
            ..work("erase", name, &identity, started)
        },
    );
    // Loud, and on record in the one place the erase cannot reach.
    tracing::warn!(
        rows = erased.rows,
        tables = erased.tables,
        bytes_before = erased.bytes_before,
        bytes_after = erased.bytes_after,
        took_ms,
        "every statistic was erased on request"
    );
    Ok(json_response(&serde_json::json!({
        "erased": erased,
        "took_ms": took_ms,
    })))
}

/// What a scoped delete must be asked for with, word for word.
pub(crate) const DELETE_PHRASE: &str = "delete statistics";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteRequest {
    #[serde(default)]
    pub(super) kind: PurgeKind,
    scope: PurgeScope,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    confirm: Option<String>,
}

/// `POST /v1/maintenance/statistics/delete`: delete part of the statistics
/// (`"kind": "rows"`) — before a day, for a tenant, a run or an experiment —
/// or empty the copy of the settings those requests carry
/// (`"kind": "context"`). `"dry_run": true` says what it would do.
///
/// Deleting rows is the danger zone's (`maintenance.erase`) and a real one
/// must say `{"confirm": "delete statistics"}`; trimming loses no request
/// and nothing the analysis history reports, and is an action's
/// (`maintenance.actions`).
pub(super) async fn delete(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let request: DeleteRequest = serde_json::from_slice(&body).map_err(|error| {
        ApiError::Invalid(format!(
            "expected {{\"kind\": \"rows\" | \"context\", \"scope\": {{\"before_ms\", \
             \"tenant\", \"run_id\", \"experiment_id\"}}, \"dry_run\": bool}}: {error}"
        ))
    })?;
    let wanted = match request.kind {
        PurgeKind::Rows => Wanted::Erase,
        PurgeKind::Context => Wanted::Action,
    };
    let identity = permit(&state, &headers, wanted)?;
    if request.kind == PurgeKind::Rows
        && !request.dry_run
        && request.confirm.as_deref() != Some(DELETE_PHRASE)
    {
        return Err(ApiError::Invalid(format!(
            "this deletes statistics and cannot be undone; rehearse it with \"dry_run\": true, \
             and to go ahead send \"confirm\": \"{DELETE_PHRASE}\""
        )));
    }
    let (name, path) = named(state.core.config(), STATS_DB)?;
    let Some(slot) = Slot::take(&state) else {
        return Ok(busy());
    };
    let core = state.core.clone();
    let started = std::time::Instant::now();
    let (kind, dry_run) = (request.kind, request.dry_run);
    let scope = request.scope;
    let done = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        alone(&core, name, move || {
            kompressor_stats::purge::purge(&path, scope, kind, dry_run)
        })
    })
    .await
    .map_err(|error| ApiError::Internal(format!("delete: {error}")))?
    .map_err(|error| ApiError::Internal(format!("delete: {error}")))?;
    let action = match kind {
        PurgeKind::Rows => "delete",
        PurgeKind::Context => "trim",
    };
    let purged = match done {
        Ok(purged) => purged,
        Err(kompressor_stats::StatsError::Invalid(reason)) => {
            return Err(ApiError::Invalid(reason));
        }
        Err(error) => {
            if !dry_run {
                record(
                    &state,
                    MaintenanceEvent {
                        ok: false,
                        error: Some(error.to_string()),
                        ..work(action, name, &identity, started)
                    },
                );
            }
            return Err(ApiError::Internal(format!("delete: {error}")));
        }
    };
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !dry_run {
        tracing::warn!(
            kind = action,
            rows = purged.rows,
            tenant = purged.scope.tenant.as_deref(),
            run_id = purged.scope.run_id.as_deref(),
            experiment_id = purged.scope.experiment_id.as_deref(),
            before_ms = purged.scope.before_ms,
            took_ms,
            "statistics deleted on request"
        );
        record(
            &state,
            MaintenanceEvent {
                detail: serde_json::to_string(&purged).ok(),
                ..work(action, name, &identity, started)
            },
        );
    }
    Ok(json_response(&serde_json::json!({
        "purged": purged,
        "took_ms": took_ms,
    })))
}

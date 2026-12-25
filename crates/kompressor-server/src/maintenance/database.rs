//! Checks and upkeep of one database.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kompressor_core::AppCore;
use kompressor_core::config::{Config, RefsBackend};
use kompressor_stats::MaintenanceEvent;
use serde::Serialize;

use super::permit::{Wanted, permit};
use super::status::{directory_of, sizes_on_disk};
use super::{Slot, bytes, now_ms, record, work};
use crate::error::ApiError;
use crate::middleware::json_response;
use crate::state::ServerState;

/// What an integrity check of one database found.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Checked {
    pub(super) at_ms: i64,
    pub(super) took_ms: u64,
    pub(super) ok: bool,
    /// SQLite's own account of what is wrong; empty when nothing is.
    pub(super) problems: Vec<String>,
}

/// The databases this deployment keeps on disk, by the name each has on the
/// page and in an archive, with the schema version this build expects.
pub(super) const STATS_DB: &str = "stats.db";
pub(super) const REFS_DB: &str = "refs.db";

/// Where the database called `name` is, or why it has no file.
pub(super) fn located(
    config: &Config,
    name: &str,
) -> Option<Result<(&'static str, PathBuf), &'static str>> {
    match name {
        STATS_DB if config.stats.enabled => Some(Ok((STATS_DB, config.stats.path.clone()))),
        STATS_DB => Some(Err("statistics are off")),
        REFS_DB if config.refs.backend == RefsBackend::Sqlite => {
            Some(Ok((REFS_DB, config.refs.path.clone())))
        }
        REFS_DB => Some(Err("the ref store is in memory")),
        _ => None,
    }
}

pub(super) fn expected_schema(name: &str) -> u32 {
    if name == STATS_DB {
        kompressor_stats::schema::latest_version()
    } else {
        kompressor_store::sqlite::latest_version()
    }
}

/// The on-disk database a request names, or the 404 that says why there is
/// none.
pub(super) fn named(config: &Config, name: &str) -> Result<(&'static str, PathBuf), ApiError> {
    match located(config, name) {
        Some(Ok((name, path))) if path.is_file() => Ok((name, path)),
        Some(Ok((_, path))) => Err(ApiError::NotFound(format!(
            "{} does not exist yet",
            path.display()
        ))),
        Some(Err(reason)) => Err(ApiError::NotFound(format!("{name}: {reason}"))),
        None => Err(ApiError::NotFound(format!(
            "no database called {name:?}; there are {STATS_DB} and {REFS_DB}"
        ))),
    }
}

/// `POST /v1/maintenance/databases/{name}/check`: a full integrity check.
pub(super) async fn check(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    let identity = permit(&state, &headers, Wanted::Action)?;
    let (name, path) = named(state.core.config(), &name)?;
    let started = std::time::Instant::now();
    let problems =
        tokio::task::spawn_blocking(move || kompressor_store::sqlite::integrity_check(&path))
            .await
            .map_err(|error| ApiError::Internal(format!("integrity check: {error}")))?;
    // A file SQLite cannot read at all is the worst answer a check can give,
    // and it is an answer: reported as a failed check, not as a server error.
    let problems = problems.unwrap_or_else(|error| vec![error.to_string()]);
    let checked = Checked {
        at_ms: now_ms(),
        took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        ok: problems.is_empty(),
        problems,
    };
    if checked.ok {
        tracing::info!(
            database = name,
            took_ms = checked.took_ms,
            "integrity check passed"
        );
    } else {
        tracing::error!(
            database = name,
            problems = checked.problems.len(),
            first = checked.problems.first().map(String::as_str),
            "integrity check FAILED"
        );
    }
    record(
        &state,
        MaintenanceEvent {
            ok: checked.ok,
            detail: Some(serde_json::json!({"problems": checked.problems}).to_string()),
            error: checked.problems.first().cloned(),
            ..work("check", name, &identity, started)
        },
    );
    state
        .integrity
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(name, checked.clone());
    Ok(json_response(
        &serde_json::json!({"database": name, "checked": checked}),
    ))
}

/// `POST /v1/maintenance/databases/{name}/checkpoint`: fold the write-ahead
/// log into the file.
pub(super) async fn checkpoint(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    let identity = permit(&state, &headers, Wanted::Action)?;
    let (name, path) = named(state.core.config(), &name)?;
    let before = sizes_on_disk(&path).map_or(0, |(_, wal)| wal);
    let for_task = path.clone();
    let started = std::time::Instant::now();
    let done = tokio::task::spawn_blocking(move || kompressor_store::sqlite::checkpoint(&for_task))
        .await
        .map_err(|error| ApiError::Internal(format!("checkpoint: {error}")))?
        .map_err(|error| {
            record(
                &state,
                MaintenanceEvent {
                    ok: false,
                    error: Some(error.to_string()),
                    ..work("checkpoint", name, &identity, started)
                },
            );
            ApiError::Internal(format!("checkpoint of {name}: {error}"))
        })?;
    let after = sizes_on_disk(&path).map_or(0, |(_, wal)| wal);
    record(
        &state,
        MaintenanceEvent {
            ok: done.complete,
            bytes_before: bytes(before),
            bytes_after: bytes(after),
            detail: Some(serde_json::json!({"complete": done.complete}).to_string()),
            ..work("checkpoint", name, &identity, started)
        },
    );
    tracing::info!(
        database = name,
        complete = done.complete,
        wal_before = before,
        wal_after = after,
        "checkpoint"
    );
    Ok(json_response(&serde_json::json!({
        "database": name,
        "complete": done.complete,
        "log_frames": done.log_frames,
        "moved_frames": done.moved_frames,
        "wal_bytes_before": before,
        "wal_bytes_after": after,
    })))
}

/// The 409 a heavy job gets while another is running.
pub(super) fn busy() -> Response {
    (
        StatusCode::CONFLICT,
        json_response(&serde_json::json!({"error": {
            "code": "maintenance_running",
            "message": "a backup, vacuum, delete, erase or verification is already running; \
                        wait for it to finish",
        }})),
    )
        .into_response()
}

/// Run `job` on the database called `name` as its only writer: for the
/// statistics, while the writer thread stands aside.
pub(super) fn alone<T, F>(core: &AppCore, name: &str, job: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if name == STATS_DB {
        core.stats()
            .exclusive(job)
            .map_err(|error| error.to_string())
    } else {
        Ok(job())
    }
}

/// How much free space a vacuum is given before it is started: the rebuilt
/// copy, and the same again while it waits in the write-ahead log.
fn vacuum_needs(database_bytes: u64) -> u64 {
    database_bytes.saturating_mul(2)
}

/// `POST /v1/maintenance/databases/{name}/vacuum`: rebuild the file without
/// its free pages.
pub(super) async fn vacuum(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    let identity = permit(&state, &headers, Wanted::Action)?;
    let (name, path) = named(state.core.config(), &name)?;
    let Some(slot) = Slot::take(&state) else {
        return Ok(busy());
    };
    let size = sizes_on_disk(&path).map_or(0, |(main, _)| main);
    let needs = vacuum_needs(size);
    // Where the platform will not say how much is free, the vacuum is tried:
    // SQLite fails it cleanly, and leaves the file as it was, if it runs out.
    if let Ok(free) = fs4::available_space(directory_of(&path))
        && free < needs
    {
        return Ok((
            StatusCode::INSUFFICIENT_STORAGE,
            json_response(&serde_json::json!({"error": {
                "code": "disk_full",
                "message": format!(
                    "a vacuum of {name} needs about {needs} bytes free beside it and there are {free}"
                ),
            }})),
        )
            .into_response());
    }
    let core = state.core.clone();
    let started = std::time::Instant::now();
    let done = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        alone(&core, name, move || {
            // The ref store is converted to incremental auto-vacuum on the
            // way, so its sweep hands pages back by itself from then on.
            if name == REFS_DB {
                kompressor_store::sqlite::vacuum_incremental(&path)
            } else {
                kompressor_store::sqlite::vacuum(&path)
            }
        })
    })
    .await
    .map_err(|error| ApiError::Internal(format!("vacuum: {error}")))?
    .and_then(|done| done.map_err(|error| error.to_string()))
    .map_err(|error| {
        record(
            &state,
            MaintenanceEvent {
                ok: false,
                bytes_before: bytes(size),
                error: Some(error.clone()),
                ..work("vacuum", name, &identity, started)
            },
        );
        ApiError::Internal(format!("vacuum of {name}: {error}"))
    })?;
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    record(
        &state,
        MaintenanceEvent {
            bytes_before: bytes(done.bytes_before),
            bytes_after: bytes(done.bytes_after),
            detail: Some(serde_json::json!({"folded": done.folded}).to_string()),
            ..work("vacuum", name, &identity, started)
        },
    );
    tracing::info!(
        database = name,
        bytes_before = done.bytes_before,
        bytes_after = done.bytes_after,
        folded = done.folded,
        took_ms,
        "vacuum"
    );
    Ok(json_response(&serde_json::json!({
        "database": name,
        "bytes_before": done.bytes_before,
        "bytes_after": done.bytes_after,
        "folded": done.folded,
        "took_ms": took_ms,
    })))
}

/// `POST /v1/maintenance/databases/{name}/optimize`: gather the statistics
/// the query planner chooses indexes by.
pub(super) async fn optimize(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    let identity = permit(&state, &headers, Wanted::Action)?;
    let (name, path) = named(state.core.config(), &name)?;
    let core = state.core.clone();
    let started = std::time::Instant::now();
    let described = tokio::task::spawn_blocking(move || {
        alone(&core, name, move || {
            kompressor_store::sqlite::optimize(&path)
        })
    })
    .await
    .map_err(|error| ApiError::Internal(format!("optimize: {error}")))?
    .and_then(|done| done.map_err(|error| error.to_string()))
    .map_err(|error| {
        record(
            &state,
            MaintenanceEvent {
                ok: false,
                error: Some(error.clone()),
                ..work("optimize", name, &identity, started)
            },
        );
        ApiError::Internal(format!("optimize of {name}: {error}"))
    })?;
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    record(
        &state,
        MaintenanceEvent {
            detail: Some(serde_json::json!({"described": described}).to_string()),
            ..work("optimize", name, &identity, started)
        },
    );
    tracing::info!(database = name, described, took_ms, "optimize");
    Ok(json_response(&serde_json::json!({
        "database": name,
        "described": described,
        "took_ms": took_ms,
    })))
}

/// `GET /v1/maintenance/databases/{name}/space`: where the bytes are.
pub(super) async fn space(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    permit(&state, &headers, Wanted::Space)?;
    let (name, path) = named(state.core.config(), &name)?;
    let started = std::time::Instant::now();
    let found = tokio::task::spawn_blocking(move || kompressor_store::sqlite::space(&path))
        .await
        .map_err(|error| ApiError::Internal(format!("space: {error}")))?
        .map_err(|error| ApiError::Internal(format!("space of {name}: {error}")))?;
    let objects: Vec<serde_json::Value> = found
        .iter()
        .map(|object| {
            serde_json::json!({
                "name": object.name,
                "kind": object.kind,
                "table": object.table,
                "bytes": object.bytes,
                "unused_bytes": object.unused_bytes,
                "rows": object.rows,
            })
        })
        .collect();
    Ok(json_response(&serde_json::json!({
        "database": name,
        "bytes": found.iter().map(|object| object.bytes).sum::<u64>(),
        "took_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "objects": objects,
    })))
}

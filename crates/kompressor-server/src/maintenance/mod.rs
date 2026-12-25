//! Maintenance: what an operator does to the deployment rather than reads
//! from it. For now, one thing — a backup.
//!
//! `GET /v1/maintenance` says which databases there are and whether this
//! caller may back them up; opened in a browser it is the Maintenance page,
//! which is also at `/maintenance` on the statistics listener.
//! `POST /v1/maintenance/backup` answers with the archive
//! ([`kompressor_core::backup`]): a gzipped tar of a consistent snapshot of
//! every database, as an attachment.
//!
//! `GET /v1/maintenance/backups/{name}` sends one of the archives the
//! schedule wrote (`maintenance.backup_dir`), under the same rule as taking
//! one.
//!
//! # An off-site copy
//!
//! With `maintenance.s3.enabled` the schedule also copies each archive to an
//! S3-compatible bucket ([`kompressor_core::s3`]), and three routes work on
//! it, all under the grant a backup needs — the archive leaves the host:
//! `GET /v1/maintenance/s3` lists what the bucket holds, `POST …/s3/test`
//! checks it can be written to, and `POST …/s3/upload` copies one archive —
//! `{"name": "<a scheduled archive>"}` — or, with no name, takes a fresh
//! backup and uploads that. The credentials are in the configuration and
//! never in a response.
//!
//! The status also describes each database as SQLite sees it — size, the
//! write-ahead log, the schema it holds against the one this build expects,
//! the space a vacuum would reclaim, the span of what it records — and two
//! actions work on one: `POST /v1/maintenance/databases/{name}/check` runs a
//! full integrity check, and `…/checkpoint` folds the write-ahead log into
//! the file. Describing needs no setting; the actions need
//! `maintenance.actions` and the caller a backup needs. So do the two that
//! write: `…/vacuum` rebuilds the file without its free pages, after checking
//! the disk has room for the rebuild, and `…/optimize` gathers the statistics
//! the query planner chooses indexes by. `GET …/space` says where a
//! database's bytes are, table by table; it reads every page, so the page
//! asks for it only when someone opens it.
//!
//! The status also says what keeps the databases from growing without bound
//! — the retention pass over the statistics and the sweep of expired
//! fragments: when each last ran in this process and what it removed — and
//! how much room the disks under the databases and the backups have left.
//!
//! # The danger zone
//!
//! `POST /v1/maintenance/statistics/erase` deletes every statistic, for
//! every tenant, daily rollups included, and keeps only the record of
//! backups. It needs `maintenance.erase`, the caller a backup needs, and a
//! body that spells the request out — `{"confirm": "nuke all stats"}` — so
//! that no stray or replayed POST is one. The page asks twice before it
//! sends that.
//!
//! A backup, a vacuum and an erase each read or rewrite a whole database:
//! one of them runs at a time, and a second is refused with 409. The two
//! that rewrite `stats.db` run while the statistics writer stands aside
//! (`StatsSink::exclusive`), so what arrives meanwhile waits in its queue
//! rather than failing against a locked file.
//!
//! # Who may take one
//!
//! The archive is every tenant's statistics and every stored fragment, so it
//! is not scoped to a tenant and a tenant's key does not unlock it:
//!
//! - `maintenance.backup` must be on. It is off by default.
//! - Under `auth.mode = "none"` there is one tenant and anyone who reaches
//!   the listener is it. Otherwise the caller must present the shared secret
//!   (`x-kompressor-secret`), the credential that may already act for any
//!   tenant.
//!
//! # How it is served
//!
//! The archive is written to a file beside the databases and streamed from
//! there, so a backup of a database far larger than memory holds a few
//! hundred kilobytes of it at a time; the file is removed when the last byte
//! has gone or the client has. One backup runs at a time: a second request
//! while one is being written is refused with 409 rather than queued behind
//! a job that reads every page of every database.

mod backup;
mod database;
mod erase;
mod permit;
mod s3;
mod status;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use kompressor_core::auth::Identity;
use kompressor_core::config::Config;
use kompressor_stats::MaintenanceEvent;
use serde::Deserialize;

use self::backup::{effective_config, stored_backup, take_backup, verify};
use self::database::{check, checkpoint, optimize, space, vacuum};
use self::erase::{delete, erase};
use self::s3::{s3_list, s3_test, s3_upload};
use self::status::status;
use crate::error::ApiError;
use crate::state::ServerState;

pub(crate) use database::Checked;

/// The media type of the archive.
pub const CONTENT_TYPE: &str = "application/gzip";

/// The one heavy job this server may be running — a backup, a vacuum, an
/// erase — released however it ends.
struct Slot(Arc<ServerState>);

impl Slot {
    fn take(state: &Arc<ServerState>) -> Option<Slot> {
        state
            .backup_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Slot(state.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.backup_running.store(false, Ordering::Release);
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct MaintenanceQuery {
    format: Option<String>,
}

/// The maintenance routes, mounted under each version prefix by the API
/// router and by the statistics listener.
pub(crate) fn maintenance_routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/maintenance", get(status))
        .route("/maintenance/backup", post(take_backup))
        .route("/maintenance/backups/{name}", get(stored_backup))
        .route("/maintenance/backups/{name}/verify", post(verify))
        .route("/maintenance/s3", get(s3_list))
        .route("/maintenance/s3/test", post(s3_test))
        .route("/maintenance/s3/upload", post(s3_upload))
        .route("/maintenance/config", get(effective_config))
        .route("/maintenance/databases/{name}/check", post(check))
        .route("/maintenance/databases/{name}/checkpoint", post(checkpoint))
        .route("/maintenance/databases/{name}/vacuum", post(vacuum))
        .route("/maintenance/databases/{name}/optimize", post(optimize))
        .route("/maintenance/databases/{name}/space", get(space))
        .route("/maintenance/statistics/erase", post(erase))
        .route("/maintenance/statistics/delete", post(delete))
        .route_layer(axum::middleware::from_fn(
            crate::middleware::finish_regardless,
        ))
        .route_layer(axum::middleware::from_fn(crate::middleware::same_site_only))
}

/// The page at `/maintenance` on the statistics listener.
pub(crate) async fn page_on_stats_listener() -> Response {
    page(true)
}

fn page(listener: bool) -> Response {
    // As on the other pages: the settings reach the script as one JSON
    // object, so nothing from the request is spliced in as markup.
    let settings = serde_json::json!({ "listener": listener })
        .to_string()
        .replace('<', "\\u003c");
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        PAGE.replace("/*SETTINGS*/{}", &settings),
    )
        .into_response()
}

const PAGE: &str = include_str!("../maintenance.html");

fn wants_html(query: &MaintenanceQuery, headers: &HeaderMap) -> Result<bool, ApiError> {
    match query.format.as_deref() {
        Some("json") => Ok(false),
        Some("html") => Ok(true),
        Some(other) => Err(ApiError::Invalid(format!(
            "format must be json or html, not {other}"
        ))),
        None => Ok(crate::live::prefers_html(headers)),
    }
}

/// The statistics writer's view of the configuration: the windows it prunes
/// and trims by.
fn stats_config(config: &Config) -> kompressor_stats::StatsConfig {
    kompressor_stats::StatsConfig {
        retention_days: config.stats.retention_days,
        context_retention_days: config.stats.context_retention_days,
        ..kompressor_stats::StatsConfig::at(&config.stats.path)
    }
}

/// A piece of maintenance work done for `identity`, to be filled in and
/// [`record`]ed.
fn work(
    action: &str,
    target: &str,
    identity: &Identity,
    started: std::time::Instant,
) -> MaintenanceEvent {
    MaintenanceEvent {
        time_ms: now_ms(),
        action: action.to_string(),
        target: target.to_string(),
        origin: "http".to_string(),
        // No one in particular under `auth.mode = "none"`: the one tenant
        // there has no name.
        actor: Some(identity.tenant.as_str().to_string()).filter(|tenant| !tenant.is_empty()),
        took_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        ok: true,
        bytes_before: None,
        bytes_after: None,
        detail: None,
        error: None,
    }
}

/// Put `work` on record. With statistics off there is no record to keep.
fn record(state: &ServerState, work: MaintenanceEvent) {
    state
        .core
        .stats()
        .send(kompressor_stats::Event::Maintenance(work));
}

fn bytes(n: u64) -> Option<i64> {
    Some(i64::try_from(n).unwrap_or(i64::MAX))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;

//! Taking, storing and verifying backups.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use kompressor_core::backup;
use kompressor_core::config::{Config, RefsBackend};
use kompressor_stats::MaintenanceEvent;

use super::database::busy;
use super::permit::{Wanted, permit};
use super::{CONTENT_TYPE, Slot, bytes, now_ms, record, work};
use crate::error::ApiError;
use crate::middleware::json_response;
use crate::state::ServerState;

/// How much of the archive is read from disk at a time while it is sent.
const CHUNK: usize = 256 * 1024;

/// The archive in the backup directory called `name`, when it is one the
/// schedule wrote: no separator, no `..`, nothing else that happens to be in
/// the directory.
pub(super) fn stored_archive(config: &Config, name: &str) -> Result<PathBuf, ApiError> {
    if config.maintenance.backup_dir.as_os_str().is_empty() || backup::archive_time(name).is_none()
    {
        return Err(ApiError::NotFound(format!("no backup called {name:?}")));
    }
    let path = config.maintenance.backup_dir.join(name);
    if !path.is_file() {
        return Err(ApiError::NotFound(format!("no backup called {name:?}")));
    }
    Ok(path)
}

/// `POST /v1/maintenance/backups/{name}/verify`: check a scheduled archive
/// as a restore would — its checksum, its manifest, a full integrity check
/// of every database in it — without stopping or touching anything.
pub(super) async fn verify(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    let identity = permit(&state, &headers, Wanted::Action)?;
    let path = stored_archive(state.core.config(), &name)?;
    let Some(slot) = Slot::take(&state) else {
        return Ok(busy());
    };
    let started = std::time::Instant::now();
    let found = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        backup::verify_archive(&path)
    })
    .await
    .map_err(|error| ApiError::Internal(format!("verify: {error}")))?;
    let verified = match found {
        Ok(verified) => verified,
        Err(error) => {
            record(
                &state,
                MaintenanceEvent {
                    ok: false,
                    error: Some(error.to_string()),
                    ..work("verify", &name, &identity, started)
                },
            );
            return Err(ApiError::Internal(format!("verify of {name}: {error}")));
        }
    };
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if verified.ok {
        tracing::info!(archive = %name, took_ms, "archive verified");
    } else {
        tracing::error!(archive = %name, problems = ?verified.problems, "archive FAILED verification");
    }
    record(
        &state,
        MaintenanceEvent {
            ok: verified.ok,
            bytes_before: bytes(verified.bytes),
            detail: Some(
                serde_json::json!({
                    "checksum": verified.checksum,
                    "sha256": verified.sha256,
                    "databases": verified.databases.len(),
                    "problems": verified.problems,
                })
                .to_string(),
            ),
            error: verified.problems.first().cloned(),
            ..work("verify", &name, &identity, started)
        },
    );
    Ok(json_response(&serde_json::json!({
        "archive": name,
        "verified": verified,
        "took_ms": took_ms,
    })))
}

/// `GET /v1/maintenance/config`: the effective configuration with every
/// secret replaced, for the page's build panel. It names upstreams, paths
/// and tenants, so it is for the callers that may act for every tenant.
pub(super) async fn effective_config(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    permit(&state, &headers, Wanted::Space)?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        state.core.config().redacted_toml(),
    )
        .into_response())
}

/// `GET /v1/maintenance/backups/{name}`: one of the scheduled archives.
pub(super) async fn stored_backup(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    permit(&state, &headers, Wanted::Backup)?;
    let missing = || ApiError::NotFound(format!("no backup called {name:?}"));
    let path = stored_archive(state.core.config(), &name)?;
    let opened = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path)?;
        let meta = file.metadata()?;
        Ok::<_, std::io::Error>((file, meta.is_file(), meta.len()))
    })
    .await
    .map_err(|error| ApiError::Internal(format!("backup download: {error}")))?;
    match opened {
        Ok((file, true, bytes)) => Ok(attachment(name, None, file, bytes)),
        _ => Err(missing()),
    }
}

/// Where the archive waits between being written and being sent: beside the
/// first database there is, on its filesystem and inside the one directory
/// the service is sure to be able to write to.
pub(super) fn spool_dir(config: &Config) -> PathBuf {
    let beside = |path: &Path| {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
    };
    let stats = config
        .stats
        .enabled
        .then(|| beside(&config.stats.path))
        .flatten();
    let refs = (config.refs.backend == RefsBackend::Sqlite)
        .then(|| beside(&config.refs.path))
        .flatten();
    stats.or(refs).unwrap_or_else(std::env::temp_dir)
}

/// Removes the spooled archive when it has been sent, or will not be.
pub(super) struct Spooled(pub(super) PathBuf);

impl Drop for Spooled {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(super) async fn take_backup(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    permit(&state, &headers, Wanted::Backup)?;
    let Some(slot) = Slot::take(&state) else {
        return Ok(busy());
    };

    let core = state.core.clone();
    let written = tokio::task::spawn_blocking(move || {
        // Held to here, and no further: sending the file needs no database.
        let _slot = slot;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let config = core.config();
        let dir = spool_dir(config);
        backup::remove_stale_scratch(&dir);
        // What is still queued belongs in the snapshot. Best effort: a sink
        // that cannot flush leaves the last moments out, not the backup.
        let _ = core.stats().flush();
        let spooled = Spooled(dir.join(format!(
            ".kompressor-backup-{}-http{}.tar.gz",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        let manifest = backup::write_archive(config, &spooled.0)?;
        let file = std::fs::File::open(&spooled.0)?;
        let bytes = file.metadata()?.len();
        Ok::<_, kompressor_core::CoreError>((manifest, spooled, file, bytes))
    })
    .await
    .map_err(|error| ApiError::Internal(format!("backup task: {error}")))?;
    // On record either way: "when was the last backup" is answered from
    // these, and a failure is the more useful half of that answer.
    let record = |bytes: u64, databases: usize, error: Option<String>| {
        state.core.stats().send(kompressor_stats::Event::Backup(
            kompressor_stats::events::BackupEvent {
                time_ms: now_ms(),
                origin: "http".to_string(),
                destination: "download".to_string(),
                bytes: i64::try_from(bytes).unwrap_or(i64::MAX),
                databases: databases as i64,
                ok: error.is_none(),
                error,
            },
        ));
    };
    let (manifest, spooled, file, bytes) = match written {
        Ok(written) => written,
        Err(kompressor_core::CoreError::BadRequest(reason)) => {
            return Err(ApiError::NotFound(reason));
        }
        Err(error) => {
            record(0, 0, Some(error.to_string()));
            return Err(ApiError::Internal(format!("backup: {error}")));
        }
    };
    record(bytes, manifest.databases.len(), None);
    tracing::info!(
        bytes,
        databases = manifest.databases.len(),
        "backup written; sending it"
    );
    let name = backup::archive_name(if manifest.created_at_ms > 0 {
        manifest.created_at_ms
    } else {
        now_ms()
    });
    Ok(attachment(name, Some(spooled), file, bytes))
}

/// An archive as a streamed attachment called `name`. `spooled` is the file
/// to remove once it has been sent, for one written only to be sent.
fn attachment(name: String, spooled: Option<Spooled>, file: std::fs::File, bytes: u64) -> Response {
    // Read on a thread of its own and handed over a short queue: the file is
    // read no faster than the client takes it, and never whole.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    std::thread::spawn(move || {
        // Dropped with the thread, whichever way it ends: sent in full, or
        // the client gone and the queue closed.
        let _spooled = spooled;
        let mut file = file;
        loop {
            let mut chunk = vec![0; CHUNK];
            let read = match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => {
                    let _ = tx.blocking_send(Err(error));
                    break;
                }
            };
            chunk.truncate(read);
            if tx.blocking_send(Ok(Bytes::from(chunk))).is_err() {
                break;
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });

    let mut response = Body::from_stream(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(bytes));
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

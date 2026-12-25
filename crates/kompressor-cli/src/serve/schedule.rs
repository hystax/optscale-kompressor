//! What runs on a clock while the service is up.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use kompressor_core::AppCore;

/// Sweep off the request path and stop before the statistics queue is drained.
pub(super) fn maintenance(
    core: Arc<AppCore>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(core.config().refs.purge_interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = ticks.tick() => {
                    let core = core.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
                        let started = std::time::Instant::now();
                        let purged = core.refs().purge_expired(now.as_secs());
                        if let Err(error) = &purged {
                            tracing::warn!(%error, "fragment retention failed");
                        }
                        // What the sweep freed goes back to the disk a bounded
                        // step at a time, on a store that can do that.
                        let reclaimed = purged.as_ref().ok().map(|_| core.refs().reclaim());
                        if let Some(Err(error)) = &reclaimed {
                            tracing::warn!(%error, "fragment store did not give pages back");
                        }
                        core.note_refs_sweep(kompressor_core::RefsSweep {
                            at_ms: now.as_millis() as i64,
                            took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                            removed: purged.as_ref().ok().copied(),
                            reclaimed_bytes: reclaimed.and_then(Result::ok),
                            error: purged.err().map(|error| error.to_string()),
                        });
                        match core.refs().stats() {
                            Ok(stats) => core.stats().send(kompressor_stats::events::Event::StoreSample {
                                time_ms: now.as_millis() as i64,
                                live_refs: stats.live_refs.min(i64::MAX as u64) as i64,
                                live_bytes: stats.live_bytes.min(i64::MAX as u64) as i64,
                            }),
                            Err(error) => tracing::warn!(%error, "could not sample fragment store"),
                        }
                    }).await;
                    if let Err(error) = result { tracing::warn!(%error, "fragment maintenance stopped"); }
                }
            }
        }
    })
}

/// How long after a scheduled backup fails before it is tried again. A full
/// disk does not clear in a minute, and a warning a minute buries the log.
const BACKUP_RETRY: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Take the scheduled backups (`maintenance.backup_dir`, `backup_every`).
///
/// `None` when there is no schedule. Only `serve` runs this: an `mcp serve`
/// started per agent session opens the same databases, and a dozen of them
/// would each take the same backup.
///
/// Whether one is due is read from the directory each time — the newest
/// archive's age — so a restart neither skips a backup nor takes an extra
/// one, and a service that was down over the hour takes it on coming back.
pub(super) fn scheduled_backups(
    core: Arc<AppCore>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let (dir, every) = core.config().maintenance.schedule()?;
    tracing::info!(
        dir = %dir.display(),
        every = ?every,
        keep = core.config().maintenance.backup_keep,
        "backups are scheduled"
    );
    let tick = (every / 4).clamp(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(60),
    );
    let retry = BACKUP_RETRY.min(every);
    Some(tokio::spawn(async move {
        let mut ticks = tokio::time::interval(tick);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut failed_at: Option<std::time::Instant> = None;
        // The off-site copy: the newest archive known to be in the bucket,
        // and when an upload last failed.
        let mut synced: Option<String> = None;
        let mut upload_failed_at: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = ticks.tick() => {
                    if failed_at.is_some_and(|at| at.elapsed() < retry) {
                        // A backup that failed is not tried again yet; an
                        // archive that is already written can still go up.
                        upload_if_needed(&core, &mut synced, &mut upload_failed_at, retry).await;
                        continue;
                    }
                    let for_task = core.clone();
                    let taken = tokio::task::spawn_blocking(move || {
                        let core = for_task;
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|since| since.as_millis() as i64)
                            .unwrap_or(0);
                        let config = core.config();
                        let (dir, every) = config.maintenance.schedule()?;
                        if kompressor_core::backup::next_due_ms(dir, every, now_ms) > now_ms {
                            return None;
                        }
                        // What is still queued belongs in the snapshot.
                        let _ = core.stats().flush();
                        Some(kompressor_core::backup::run_scheduled(config, now_ms))
                    })
                    .await;
                    // On record either way, for "when was the last backup".
                    let record = |destination: String, bytes: u64, databases: usize, error: Option<String>| {
                        core.stats().send(kompressor_stats::Event::Backup(
                            kompressor_stats::events::BackupEvent {
                                time_ms: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|since| since.as_millis() as i64)
                                    .unwrap_or(0),
                                origin: "schedule".to_string(),
                                destination,
                                bytes: i64::try_from(bytes).unwrap_or(i64::MAX),
                                databases: databases as i64,
                                ok: error.is_none(),
                                error,
                            },
                        ));
                    };
                    let directory = || {
                        core.config().maintenance.backup_dir.display().to_string()
                    };
                    match taken {
                        Ok(None) | Ok(Some(Ok(None))) => {}
                        Ok(Some(Ok(Some(done)))) => {
                            failed_at = None;
                            record(
                                done.archive.display().to_string(),
                                done.bytes,
                                done.manifest.databases.len(),
                                None,
                            );
                            tracing::info!(
                                archive = %done.archive.display(),
                                bytes = done.bytes,
                                databases = done.manifest.databases.len(),
                                removed = done.removed.len(),
                                "scheduled backup written"
                            );
                        }
                        Ok(Some(Err(error))) => {
                            failed_at = Some(std::time::Instant::now());
                            record(directory(), 0, 0, Some(error.to_string()));
                            tracing::warn!(%error, retry_in = ?retry, "scheduled backup failed");
                        }
                        Err(error) => {
                            failed_at = Some(std::time::Instant::now());
                            tracing::warn!(%error, "scheduled backup task stopped");
                        }
                    }
                    upload_if_needed(&core, &mut synced, &mut upload_failed_at, retry).await;
                }
            }
        }
    }))
}

/// Copy the newest scheduled archive to the bucket (`maintenance.s3`), when
/// that is on and the bucket does not have it yet.
///
/// Run after every scheduled backup, and on ticks between them: an upload
/// that failed — the store down, a key revoked — is retried after `retry`
/// without a new backup, and the archive left by a run before a restart, or
/// from before the bucket was turned on, goes up too. What the bucket holds
/// is asked once per new archive, not once a tick.
async fn upload_if_needed(
    core: &Arc<AppCore>,
    synced: &mut Option<String>,
    failed_at: &mut Option<std::time::Instant>,
    retry: std::time::Duration,
) {
    let s3 = &core.config().maintenance.s3;
    if !s3.enabled || failed_at.is_some_and(|at| at.elapsed() < retry) {
        return;
    }
    let (for_task, known) = (core.clone(), synced.clone());
    let attempt = tokio::task::spawn_blocking(move || {
        let config = for_task.config();
        // As `sync_newest` picks it, or one dated in the future would never
        // equal `known` and the bucket would be asked on every tick.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_millis() as i64)
            .unwrap_or(0);
        let dir = &config.maintenance.backup_dir;
        let newest = kompressor_core::backup::archives_until(dir, now_ms)
            .into_iter()
            .next()
            .map(|archive| archive.name);
        if newest.is_none() || newest == known {
            return Ok(None);
        }
        kompressor_core::s3::sync_newest(config)
    })
    .await;
    let record = |destination: String, bytes: u64, error: Option<String>| {
        core.stats().send(kompressor_stats::Event::Backup(
            kompressor_stats::events::BackupEvent {
                time_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|since| since.as_millis() as i64)
                    .unwrap_or(0),
                origin: "schedule".to_string(),
                destination,
                bytes: i64::try_from(bytes).unwrap_or(i64::MAX),
                databases: 0,
                ok: error.is_none(),
                error,
            },
        ));
    };
    match attempt {
        Ok(Ok(Some((name, uploaded)))) => {
            *failed_at = None;
            *synced = Some(name);
            if let Some(uploaded) = uploaded {
                tracing::info!(
                    destination = %uploaded.destination,
                    bytes = uploaded.bytes,
                    removed = uploaded.removed.len(),
                    "scheduled backup uploaded"
                );
                record(uploaded.destination, uploaded.bytes, None);
            }
        }
        Ok(Ok(None)) => {}
        Ok(Err(error)) => {
            *failed_at = Some(std::time::Instant::now());
            tracing::warn!(%error, retry_in = ?retry, "uploading the scheduled backup failed");
            record(s3.location(), 0, Some(error.to_string()));
        }
        Err(error) => {
            *failed_at = Some(std::time::Instant::now());
            tracing::warn!(%error, "backup upload task stopped");
        }
    }
}

/// Whether an optimize last done at `last_ms` (none on record: never) is due
/// again at `now_ms`.
pub(super) fn optimize_due(last_ms: Option<i64>, every: std::time::Duration, now_ms: i64) -> bool {
    let every = i64::try_from(every.as_millis()).unwrap_or(i64::MAX);
    // A record dated in the future — a clock that was wrong — must not put
    // the next one off for ever.
    last_ms.is_none_or(|last| last > now_ms || now_ms - last >= every)
}

/// Refresh the query planner's statistics on each database every
/// `maintenance.optimize_every`, as the page's Optimize does by hand.
///
/// `None` when that is zero. Only `serve` runs this, as it runs the backups.
/// When each was last done is read from the record of maintenance work, so a
/// restart neither skips one nor repeats it; with statistics off it is this
/// process's own memory.
pub(super) fn scheduled_optimize(
    core: Arc<AppCore>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let every = core.config().maintenance.optimize_every;
    if every.is_zero() {
        return None;
    }
    let tick = (every / 4).clamp(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(600),
    );
    Some(tokio::spawn(async move {
        let mut ticks = tokio::time::interval(tick);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let done_here: Arc<std::sync::Mutex<BTreeMap<&'static str, i64>>> = Arc::default();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = ticks.tick() => {
                    let core = core.clone();
                    let done_here = done_here.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        optimize_what_is_due(&core, every, &done_here);
                    })
                    .await;
                    if let Err(error) = result {
                        tracing::warn!(%error, "scheduled optimize stopped");
                    }
                }
            }
        }
    }))
}

pub(super) fn optimize_what_is_due(
    core: &AppCore,
    every: std::time::Duration,
    done_here: &std::sync::Mutex<BTreeMap<&'static str, i64>>,
) {
    let config = core.config();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64);
    let recorded: Vec<kompressor_stats::MaintenanceEvent> =
        if config.stats.enabled && config.stats.path.is_file() {
            kompressor_stats::StatsReader::open(&config.stats.path)
                .and_then(|reader| reader.latest_maintenance())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
    let mut databases: Vec<(&'static str, PathBuf)> = Vec::new();
    if config.stats.enabled && config.stats.path.is_file() {
        databases.push(("stats.db", config.stats.path.clone()));
    }
    if config.refs.backend == kompressor_core::config::RefsBackend::Sqlite
        && config.refs.path.is_file()
    {
        databases.push(("refs.db", config.refs.path.clone()));
    }
    for (name, path) in databases {
        let on_record = recorded
            .iter()
            .filter(|work| work.target == name && work.action == "optimize" && work.ok)
            .map(|work| work.time_ms)
            .max();
        let here = done_here
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(name)
            .copied();
        if !optimize_due(on_record.max(here), every, now_ms) {
            continue;
        }
        let started = std::time::Instant::now();
        let result = if name == "stats.db" {
            core.stats()
                .exclusive(move || kompressor_store::sqlite::optimize(&path))
                .map_err(|error| error.to_string())
                .and_then(|done| done.map_err(|error| error.to_string()))
        } else {
            kompressor_store::sqlite::optimize(&path).map_err(|error| error.to_string())
        };
        let finished_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(now_ms, |since| since.as_millis() as i64);
        // Not tried again before the interval, failed or not: a failure is
        // on record and in the log, and one an interval is enough.
        done_here
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(name, finished_ms);
        match &result {
            Ok(described) => tracing::info!(database = name, described, "scheduled optimize"),
            Err(error) => tracing::warn!(database = name, %error, "scheduled optimize failed"),
        }
        core.stats().send(kompressor_stats::Event::Maintenance(
            kompressor_stats::MaintenanceEvent {
                time_ms: finished_ms,
                action: "optimize".to_string(),
                target: name.to_string(),
                origin: "schedule".to_string(),
                actor: None,
                took_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
                ok: result.is_ok(),
                bytes_before: None,
                bytes_after: None,
                detail: result
                    .as_ref()
                    .ok()
                    .map(|described| serde_json::json!({"described": described}).to_string()),
                error: result.err(),
            },
        ));
    }
}

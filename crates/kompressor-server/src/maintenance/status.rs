//! The status document: what the page shows before anything is pressed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::database::{Checked, REFS_DB, STATS_DB, expected_schema, located};
use super::permit::{Grant, Wanted, grant};
use super::s3::{S3Status, s3_status};
use super::{MaintenanceQuery, now_ms, page, stats_config, wants_html};
use crate::api::authenticate;
use crate::error::ApiError;
use crate::middleware::json_response;
use crate::state::ServerState;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use kompressor_core::config::{Config, RefsBackend};
use kompressor_core::{AppCore, backup};
use kompressor_stats::MaintenanceEvent;
use serde::Serialize;

/// One database, as the status lists it.
#[derive(Debug, Default, Serialize)]
pub(super) struct DatabaseStatus {
    pub(super) name: &'static str,
    /// Where it is kept; absent for one that has no file.
    pub(super) path: Option<String>,
    /// Its size on disk, write-ahead log included; absent when there is none.
    pub(super) bytes: Option<u64>,
    /// The part of `bytes` that is the write-ahead log: written, and not yet
    /// folded into the file.
    pub(super) wal_bytes: Option<u64>,
    /// Whether a backup taken now would hold it.
    pub(super) included: bool,
    /// Why not, when it would not.
    pub(super) reason: Option<String>,
    /// The schema the file holds, and the one this build brings a database
    /// to. They differ only on a file a newer build has written.
    pub(super) schema_version: Option<u32>,
    pub(super) expected_schema_version: u32,
    /// Bytes a `VACUUM` would hand back to the filesystem.
    reclaimable_bytes: Option<u64>,
    /// The times of the oldest and newest request it records. Statistics
    /// only.
    oldest_ms: Option<i64>,
    newest_ms: Option<i64>,
    /// What the last integrity check since this process started found.
    pub(super) checked: Option<Checked>,
    /// Why the file could not be described, when it could not.
    pub(super) error: Option<String>,
    /// Whether the query planner has statistics to choose indexes by: false
    /// until an optimize has run on the file.
    analyzed: Option<bool>,
    /// `PRAGMA auto_vacuum`: 0 none, 1 full, 2 incremental. Incremental lets
    /// freed pages go back to the disk without a full vacuum.
    auto_vacuum: Option<u8>,
    /// The last of each kind of work on record for it — `check`,
    /// `checkpoint`, `vacuum`, `optimize`, `erase`, `delete`, `trim` — by
    /// action. Across restarts; empty with statistics off.
    last: BTreeMap<String, MaintenanceEvent>,
}

/// A filesystem this deployment writes to.
#[derive(Debug, Serialize)]
pub(super) struct Volume {
    /// `data` for the one under the databases, `backups` for the one under
    /// `maintenance.backup_dir`.
    role: &'static str,
    pub(super) path: String,
    /// Absent where the platform would not say.
    free_bytes: Option<u64>,
    total_bytes: Option<u64>,
}

/// How much room is left, and how fast it is going.
#[derive(Debug, Default, Serialize)]
pub(super) struct Storage {
    volumes: Vec<Volume>,
    /// Whether the backups are kept on the filesystem they back up. Absent
    /// with no backup directory, or where the platform would not say.
    backups_share_disk: Option<bool>,
    /// What `stats.db` has grown by per day over the span it records: an
    /// estimate, absent until it holds a day of requests.
    growth_bytes_per_day: Option<u64>,
    /// Where that levels off: the size of a full retention window. Absent
    /// with retention off, when nothing levels off.
    projected_bytes: Option<u64>,
    /// Days until the data filesystem is full at that rate. Absent when the
    /// window is already full, or the estimate cannot be made.
    days_left: Option<u64>,
}

/// The retention pass over the statistics.
#[derive(Debug, Serialize)]
pub(super) struct StatsRetention {
    /// `stats.retention_days`; zero keeps everything.
    pub(super) retention_days: u32,
    /// Requests older than this are archived into daily rollups and removed.
    cutoff_ms: Option<i64>,
    /// Seconds between passes.
    every_s: u64,
    /// Whole days of requests older than the cutoff still in the file. A
    /// pass archives a bounded number of days, so a long backlog takes
    /// several.
    backlog_days: Option<u64>,
    /// The last pass since this process started.
    last: Option<kompressor_stats::Upkeep>,
    /// `stats.context_retention_days`: requests older than this keep their
    /// row and lose their copy of the settings. Zero is off.
    pub(super) context_retention_days: u32,
    /// Absent when that is off, or no shorter than the requests' own window.
    context_cutoff_ms: Option<i64>,
    /// Seconds between scheduled optimizes (`maintenance.optimize_every`);
    /// absent when there are none.
    optimize_every_s: Option<u64>,
}

/// The sweep of expired fragments out of the ref store.
#[derive(Debug, Serialize)]
pub(super) struct RefsRetention {
    every_s: u64,
    /// `refs.max_bytes`; zero is no cap.
    max_bytes: u64,
    live_refs: Option<u64>,
    live_bytes: Option<u64>,
    /// The last sweep since this process started.
    last: Option<kompressor_core::RefsSweep>,
}

/// What keeps the databases from growing without bound.
#[derive(Debug, Serialize)]
pub(super) struct Retention {
    /// Absent with statistics off.
    pub(super) stats: Option<StatsRetention>,
    pub(super) refs: RefsRetention,
}

/// The backup schedule and what it has written.
#[derive(Debug, Serialize)]
pub(super) struct ScheduleStatus {
    pub(super) dir: String,
    /// Seconds between backups; zero when the directory has no schedule.
    every_s: u64,
    pub(super) keep: u32,
    /// When the next one is due; absent with no schedule.
    next_due_ms: Option<i64>,
    /// Newest first.
    pub(super) archives: Vec<backup::Archive>,
    /// The last verification on record of each archive, by its name.
    pub(super) verified: BTreeMap<String, MaintenanceEvent>,
}

/// When a backup was last taken, and whether that is recent enough.
#[derive(Debug, Default, Serialize)]
pub(super) struct LastBackup {
    /// When the last one that worked was taken: the newest on record or in
    /// the backup directory.
    ok_ms: Option<i64>,
    /// When one last failed, if that was after the last that worked.
    failed_ms: Option<i64>,
    /// Seconds the last backup may reach before it is stale; absent when the
    /// deployment has not asked for backups.
    max_age_s: Option<u64>,
    /// `ok_ms` is older than `max_age_s`, or there is none and one is
    /// expected.
    stale: bool,
    /// The newest backups on record, newest first. Empty with statistics off.
    history: Vec<kompressor_stats::events::BackupEvent>,
}

/// What `kompressor restore` needs to be told on this deployment.
#[derive(Debug, Serialize)]
pub(super) struct RestoreHint {
    /// The configuration file the service was started with, when it has one.
    pub(super) config: Option<String>,
    /// Whether the service is running under systemd, which is how to stop it.
    systemd: bool,
}

/// What is running: the build, since when, and whether the binary on disk is
/// still the one that is.
#[derive(Debug, Serialize)]
pub(super) struct BuildInfo {
    version: &'static str,
    /// The commit it was built from, when the build could tell.
    commit: Option<&'static str>,
    started_at_ms: i64,
    uptime_s: u64,
    /// The executable this process runs.
    binary: Option<String>,
    /// The file at `binary` has been replaced since this process started —
    /// an upgrade was installed and the service not restarted, so what runs
    /// is not what is installed.
    restart_pending: bool,
    /// The configuration file it was started with, when it has one.
    pub(super) config: Option<String>,
    systemd: bool,
    /// `release` or `debug`: a debug build compresses several times slower.
    profile: &'static str,
    /// When it was built, in milliseconds; `None` when the build could not
    /// tell. The first build of this commit, see `build.rs`.
    built_at_ms: Option<i64>,
    /// What it was built for, as `os/architecture`.
    pub(super) target: String,
    /// Whether the code-aware grammars are compiled in.
    code_aware: bool,
}

/// The JSON body of `GET /v1/maintenance`.
#[derive(Debug, Serialize)]
pub(super) struct MaintenanceStatus {
    version: &'static str,
    build: BuildInfo,
    /// Where it listens, how it is set, the process and its load.
    running: crate::running::Running,
    pub(super) now_ms: i64,
    last_backup: LastBackup,
    restore: RestoreHint,
    pub(super) backup: Grant,
    pub(super) actions: Grant,
    pub(super) erase: Grant,
    /// Whether this caller may ask where a database's bytes are.
    pub(super) space: Grant,
    retention: Retention,
    storage: Storage,
    /// Absent when `maintenance.backup_dir` is not set.
    pub(super) schedule: Option<ScheduleStatus>,
    pub(super) s3: S3Status,
    pub(super) databases: Vec<DatabaseStatus>,
    /// The newest maintenance work on record, newest first.
    history: Vec<MaintenanceEvent>,
}

/// A file's size, and its write-ahead log's, which holds the newest rows.
pub(super) fn sizes_on_disk(path: &Path) -> Option<(u64, u64)> {
    let main = std::fs::metadata(path).ok()?.len();
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    Some((
        main,
        std::fs::metadata(PathBuf::from(wal)).map_or(0, |meta| meta.len()),
    ))
}

/// Describe one database. Reads the file's header, and for the statistics
/// its first and last row: nothing is scanned.
pub(super) fn database(config: &Config, name: &'static str) -> DatabaseStatus {
    let mut status = DatabaseStatus {
        name,
        expected_schema_version: expected_schema(name),
        ..DatabaseStatus::default()
    };
    let path = match located(config, name) {
        Some(Ok((_, path))) => path,
        Some(Err(reason)) => {
            status.reason = Some(reason.to_string());
            return status;
        }
        None => return status,
    };
    status.path = Some(path.display().to_string());
    let Some((main, wal)) = sizes_on_disk(&path) else {
        status.reason = Some(format!("{} does not exist yet", path.display()));
        return status;
    };
    status.bytes = Some(main + wal);
    status.wal_bytes = Some(wal);
    status.included = true;
    match kompressor_store::sqlite::facts(&path) {
        Ok(facts) => {
            status.schema_version = Some(facts.schema_version);
            status.reclaimable_bytes = Some(facts.reclaimable_bytes());
            status.analyzed = Some(facts.analyzed);
            status.auto_vacuum = Some(facts.auto_vacuum);
        }
        Err(error) => status.error = Some(error.to_string()),
    }
    if name == STATS_DB
        && let Ok(Some((oldest, newest))) = kompressor_stats::schema::time_span(&path)
    {
        status.oldest_ms = Some(oldest);
        status.newest_ms = Some(newest);
    }
    status
}

pub(super) fn databases(config: &Config) -> Vec<DatabaseStatus> {
    vec![database(config, STATS_DB), database(config, REFS_DB)]
}

pub(super) fn schedule(config: &Config, now_ms: i64) -> Option<ScheduleStatus> {
    let maintenance = &config.maintenance;
    if maintenance.backup_dir.as_os_str().is_empty() {
        return None;
    }
    let dir = &maintenance.backup_dir;
    Some(ScheduleStatus {
        dir: dir.display().to_string(),
        every_s: maintenance
            .schedule()
            .map_or(0, |(_, every)| every.as_secs()),
        keep: maintenance.backup_keep,
        next_due_ms: maintenance
            .schedule()
            .map(|(dir, every)| backup::next_due_ms(dir, every, now_ms)),
        archives: backup::list_archives(dir),
        verified: BTreeMap::new(),
    })
}

pub(super) async fn status(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    query: Result<Query<MaintenanceQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query
        .map_err(|rejection| ApiError::Invalid(format!("query: {}", rejection.body_text())))?;
    // The shell goes to anyone, as every page's does: a navigation cannot
    // carry a credential, and the page says nothing until its fetch has.
    if wants_html(&query, &headers)? {
        return Ok(page(false));
    }
    let identity = authenticate(&state, &headers)?;
    let core = state.core.clone();
    let info = crate::live::server_info(&state);
    let under_way = state.core.runtime().in_flight();
    let load = crate::running::Load {
        requests: under_way.requests,
        streams: under_way.streams,
        engine_busy: info.inflight_limit.saturating_sub(info.inflight_free),
        engine_limit: info.inflight_limit,
        backup_running: state.backup_running.load(Ordering::Acquire),
    };
    // Off the runtime: it opens each database and lists a directory.
    let mut status = tokio::task::spawn_blocking(move || {
        let binary = running_binary(info.started_at_ms);
        let config = core.config();
        let now_ms = now_ms();
        let databases = databases(config);
        MaintenanceStatus {
            version: env!("CARGO_PKG_VERSION"),
            build: BuildInfo {
                version: env!("CARGO_PKG_VERSION"),
                commit: option_env!("KOMPRESSOR_GIT_COMMIT").filter(|commit| !commit.is_empty()),
                started_at_ms: info.started_at_ms,
                uptime_s: info.uptime_s,
                binary: binary.0,
                restart_pending: binary.1,
                config: config
                    .source
                    .as_ref()
                    .map(|path| path.display().to_string()),
                systemd: std::env::var_os("INVOCATION_ID").is_some(),
                profile: if cfg!(debug_assertions) {
                    "debug"
                } else {
                    "release"
                },
                built_at_ms: option_env!("KOMPRESSOR_BUILD_EPOCH")
                    .and_then(|epoch| epoch.parse::<i64>().ok())
                    .filter(|epoch| *epoch > 0)
                    .map(|epoch| epoch.saturating_mul(1000)),
                target: format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
                code_aware: kompressor_engine::CODE_AWARE,
            },
            now_ms,
            last_backup: LastBackup::default(),
            restore: RestoreHint {
                config: config
                    .source
                    .as_ref()
                    .map(|path| path.display().to_string()),
                // systemd sets this for every unit it starts.
                systemd: std::env::var_os("INVOCATION_ID").is_some(),
            },
            running: crate::running::running(&core, load),
            backup: grant(Wanted::Backup, config, identity.trusted),
            actions: grant(Wanted::Action, config, identity.trusted),
            erase: grant(Wanted::Erase, config, identity.trusted),
            space: grant(Wanted::Space, config, identity.trusted),
            retention: retention(&core, &databases, now_ms),
            storage: storage(config, &databases),
            schedule: schedule(config, now_ms),
            s3: s3_status(config),
            databases,
            history: Vec::new(),
        }
    })
    .await
    .map_err(|error| ApiError::Internal(format!("maintenance status: {error}")))?;
    // What is on record: none with statistics off, and then the directory
    // alone says when the last one was.
    let as_of = status.now_ms;
    let (history, recorded) = state
        .with_stats(move |reader| {
            let history = reader.backups_until(10, as_of)?;
            let recorded = match history.iter().find(|event| event.ok) {
                Some(event) => Some(event.time_ms),
                None if history.len() == 10 => reader.last_backup_until(as_of)?.0,
                None => None,
            };
            Ok((history, recorded))
        })
        .await
        .unwrap_or_default();
    status.last_backup = last_backup(
        state.core.config(),
        history,
        recorded,
        status.schedule.as_ref(),
        status.now_ms,
    );
    let (latest, history) = state
        .with_stats(|reader| Ok((reader.latest_maintenance()?, reader.maintenance(20)?)))
        .await
        .unwrap_or_default();
    status.history = history;
    for work in latest {
        if work.action == "verify" {
            if let Some(schedule) = status.schedule.as_mut() {
                schedule.verified.insert(work.target.clone(), work);
            }
        } else if let Some(database) = status
            .databases
            .iter_mut()
            .find(|database| database.name == work.target)
        {
            database.last.insert(work.action.clone(), work);
        }
    }
    {
        let checks = state
            .integrity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for database in &mut status.databases {
            // This process's own check, or failing that the last on record.
            database.checked = checks
                .get(database.name)
                .cloned()
                .or_else(|| database.last.get("check").map(checked_from_record));
        }
    }
    if let Some(sample) = state.store_sample().await {
        status.retention.refs.live_refs = Some(sample.live_refs);
        status.retention.refs.live_bytes = Some(sample.live_bytes);
    }
    Ok(json_response(&status))
}

const DAY_MS: i64 = 86_400_000;

/// The executable this process runs, and whether it has been replaced since
/// `started_at_ms`. Linux names a replaced one `… (deleted)`; elsewhere a file
/// newer than the process says the same.
fn running_binary(started_at_ms: i64) -> (Option<String>, bool) {
    let Ok(exe) = std::env::current_exe() else {
        return (None, false);
    };
    let shown = exe.display().to_string();
    if let Some(path) = shown.strip_suffix(" (deleted)") {
        return (Some(path.to_string()), true);
    }
    let newer = std::fs::metadata(&exe)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|at| i64::try_from(at.as_millis()).unwrap_or(i64::MAX) > started_at_ms);
    (Some(shown), newer)
}

/// An integrity check as it was put on record.
pub(super) fn checked_from_record(work: &MaintenanceEvent) -> Checked {
    let problems = work
        .detail
        .as_deref()
        .and_then(|detail| serde_json::from_str::<serde_json::Value>(detail).ok())
        .and_then(|detail| serde_json::from_value(detail["problems"].clone()).ok())
        .unwrap_or_else(|| work.error.iter().cloned().collect());
    Checked {
        at_ms: work.time_ms,
        took_ms: u64::try_from(work.took_ms).unwrap_or(0),
        ok: work.ok,
        problems,
    }
}

fn retention(core: &AppCore, databases: &[DatabaseStatus], now_ms: i64) -> Retention {
    let config = core.config();
    let stats = config.stats.enabled.then(|| {
        let days = config.stats.retention_days;
        // Whole UTC days, as the pass itself cuts.
        let cutoff_ms =
            (days > 0).then(|| (now_ms - i64::from(days) * DAY_MS).div_euclid(DAY_MS) * DAY_MS);
        let oldest_ms = databases
            .iter()
            .find(|database| database.name == STATS_DB)
            .and_then(|database| database.oldest_ms);
        StatsRetention {
            retention_days: days,
            cutoff_ms,
            every_s: kompressor_stats::writer::UPKEEP_INTERVAL_S,
            // No request on record is no backlog.
            backlog_days: cutoff_ms.map(|cutoff| {
                oldest_ms.map_or(0, |oldest| {
                    u64::try_from((cutoff - oldest + DAY_MS - 1).div_euclid(DAY_MS)).unwrap_or(0)
                })
            }),
            last: core.stats().upkeep(),
            context_retention_days: config.stats.context_retention_days,
            context_cutoff_ms: stats_config(config).context_cutoff_ms(now_ms),
            optimize_every_s: (!config.maintenance.optimize_every.is_zero())
                .then_some(config.maintenance.optimize_every.as_secs()),
        }
    });
    Retention {
        stats,
        refs: RefsRetention {
            every_s: config.refs.purge_interval.as_secs(),
            max_bytes: config.refs.max_bytes,
            live_refs: None,
            live_bytes: None,
            last: core.refs_sweep(),
        },
    }
}

/// The directory a file is in, as something a filesystem can be asked about.
pub(super) fn directory_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn volume(role: &'static str, dir: &Path) -> Volume {
    Volume {
        role,
        path: dir.display().to_string(),
        free_bytes: fs4::available_space(dir).ok(),
        total_bytes: fs4::total_space(dir).ok(),
    }
}

/// Whether two directories are on one filesystem, where that can be told.
fn same_filesystem(a: &Path, b: &Path) -> Option<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(std::fs::metadata(a).ok()?.dev() == std::fs::metadata(b).ok()?.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        None
    }
}

/// The directory the databases are in: the statistics' when there are any,
/// since that is the file that grows.
fn data_dir(config: &Config) -> Option<PathBuf> {
    if config.stats.enabled {
        Some(directory_of(&config.stats.path))
    } else if config.refs.backend == RefsBackend::Sqlite {
        Some(directory_of(&config.refs.path))
    } else {
        None
    }
}

fn storage(config: &Config, databases: &[DatabaseStatus]) -> Storage {
    let mut storage = Storage::default();
    let Some(data) = data_dir(config) else {
        return storage;
    };
    storage.volumes.push(volume("data", &data));
    let backups = &config.maintenance.backup_dir;
    if !backups.as_os_str().is_empty() && backups.is_dir() {
        storage.backups_share_disk = same_filesystem(&data, backups);
        if storage.backups_share_disk != Some(true) {
            storage.volumes.push(volume("backups", backups));
        }
    }
    let stats = databases.iter().find(|database| database.name == STATS_DB);
    let figures = stats.and_then(|stats| Some((stats.bytes?, stats.oldest_ms?, stats.newest_ms?)));
    if let Some((bytes, oldest, newest)) = figures
        && newest - oldest >= DAY_MS
    {
        let span_days = (newest - oldest) as f64 / DAY_MS as f64;
        let per_day = (bytes as f64 / span_days) as u64;
        storage.growth_bytes_per_day = Some(per_day);
        let window = u64::from(config.stats.retention_days);
        let projected = (window > 0).then(|| per_day.saturating_mul(window));
        storage.projected_bytes = projected;
        // Past the window the file stops growing; before it, the disk has
        // to hold what is still to come.
        let still_growing = projected.is_none_or(|projected| bytes < projected);
        if let Some(free) = storage.volumes[0].free_bytes
            && still_growing
            && per_day > 0
        {
            storage.days_left = Some(free / per_day);
        }
    }
    storage
}

fn last_backup(
    config: &Config,
    history: Vec<kompressor_stats::events::BackupEvent>,
    recorded: Option<i64>,
    schedule: Option<&ScheduleStatus>,
    now_ms: i64,
) -> LastBackup {
    let on_disk = schedule
        // One dated in the future, by a clock that was wrong, says nothing about
        // when the last backup was, and would hide an overdue one.
        .and_then(|schedule| {
            let mut archives = schedule.archives.iter();
            archives.find(|archive| archive.created_at_ms <= now_ms)
        })
        .map(|archive| archive.created_at_ms);
    let ok_ms = recorded.max(on_disk);
    let failed_ms = history
        .first()
        .filter(|newest| !newest.ok && Some(newest.time_ms) > ok_ms)
        .map(|newest| newest.time_ms);
    let max_age = config.maintenance.max_age();
    let limit_ms = max_age.map(|age| i64::try_from(age.as_millis()).unwrap_or(i64::MAX));
    LastBackup {
        ok_ms,
        failed_ms,
        max_age_s: max_age.map(|age| age.as_secs()),
        stale: match (ok_ms, limit_ms) {
            (Some(at), Some(limit)) => now_ms.saturating_sub(at) > limit,
            (None, Some(_)) => true,
            (_, None) => false,
        },
        history,
    }
}

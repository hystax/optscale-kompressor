//! The writer: a bounded queue, one thread, one transaction per batch.
//!
//! Two rules shape everything here.
//!
//! **Analytics never touches the request path.** [`StatsSink::send`] takes no
//! lock the request cares about, does no I/O, cannot block and cannot fail. When
//! the queue is full the event is dropped and counted. A dropped row costs a
//! line in a report; a blocked compression costs the request.
//!
//! **One thread owns the connection.** SQLite serialises writers anyway, so a
//! connection per request would buy nothing but lock contention and an fsync
//! per row. Batching into one transaction every [`crate::DEFAULT_FLUSH_INTERVAL`]
//! turns a request-rate insert load into a ten-per-second commit load.
//!
//! There is no tokio here on purpose: the crate has to be callable from the CLI
//! and from sync library code, and a thread blocking on `recv_timeout` is not
//! async work — making it a task would only mean an async runtime is required
//! to record that something happened.

mod rows;
mod sink;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};

use crate::config::StatsConfig;
use crate::error::StatsError;
use crate::events::Event;
use crate::schema;

use self::rows::{
    insert_backup, insert_context, insert_maintenance, insert_optimization, insert_protected,
    insert_proxy, insert_retrieval,
};
use self::sink::SinkInner;

pub use rows::{record_backup, record_maintenance};
pub use sink::{CapturedEvents, StatsSink, UPKEEP_INTERVAL_S, Upkeep, capturing_sink, null_sink};

/// What travels down the queue. Control messages share it with events so a
/// flush cannot overtake the events it is meant to flush.
pub(crate) enum Msg {
    /// Append this.
    Event(Box<Event>),
    /// Commit everything queued before this, then acknowledge.
    Flush(mpsc::Sender<Result<(), String>>),
    /// Commit everything queued before this, then run the job on the writer
    /// thread: nothing is written to the database while it runs.
    Exclusive(Box<dyn FnOnce() + Send>),
    /// Commit and stop. Anything queued behind this is discarded, so a caller
    /// with events it cares about flushes before shutting down.
    Shutdown,
}

/// Owns the database connection and writes batches to it.
///
/// Usable directly for synchronous work — a CLI importing a file, a test — as
/// well as being what the background thread runs.
pub struct StatsWriter {
    conn: Connection,
}

impl StatsWriter {
    /// Open (creating and migrating if needed) the database in `config`.
    pub fn open(config: &StatsConfig) -> Result<StatsWriter, StatsError> {
        Ok(StatsWriter {
            conn: schema::open_read_write(&config.path)?,
        })
    }

    /// Empty the copy of the settings on requests from before
    /// `older_than_ms`, a bounded number per call, and return how many.
    /// See [`crate::purge`].
    pub fn trim_contexts(&mut self, older_than_ms: i64) -> Result<u64, StatsError> {
        let tx = self.conn.transaction()?;
        let trimmed = crate::purge::trim_contexts(&tx, older_than_ms, CONTEXTS_PER_PASS)?;
        tx.commit()?;
        Ok(trimmed)
    }

    /// The underlying connection, for maintenance queries.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// The underlying connection, mutably, for statements that need their own
    /// transaction (see [`StatsWriter::prune`]).
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Insert `events` in one transaction, returning how many rows landed.
    ///
    /// All or nothing: a batch that fails leaves the database exactly as it
    /// was, which is why a panicking or erroring writer can never produce a
    /// half-written request.
    pub fn write_batch(&mut self, events: &[Event]) -> Result<usize, StatsError> {
        if events.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        for event in events {
            match event {
                Event::Optimization(e) => {
                    insert_context(
                        &tx,
                        &e.tenant,
                        &e.request_id,
                        e.time_ms,
                        e.model.as_deref(),
                        Some(e.mode.as_str()),
                        e.context.as_ref(),
                    )?;
                    insert_optimization(&tx, e)?;
                }
                Event::Retrieval(e) => insert_retrieval(&tx, e)?,
                Event::ProtectedRefs(e) => insert_protected(&tx, e)?,
                Event::ProxyRequest(e) => {
                    insert_context(
                        &tx,
                        &e.tenant,
                        &e.request_id,
                        e.time_ms,
                        e.model.as_deref(),
                        None,
                        e.context.as_ref(),
                    )?;
                    insert_proxy(&tx, e)?;
                }
                Event::Discarded { tenant, request_id } => {
                    // The row keeps the engine's own numbers — that is what the
                    // engine did — and gains an outcome saying the result never
                    // left the machine. `v_daily_savings` and
                    // `v_request_economy` exclude it; `v_outcomes` counts it.
                    crate::history::correct_discard(&tx, tenant, request_id)?;
                    // Correct only contributions already in the archive. The
                    // outcome predicate makes retries harmless, and the raw
                    // update below commits with this delta or neither does.
                    tx.prepare_cached(
                        "WITH corrections AS (
                            SELECT date(time_ms/1000 - (time_ms%1000 < 0),'unixepoch') AS day, mode, surface,
                                   sum(tokens_in-tokens_out) AS delta
                            FROM optimization_events
                            WHERE tenant=?1 AND request_id=?2 AND rolled_up=1
                              AND coalesce(outcome,'') <> 'discarded'
                            GROUP BY 1,2,3
                         )
                         UPDATE daily_rollups AS d SET tokens_out=d.tokens_out+c.delta
                         FROM corrections AS c
                         WHERE d.tenant=?1 AND d.day=c.day AND d.mode=c.mode AND d.surface=c.surface"
                    )?.execute(params![tenant, request_id])?;
                    tx.prepare_cached(
                        "UPDATE optimization_events SET outcome = 'discarded'
                         WHERE tenant = ?1 AND request_id = ?2",
                    )?
                    .execute(params![tenant, request_id])?;
                }
                Event::Replayed {
                    tenant,
                    request_id,
                    tokens,
                    chars,
                } => {
                    // The newest row, because a client may reuse a request id.
                    // One already archived is left alone: the event is queued
                    // right behind its row, so that takes a row stamped past
                    // the retention window as it was written.
                    tx.prepare_cached(
                        "UPDATE optimization_events
                         SET tokens_out = tokens_out + ?3, chars_out = chars_out + ?4
                         WHERE id = (SELECT MAX(id) FROM optimization_events
                                     WHERE tenant = ?1 AND request_id = ?2)
                           AND rolled_up = 0 AND analysis_archived = 0",
                    )?
                    .execute(params![
                        tenant,
                        request_id,
                        i64::from(*tokens),
                        *chars as i64
                    ])?;
                }
                Event::Backup(e) => insert_backup(&tx, e)?,
                Event::Maintenance(e) => insert_maintenance(&tx, e)?,
                Event::StoreSample {
                    time_ms,
                    live_refs,
                    live_bytes,
                } => {
                    // the sweep runs on a timer, and two samples in the same
                    // millisecond are the same measurement; replacing is right
                    // and, more to the point, a primary-key conflict here would
                    // abort a whole batch of unrelated events
                    tx.prepare_cached(
                        "INSERT OR REPLACE INTO store_samples (time_ms, live_refs, live_bytes) VALUES (?1, ?2, ?3)",
                    )?
                    .execute(params![time_ms, live_refs, live_bytes])?;
                }
            }
        }
        tx.commit()?;
        Ok(events.len())
    }
}

/// Ownership of the writer thread.
///
/// Dropping it shuts the thread down and waits for the final commit, so a
/// caller that forgets to call [`StatsHandle::shutdown`] still loses nothing.
pub struct StatsHandle {
    tx: Option<SyncSender<Msg>>,
    thread: Option<JoinHandle<()>>,
}

impl StatsHandle {
    /// Commit what is queued, stop the thread and wait for it.
    pub fn shutdown(mut self) -> Result<(), StatsError> {
        self.stop()
    }

    fn stop(&mut self) -> Result<(), StatsError> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        if let Some(tx) = self.tx.take() {
            // a blocking send: shutdown is allowed to wait for a full queue,
            // and the alternative is discarding everything still in it
            let _ = tx.send(Msg::Shutdown);
        }
        thread.join().map_err(|_| StatsError::WriterPanicked)
    }
}

impl Drop for StatsHandle {
    fn drop(&mut self) {
        if let Err(e) = self.stop() {
            tracing::warn!(error = %e, "stats writer did not shut down cleanly");
        }
    }
}

/// Start the writer thread and return a sink to feed it.
///
/// With `config.enabled` false this opens nothing and starts nothing: the sink
/// is [`null_sink`] and the handle is inert.
pub fn spawn(config: &StatsConfig) -> Result<(StatsSink, StatsHandle), StatsError> {
    if !config.enabled {
        return Ok((
            null_sink(),
            StatsHandle {
                tx: None,
                thread: None,
            },
        ));
    }

    // opened on the calling thread so a bad path or an unmigratable file is a
    // startup error the operator sees, not a thread that dies silently
    let writer = StatsWriter::open(config)?;

    let (tx, rx) = mpsc::sync_channel(config.channel_capacity);
    let flush_interval = config.flush_interval;
    let batch_max = config.batch_max.max(1);
    let retention = config.clone();
    let dropped = Arc::new(AtomicU64::new(0));
    let thread_dropped = Arc::clone(&dropped);
    let upkeep = Arc::new(Mutex::new(None));
    let thread_upkeep = Arc::clone(&upkeep);
    let thread = std::thread::Builder::new()
        .name("kompressor-stats".to_string())
        .spawn(move || {
            run(
                writer,
                rx,
                flush_interval,
                batch_max,
                retention,
                &thread_dropped,
                &thread_upkeep,
            )
        })
        .map_err(StatsError::Thread)?;

    let sink = StatsSink {
        context: None,
        inner: Some(Arc::new(SinkInner {
            tx: tx.clone(),
            dropped,
            upkeep,
            held: Arc::default(),
        })),
    };
    Ok((
        sink,
        StatsHandle {
            tx: Some(tx),
            thread: Some(thread),
        },
    ))
}

/// How often retention runs. Hourly: the unit of work is a whole UTC day, so
/// anything faster re-asks a question whose answer cannot have changed.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// Requests whose settings one hourly pass empties: a busy day's worth, so a
/// first pass over months of history catches up within a day of uptime
/// without one transaction holding the writer for long.
const CONTEXTS_PER_PASS: usize = 50_000;

/// The drain loop: commit on whichever comes first, the interval or the batch
/// cap.
fn run(
    mut writer: StatsWriter,
    rx: Receiver<Msg>,
    flush_interval: Duration,
    batch_max: usize,
    retention: StatsConfig,
    dropped: &AtomicU64,
    last_upkeep: &Mutex<Option<Upkeep>>,
) {
    let mut batch: Vec<Event> = Vec::with_capacity(batch_max);
    let mut deadline = Instant::now() + flush_interval;

    // Deliberately `now()`: a process that starts, prunes nothing and exits
    // would never retire anything, so the first pass runs before the first
    // event. Safe to do at startup only because `maintain` caps the days it
    // archives per pass — unbounded, this was a stall in the one place nothing
    // should stall, with a long backlog behind it.
    let mut upkeep = Instant::now();
    loop {
        if Instant::now() >= upkeep {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let cutoff = retention.retention_cutoff_ms(now_ms);
            let context_cutoff = retention.context_cutoff_ms(now_ms);
            if cutoff.is_some() || context_cutoff.is_some() {
                let started = Instant::now();
                let result = cutoff.map(|cutoff| writer.maintain(cutoff));
                if let Some(Err(error)) = &result {
                    tracing::warn!(%error, "statistics retention failed");
                }
                let trimmed = context_cutoff.map(|cutoff| writer.trim_contexts(cutoff));
                if let Some(Err(error)) = &trimmed {
                    tracing::warn!(%error, "trimming request settings failed");
                }
                let error = [
                    result.as_ref().and_then(|r| r.as_ref().err()),
                    trimmed.as_ref().and_then(|r| r.as_ref().err()),
                ]
                .into_iter()
                .flatten()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
                *last_upkeep
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Upkeep {
                    at_ms: now_ms,
                    took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    removed: result.and_then(Result::ok),
                    contexts_trimmed: trimmed.and_then(Result::ok),
                    error: (!error.is_empty()).then(|| error.join("; ")),
                });
            }
            upkeep = Instant::now() + UPKEEP_INTERVAL;
        }
        let timeout = deadline
            .min(upkeep)
            .saturating_duration_since(Instant::now());
        match rx.recv_timeout(timeout) {
            Ok(Msg::Event(event)) => {
                batch.push(*event);
                if batch.len() >= batch_max {
                    log_failure(commit(&mut writer, &mut batch, dropped));
                    deadline = Instant::now() + flush_interval;
                }
            }
            Ok(Msg::Flush(ack)) => {
                // the queue is FIFO, so everything sent before this message is
                // already in `batch`: acknowledging after the commit is an
                // honest "it is durable"
                let result = commit(&mut writer, &mut batch, dropped);
                let report = result.as_ref().map(|_| ()).map_err(StatsError::to_string);
                log_failure(result);
                let _ = ack.send(report);
                deadline = Instant::now() + flush_interval;
            }
            Ok(Msg::Exclusive(job)) => {
                log_failure(commit(&mut writer, &mut batch, dropped));
                job();
                deadline = Instant::now() + flush_interval;
            }
            Ok(Msg::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                log_failure(commit(&mut writer, &mut batch, dropped));
                return;
            }
            Err(RecvTimeoutError::Timeout) => {
                log_failure(commit(&mut writer, &mut batch, dropped));
                deadline = Instant::now() + flush_interval;
            }
        }
    }
}

fn commit(
    writer: &mut StatsWriter,
    batch: &mut Vec<Event>,
    dropped: &AtomicU64,
) -> Result<(), StatsError> {
    if batch.is_empty() {
        return Ok(());
    }
    let result = writer.write_batch(batch).map(|_| ());
    if result.is_err() {
        // those events are gone for good: count them, so the drop metric covers
        // a failed commit as well as a full queue
        dropped.fetch_add(batch.len() as u64, Ordering::Relaxed);
    }
    // the batch is cleared either way: retrying a transaction SQLite rejected
    // would stall the queue behind a row that is never going to be accepted,
    // and blocking the queue is the one failure mode this crate must not have
    batch.clear();
    result
}

fn log_failure(result: Result<(), StatsError>) {
    if let Err(e) = result {
        tracing::warn!(error = %e, "dropping a stats batch that would not commit");
    }
}

//! The half every surface holds: it cannot block and cannot fail.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, mpsc};

use super::{Msg, UPKEEP_INTERVAL};
use crate::error::StatsError;
use crate::events::Event;

pub(super) struct SinkInner {
    pub(super) tx: SyncSender<Msg>,
    // shared with the writer thread, which counts events lost to a failed commit
    pub(super) dropped: Arc<AtomicU64>,
    // what the writer thread's last retention pass did
    pub(super) upkeep: Arc<Mutex<Option<Upkeep>>>,
    // an `exclusive` job is running on the writer thread
    pub(super) held: Arc<AtomicBool>,
}

/// Marks the writer as held for as long as it lives, a panicking job included.
pub(super) struct Held(pub(super) Arc<AtomicBool>);

impl Held {
    fn mark(flag: Arc<AtomicBool>) -> Held {
        flag.store(true, Ordering::Release);
        Held(flag)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A cloneable handle for recording events. Cheap to clone, safe to share.
#[derive(Clone)]
pub struct StatsSink {
    // `None` is the null sink: no thread, no file, no counter worth reading.
    pub(super) inner: Option<Arc<SinkInner>>,
    pub(super) context: Option<Arc<crate::context::RunContext>>,
}

impl StatsSink {
    /// Record `event`, or drop it if the queue is full.
    ///
    /// Never blocks and never returns an error, by design; see the module doc.
    /// Use [`StatsSink::dropped`] to find out whether anything was lost.
    pub fn send(&self, mut event: Event) {
        let Some(inner) = &self.inner else {
            return;
        };
        if let Some(context) = &self.context {
            match &mut event {
                Event::Optimization(e) => {
                    e.context.get_or_insert_with(|| (**context).clone());
                }
                Event::Retrieval(e) => {
                    e.context.get_or_insert_with(|| (**context).clone());
                }
                Event::ProxyRequest(e) => {
                    e.context.get_or_insert_with(|| (**context).clone());
                }
                _ => {}
            }
        }
        match inner.tx.try_send(Msg::Event(Box::new(event))) {
            Ok(()) => {}
            // Full: the writer is behind. Disconnected: the writer is gone.
            // Neither is a reason to make the caller wait or care.
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                inner.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn with_context(mut self, context: crate::context::RunContext) -> Self {
        self.context = Some(Arc::new(context));
        self
    }

    /// Events lost since start, to a full or dead queue or to a batch whose
    /// commit failed: `stats_dropped_total`.
    ///
    /// Worth exporting rather than merely logging. A report drawn from a period
    /// with a non-zero drop count is an undercount of everything, and the only
    /// way a reader can know that is if this number is published beside it.
    pub fn dropped(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |inner| inner.dropped.load(Ordering::Relaxed))
    }

    /// Whether this sink records anything at all.
    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Commit everything sent so far and wait for it to land.
    ///
    /// Unlike [`StatsSink::send`] this one blocks, and may block until the
    /// queue drains: it exists for shutdown, for tests and for a CLI that is
    /// about to read back what it wrote, none of which are on a request path.
    pub fn flush(&self) -> Result<(), StatsError> {
        let Some(inner) = &self.inner else {
            return Ok(());
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        inner
            .tx
            .send(Msg::Flush(ack_tx))
            .map_err(|_| StatsError::WriterGone)?;
        ack_rx
            .recv()
            .map_err(|_| StatsError::WriterGone)?
            .map_err(StatsError::Batch)
    }

    /// Run `job` while the writer writes nothing, and return what it returns.
    ///
    /// For work on `stats.db` that has to be the only writer for longer than
    /// a busy timeout — a vacuum, erasing it — done on a connection of the
    /// job's own. What was queued before the call is committed first; events
    /// sent while the job runs wait in the queue and are written after it,
    /// and are dropped and counted, as ever, only if the queue fills.
    ///
    /// Blocks until the job has run. With statistics off there is no writer
    /// to hold, and the job runs where it is called.
    pub fn exclusive<T, F>(&self, job: F) -> Result<T, StatsError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let Some(inner) = &self.inner else {
            return Ok(job());
        };
        let (done_tx, done_rx) = mpsc::channel();
        let held = inner.held.clone();
        inner
            .tx
            .send(Msg::Exclusive(Box::new(move || {
                let done = {
                    let _held = Held::mark(held);
                    job()
                };
                let _ = done_tx.send(done);
            })))
            .map_err(|_| StatsError::WriterGone)?;
        done_rx.recv().map_err(|_| StatsError::WriterGone)
    }

    /// Whether an [`StatsSink::exclusive`] job holds the writer right now: it is
    /// alive and at work, and a [`StatsSink::flush`] would wait for the job.
    pub fn is_held(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.held.load(Ordering::Acquire))
    }

    /// What the last retention pass did, or `None` when none has run: with
    /// statistics off, with `retention_days = 0`, or in a process that only
    /// records.
    pub fn upkeep(&self) -> Option<Upkeep> {
        let inner = self.inner.as_ref()?;
        inner
            .upkeep
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// One retention pass of the writer thread: [`StatsWriter::maintain`].
///
/// [`StatsWriter::maintain`]: super::StatsWriter::maintain
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Upkeep {
    /// When it ran, and for how long.
    pub at_ms: i64,
    pub took_ms: u64,
    /// The rows it archived and removed, by table. Absent when it failed, or
    /// with `retention_days` zero.
    pub removed: Option<crate::PruneCounts>,
    /// Requests whose copy of the settings it emptied
    /// (`context_retention_days`). Absent when that is off or it failed.
    pub contexts_trimmed: Option<u64>,
    /// Why it failed, when it did.
    pub error: Option<String>,
}

/// Seconds between retention passes.
pub const UPKEEP_INTERVAL_S: u64 = UPKEEP_INTERVAL.as_secs();

/// A sink that discards everything, for `stats.enabled = false`.
///
/// Deliberately the same type rather than a trait object: disabling stats
/// should cost a branch on an `Option`, not a virtual call at every call site,
/// and callers should not need a feature flag or a generic parameter to say
/// "no analytics".
pub fn null_sink() -> StatsSink {
    StatsSink {
        inner: None,
        context: None,
    }
}

/// A sink that keeps every event where a test can read it.
///
/// Exists because the proxy's accounting is only checkable from outside: the
/// question "did this request record a row, and does the row say what actually
/// happened" cannot be answered from the proxy's own return values. Nothing
/// drains the returned channel, so give it room for the events the test expects.
pub fn capturing_sink(capacity: usize) -> (StatsSink, CapturedEvents) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    (
        StatsSink {
            context: None,
            inner: Some(Arc::new(SinkInner {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
                upkeep: Arc::default(),
                held: Arc::default(),
            })),
        },
        CapturedEvents { rx },
    )
}

/// The receiving end of a [`capturing_sink`].
pub struct CapturedEvents {
    pub(super) rx: Receiver<Msg>,
}

impl CapturedEvents {
    /// Every event recorded so far, in order.
    pub fn drain(&self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            if let Msg::Event(event) = msg {
                out.push(*event);
            }
        }
        out
    }
}

/// A sink whose queue nothing drains, for testing overflow behaviour.
///
/// The returned receiver must be kept alive, or sends fail as disconnected
/// rather than as full.
#[cfg(test)]
pub(crate) fn detached_sink(capacity: usize) -> (StatsSink, Receiver<Msg>) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    (
        StatsSink {
            context: None,
            inner: Some(Arc::new(SinkInner {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
                upkeep: Arc::default(),
                held: Arc::default(),
            })),
        },
        rx,
    )
}

#[cfg(test)]
#[path = "sink_tests.rs"]
mod tests;

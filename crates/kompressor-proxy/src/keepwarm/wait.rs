//! What a conversation that ended its turn is waiting on.
//!
//! Pure: a request body in, a [`Wait`] out.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

/// What Claude Code says when a command starts in the background, is moved
/// there after outliving its timeout, or when its `Monitor` tool starts a
/// watch. The task id follows.
///
/// The `Monitor` one was missing, and a watch is a background wait like any
/// other: the model ends its turn and is woken by the watch's event. Measured
/// on the 89-task run of 2026-10-30 (`14-37-11`): winning-avg-corewars armed a
/// watch, ended its turn, and the event came 420 s later with no ping sent —
/// 50,616 tokens written again at the one-hour price.
pub(super) const BACKGROUND_STARTED: &[&str] = &[
    "running in background with ID: ",
    "moved to the background (ID: ",
    WATCH_STARTED,
];
/// How a `Monitor` watch starts, its id following.
const WATCH_STARTED: &str = "Monitor started (task ";
/// What a watch says, inside the same parenthesis as its id, about how long it
/// lives: "Monitor started (task b166z0pbd, expires in 10m unless the source
/// ends first; …)". A number and a unit, `s`, `m` or `h`.
///
/// A wait on watches alone is bounded by it, as a wake is by its due time. A
/// watch is still running until its expiry notice, so an agent that gives its
/// final answer with one running is a dead end the pings cannot tell from a
/// wait. Measured on the 18-trial keep-warm check of 2026-11-04 on 2.0.2
/// (`08-58-45`): train-fasttext answered with a watch two events in, exited two
/// seconds later, and five pings went to the finished trial before the run
/// ended, where the background cap would have allowed eleven. The watch would
/// have expired within its ten minutes, so three pings were all it could use.
const WATCH_EXPIRES: &str = "expires in ";
/// The tag a task notification names its task with.
const BACKGROUND_REPORTED: (&str, &str) = ("<task-id>", "</task-id>");
/// Where one task notification ends, so the tags after its `<task-id>` are
/// read as its own and not the next one's.
const NOTIFICATION_END: &str = "</task-notification>";
/// A notification carrying this is a task's end: completed, failed or killed.
const NOTIFICATION_STATUS: &str = "<status>";
/// A `Monitor` notification is one of its events, sent while the watch keeps
/// running, unless it is the expiry notice: the watch's own end.
///
/// The `<task-id>` of a notification once counted as the end of its task
/// whatever it said, and a watch notifies on *each* event, so the first event
/// ended a watch still running. Measured on the 18-trial keep-warm check of
/// 2026-11-03 (`22-17-49`): train-fasttext's agent gave its final answer with
/// two watches running, each already past its first event, so nothing armed;
/// the watch's expiry woke it 408 s later and 22,135 tokens were written again
/// at the one-hour price. Across that run and the three 89-task 1.5.14 runs, a
/// task notification ended with `<status>` 2,952 times and with this notice 38.
const MONITOR_EVENT: &[&str] = &["<event>", "Monitor event: "];
const MONITOR_EXPIRED: &str = "[Monitor expired";
/// What the `TaskStop` tool answers, the task id following. A task the model
/// stops gets no notification, so this answer is its end. Measured on the
/// 89-task run of 2026-11-01 (`13-41-26`): crack-7z-hash, extract-moves-from-
/// video, reshard-c4-data and schemelike-metacircular-eval each stopped a task
/// that had outlived its timeout, finished, and kept 10–11 pings going after
/// the trial had ended — all 43 of the run's pings to finished trials.
const BACKGROUND_STOPPED: &str = "Successfully stopped task: ";

/// What Claude Code's `ScheduleWakeup` tool answers when it sets a wake, and
/// what the prompt that wake delivers says. A wake has no id: one is pending
/// when the last set comes after the last delivered, unless the model called
/// the tool with `stop` since.
///
/// It is a background wait without a task: the model ends its turn and the
/// client comes back when the wake fires. Measured on the 89-task run of
/// 2026-10-31 (`10-06-33`): crack-7z-hash detached its cracker, let its last
/// `Monitor` watch expire, set a 1200 s wake and ended its turn with no task
/// left unreported; the wake came 897 s later with no ping sent, and 40,104
/// tokens were written again at the one-hour price.
const WAKE_SCHEDULED: &str = "Next wakeup scheduled for ";
/// The delivered tick says this only for the `/loop` sentinel prompts. Any
/// other prompt comes back as a user message that is that prompt and nothing
/// else, so a delivery is also a user text equal to the last `prompt` the
/// tool was called with. Measured on the 89-task run of 2026-10-31
/// (`18-08-17`): mcmc-sampling-stan, train-fasttext and rstan-to-pystan each
/// got their wake as "check rstan install" or the like, answered it and
/// exited, and the wake, never seen delivered, kept 11 pings going each.
const WAKE_DELIVERED: &str = "You scheduled this tick via the ScheduleWakeup tool";
/// What follows [`WAKE_SCHEDULED`] up to the wake's delay in seconds.
const WAKE_DELAY: (&str, &str) = ("(in ", "s)");

/// What an `end_turn` is waiting on, when it is waiting on something.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    /// A background task, which has no known end.
    Task,
    /// A `ScheduleWakeup` wake, due this long after it was set, or `None` when
    /// the tool's answer did not say.
    Wake(Option<Duration>),
    /// Only `Monitor` watches, the longest of which expires this long after it
    /// started, or `None` when one did not say or a wake that did not say
    /// when it is due is pending beside them.
    Watch(Option<Duration>),
}

impl Wait {
    /// How many pings at `interval` this wait can use, at most `cap`. A wake
    /// is due at a known time, and a watch expires at one; if the client is not
    /// back by then it has gone, so the pings stop there rather than at the
    /// cap. A watch's lifetime counts from its start, an earlier request, so
    /// counting it from now can only allow more pings than it needs, never
    /// fewer.
    pub(crate) fn max_pings(&self, interval: Duration, cap: u32) -> u32 {
        match self {
            Wait::Wake(Some(due)) | Wait::Watch(Some(due)) if !interval.is_zero() => {
                let pings = (due.as_secs_f64() / interval.as_secs_f64()).ceil() as u32;
                pings.max(1).min(cap)
            }
            _ => cap,
        }
    }

    /// The cap [`Self::max_pings`] takes: `max` for a wake due at a known
    /// time, which is no dead end — the client comes back when it fires, even
    /// after a final answer — and so needs no tighter cap than its due time;
    /// `background` (at most `max`) for any other wait, which may be one.
    pub(crate) fn cap(&self, background: u32, max: u32) -> u32 {
        match self {
            Wait::Wake(Some(_)) => max,
            _ => background.min(max),
        }
    }
}

/// What the conversation in `body` is waiting on: a background task it
/// started and has not been told the end of, or else a `ScheduleWakeup` wake
/// still to come.
///
/// Read from the request, not the response: a task the response started is
/// one the client has not yet run, and a notification can only arrive in a
/// later request. Every text the messages carry is read — a notification is
/// a user text block on some turns and a system message on others.
pub(crate) fn background_wait(body: &Value) -> Option<Wait> {
    let mut started = Vec::new();
    let mut reported = Vec::new();
    let mut watches = HashMap::new();
    let mut wake_pending = false;
    let mut wake_due = None;
    let mut wake_prompt = None;
    for message in body
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let content = message.get("content");
        if wake_stopped(content) {
            wake_pending = false;
        }
        if let Some(prompt) = wake_prompt_in(content) {
            wake_prompt = Some(prompt);
        }
        if message.get("role").and_then(Value::as_str) == Some("user")
            && wake_prompt
                .as_deref()
                .is_some_and(|prompt| user_texts(content).any(|text| text.trim() == prompt))
        {
            wake_pending = false;
        }
        texts(content, &mut |text| {
            let (set, delivered) = (text.rfind(WAKE_SCHEDULED), text.rfind(WAKE_DELIVERED));
            if set.is_some() || delivered.is_some() {
                wake_pending = set > delivered;
            }
            if let Some(at) = set.filter(|_| wake_pending) {
                wake_due = wake_delay(&text[at..]);
            }
            for marker in BACKGROUND_STARTED {
                started.extend(ids_after(text, marker));
            }
            watch_lifetimes(text, &mut watches);
            reported.extend(ids_after(text, BACKGROUND_STOPPED));
            let (open, close) = BACKGROUND_REPORTED;
            let mut rest = text;
            while let Some(at) = rest.find(open) {
                rest = &rest[at + open.len()..];
                if let Some(end) = rest.find(close) {
                    let after = &rest[end..];
                    let notification = after
                        .find(NOTIFICATION_END)
                        .map_or(after, |at| &after[..at]);
                    if ends_its_task(notification) {
                        reported.push(rest[..end].to_string());
                    }
                }
            }
        });
    }
    // A wake due at a known time brings the client back by then, whatever else
    // is running: a task's notification can only bring it back sooner, and that
    // request cancels the timer. So the wake bounds the wait, not the task.
    // Measured on the 18-trial keep-warm check of 2026-11-18 on 2.0.12
    // (`10-20-42`): crack-7z-hash answered with a cracker still running and a
    // 1840 s wake set, the task capped the wait at four pings, and the wake came
    // 657 s after the last one to write 52,852 tokens again at the one-hour price.
    if wake_pending && wake_due.is_some() {
        return Some(Wait::Wake(wake_due));
    }
    let running: Vec<&String> = started.iter().filter(|id| !reported.contains(id)).collect();
    if running.is_empty() {
        return wake_pending.then_some(Wait::Wake(wake_due));
    }
    if running.iter().any(|id| !watches.contains_key(*id)) {
        return Some(Wait::Task);
    }
    // Only watches: the wait lasts as long as the longest of them lives. Any one
    // that did not say leaves it open, as does a pending wake here, which did
    // not say when it is due either.
    let until = running.iter().try_fold(Duration::ZERO, |longest, id| {
        watches[*id].map(|life: Duration| longest.max(life))
    });
    Some(Wait::Watch(until.filter(|_| !wake_pending)))
}

/// [`background_wait`] read from the request as the client wrote it, when
/// compression changed it on the way out; from `sent` when it did not, or when
/// `client` does not parse.
///
/// The ping repeats `sent`, because that is what the provider cached, but the
/// wait is a fact about the conversation, and compression may have cut the
/// lines it is read from. Cross-turn dedup folds a notification's repeated
/// system-reminder boilerplate, and its `<task-id>` line goes with it, so a
/// `[Monitor expired …]` that reaches the provider names no watch. Measured on
/// the 18-trial keep-warm check of 2026-11-17 on 2.0.12 (`21-19-08`):
/// train-fasttext and compile-compcert each answered after their watch's
/// expiry notice, the deduped notice ended nothing, and three pings each went
/// to a finished trial for the watch's ten minutes.
pub(crate) fn client_background_wait(client: Option<&[u8]>, sent: &Value) -> Option<Wait> {
    match client.and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok()) {
        Some(original) => background_wait(&original),
        None => background_wait(sent),
    }
}

/// Record every watch `text` starts, with the lifetime it states, if it does.
fn watch_lifetimes(text: &str, watches: &mut HashMap<String, Option<Duration>>) {
    for (at, _) in text.match_indices(WATCH_STARTED) {
        let rest = &text[at + WATCH_STARTED.len()..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if id.is_empty() {
            continue;
        }
        let clause = &rest[id.len()..];
        let clause = &clause[..clause.find(')').unwrap_or(clause.len())];
        let life = clause
            .find(WATCH_EXPIRES)
            .and_then(|at| duration_in(&clause[at + WATCH_EXPIRES.len()..]));
        watches.insert(id, life);
    }
}

/// The duration a text starts with: "10m", "90s", "1h".
pub(super) fn duration_in(text: &str) -> Option<Duration> {
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let amount: u64 = text[..digits].parse().ok()?;
    let seconds = match text[digits..].chars().next()? {
        's' => amount,
        'm' => amount.checked_mul(60)?,
        'h' => amount.checked_mul(3600)?,
        _ => return None,
    };
    Some(Duration::from_secs(seconds))
}

/// Whether a task notification, from its `<task-id>` on, reports the task's
/// end: a status, or a watch's expiry. A `Monitor` event does not. Anything
/// else still does, as every notification did before watches sent events.
fn ends_its_task(notification: &str) -> bool {
    notification.contains(NOTIFICATION_STATUS)
        || notification.contains(MONITOR_EXPIRED)
        || !MONITOR_EVENT
            .iter()
            .any(|marker| notification.contains(marker))
}

/// The delay in "Next wakeup scheduled for 09:59:00 (in 1202s)".
fn wake_delay(scheduled: &str) -> Option<Duration> {
    let (open, close) = WAKE_DELAY;
    let after = &scheduled[scheduled.find(open)? + open.len()..];
    after[..after.find(close)?]
        .parse()
        .ok()
        .map(Duration::from_secs)
}

/// The trimmed `prompt` of the last `ScheduleWakeup` call in `content` that
/// sets a wake.
fn wake_prompt_in(content: Option<&Value>) -> Option<String> {
    content?
        .as_array()?
        .iter()
        .filter(|block| {
            block.get("type").and_then(Value::as_str) == Some("tool_use")
                && block.get("name").and_then(Value::as_str) == Some("ScheduleWakeup")
        })
        .filter_map(|block| block.pointer("/input/prompt").and_then(Value::as_str))
        .map(str::trim)
        .rfind(|prompt| !prompt.is_empty())
        .map(str::to_string)
}

/// The texts a user message says itself: a plain string or its text blocks,
/// not what a tool result carries, whose text is under `content`.
fn user_texts(content: Option<&Value>) -> impl Iterator<Item = &str> {
    let (string, blocks) = match content {
        Some(Value::String(text)) => (Some(text.as_str()), None),
        Some(Value::Array(blocks)) => (None, Some(blocks)),
        _ => (None, None),
    };
    string.into_iter().chain(
        blocks
            .into_iter()
            .flatten()
            .filter_map(|block| block.get("text").and_then(Value::as_str)),
    )
}

/// Whether `content` has a `ScheduleWakeup` call that ends the loop.
fn wake_stopped(content: Option<&Value>) -> bool {
    content.and_then(Value::as_array).is_some_and(|blocks| {
        blocks.iter().any(|block| {
            block.get("type").and_then(Value::as_str) == Some("tool_use")
                && block.get("name").and_then(Value::as_str) == Some("ScheduleWakeup")
                && block.pointer("/input/stop").and_then(Value::as_bool) == Some(true)
        })
    })
}

/// Every task id that follows `marker` in `text`.
pub(super) fn ids_after(text: &str, marker: &str) -> Vec<String> {
    text.match_indices(marker)
        .map(|(at, _)| {
            text[at + marker.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect::<String>()
        })
        .filter(|id| !id.is_empty())
        .collect()
}

/// Call `each` on every text in a message's content: a plain string, a text
/// block, or the content of a tool result, however nested.
fn texts(content: Option<&Value>, each: &mut impl FnMut(&str)) {
    match content {
        Some(Value::String(text)) => each(text),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                texts(Some(block), each);
            }
        }
        Some(Value::Object(block)) => {
            texts(block.get("text"), each);
            texts(block.get("content"), each);
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "wait_tests.rs"]
mod tests;

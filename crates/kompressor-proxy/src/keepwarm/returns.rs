//! When clients come back, and whether one more ping is worth its price.
//!
//! Pure: counts in, a decision out. No clock and no configuration.
//!
//! A ping costs the prefix at the read price. It pays only if the client comes
//! back while that ping is what keeps the entry alive, and then it saves a
//! write less a read. So ping `k` is worth sending when the chance of a return
//! in the interval after it, plus what the later pings are worth if it does
//! not come, beats `read / (write - read)`: about 4% a ping at Claude Opus 5.5
//! prices, 2.6% where a lapse is re-written at the one-hour price.
//!
//! A fixed cap cannot know that. Measured on 30 days of Claude Code traffic to
//! 2026-12-24: 919 waits got a first ping. 503 came back within the first four
//! pings, and those saved about four times what every ping cost. Of the 317
//! that reached a fifth, six came back before the eleventh and none after it:
//! 295 waits ran all eleven for nothing, 71% of everything spent on pings.
//!
//! So the returns are counted. Every wait that is armed is watched until the
//! client's next request, whether or not its pings are still going, and filed
//! by how many pings were due before it came: a wait that stopped pinging
//! still says when its client came back, which is what keeps a ping that has
//! stopped being sent from never being tried again. A wait on a tool and a
//! wait on a background task are counted apart; they end differently.

use std::time::Duration;

/// How many pings into a wait the returns are counted for. A ping past this
/// has no evidence for or against it and is not sent while the rule is on:
/// 32 pings at the shipped interval is 2.4 hours.
pub(super) const TRACKED: usize = 32;

/// The weight of the assumption a ping starts with, in waits: that it is
/// worth twice its price. Eight waits that outlive ping `k` with no return
/// behind it are what it takes to stop sending it on that ping's own account.
const PRIOR_WAITS: f64 = 8.0;

/// What a wait is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitKind {
    /// A tool the client is running: the response stopped on `tool_use`.
    Tool,
    /// A background task, watch or wake of unknown due time, after `end_turn`.
    Background,
}

/// What a ping costs and what a bridged wait saves, in millionths of the
/// model's uncached input price per prefix token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Odds {
    /// A cache read: the price of one ping.
    pub(crate) read_ppm: u32,
    /// What the prefix is written again for if the entry lapses.
    pub(crate) write_ppm: u32,
}

impl Odds {
    /// The chance of a return a single ping must beat to pay for itself.
    fn break_even(self) -> f64 {
        let saved = f64::from(self.write_ppm.saturating_sub(self.read_ppm));
        if saved <= 0.0 {
            return 1.0;
        }
        (f64::from(self.read_ppm) / saved).min(1.0)
    }
}

/// How one kind of wait has ended, by ping.
#[derive(Clone, Debug, Default)]
struct Counts {
    /// `outlived[k]`: waits still open when ping `k + 1` was due.
    outlived: [u32; TRACKED],
    /// `returned[k]`: of those, the ones whose client came back before the
    /// ping after it was due.
    returned: [u32; TRACKED],
}

/// The returns seen so far, for both kinds of wait.
#[derive(Clone, Debug, Default)]
pub(super) struct Returns {
    tool: Counts,
    background: Counts,
}

impl Returns {
    fn counts(&self, kind: WaitKind) -> &Counts {
        match kind {
            WaitKind::Tool => &self.tool,
            WaitKind::Background => &self.background,
        }
    }

    /// File a wait that ended `after` its cached request started, pings being
    /// due every `interval`: `Some` when the client came back, `None` when it
    /// had not by the time the last tracked ping was long past.
    pub(super) fn record(&mut self, kind: WaitKind, interval: Duration, after: Option<Duration>) {
        if interval.is_zero() {
            return;
        }
        // The pings that were due before the client came back.
        let due = after.map_or(TRACKED + 1, |after| {
            (after.as_secs_f64() / interval.as_secs_f64()).floor() as usize
        });
        let counts = match kind {
            WaitKind::Tool => &mut self.tool,
            WaitKind::Background => &mut self.background,
        };
        for outlived in counts.outlived.iter_mut().take(due) {
            *outlived = outlived.saturating_add(1);
        }
        if (1..=TRACKED).contains(&due) {
            counts.returned[due - 1] = counts.returned[due - 1].saturating_add(1);
        }
    }

    /// The chance that a wait which has reached ping `ping` (from 1) ends
    /// before the next one is due.
    pub(super) fn chance(&self, kind: WaitKind, ping: u32, odds: Odds) -> f64 {
        let Some(index) = (ping as usize).checked_sub(1).filter(|i| *i < TRACKED) else {
            return 0.0;
        };
        let counts = self.counts(kind);
        let assumed = (2.0 * odds.break_even()).min(1.0);
        (f64::from(counts.returned[index]) + PRIOR_WAITS * assumed)
            / (f64::from(counts.outlived[index]) + PRIOR_WAITS)
    }

    /// Whether ping `ping` (from 1) of a wait that may send `max_pings` is
    /// worth sending: on its own account, or for the pings it leads to.
    ///
    /// Worked backwards from the last ping the wait may send. The value of a
    /// ping, per prefix token, is the saving if the client returns behind it,
    /// less its price, plus the value of the next ping if the client does not
    /// and that one is worth sending.
    pub(super) fn worth_sending(
        &self,
        kind: WaitKind,
        ping: u32,
        max_pings: u32,
        odds: Odds,
    ) -> bool {
        let last = max_pings.min(TRACKED as u32);
        if ping == 0 || ping > last {
            return false;
        }
        let price = f64::from(odds.read_ppm);
        let saved = f64::from(odds.write_ppm.saturating_sub(odds.read_ppm));
        let mut value = 0.0_f64;
        for at in (ping..=last).rev() {
            let chance = self.chance(kind, at, odds);
            value = chance * saved - price + (1.0 - chance) * value.max(0.0);
        }
        value > 0.0
    }
}

#[cfg(test)]
#[path = "returns_tests.rs"]
mod tests;

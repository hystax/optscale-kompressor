//! What was left uncompressed, and why.

use std::collections::{BTreeMap, HashMap};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::{MAX_ROWS, Timeline, share};
use crate::reader::text;
use crate::{StatsError, StatsReader};

// ----------------------------------------------------------- missed savings

/// Tokens left alone, by what kind of reason it was.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Skipped {
    /// Inside the provider's cached prefix. Rewriting these would cost more
    /// than it saved, so they are not a missed saving.
    pub frozen: i64,
    /// Protected by role or flag.
    pub protected: i64,
    /// A compressor looked and declined, or there is none for the type.
    pub declined: i64,
    /// Too short to try, or the saving was under the minimum.
    pub small: i64,
    /// Kept whole because the model had asked for it back, or read it again.
    pub kept: i64,
    pub other: i64,
}

impl Skipped {
    fn slot(&mut self, group: &str) -> &mut i64 {
        match group {
            "frozen" => &mut self.frozen,
            "protected" => &mut self.protected,
            "declined" => &mut self.declined,
            "small" => &mut self.small,
            "kept" => &mut self.kept,
            _ => &mut self.other,
        }
    }

    fn add(&mut self, skipped: &Skipped) {
        self.frozen += skipped.frozen;
        self.protected += skipped.protected;
        self.declined += skipped.declined;
        self.small += skipped.small;
        self.kept += skipped.kept;
        self.other += skipped.other;
    }

    /// What a better compressor or a looser setting could still reach.
    pub(super) fn reachable(&self) -> i64 {
        self.declined + self.small + self.kept
    }
}

/// Which field of [`Skipped`] a `skipped_by_reason` key counts under.
pub fn skip_group(reason: &str) -> &'static str {
    match reason {
        "protected:frozen" => "frozen",
        "retrieved_before" | "read_again" => "kept",
        r if r.starts_with("protected:") => "protected",
        r if r.starts_with("declined:") => "declined",
        r if r.starts_with("below_") => "small",
        _ => "other",
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedReason {
    pub reason: String,
    /// See [`skip_group`].
    pub group: String,
    pub messages: i64,
    /// Summed over every run. A client re-sends its history on each turn, so
    /// one message counts once per turn it was sent on.
    pub tokens: i64,
    /// The most any one run of each conversation left for this reason, added
    /// up: about what was distinct, and never more than `tokens`. Runs of no
    /// known conversation count in full.
    pub distinct_tokens: i64,
    /// `tokens` over the tokens the engine was shown, in the window and in
    /// each half of it.
    pub input_share: Option<f64>,
    pub first_half_share: Option<f64>,
    pub second_half_share: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedPoint {
    pub bucket_ms: i64,
    pub runs: u64,
    pub tokens_in: i64,
    pub saved: i64,
    pub skipped: Skipped,
    /// Reachable tokens over `tokens_in`.
    pub reachable_share: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedBuild {
    /// Empty when the run carried no context.
    pub build_version: String,
    pub first_ms: i64,
    pub last_ms: i64,
    pub runs: u64,
    pub tokens_in: i64,
    pub saved: i64,
    pub reduction: Option<f64>,
    pub skipped: Skipped,
    pub reachable_share: Option<f64>,
}

/// Tokens the engine was shown and left alone.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MissedReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub bucket_ms: i64,
    /// Runs that recorded their skip reasons, and runs that did not, which
    /// are in no other figure here.
    pub runs: u64,
    pub unrecorded: u64,
    pub tokens_in: i64,
    /// Engine credit, discarded rewrites excluded.
    pub saved: i64,
    pub reduction: Option<f64>,
    pub skipped: Skipped,
    pub reachable: i64,
    pub reachable_share: Option<f64>,
    /// `distinct_tokens` of the reachable reasons.
    pub reachable_distinct: i64,
    /// Where the window's two halves meet.
    pub half_ms: i64,
    /// Most distinct tokens first.
    pub reasons: Vec<MissedReason>,
    /// Oldest build first.
    pub builds: Vec<MissedBuild>,
    pub timeline: Vec<MissedPoint>,
    pub truncated: bool,
}

#[derive(Default)]
pub(super) struct ReasonAcc {
    pub(super) messages: i64,
    halves: [i64; 2],
    /// Tokens of runs with no conversation.
    loose: i64,
    /// Largest run by conversation.
    most: HashMap<u32, i64>,
}

/// Count one run's skip reasons, and return its tokens by kind of reason.
fn count_reasons(
    reasons: &mut BTreeMap<String, ReasonAcc>,
    messages: &BTreeMap<String, i64>,
    tokens: BTreeMap<String, i64>,
    half: usize,
    conversation: Option<u32>,
) -> Skipped {
    let mut skipped = Skipped::default();
    for (reason, count) in messages {
        match reasons.get_mut(reason) {
            Some(acc) => acc.messages += count,
            None => {
                reasons.entry(reason.clone()).or_default().messages = *count;
            }
        }
    }
    for (reason, count) in tokens {
        *skipped.slot(skip_group(&reason)) += count;
        let acc = reasons.entry(reason).or_default();
        acc.halves[half] += count;
        match conversation {
            None => acc.loose += count,
            Some(id) => {
                let most = acc.most.entry(id).or_default();
                *most = (*most).max(count);
            }
        }
    }
    skipped
}

/// The build's line, opened if this is its first run, widened to `time_ms`.
fn build_at<'a>(
    builds: &'a mut BTreeMap<String, MissedBuild>,
    build: &str,
    time_ms: i64,
) -> &'a mut MissedBuild {
    if !builds.contains_key(build) {
        builds.insert(
            build.to_string(),
            MissedBuild {
                build_version: build.to_string(),
                first_ms: time_ms,
                last_ms: time_ms,
                ..MissedBuild::default()
            },
        );
    }
    let build = builds.get_mut(build).expect("inserted above");
    build.first_ms = build.first_ms.min(time_ms);
    build.last_ms = build.last_ms.max(time_ms);
    build
}

fn list_reasons(
    reasons: BTreeMap<String, ReasonAcc>,
    tokens_in: i64,
    shown: [i64; 2],
) -> Vec<MissedReason> {
    let of = |part: i64, whole: i64| share(part as f64, whole as f64);
    reasons
        .into_iter()
        .map(|(reason, acc)| {
            let tokens = acc.halves[0] + acc.halves[1];
            MissedReason {
                group: skip_group(&reason).to_string(),
                reason,
                messages: acc.messages,
                tokens,
                distinct_tokens: acc.loose + acc.most.values().sum::<i64>(),
                input_share: of(tokens, tokens_in),
                first_half_share: of(acc.halves[0], shown[0]),
                second_half_share: of(acc.halves[1], shown[1]),
            }
        })
        .collect()
}

impl MissedReport {
    /// The shares and lists that need the whole window read.
    fn finish(
        &mut self,
        reasons: BTreeMap<String, ReasonAcc>,
        builds: Vec<MissedBuild>,
        shown: [i64; 2],
    ) {
        let of = |part: i64, whole: i64| share(part as f64, whole as f64);
        self.reduction = of(self.saved, self.tokens_in);
        self.reachable = self.skipped.reachable();
        self.reachable_share = of(self.reachable, self.tokens_in);
        self.reasons = list_reasons(reasons, self.tokens_in, shown);
        self.reachable_distinct = self
            .reasons
            .iter()
            .filter(|r| matches!(r.group.as_str(), "declined" | "small" | "kept"))
            .map(|r| r.distinct_tokens)
            .sum();
        // Stable, so equal reasons stay in name order.
        self.reasons
            .sort_by_key(|r| std::cmp::Reverse((r.distinct_tokens, r.messages)));
        self.builds = builds;
        for build in &mut self.builds {
            build.reduction = of(build.saved, build.tokens_in);
            build.reachable_share = of(build.skipped.reachable(), build.tokens_in);
        }
        self.builds.sort_by_key(|build| build.first_ms);
    }
}

impl StatsReader {
    /// Tokens the engine left alone for `tenant` over `[from_ms, to_ms)`.
    pub fn missed_savings(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<MissedReport, StatsError> {
        let mut report = MissedReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            half_ms: from_ms + (to_ms - from_ms) / 2,
            ..MissedReport::default()
        };
        // The unary plus keeps the lookup on the request-id index: without
        // planner statistics SQLite may otherwise walk the tenant's rows.
        let mut stmt = self.conn.prepare_cached(
            "SELECT o.time_ms, o.tokens_in, o.tokens_out, o.outcome,
                    o.skipped_by_reason, o.skipped_tokens_by_reason,
                    (SELECT p.conversation FROM proxy_requests p
                      WHERE p.request_id = o.request_id AND +p.tenant = o.tenant
                        AND +p.conversation IS NOT NULL
                      ORDER BY p.id LIMIT 1),
                    x.context
               FROM optimization_events o
               LEFT JOIN request_context x
                 ON x.tenant = o.tenant AND x.request_id = o.request_id
              WHERE o.tenant = ?1 AND o.time_ms >= ?2 AND o.time_ms < ?3
              ORDER BY o.time_ms DESC, o.id DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![tenant, from_ms, to_ms, (MAX_ROWS + 1) as i64])?;

        let mut timeline: Timeline<MissedPoint> = Timeline::new(from_ms, to_ms);
        let mut reasons: BTreeMap<String, ReasonAcc> = BTreeMap::new();
        let mut builds: BTreeMap<String, MissedBuild> = BTreeMap::new();
        let mut shown = [0i64; 2];
        let mut conversations: HashMap<String, u32> = HashMap::new();
        // A run's context is kilobytes and the same for the whole run.
        let mut contexts: HashMap<String, String> = HashMap::new();
        let mut read = 0;
        while let Some(row) = rows.next()? {
            read += 1;
            if read > MAX_ROWS {
                report.truncated = true;
                break;
            }
            let parse = |at: usize| -> Result<Option<BTreeMap<String, i64>>, StatsError> {
                let json = text(row, at)?;
                Ok(json.and_then(|json| serde_json::from_str(json).ok()))
            };
            let Some(tokens) = parse(5)? else {
                report.unrecorded += 1;
                continue;
            };
            let messages = parse(4)?.unwrap_or_default();
            let time_ms: i64 = row.get(0)?;
            let (tokens_in, tokens_out): (i64, i64) = (row.get(1)?, row.get(2)?);
            let discarded = text(row, 3)? == Some("discarded");
            let saved = if discarded { 0 } else { tokens_in - tokens_out };
            let half = usize::from(time_ms >= report.half_ms);
            shown[half] += tokens_in;
            let conversation = text(row, 6)?.map(|id| {
                let next = conversations.len() as u32;
                match conversations.get(id) {
                    Some(known) => *known,
                    None => *conversations.entry(id.to_string()).or_insert(next),
                }
            });

            let skipped = count_reasons(&mut reasons, &messages, tokens, half, conversation);

            let build = match text(row, 7)? {
                None => "",
                Some(context) => {
                    if !contexts.contains_key(context) {
                        contexts.insert(context.to_string(), build_of(context));
                    }
                    contexts[context].as_str()
                }
            };
            let build = build_at(&mut builds, build, time_ms);
            let point = timeline.at(time_ms);
            for (runs, seen, credit, sum) in [
                (
                    &mut build.runs,
                    &mut build.tokens_in,
                    &mut build.saved,
                    &mut build.skipped,
                ),
                (
                    &mut point.runs,
                    &mut point.tokens_in,
                    &mut point.saved,
                    &mut point.skipped,
                ),
                (
                    &mut report.runs,
                    &mut report.tokens_in,
                    &mut report.saved,
                    &mut report.skipped,
                ),
            ] {
                *runs += 1;
                *seen += tokens_in;
                *credit += saved;
                sum.add(&skipped);
            }
        }

        report.finish(reasons, builds.into_values().collect(), shown);
        let of = |part: i64, whole: i64| share(part as f64, whole as f64);
        report.bucket_ms = timeline.bucket_ms;
        report.timeline = timeline
            .finish()
            .into_iter()
            .map(|(bucket_ms, point)| MissedPoint {
                bucket_ms,
                reachable_share: of(point.skipped.reachable(), point.tokens_in),
                ..point
            })
            .collect();
        Ok(report)
    }
}

/// The build a run context names, empty where it names none.
fn build_of(context: &str) -> String {
    #[derive(Deserialize)]
    struct Build {
        #[serde(default)]
        build_version: String,
    }
    serde_json::from_str::<Build>(context)
        .map(|context| context.build_version)
        .unwrap_or_default()
}

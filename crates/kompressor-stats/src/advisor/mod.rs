//! Which of the opt-in settings would pay on this traffic.
//!
//! Every setting that edits what a client sent — pinned tool order, kept beta
//! tokens, a cache key, schema compaction, recompaction on a lapsed cache, the
//! read decisions, reasoning elision — ships off, and each is for a client the
//! statistics have shown to need it. The prefix report holds that evidence and
//! leaves the reader to work out what it means. This is the working out: one
//! [`Advice`] per setting, with a verdict, the figures behind it, and the bar
//! they were held against.
//!
//! # Reading it honestly
//!
//! - **A verdict is a threshold applied to an estimate.** The thresholds are
//!   the ones the design proposed, not measured optima, and each [`Advice`]
//!   carries its own so nobody has to take the verdict on trust.
//! - **Estimated savings are ceilings.** A loss put down to a segment is
//!   counted as fully recovered by the setting for that segment; real
//!   recovery is that or less.
//! - **Cost is input-equivalent tokens**, as on the Cache page, so a share is
//!   a share of what the input side of the bill came to.
//! - **Too little traffic is its own verdict.** Below [`MIN_COMPARED`]
//!   compared requests nothing is recommended either way.
//! - Sizes measured without acting — what compaction *would* remove, what a
//!   recompaction *would* rewrite — are recorded on every request by builds
//!   that carry this report. Older rows read as zero, which understates.

mod cache;

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::StatsError;
use crate::cache::Cause;
use crate::prefix::{MANY_TOOLS, PrefixReport};
use crate::reader::{StatsReader, ratio};

use self::cache::{cache_key, compaction, for_drift, recompaction};

pub use cache::{
    COMPACT_SHARE, DRIFT_SHARE, KEY_GAP, KEY_REQUESTS, LAPSE_SHARE, LAPSED_TURNS, MIN_COMPARED,
    PREDICT_PRECISION, PREDICT_SAMPLES,
};

/// The read decisions are worth it when the reads they would rewrite are this
/// share of the conversation text on lapsed turns, over at least this many.
pub const READS_SHARE: f64 = 0.20;
/// A model is worth naming for reasoning elision when re-sent reasoning is
/// this share of its requests, over at least this many.
pub const REASONING_SHARE: f64 = 0.05;
pub const MODEL_REQUESTS: u64 = 50;
/// Deferral is worth building when this share of Anthropic requests carry a
/// long tool list with none deferred.
pub const UNDEFERRED_SHARE: f64 = 0.10;
/// Bytes of request JSON per token, for sizing what was measured in bytes.
const BYTES_PER_TOKEN: f64 = 4.0;

/// What to do about one setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The evidence clears the bar: turning it on should pay.
    TurnOn,
    /// The evidence is in and does not clear the bar.
    NotWorthIt,
    /// Not enough traffic of the kind this setting acts on to say.
    NotEnoughData,
}

/// One figure behind a verdict.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fact {
    pub label: String,
    pub value: f64,
    /// `requests`, `turns`, `tokens`, `bytes`, `share`, `seconds` or `count`.
    pub unit: String,
}

fn fact(label: &str, value: f64, unit: &str) -> Fact {
    Fact {
        label: label.to_string(),
        value,
        unit: unit.to_string(),
    }
}

/// The advice for one setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Advice {
    /// The configuration key, as written under `[proxy]`.
    pub setting: String,
    pub title: String,
    pub verdict: Verdict,
    /// The value to set, when the verdict is to turn it on.
    pub value: Option<String>,
    /// Whether it is on in this deployment now. Filled in by the server,
    /// which knows the configuration; `None` from the bare report.
    pub enabled: Option<bool>,
    /// False for a setting that does not exist yet: the advice is then about
    /// whether it would be worth building.
    pub built: bool,
    /// The figure the verdict rests on, and the bar it was held against.
    pub measure: Option<f64>,
    pub threshold: f64,
    /// What `measure` is a share of.
    pub basis: String,
    /// A ceiling on what it would save, in input-equivalent tokens over the
    /// window. `None` where no honest figure can be put on it.
    pub saving: Option<f64>,
    /// The verdict in a sentence.
    pub why: String,
    pub facts: Vec<Fact>,
}

/// What the settings that are on have done in the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Effects {
    /// Client tool reorders pinned back before they went upstream.
    pub tool_orders_put_back: u64,
    /// Requests whose dropped beta tokens were sent all the same.
    pub betas_put_back: u64,
    pub recompactions_observed: u64,
    pub recompactions_predicted: u64,
    pub predictions_wrong: u64,
    /// Reads rewritten across the recompacted conversations' ledgers.
    pub reads_rewritten: u64,
    pub tools_compacted_bytes: u64,
    pub reasoning_elided_bytes: u64,
}

/// Everything the advisor shows, for one tenant and one window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdvisorReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    /// False when the database holds no prefix observations at all.
    pub available: bool,
    pub requests: u64,
    pub observed: u64,
    pub compared: u64,
    /// What the input side of the client requests cost, in input-equivalent
    /// tokens: the base the cost shares are shares of.
    pub input_cost: f64,
    pub truncated: bool,
    pub advice: Vec<Advice>,
    pub effects: Effects,
}

impl AdvisorReport {
    /// Record whether `setting` is on in the deployment this report is for.
    pub fn mark_enabled(&mut self, setting: &str, enabled: bool) {
        if let Some(advice) = self.advice.iter_mut().find(|a| a.setting == setting) {
            advice.enabled = Some(enabled);
        }
    }
}

/// What the rows say beyond what the prefix report already adds up.
#[derive(Default)]
struct Sums {
    /// OpenAI requests by whether the client named a cache key: requests,
    /// prompt tokens, tokens read from cache.
    keyed: (u64, i64, i64),
    unkeyed: (u64, i64, i64),
    /// Over requests not being compacted.
    compactable_bytes: u64,
    uncompacted_tools_bytes: u64,
    uncompacted_requests: u64,
    /// Over turns that lost their prefix to expiry.
    lapsed_turns: u64,
    lapsed_text_bytes: u64,
    lapsed_stale: u64,
    lapsed_superseded: u64,
    lapsed_quiet: u64,
}

fn advice(setting: &str, title: &str, threshold: f64, basis: &str) -> Advice {
    Advice {
        setting: setting.to_string(),
        title: title.to_string(),
        verdict: Verdict::NotEnoughData,
        value: None,
        enabled: None,
        built: true,
        measure: None,
        threshold,
        basis: basis.to_string(),
        saving: None,
        why: String::new(),
        facts: Vec::new(),
    }
}

fn percent(share: f64) -> String {
    format!("{:.1}%", share * 100.0)
}

impl StatsReader {
    /// The advisor report for `tenant` over `[from_ms, to_ms)`.
    pub fn advisor(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<AdvisorReport, StatsError> {
        // Everything here comes from the rows the prefix report reads. Asking
        // for that report, the cache report and the losses one after another
        // read the window's requests three times and its observations twice.
        let _snapshot = self.conn.unchecked_transaction()?;
        let (prefix, source) = self.prefix_with_rows(tenant, from_ms, to_ms)?;
        let mut report = AdvisorReport {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            available: prefix.available,
            requests: prefix.requests,
            observed: prefix.observed,
            compared: prefix.compared,
            input_cost: 0.0,
            truncated: prefix.truncated,
            advice: Vec::new(),
            effects: Effects::default(),
        };
        let Some(source) = source else {
            return Ok(report);
        };
        let cache = source.cache.report(tenant, from_ms, to_ms, 0, None);
        let input_cost = cache.clients.cost;
        report.input_cost = input_cost;
        report.truncated |= cache.truncated;

        let mut lapse_cost = 0.0;
        let mut lapse_tokens = 0i64;
        let mut lapses = 0u64;
        let mut lapsed: HashSet<&str> = HashSet::new();
        // Client turns only. A keep-warm ping that arrives late and finds the
        // prefix gone writes it again, and the turn after it reads warm, so
        // there is nothing for recompaction to act on -- and the cost it is
        // set against below is the clients' alone. Counted, a deployment's
        // late pings carried this setting over its bar on expiries it could
        // do nothing about.
        for loss in source
            .losses
            .iter()
            .filter(|loss| loss.cause == Cause::TtlExpiry && !loss.keep_warm)
        {
            lapses += 1;
            lapse_cost += loss.cost;
            lapse_tokens += loss.lost_tokens;
            lapsed.insert(loss.request_id.as_str());
        }

        let mut sums = Sums::default();
        for row in &source.observed {
            let seen = &row.observation;
            if let (Some(keyed), Some(read)) = (seen.client_cache_key, row.read) {
                let side = if keyed {
                    &mut sums.keyed
                } else {
                    &mut sums.unkeyed
                };
                side.0 += 1;
                side.1 += row.prompt;
                side.2 += read;
            }
            if seen.tools_compacted_bytes == 0 && seen.tools_count > 0 {
                sums.uncompacted_requests += 1;
                sums.compactable_bytes += u64::from(seen.tools_compactable_bytes);
                sums.uncompacted_tools_bytes += u64::from(seen.tools_bytes);
            }
            if lapsed.contains(row.request_id.as_str()) {
                sums.lapsed_turns += 1;
                sums.lapsed_text_bytes += u64::from(seen.text_bytes);
                sums.lapsed_stale += u64::from(seen.stale_read_bytes);
                sums.lapsed_superseded += u64::from(seen.superseded_read_bytes);
                sums.lapsed_quiet += u64::from(seen.quiet_read_bytes);
            }
        }

        report.advice = vec![
            for_drift(
                "tools_order",
                "Pin the tool order",
                "pinned",
                "tool_order",
                &prefix,
                input_cost,
            ),
            for_drift(
                "sticky_beta",
                "Keep beta tokens",
                "true",
                "beta",
                &prefix,
                input_cost,
            ),
            cache_key(&sums),
            compaction(&sums),
            recompaction(&prefix, lapses, lapse_tokens, lapse_cost, input_cost),
            read_decisions(&sums),
            reasoning(&prefix),
            deferral(&prefix),
        ];

        let turns = |segment: &str| {
            prefix
                .drift
                .iter()
                .find(|row| row.segment == segment)
                .map_or(0, |row| row.repaired_turns)
        };
        report.effects = Effects {
            tool_orders_put_back: turns("tool_order"),
            betas_put_back: turns("beta"),
            recompactions_observed: prefix.recompactions.observed,
            recompactions_predicted: prefix.recompactions.predicted,
            predictions_wrong: prefix.recompactions.predicted_wrong,
            reads_rewritten: prefix.recompactions.stale_reads,
            tools_compacted_bytes: prefix
                .composition
                .iter()
                .map(|model| model.tools_compacted_bytes)
                .sum(),
            reasoning_elided_bytes: prefix
                .composition
                .iter()
                .map(|model| model.reasoning_elided_bytes)
                .sum(),
        };
        Ok(report)
    }
}

fn read_decisions(sums: &Sums) -> Advice {
    let mut out = advice(
        "superseded_reads, matured_reads",
        "Rewrite finished file reads on a recompacted turn",
        READS_SHARE,
        "of conversation text on lapsed turns",
    );
    let text = sums.lapsed_text_bytes as i64;
    let stale = ratio(sums.lapsed_stale as i64, text);
    let superseded = ratio(sums.lapsed_superseded as i64, text);
    let quiet = ratio(sums.lapsed_quiet as i64, text);
    out.facts = vec![
        fact(
            "turns that lost their prefix to expiry",
            sums.lapsed_turns as f64,
            "turns",
        ),
        fact("reads a later edit invalidated", stale, "share"),
        fact("reads a later read contains", superseded, "share"),
        fact("reads left alone long enough", quiet, "share"),
    ];
    if sums.lapsed_turns < LAPSED_TURNS {
        out.why = format!(
            "Only {} observed turns lost their prefix to expiry; {LAPSED_TURNS} are needed.",
            sums.lapsed_turns
        );
        return out;
    }
    // Stale reads go with recompaction itself; these two settings add the rest.
    let share = superseded + quiet;
    out.measure = Some(share);
    // What those reads would cost to write again on the lapsed turns.
    out.saving = Some((sums.lapsed_superseded + sums.lapsed_quiet) as f64 / BYTES_PER_TOKEN);
    if share >= READS_SHARE {
        out.verdict = Verdict::TurnOn;
        let mut keys = Vec::new();
        if superseded >= READS_SHARE / 4.0 {
            keys.push("superseded_reads = true");
        }
        if quiet >= READS_SHARE / 4.0 {
            keys.push("matured_reads = true");
        }
        out.value = Some(keys.join(", "));
        out.why = format!(
            "On lapsed turns {} of the conversation text is a read a later read contains and {} \
             a read left alone. Both act only with cold_recompact on.",
            percent(superseded),
            percent(quiet)
        );
    } else {
        out.verdict = Verdict::NotWorthIt;
        out.why = format!(
            "On lapsed turns such reads are {} of the conversation text, under the {} bar.",
            percent(share),
            percent(READS_SHARE)
        );
    }
    out
}

fn reasoning(prefix: &PrefixReport) -> Advice {
    let mut out = advice(
        "reasoning_elide_models",
        "Elide earlier-turn reasoning (OpenAI Chat)",
        REASONING_SHARE,
        "of request bytes re-sent as reasoning",
    );
    let chat: Vec<_> = prefix
        .composition
        .iter()
        .filter(|model| model.api_family == "openai_chat")
        .collect();
    let requests: u64 = chat.iter().map(|model| model.requests).sum();
    let mut shares: BTreeMap<&str, f64> = BTreeMap::new();
    for model in chat.iter().filter(|model| model.requests >= MODEL_REQUESTS) {
        shares.insert(model.model.as_str(), model.reasoning_share);
    }
    out.facts = shares
        .iter()
        .map(|(model, share)| fact(&format!("reasoning in {model} requests"), *share, "share"))
        .collect();
    out.facts.insert(
        0,
        fact("OpenAI Chat requests observed", requests as f64, "requests"),
    );
    if shares.is_empty() {
        out.why =
            format!("No OpenAI Chat model has {MODEL_REQUESTS} observed requests in this window.");
        return out;
    }
    let named: Vec<&str> = shares
        .iter()
        .filter(|(_, share)| **share >= REASONING_SHARE)
        .map(|(model, _)| *model)
        .collect();
    out.measure = shares.values().copied().reduce(f64::max);
    if named.is_empty() {
        out.verdict = Verdict::NotWorthIt;
        out.why = format!(
            "No model re-sends reasoning worth {} of its requests.",
            percent(REASONING_SHARE)
        );
    } else {
        out.verdict = Verdict::TurnOn;
        out.value = Some(format!("[\"{}\"]", named.join("\", \"")));
        out.why = "These models re-send plain-text reasoning at this share of their requests. \
                   Check each provider's handling of earlier reasoning against a live request \
                   first; eliding rewrites the finished turn once per user turn."
            .to_string();
    }
    out
}

fn deferral(prefix: &PrefixReport) -> Advice {
    let mut out = advice(
        "tool deferral",
        "Defer tool definitions (Anthropic)",
        UNDEFERRED_SHARE,
        "of Anthropic requests with a long tool list and none deferred",
    );
    out.built = false;
    let anthropic: Vec<_> = prefix
        .composition
        .iter()
        .filter(|model| model.api_family == "anthropic_messages")
        .collect();
    let requests: u64 = anthropic.iter().map(|model| model.requests).sum();
    let undeferred: u64 = anthropic
        .iter()
        .map(|model| model.undeferred_requests)
        .sum();
    let bytes: u64 = anthropic
        .iter()
        .map(|model| model.undeferred_tools_bytes)
        .sum();
    out.facts = vec![
        fact("Anthropic requests observed", requests as f64, "requests"),
        fact(
            &format!("with {MANY_TOOLS} or more tools and none deferred"),
            undeferred as f64,
            "requests",
        ),
        fact("tool-definition bytes those carried", bytes as f64, "bytes"),
    ];
    if requests < MIN_COMPARED {
        out.why =
            format!("Only {requests} Anthropic requests observed; {MIN_COMPARED} are needed.");
        return out;
    }
    let share = ratio(undeferred as i64, requests as i64);
    out.measure = Some(share);
    if share >= UNDEFERRED_SHARE {
        out.verdict = Verdict::TurnOn;
        out.why = format!(
            "{} of Anthropic requests carry a long tool list whole. Deferral is not built: \
             this is the case for building it, after a probe of the live API.",
            percent(share)
        );
    } else {
        out.verdict = Verdict::NotWorthIt;
        out.why = format!(
            "{} of Anthropic requests carry a long tool list whole, under the {} bar: the \
             clients seen here defer their own tools or have few.",
            percent(share),
            percent(UNDEFERRED_SHARE)
        );
    }
    out
}

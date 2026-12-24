//! Advice about the cached prefix.

use super::{Advice, BYTES_PER_TOKEN, Sums, Verdict, advice, fact, percent};
use crate::prefix::{ColdScore, PrefixReport};
use crate::reader::ratio;

/// Compared requests below which no verdict is given.
pub const MIN_COMPARED: u64 = 100;
/// A drift is worth a setting when the losses put down to it reach this share
/// of input cost.
pub const DRIFT_SHARE: f64 = 0.01;
/// Compaction is worth turning on when it would remove this share of the tool
/// definitions.
pub const COMPACT_SHARE: f64 = 0.03;
/// Lapses are worth recompacting on when they cost this share of input cost.
pub const LAPSE_SHARE: f64 = 0.01;
/// The precision a margin must show before prediction is recommended, and the
/// predictions it must show it on.
pub const PREDICT_PRECISION: f64 = 0.995;
pub const PREDICT_SAMPLES: u64 = 20;
pub const LAPSED_TURNS: u64 = 10;
/// A cache key is worth adding when unkeyed requests read this much less of
/// their prompt from cache than keyed ones.
pub const KEY_GAP: f64 = 0.05;
pub const KEY_REQUESTS: u64 = 50;

/// A cache read's price beside fresh input, where a figure has to be put on
/// tokens moved from one to the other. The reports price by model; an
/// estimate that is already a ceiling does not need to.
const READ_RATE: f64 = 0.1;

/// The advice for a setting that answers one segment's client drift.
pub(super) fn for_drift(
    setting: &str,
    title: &str,
    value: &str,
    segment: &str,
    prefix: &PrefixReport,
    input_cost: f64,
) -> Advice {
    let mut out = advice(setting, title, DRIFT_SHARE, "of input cost");
    let row = prefix.drift.iter().find(|row| row.segment == segment);
    let (turns, repaired, losses, tokens, cost) = row.map_or((0, 0, 0, 0, 0.0), |row| {
        (
            row.client_turns,
            row.repaired_turns,
            row.client_losses,
            row.client_lost_tokens,
            row.client_cost,
        )
    });
    out.facts = vec![
        fact(
            "requests on which the client changed it",
            turns as f64,
            "turns",
        ),
        fact("of those, put back by the proxy", repaired as f64, "turns"),
        fact("cache losses put down to it", losses as f64, "count"),
        fact("tokens not read back", tokens as f64, "tokens"),
        fact("what those losses cost", cost, "tokens"),
    ];
    if prefix.compared < MIN_COMPARED {
        out.why = format!(
            "Only {} requests could be compared with the one before; {MIN_COMPARED} are needed.",
            prefix.compared
        );
        return out;
    }
    let share = if input_cost > 0.0 {
        cost / input_cost
    } else {
        0.0
    };
    out.measure = Some(share);
    out.saving = Some(cost);
    if share >= DRIFT_SHARE {
        out.verdict = Verdict::TurnOn;
        out.value = Some(value.to_string());
        out.why = format!(
            "Losses put down to this drift come to {} of input cost, over the {} bar.",
            percent(share),
            percent(DRIFT_SHARE)
        );
    } else {
        out.verdict = Verdict::NotWorthIt;
        out.why = if turns == 0 {
            "No client changed it between turns in this window.".to_string()
        } else {
            format!(
                "The client changed it on {turns} requests, but the losses put down to that \
                 come to {} of input cost, under the {} bar.",
                percent(share),
                percent(DRIFT_SHARE)
            )
        };
    }
    out
}

/// The smallest margin at which enough predictions were made and nearly all
/// were right.
fn best_margin(cold: &[ColdScore]) -> Option<&ColdScore> {
    cold.iter()
        .filter(|score| {
            score.asked
                && score.api_family == "anthropic_messages"
                && score.predicted >= PREDICT_SAMPLES
                && score.precision >= PREDICT_PRECISION
        })
        .min_by_key(|score| score.margin_s)
}

pub(super) fn cache_key(sums: &Sums) -> Advice {
    let mut out = advice(
        "prompt_cache_key",
        "Name the cache route (OpenAI)",
        KEY_GAP,
        "less of the prompt read from cache than keyed requests",
    );
    let (keyed, keyed_prompt, keyed_read) = sums.keyed;
    let (unkeyed, unkeyed_prompt, unkeyed_read) = sums.unkeyed;
    let keyed_rate = ratio(keyed_read, keyed_prompt);
    let unkeyed_rate = ratio(unkeyed_read, unkeyed_prompt);
    out.facts = vec![
        fact("requests that named a key", keyed as f64, "requests"),
        fact("their prompt read from cache", keyed_rate, "share"),
        fact("requests that named none", unkeyed as f64, "requests"),
        fact("their prompt read from cache", unkeyed_rate, "share"),
    ];
    if unkeyed < KEY_REQUESTS {
        out.why = if unkeyed == 0 && keyed > 0 {
            out.verdict = Verdict::NotWorthIt;
            "Every OpenAI request in this window named its own key.".to_string()
        } else {
            format!("Only {unkeyed} OpenAI requests named no key; {KEY_REQUESTS} are needed.")
        };
        return out;
    }
    if keyed < KEY_REQUESTS {
        out.why = format!(
            "{unkeyed} requests named no key, but only {keyed} named one, so there is \
             nothing to compare their cache reads with."
        );
        return out;
    }
    let gap = keyed_rate - unkeyed_rate;
    out.measure = Some(gap);
    if gap >= KEY_GAP {
        out.verdict = Verdict::TurnOn;
        out.value = Some("conversation".to_string());
        // The tokens that would move from fresh input to a cache read, were
        // unkeyed traffic read back at the keyed rate.
        out.saving = Some(gap * unkeyed_prompt as f64 * (1.0 - READ_RATE));
        out.why = format!(
            "Requests with no key read {} of their prompt from cache against {} for keyed ones.",
            percent(unkeyed_rate),
            percent(keyed_rate)
        );
    } else {
        out.verdict = Verdict::NotWorthIt;
        out.why = format!(
            "Requests with no key read {} of their prompt from cache, within {} of keyed ones.",
            percent(unkeyed_rate),
            percent(KEY_GAP)
        );
    }
    out
}

pub(super) fn compaction(sums: &Sums) -> Advice {
    let mut out = advice(
        "tools_compact",
        "Compact tool schemas",
        COMPACT_SHARE,
        "of tool-definition bytes",
    );
    out.facts = vec![
        fact(
            "requests with tools, not compacted",
            sums.uncompacted_requests as f64,
            "requests",
        ),
        fact(
            "tool-definition bytes they carried",
            sums.uncompacted_tools_bytes as f64,
            "bytes",
        ),
        fact(
            "bytes compaction would remove",
            sums.compactable_bytes as f64,
            "bytes",
        ),
    ];
    if sums.uncompacted_requests < MIN_COMPARED {
        out.why = format!(
            "Only {} requests carried tools without compaction; {MIN_COMPARED} are needed.",
            sums.uncompacted_requests
        );
        return out;
    }
    let share = ratio(
        sums.compactable_bytes as i64,
        sums.uncompacted_tools_bytes as i64,
    );
    out.measure = Some(share);
    // Priced as a cache read: the tool block is cached after the first turn.
    out.saving = Some(sums.compactable_bytes as f64 / BYTES_PER_TOKEN * READ_RATE);
    if share >= COMPACT_SHARE {
        out.verdict = Verdict::TurnOn;
        out.value = Some("true".to_string());
        out.why = format!(
            "Schema bookkeeping is {} of the tool definitions, over the {} bar.",
            percent(share),
            percent(COMPACT_SHARE)
        );
    } else {
        out.verdict = Verdict::NotWorthIt;
        out.why = format!(
            "Schema bookkeeping is {} of the tool definitions, under the {} bar.",
            percent(share),
            percent(COMPACT_SHARE)
        );
    }
    out
}

pub(super) fn recompaction(
    prefix: &PrefixReport,
    lapses: u64,
    lapse_tokens: i64,
    lapse_cost: f64,
    input_cost: f64,
) -> Advice {
    let mut out = advice(
        "cold_recompact",
        "Recompact on a lapsed cache",
        LAPSE_SHARE,
        "of input cost lost to expiry",
    );
    let margin = best_margin(&prefix.cold);
    out.facts = vec![
        fact(
            "turns that lost their prefix to expiry",
            lapses as f64,
            "turns",
        ),
        fact("tokens written again", lapse_tokens as f64, "tokens"),
        fact("what those rewrites cost", lapse_cost, "tokens"),
    ];
    if let Some(score) = margin {
        out.facts.extend([
            fact(
                "margin at which prediction held",
                f64::from(score.margin_s),
                "seconds",
            ),
            fact(
                "predictions at that margin",
                score.predicted as f64,
                "count",
            ),
            fact("their precision", score.precision, "share"),
        ]);
    }
    if prefix.compared < MIN_COMPARED {
        out.why = format!(
            "Only {} requests could be compared with the one before; {MIN_COMPARED} are needed.",
            prefix.compared
        );
        return out;
    }
    let share = if input_cost > 0.0 {
        lapse_cost / input_cost
    } else {
        0.0
    };
    out.measure = Some(share);
    if share < LAPSE_SHARE {
        out.verdict = Verdict::NotWorthIt;
        out.why = format!(
            "Expiry cost {} of input cost, under the {} bar: there are too few lapses to act on.",
            percent(share),
            percent(LAPSE_SHARE)
        );
        return out;
    }
    out.verdict = Verdict::TurnOn;
    // No saving is named: a lapsed turn is written again whatever is sent, so
    // what recompaction saves is what it removes from that write and from the
    // reads after it, and the lapse cost is only what is at stake.
    match margin {
        Some(score) => {
            out.value = Some(format!(
                "predicted, cold_recompact_margin = \"{}s\"",
                score.margin_s
            ));
            out.why = format!(
                "Expiry cost {} of input cost, and {} of {} lapses predicted at a {} s margin \
                 were real. Needs frozen_prefix = \"first_seen\".",
                percent(share),
                score.confirmed,
                score.predicted,
                score.margin_s
            );
        }
        None => {
            out.value = Some("observed".to_string());
            out.why = format!(
                "Expiry cost {} of input cost. No margin has yet shown {} precision over \
                 {PREDICT_SAMPLES} predictions, so act on the provider's own answer only. \
                 Needs frozen_prefix = \"first_seen\".",
                percent(share),
                percent(PREDICT_PRECISION)
            );
        }
    }
    out
}

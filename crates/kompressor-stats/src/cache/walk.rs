//! Walking the requests of each conversation in order.

use std::collections::{BTreeMap, HashMap};

use super::report::{
    CachePoint, CacheReport, CacheTokens, ConversationCache, GapBucket, KeepWarm, Losses,
    ModelCache,
};
use super::{
    Cause, GAP_BUCKETS, LONG_TTL_MS, MAX_TURNS, Rates, SHORT_TTL_MS, Turn, TurnKind, is_anthropic,
    min_loss_tokens, rates,
};
use crate::live::bucket_for;

/// One `proxy_requests` row, as the walk needs it.
#[derive(Clone, Debug)]
pub(super) struct Row {
    pub(super) time_ms: i64,
    pub(super) request_id: String,
    pub(super) api_family: String,
    pub(super) model: Option<String>,
    pub(super) status: Option<i64>,
    pub(super) prompt: Option<i64>,
    pub(super) completion: Option<i64>,
    pub(super) read: Option<i64>,
    pub(super) write: Option<i64>,
    pub(super) write_1h: Option<i64>,
    pub(super) conversation: Option<String>,
    pub(super) keep_warm: bool,
    pub(super) duration_ms: f64,
    pub(super) error: Option<String>,
    pub(super) messages: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Usage {
    pub(super) uncached: i64,
    pub(super) read: i64,
    pub(super) write_5m: i64,
    pub(super) write_1h: i64,
}

impl Usage {
    pub(crate) fn input(self) -> i64 {
        self.uncached + self.read + self.write_5m + self.write_1h
    }

    pub(crate) fn cost(self, rates: Rates) -> f64 {
        self.uncached as f64
            + self.read as f64 * rates.read
            + self.write_5m as f64 * rates.write_5m
            + self.write_1h as f64 * rates.write_1h
    }
}

pub(crate) fn normalize_usage(
    api_family: &str,
    prompt: Option<i64>,
    read: Option<i64>,
    write: Option<i64>,
    write_1h: Option<i64>,
) -> Option<Usage> {
    if prompt.is_none() && read.is_none() && write.is_none() {
        return None;
    }
    let prompt = prompt.unwrap_or(0).max(0);
    let read = read.unwrap_or(0).max(0);
    let write = write.unwrap_or(0).max(0);
    let write_1h = write_1h.unwrap_or(0).clamp(0, write);
    Some(if is_anthropic(api_family) {
        Usage {
            uncached: prompt,
            read,
            write_5m: write - write_1h,
            write_1h,
        }
    } else {
        Usage {
            uncached: (prompt - read).max(0),
            read,
            write_5m: 0,
            write_1h: 0,
        }
    })
}

impl Row {
    pub(super) fn rates(&self) -> Rates {
        rates(&self.api_family, self.model.as_deref())
    }

    /// The provider's usage, normalised: Anthropic reports fresh input, reads
    /// and writes as three disjoint counts; OpenAI's prompt already includes
    /// its cached part and it reports no writes.
    pub(super) fn usage(&self) -> Option<Usage> {
        normalize_usage(
            &self.api_family,
            self.prompt,
            self.read,
            self.write,
            self.write_1h,
        )
    }

    /// What the provider holds after this row, for the next to read back.
    fn cached_after(&self, usage: Usage) -> i64 {
        if is_anthropic(&self.api_family) {
            usage.read + usage.write_5m + usage.write_1h
        } else {
            usage.input()
        }
    }

    pub(super) fn end_ms(&self) -> i64 {
        self.time_ms + self.duration_ms.max(0.0) as i64
    }
}

/// The walk's state for one conversation.
#[derive(Default)]
pub(super) struct Walk {
    pub(super) summary: ConversationCache,
    pub(super) expected: Option<i64>,
    /// End of the last request or ping that reported usage.
    pub(super) last_end: Option<i64>,
    /// End of the last client request, and pings sent since.
    pub(super) last_client_end: Option<i64>,
    pub(super) pings_since_client: u64,
    /// Whether a ping since the last client request found the prefix gone:
    /// the pause was not bridged, whatever the next turn reads.
    pub(super) lost_since_client: bool,
    pub(super) messages: Option<i64>,
    pub(super) pinged: bool,
    pub(super) turns: Vec<Turn>,
}

/// One row that failed to read back the prefix the row before it left.
#[derive(Clone, Debug)]
pub(crate) struct LossRow {
    pub(crate) request_id: String,
    pub(crate) keep_warm: bool,
    pub(crate) cause: Cause,
    pub(crate) lost_tokens: i64,
    /// What the loss cost, in input-equivalent tokens.
    pub(crate) cost: f64,
}

/// The proxy rows of a window in time order. Reading them is the cost of every
/// cache report, so one that needs two views of them takes both from here.
pub(crate) struct CacheRows {
    pub(super) rows: Vec<Row>,
    pub(crate) truncated: bool,
}

impl CacheRows {
    /// The cache report over these rows; see [`StatsReader::cache`].
    pub(crate) fn report(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        conversations: usize,
        detail: Option<&str>,
    ) -> CacheReport {
        build(
            tenant,
            from_ms,
            to_ms,
            &self.rows,
            self.truncated,
            conversations,
            detail,
        )
    }

    /// Every loss in the window, by the row it happened on: the same walk the
    /// cache report makes, kept per request so another report can say what
    /// else was true of that request.
    pub(crate) fn losses(&self) -> Vec<LossRow> {
        let mut walks: HashMap<&str, Walk> = HashMap::new();
        let mut losses = Vec::new();
        for row in &self.rows {
            let Some(conversation) = row.conversation.as_deref() else {
                continue;
            };
            let walk = walks.entry(conversation).or_default();
            let turn = step(walk, row, row.usage());
            if turn.lost_tokens > 0 {
                losses.push(LossRow {
                    request_id: row.request_id.clone(),
                    keep_warm: row.keep_warm,
                    cause: turn.cause.unwrap_or(Cause::PrefixChange),
                    lost_tokens: turn.lost_tokens,
                    cost: loss_cost(row, turn.lost_tokens),
                });
            }
        }
        losses
    }
}

pub(super) fn build(
    tenant: &str,
    from_ms: i64,
    to_ms: i64,
    rows: &[Row],
    truncated: bool,
    limit: usize,
    detail: Option<&str>,
) -> CacheReport {
    let bucket_ms = bucket_for(to_ms.saturating_sub(from_ms));
    let mut totals = CacheTokens::default();
    let mut clients = CacheTokens::default();
    let mut pings = CacheTokens::default();
    let mut unattributed = CacheTokens::default();
    let mut losses = Losses::default();
    let mut keep_warm = KeepWarm::default();
    let mut gaps = gap_buckets();
    let mut timeline: BTreeMap<i64, CachePoint> = BTreeMap::new();
    let mut models: BTreeMap<(String, String), CacheTokens> = BTreeMap::new();
    let mut walks: HashMap<String, Walk> = HashMap::new();

    for row in rows {
        totals.add(row);
        if row.keep_warm {
            pings.add(row);
        } else {
            clients.add(row);
        }
        models
            .entry((
                row.model.clone().unwrap_or_default(),
                row.api_family.clone(),
            ))
            .or_default()
            .add(row);
        let usage = row.usage();
        let point = timeline
            .entry(from_ms + ((row.time_ms - from_ms) / bucket_ms) * bucket_ms)
            .or_default();
        if let Some(usage) = usage {
            point.uncached += usage.uncached;
            point.read += usage.read;
            point.write += usage.write_5m + usage.write_1h;
        }
        if row.keep_warm {
            point.pings += 1;
            count_ping(&mut keep_warm, row, usage);
        }

        let Some(conversation) = row.conversation.as_deref() else {
            unattributed.add(row);
            continue;
        };
        let walk = walks
            .entry(conversation.to_string())
            .or_insert_with(|| Walk {
                summary: ConversationCache {
                    conversation: conversation.to_string(),
                    api_family: row.api_family.clone(),
                    first_ms: row.time_ms,
                    ..Default::default()
                },
                ..Default::default()
            });
        let turn = step(walk, row, usage);
        if turn.lost_tokens > 0 {
            point.lost_tokens += turn.lost_tokens;
            let cause = turn.cause.unwrap_or(Cause::PrefixChange);
            losses.add(cause, turn.lost_tokens, loss_cost(row, turn.lost_tokens));
        }
        if !row.keep_warm {
            count_gap(&mut gaps, &mut keep_warm, &turn, walk);
        }
        if row.keep_warm {
            walk.pings_since_client += 1;
            walk.pinged = true;
            walk.lost_since_client |= turn.lost_tokens > 0;
        } else if turn.kind != TurnKind::NoUsage {
            walk.last_client_end = Some(row.end_ms());
            walk.pings_since_client = 0;
            walk.lost_since_client = false;
        }
        if detail == Some(conversation) {
            walk.turns.push(turn);
        }
    }

    let (mut conversations, turns) = list_conversations(walks, &mut keep_warm, detail);
    let conversations_total = conversations.len() as u64;
    conversations.truncate(limit);

    for tokens in [&mut totals, &mut clients, &mut pings, &mut unattributed] {
        tokens.finish();
    }
    CacheReport {
        tenant: tenant.to_string(),
        from_ms,
        to_ms,
        bucket_ms,
        rows: rows.len() as u64,
        truncated,
        totals,
        clients,
        pings,
        losses,
        keep_warm,
        gaps,
        timeline: timeline
            .into_iter()
            .map(|(bucket_ms, point)| CachePoint { bucket_ms, ..point })
            .collect(),
        by_model: list_models(models),
        conversations,
        conversations_total,
        unattributed,
        turns,
    }
}

fn gap_buckets() -> Vec<GapBucket> {
    GAP_BUCKETS
        .iter()
        .map(|(label, upto)| GapBucket {
            label: label.to_string(),
            upto_ms: (*upto != i64::MAX).then_some(*upto),
            ..Default::default()
        })
        .collect()
}

/// Count one ping: what it cost and whether it found the prefix.
fn count_ping(keep_warm: &mut KeepWarm, row: &Row, usage: Option<Usage>) {
    keep_warm.pings += 1;
    keep_warm.output += row.completion.unwrap_or(0);
    let ok = row.status.is_some_and(|s| (200..300).contains(&s)) && row.error.is_none();
    match usage {
        Some(usage) if ok => {
            keep_warm.cost += usage.cost(row.rates());
            if usage.read > 0 {
                keep_warm.warm += 1;
                keep_warm.read += usage.read;
            } else {
                keep_warm.cold += 1;
            }
        }
        Some(usage) => {
            keep_warm.cost += usage.cost(row.rates());
            keep_warm.failed += 1;
        }
        None => keep_warm.failed += 1,
    }
}

/// Count the pause a client turn ended, and whether pings bridged it.
fn count_gap(gaps: &mut [GapBucket], keep_warm: &mut KeepWarm, turn: &Turn, walk: &Walk) {
    if matches!(
        turn.kind,
        TurnKind::Hit | TurnKind::Partial | TurnKind::Miss
    ) && let Some(gap) = turn_client_gap(turn, walk)
    {
        let bucket = gaps
            .iter_mut()
            .find(|b| b.upto_ms.is_none_or(|upto| gap < upto))
            .expect("the last bucket is open");
        bucket.turns += 1;
        if turn.lost_tokens > 0 {
            bucket.losses += 1;
            bucket.lost_tokens += turn.lost_tokens;
        } else {
            bucket.hits += 1;
        }
        let pinged = walk.pings_since_client > 0;
        if pinged {
            bucket.with_pings += 1;
        }
        if pinged && gap > SHORT_TTL_MS {
            if turn.lost_tokens > 0 || walk.lost_since_client {
                keep_warm.not_bridged += 1;
            } else {
                keep_warm.bridged += 1;
            }
        }
    }
}

/// The walked conversations, costliest losses first, and the turns of
/// `detail` when it is named.
fn list_conversations(
    walks: HashMap<String, Walk>,
    keep_warm: &mut KeepWarm,
    detail: Option<&str>,
) -> (Vec<ConversationCache>, Option<Vec<Turn>>) {
    let mut conversations: Vec<ConversationCache> = Vec::with_capacity(walks.len());
    let mut turns = None;
    for (id, mut walk) in walks {
        walk.summary.tokens.finish();
        if walk.pinged {
            keep_warm.conversations += 1;
        }
        if detail == Some(id.as_str()) {
            let mut list = std::mem::take(&mut walk.turns);
            if list.len() > MAX_TURNS {
                list.drain(..list.len() - MAX_TURNS);
            }
            turns = Some(list);
        }
        conversations.push(walk.summary);
    }
    if detail.is_some() && turns.is_none() {
        turns = Some(Vec::new());
    }
    conversations.sort_by(|a, b| {
        b.losses
            .cost
            .total_cmp(&a.losses.cost)
            .then(b.last_ms.cmp(&a.last_ms))
            .then(a.conversation.cmp(&b.conversation))
    });
    (conversations, turns)
}

fn list_models(models: BTreeMap<(String, String), CacheTokens>) -> Vec<ModelCache> {
    let mut by_model: Vec<ModelCache> = models
        .into_iter()
        .map(|((model, api_family), mut tokens)| {
            tokens.finish();
            let rates = (!model.is_empty()).then(|| rates(&api_family, Some(&model)));
            ModelCache {
                model,
                api_family,
                tokens,
                rates,
            }
        })
        .collect();
    by_model.sort_by_key(|m| std::cmp::Reverse(m.tokens.input));
    by_model
}

/// The idle time a client turn followed, measured from the previous client
/// request, so that pings inside the gap do not shorten it.
fn turn_client_gap(turn: &Turn, walk: &Walk) -> Option<i64> {
    walk.last_client_end.map(|end| (turn.time_ms - end).max(0))
}

/// Advance one conversation by one row and say what the row did.
pub(super) fn step(walk: &mut Walk, row: &Row, usage: Option<Usage>) -> Turn {
    let summary = &mut walk.summary;
    summary.last_ms = summary.last_ms.max(row.time_ms);
    if summary.model.is_none() {
        summary.model = row.model.clone();
    }
    if row.keep_warm {
        summary.pings += 1;
    } else {
        summary.turns += 1;
    }
    summary.tokens.add(row);

    let gap_ms = walk.last_end.map(|end| (row.time_ms - end).max(0));
    let mut turn = Turn {
        time_ms: row.time_ms,
        request_id: row.request_id.clone(),
        keep_warm: row.keep_warm,
        model: row.model.clone(),
        status: row.status,
        messages: row.messages,
        gap_ms,
        uncached: usage.map(|u| u.uncached),
        read: usage.map(|u| u.read),
        write_5m: usage.map(|u| u.write_5m),
        write_1h: usage.map(|u| u.write_1h),
        output: row.completion,
        expected: walk.expected,
        kind: TurnKind::NoUsage,
        cause: None,
        lost_tokens: 0,
        error: row.error.clone(),
    };
    let Some(usage) = usage else {
        return turn;
    };

    let branch = !row.keep_warm
        && matches!((row.messages, walk.messages), (Some(now), Some(before)) if now < before);
    if branch {
        summary.branches += 1;
        turn.kind = TurnKind::Branch;
        turn.expected = None;
        return turn;
    }

    if let Some(gap) = gap_ms
        && !row.keep_warm
    {
        // Pings shorten the idle time the cache saw, not the agent's pause;
        // the longest gap is the agent's.
        let client_gap = walk
            .last_client_end
            .map(|end| (row.time_ms - end).max(0))
            .unwrap_or(gap);
        summary.longest_gap_ms = summary.longest_gap_ms.max(client_gap);
    }

    // What was cached can only be read back as far as this prompt still
    // carries it. A prompt shorter than the one before — a client that
    // compacted its context, as Codex does — dropped the rest itself; that is
    // not a cache that failed to serve it.
    let expected = walk.expected.map(|cached| cached.min(usage.input()));
    turn.expected = expected;
    turn.kind = match expected {
        None => TurnKind::First,
        Some(expected) => {
            let lost = (expected - usage.read).max(0);
            if lost < min_loss_tokens(&row.api_family) {
                TurnKind::Hit
            } else {
                let ttl = if summary.long_ttl {
                    LONG_TTL_MS
                } else {
                    SHORT_TTL_MS
                };
                let cause = if gap_ms.is_some_and(|gap| gap > ttl) {
                    Cause::TtlExpiry
                } else {
                    Cause::PrefixChange
                };
                turn.cause = Some(cause);
                turn.lost_tokens = lost;
                summary.losses.add(cause, lost, loss_cost(row, lost));
                if usage.read > 0 {
                    TurnKind::Partial
                } else {
                    TurnKind::Miss
                }
            }
        }
    };

    if usage.write_1h > 0 {
        summary.long_ttl = true;
    }
    walk.expected = Some(row.cached_after(usage));
    walk.last_end = Some(row.end_ms());
    if !row.keep_warm && row.messages.is_some() {
        walk.messages = row.messages;
    }
    turn
}

/// What `lost` tokens cost over reading them back: billed as a write on
/// Anthropic (at the row's TTL), as fresh input on OpenAI.
pub(super) fn loss_cost(row: &Row, lost: i64) -> f64 {
    let rates = row.rates();
    let write = if is_anthropic(&row.api_family) {
        if row.write_1h.unwrap_or(0) > 0 {
            rates.write_1h
        } else {
            rates.write_5m
        }
    } else {
        1.0
    };
    lost as f64 * (write - rates.read)
}

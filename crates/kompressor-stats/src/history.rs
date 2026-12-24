//! Daily experiment economy. Raw events and their archived copies are disjoint;
//! conversation identities use set union rather than adding daily counts.
use crate::{StatsError, StatsReader, cache::rates, context::RunContext, reader::text};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
const DAY: i64 = 86_400_000;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HistoryFilter {
    pub model: Option<String>,
    pub mode: Option<String>,
    pub surface: Option<String>,
    pub experiment_id: Option<String>,
    pub run_id: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Dimension {
    pub model: String,
    pub mode: String,
    pub surface: String,
    pub build_version: String,
    pub config_fingerprint: String,
    pub experiment_id: String,
    pub run_id: String,
    pub settings_json: String,
}
impl Dimension {
    fn matches(&self, f: &HistoryFilter) -> bool {
        [
            (f.model.as_ref(), &self.model),
            (f.mode.as_ref(), &self.mode),
            (f.surface.as_ref(), &self.surface),
            (f.experiment_id.as_ref(), &self.experiment_id),
            (f.run_id.as_ref(), &self.run_id),
        ]
        .iter()
        .all(|(wanted, actual)| wanted.is_none_or(|w| w == *actual))
    }
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct HistoryMetrics {
    pub client_requests: u64,
    pub compressions: u64,
    pub saved_gross: i64,
    pub retrieved_tokens: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub usage_rows: u64,
    pub ping_requests: u64,
    pub input_equivalent_cost: f64,
    pub ping_input_equivalent_cost: f64,
    pub errors: u64,
    pub retrieval_rounds: i64,
    pub latency_samples: u64,
    pub latency_ms_total: f64,
}
impl HistoryMetrics {
    pub fn add(&mut self, other: &Self) {
        macro_rules! add {($($f:ident),*)=>{$(self.$f+=other.$f;)*};}
        add!(
            client_requests,
            compressions,
            saved_gross,
            retrieved_tokens,
            input_tokens,
            output_tokens,
            usage_rows,
            ping_requests,
            input_equivalent_cost,
            ping_input_equivalent_cost,
            errors,
            retrieval_rounds,
            latency_samples,
            latency_ms_total
        );
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryRow {
    pub dimension: Dimension,
    pub metrics: HistoryMetrics,
    pub conversations: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistorySummary {
    pub from_ms: i64,
    pub to_ms: i64,
    pub metrics: HistoryMetrics,
    pub conversations: usize,
    pub net_reduction: i64,
    pub net_per_client: Option<f64>,
    pub input_per_client: Option<f64>,
    pub input_per_conversation: Option<f64>,
    pub error_share: Option<f64>,
    pub mean_latency_ms: Option<f64>,
    pub rows: Vec<HistoryRow>,
    pub archived_partial_days_omitted: usize,
}
type Groups = BTreeMap<Dimension, Tally>;
fn dimension(
    model: Option<String>,
    mode: Option<String>,
    surface: String,
    ctx: Option<String>,
) -> Result<Dimension, StatsError> {
    let c: Option<RunContext> = ctx.as_deref().map(serde_json::from_str).transpose()?;
    let effective_mode = mode.or_else(|| {
        c.as_ref().and_then(|c| {
            if surface == "proxy"
                && c.settings.pointer("/proxy/compress") == Some(&serde_json::Value::Bool(false))
            {
                Some("off".into())
            } else {
                c.settings
                    .pointer("/engine/mode")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            }
        })
    });
    let mut d = Dimension {
        model: model.unwrap_or_else(|| "unrecorded".into()),
        mode: effective_mode.unwrap_or_else(|| "unrecorded".into()),
        surface,
        ..Default::default()
    };
    if let Some(c) = c {
        d.build_version = c.build_version;
        d.config_fingerprint = c.config_fingerprint;
        d.experiment_id = c.experiment_id.unwrap_or_default();
        d.run_id = c.run_id;
        d.settings_json = serde_json::to_string(&c.settings)?;
    }
    Ok(d)
}

/// [`dimension`], remembered per distinct input and handed out as a small
/// index. A run context is a few kilobytes of JSON shared by every request of
/// a run, so parsing it per row was once most of the cost of a long window —
/// and hashing it, copying it and comparing it inside a `Dimension` per row
/// was most of what remained. Rows arrive in runs of the same context, so it is
/// compared with the previous row's and looked up only when it changes.
#[derive(Default)]
struct Dimensions {
    contexts: HashMap<String, usize>,
    last_context: Option<(String, usize)>,
    inputs: HashMap<DimensionInput, usize>,
    last_input: Option<(DimensionInput, usize)>,
    list: Vec<Dimension>,
    by_value: BTreeMap<Dimension, usize>,
}

/// What [`dimension`] is computed from: model, mode, surface, and the index
/// of the run context.
type DimensionInput = (Option<String>, Option<String>, String, Option<usize>);

impl Dimensions {
    fn context(&mut self, text: &str) -> usize {
        if let Some((last, index)) = &self.last_context
            && last == text
        {
            return *index;
        }
        let index = match self.contexts.get(text) {
            Some(index) => *index,
            None => {
                let index = self.contexts.len();
                self.contexts.insert(text.to_owned(), index);
                index
            }
        };
        self.last_context = Some((text.to_owned(), index));
        index
    }

    fn get(
        &mut self,
        model: Option<&str>,
        mode: Option<&str>,
        surface: &str,
        ctx: Option<&str>,
    ) -> Result<usize, StatsError> {
        let context = ctx.map(|text| self.context(text));
        if let Some((last, index)) = &self.last_input
            && last.0.as_deref() == model
            && last.1.as_deref() == mode
            && last.2 == surface
            && last.3 == context
        {
            return Ok(*index);
        }
        let key = (
            model.map(str::to_owned),
            mode.map(str::to_owned),
            surface.to_owned(),
            context,
        );
        let index = match self.inputs.get(&key) {
            Some(index) => *index,
            None => {
                let index = self.add(dimension(
                    key.0.clone(),
                    key.1.clone(),
                    key.2.clone(),
                    ctx.map(str::to_owned),
                )?);
                self.inputs.insert(key.clone(), index);
                index
            }
        };
        self.last_input = Some((key, index));
        Ok(index)
    }

    /// The index of `d`, which two different inputs may both come to.
    fn add(&mut self, d: Dimension) -> usize {
        if let Some(index) = self.by_value.get(&d) {
            return *index;
        }
        let index = self.list.len();
        self.list.push(d.clone());
        self.by_value.insert(d, index);
        index
    }
}

/// What one dimension did in one span.
#[derive(Default)]
struct Tally {
    metrics: HistoryMetrics,
    conversations: BTreeSet<String>,
    /// Compressions a later discard may still correct, by event id. Kept only
    /// when asked for.
    pending: Vec<i64>,
}

/// Tallies by span and dimension, filled from one pass over the rows however
/// many spans there are.
struct Tallies<'a> {
    /// Back-to-back, oldest first.
    spans: &'a [(i64, i64)],
    dimensions: Dimensions,
    cells: HashMap<(usize, usize), Tally>,
}

impl<'a> Tallies<'a> {
    fn new(spans: &'a [(i64, i64)]) -> Self {
        debug_assert!(spans.windows(2).all(|pair| pair[0].1 == pair[1].0));
        Tallies {
            spans,
            dimensions: Dimensions::default(),
            cells: HashMap::new(),
        }
    }

    /// The span holding `ms`, which the caller has already bounded.
    fn span(&self, ms: i64) -> usize {
        self.spans
            .partition_point(|(from, _)| *from <= ms)
            .saturating_sub(1)
    }

    fn cell(&mut self, ms: i64, dimension: usize) -> &mut Tally {
        let span = self.span(ms);
        self.cells.entry((span, dimension)).or_default()
    }

    /// One set of groups per span.
    fn into_groups(self) -> Vec<Groups> {
        let mut out: Vec<Groups> = self.spans.iter().map(|_| Groups::new()).collect();
        for ((span, dimension), tally) in self.cells {
            out[span].insert(self.dimensions.list[dimension].clone(), tally);
        }
        out
    }
}

// Aggregating the three streams independently avoids multiplying usage by the
// number of optimization/retrieval rows sharing a request ID.
fn raw(
    conn: &Connection,
    tenant: &str,
    spans: &mut Tallies<'_>,
    request_ids: Option<&str>,
    keep_pending: bool,
) -> Result<(), StatsError> {
    let (Some(from), Some(to)) = (spans.spans.first(), spans.spans.last()) else {
        return Ok(());
    };
    let (from, to) = (from.0, to.1);
    let mut stmt=conn.prepare_cached("SELECT coalesce(o.model,c.model),o.mode,o.surface,c.context,o.tokens_in-o.tokens_out,o.outcome,o.id,o.time_ms
      FROM optimization_events o LEFT JOIN request_context c ON c.tenant=o.tenant AND c.request_id=o.request_id
      WHERE o.tenant=?1 AND o.time_ms>=?2 AND o.time_ms<?3 AND o.analysis_archived=0 AND (?4 IS NULL OR o.request_id IN (SELECT value FROM json_each(?4)))")?;
    let mut rows = stmt.query(params![tenant, from, to, request_ids])?;
    while let Some(r) = rows.next()? {
        let d = spans.dimensions.get(
            text(r, 0)?,
            text(r, 1)?,
            text(r, 2)?.unwrap_or_default(),
            text(r, 3)?,
        )?;
        let counted = text(r, 5)? != Some("discarded");
        let tally = spans.cell(r.get(7)?, d);
        if counted && keep_pending {
            tally.pending.push(r.get(6)?);
        }
        tally.metrics.compressions += 1;
        if counted {
            tally.metrics.saved_gross += r.get::<_, i64>(4)?;
        }
    }
    let mut stmt=conn.prepare_cached("SELECT coalesce(p.model,c.model),coalesce(c.mode,(SELECT MAX(o.mode) FROM optimization_events o WHERE o.tenant=p.tenant AND o.request_id=p.request_id)),c.context,p.api_family,p.keep_warm,p.prompt_tokens,p.cache_read_tokens,p.cache_write_tokens,p.cache_write_1h_tokens,p.completion_tokens,p.status,p.error,p.total_ms,p.retrieve_rounds,p.conversation,p.time_ms
      FROM proxy_requests p LEFT JOIN request_context c ON c.tenant=p.tenant AND c.request_id=p.request_id
      WHERE p.tenant=?1 AND p.time_ms>=?2 AND p.time_ms<?3 AND p.analysis_archived=0 AND (?4 IS NULL OR p.request_id IN (SELECT value FROM json_each(?4)))")?;
    let mut rows = stmt.query(params![tenant, from, to, request_ids])?;
    while let Some(r) = rows.next()? {
        let d = spans
            .dimensions
            .get(text(r, 0)?, text(r, 1)?, "proxy", text(r, 2)?)?;
        let family = text(r, 3)?.unwrap_or_default();
        let rate = rates(family, Some(&spans.dimensions.list[d].model));
        let tally = spans.cell(r.get(15)?, d);
        let m = &mut tally.metrics;
        let ping = r.get::<_, bool>(4)?;
        if ping {
            m.ping_requests += 1;
        } else {
            m.client_requests += 1;
            if let Some(c) = text(r, 14)?
                && !tally.conversations.contains(c)
            {
                tally.conversations.insert(c.to_owned());
            }
            let status: Option<i64> = r.get(10)?;
            if status.is_none_or(|s| s >= 400) || text(r, 11)?.is_some() {
                m.errors += 1;
            }
            m.retrieval_rounds += r.get::<_, i64>(13)?;
            if let Some(ms) = r
                .get::<_, Option<f64>>(12)?
                .filter(|ms| ms.is_finite() && *ms >= 0.0)
            {
                m.latency_samples += 1;
                m.latency_ms_total += ms;
            }
        }
        // Mirror provider-specific accounting: OpenAI prompt_tokens already
        // includes cache reads; Anthropic's input_tokens excludes reads/writes.
        if let Some(usage) =
            crate::cache::normalize_usage(family, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)
        {
            let cost = usage.cost(rate);
            m.usage_rows += 1;
            m.input_tokens += usage.input();
            m.output_tokens += r.get::<_, Option<i64>>(9)?.unwrap_or(0);
            m.input_equivalent_cost += cost;
            if ping {
                m.ping_input_equivalent_cost += cost;
            }
        }
    }
    let mut stmt=conn.prepare_cached("SELECT coalesce(c.model,(SELECT MAX(o.model) FROM optimization_events o WHERE o.tenant=r.tenant AND o.request_id=r.request_id),(SELECT MAX(p.model) FROM proxy_requests p WHERE p.tenant=r.tenant AND p.request_id=r.request_id)),coalesce(c.mode,(SELECT MAX(o.mode) FROM optimization_events o WHERE o.tenant=r.tenant AND o.request_id=r.request_id)),r.surface,coalesce(c.context,r.context_json),r.returned_tokens,r.time_ms
      FROM retrieval_events r LEFT JOIN request_context c ON c.tenant=r.tenant AND c.request_id=r.request_id
      WHERE r.tenant=?1 AND r.time_ms>=?2 AND r.time_ms<?3 AND r.found=1 AND r.withheld=0 AND r.analysis_archived=0 AND (?4 IS NULL OR r.request_id IN (SELECT value FROM json_each(?4)))")?;
    let mut rows = stmt.query(params![tenant, from, to, request_ids])?;
    while let Some(r) = rows.next()? {
        let d = spans.dimensions.get(
            text(r, 0)?,
            text(r, 1)?,
            text(r, 2)?.unwrap_or_default(),
            text(r, 3)?,
        )?;
        spans.cell(r.get(5)?, d).metrics.retrieved_tokens += r.get::<_, i64>(4)?;
    }
    Ok(())
}

fn quotient(n: f64, d: u64) -> Option<f64> {
    (d > 0).then_some(n / d as f64)
}
fn summarize(from: i64, to: i64, groups: Groups, omitted: usize) -> HistorySummary {
    let mut total = HistoryMetrics::default();
    let mut convs = BTreeSet::new();
    let mut rows = Vec::new();
    for (dimension, tally) in groups {
        total.add(&tally.metrics);
        rows.push(HistoryRow {
            dimension,
            metrics: tally.metrics,
            conversations: tally.conversations.len(),
        });
        convs.extend(tally.conversations);
    }
    let net = total.saved_gross - total.retrieved_tokens;
    HistorySummary {
        from_ms: from,
        to_ms: to,
        net_reduction: net,
        net_per_client: quotient(net as f64, total.client_requests),
        input_per_client: quotient(total.input_tokens as f64, total.client_requests),
        input_per_conversation: quotient(total.input_tokens as f64, convs.len() as u64),
        error_share: quotient(total.errors as f64, total.client_requests),
        mean_latency_ms: quotient(total.latency_ms_total, total.latency_samples),
        metrics: total,
        conversations: convs.len(),
        rows,
        archived_partial_days_omitted: omitted,
    }
}
impl StatsReader {
    pub fn history(
        &self,
        tenant: &str,
        from: i64,
        to: i64,
        filter: &HistoryFilter,
    ) -> Result<HistorySummary, StatsError> {
        let _snapshot = self.conn.unchecked_transaction()?;
        history_on(&self.conn, tenant, from, to, filter)
    }
}
pub(crate) fn history_on(
    conn: &Connection,
    tenant: &str,
    from: i64,
    to: i64,
    filter: &HistoryFilter,
) -> Result<HistorySummary, StatsError> {
    let (mut spans, _) = history_spans(conn, tenant, &[(from, to)], filter)?;
    Ok(spans.remove(0))
}

/// The history of each of `spans` — back-to-back, oldest first, and starting
/// on a UTC midnight wherever there is more than one — and of all of them
/// together. Every row is read once, however many spans there are.
pub(crate) fn history_spans(
    conn: &Connection,
    tenant: &str,
    spans: &[(i64, i64)],
    filter: &HistoryFilter,
) -> Result<(Vec<HistorySummary>, HistorySummary), StatsError> {
    let (from, to) = match (spans.first(), spans.last()) {
        (Some(first), Some(last)) => (first.0, last.1),
        _ => (0, 0),
    };
    let mut tallies = Tallies::new(spans);
    raw(conn, tenant, &mut tallies, None, false)?;
    let mut omitted = vec![BTreeSet::new(); spans.len()];
    // day + DAY > from, expressed as an inclusive index lower bound.
    let earliest = from.saturating_sub(DAY - 1);
    let mut stmt = conn.prepare_cached(
        "SELECT day_ms,dimension,metrics FROM daily_analysis
         WHERE tenant=?1 AND day_ms>=?2 AND day_ms<?3",
    )?;
    // One point read per included (day, dimension) on the full primary-key
    // prefix. Reading each day's conversations once and matching them here
    // was measured (Tier 2.4 of docs/FUNCTIONAL_REVIEW.md) and cost more VM
    // steps and time — the key prefix already makes each read a seek, and a
    // filtered history would also read every other dimension's rows.
    let mut cs = conn.prepare_cached(
        "SELECT conversation FROM daily_analysis_conversations
         WHERE tenant=?1 AND day_ms=?2 AND dimension=?3",
    )?;
    // The same few dimensions recur every day; each is parsed once.
    let mut parsed: HashMap<String, usize> = HashMap::new();
    let mut rows = stmt.query(params![tenant, earliest, to])?;
    while let Some(r) = rows.next()? {
        let day: i64 = r.get(0)?;
        let key = text(r, 1)?.unwrap_or_default();
        let d = match parsed.get(key) {
            Some(d) => *d,
            None => {
                let d = tallies.dimensions.add(serde_json::from_str(key)?);
                parsed.insert(key.to_owned(), d);
                d
            }
        };
        if !tallies.dimensions.list[d].matches(filter) {
            continue;
        }
        let span = tallies.span(day);
        if day < spans[span].0 || day + DAY > spans[span].1 {
            omitted[span].insert(day);
            continue;
        }
        let metrics: HistoryMetrics = serde_json::from_str(text(r, 2)?.unwrap_or_default())?;
        let tally = tallies.cell(day, d);
        tally.metrics.add(&metrics);
        let mut ids = cs.query(params![tenant, day, key])?;
        while let Some(id) = ids.next()? {
            let id = text(id, 0)?.unwrap_or_default();
            if !tally.conversations.contains(id) {
                tally.conversations.insert(id.to_owned());
            }
        }
    }
    let mut all = Groups::new();
    let mut out = Vec::with_capacity(spans.len());
    for ((mut groups, omitted), (from, to)) in
        tallies.into_groups().into_iter().zip(&omitted).zip(spans)
    {
        groups.retain(|d, _| d.matches(filter));
        // A single span is its own total; do not copy it to say so.
        if spans.len() > 1 {
            for (d, tally) in &groups {
                let total = all.entry(d.clone()).or_default();
                total.metrics.add(&tally.metrics);
                total
                    .conversations
                    .extend(tally.conversations.iter().cloned());
            }
        }
        out.push(summarize(*from, *to, groups, omitted.len()));
    }
    let total = match out.as_slice() {
        [only] => only.clone(),
        _ => summarize(from, to, all, omitted.iter().map(BTreeSet::len).sum()),
    };
    Ok((out, total))
}

/// Called in the same transaction as retention deletion. Incremental addition
/// plus an event flag permits late events and makes repeated passes idempotent.
pub(crate) fn archive_before(conn: &Connection, cutoff: i64) -> Result<(), StatsError> {
    // Each tenant's days are found with one index seek apiece; the `DISTINCT`
    // this replaced read every row before the cutoff in all three tables.
    // A day whose rows were all archived already (a context trim) is still
    // visited, and `archive_day` finds nothing left to add there.
    use crate::retention::{EVENT_TABLES, days_before, tenant_list};
    let tenants = tenant_list(conn, &EVENT_TABLES)?;
    for (tenant, day) in days_before(conn, &EVENT_TABLES, &tenants, cutoff, usize::MAX)? {
        archive_day(conn, &tenant, day, cutoff.min(day + DAY), None)?;
        if cutoff >= day + DAY {
            conn.prepare_cached(
                "UPDATE daily_analysis SET metrics=json_remove(metrics,'$.pending')
                WHERE tenant=?1 AND day_ms=?2 AND json_type(metrics,'$.pending') IS NOT NULL",
            )?
            .execute(params![tenant, day])?;
        }
    }
    Ok(())
}

// Context belongs to the request, including events on the other side of
// midnight. Archive each affected day before dropping the shared settings.
pub(crate) fn archive_requests(
    conn: &Connection,
    tenant: &str,
    ids: &str,
) -> Result<(), StatsError> {
    // Each day is archived with only the IDs that have rows on it. Passing the
    // whole batch to every day made each of the day's six statements parse
    // and index the full list (up to 2,048 IDs) again, for every day the batch
    // touched — and a batch ordered by time touches several.
    let mut days = BTreeMap::<i64, BTreeSet<String>>::new();
    for table in ["optimization_events", "proxy_requests", "retrieval_events"] {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT DISTINCT time_ms-((time_ms%86400000)+86400000)%86400000, request_id
             FROM {table} WHERE tenant=?1 AND analysis_archived=0
               AND request_id IN (SELECT value FROM json_each(?2))"
        ))?;
        let rows = stmt.query_map(params![tenant, ids], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (day, id) = row?;
            days.entry(day).or_default().insert(id);
        }
    }
    for (day, on_day) in days {
        let on_day = serde_json::to_string(&on_day)?;
        archive_day(conn, tenant, day, day.saturating_add(DAY), Some(&on_day))?;
    }
    Ok(())
}

// Keep only numeric event IDs for trimmed compressions until their raw rows
// expire. The old metrics JSON remains readable and reports never expose IDs.
#[derive(Default, Serialize)]
struct ArchivedMetrics {
    #[serde(flatten)]
    metrics: HistoryMetrics,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<i64>,
}

pub(crate) fn correct_discard(
    conn: &Connection,
    tenant: &str,
    request: &str,
) -> Result<(), StatsError> {
    let mut events = conn.prepare_cached(
        "SELECT id,time_ms,tokens_in-tokens_out FROM optimization_events
         WHERE tenant=?1 AND request_id=?2 AND analysis_archived=1 AND coalesce(outcome,'') <> 'discarded'")?;
    let mut rows = events.query(params![tenant, request])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let day = row.get::<_, i64>(1)?.div_euclid(DAY) * DAY;
        let delta: i64 = row.get(2)?;
        conn.prepare_cached(
            "UPDATE daily_analysis AS d SET metrics=json_remove(
               json_set(metrics,'$.saved_gross',json_extract(metrics,'$.saved_gross')-?4),
               (SELECT fullkey FROM json_each(d.metrics,'$.pending') WHERE value=?3))
             WHERE tenant=?1 AND day_ms=?2
               AND EXISTS(SELECT 1 FROM json_each(d.metrics,'$.pending') WHERE value=?3)",
        )?
        .execute(params![tenant, day, id, delta])?;
    }
    Ok(())
}

// A selective purge or partial-day prune can leave some events in a group.
// Forget removed IDs before SQLite can reuse them for another request.
pub(crate) fn forget_removed(
    conn: &Connection,
    day: Option<i64>,
    tenant: Option<&str>,
) -> Result<(), StatsError> {
    conn.execute(
        "UPDATE daily_analysis AS d SET metrics=json_set(metrics,'$.pending',
            json((SELECT json_group_array(j.value) FROM json_each(d.metrics,'$.pending') j
             JOIN optimization_events o ON o.id=j.value WHERE o.tenant=d.tenant)))
         WHERE (?1 IS NULL OR day_ms=?1) AND (?2 IS NULL OR tenant=?2)
           AND json_array_length(metrics,'$.pending')>0",
        params![day, tenant],
    )?;
    Ok(())
}

fn archive_day(
    conn: &Connection,
    tenant: &str,
    day: i64,
    end: i64,
    ids: Option<&str>,
) -> Result<(), StatsError> {
    let span = [(day, end)];
    let mut tallies = Tallies::new(&span);
    raw(conn, tenant, &mut tallies, ids, ids.is_some())?;
    for (d, tally) in tallies.into_groups().into_iter().flatten() {
        let key = serde_json::to_string(&d)?;
        let existing: Option<String> = conn
            .prepare_cached(
                "SELECT metrics FROM daily_analysis WHERE tenant=?1 AND day_ms=?2 AND dimension=?3",
            )?
            .query_row(params![tenant, day, key], |r| r.get(0))
            .optional()?;
        let mut merged = ArchivedMetrics::default();
        if let Some(json) = existing {
            // Deserialize directly so arbitrary-precision JSON floats reach
            // HistoryMetrics without serde's intermediate flattened map.
            #[derive(Deserialize)]
            struct Pending {
                #[serde(default)]
                pending: Vec<i64>,
            }
            merged.metrics = serde_json::from_str(&json)?;
            merged.pending = serde_json::from_str::<Pending>(&json)?.pending;
        }
        merged.metrics.add(&tally.metrics);
        merged.pending.extend(tally.pending);
        conn.prepare_cached("INSERT INTO daily_analysis(day_ms,tenant,dimension,metrics) VALUES(?1,?2,?3,?4) ON CONFLICT(day_ms,tenant,dimension) DO UPDATE SET metrics=excluded.metrics")?.execute(params![day,tenant,key,serde_json::to_string(&merged)?])?;
        for id in tally.conversations {
            conn.prepare_cached("INSERT OR IGNORE INTO daily_analysis_conversations(day_ms,tenant,dimension,conversation) VALUES(?1,?2,?3,?4)")?.execute(params![day,tenant,key,id])?;
        }
    }
    for table in ["optimization_events", "proxy_requests", "retrieval_events"] {
        conn.prepare_cached(&format!(
            "UPDATE {table} SET analysis_archived=1
                WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3 AND analysis_archived=0
                AND (?4 IS NULL OR request_id IN (SELECT value FROM json_each(?4)))"
        ))?
        .execute(params![tenant, day, end, ids])?;
    }
    Ok(())
}
use rusqlite::OptionalExtension;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetricChange {
    pub current: Option<f64>,
    pub baseline: Option<f64>,
    pub absolute: Option<f64>,
    pub relative: Option<f64>,
}
impl MetricChange {
    fn new(current: Option<f64>, baseline: Option<f64>) -> Self {
        Self {
            current,
            baseline,
            absolute: current.zip(baseline).map(|(c, b)| c - b),
            relative: current
                .zip(baseline)
                .and_then(|(c, b)| (b != 0.0).then(|| (c - b) / b.abs())),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryComparison {
    pub current: HistorySummary,
    pub baseline: HistorySummary,
    pub changes: BTreeMap<String, MetricChange>,
}
impl StatsReader {
    pub fn compare_history(
        &self,
        tenant: &str,
        current: (i64, i64),
        baseline: (i64, i64),
        filter: &HistoryFilter,
    ) -> Result<HistoryComparison, StatsError> {
        let _snapshot = self.conn.unchecked_transaction()?;
        let current = history_on(&self.conn, tenant, current.0, current.1, filter)?;
        let baseline = history_on(&self.conn, tenant, baseline.0, baseline.1, filter)?;
        let values = |s: &HistorySummary| {
            [
                ("Client requests", Some(s.metrics.client_requests as f64)),
                ("Conversations", Some(s.conversations as f64)),
                (
                    "Gross reduction (estimated)",
                    Some(s.metrics.saved_gross as f64),
                ),
                ("Retrieval debit", Some(s.metrics.retrieved_tokens as f64)),
                ("Net reduction (estimated)", Some(s.net_reduction as f64)),
                ("Net per client request", s.net_per_client),
                ("Provider input per client request", s.input_per_client),
                ("Provider input per conversation", s.input_per_conversation),
                (
                    "Input-equivalent cost",
                    Some(s.metrics.input_equivalent_cost),
                ),
                (
                    "Keep-warm input-equivalent cost",
                    Some(s.metrics.ping_input_equivalent_cost),
                ),
                ("Mean client latency (ms)", s.mean_latency_ms),
                ("Client error share", s.error_share),
            ]
        };
        let changes = values(&current)
            .into_iter()
            .zip(values(&baseline))
            .map(|((k, c), (_, b))| (k.to_string(), MetricChange::new(c, b)))
            .collect();
        Ok(HistoryComparison {
            current,
            baseline,
            changes,
        })
    }
}

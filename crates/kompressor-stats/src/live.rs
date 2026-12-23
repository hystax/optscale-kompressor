//! One snapshot of what the service is doing right now.
//!
//! The other report queries answer one question each over an arbitrary window.
//! A live view needs most of them at once, over a short window that ends now,
//! plus what only the proxy rows know — status codes, cache reads, latency —
//! and the last few requests by name. [`StatsReader::live`] gathers all of it
//! in one call so a dashboard polling every couple of seconds costs one
//! blocking task rather than eight.
//!
//! "Live" is bounded by the writer, not by this query: events are committed on
//! [`crate::DEFAULT_FLUSH_INTERVAL`] (100 ms), so a request is visible here a
//! fraction of a second after it finishes.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::StatsError;
use crate::reader::{ProviderCoverage, RetrievalSummary, StatsReader, TypeCoverage, ratio, text};

/// The trailing windows [`LiveSnapshot::rates`] reports, widest last.
pub const RATE_WINDOWS: &[(&str, i64)] = &[("1m", 60_000), ("5m", 300_000), ("15m", 900_000)];

/// About how many points the timeline is cut into, whatever the window.
const TIMELINE_POINTS: i64 = 60;

/// Credits and debits over the whole window.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LiveTotals {
    /// Compressions recorded, on every surface.
    pub compressions: u64,
    /// Requests the proxy relayed, compressed or not.
    pub proxy_requests: u64,
    pub messages_total: i64,
    pub messages_compressed: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub saved_gross: i64,
    /// Tokens retrieval put back into prompts.
    pub retrieved_tokens: i64,
    /// `saved_gross - retrieved_tokens`. May be negative.
    pub saved_net: i64,
    /// `saved_gross / tokens_in`.
    pub ratio: f64,
    /// Handles minted, i.e. elisions the model could fetch back.
    pub refs_emitted: i64,
    pub engine_ms_total: f64,
    pub engine_ms_avg: f64,
}

/// Throughput over one trailing window ending now.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RateWindow {
    pub window: String,
    pub compressions: u64,
    pub proxy_requests: u64,
    pub tokens_in: i64,
    pub saved_gross: i64,
    pub requests_per_min: f64,
    pub saved_per_min: f64,
}

/// One point of the timeline.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TimelinePoint {
    pub bucket_ms: i64,
    pub compressions: u64,
    pub proxy_requests: u64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub saved_gross: i64,
}

/// p50/p95/p99/max of `samples` by nearest rank (`ceil(n * q) - 1`), the same
/// rank the SQL version took its `OFFSET` at.
pub(crate) fn percentiles(mut samples: Vec<f64>) -> Latency {
    if samples.is_empty() {
        return Latency::default();
    }
    samples.sort_by(f64::total_cmp);
    let n = samples.len();
    let at = |quantile: f64| {
        let rank = ((n as f64 * quantile).ceil() as usize).clamp(1, n) - 1;
        Some(samples[rank])
    };
    Latency {
        samples: n as u64,
        p50: at(0.50),
        p95: at(0.95),
        p99: at(0.99),
        max: at(1.0),
    }
}

/// Percentiles of one latency column, in milliseconds.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Latency {
    /// Rows the percentiles were taken over.
    pub samples: u64,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
    pub max: Option<f64>,
}

/// What the upstream answered, from the proxy's own rows.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpstreamStats {
    pub requests: u64,
    pub status_2xx: u64,
    pub status_3xx: u64,
    pub status_4xx: u64,
    pub status_5xx: u64,
    /// No status recorded: the upstream never answered.
    pub no_status: u64,
    /// Rows carrying an error message.
    pub errors: u64,
    pub streamed: u64,
    /// Requests the provider reported usage for. A relayed WebSocket turn and a
    /// failed request report none, so the token sums below cover only these.
    pub with_usage: u64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    /// Cache reads as a share of every input token the provider billed.
    pub cache_read_share: f64,
    pub retrieve_rounds: i64,
    pub retrieve_tokens_injected: i64,
    pub upstream_ms: Latency,
    pub total_ms: Latency,
}

/// Savings by the model a request named.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModelCoverage {
    pub model: String,
    pub compressions: u64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub saved: i64,
    pub ratio: f64,
}

/// How many messages the engine left alone for one reason.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SkipReason {
    pub reason: String,
    pub messages: i64,
}

/// One recent request: a proxy row with whatever was compressed for it, or a
/// compression made on another surface.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RecentRequest {
    pub time_ms: i64,
    pub request_id: String,
    pub surface: String,
    pub provider: Option<String>,
    pub api_family: Option<String>,
    pub model: Option<String>,
    pub upstream: Option<String>,
    pub status: Option<i64>,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub saved: i64,
    pub messages_compressed: i64,
    pub refs_emitted: i64,
    pub prompt_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub retrieve_rounds: i64,
    pub total_ms: Option<f64>,
    pub error: Option<String>,
}

/// Everything the live view shows, for one tenant and one window.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveSnapshot {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    /// Width of one [`TimelinePoint`].
    pub bucket_ms: i64,
    pub totals: LiveTotals,
    pub rates: Vec<RateWindow>,
    pub timeline: Vec<TimelinePoint>,
    pub upstream: UpstreamStats,
    pub by_provider: Vec<ProviderCoverage>,
    pub by_model: Vec<ModelCoverage>,
    pub by_type: Vec<TypeCoverage>,
    pub skipped_by_reason: Vec<SkipReason>,
    pub retrievals: RetrievalSummary,
    pub recent: Vec<RecentRequest>,
}

/// The timeline bucket for a window: about `TIMELINE_POINTS` of them, never
/// narrower than a second, rounded to a whole minute once it is wider than one
/// so the labels read naturally.
pub fn bucket_for(window_ms: i64) -> i64 {
    let raw = (window_ms / TIMELINE_POINTS).max(1_000);
    if raw >= 60_000 {
        (raw / 60_000) * 60_000
    } else {
        raw
    }
}

/// What one live snapshot covers.
struct Window<'a> {
    tenant: &'a str,
    from_ms: i64,
    to_ms: i64,
    /// The window's start or the widest rate window's, whichever is earlier.
    scan_from: i64,
    bucket_ms: i64,
}

impl Window<'_> {
    /// Buckets are aligned to the window's start, so the first point is the
    /// start of the window and the last one holds "now".
    fn bucket(&self, time_ms: i64) -> i64 {
        self.from_ms + ((time_ms - self.from_ms) / self.bucket_ms) * self.bucket_ms
    }
}

#[derive(Clone, Copy, Default)]
struct Sums {
    requests: u64,
    tokens_in: i64,
    tokens_out: i64,
}

impl Sums {
    fn add(&mut self, tokens_in: i64, tokens_out: i64) {
        self.requests += 1;
        self.tokens_in += tokens_in;
        self.tokens_out += tokens_out;
    }

    fn saved(&self) -> i64 {
        self.tokens_in - self.tokens_out
    }
}

/// Counts kept in a JSON object per row (`{"json":2,"log":1}`), added up. Few
/// distinct objects cover a window, so rows are counted by their text and each
/// text is parsed once.
#[derive(Default)]
struct JsonCounts(HashMap<String, i64>);

impl JsonCounts {
    fn count(&mut self, object: Option<&str>) {
        let Some(object) = object else { return };
        match self.0.get_mut(object) {
            Some(rows) => *rows += 1,
            None => {
                self.0.insert(object.to_owned(), 1);
            }
        }
    }

    /// The total per key, largest first and then by name.
    fn unfold(self) -> Vec<(String, i64)> {
        let mut totals: BTreeMap<String, i64> = BTreeMap::new();
        for (object, rows) in self.0 {
            let counts: BTreeMap<String, i64> = serde_json::from_str(&object).unwrap_or_default();
            for (key, n) in counts {
                *totals.entry(key).or_default() += n * rows;
            }
        }
        let mut totals: Vec<_> = totals.into_iter().collect();
        totals.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        totals
    }
}

/// Everything one pass over the compressions fills.
#[derive(Default)]
struct Runs {
    totals: LiveTotals,
    rates: Vec<Sums>,
    timeline: BTreeMap<i64, TimelinePoint>,
    /// Per provider: its sums, and the hosts its requests went to.
    providers: Vec<(String, Sums, BTreeSet<String>)>,
    models: Vec<(String, Sums)>,
    content_types: JsonCounts,
    skipped: JsonCounts,
    /// Whether any compression came from a surface other than the proxy.
    other_surfaces: bool,
    /// The providers each request id was compressed for, by position.
    requests: HashMap<Box<str>, Vec<usize>>,
}

/// Everything one pass over the proxy rows fills.
struct LiveProxy {
    stats: UpstreamStats,
    rates: Vec<u64>,
}

impl StatsReader {
    /// Snapshot `[from_ms, to_ms)` for `tenant`, with the `recent` latest
    /// requests and trailing rates measured back from `to_ms`.
    pub fn live(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        recent: usize,
    ) -> Result<LiveSnapshot, StatsError> {
        let bucket_ms = bucket_for(to_ms.saturating_sub(from_ms));
        // One committed snapshot for every panel. Without it, a page polled
        // while the writer commits could show totals from one batch and the
        // timeline or recent list from the next, which do not add up.
        let tx = self.conn.unchecked_transaction()?;

        let widest = RATE_WINDOWS.iter().map(|(_, w)| *w).max().unwrap_or(0);
        let window = Window {
            tenant,
            from_ms,
            to_ms,
            scan_from: from_ms.min(to_ms - widest),
            bucket_ms,
        };
        // Each table is read once and every panel filled as its rows pass. A
        // statement per panel read the window's compressions seven times and
        // its proxy rows four times, on a page that polls every two seconds.
        let mut runs = self.live_runs(&window)?;
        let upstream = self.live_proxy(&window, &mut runs)?;
        let retrievals = self.retrievals(tenant, from_ms, to_ms)?;

        let retrieved_tokens = retrievals.retrieved_tokens;
        let mut totals = runs.totals;
        totals.proxy_requests = upstream.stats.requests;
        totals.saved_gross = totals.tokens_in - totals.tokens_out;
        totals.retrieved_tokens = retrieved_tokens;
        totals.saved_net = totals.saved_gross - retrieved_tokens;
        totals.ratio = ratio(totals.saved_gross, totals.tokens_in);
        if totals.compressions > 0 {
            totals.engine_ms_avg = totals.engine_ms_total / totals.compressions as f64;
        }

        let rates = RATE_WINDOWS
            .iter()
            .zip(&runs.rates)
            .zip(&upstream.rates)
            .map(|(((label, width), run), proxy_requests)| {
                let minutes = *width as f64 / 60_000.0;
                // A proxy-only deployment counts its traffic in proxy rows; an
                // API-only one has none. Whichever is larger is the request rate.
                let requests = (*proxy_requests).max(run.requests);
                RateWindow {
                    window: label.to_string(),
                    compressions: run.requests,
                    proxy_requests: *proxy_requests,
                    tokens_in: run.tokens_in,
                    saved_gross: run.saved(),
                    requests_per_min: requests as f64 / minutes,
                    saved_per_min: run.saved() as f64 / minutes,
                }
            })
            .collect();

        let mut by_provider: Vec<ProviderCoverage> = runs
            .providers
            .into_iter()
            .map(|(provider, run, hosts)| ProviderCoverage {
                provider,
                requests: run.requests as i64,
                tokens_in: run.tokens_in,
                tokens_out: run.tokens_out,
                saved: run.saved(),
                ratio: ratio(run.saved(), run.tokens_in),
                hosts: hosts.into_iter().collect(),
            })
            .collect();
        by_provider.sort_by(|a, b| {
            b.tokens_in
                .cmp(&a.tokens_in)
                .then_with(|| a.provider.cmp(&b.provider))
        });
        let mut by_model: Vec<ModelCoverage> = runs
            .models
            .into_iter()
            .map(|(model, run)| ModelCoverage {
                model,
                compressions: run.requests,
                tokens_in: run.tokens_in,
                tokens_out: run.tokens_out,
                saved: run.saved(),
                ratio: ratio(run.saved(), run.tokens_in),
            })
            .collect();
        by_model.sort_by(|a, b| {
            b.tokens_in
                .cmp(&a.tokens_in)
                .then_with(|| a.model.cmp(&b.model))
        });
        let types = runs.content_types.unfold();
        let messages: i64 = types.iter().map(|(_, n)| n).sum();
        let by_type = types
            .into_iter()
            .map(|(content_type, n)| TypeCoverage {
                content_type,
                messages: n,
                share: ratio(n, messages),
            })
            .collect();
        let skipped_by_reason = runs
            .skipped
            .unfold()
            .into_iter()
            .map(|(reason, messages)| SkipReason { reason, messages })
            .collect();

        let snapshot = LiveSnapshot {
            tenant: tenant.to_string(),
            from_ms,
            to_ms,
            bucket_ms,
            totals,
            rates,
            timeline: runs
                .timeline
                .into_iter()
                .map(|(bucket_ms, point)| TimelinePoint {
                    bucket_ms,
                    saved_gross: point.tokens_in - point.tokens_out,
                    ..point
                })
                .collect(),
            upstream: upstream.stats,
            by_provider,
            by_model,
            by_type,
            skipped_by_reason,
            retrievals,
            recent: self.recent(tenant, from_ms, to_ms, recent, runs.other_surfaces)?,
        };
        tx.commit()?;
        Ok(snapshot)
    }

    /// One pass over the window's compressions, for every panel made of them.
    fn live_runs(&self, window: &Window<'_>) -> Result<Runs, StatsError> {
        let mut runs = Runs {
            rates: vec![Sums::default(); RATE_WINDOWS.len()],
            ..Runs::default()
        };
        let mut models: HashMap<String, Sums> = HashMap::new();
        let mut stmt = self.conn.prepare_cached(
            "SELECT time_ms, tokens_in,
                    CASE WHEN outcome = 'discarded' THEN tokens_in ELSE tokens_out END,
                    messages_total, messages_compressed, refs_emitted, engine_ms,
                    coalesce(model, ''), coalesce(provider, ''), content_types,
                    skipped_by_reason, surface <> 'proxy', request_id
             FROM optimization_events
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3",
        )?;
        let mut rows = stmt.query((window.tenant, window.scan_from, window.to_ms))?;
        while let Some(row) = rows.next()? {
            let time_ms: i64 = row.get(0)?;
            let (tokens_in, tokens_out) = (row.get(1)?, row.get(2)?);
            for (rate, (_, width)) in runs.rates.iter_mut().zip(RATE_WINDOWS) {
                if time_ms >= window.to_ms - width {
                    rate.add(tokens_in, tokens_out);
                }
            }
            if time_ms < window.from_ms {
                continue;
            }
            let totals = &mut runs.totals;
            totals.compressions += 1;
            totals.tokens_in += tokens_in;
            totals.tokens_out += tokens_out;
            totals.messages_total += row.get::<_, i64>(3)?;
            totals.messages_compressed += row.get::<_, i64>(4)?;
            totals.refs_emitted += row.get::<_, i64>(5)?;
            totals.engine_ms_total += row.get::<_, f64>(6)?;

            let point = runs.timeline.entry(window.bucket(time_ms)).or_default();
            point.compressions += 1;
            point.tokens_in += tokens_in;
            point.tokens_out += tokens_out;

            let model = text(row, 7)?.unwrap_or_default();
            match models.get_mut(model) {
                Some(sums) => sums.add(tokens_in, tokens_out),
                None => models
                    .entry(model.to_owned())
                    .or_default()
                    .add(tokens_in, tokens_out),
            }
            let provider = text(row, 8)?.unwrap_or_default();
            // A handful of providers at most: a scan beats hashing the name.
            let at = match runs.providers.iter().position(|p| p.0 == provider) {
                Some(at) => at,
                None => {
                    runs.providers
                        .push((provider.to_owned(), Sums::default(), BTreeSet::new()));
                    runs.providers.len() - 1
                }
            };
            runs.providers[at].1.add(tokens_in, tokens_out);
            runs.content_types.count(text(row, 9)?);
            runs.skipped.count(text(row, 10)?);
            runs.other_surfaces |= row.get::<_, bool>(11)?;
            let request = text(row, 12)?.unwrap_or_default();
            match runs.requests.get_mut(request) {
                Some(providers) if !providers.contains(&at) => providers.push(at),
                Some(_) => {}
                None => {
                    runs.requests.insert(request.into(), vec![at]);
                }
            }
        }
        runs.models = models.into_iter().collect();
        Ok(runs)
    }

    /// One pass over the window's proxy rows. Adds each to the timeline, and
    /// its upstream to the provider its request was compressed for.
    fn live_proxy(&self, window: &Window<'_>, runs: &mut Runs) -> Result<LiveProxy, StatsError> {
        let mut out = LiveProxy {
            stats: UpstreamStats::default(),
            rates: vec![0; RATE_WINDOWS.len()],
        };
        let (mut upstream_ms, mut total_ms) = (Vec::new(), Vec::new());
        // Billed input, per row and per family. Anthropic reports fresh input,
        // cache reads and cache writes as three disjoint counts, and their sum
        // is the input; OpenAI's prompt count already contains its cached
        // part. Adding the three for every family put OpenAI's reads in the
        // denominator twice and understated the share — 44% for a prompt that
        // was 80% cached.
        let mut billed_input = 0;
        let mut stmt = self.conn.prepare_cached(
            "SELECT time_ms, status, error IS NOT NULL AND error <> '', stream, prompt_tokens,
                    completion_tokens, cache_read_tokens, cache_write_tokens, retrieve_rounds,
                    retrieve_tokens_injected, api_family = 'anthropic_messages', upstream_ms,
                    total_ms, request_id, upstream
             FROM proxy_requests
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3",
        )?;
        let mut rows = stmt.query((window.tenant, window.scan_from, window.to_ms))?;
        while let Some(row) = rows.next()? {
            let time_ms: i64 = row.get(0)?;
            for (rate, (_, width)) in out.rates.iter_mut().zip(RATE_WINDOWS) {
                if time_ms >= window.to_ms - width {
                    *rate += 1;
                }
            }
            if time_ms < window.from_ms {
                continue;
            }
            runs.timeline
                .entry(window.bucket(time_ms))
                .or_default()
                .proxy_requests += 1;

            let stats = &mut out.stats;
            stats.requests += 1;
            match row.get::<_, Option<i64>>(1)? {
                None => stats.no_status += 1,
                Some(200..=299) => stats.status_2xx += 1,
                Some(300..=399) => stats.status_3xx += 1,
                Some(400..=499) => stats.status_4xx += 1,
                Some(500..) => stats.status_5xx += 1,
                Some(_) => {}
            }
            stats.errors += u64::from(row.get::<_, bool>(2)?);
            stats.streamed += u64::from(row.get::<_, bool>(3)?);
            let prompt: Option<i64> = row.get(4)?;
            let read = row.get::<_, Option<i64>>(6)?.unwrap_or(0);
            let write = row.get::<_, Option<i64>>(7)?.unwrap_or(0);
            stats.with_usage += u64::from(prompt.is_some());
            let prompt = prompt.unwrap_or(0);
            stats.prompt_tokens += prompt;
            stats.completion_tokens += row.get::<_, Option<i64>>(5)?.unwrap_or(0);
            stats.cache_read_tokens += read;
            stats.cache_write_tokens += write;
            stats.retrieve_rounds += row.get::<_, i64>(8)?;
            stats.retrieve_tokens_injected += row.get::<_, i64>(9)?;
            billed_input += if row.get::<_, bool>(10)? {
                prompt.max(0) + read.max(0) + write.max(0)
            } else {
                prompt.max(read).max(0)
            };
            upstream_ms.extend(row.get::<_, Option<f64>>(11)?);
            total_ms.extend(row.get::<_, Option<f64>>(12)?);

            let upstream = text(row, 14)?.unwrap_or_default();
            if !upstream.is_empty()
                && let Some(providers) = runs.requests.get(text(row, 13)?.unwrap_or_default())
            {
                for at in providers {
                    let hosts = &mut runs.providers[*at].2;
                    if !hosts.contains(upstream) {
                        hosts.insert(upstream.to_owned());
                    }
                }
            }
        }
        out.stats.cache_read_share = ratio(out.stats.cache_read_tokens, billed_input);
        out.stats.upstream_ms = percentiles(upstream_ms);
        out.stats.total_ms = percentiles(total_ms);
        Ok(out)
    }

    /// The latest `limit` requests: proxy rows, each with the compressions
    /// recorded under its request id, and compressions made on any other
    /// surface, merged newest first.
    fn recent(
        &self,
        tenant: &str,
        from_ms: i64,
        to_ms: i64,
        limit: usize,
        other_surfaces: bool,
    ) -> Result<Vec<RecentRequest>, StatsError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_sql = limit as i64;
        let mut out = Vec::new();

        // Joined on the request id rather than `compression_event_id`, which
        // is not set on every path that records a compression. The rows to
        // list are picked first and only their compressions looked up; grouping
        // the whole window's compressions to list 25 requests cost the same
        // however few were asked for. `+o.tenant` keeps that lookup on the
        // request-id index.
        let mut stmt = self.conn.prepare_cached(
            "WITH p AS MATERIALIZED (
                 SELECT id, time_ms, request_id, api_family, model, upstream, status,
                        prompt_tokens, cache_read_tokens, retrieve_rounds, total_ms, error
                 FROM proxy_requests
                 WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3
                 ORDER BY time_ms DESC, id DESC LIMIT ?4
             )
             SELECT p.time_ms, p.request_id, p.api_family, p.model, p.upstream, p.status,
                    p.prompt_tokens, p.cache_read_tokens, p.retrieve_rounds, p.total_ms, p.error,
                    MAX(o.provider), COALESCE(SUM(o.tokens_in), 0),
                    COALESCE(SUM(CASE WHEN o.outcome = 'discarded' THEN o.tokens_in ELSE o.tokens_out END), 0),
                    COALESCE(SUM(o.messages_compressed), 0), COALESCE(SUM(o.refs_emitted), 0)
             FROM p LEFT JOIN optimization_events o
               ON o.request_id = p.request_id AND +o.tenant = ?1 AND o.surface = 'proxy'
              AND o.time_ms >= ?2 AND o.time_ms < ?3
             GROUP BY p.id ORDER BY p.time_ms DESC, p.id DESC",
        )?;
        let rows = stmt.query_map((tenant, from_ms, to_ms, limit_sql), |row| {
            let tokens_in: i64 = row.get(12)?;
            let tokens_out: i64 = row.get(13)?;
            Ok(RecentRequest {
                time_ms: row.get(0)?,
                request_id: row.get(1)?,
                surface: "proxy".to_string(),
                api_family: row.get(2)?,
                model: row.get(3)?,
                upstream: row.get(4)?,
                status: row.get(5)?,
                prompt_tokens: row.get(6)?,
                cache_read_tokens: row.get(7)?,
                retrieve_rounds: row.get(8)?,
                total_ms: row.get(9)?,
                error: row.get(10)?,
                provider: row.get(11)?,
                tokens_in,
                tokens_out,
                saved: tokens_in - tokens_out,
                messages_compressed: row.get(14)?,
                refs_emitted: row.get(15)?,
            })
        })?;
        for row in rows {
            out.push(row?);
        }

        // Nothing but proxied work in the window, which is most deployments:
        // looking for another surface's rows would read all of it again.
        if !other_surfaces {
            return Ok(out);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT time_ms, request_id, surface, provider, api_family, model,
                    tokens_in, tokens_out, messages_compressed, refs_emitted
             FROM optimization_events
             WHERE tenant = ?1 AND time_ms >= ?2 AND time_ms < ?3 AND surface <> 'proxy'
             ORDER BY time_ms DESC, id DESC LIMIT ?4",
        )?;
        let rows = stmt.query_map((tenant, from_ms, to_ms, limit_sql), |row| {
            let tokens_in: i64 = row.get(6)?;
            let tokens_out: i64 = row.get(7)?;
            Ok(RecentRequest {
                time_ms: row.get(0)?,
                request_id: row.get(1)?,
                surface: row.get(2)?,
                provider: row.get(3)?,
                api_family: row.get(4)?,
                model: row.get(5)?,
                tokens_in,
                tokens_out,
                saved: tokens_in - tokens_out,
                messages_compressed: row.get(8)?,
                refs_emitted: row.get(9)?,
                ..Default::default()
            })
        })?;
        for row in rows {
            out.push(row?);
        }

        out.sort_by_key(|row| std::cmp::Reverse(row.time_ms));
        out.truncate(limit);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Event, OptimizationEvent, ProxyRequestEvent, RetrievalEvent, StatsConfig, StatsHandle,
        StatsSink, Surface, spawn,
    };
    use kompressor_engine::types::{Kind, Mode};
    use tempfile::TempDir;

    const T0: i64 = 1_700_000_000_000;
    const MIN: i64 = 60_000;

    struct Db {
        dir: TempDir,
        sink: StatsSink,
        handle: Option<StatsHandle>,
    }

    impl Db {
        fn new() -> Db {
            let dir = tempfile::tempdir().expect("a temp dir");
            let (sink, handle) =
                spawn(&StatsConfig::at(dir.path().join("stats.db"))).expect("the writer starts");
            Db {
                dir,
                sink,
                handle: Some(handle),
            }
        }

        fn write(&self, events: Vec<Event>) {
            for event in events {
                self.sink.send(event);
            }
            self.sink.flush().expect("the batch commits");
        }

        fn reader(&self) -> StatsReader {
            StatsReader::open(self.dir.path().join("stats.db")).expect("opens")
        }
    }

    impl Drop for Db {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.shutdown();
            }
        }
    }

    fn compression(time_ms: i64, tenant: &str, id: &str, tokens_in: u32, tokens_out: u32) -> Event {
        let mut event =
            OptimizationEvent::new(time_ms, tenant, id, Surface::Proxy, Mode::Recoverable);
        event.tokens_in = tokens_in;
        event.tokens_out = tokens_out;
        event.messages_total = 4;
        event.messages_compressed = 1;
        event.messages_skipped = 3;
        event.refs_emitted = 2;
        event.engine_ms = 3.0;
        event.provider = Some("opencode-zen".into());
        event.model = Some("glm-5.3".into());
        event.record_type(Kind::Log, 1);
        event.skipped_by_reason.insert("protected:frozen".into(), 2);
        event.skipped_by_reason.insert("opaque".into(), 1);
        Event::Optimization(event)
    }

    fn proxied(time_ms: i64, tenant: &str, id: &str, status: Option<u16>, total_ms: f64) -> Event {
        Event::ProxyRequest(ProxyRequestEvent {
            prefix: None,
            context: None,
            timing: None,
            time_ms,
            tenant: tenant.into(),
            request_id: id.into(),
            // Anthropic's shape: the cache read is reported beside the fresh
            // input, not inside it.
            api_family: "anthropic_messages".into(),
            model: Some("glm-5.3".into()),
            upstream: "https://opencode.ai".into(),
            status,
            stream: true,
            strip_usage: false,
            prompt_tokens: status.map(|_| 100),
            completion_tokens: status.map(|_| 10),
            cache_read_tokens: status.map(|_| 300),
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            shadow_prompt_tokens: None,
            conversation: None,
            retrieve_rounds: 1,
            retrieve_tokens_injected: 50,
            upstream_ms: Some(total_ms - 5.0),
            total_ms: Some(total_ms),
            error: status.is_none().then(|| "connect refused".to_string()),
            keep_warm: false,
        })
    }

    /// OpenAI's prompt count already contains its cached part, so a prompt of
    /// 1,000 with 800 read from cache is 80% cached — not 800 / 1,800, which
    /// is what adding the two (right for Anthropic) reported.
    #[test]
    fn the_cache_read_share_is_taken_per_api_family() {
        let db = Db::new();
        let openai = |id: &str, prompt: u32, read: u32| match proxied(T0, "", id, Some(200), 10.0) {
            Event::ProxyRequest(mut event) => {
                event.api_family = "openai_chat".into();
                event.prompt_tokens = Some(prompt);
                event.cache_read_tokens = Some(read);
                Event::ProxyRequest(event)
            }
            other => other,
        };
        db.write(vec![openai("o1", 1_000, 800)]);
        let share = |db: &Db| {
            db.reader()
                .live("", T0, T0 + 60 * MIN, 10)
                .unwrap()
                .upstream
                .cache_read_share
        };
        assert!((share(&db) - 0.8).abs() < 1e-9, "{}", share(&db));

        // Mixed with an Anthropic row (100 fresh + 300 read): 1,100 of 1,400.
        db.write(vec![proxied(T0 + 1, "", "a1", Some(200), 10.0)]);
        assert!(
            (share(&db) - 1_100.0 / 1_400.0).abs() < 1e-9,
            "{}",
            share(&db)
        );
    }

    /// A rewrite the proxy threw away never reached the provider. It is still
    /// a run — it counts, and so does what it was shown — but it saved
    /// nothing, on the live page as in the views.
    #[test]
    fn a_discarded_rewrite_saves_nothing_on_the_live_page() {
        let db = Db::new();
        db.write(vec![
            compression(T0, "", "kept", 1_000, 400),
            compression(T0 + 1, "", "thrown", 1_000, 100),
            Event::Discarded {
                tenant: "".into(),
                request_id: "thrown".into(),
            },
        ]);
        let live = db.reader().live("", T0, T0 + 60 * MIN, 10).unwrap();
        assert_eq!(live.totals.compressions, 2);
        assert_eq!(
            (live.totals.tokens_in, live.totals.saved_gross),
            (2_000, 600)
        );
        assert_eq!(
            live.timeline.iter().map(|p| p.saved_gross).sum::<i64>(),
            600
        );
        assert_eq!(live.by_model.iter().map(|m| m.saved).sum::<i64>(), 600);
    }

    fn fetched(time_ms: i64, tenant: &str, id: &str, tokens: u32) -> Event {
        Event::Retrieval(RetrievalEvent {
            context: None,
            time_ms,
            tenant: tenant.into(),
            request_id: Some(id.into()),
            surface: Surface::Proxy,
            reference: "k_abc".into(),
            found: true,
            expired: false,
            ranged: false,
            fragment_bytes: u64::from(tokens) * 4,
            fragment_chars: u64::from(tokens) * 4,
            fragment_tokens: tokens,
            returned_chars: u64::from(tokens) * 4,
            returned_tokens: tokens,
            withheld: false,
            range_status: None,
        })
    }

    #[test]
    fn the_timeline_has_about_sixty_points_and_whole_minutes_once_wide() {
        assert_eq!(bucket_for(60 * MIN), MIN, "an hour is one point a minute");
        assert_eq!(bucket_for(24 * 60 * MIN), 24 * MIN);
        assert_eq!(
            bucket_for(5 * MIN),
            5_000,
            "under a minute stays in seconds"
        );
        assert_eq!(bucket_for(10_000), 1_000, "never narrower than a second");
    }

    #[test]
    fn a_snapshot_joins_compressions_proxy_rows_and_retrievals() {
        let db = Db::new();
        db.write(vec![
            compression(T0, "", "r1", 1_000, 200),
            proxied(T0, "", "r1", Some(200), 100.0),
            compression(T0 + MIN, "", "r2", 500, 500),
            proxied(T0 + MIN, "", "r2", Some(502), 300.0),
            proxied(T0 + 2 * MIN, "", "r3", None, 50.0),
            fetched(T0 + MIN, "", "r2", 40),
        ]);
        let live = db.reader().live("", T0, T0 + 60 * MIN, 10).unwrap();

        let t = &live.totals;
        assert_eq!(t.compressions, 2);
        assert_eq!(
            t.proxy_requests, 3,
            "a passthrough is a request with no compression"
        );
        assert_eq!(
            (t.tokens_in, t.tokens_out, t.saved_gross),
            (1_500, 700, 800)
        );
        assert_eq!(t.retrieved_tokens, 40);
        assert_eq!(t.saved_net, 760);
        assert_eq!(t.refs_emitted, 4);
        assert!((t.ratio - 800.0 / 1_500.0).abs() < 1e-9);
        assert!((t.engine_ms_avg - 3.0).abs() < 1e-9);

        let u = &live.upstream;
        assert_eq!(
            (u.requests, u.status_2xx, u.status_5xx, u.no_status),
            (3, 1, 1, 1)
        );
        assert_eq!(u.errors, 1);
        assert_eq!(
            u.with_usage, 2,
            "a request that never got an answer reported no usage"
        );
        assert_eq!((u.prompt_tokens, u.cache_read_tokens), (200, 600));
        assert!((u.cache_read_share - 600.0 / 800.0).abs() < 1e-9);
        assert_eq!(u.total_ms.samples, 3);
        assert_eq!(u.total_ms.p50, Some(100.0));
        assert_eq!(u.total_ms.max, Some(300.0));

        assert_eq!(live.by_model[0].model, "glm-5.3");
        assert_eq!(live.by_type[0].content_type, "log");
        assert_eq!(live.skipped_by_reason[0].reason, "protected:frozen");
        assert_eq!(live.skipped_by_reason[0].messages, 4);
        assert_eq!(live.retrievals.hits, 1);
    }

    #[test]
    fn recent_lists_newest_first_with_what_was_compressed_for_each() {
        let db = Db::new();
        let mut api =
            OptimizationEvent::new(T0 + 3 * MIN, "", "api-1", Surface::Api, Mode::Recoverable);
        api.tokens_in = 50;
        api.tokens_out = 10;
        db.write(vec![
            compression(T0, "", "r1", 1_000, 200),
            proxied(T0, "", "r1", Some(200), 100.0),
            proxied(T0 + MIN, "", "r2", Some(200), 90.0),
            Event::Optimization(api),
        ]);
        let live = db.reader().live("", T0, T0 + 60 * MIN, 10).unwrap();
        let ids: Vec<&str> = live.recent.iter().map(|r| r.request_id.as_str()).collect();
        assert_eq!(ids, ["api-1", "r2", "r1"]);
        assert_eq!(live.recent[0].surface, "api");
        assert_eq!(
            live.recent[2].saved, 800,
            "the proxy row carries its compression"
        );
        assert_eq!(live.recent[1].saved, 0, "and a passthrough shows none");
        assert_eq!(live.recent[2].status, Some(200));

        let two = db.reader().live("", T0, T0 + 60 * MIN, 2).unwrap();
        assert_eq!(two.recent.len(), 2, "the limit holds across both sources");
    }

    #[test]
    fn rates_count_only_the_trailing_window() {
        let db = Db::new();
        let now = T0 + 30 * MIN;
        db.write(vec![
            proxied(now - 30_000, "", "a", Some(200), 10.0),
            compression(now - 30_000, "", "a", 600, 0),
            proxied(now - 4 * MIN, "", "b", Some(200), 10.0),
            proxied(now - 20 * MIN, "", "c", Some(200), 10.0),
        ]);
        let live = db.reader().live("", T0, now, 0).unwrap();
        let by: std::collections::BTreeMap<&str, &RateWindow> =
            live.rates.iter().map(|r| (r.window.as_str(), r)).collect();
        assert_eq!(by["1m"].proxy_requests, 1);
        assert_eq!(by["5m"].proxy_requests, 2);
        assert_eq!(by["15m"].proxy_requests, 2, "twenty minutes ago is outside");
        assert!((by["1m"].requests_per_min - 1.0).abs() < 1e-9);
        assert!((by["1m"].saved_per_min - 600.0).abs() < 1e-9);
        assert!(live.recent.is_empty(), "a zero limit asks for no rows");
    }

    #[test]
    fn the_timeline_is_aligned_to_the_window_and_counts_both_kinds() {
        let db = Db::new();
        db.write(vec![
            compression(T0 + 10_000, "", "a", 100, 50),
            proxied(T0 + 10_000, "", "a", Some(200), 1.0),
            proxied(T0 + 2 * MIN + 1, "", "b", Some(200), 1.0),
        ]);
        let live = db.reader().live("", T0, T0 + 60 * MIN, 0).unwrap();
        assert_eq!(live.bucket_ms, MIN);
        let points: Vec<(i64, u64, u64)> = live
            .timeline
            .iter()
            .map(|p| (p.bucket_ms - T0, p.compressions, p.proxy_requests))
            .collect();
        assert_eq!(points, [(0, 1, 1), (2 * MIN, 0, 1)]);
        assert_eq!(live.timeline[0].saved_gross, 50);
    }

    #[test]
    fn another_tenants_traffic_is_not_in_the_snapshot() {
        let db = Db::new();
        db.write(vec![
            compression(T0, "team-a", "a", 100, 10),
            proxied(T0, "team-a", "a", Some(200), 5.0),
            compression(T0, "team-b", "b", 900, 10),
            proxied(T0, "team-b", "b", Some(500), 5.0),
        ]);
        let live = db.reader().live("team-a", T0, T0 + MIN, 10).unwrap();
        assert_eq!(live.totals.tokens_in, 100);
        assert_eq!(live.upstream.status_5xx, 0);
        assert_eq!(live.recent.len(), 1);
    }

    #[test]
    fn percentiles_take_the_nearest_rank_the_sql_offsets_did() {
        let p = percentiles((1..=100).rev().map(f64::from).collect());
        assert_eq!(p.samples, 100);
        assert_eq!(
            (p.p50, p.p95, p.p99, p.max),
            (Some(50.0), Some(95.0), Some(99.0), Some(100.0))
        );
        let one = percentiles(vec![7.0]);
        assert_eq!((one.p50, one.max), (Some(7.0), Some(7.0)));
        assert_eq!(percentiles(Vec::new()).samples, 0);
    }

    #[test]
    fn an_empty_window_is_zeros_not_an_error() {
        let db = Db::new();
        let live = db.reader().live("", T0, T0 + MIN, 10).unwrap();
        assert_eq!(live.totals.compressions, 0);
        assert_eq!(live.upstream.total_ms.samples, 0);
        assert_eq!(live.upstream.total_ms.p95, None);
        assert!(live.timeline.is_empty() && live.recent.is_empty());
    }
}

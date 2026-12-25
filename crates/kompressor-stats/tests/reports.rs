//! Every report of [`StatsReader`], whole, against a committed snapshot.
//!
//! The tests beside each report assert the fields they are about. This one
//! asserts all of them: one database is filled the same way every time, each
//! report is asked for once over fixed windows, and its JSON must equal
//! `tests/fixtures/reports/<name>.json` to the last digit. It is what says a
//! report split into smaller functions still says the same thing.
//!
//! A snapshot is never written by a plain run; a missing one fails. After a
//! change that is meant to change a report:
//!
//! ```text
//! KOMPRESSOR_RECORD_REPORTS=1 cargo test -p kompressor-stats --test reports
//! ```
//!
//! and read the diff before committing it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kompressor_engine::types::Mode;
use kompressor_stats::breakdown::ConversationOrder;
use kompressor_stats::context::{
    DRIFT_BETA, DRIFT_HISTORY, DRIFT_SYSTEM, DRIFT_TOOL_DEFS, DRIFT_TOOL_ORDER, PrefixObservation,
    ProxyTiming, RunContext, Volatile,
};
use kompressor_stats::dashboards::{StoredRef, TrendBucket};
use kompressor_stats::health::{BackupWatch, Runtime};
use kompressor_stats::history::HistoryFilter;
use kompressor_stats::quality::QualityRuntime;
use kompressor_stats::{
    BackupEvent, Bucket, Event, MaintenanceEvent, OptimizationEvent, ProtectedRefEvent,
    ProxyRequestEvent, RetrievalEvent, StatsConfig, StatsReader, StatsWriter, StoreSample, Surface,
};
use serde_json::{Value, json};

const RECORD: &str = "KOMPRESSOR_RECORD_REPORTS";

const SEC: i64 = 1_000;
const MIN: i64 = 60 * SEC;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;
/// A UTC midnight.
const T0: i64 = 1_700_006_400_000;
const DAYS: i64 = 8;
/// Days before this one are folded into the daily archive.
const ARCHIVED: i64 = 3;
/// The window most reports are asked about: the last two days.
const FROM: i64 = T0 + (DAYS - 2) * DAY;
const TO: i64 = T0 + DAYS * DAY;

const TENANT: &str = "acme";

// ------------------------------------------------------------------- seed

/// Who a conversation talks to.
struct Route {
    family: &'static str,
    model: Option<&'static str>,
    provider: &'static str,
    upstream: &'static str,
    mode: Mode,
    /// Whether it writes one-hour cache entries.
    long: bool,
}

const ROUTES: [Route; 6] = [
    Route {
        family: "anthropic_messages",
        model: Some("claude-opus-5-5"),
        provider: "anthropic",
        upstream: "https://api.anthropic.com",
        mode: Mode::Recoverable,
        long: false,
    },
    Route {
        family: "anthropic_messages",
        model: Some("claude-sonnet-5-5"),
        provider: "anthropic",
        upstream: "https://api.anthropic.com",
        mode: Mode::Recoverable,
        long: true,
    },
    Route {
        family: "openai_chat",
        model: Some("gpt-5.5"),
        provider: "openai",
        upstream: "https://api.openai.com",
        mode: Mode::Aggressive,
        long: false,
    },
    Route {
        family: "openai_responses",
        model: Some("gpt-5.5-codex"),
        provider: "openrouter",
        upstream: "https://openrouter.ai",
        mode: Mode::Recoverable,
        long: false,
    },
    Route {
        family: "anthropic_messages",
        model: Some("claude-haiku-5-5"),
        provider: "bedrock",
        upstream: "https://bedrock.example",
        mode: Mode::Lossless,
        long: false,
    },
    Route {
        family: "anthropic_messages",
        model: None,
        provider: "anthropic",
        upstream: "https://api.anthropic.com",
        mode: Mode::Recoverable,
        long: false,
    },
];

/// What a turn found of the prefix the turn before it left.
#[derive(Clone, Copy, PartialEq)]
enum Found {
    All,
    Third,
    None,
    /// A side conversation with a shorter history.
    Branch,
    /// The provider answered with an error and no usage.
    Failed,
}

/// One turn: the pause before it, what it found, and the pings sent in the
/// pause as (minutes after the turn before, whether they found the prefix).
struct Step {
    pause: i64,
    found: Found,
    output: u32,
    pings: &'static [(i64, bool)],
    drift_in: u8,
    drift_out: u8,
    repaired: u8,
}

const fn step(pause: i64, found: Found, output: u32, pings: &'static [(i64, bool)]) -> Step {
    Step {
        pause,
        found,
        output,
        pings,
        drift_in: 0,
        drift_out: 0,
        repaired: 0,
    }
}

const fn drifted(step: Step, drift_in: u8, drift_out: u8, repaired: u8) -> Step {
    Step {
        drift_in,
        drift_out,
        repaired,
        ..step
    }
}

/// Every conversation runs through this once: about two and a half hours.
const SCRIPT: [Step; 16] = [
    // An opening that produced nothing, then a pause nobody could cover.
    step(0, Found::None, 0, &[]),
    step(7, Found::None, 40, &[]),
    step(1, Found::All, 310, &[]),
    drifted(step(2, Found::Third, 120, &[]), DRIFT_SYSTEM, 0, 0),
    // Bridged, not needed, never pinged, and pinged in vain.
    step(12, Found::All, 95, &[(4, true), (8, true)]),
    step(4, Found::All, 60, &[(3, true)]),
    step(9, Found::None, 210, &[]),
    step(15, Found::None, 75, &[(4, true), (13, false)]),
    step(75, Found::None, 480, &[]),
    drifted(step(1, Found::Third, 33, &[]), 0, DRIFT_TOOL_DEFS, 0),
    drifted(
        step(2, Found::All, 51, &[]),
        DRIFT_TOOL_ORDER | DRIFT_BETA,
        0,
        DRIFT_TOOL_ORDER | DRIFT_BETA,
    ),
    step(1, Found::Branch, 22, &[]),
    step(3, Found::Failed, 0, &[]),
    step(2, Found::All, 140, &[]),
    drifted(step(1, Found::Third, 64, &[]), DRIFT_HISTORY, 0, 0),
    step(6, Found::Third, 88, &[]),
];

/// Pings after the last turn, for a client that never came back.
const TRAILING: [i64; 2] = [4, 8];

/// A small fixed generator: varied figures, the same every run.
struct Noise(u64);

impl Noise {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }

    /// Milliseconds with a fraction, as a clock gives them.
    fn ms(&mut self, from: u64, spread: u64) -> f64 {
        (from + self.below(spread)) as f64 + self.below(1_000) as f64 / 1_000.0
    }
}

/// Which turn of which conversation a row belongs to.
struct Turn<'a> {
    day: i64,
    /// Index into [`ROUTES`].
    at: usize,
    turn: usize,
    id: &'a str,
    messages: u32,
}

fn context(day: i64, route: usize) -> RunContext {
    RunContext {
        build_version: format!("2.{}.{}", 5 + day / 3, route % 2),
        config_fingerprint: format!("fp-{}", day / 4),
        experiment_id: (route == 1).then(|| "adaptive-ttl".to_string()),
        run_id: format!("run-{day}"),
        settings: json!({"engine": {"mode": "recoverable"}, "proxy": {"compress": day != 5}}),
    }
}

fn handle(n: u64) -> String {
    format!("k_{n:012}")
}

fn request(time_ms: i64, id: &str, route: &Route) -> ProxyRequestEvent {
    ProxyRequestEvent {
        context: None,
        timing: None,
        prefix: None,
        time_ms,
        tenant: TENANT.into(),
        request_id: id.into(),
        api_family: route.family.into(),
        model: route.model.map(str::to_string),
        upstream: route.upstream.into(),
        status: Some(200),
        stream: true,
        strip_usage: false,
        prompt_tokens: None,
        completion_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        shadow_prompt_tokens: None,
        conversation: None,
        retrieve_rounds: 0,
        retrieve_tokens_injected: 0,
        upstream_ms: None,
        total_ms: None,
        error: None,
        keep_warm: false,
    }
}

/// Fill in usage as the route's provider reports it: `fresh`, `read` and
/// `written` are disjoint here, and OpenAI's prompt includes its cached part.
fn bill(p: &mut ProxyRequestEvent, route: &Route, fresh: u32, read: u32, written: u32) {
    p.cache_read_tokens = Some(read);
    if route.family == "anthropic_messages" {
        p.prompt_tokens = Some(fresh);
        p.cache_write_tokens = Some(written);
        p.cache_write_1h_tokens = Some(if route.long { written } else { 0 });
    } else {
        p.prompt_tokens = Some(fresh + read + written);
    }
}

/// One conversation, its pings, engine runs and retrievals.
fn conversation(out: &mut Vec<Event>, noise: &mut Noise, day: i64, at: usize) {
    let route = &ROUTES[at];
    let name = format!("{:016x}", 0xa000 + day * 16 + at as i64);
    // Offsets no two conversations share, so that no two rows tie on time.
    let mut end = T0 + day * DAY + at as i64 * (3 * HOUR + 40 * MIN) + at as i64 * 37 + 11;
    let mut held = 0_u32;
    let mut messages = 1_u32;
    // Zero-token pings where the deployment sends them, one-token elsewhere.
    let ping_output = u32::from(at % 2 == 1);
    let mut pinged = 0;
    let mut ping = |out: &mut Vec<Event>, noise: &mut Noise, time: i64, held: u32, warm: bool| {
        let mut p = request(time, &format!("d{day}-c{at}-p{pinged}"), route);
        pinged += 1;
        p.keep_warm = true;
        p.stream = false;
        p.conversation = Some(name.clone());
        p.completion_tokens = Some(ping_output);
        p.upstream_ms = Some(noise.ms(300, 500));
        p.context = Some(context(day, at));
        if warm {
            bill(&mut p, route, 3, held, 0);
        } else {
            bill(&mut p, route, 3, 0, held);
        }
        if day == DAYS - 1 && pinged == 7 {
            p.status = Some(529);
            p.error = Some("overloaded_error".into());
        }
        out.push(p.into());
    };

    for (turn, step) in SCRIPT.iter().enumerate() {
        for (after, warm) in step.pings {
            ping(out, noise, end + after * MIN, held, *warm);
        }
        let time = end + step.pause * MIN;
        let id = format!("d{day}-c{at}-t{turn}");
        let grown = 2_400 + noise.below(1_900) as u32 + if turn == 0 { 24_000 } else { 0 };
        messages += 2;

        let mut p = request(time, &id, route);
        p.conversation = (at != 5 || turn > 3).then(|| name.clone());
        p.completion_tokens = Some(step.output);
        p.context = (at != 5 || turn % 2 == 0).then(|| context(day, at));
        p.strip_usage = turn == 13;
        p.shadow_prompt_tokens = (at == 0 && turn == 4).then_some(held + 9_000);
        let took = noise.ms(700, 4_000);
        p.upstream_ms = Some(took);
        p.total_ms = Some(took + noise.ms(5, 60));
        let (read, written) = match step.found {
            Found::All => (held, grown),
            Found::Third => (held / 3, held - held / 3 + grown),
            Found::None => (0, held + grown),
            Found::Branch => (8_192.min(held), 1_300),
            Found::Failed => (0, 0),
        };
        let fresh = 5 + noise.below(90) as u32;
        let mut timing = ProxyTiming::default();
        if step.found == Found::Failed {
            p.status = Some(if at.is_multiple_of(2) { 529 } else { 429 });
            p.error = Some(format!("upstream error, request req_{day}{at}{turn}"));
            p.completion_tokens = None;
            timing.record_attempt(900.0, 905.0, Some(503), false);
            timing.record_attempt(took, took + 910.0, p.status, false);
        } else {
            bill(&mut p, route, fresh, read, written);
            if turn == 10 {
                timing.record_attempt(200.0, 200.0, None, true);
            }
            timing.record_attempt(took / 3.0, took / 2.0, Some(200), false);
        }

        let asks = if turn % 4 == 2 {
            1 + noise.below(4) as u32
        } else {
            0
        };
        p.retrieve_rounds = asks;
        for ask in 0..asks {
            let tokens = 150 + noise.below(900) as u32;
            timing.record_retrieval(noise.ms(1, 9));
            let fate = noise.below(10);
            let (found, withheld) = (fate < 7, fate == 9);
            let ranged = fate % 3 == 1;
            let mut e = retrieval(time + 200 + i64::from(ask), &id, noise.below(25));
            e.context = (turn == 2).then(|| context(day, at));
            e.found = found;
            e.expired = fate == 7;
            e.withheld = withheld;
            e.ranged = ranged;
            e.range_status = (ranged && at != 4).then(|| "served".to_string());
            e.fragment_tokens = tokens * 2;
            e.fragment_chars = u64::from(tokens) * 8;
            e.fragment_bytes = u64::from(tokens) * 8 + 3;
            e.returned_tokens = if found { tokens } else { 12 };
            e.returned_chars = u64::from(e.returned_tokens) * 4;
            p.retrieve_tokens_injected += e.returned_tokens;
            out.push(e.into());
        }
        // Turns the proxy never timed are part of any real window.
        p.timing = (turn != 5).then_some(timing);
        let here = Turn {
            day,
            at,
            turn,
            id: &id,
            messages,
        };
        p.prefix = (at != 4 || turn % 3 != 0).then(|| observation(step, &here, time - end));

        if turn % 5 != 3 {
            out.push(run(noise, &here, time - 40).into());
            if turn == 9 && at == 2 {
                // Two runs under one id: a per-request join keeps one.
                let mut again = run(noise, &here, time - 20);
                again.engine_ms = 3.25;
                out.push(again.into());
            }
        }
        if turn == 14 && at < 3 {
            out.push(Event::ProtectedRefs(ProtectedRefEvent {
                time_ms: time - 30,
                tenant: TENANT.into(),
                request_id: Some(id.clone()),
                refs: vec![handle(noise.below(25)), handle(noise.below(25))],
                reasons: vec!["protected:recent".into(), "protected:frozen".into()],
                messages: 3,
                touched: 1,
            }));
        }
        end = time + p.total_ms.unwrap_or(0.0) as i64;
        out.push(p.into());
        if turn == 6 && at == 3 {
            out.push(Event::Discarded {
                tenant: TENANT.into(),
                request_id: id,
            });
        } else if turn == 4 && at == 0 {
            out.push(Event::Replayed {
                tenant: TENANT.into(),
                request_id: id,
                tokens: 420,
                chars: 1_680,
            });
        }
        match step.found {
            Found::Branch => messages += 10,
            Found::Failed => {}
            _ => held += grown,
        }
    }
    for after in TRAILING {
        ping(out, noise, end + after * MIN, held, true);
    }
}

/// What the proxy saw of the turn's prefix.
fn observation(step: &Step, here: &Turn<'_>, idle: i64) -> PrefixObservation {
    let Turn {
        day,
        at,
        turn,
        messages,
        ..
    } = *here;
    let route = &ROUTES[at];
    let text = 9_000 * turn as u32 + 4_000;
    let tools = [38_000, 21_000, 9_000, 30_000, 2_500, 14_000][at];
    let count = [31, 18, 9, 24, 3, 12][at];
    let lapsed = step.found == Found::None && turn > 0;
    // Recompacted on the provider's answer, or ahead of it; once wrongly.
    let recompacted = match (at, turn) {
        (0, 8) => Some("observed"),
        (1, 6) | (0, 4) => Some("predicted"),
        _ => None,
    };
    let openai = route.family != "anthropic_messages";
    PrefixObservation {
        compared: turn > 0 && turn != 11,
        drift_in: step.drift_in,
        drift_out: step.drift_out,
        repaired: step.repaired,
        history_in_at: (step.drift_in & DRIFT_HISTORY != 0).then_some(messages / 2),
        history_out_at: None,
        body_bytes: 26_000 + tools + text * 3 / 2,
        system_bytes: 24_000,
        tools_bytes: tools,
        tools_count: count,
        tools_deferred: if at == 1 { 7 } else { 0 },
        opening_bytes: if at == 0 { 60_000 } else { 0 },
        tool_search: at == 1,
        messages_bytes: text * 3 / 2,
        messages_count: messages,
        text_bytes: text,
        reasoning_bytes: if at == 2 { text / 3 } else { 0 },
        volatile: (at == 3 || turn == 3).then_some(Volatile {
            timestamps: u8::from(at == 3),
            dates: 1,
            uuids: u8::from(turn % 4 == 0),
            jwts: 0,
        }),
        idle_ms: (turn > 0).then_some(idle as u64),
        was_warm: turn > 0,
        continues: (turn > 0).then_some(turn != 11),
        shared_read: if at == 0 { 12_000 } else { 0 },
        lifetime_s: match (openai, route.long) {
            (true, _) => None,
            (false, true) => Some(3_600),
            (false, false) => Some(300),
        },
        recompacted: recompacted.map(str::to_string),
        ledger_reads: if recompacted.is_some() {
            3 + turn as u32
        } else {
            0
        },
        tools_compacted_bytes: if day >= 6 && at == 3 { 4_100 } else { 0 },
        reasoning_elided_bytes: if at == 2 && turn > 9 { 700 } else { 0 },
        client_cache_key: openai.then_some(at == 3),
        tools_compactable_bytes: tools / 9,
        stale_read_bytes: if lapsed { text / 8 } else { 0 },
        superseded_read_bytes: if lapsed { text / 12 } else { 0 },
        quiet_read_bytes: if lapsed { text / 10 } else { 0 },
    }
}

/// The engine run of one turn.
fn run(noise: &mut Noise, here: &Turn<'_>, time_ms: i64) -> OptimizationEvent {
    let Turn {
        day,
        at,
        turn,
        id,
        messages,
    } = *here;
    let route = &ROUTES[at];
    let mut e = OptimizationEvent::new(time_ms, TENANT, id, Surface::Proxy, route.mode);
    e.context = Some(context(day, at));
    e.api_family = Some(route.family.into());
    e.model = route.model.map(str::to_string);
    e.provider = Some(route.provider.into());
    let rewrote = turn % 4 != 2;
    e.tokens_in = 6_000 + noise.below(9_000) as u32;
    e.tokens_out = if rewrote {
        e.tokens_in - e.tokens_in / 4 - noise.below(800) as u32
    } else {
        e.tokens_in
    };
    e.chars_in = u64::from(e.tokens_in) * 4;
    e.chars_out = u64::from(e.tokens_out) * 4;
    e.messages_total = messages;
    e.messages_compressed = if rewrote { 1 + turn as u32 % 3 } else { 0 };
    // Two turns find the freeze lifted and rewrite what was cached.
    e.frozen_messages = if matches!(turn, 7 | 9) {
        1
    } else {
        messages.saturating_sub(2)
    };
    e.messages_skipped = messages - e.messages_compressed.min(messages);
    e.refs_emitted = if route.mode == Mode::Recoverable {
        e.messages_compressed
    } else {
        0
    };
    e.ref_bytes_emitted = u64::from(e.refs_emitted) * 5_000;
    if rewrote {
        let kinds = ["json", "log", "code", "diff"];
        e.content_types = [
            (kinds[turn % 4].to_string(), 1),
            (kinds[(turn + at) % 4].to_string(), 2),
        ]
        .into();
    }
    e.protected_by_reason = [("recent".to_string(), 1)].into();
    let mut skip = |reason: &str, messages: u32, tokens: u32| {
        e.skipped_by_reason.insert(reason.into(), messages);
        e.skipped_tokens_by_reason.insert(reason.into(), tokens);
    };
    skip(
        "protected:frozen",
        messages / 2,
        1_000 + noise.below(2_000) as u32,
    );
    skip("below_min_chars", 2, 40 + turn as u32);
    skip("declined:text", 1, 300 + noise.below(700) as u32);
    match turn % 4 {
        0 => skip("retrieved_before", 1, 510),
        1 => skip("protected:recent", 1, 260),
        2 => skip("opaque", 1, 90),
        _ => skip("below_min_saving", 1, 130),
    }
    e.engine_ms = noise.ms(1, if turn == 8 { 900 } else { 40 });
    e.outcome = Some(
        match (rewrote, turn) {
            (false, _) => "unchanged",
            (true, 12) => "discarded",
            _ => "compressed",
        }
        .into(),
    );
    e
}

fn retrieval(time_ms: i64, id: &str, reference: u64) -> RetrievalEvent {
    RetrievalEvent {
        context: None,
        time_ms,
        tenant: TENANT.into(),
        request_id: Some(id.into()),
        surface: Surface::Proxy,
        reference: handle(reference),
        found: true,
        expired: false,
        ranged: false,
        fragment_bytes: 4_000,
        fragment_chars: 4_000,
        fragment_tokens: 1_000,
        returned_chars: 2_000,
        returned_tokens: 500,
        withheld: false,
        range_status: None,
    }
}

/// What a day holds besides conversations: relayed traffic, a failure burst,
/// the other surfaces, and the store's own samples.
fn surroundings(out: &mut Vec<Event>, noise: &mut Noise, day: i64) {
    let start = T0 + day * DAY;
    let relay = |time: i64, id: String, status: Option<u16>, error: Option<&str>| {
        let mut p = request(time, &id, &ROUTES[0]);
        p.api_family = "passthrough".into();
        p.model = None;
        p.status = status;
        p.error = error.map(str::to_string);
        p.total_ms = Some(30.5);
        p
    };
    for (n, status) in [200, 304, 304, 302, 404, 200, 500].into_iter().enumerate() {
        let time = start + 5 * HOUR + n as i64 * 7 * MIN + 3;
        out.push(relay(time, format!("d{day}-relay{n}"), Some(status), None).into());
    }
    // A relayed WebSocket session: one row, a run per frame.
    let session = format!("d{day}-ws");
    let time = start + 9 * HOUR + 17;
    let framed = Turn {
        day,
        at: 3,
        turn: 1,
        id: &session,
        messages: 5,
    };
    for frame in 0..4 {
        out.push(run(noise, &framed, time + frame * 900).into());
    }
    out.push(relay(time, session.clone(), Some(101), None).into());

    // Rate limits, server errors and silence in a row; the count differs by
    // day so that no two messages tie.
    let burst = start + 14 * HOUR + 23;
    for n in 0..(4 + day) {
        let mut p = request(
            burst + n * 11 * SEC,
            &format!("d{day}-burst{n}"),
            &ROUTES[2],
        );
        let (status, error) = match n % 3 {
            0 => (Some(429), "rate limited, retry in 12 s"),
            1 => (Some(503), "service unavailable"),
            _ => (None, "connection reset by peer"),
        };
        p.status = status;
        p.error = Some(error.into());
        p.upstream_ms = Some(noise.ms(50, 900));
        p.total_ms = p.upstream_ms;
        let mut timing = ProxyTiming::default();
        timing.record_attempt(50.0, 51.0, status, status.is_none());
        timing.record_attempt(60.0, 130.0, status, status.is_none());
        p.timing = Some(timing);
        out.push(p.into());
    }
    // A client that hung up, and an answer that broke off.
    for (n, error) in ["client disconnected after 3 events", "stream ended early"]
        .into_iter()
        .enumerate()
    {
        let time = start + 16 * HOUR + n as i64 * MIN + 41;
        let mut p = request(time, &format!("d{day}-cut{n}"), &ROUTES[0]);
        p.error = Some(error.into());
        bill(&mut p, &ROUTES[0], 900, 0, 0);
        p.total_ms = Some(noise.ms(100, 100));
        out.push(p.into());
    }

    for (n, surface) in [Surface::Api, Surface::Mcp, Surface::Cli]
        .into_iter()
        .enumerate()
    {
        let time = start + 18 * HOUR + n as i64 * 13 * MIN + 59;
        let id = format!("d{day}-s{n}");
        let here = Turn {
            day,
            at: 4,
            turn: n,
            id: &id,
            messages: 4,
        };
        let mut e = run(noise, &here, time);
        e.surface = surface;
        e.context = None;
        e.provider = None;
        e.outcome = (n != 0).then(|| "compressed".to_string());
        out.push(e.into());
        let mut ask = retrieval(time + 5, &id, 3 + n as u64);
        ask.surface = surface;
        if surface == Surface::Mcp {
            ask.request_id = None;
        }
        out.push(ask.into());
    }

    for n in 0..4 {
        out.push(
            StoreSample {
                time_ms: start + n * 6 * HOUR,
                live_refs: 40 + day * 9 + n,
                live_bytes: 200_000 + day * 55_000 + n * 7_001,
            }
            .into(),
        );
    }
    out.push(Event::Backup(BackupEvent {
        time_ms: start + 2 * HOUR,
        origin: "schedule".into(),
        destination: format!("/backups/{day}.tar.gz"),
        bytes: 1_000_000 + day * 777,
        databases: 2,
        ok: day != DAYS - 1,
        error: (day == DAYS - 1).then(|| "disk full".to_string()),
    }));
    out.push(Event::Maintenance(MaintenanceEvent {
        time_ms: start + 3 * HOUR,
        action: if day % 2 == 0 { "optimize" } else { "vacuum" }.into(),
        target: "stats".into(),
        origin: "schedule".into(),
        actor: None,
        took_ms: 120 + day,
        ok: day != 4,
        bytes_before: Some(9_000_000),
        bytes_after: Some(8_000_000 - day * 1_000),
        detail: None,
        error: (day == 4).then(|| "database is locked".to_string()),
    }));
    // Another tenant, using an id of this one: in no figure asked for here.
    let mut other = request(start + HOUR, &format!("d{day}-c0-t2"), &ROUTES[0]);
    other.tenant = "globex".into();
    bill(&mut other, &ROUTES[0], 77_777, 77_777, 77_777);
    out.push(other.into());
}

fn seed(path: &Path) {
    let mut writer = StatsWriter::open(&StatsConfig::at(path)).unwrap();
    let mut noise = Noise(20_231_115);
    for day in 0..DAYS {
        let mut batch = Vec::new();
        for at in 0..ROUTES.len() {
            conversation(&mut batch, &mut noise, day, at);
        }
        surroundings(&mut batch, &mut noise, day);
        writer.write_batch(&batch).unwrap();
    }
    // Rows from before skipped tokens and prefixes were recorded.
    let legacy = writer
        .connection()
        .execute(
            "UPDATE optimization_events SET skipped_tokens_by_reason = NULL
              WHERE request_id LIKE '%-c4-t1_'",
            [],
        )
        .unwrap();
    assert!(legacy > 0);
    writer.maintain(T0 + ARCHIVED * DAY).unwrap();
}

/// The ref store's bookkeeping, for the reports that are handed it. Handles
/// past those ever asked for were never asked for.
fn census() -> Vec<StoredRef> {
    let kinds = ["json", "log", "code", "diff", "text"];
    (0..32_u64)
        .map(|n| {
            let created_at = (FROM / SEC) as u64 + n * 3_601;
            StoredRef {
                id: format!("{n:012}"),
                kind: kinds[n as usize % kinds.len()].into(),
                bytes: 900 + n * 131,
                created_at,
                last_accessed: created_at + n * 60,
                expires_at: created_at + 86_400,
                expired: n % 7 == 0,
            }
        })
        .collect()
}

// ---------------------------------------------------------------- reports

/// Every public report, by the name of its snapshot.
fn reports(r: &StatsReader) -> Vec<(&'static str, Value)> {
    let (t, from, to) = (TENANT, FROM, TO);
    let store = census();
    let runtime = Runtime {
        now_ms: TO + MIN,
        stats_dropped: 3,
        inflight_limit: 8,
        inflight_free: 1,
        store_max_bytes: 700_000,
        backup: BackupWatch {
            max_age_ms: Some(DAY),
            last_ok_ms: None,
            last_failed_ms: None,
        },
    };
    let quality = QualityRuntime {
        now_ms: TO + MIN,
        stats_dropped: 3,
        retention_days: 30,
    };
    let everything = HistoryFilter::default();
    let filtered = HistoryFilter {
        model: Some("claude-sonnet-5-5".into()),
        surface: Some("proxy".into()),
        experiment_id: Some("adaptive-ttl".into()),
        ..HistoryFilter::default()
    };
    // Conversations of the last day.
    let conversation = format!("{:016x}", 0xa000 + (DAYS - 1) * 16);
    let request = format!("d{}-c0-t10", DAYS - 1);
    let session = r.session_since(from).unwrap();

    macro_rules! list {
        ($($name:literal => $call:expr,)*) => {
            vec![$(($name, serde_json::to_value($call.expect($name)).expect($name)),)*]
        };
    }
    let mut out = list! {
        "activity" => r.activity(t, from, to),
        "advisor" => r.advisor(t, from, to),
        "analysis" => r.analysis(t, from, to, None),
        "analysis_conversation" => r.analysis(t, from, to, Some(&conversation)),
        "backups" => r.backups(5),
        "backups_until" => r.backups_until(2, from),
        "by_provider" => r.by_provider(t, from, to),
        "by_type" => r.by_type(t, from, to),
        "cache" => r.cache(t, from, to, 6, None),
        "cache_billing" => r.cache_billing(t, from, to),
        "cache_conversation" => r.cache(t, from, to, 1, Some(&conversation)),
        "cohorts" => r.cohorts(t, from, to),
        "compare_history" => r.compare_history(t, (from, to), (T0, from), &everything),
        "compression_cache" => r.compression_cache(t, from, to, 5),
        "compression_yield" => r.compression_yield(t, from, to, &store, false),
        "context_growth" => r.context_growth(t, from, to),
        "conversations_by_cost" => r.conversations(t, from, to, ConversationOrder::Cost, 4),
        "conversations_by_recent" => r.conversations(t, from, to, ConversationOrder::Recent, 4),
        "conversations_by_saved" => r.conversations(t, from, to, ConversationOrder::Saved, 4),
        "conversations_by_turns" => r.conversations(t, from, to, ConversationOrder::Turns, 4),
        "engine" => r.engine(t, from, to),
        "health" => r.health(t, from, to, &store, false, &runtime),
        "histogram_day" => r.histogram(t, from, to, Bucket::Day),
        "histogram_hour" => r.histogram(t, to - DAY, to, Bucket::Hour),
        "history" => r.history(t, T0, to, &everything),
        "history_filtered" => r.history(t, T0, to, &filtered),
        "keep_warm" => r.keep_warm(t, from, to, 8),
        "last_backup" => r.last_backup(),
        "last_backup_until" => r.last_backup_until(from),
        "latency_analysis" => r.latency_analysis(t, from, to),
        "latest_maintenance" => r.latest_maintenance(),
        "live" => r.live(t, from, to, 12),
        "maintenance" => r.maintenance(5),
        "missed_savings" => r.missed_savings(t, from, to),
        "models" => r.models(t, from, to),
        "prefix" => r.prefix(t, from, to),
        "quality" => r.quality(t, from, to, &quality),
        "ref_history" => r.ref_history(t, "000000000003", 6),
        "request" => r.request(t, &request),
        "retrieval_analysis" => r.retrieval_analysis(t, from, to),
        "retrievals" => r.retrievals(t, from, to),
        "rollups" => r.rollups(t, "2023-11-15", "2023-11-17"),
        "skips" => r.skips(t, from, to),
        "store" => r.store(t),
        "store_health" => r.store_health(t, from, to, &store, false, (TO / SEC) as u64),
        "summary" => r.summary(t, from, to),
        "tool_overhead" => r.tool_overhead(t, from, to),
        "traffic" => r.traffic(t, from, to),
        "trends_day" => r.trends(t, T0, to, TrendBucket::Day),
        "trends_week" => r.trends(t, T0, to, TrendBucket::Week),
        "upstream_health" => r.upstream_health(t, from, to),
    };
    out.push((
        "session_since",
        json!({
            "proxy_requests": session.proxy_requests,
            "messages_compressed": session.messages_compressed,
            "saved_gross": session.saved_gross,
            "retrieved_tokens": session.retrieved_tokens,
        }),
    ));
    out
}

fn snapshots() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reports")
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap();
    text.push('\n');
    text
}

/// Where two texts part, for a failure that can be read.
fn first_difference(expected: &str, got: &str) -> String {
    let (mut old, mut new) = (expected.lines(), got.lines());
    for line in 1.. {
        let (old, new) = (old.next(), new.next());
        if old != new {
            return format!("line {line}: expected {old:?}, got {new:?}");
        }
        if old.is_none() {
            break;
        }
    }
    "only the line endings differ".to_string()
}

#[test]
fn every_report_says_what_its_snapshot_says() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    seed(&path);
    let reports = reports(&StatsReader::open(&path).unwrap());
    let record = std::env::var(RECORD).is_ok_and(|v| v == "1");
    if record {
        std::fs::create_dir_all(snapshots()).unwrap();
    }

    let mut wrong = Vec::new();
    for (name, report) in &reports {
        let file = snapshots().join(format!("{name}.json"));
        let got = pretty(report);
        if record {
            std::fs::write(&file, &got).unwrap();
            continue;
        }
        match std::fs::read_to_string(&file) {
            Ok(expected) if expected == got => {}
            Ok(expected) => wrong.push(format!("{name}: {}", first_difference(&expected, &got))),
            Err(e) => wrong.push(format!("{name}: no snapshot ({e})")),
        }
    }
    // A report that is no longer asked for must not leave its snapshot behind.
    let names: BTreeSet<String> = reports.iter().map(|(n, _)| format!("{n}.json")).collect();
    for entry in std::fs::read_dir(snapshots()).unwrap() {
        let file = entry.unwrap().file_name().into_string().unwrap();
        if !names.contains(&file) {
            wrong.push(format!("{file}: a snapshot of no report"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} reports differ; {RECORD}=1 records them anew if that is meant:\n{}",
        wrong.len(),
        reports.len(),
        wrong.join("\n")
    );
}

/// Snapshots of an empty window would hold still through any mistake. These
/// are the figures the seed is there to provoke.
#[test]
fn the_seed_reaches_what_the_reports_are_about() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.db");
    seed(&path);
    let reports = reports(&StatsReader::open(&path).unwrap());
    let figure = |report: &str, pointer: &str| -> f64 {
        let (_, value) = reports.iter().find(|(name, _)| *name == report).unwrap();
        let found = value.pointer(pointer);
        found
            .and_then(Value::as_f64)
            .unwrap_or_else(|| panic!("{report}{pointer} is {found:?}"))
    };
    for (report, pointer) in [
        ("cache", "/losses/ttl_expiry_events"),
        ("cache", "/losses/prefix_change_events"),
        ("cache", "/unattributed/requests"),
        ("keep_warm", "/bridged"),
        ("keep_warm", "/not_bridged"),
        ("keep_warm", "/unneeded"),
        ("keep_warm", "/trailing_pings"),
        ("keep_warm", "/unpinged_expired"),
        ("keep_warm", "/unarmable_expired"),
        ("keep_warm", "/warm"),
        ("keep_warm", "/cold"),
        ("keep_warm", "/failed"),
        ("compression_cache", "/excess/events"),
        ("compression_cache", "/likely/events"),
        ("compression_cache", "/ttl_losses"),
        ("prefix", "/losses/client/events"),
        ("prefix", "/losses/proxy/events"),
        ("prefix", "/losses/none_seen/events"),
        ("prefix", "/losses/unobserved/events"),
        ("prefix", "/recompactions/predicted_wrong"),
        ("prefix", "/volatile/conversations"),
        ("retrieval_analysis", "/withheld"),
        ("retrieval_analysis", "/expired"),
        ("retrieval_analysis", "/repeated_refs_total"),
        ("missed_savings", "/unrecorded"),
        ("missed_savings", "/reachable_distinct"),
        ("traffic", "/noise"),
        ("traffic", "/client_failures"),
        ("traffic", "/real_failures"),
        ("latency_analysis", "/errors"),
        ("upstream_health", "/bursts/0/failures"),
    ] {
        assert!(figure(report, pointer) > 0.0, "{report}{pointer} is zero");
    }
}

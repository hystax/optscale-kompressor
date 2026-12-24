use super::*;
use crate::auth::Identity;
use crate::config::Config;
use crate::retrieve::RetrieveRange;
use kompressor_engine::Mode;
use kompressor_engine::messages::{Message, PrefixCache};
use kompressor_engine::options::EngineOptionsPatch;
use kompressor_engine::types::Kind;
use kompressor_stats::events::Surface;
use kompressor_store::memory::MemoryRefStore;
use kompressor_store::types::Lookup;
use kompressor_store::types::Tenant;
use std::sync::Arc;

fn core() -> AppCore {
    let config = Config::default();
    AppCore::new(
        config,
        Arc::new(MemoryRefStore::new()),
        kompressor_stats::writer::null_sink(),
    )
}

/// The store's `kind` column used to read `text` for every row, because
/// one `PutMeta` covered the whole request.
#[test]
fn retained_fragments_keep_the_kind_they_were_elided_from() {
    let store = Arc::new(MemoryRefStore::new());
    let core = AppCore::new(
        Config::default(),
        store.clone(),
        kompressor_stats::writer::null_sink(),
    );
    let identity = Identity::anonymous();
    let options = core.options_for(&identity, None);
    let mut refs = options.collector();
    refs.set_kind(Kind::Json);
    let json = refs.stash("{\"a\": 1}").unwrap();
    refs.set_kind(Kind::SourceCode);
    let code = refs.stash("fn main() {}").unwrap();
    refs.set_kind(Kind::Json);
    let json2 = refs.stash("{\"b\": 2}").unwrap();

    assert!(core.retain_fragments(&identity, &refs, "req-1", &options));

    for (id, want) in [(json, "json"), (code, "source_code"), (json2, "json")] {
        match store.verify(&identity.tenant, &id).unwrap() {
            Lookup::Hit(record) => assert_eq!(record.kind, want),
            other => panic!("{id} not stored: {other:?}"),
        }
    }
}

fn log_payload(lines: usize) -> String {
    (0..lines)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker heartbeat seq={i}",
                i % 60
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A TTL `validate()` accepts must not overflow the lifetime it implies.
///
/// `EngineOptions::validate` admits any positive `u64`, including one a
/// per-request patch supplies, and retention multiplied it by
/// `ref_max_lifetime_multiplier` unchecked. A debug build panicked inside
/// compression — turning a working provider call into our 500, the one
/// thing the proxy's fail-open rule forbids — and a release build wrapped
/// to zero, retaining fragments that were expired the moment they were
/// advertised.
#[test]
fn a_huge_ttl_does_not_overflow_the_lifetime_it_implies() {
    let core = core();
    let identity = Identity::anonymous();
    let mut options = core.options_for(&identity, None);
    options.ref_ttl_seconds = 1u64 << 61;
    assert!(
        options.validate().is_ok(),
        "the fixture must be a TTL validation accepts, or this proves nothing"
    );

    let mut messages = vec![Message::text("user", log_payload(400))];
    let outcome = core.compress(
        &identity,
        &mut messages,
        &RequestInfo {
            request_id: "req-ttl",
            ..Default::default()
        },
        &options,
        0,
        "",
        Surface::Api,
        PrefixCache::Warm,
        &[],
        &[],
        1000,
    );
    assert!(
        outcome.stats.refs_emitted > 0,
        "the fragment must be retained, not dropped or wrapped to dead"
    );

    // And it is still there: a wrapped lifetime of zero made the handle
    // expire immediately, which reads as retention having succeeded.
    let body = match &messages[0].content {
        kompressor_engine::messages::MessageContent::Text(t) => t.clone(),
        _ => panic!("expected text"),
    };
    let handle = body
        .split("ref:")
        .nth(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| *c != ']' && *c != ' ')
                .collect::<String>()
        })
        .expect("a marker carries a handle");
    let got = core.retrieve(
        &identity,
        &handle,
        None,
        &RequestInfo {
            request_id: "req-ttl",
            ..Default::default()
        },
        Surface::Api,
    );
    assert!(
        got.found,
        "the fragment must outlive the request that minted it"
    );
}

#[test]
fn a_compression_retains_what_it_elided_and_hands_it_back() {
    let core = core();
    let identity = Identity::anonymous();
    let options = core.options_for(&identity, None);
    let mut messages = vec![Message::text("user", log_payload(400))];
    let outcome = core.compress(
        &identity,
        &mut messages,
        &RequestInfo {
            request_id: "req-1",
            ..Default::default()
        },
        &options,
        0,
        "",
        Surface::Api,
        PrefixCache::Warm,
        &[],
        &[],
        1000,
    );
    assert!(
        outcome.stats.refs_emitted > 0,
        "recoverable retains fragments"
    );

    let body = match &messages[0].content {
        kompressor_engine::messages::MessageContent::Text(t) => t.clone(),
        _ => panic!(),
    };
    let handle = body
        .split("ref:")
        .nth(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| *c != ']' && *c != ' ')
                .collect::<String>()
        })
        .expect("a marker carries a handle");

    let got = core.retrieve(
        &identity,
        &handle,
        None,
        &RequestInfo {
            request_id: "req-1",
            ..Default::default()
        },
        Surface::Api,
    );
    assert!(got.found, "the handle the model was given resolves");
    assert!(!got.content.unwrap().is_empty());
}

#[test]
fn recoverable_mode_does_not_ship_handles_evicted_on_write() {
    let config = Config::default();
    let core = AppCore::new(
        config,
        Arc::new(MemoryRefStore::new().with_max_bytes(1)),
        kompressor_stats::writer::null_sink(),
    );
    let input = log_payload(400);
    let options = core.options_for(&Identity::anonymous(), None);
    let (output, outcome) = core.compress_raw(
        &Identity::anonymous(),
        &input,
        None,
        &RequestInfo::default(),
        &options,
        Surface::Cli,
    );
    assert_eq!(output, input);
    assert_eq!(outcome.stats.refs_emitted, 0);
    assert_eq!(outcome.stats.tokens_out, outcome.stats.tokens_in);
}

/// A computed compression that is never published touches nothing.
///
/// This is what lets the proxy race compression against a deadline. A
/// `spawn_blocking` task cannot be cancelled, so the loser runs to
/// completion; the guarantee has to be that its result is inert until
/// someone publishes it. Before the split it was not: the abandoned task
/// retained fragments, filed savings for an output never forwarded, and
/// moved inline-promotion state.
#[test]
fn a_computed_compression_is_inert_until_it_is_published() {
    let (sink, captured) = kompressor_stats::writer::capturing_sink(64);
    let store = Arc::new(MemoryRefStore::new());
    let core = AppCore::new(Config::default(), store.clone(), sink);
    let identity = Identity::anonymous();
    let options = core.options_for(&identity, None);
    let mut messages = vec![Message::text("user", log_payload(400))];

    let computed = core.compress_only(
        &mut messages,
        &options,
        0,
        "",
        PrefixCache::Warm,
        &[],
        &[],
        1000,
        0,
        None,
        None,
    );
    assert!(
        computed.stats.tokens_out < computed.stats.tokens_in,
        "the work really happened"
    );
    assert_eq!(
        store.stats().expect("store stats").live_refs,
        0,
        "no fragment may be retained before publication"
    );
    assert!(
        captured.drain().is_empty(),
        "no event may be filed before publication"
    );

    let outcome = core.publish(
        &identity,
        &mut messages,
        computed,
        &RequestInfo::default(),
        &options,
        Surface::Proxy,
    );
    assert!(outcome.stats.tokens_out < outcome.stats.tokens_in);
    assert!(
        store.stats().expect("store stats").live_refs > 0,
        "publication retains what was elided"
    );
    assert_eq!(
        captured.drain().len(),
        1,
        "publication files exactly one event"
    );
}

#[test]
fn recoverable_mode_declines_an_elision_over_the_fragment_limit() {
    let core = core();
    let input = log_payload(400);
    let mut options = core.options_for(&Identity::anonymous(), None);
    options.max_ref_bytes = 8;
    let (output, _) = core.compress_raw(
        &Identity::anonymous(),
        &input,
        None,
        &RequestInfo::default(),
        &options,
        Surface::Cli,
    );
    assert_eq!(output, input);
}

/// A payload declined for the fragment limit says so in its stats.
///
/// Without this, the row is indistinguishable from one the engine simply
/// found nothing to compress in: same 0.00%, same empty `by_type`. The
/// operator sees a dashboard that reads "nothing to do" when the truth is
/// "gave up", and the one surface that told them apart was `--explain`,
/// which nobody runs against production traffic.
#[test]
fn a_payload_declined_for_the_fragment_limit_is_visible_in_stats() {
    let core = core();
    let input = log_payload(400);
    let mut options = core.options_for(&Identity::anonymous(), None);
    options.max_ref_bytes = 8;
    let (output, outcome) = core.compress_raw(
        &Identity::anonymous(),
        &input,
        None,
        &RequestInfo::default(),
        &options,
        Surface::Cli,
    );
    assert_eq!(output, input, "it still declines");
    assert!(
        outcome
            .stats
            .skipped_by_reason
            .contains_key("refs_oversized"),
        "the reason must be recorded, got {:?}",
        outcome.stats.skipped_by_reason
    );

    // …and a payload that simply had nothing to compress does not claim it.
    let prose = "Some ordinary prose that no compressor claims. ".repeat(30);
    let options = core.options_for(&Identity::anonymous(), None);
    let (_, outcome) = core.compress_raw(
        &Identity::anonymous(),
        &prose,
        None,
        &RequestInfo::default(),
        &options,
        Surface::Cli,
    );
    assert!(
        !outcome
            .stats
            .skipped_by_reason
            .contains_key("refs_oversized"),
        "nothing was refused here, got {:?}",
        outcome.stats.skipped_by_reason
    );
}

#[test]
fn a_handle_does_not_resolve_for_another_tenant() {
    let core = core();
    let a = Identity {
        tenant: Tenant::new("team-a"),
        mode: None,
        trusted: false,
    };
    let b = Identity {
        tenant: Tenant::new("team-b"),
        ..a.clone()
    };
    let options = core.options_for(&a, None);
    let mut messages = vec![Message::text("user", log_payload(400))];
    core.compress(
        &a,
        &mut messages,
        &RequestInfo::default(),
        &options,
        0,
        "",
        Surface::Api,
        PrefixCache::Warm,
        &[],
        &[],
        1000,
    );
    let body = match &messages[0].content {
        kompressor_engine::messages::MessageContent::Text(t) => t.clone(),
        _ => panic!(),
    };
    let handle: String = body
        .split("ref:")
        .nth(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| *c != ']' && *c != ' ')
                .collect()
        })
        .unwrap();

    assert!(
        core.retrieve(&a, &handle, None, &RequestInfo::default(), Surface::Api)
            .found
    );
    assert!(
        !core
            .retrieve(&b, &handle, None, &RequestInfo::default(), Surface::Api)
            .found,
        "the tenant is part of the key, not a filter applied afterwards"
    );
}

#[test]
fn a_malformed_handle_is_a_miss_rather_than_an_error() {
    let core = core();
    let got = core.retrieve(
        &Identity::anonymous(),
        "not-a-handle",
        None,
        &RequestInfo::default(),
        Surface::Api,
    );
    assert!(!got.found);
    assert!(got.miss_hint().contains("Re-run"));
}

#[test]
fn a_tenant_mode_overrides_the_deployment_default_and_a_request_overrides_both() {
    let core = core();
    let identity = Identity {
        tenant: Tenant::new("team-a"),
        mode: Some(Mode::Aggressive),
        trusted: false,
    };
    assert_eq!(core.options_for(&identity, None).mode, Mode::Aggressive);

    let patch = EngineOptionsPatch {
        mode: Some(Mode::Lossless),
        ..Default::default()
    };
    assert_eq!(
        core.options_for(&identity, Some(&patch)).mode,
        Mode::Lossless
    );
}

#[test]
fn a_raw_payload_is_routed_as_a_tool_result() {
    let core = core();
    let identity = Identity::anonymous();
    let options = core.options_for(&identity, None);
    let (out, outcome) = core.compress_raw(
        &identity,
        &log_payload(400),
        None,
        &RequestInfo::default(),
        &options,
        Surface::Cli,
    );
    assert_eq!(outcome.stats.compressed_messages, 1);
    assert!(out.chars().count() < log_payload(400).chars().count());
    assert!(!outcome.stats.by_type.is_empty());
}

#[test]
fn a_ranged_retrieval_returns_less_than_the_whole_fragment() {
    let core = core();
    let identity = Identity::anonymous();
    let options = core.options_for(&identity, None);
    let mut messages = vec![Message::text("user", log_payload(400))];
    core.compress(
        &identity,
        &mut messages,
        &RequestInfo::default(),
        &options,
        0,
        "",
        Surface::Api,
        PrefixCache::Warm,
        &[],
        &[],
        1000,
    );
    let body = match &messages[0].content {
        kompressor_engine::messages::MessageContent::Text(t) => t.clone(),
        _ => panic!(),
    };
    let handle: String = body
        .split("ref:")
        .nth(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| *c != ']' && *c != ' ')
                .collect()
        })
        .unwrap();

    let whole = core.retrieve(
        &identity,
        &handle,
        None,
        &RequestInfo::default(),
        Surface::Api,
    );
    let window = core.retrieve(
        &identity,
        &handle,
        Some(&RetrieveRange::Lines { start: 1, end: 3 }),
        &RequestInfo::default(),
        Surface::Api,
    );
    assert!(window.ranged);
    assert!(
        window.content.unwrap().len() < whole.content.unwrap().len(),
        "a range is what keeps a retrieval from costing more than it saved"
    );
}

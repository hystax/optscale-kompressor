/// The measured cache hit rate the engine prices a prefix rewrite against.
#[test]
fn the_hit_rate_is_measured_and_unknown_reads_as_fully_cached() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    // Nothing seen yet. 1000 is not a guess that the cache is perfect -- it
    // is the reading under which a retrieve round is cheapest and so the
    // bar for rewriting a prefix is highest. Erring towards refusing is the
    // cheap mistake; the other way cost 46,379 tokens in one turn.
    assert_eq!(tracker.cache_hit_per_mille(), 1000);

    tracker.record(1, Some(961), Some(1_000), 0);
    assert_eq!(tracker.cache_hit_per_mille(), 961);

    // It is a rate over the traffic, so a second request moves it rather
    // than replacing it.
    tracker.record(2, Some(0), Some(1_000), 0);
    assert_eq!(tracker.cache_hit_per_mille(), 480);

    // A response that carried no usage is not evidence of a cache miss. The
    // same NULL-is-not-zero distinction the loss check turns on: counted as
    // a miss, a run of usage-less responses would drive the rate to zero
    // and promote on a single demand.
    tracker.record(3, None, Some(1_000_000), 0);
    tracker.record(4, Some(500), None, 0);
    assert_eq!(tracker.cache_hit_per_mille(), 480);
}

/// A promotion is priced at the provider's real rates, on the traffic's
/// measured blend of reads, writes and uncached input.
#[test]
fn a_promotion_is_priced_at_the_models_rates_and_the_ttl_it_asks_for() {
    use kompressor_engine::messages::CachePricing;
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    let opus = CachePrices::for_model(ApiFamily::AnthropicMessages, Some("claude-opus-5-5"), false);
    assert_eq!(
        tracker.promotion_pricing(opus).round_ppm,
        50_000,
        "nothing billed yet: a round priced as all reads, the most demanding bar"
    );

    // afull89's totals, per ten thousand: 92.15% reads, 7.27% writes.
    tracker.record(1, Some(9_215), Some(10_000), 0);
    tracker.record_cache_writes(727);
    assert_eq!(
        tracker.cache_hit_per_mille(),
        921,
        "the rate reports what was measured"
    );

    let five = tracker.promotion_pricing(opus);
    assert_eq!(
        five,
        CachePricing {
            rewrite_ppm: 1_200_000,
            round_ppm: 142_750
        }
    );
    let hour = tracker.promotion_pricing(CachePrices::for_model(
        ApiFamily::AnthropicMessages,
        Some("claude-opus-5-5"),
        true,
    ));
    assert_eq!(
        hour,
        CachePricing {
            rewrite_ppm: 1_950_000,
            round_ppm: 197_275
        }
    );
    // Demands needed for a rewrite of the whole prompt: the hit-rate
    // reading said 5; Opus 5.5 at five minutes says 8, at an hour 9.
    let needed = |p: CachePricing| p.rewrite_ppm / p.round_ppm;
    assert_eq!(needed(CachePricing::from_hit_rate(921)), 5);
    assert_eq!(needed(five), 8);
    assert_eq!(needed(hour), 9);

    // A provider without write charges: a miss is uncached input, which is
    // the shape the hit-rate reading always assumed.
    let openai = tracker.promotion_pricing(CachePrices::for_model(
        ApiFamily::OpenAiResponses,
        Some("gpt-5.5"),
        false,
    ));
    assert_eq!(openai.rewrite_ppm, 900_000);
}

#[test]
fn cache_read_prices_follow_the_model() {
    let read =
        |model| CachePrices::for_model(ApiFamily::AnthropicMessages, Some(model), false).read_ppm;
    assert_eq!(read("claude-opus-5-5"), 50_000);
    assert_eq!(read("claude-sonnet-5-5"), 50_000);
    assert_eq!(read("anthropic/claude-sonnet-5-5"), 50_000);
    assert_eq!(read("claude-opus-5-6"), 50_000);
    assert_eq!(read("claude-sonnet-5-6"), 50_000);
    assert_eq!(read("claude-fable-5-1"), 25_000);
    assert_eq!(read("claude-mythos-5-1"), 25_000);
    assert_eq!(read("claude-fable-5-2"), 25_000);
    assert_eq!(read("anthropic/claude-mythos-5-2"), 25_000);
    assert_eq!(read("claude-opus-4-8"), 100_000);
    assert_eq!(read("claude-opus-5"), 100_000);
    assert_eq!(read("claude-sonnet-4-5"), 100_000);
    assert_eq!(
        CachePrices::for_model(ApiFamily::AnthropicMessages, None, true).write_ppm,
        2_000_000
    );
}

/// The cache report (`/v1/stats/cache`) prices rows with its own copy of
/// this table, because the statistics crate cannot depend on the proxy.
/// The two must not drift.
#[test]
fn the_cache_report_prices_reads_and_writes_as_the_proxy_does() {
    for family in [
        ApiFamily::AnthropicMessages,
        ApiFamily::OpenAiChat,
        ApiFamily::OpenAiResponses,
    ] {
        for model in [
            None,
            Some("claude-opus-5-5"),
            Some("anthropic/claude-sonnet-5-5"),
            Some("claude-fable-5-1"),
            Some("claude-mythos-5-1"),
            Some("claude-opus-5-6"),
            Some("claude-sonnet-5-6"),
            Some("claude-fable-5-2"),
            Some("anthropic/claude-mythos-5-2"),
            Some("claude-haiku-5-5"),
            Some("claude-opus-4-8"),
            Some("gpt-5.5"),
        ] {
            let report = kompressor_stats::cache::rates(family.as_str(), model);
            let short = CachePrices::for_model(family, model, false);
            let long = CachePrices::for_model(family, model, true);
            let ppm = |rate: f64| (rate * 1_000_000.0).round() as u32;
            assert_eq!(ppm(report.read), short.read_ppm, "{family:?} {model:?}");
            assert_eq!(
                ppm(report.write_5m),
                short.write_ppm,
                "{family:?} {model:?}"
            );
            assert_eq!(ppm(report.write_1h), long.write_ppm, "{family:?} {model:?}");
        }
    }
}

/// `kompressor stats cache` and `stats conversations` price rows with the
/// statistics crate's `breakdown::prices`, another copy of this table for
/// the same reason. Same check.
#[test]
fn the_stats_cli_prices_reads_and_writes_as_the_proxy_does() {
    for family in [
        ApiFamily::AnthropicMessages,
        ApiFamily::OpenAiChat,
        ApiFamily::OpenAiResponses,
    ] {
        for model in [
            None,
            Some("claude-opus-5-5"),
            Some("anthropic/claude-sonnet-5-5"),
            Some("claude-fable-5-1"),
            Some("claude-mythos-5-1"),
            Some("claude-opus-5-6"),
            Some("claude-sonnet-5-6"),
            Some("claude-fable-5-2"),
            Some("anthropic/claude-mythos-5-2"),
            Some("claude-haiku-5-5"),
            Some("claude-opus-4-8"),
            Some("gpt-5.5"),
        ] {
            let cli = kompressor_stats::breakdown::prices(family.as_str(), model);
            let short = CachePrices::for_model(family, model, false);
            let long = CachePrices::for_model(family, model, true);
            let ppm = |rate: f64| (rate * 1_000_000.0).round() as u32;
            assert_eq!(ppm(cli.read), short.read_ppm, "{family:?} {model:?}");
            assert_eq!(ppm(cli.write_5m), short.write_ppm, "{family:?} {model:?}");
            assert_eq!(ppm(cli.write_1h), long.write_ppm, "{family:?} {model:?}");
        }
    }
}

/// Demand is what the last few requests asked for, not what the
/// conversation ever did.
#[test]
fn demand_counts_only_fetches_inside_the_window() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    let id = kompressor_engine::refs::ref_for("a fetched body");
    tracker.demand(Some(7));
    tracker.record_retrieved(7, "turn-1", &[id]);
    tracker.demand(Some(7));
    tracker.record_retrieved(7, "turn-2", &[id]);
    assert_eq!(
        tracker.demand(Some(7)),
        vec![(id, 2)],
        "two of the last requests fetched it"
    );
    for _ in 0..3 {
        tracker.demand(Some(7));
    }
    assert_eq!(
        tracker.demand(Some(7)),
        vec![(id, 0)],
        "four requests without a fetch: still eligible, no longer in demand"
    );
    assert_eq!(
        tracker.retrieved_with_counts(Some(7)),
        vec![(id, 2)],
        "the lifetime count is untouched"
    );
    tracker.record_inlined(Some(7), &[id]);
    assert_eq!(
        tracker.demand(Some(7)),
        vec![(id, u32::MAX)],
        "a pinned promotion stays pinned"
    );
    assert!(tracker.demand(None).is_empty());
}

/// `CacheTtl::Adaptive` moves a conversation to one-hour entries on the
/// request that finds it idle past five minutes, not the one after.
#[test]
fn a_conversation_asks_for_an_hour_once_it_idles_past_the_ttl() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    assert!(
        !tracker.long_ttl(9, 2),
        "a conversation never seen asks for nothing"
    );
    tracker.floor(9, 1);
    assert!(
        !tracker.long_ttl(9, 2),
        "a busy conversation keeps the default"
    );

    let idle = |tracker: &PrefixTracker| {
        let mut seen = tracker.seen.lock().unwrap();
        let entry = seen.get_mut(&9).unwrap();
        entry.at = Instant::now() - Duration::from_secs(301);
    };
    idle(&tracker);
    assert!(
        tracker.long_ttl(9, 4),
        "the request that finds the gap rewrites the expired prefix once, at an hour"
    );
    assert!(
        tracker.long_ttl(9, 4),
        "every request after it asks for an hour"
    );
    tracker.record(9, Some(100), Some(1_000), 0);
    assert!(
        tracker.long_ttl(9, 6),
        "and the flag survives the response being recorded"
    );
}

/// A replay moves the tracker's clock, and everything that measures idle
/// time moves with it: what is recorded, the adaptive TTL, a predicted
/// lapse. A ping read during the pause starts the clock again.
#[test]
fn what_the_first_request_left_cached_is_filed_once_and_kept() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    assert_eq!(tracker.opened_with(9), None, "never seen");
    tracker.record_opening(9, 18_300);
    assert_eq!(
        tracker.opened_with(9),
        None,
        "nothing recorded to hang it on"
    );

    tracker.record(9, Some(14_482), Some(18_300), 0);
    assert_eq!(tracker.opened_with(9), None, "not until it is filed");
    tracker.record_opening(9, 18_300);
    tracker.record_opening(9, 40_000);
    assert_eq!(
        tracker.opened_with(9),
        Some(18_300),
        "the first figure stands"
    );

    // Later responses, with usage or without, leave it as it was.
    tracker.record(9, Some(30_000), Some(31_000), 0);
    tracker.record(9, None, None, 0);
    assert_eq!(tracker.opened_with(9), Some(18_300));
    assert_eq!(tracker.opened_with(10), None, "another conversation");
}

#[test]
fn a_clock_moved_forward_is_idle_time_for_every_conversation() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    for conversation in [9, 10] {
        tracker.floor(conversation, 1);
        tracker.record(conversation, Some(100), Some(1_000), 0);
        tracker.note_messages(conversation, 2);
    }
    let idle_s = |conversation| tracker.idle(conversation, 4).unwrap().0.as_secs();
    assert_eq!(idle_s(9), 0);
    let lifetime = Duration::from_secs(300);
    assert!(!tracker.predicted_cold(9, 4, lifetime));

    tracker.advance_clock_for_test(Duration::from_secs(200));
    assert_eq!((idle_s(9), idle_s(10)), (200, 200));
    assert!(
        !tracker.predicted_cold(9, 4, lifetime),
        "inside the lifetime"
    );

    // A ping reads conversation 10 two hundred seconds in.
    tracker.kept_warm(10);
    tracker.advance_clock_for_test(Duration::from_secs(200));
    assert_eq!((idle_s(9), idle_s(10)), (400, 200));
    assert!(tracker.predicted_cold(9, 4, lifetime));
    assert!(!tracker.predicted_cold(10, 4, lifetime), "kept warm");
    assert!(
        tracker.long_ttl(9, 4),
        "the pause the adaptive TTL watches for"
    );
    assert!(!tracker.long_ttl(10, 4));

    // The answer to the request that found the gap starts it again.
    tracker.record(9, Some(100), Some(1_000), 0);
    assert_eq!(idle_s(9), 0);
    assert!(!tracker.predicted_cold(9, 6, lifetime));
}

/// What is recorded for scoring is what `predicted_cold` reads: whether
/// the request carries more messages than any before it.
#[test]
fn the_recorded_continuation_is_the_one_a_prediction_tests() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    assert_eq!(tracker.idle(9, 1), None, "never seen");
    tracker.floor(9, 1);
    tracker.record(9, Some(100), Some(1_000), 0);
    tracker.note_messages(9, 3);
    tracker.advance_clock_for_test(Duration::from_secs(400));
    let lifetime = Duration::from_secs(300);
    for (messages, continues) in [(2, false), (3, false), (4, true)] {
        let (_, was_warm, recorded) = tracker.idle(9, messages).unwrap();
        assert!(was_warm);
        assert_eq!(recorded, continues, "{messages} messages");
        assert_eq!(tracker.predicted_cold(9, messages, lifetime), continues);
    }
    // Cold or not, never predicted of a conversation never served from cache.
    tracker.floor(11, 1);
    tracker.note_messages(11, 1);
    assert_eq!(
        tracker.idle(11, 5).map(|(_, warm, more)| (warm, more)),
        Some((false, true))
    );
    assert!(!tracker.predicted_cold(11, 5, lifetime));
}

/// A pause a keep-warm ping bridged is not a pause: the cache was read
/// during it, so `CacheTtl::Adaptive` must not pay for one-hour entries.
#[test]
fn a_pause_kept_warm_does_not_switch_to_an_hour() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    tracker.floor(9, 1);
    let idle = |tracker: &PrefixTracker| {
        let mut seen = tracker.seen.lock().unwrap();
        seen.get_mut(&9).unwrap().at = Instant::now() - Duration::from_secs(301);
    };
    idle(&tracker);
    tracker.kept_warm(9);
    assert!(!tracker.long_ttl(9, 4), "the ping read the prefix just now");

    idle(&tracker);
    assert!(
        tracker.long_ttl(9, 6),
        "without one, the same pause switches"
    );
    tracker.kept_warm(9);
    assert!(
        tracker.long_ttl(9, 8),
        "and a ping later does not take the switch back"
    );

    tracker.kept_warm(42);
    assert!(
        !tracker.long_ttl(42, 2),
        "a conversation never seen is not created by a ping"
    );
}

/// A new agent that opens with the same bytes as one seen long ago is not
/// that conversation coming back from a pause, and keeps the default TTL:
/// one-hour requests do not read the five-minute entries every other
/// conversation has kept warm. The 2026-11-09 keep-warm run: a crack-7z
/// trial opening 36 minutes after the previous one missed the 13,690-token
/// shared prefix that way.
#[test]
fn a_repeated_opening_after_a_pause_keeps_the_default_ttl() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    tracker.floor(9, 1);
    assert!(!tracker.long_ttl(9, 2), "the first trial opens");
    assert!(!tracker.long_ttl(9, 2), "its concurrent twin");
    let idle = |tracker: &PrefixTracker| {
        let mut seen = tracker.seen.lock().unwrap();
        seen.get_mut(&9).unwrap().at = Instant::now() - Duration::from_secs(2_155);
    };
    idle(&tracker);
    assert!(
        !tracker.long_ttl(9, 2),
        "a later trial opening with the same two messages is not a resumption"
    );
    assert!(
        !tracker.long_ttl(9, 1),
        "nor is a shorter request under the same identity"
    );

    idle(&tracker);
    assert!(
        tracker.long_ttl(9, 3),
        "a request that carries the conversation further still finds the gap"
    );
}

/// A promotion is taken once, because it is paid for once.
///
/// The bar it is weighed against moves: the prompt grows behind the
/// message, and the measured hit rate converges over a run. Re-deciding
/// each turn therefore lets a fragment be promoted and then demoted, and
/// the demotion rewrites the prefix a second time. Measured 2026-10-08,
/// 8,192 tokens: promoted while the running rate read 82%, re-elided once
/// it reached 94%.
#[test]
fn a_fragment_already_shipped_whole_is_never_weighed_again() {
    let tracker = PrefixTracker::new(Duration::from_secs(0));
    let id = kompressor_engine::refs::ref_for("a fragment");
    let other = kompressor_engine::refs::ref_for("another fragment");

    // Two requests asking for it is what promotes it in the first place.
    tracker.record_retrieved(7, "req-1", &[id, other]);
    tracker.record_retrieved(7, "req-2", &[id, other]);
    let before = tracker.retrieved_with_counts(Some(7));
    assert_eq!(
        before.iter().find(|(h, _)| *h == id).map(|(_, n)| *n),
        Some(2)
    );

    // Once the engine has shipped it whole, it reports demands no bar can
    // refuse -- not a larger count, which a rising bar could still overtake.
    tracker.record_inlined(Some(7), &[id]);
    let after = tracker.retrieved_with_counts(Some(7));
    assert_eq!(
        after.iter().find(|(h, _)| *h == id).map(|(_, n)| *n),
        Some(u32::MAX)
    );
    // And only that one: pinning is per fragment, not per conversation.
    assert_eq!(
        after.iter().find(|(h, _)| *h == other).map(|(_, n)| *n),
        Some(2)
    );

    // A conversation with nothing to pin against must not panic or invent
    // an entry for a handle it has never seen.
    tracker.record_inlined(None, &[id]);
    tracker.record_inlined(Some(99), &[id]);
    assert!(tracker.retrieved_with_counts(Some(99)).is_empty());
}

/// The cache-loss predicate, which decides whether a turn gets a warning.
#[test]
fn a_prefix_serving_less_than_last_turn_is_reported_unless_a_round_explains_it() {
    // Within one conversation the prefix only grows, so a smaller cache
    // read means something outside this proxy dropped it.
    assert!(
        is_a_cache_loss(29_056, 0, 0, 0),
        "the total loss seen in the field"
    );
    assert!(
        is_a_cache_loss(28_032, 18_816, 0, 0),
        "and the partial ones"
    );

    // Growth and standing still are the normal cases.
    assert!(!is_a_cache_loss(28_032, 29_056, 0, 0));
    assert!(!is_a_cache_loss(29_056, 29_056, 0, 0));

    // A retrieve turn sums usage across its two upstream calls, so its own
    // figure is inflated and the turn after it appears to lose cache. That
    // is accounting, not churn, and it has been misread as churn twice.
    assert!(
        !is_a_cache_loss(59_860, 30_890, 1, 0),
        "the turn after a retrieve round must not be reported"
    );
    assert!(
        !is_a_cache_loss(29_056, 0, 0, 2),
        "nor a retrieve round itself"
    );
}

/// One fetch is not a loop. Acting on it charges every later turn for a
/// fragment the model may never want again — measured at 24% of the
/// engine's whole input, for nothing.
#[test]
fn a_single_fetch_keeps_nothing_inline() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    let id = kompressor_engine::refs::ref_for("fragment");
    tracker.record_retrieved(1, "req-a", &[id]);
    assert!(tracker.retrieved(Some(1)).is_empty());
}

/// The loop's signature: the same handle asked for again in a *later*
/// request, because the round that answered the first never reached the
/// client's history.
#[test]
fn a_second_fetch_in_another_request_is_what_keeps_it_inline() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    let id = kompressor_engine::refs::ref_for("fragment");
    tracker.record_retrieved(1, "req-a", &[id]);
    tracker.record_retrieved(1, "req-b", &[id]);
    assert_eq!(tracker.retrieved(Some(1)), vec![id]);
}

/// A model narrowing twice inside one turn is not looping; it is reading.
/// `keep_inline` could not help it anyway, because it applies from the
/// next request onward.
#[test]
fn two_fetches_inside_one_request_are_not_a_loop() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    let id = kompressor_engine::refs::ref_for("fragment");
    tracker.record_retrieved(1, "req-a", &[id]);
    tracker.record_retrieved(1, "req-a", &[id]);
    assert!(
        tracker.retrieved(Some(1)).is_empty(),
        "two reads of one fragment in one turn must not charge every later turn for it"
    );
}

/// A promotion belongs to the conversation that earned it.
#[test]
fn a_promoted_handle_is_held_for_that_conversation_only() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    let a = kompressor_engine::refs::ref_for("fragment a");
    tracker.record_retrieved(1, "req-a", &[a]);
    tracker.record_retrieved(1, "req-b", &[a]);
    // Another conversation fetched the same bytes, but only once.
    tracker.record_retrieved(2, "req-c", &[a]);

    assert_eq!(tracker.retrieved(Some(1)), vec![a]);
    assert!(tracker.retrieved(Some(2)).is_empty());
    assert!(tracker.retrieved(Some(3)).is_empty());
    assert!(tracker.retrieved(None).is_empty());
}

/// The map is keyed by something a caller controls, so it has to be bounded
/// in both directions or it is a leak with extra steps.
#[test]
fn the_retrieved_map_is_bounded_per_conversation_and_overall() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    for i in 0..(RETRIEVED_PER_CONVERSATION + 20) {
        let id = kompressor_engine::refs::ref_for(&format!("f{i}"));
        tracker.record_retrieved(1, "req-a", &[id]);
        tracker.record_retrieved(1, "req-b", &[id]);
    }
    assert_eq!(tracker.retrieved(Some(1)).len(), RETRIEVED_PER_CONVERSATION);

    for conversation in 0..(RETRIEVED_CONVERSATIONS as u64 + 50) {
        tracker.record_retrieved(
            conversation + 1000,
            "req-a",
            &[kompressor_engine::refs::ref_for("shared")],
        );
    }
    let held = tracker.retrieved.lock().unwrap().len();
    assert!(
        held <= RETRIEVED_CONVERSATIONS,
        "the map grew to {held} conversations"
    );
}

use super::pricing::is_a_cache_loss;
use super::retrieved::{RETRIEVED_CONVERSATIONS, RETRIEVED_PER_CONVERSATION};
use super::*;
use kompressor_wire::ApiFamily;

#[test]
fn an_unseen_prefix_is_warm() {
    // No evidence is not evidence of absence: the provider may hold this
    // from a request that never came through this proxy.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.state(1), PrefixCache::Warm);
}

#[test]
fn a_prefix_the_provider_read_nothing_for_is_cold_once_it_was_warm() {
    // The one signal that is observation rather than inference — but it
    // only means "lapsed" for a prefix that was demonstrably cached before.
    let tracker = PrefixTracker::new(Duration::ZERO);
    tracker.record(1, Some(41_116), None, 0);
    tracker.record(1, Some(0), None, 0);
    assert_eq!(tracker.state(1), PrefixCache::Cold);
}

#[test]
fn a_first_turn_reading_nothing_is_new_rather_than_cold() {
    // The bug this guards, and it fired on every conversation. The first
    // request of a session reads zero from cache because nothing is cached
    // yet — the provider is busy *creating* the entry — and reading that as
    // a lapse inverts the whole feature: the next turn lifts the freeze and
    // rewrites the prefix that was just written.
    //
    // Measured on a Claude Code subscription session: turn one reported
    // `cache_read = 0` with `cache_creation = 22,363`, turn three then ran
    // with `frozen_messages = 0`, and the provider served only 14,176 of
    // the 22,363 it held. 8,187 tokens re-read at full price, once per
    // conversation.
    let tracker = PrefixTracker::new(Duration::ZERO);
    tracker.record(1, Some(0), None, 0);
    assert_eq!(
        tracker.state(1),
        PrefixCache::Warm,
        "nothing was cached yet, so nothing has lapsed"
    );
    // And once it has been served, a zero means what it always meant.
    tracker.record(1, Some(900), None, 0);
    tracker.record(1, Some(0), None, 0);
    assert_eq!(tracker.state(1), PrefixCache::Cold);
}

#[test]
fn a_prefix_the_provider_served_from_cache_stays_warm() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    tracker.record(1, Some(41_116), None, 0);
    assert_eq!(tracker.state(1), PrefixCache::Warm);
}

#[test]
fn a_response_with_no_usage_does_not_erase_what_is_known() {
    // The bug this guards. One request can reach `finish` more than once —
    // an abandoned stream, an error path — and the later call carries no
    // usage. Overwriting with it threw away the provider's own answer and
    // left the next turn with nothing to go on.
    let tracker = PrefixTracker::new(Duration::ZERO);
    tracker.record(1, Some(41_116), None, 0);
    tracker.record(1, Some(0), None, 0);
    tracker.record(1, None, None, 0);
    assert_eq!(
        tracker.state(1),
        PrefixCache::Cold,
        "a usage-less finish must not erase the provider's answer"
    );
}

#[test]
fn a_miss_the_provider_wrote_back_is_not_cold() {
    // Warm, then a turn that read nothing but re-created the entry: the
    // provider now holds exactly the bytes that turn sent. Calling the next
    // turn `Cold` lifts the freeze, rewrites those bytes and pays for the
    // write a second time.
    let tracker = PrefixTracker::new(Duration::ZERO);
    tracker.record(1, Some(41_116), None, 0);
    tracker.record(1, Some(0), None, 0);
    tracker.record_rewritten(1);
    assert_eq!(tracker.state(1), PrefixCache::Warm);
    // A usage-less finish of the same request keeps that answer.
    tracker.record(1, None, None, 0);
    assert_eq!(tracker.state(1), PrefixCache::Warm);
    // A later zero read with no write is a lapse nothing has repaired.
    tracker.record(1, Some(0), None, 0);
    assert_eq!(tracker.state(1), PrefixCache::Cold);
}

#[test]
fn a_response_with_no_usage_is_not_evidence() {
    // A streamed response the client abandoned, or a provider that omits
    // usage: neither says anything about the cache, and reading silence as
    // "cold" would rewrite a live prefix.
    let tracker = PrefixTracker::new(Duration::ZERO);
    tracker.record(1, None, None, 0);
    assert_eq!(tracker.state(1), PrefixCache::Warm);
}

#[test]
fn the_age_rule_is_off_unless_a_ttl_is_configured() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    tracker.record(1, Some(999), None, 0);
    // However long ago; zero means "do not guess".
    assert_eq!(tracker.state(1), PrefixCache::Warm);
}

#[test]
fn a_configured_ttl_expires_a_prefix_by_age() {
    let tracker = PrefixTracker::new(Duration::from_nanos(1));
    // Warm, so there is something for age to have expired.
    tracker.record(1, Some(999), None, 0);
    std::thread::sleep(Duration::from_millis(2));
    assert_eq!(tracker.state(1), PrefixCache::Cold);
}

#[test]
fn every_part_of_the_head_is_hashed() {
    // This replaces a test that passed 1, 3 and 6 parts and asserted they
    // agreed. It held only because the tail was DISCARDED, so it proved
    // the opposite of what it claimed: a caller could add as much as it
    // liked to the head and the key would not move. Stability across
    // turns is now guarded where it is actually established, over the
    // messages the head is chosen from — see
    // `handler::the_head_does_not_grow_with_the_conversation` and the
    // end-to-end `every_turn_of_one_conversation_files_the_same_identity`.
    let one = fingerprint(&["the opening turn"]);
    let two = fingerprint(&["the opening turn", "and the first thing asked"]);
    assert_ne!(one, two, "a second part must reach the hash");
    assert_ne!(
        fingerprint(&["the opening turn", "this task"]),
        fingerprint(&["the opening turn", "that task"]),
        "two conversations behind one preamble must not collide"
    );
}

#[test]
fn the_same_text_split_differently_is_a_different_identity() {
    // Without a separator the parts would run together and a preamble
    // ending in one character would be indistinguishable from a task
    // starting with it.
    assert_ne!(fingerprint(&["ab"]), fingerprint(&["a", "b"]));
}

#[test]
fn different_conversations_get_different_identities() {
    assert_ne!(
        fingerprint(&["one conversation"]),
        fingerprint(&["another"])
    );
}

#[test]
fn identical_openings_in_different_scopes_get_different_identities() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    let identify =
        |scope: &[&str]| tracker.identify(&identity_chain_in_scope(&["same opening"], scope));

    let base = identify(&["tenant-a", "openai", "gpt-5"]);
    assert_eq!(identify(&["tenant-a", "openai", "gpt-5"]), base);
    assert_ne!(identify(&["tenant-b", "openai", "gpt-5"]), base);
    assert_ne!(identify(&["tenant-a", "anthropic", "gpt-5"]), base);
    assert_ne!(identify(&["tenant-a", "openai", "gpt-4"]), base);
}

#[test]
fn retrieval_promotions_do_not_cross_scopes_with_identical_openings() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    let identify = |tenant: &str| {
        tracker
            .identify(&identity_chain_in_scope(
                &["same opening"],
                &[tenant, "openai", "gpt-5"],
            ))
            .unwrap()
    };
    let tenant_a = identify("tenant-a");
    let tenant_b = identify("tenant-b");
    let id = kompressor_engine::refs::ref_for("fragment");

    assert_eq!(tracker.floor(tenant_a, 8), 8);
    assert_eq!(tracker.floor(tenant_b, 2), 2);
    assert_eq!(tracker.floor(tenant_a, 3), 3);
    assert_eq!(tracker.floor(tenant_b, 6), 2);

    tracker.record_retrieved(tenant_a, "req-a", &[id]);
    tracker.record_retrieved(tenant_a, "req-b", &[id]);

    assert_eq!(tracker.retrieved(Some(tenant_a)), vec![id]);
    assert!(tracker.retrieved(Some(tenant_b)).is_empty());
}

#[test]
fn nothing_frozen_has_no_fingerprint() {
    assert_eq!(fingerprint(&[]), None);
}

#[test]
fn the_floor_is_held_at_what_was_cached_before_we_wrote_anything() {
    // An agent advances its cache breakpoint every turn, so the marker
    // count climbs: 1, 3, 5 … The watermark must not climb with it, or the
    // engine is re-frozen out of the very bytes it compressed last turn —
    // and those bytes are in the provider's cache in *compressed* form, so
    // sending the client's originals instead would miss from there on.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor(1, 1), 1, "the first sight defines it");
    assert_eq!(tracker.floor(1, 3), 1);
    assert_eq!(tracker.floor(1, 5), 1);
    assert_eq!(tracker.floor(1, 99), 1);
}

#[test]
fn a_floor_may_fall_but_never_rise() {
    // A client that retracts a breakpoint has un-cached that prefix; there
    // is nothing there to protect any more and the engine may have it.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor(1, 8), 8);
    assert_eq!(tracker.floor(1, 2), 2, "a retracted breakpoint frees it");
    assert_eq!(tracker.floor(1, 7), 2, "and it does not come back");
}

#[test]
fn a_conversation_seen_from_its_first_turn_freezes_nothing() {
    // The case worth the whole feature: the proxy was there before the
    // provider cached anything, so no prefix is load-bearing and every
    // message is the engine's to compress.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor(1, 0), 0);
    assert_eq!(tracker.floor(1, 12), 0);
}

#[test]
fn the_floor_survives_the_response_that_follows_it() {
    // The watermark is set at request time and `record` runs after; an
    // insert that rebuilt the entry would wipe it every single turn, and
    // the floor would be redefined by whatever the next turn marked.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor(1, 2), 2);
    tracker.record(1, Some(41_116), None, 0);
    assert_eq!(tracker.floor(1, 9), 2, "the response must not reset it");
}

#[test]
fn a_history_moved_to_another_model_starts_from_its_floor() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor_for(1, 1, Some(10), "opus-5-5"), 1);
    assert_eq!(tracker.floor_for(1, 2, Some(20), "opus-5-5"), 1);
    assert_eq!(
        tracker.floor_for(2, 2, Some(20), "opus-5"),
        1,
        "the same history under a fallback model is the same conversation"
    );
    assert_eq!(tracker.floor_for(2, 5, Some(30), "opus-5"), 1);
}

#[test]
fn the_same_history_under_the_same_model_keeps_the_marker() {
    // Two attempts at one Harbor task: one opening, one model, two
    // conversations. The second may have been cached by the client
    // before it came through here, so first sight still means the marker.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor_for(1, 0, Some(10), "opus-5-5"), 0);
    assert_eq!(tracker.floor_for(2, 2, Some(10), "opus-5-5"), 2);
}

#[test]
fn a_known_conversation_is_not_seeded_from_a_sibling() {
    // The seed is for first sight only. A conversation with a floor of
    // its own keeps it: lowering it would rewrite bytes already cached.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor_for(1, 0, Some(10), "opus-5-5"), 0);
    assert_eq!(tracker.floor_for(2, 3, Some(20), "opus-5"), 3);
    assert_eq!(tracker.floor_for(2, 3, Some(10), "opus-5"), 3);
}

#[test]
fn a_seed_never_freezes_more_than_the_client_marked() {
    // The sibling's floor is an upper bound, not a value: a fallback
    // request that marks less than it may still have the rest.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor_for(1, 3, Some(10), "opus-5-5"), 3);
    assert_eq!(tracker.floor_for(2, 1, Some(10), "opus-5"), 1);
}

#[test]
fn going_back_to_the_first_model_keeps_its_own_floor() {
    // Back from the fallback: that conversation is known, so it is not
    // first sight and nothing is seeded from the fallback's floor.
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor_for(1, 2, Some(10), "opus-5-5"), 2);
    assert_eq!(tracker.floor_for(2, 0, Some(20), "opus-5"), 0);
    assert_eq!(tracker.floor_for(1, 4, Some(20), "opus-5-5"), 2);
}

#[test]
fn the_lineage_table_is_bounded() {
    // Keyed by caller-controlled history, so it must not grow with it.
    let tracker = PrefixTracker::new(Duration::ZERO);
    for key in 0..(REMEMBER as u64 + 64) {
        tracker.floor_for(key, 0, Some(key), "opus-5-5");
    }
    let held = tracker.lineages.lock().unwrap().len();
    assert!(held <= REMEMBER, "the table must stay bounded, held {held}");
}

#[test]
fn the_lineage_key_ignores_the_model_and_nothing_else() {
    let history = ["open", "result"];
    let key = lineage_key(&history, "tenant", "anthropic", "anthropic");
    assert!(key.is_some());
    assert_ne!(
        key,
        lineage_key(&history, "other", "anthropic", "anthropic"),
        "another tenant's history must never seed this one"
    );
    assert_ne!(key, lineage_key(&history, "tenant", "openai", "anthropic"));
    assert_ne!(
        key,
        lineage_key(&history, "tenant", "anthropic", "openai_chat")
    );
    assert_ne!(
        key,
        lineage_key(&["open"], "tenant", "anthropic", "anthropic")
    );
    assert_eq!(lineage_key(&[], "tenant", "anthropic", "anthropic"), None);
}

#[test]
fn no_lineage_is_the_marker_rule() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor_for(1, 4, None, "opus-5-5"), 4);
    assert_eq!(tracker.floor_for(1, 9, None, "opus-5-5"), 4);
}

#[test]
fn floors_are_per_conversation() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    assert_eq!(tracker.floor(1, 3), 3);
    assert_eq!(tracker.floor(2, 7), 7);
    assert_eq!(tracker.floor(1, 9), 3);
}

/// The order the proxy actually calls in: `floor` when the request
/// arrives, `record` when the response does. `floor` files the entry, so
/// the bound has to hold there — `record` alone never sees a new key.
#[test]
fn the_table_is_bounded_when_the_floor_is_asked_first() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    for key in 0..(REMEMBER as u64 + 64) {
        tracker.floor(key, 3);
        tracker.record(key, Some(1), None, 0);
    }
    let held = tracker.seen.lock().unwrap().len();
    assert!(held <= REMEMBER, "the table must stay bounded, held {held}");
    // The newest conversation is still tracked, with its floor.
    assert_eq!(tracker.floor(REMEMBER as u64 + 63, 9), 3);
    assert_eq!(tracker.state(REMEMBER as u64 + 63), PrefixCache::Warm);
}

/// The same through `floor_for`, which is what the handler calls.
#[test]
fn the_table_is_bounded_through_floor_for() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    for key in 0..(REMEMBER as u64 + 64) {
        tracker.floor_for(key, 1, Some(key ^ 0xabcd), "m");
    }
    assert!(tracker.seen.lock().unwrap().len() <= REMEMBER);
    assert!(tracker.lineages.lock().unwrap().len() <= REMEMBER);
}

#[test]
fn the_table_is_bounded_and_keeps_the_newest() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    for key in 0..(REMEMBER as u64 + 64) {
        // Warm first, then zero: a bare zero is a new prefix, not a cold
        // one, so it would no longer answer `Cold` below.
        tracker.record(key, Some(1), None, 0);
        tracker.record(key, Some(0), None, 0);
    }
    let held = tracker.seen.lock().unwrap().len();
    assert!(held <= REMEMBER, "the table must stay bounded, held {held}");
    // The most recent insert survived; an early one did not.
    assert_eq!(tracker.state(REMEMBER as u64 + 63), PrefixCache::Cold);
    assert_eq!(tracker.state(0), PrefixCache::Warm);
}

/// A conversation is registered once, on its first request, and the table
/// evicted by when an entry was registered: the oldest *session*, however
/// recently it had spoken. Its next turn then matched nothing and was filed as
/// a conversation nobody had seen.
#[test]
fn a_conversation_still_in_use_keeps_its_identity_when_the_table_turns_over() {
    let tracker = PrefixTracker::new(Duration::ZERO);
    let mut chain = vec![0xA11CE_u64, 0xB0B];
    let id = tracker.identify(&chain).expect("an identity");

    for other in 0..(REMEMBER as u64 * 2) {
        // Unrelated conversations arriving all the while…
        tracker.identify(&[0x1_0000_0000 + other]);
        // …and the long one taking a turn now and then.
        if other % 500 == 0 {
            chain.push(0xC0FFEE + other);
            assert_eq!(
                tracker.identify(&chain),
                Some(id),
                "lost after {other} other conversations"
            );
        }
    }
    chain.push(0xD00D);
    assert_eq!(tracker.identify(&chain), Some(id));

    // One that really has gone quiet is still what gets evicted.
    let held = tracker.ids.lock().unwrap().registered();
    assert!(held <= REMEMBER, "the table must stay bounded, held {held}");
    assert_ne!(
        tracker.identify(&[0x1_0000_0000, 7]),
        Some(0x1_0000_0000),
        "the first of the others was evicted long ago"
    );
}

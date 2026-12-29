use super::*;
use kompressor_core::Config;
use kompressor_store::ManualClock;
use kompressor_store::memory::MemoryRefStore;

pub(crate) fn retriever() -> Retriever {
    let core = AppCore::new(
        Config::default(),
        Arc::new(MemoryRefStore::new()),
        kompressor_stats::writer::null_sink(),
    );
    Retriever::new(
        Arc::new(core),
        Identity::anonymous(),
        "req-1".into(),
        "openai_chat".into(),
        None,
        std::sync::Arc::new(crate::prefixcache::PrefixTracker::new(
            std::time::Duration::ZERO,
        )),
        Some(1),
    )
}

/// A retriever whose events can be read back.
fn recording_retriever() -> (Retriever, kompressor_stats::writer::CapturedEvents) {
    let (sink, events) = kompressor_stats::writer::capturing_sink(64);
    let core = AppCore::new(Config::default(), Arc::new(MemoryRefStore::new()), sink);
    (
        Retriever::new(
            Arc::new(core),
            Identity::anonymous(),
            "req-1".into(),
            "openai_chat".into(),
            None,
            std::sync::Arc::new(crate::prefixcache::PrefixTracker::new(
                std::time::Duration::ZERO,
            )),
            Some(1),
        ),
        events,
    )
}

fn call(arguments: Value) -> ModelToolCall {
    ModelToolCall {
        id: "call_1".into(),
        name: crate::tool::RETRIEVE_TOOL_NAME.into(),
        arguments,
    }
}

/// A retriever over one stored fragment of `lines` numbered lines, whose
/// events can be read back. Returns the fragment's handle too.
fn holding_lines(lines: usize) -> (Retriever, kompressor_stats::writer::CapturedEvents, String) {
    use kompressor_store::types::{PutMeta, RefStore, Tenant};

    let store = MemoryRefStore::new();
    let fragment = (1..=lines)
        .map(|i| format!("line {i} of the captured build output"))
        .collect::<Vec<_>>()
        .join("\n");
    let id = kompressor_engine::refs::ref_for(&fragment);
    store
        .put_many(
            &Tenant::new(""),
            &[(id, fragment)],
            &PutMeta::new(kompressor_engine::types::Kind::Text),
        )
        .unwrap();
    let (sink, events) = kompressor_stats::writer::capturing_sink(64);
    let core = AppCore::new(Config::default(), Arc::new(store), sink);
    let retriever = Retriever::new(
        Arc::new(core),
        Identity::anonymous(),
        "req-1".into(),
        "anthropic_messages".into(),
        None,
        std::sync::Arc::new(crate::prefixcache::PrefixTracker::new(
            std::time::Duration::ZERO,
        )),
        Some(1),
    );
    (retriever, events, id.to_string())
}

fn range_statuses(events: &kompressor_stats::writer::CapturedEvents) -> Vec<Option<String>> {
    events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::Retrieval(e) => Some(e.range_status),
            _ => None,
        })
        .collect()
}

/// The argument the model sent on the 2026-11-10 Harbor run (`08f3d50`,
/// the 11:03 task suite), logged as "names no usable window" and answered
/// with the whole fragment. It names one window, and now gets it.
#[test]
fn the_recorded_flat_range_is_served_as_the_window_it_names() {
    let (retriever, events, handle) = holding_lines(200);
    let (payload, _) = retriever.answer(&call(json!({
        "ref": handle,
        "range": {"lines": 1, "end": 60}
    })));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["found"], true);
    assert_eq!(parsed["ranged"], true);
    assert_eq!(parsed["range_status"], "normalized");
    let content = parsed["content"].as_str().unwrap();
    assert_eq!(content.lines().count(), 60);
    assert!(content.ends_with("line 60 of the captured build output"));
    assert!(
        parsed["hint"]
            .as_str()
            .unwrap()
            .contains(r#"{"lines":{"start":1,"end":60}}"#),
        "the canonical shape is shown back: {parsed}"
    );
    assert_eq!(
        range_statuses(&events),
        vec![Some("normalized".to_string())]
    );
}

/// A narrowing that fails is said to have failed — in the answer the
/// model reads and in the retrieval event — rather than looking exactly
/// like a whole fragment the model meant to ask for.
#[test]
fn an_unusable_range_is_reported_as_a_failed_narrowing() {
    let (retriever, events, handle) = holding_lines(200);
    let (payload, _) = retriever.answer(&call(json!({
        "ref": handle,
        "range": {"lines": 60}
    })));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["found"], true);
    assert_eq!(parsed["ranged"], false);
    assert_eq!(parsed["range_status"], "unusable");
    let hint = parsed["hint"].as_str().unwrap();
    assert!(hint.contains("could not be read"), "{hint}");
    assert!(hint.contains(r#"{"lines":{"start":1,"end":60}}"#), "{hint}");

    // and the two ordinary cases stay as they were
    let (payload, _) = retriever.answer(&call(json!({"ref": handle})));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert!(parsed.get("range_status").is_none());
    assert!(parsed.get("hint").is_none());
    let (payload, _) = retriever.answer(&call(json!({
        "ref": handle,
        "range": {"lines": {"start": 5, "end": 6}}
    })));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["range_status"], "exact");
    assert!(parsed.get("hint").is_none());

    assert_eq!(
        range_statuses(&events),
        vec![
            Some("unusable".to_string()),
            None,
            Some("exact".to_string())
        ]
    );
}

#[test]
fn a_handle_that_does_not_resolve_tells_the_model_to_regenerate_rather_than_invent() {
    let (payload, _) = retriever().answer(&call(json!({"ref": "k_AbC123dEf456"})));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["found"], false);
    assert!(parsed["hint"].as_str().unwrap().contains("Re-run"));
    assert!(parsed.get("content").is_none(), "nothing is invented");
}

#[test]
fn malformed_arguments_are_answered_rather_than_dropped() {
    // an unanswered call makes the provider reject the next request
    let (payload, _) = retriever().answer(&call(json!("{\"ref\":")));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["found"], false);
    assert!(parsed["error"].as_str().unwrap().contains("valid JSON"));

    let (payload, _) = retriever().answer(&call(json!({"reference": "k_x"})));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["error"], "no ref argument");
}

/// The payload the model actually reads. A hit whose range selected
/// nothing used to arrive as `found: true` with empty content and no other
/// signal — indistinguishable, from the model's side, from a fragment that
/// genuinely holds nothing. It answered by spending another round.
#[test]
fn an_empty_ranged_hit_tells_the_model_how_the_range_missed() {
    use kompressor_store::types::{PutMeta, RefStore, Tenant};

    let store = MemoryRefStore::new();
    let fragment = "alpha one\nbravo two\ncharlie three";
    let id = kompressor_engine::refs::ref_for(fragment);
    store
        .put_many(
            &Tenant::new(""),
            &[(id, fragment.to_string())],
            &PutMeta::new(kompressor_engine::types::Kind::Text),
        )
        .unwrap();

    let core = AppCore::new(
        Config::default(),
        Arc::new(store),
        kompressor_stats::writer::null_sink(),
    );
    let retriever = Retriever::new(
        Arc::new(core),
        Identity::anonymous(),
        "req-1".into(),
        "openai_chat".into(),
        None,
        std::sync::Arc::new(crate::prefixcache::PrefixTracker::new(
            std::time::Duration::ZERO,
        )),
        Some(1),
    );

    let (payload, _) = retriever.answer(&call(json!({
        "ref": id.to_string(),
        "range": {"grep": {"pattern": "seq=1978"}},
    })));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["found"], true, "the handle resolved");
    assert_eq!(parsed["content"], "", "and the range selected nothing");
    let hint = parsed["hint"]
        .as_str()
        .expect("an empty range explains itself");
    assert!(hint.contains("literally"), "{hint}");

    // a range that does select something carries no hint at all
    let (ok, _) = retriever.answer(&call(json!({
        "ref": id.to_string(),
        "range": {"grep": {"pattern": "bravo"}},
    })));
    let parsed: Value = serde_json::from_str(&ok).unwrap();
    assert!(parsed["content"].as_str().unwrap().contains("bravo"));
    assert!(parsed.get("hint").is_none(), "nothing went wrong");
}

#[test]
fn a_spent_budget_is_refused_in_words_the_model_can_act_on() {
    let (payload, tokens) = retriever().refuse(&call(json!({"ref": "k_AbC123dEf456"})));
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["error"], "retrieval budget exhausted");
    assert!(tokens > 0);
}

/// Both HTTP paths refuse through `refuse`, so this is the row they file.
/// Without it the budget is the only part of the retrieve loop that leaves
/// no trace, and the hit rate is computed entirely over the asks that got
/// past it.
#[test]
fn a_refusal_is_recorded_against_the_handle_that_was_asked_for() {
    let (retriever, events) = recording_retriever();
    retriever.refuse(&call(json!({"ref": "k_AbC123dEf456"})));

    let filed: Vec<_> = events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::Retrieval(e) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(filed.len(), 1, "one refusal, one row");
    assert!(filed[0].withheld, "filed, but not as a withholding");
    assert!(
        !filed[0].found,
        "a refusal must not read as the store hitting"
    );
    assert!(
        !filed[0].expired,
        "nor as an expiry: nothing was looked up to expire"
    );
    assert_eq!(filed[0].reference, "k_AbC123dEf456");
    assert_eq!(filed[0].returned_tokens, 0);
    assert_eq!(filed[0].request_id.as_deref(), Some("req-1"));
}

/// A refused call with unreadable arguments is still a refusal. Dropping
/// the row to avoid an empty handle would lose the one event the budget
/// produces, to keep a field tidy.
#[test]
fn a_refusal_with_no_readable_handle_is_still_filed() {
    let (retriever, events) = recording_retriever();
    retriever.refuse(&call(json!("{\"ref\":")));
    let filed: Vec<_> = events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::Retrieval(e) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(filed.len(), 1);
    assert!(filed[0].withheld);
    assert_eq!(filed[0].reference, "");
}

/// An answer the budget rejects is measured, refused, and filed once as a
/// refusal. Measuring it must not also file a successful retrieval, which
/// would inflate the hit count and, through the prefix tracker, could
/// promote a fragment the model never received.
#[test]
fn a_measured_answer_the_budget_refuses_is_filed_only_as_a_refusal() {
    let (retriever, events, handle) = holding_lines(200);
    let tokens = retriever.measure(&call(json!({"ref": handle}))).tokens();
    assert!(
        tokens > 1,
        "the fragment is larger than a one-token allowance"
    );
    retriever.refuse(&call(json!({"ref": handle})));

    let filed: Vec<_> = events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::Retrieval(e) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(filed.len(), 1, "one refusal and no delivered retrieval");
    assert!(filed[0].withheld);
    assert!(!filed[0].found, "a refused answer must not read as a hit");
}

/// A fragment that has expired is read once, so it is filed once, as
/// expired, and the model is told the same. Measuring and filing used to
/// read it twice: the first read deleted it, and the second found nothing
/// and filed a plain miss.
#[test]
fn an_expired_fragment_is_filed_once_as_expired() {
    use kompressor_store::types::{PutMeta, RefStore, Tenant};

    let clock = ManualClock::at(1_000);
    let store = MemoryRefStore::new().with_clock(clock.clock());
    let fragment = "alpha one\nbravo two";
    let id = kompressor_engine::refs::ref_for(fragment);
    store
        .put_many(
            &Tenant::new(""),
            &[(id, fragment.to_string())],
            &PutMeta::new(kompressor_engine::types::Kind::Text).with_ttl(10),
        )
        .unwrap();
    clock.advance(3_600);

    let (sink, events) = kompressor_stats::writer::capturing_sink(64);
    let core = AppCore::new(Config::default(), Arc::new(store), sink);
    let retriever = Retriever::new(
        Arc::new(core),
        Identity::anonymous(),
        "req-1".into(),
        "openai_chat".into(),
        None,
        std::sync::Arc::new(crate::prefixcache::PrefixTracker::new(
            std::time::Duration::ZERO,
        )),
        Some(1),
    );

    let measured = retriever.measure(&call(json!({"ref": id.to_string()})));
    let (payload, _) = retriever.commit(measured);
    let parsed: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["found"], false);
    assert_eq!(parsed["expired"], true);

    let filed: Vec<_> = events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::Retrieval(e) => Some(e),
            _ => None,
        })
        .collect();
    assert_eq!(filed.len(), 1, "one filing for the one read");
    assert!(filed[0].expired, "filed as expired, not as a plain miss");
    assert!(!filed[0].found);
}

/// A fragment with a 100-second idle window, read at `t = 1090` (90 seconds
/// in), and the core and retriever that read it. The store is shared with the
/// core so the test can ask whether the fragment is still there, through
/// `peek`, which reads without touching the idle window.
fn idle_window_fixture() -> (Retriever, Arc<AppCore>, ManualClock, String) {
    use kompressor_store::types::{PutMeta, RefStore, Tenant};

    let clock = ManualClock::at(1_000);
    let store = MemoryRefStore::new().with_clock(clock.clock());
    let fragment = "alpha one\nbravo two";
    let id = kompressor_engine::refs::ref_for(fragment);
    store
        .put_many(
            &Tenant::new(""),
            &[(id, fragment.to_string())],
            &PutMeta::new(kompressor_engine::types::Kind::Text).with_ttl(100),
        )
        .unwrap();
    clock.advance(90);

    let core = Arc::new(AppCore::new(
        Config::default(),
        Arc::new(store),
        kompressor_stats::writer::null_sink(),
    ));
    let retriever = Retriever::new(
        core.clone(),
        Identity::anonymous(),
        "req-1".into(),
        "openai_chat".into(),
        None,
        std::sync::Arc::new(crate::prefixcache::PrefixTracker::new(
            std::time::Duration::ZERO,
        )),
        Some(1),
    );
    (retriever, core, clock, id.to_string())
}

/// Committing an answer files a retrieval, and that retrieval restarts the
/// idle window. Measured 90 seconds into a 100-second window, the fragment
/// must still be there at `t = 1180`, past the original deadline of 1100.
#[test]
fn committing_an_answer_restarts_its_idle_window() {
    let (retriever, core, clock, handle) = idle_window_fixture();
    let measured = retriever.measure(&call(json!({"ref": handle})));
    let (payload, _) = retriever.commit(measured);
    assert_eq!(
        serde_json::from_str::<Value>(&payload).unwrap()["found"],
        true
    );

    clock.advance(90);
    let id = kompressor_engine::RefId::parse(&handle).unwrap();
    assert!(
        core.peek(&Identity::anonymous(), &id).is_some(),
        "the commit refreshed the idle window, so the fragment survives its original deadline"
    );
}

/// Refusing a measured answer files nothing, so it must not extend the idle
/// window either: the fragment expires at its original deadline.
#[test]
fn refusing_an_answer_does_not_restart_its_idle_window() {
    let (retriever, core, clock, handle) = idle_window_fixture();
    let _ = retriever.measure(&call(json!({"ref": handle})));
    retriever.refuse(&call(json!({"ref": handle})));

    clock.advance(90);
    let id = kompressor_engine::RefId::parse(&handle).unwrap();
    assert!(
        core.peek(&Identity::anonymous(), &id).is_none(),
        "a refusal does not touch the fragment, so it expires at its original deadline"
    );
}

#[test]
fn the_budget_is_spent_by_either_rounds_or_tokens() {
    let mut rounds = Budget::new(2, 10_000);
    assert!(!rounds.is_spent());
    rounds.spend(10);
    rounds.spend(10);
    assert!(rounds.is_spent(), "the round cap trips on its own");

    let mut tokens = Budget::new(10, 100);
    tokens.spend(150);
    assert!(tokens.is_spent(), "so does the token cap");
}

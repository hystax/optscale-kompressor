use super::compress::outside_tokens;
use super::ingress::unparsed_asks_to_stream;
use super::inline::affordable_inline;
use super::inline::inline_set_under_ceiling;
use super::prefix::{conversation_opening, prefix_identity};
use super::*;
use crate::prefixcache;
use http::HeaderMap;
use kompressor_core::auth::Identity;
use kompressor_engine::messages::Message;
use kompressor_engine::refs::{RefId, ref_for};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn a_namespaced_model_is_renamed_for_anthropics_own_api() {
    use bytes::Bytes;
    use kompressor_wire::ApiFamily;
    let body = |model: &str| {
        Bytes::from(
            serde_json::json!({"model": model, "max_tokens": 64000,
                               "messages": [{"role": "user", "content": "anthropic/ stays"}]})
            .to_string(),
        )
    };
    let model = |bytes: &Bytes| {
        serde_json::from_slice::<serde_json::Value>(bytes).unwrap()["model"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let anthropic = Some(ApiFamily::AnthropicMessages);
    let renamed = super::model_for_upstream(
        body("anthropic/claude-opus-5-5"),
        anthropic,
        "https://api.anthropic.com",
    );
    assert_eq!(model(&renamed), "claude-opus-5-5");
    let content = serde_json::from_slice::<serde_json::Value>(&renamed).unwrap();
    assert_eq!(
        content["messages"][0]["content"], "anthropic/ stays",
        "only the model field is touched"
    );

    // A gateway wants the namespace; so does every other family.
    for (family, origin) in [
        (anthropic, "https://openrouter.ai"),
        (anthropic, "http://127.0.0.1:8080"),
        (Some(ApiFamily::OpenAiChat), "https://api.anthropic.com"),
        (None, "https://api.anthropic.com"),
    ] {
        let sent = body("anthropic/claude-opus-5-5");
        assert_eq!(
            super::model_for_upstream(sent.clone(), family, origin),
            sent,
            "{family:?} to {origin}"
        );
    }
    // A bare name is forwarded byte for byte.
    let bare = body("claude-opus-5-5");
    assert_eq!(
        super::model_for_upstream(bare.clone(), anthropic, "https://api.anthropic.com"),
        bare
    );
}

#[test]
fn the_prompt_outside_the_messages_is_its_system_prompt_and_tools() {
    let messages_only = serde_json::json!({"messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(outside_tokens(&messages_only), 0);
    let full = serde_json::json!({
        "system": [{"type": "text", "text": "You are a coding agent. ".repeat(100)}],
        "tools": [{"name": "Bash", "description": "Run a command. ".repeat(50), "input_schema": {}}],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let outside = outside_tokens(&full);
    assert!(outside > 500, "{outside}");
    let without_tools = serde_json::json!({"system": full["system"].clone(), "messages": []});
    assert!(outside_tokens(&without_tools) < outside);
}

fn priced(sizes: &[u32]) -> Vec<(RefId, u32)> {
    sizes
        .iter()
        .enumerate()
        .map(|(n, size)| (ref_for(&format!("fragment {n}")), *size))
        .collect()
}

fn message(role: &str, text: &str) -> Message {
    use kompressor_engine::messages::{Message, MessageContent};
    Message {
        role: role.to_string(),
        content: MessageContent::Text(text.to_string()),
        meta: Default::default(),
    }
}

#[test]
fn a_promotion_that_rewrites_most_of_the_prompt_is_refused() {
    // The case measured on 2026-10-07, in miniature. A 175-token fragment
    // was promoted into a message near the front, 6,144 tokens of prefix
    // followed it, and the model would have had to fetch it 35 more times
    // to break even.
    let id = ref_for("the retry helper body");
    let carrier = format!("def retry(): ref:{id}");
    let messages = vec![
        message("user", "go"),
        message("tool", &carrier),
        // Everything after the carrier is what gets re-read.
        message("tool", &"x ".repeat(20_000)),
    ];
    let kept = affordable_inline(&messages, vec![id], 1_000_000, 0, |_| 175);
    assert!(
        kept.is_empty(),
        "a break this far ahead of what it protects must not be paid"
    );
}

#[test]
fn a_promotion_near_the_end_of_the_prompt_is_cheap_and_allowed() {
    // Same fragment, same size, but nothing follows it: the prefix survives
    // and the promotion costs only the compression it forfeits.
    let id = ref_for("the retry helper body");
    let messages = vec![
        message("tool", &"x ".repeat(20_000)),
        message("tool", &format!("def retry(): ref:{id}")),
    ];
    let kept = affordable_inline(&messages, vec![id], 1_000_000, 0, |_| 175);
    assert_eq!(kept, vec![id], "nothing follows it, so there is no break");
}

#[test]
fn a_fragment_already_inline_is_not_re_judged() {
    // No message carries the handle, so there is no marker to replace and
    // no break to pay. Dropping it here would churn the set every turn,
    // which is the prefix rewrite this whole rule exists to avoid.
    let id = ref_for("somewhere else entirely");
    let messages = vec![message("user", "go")];
    let kept = affordable_inline(&messages, vec![id], 1_000_000, 0, |_| 1);
    assert_eq!(kept, vec![id]);
}

#[test]
fn the_set_stops_at_the_ceiling_and_says_what_it_dropped() {
    let set = priced(&[1_000, 1_000, 1_000]);
    let (kept, refused, spent) = inline_set_under_ceiling(&set, 2_000);
    assert_eq!((kept.len(), refused, spent), (2, 1, 2_000));
}

#[test]
fn admission_is_in_order_so_it_survives_the_ceiling_rising() {
    // The property the provider cache depends on. The set only grows and
    // the context it is measured against only grows, so a fragment admitted
    // on one turn must still be admitted on the next -- otherwise a handle
    // reappears where inline text was, the prefix is rewritten, and
    // everything after it is billed at full price again.
    let early = priced(&[1_000, 1_000, 1_000]);
    let (first, _, _) = inline_set_under_ceiling(&early, 2_000);

    // A later turn: same set in the same order, plus one more, bigger
    // ceiling.
    let mut later = early.clone();
    later.push((ref_for("fragment 3"), 500));
    let (second, _, _) = inline_set_under_ceiling(&later, 3_500);

    assert!(
        first.iter().all(|id| second.contains(id)),
        "a fragment was evicted: {first:?} then {second:?}"
    );
    assert_eq!(second.len(), 4, "and the room freed up was used");
}

#[test]
fn one_oversized_fragment_does_not_block_the_rest() {
    // Skipped rather than stopped: a single huge fragment at the head of
    // the queue would otherwise shut the whole mechanism down behind it,
    // and the small ones after it are the cheap ones to protect.
    let set = priced(&[10_000, 100, 100]);
    let (kept, refused, spent) = inline_set_under_ceiling(&set, 1_000);
    assert_eq!((kept.len(), refused, spent), (2, 1, 200));
}

#[test]
fn a_fragment_the_store_lost_costs_nothing_and_stays() {
    // `peek` answers `None` for an expired or evicted fragment, which is
    // priced at zero. Dropping it here would be the wrong call twice over:
    // it is free to carry, and removing it from the set is the prefix
    // rewrite this whole ordering exists to avoid.
    let set = priced(&[0, 1_000]);
    let (kept, refused, _) = inline_set_under_ceiling(&set, 500);
    assert_eq!((kept.len(), refused), (1, 1));
}

#[test]
fn a_ceiling_of_zero_keeps_nothing() {
    let set = priced(&[1, 1]);
    let (kept, refused, _) = inline_set_under_ceiling(&set, 0);
    assert!(kept.is_empty());
    assert_eq!(refused, 2);
}

/// The relevance rule that decides a proactive expansion.
#[test]
fn a_turn_is_about_a_fragment_only_on_several_substantial_words() {
    let fragment = "ERROR in src/payments/refund.rs: ledger reconciliation failed for order 4471";

    // Two substantial words in common: this turn is about that fragment.
    assert!(query_is_about("why did the refund ledger fail?", fragment));

    // One word is not enough. A single shared token is how an unscoped
    // expansion turns a short message into someone else's tool output.
    assert!(!query_is_about("tell me about the ledger", fragment));

    // Short words are excluded: `the`, `and`, `src`, `for` appear in
    // almost any fragment and would expand everything.
    assert!(!query_is_about("the and for src", fragment));

    // Unrelated text matches nothing.
    assert!(!query_is_about("what is the weather in Glasgow", fragment));

    // An empty query asks about nothing.
    assert!(!query_is_about("", fragment));

    // Case and punctuation do not matter.
    assert!(query_is_about("REFUND -- LEDGER?", fragment));
}

#[test]
fn a_shared_preamble_does_not_merge_two_conversations() {
    // The reason the identity is learned rather than derived. Two tasks
    // behind one constant preamble must not land on one key: under
    // `first_seen` they would share a watermark, and a floor that may fall
    // but never rise means the fresher conversation drags the older one's
    // floor to 0 and its next turn rewrites bytes the provider holds.
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    let preamble = "you are a helpful terminal agent";
    let identify = |task: &str| {
        let opening = conversation_opening(&[
            Message::text("developer", preamble),
            Message::text("user", task),
        ]);
        let refs: Vec<&str> = opening.iter().map(String::as_str).collect();
        tracker.identify(&prefixcache::identity_chain(&refs))
    };
    let one = identify("fix the failing test in parser.rs");
    let two = identify("add a changelog entry");
    assert!(one.is_some() && two.is_some());
    assert_ne!(one, two, "the task must reach the identity");
}

#[test]
fn identical_openings_do_not_share_prefix_state_across_tenants_or_models() {
    use kompressor_core::Config;
    use kompressor_store::memory::MemoryRefStore;
    use kompressor_store::types::Tenant;

    let core = kompressor_core::AppCore::new(
        Config::default(),
        Arc::new(MemoryRefStore::new()),
        kompressor_stats::writer::null_sink(),
    );
    let state = ProxyState::new(Arc::new(core), reqwest::Client::new());
    let make_identity = |tenant: &str| Identity {
        tenant: Tenant::new(tenant),
        mode: None,
        trusted: false,
    };
    let body = |model: &str| {
        Bytes::from(
            json!({
                "model": model,
                "messages": [{"role": "user", "content": "same opening"}]
            })
            .to_string(),
        )
    };
    let get = |identity: &Identity, provider: &str, model: &str| {
        prefix_identity(
            &state,
            identity,
            Some(ApiFamily::OpenAiChat),
            &body(model),
            provider,
            &HeaderMap::new(),
        )
        .map(|found| found.fingerprint)
    };

    let tenant_a = make_identity("tenant-a");
    let tenant_b = make_identity("tenant-b");
    let first = get(&tenant_a, "openai", "gpt-5");
    assert_eq!(get(&tenant_a, "openai", "gpt-5"), first);
    assert_ne!(get(&tenant_b, "openai", "gpt-5"), first);
    assert_ne!(get(&tenant_a, "anthropic", "gpt-5"), first);
    assert_ne!(get(&tenant_a, "openai", "gpt-4"), first);
    assert_eq!(state.prefixes.tracked(), 4);
}

#[test]
fn a_conversation_is_still_itself_twenty_turns_later() {
    // The property the tracker turns on. A later turn APPENDS, so the
    // opening it was first seen with is still its opening and must resolve
    // to the same identity — the failure this replaces moved the key every
    // turn, giving 23 keys across 24 requests of one conversation.
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    let mut messages = vec![
        Message::text("developer", "preamble"),
        Message::text("user", "the opening ask"),
    ];
    let identify = |messages: &[Message]| {
        let opening = conversation_opening(messages);
        let refs: Vec<&str> = opening.iter().map(String::as_str).collect();
        tracker.identify(&prefixcache::identity_chain(&refs))
    };
    let turn_one = identify(&messages);
    assert!(turn_one.is_some());
    for turn in 0..20 {
        messages.push(Message::text("assistant", format!("reply {turn}")));
        messages.push(Message::text("user", format!("follow-up {turn}")));
        assert_eq!(
            identify(&messages),
            turn_one,
            "turn {turn} changed identity"
        );
    }
}

#[test]
fn identical_openings_that_part_are_two_conversations() {
    // Three attempts of one Harbor task open byte-identically. Filed as
    // one conversation, the later attempts inherited the first one's
    // cache-lifetime flag and wrote one-hour entries from their first
    // request.
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    let identify = |texts: &[String]| {
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        tracker.identify(&prefixcache::identity_chain(&refs))
    };
    let attempt = |name: &str, turns: usize| {
        let mut texts = vec!["preamble".to_string(), "the task".to_string()];
        for turn in 0..turns {
            texts.push(format!("{name} call {turn}"));
            texts.push(format!("{name} result {turn}"));
        }
        texts
    };

    let first = identify(&attempt("a", 0));
    assert_eq!(identify(&attempt("a", 4)), first);
    // Only the opening of a history eight messages longer: not that
    // conversation's next turn, so another attempt from its first request.
    let second = identify(&attempt("b", 0));
    assert_ne!(second, first, "a fresh attempt is another conversation");
    assert_eq!(
        identify(&attempt("b", 1)),
        second,
        "and stays one once it parts"
    );
    for turns in 2..6 {
        assert_eq!(identify(&attempt("b", turns)), second, "turn {turns}");
        assert_eq!(identify(&attempt("a", turns + 4)), first, "turn {turns}");
    }
    let third = identify(&attempt("c", 1));
    assert!(third != first && third != second);
}

#[test]
fn a_rewritten_tail_is_still_the_same_conversation() {
    // The one rewrite measured in 958 requests reached two messages back.
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    let identify = |texts: &[&str]| tracker.identify(&prefixcache::identity_chain(texts));
    let id = identify(&["preamble", "task"]);
    assert_eq!(
        identify(&["preamble", "task", "call", "result", "reminder"]),
        id
    );
    assert_eq!(
        identify(&["preamble", "task", "call", "retried", "reminder"]),
        id
    );
    assert_eq!(
        identify(&["preamble", "task", "call", "retried", "reminder", "next"]),
        id
    );
    // A replay that stops within the rewrite allowance is not a
    // departure either.
    assert_eq!(identify(&["preamble", "task", "call", "retried"]), id);
}

#[test]
fn a_fresh_attempt_leaves_the_running_one_its_identity() {
    // Measured: a second attempt at a Harbor task started while the first
    // was still working. Filed under the first, its opening request read
    // as a 15k-token cache loss 52 s after the first's last turn.
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    let identify = |texts: &[&str]| tracker.identify(&prefixcache::identity_chain(texts));
    let running = ["preamble", "task", "a1", "r1", "a2", "r2", "a3", "r3"];
    let first = identify(&running[..2]);
    assert_eq!(identify(&running), first);

    let fresh = identify(&["preamble", "task"]);
    assert_ne!(fresh, first);
    // Both carry on, interleaved, each as itself — the earlier one
    // through a rewrite of its tail too.
    assert_eq!(identify(&["preamble", "task", "b1", "s1"]), fresh);
    assert_eq!(identify(&[&running[..], &["a4", "r4"]].concat()), first);
    assert_eq!(identify(&["preamble", "task", "b1", "s1", "b2"]), fresh);
    assert_eq!(identify(&[&running[..], &["a4b", "r4b"]].concat()), first);

    // A third attempt is a third conversation.
    let third = identify(&["preamble", "task"]);
    assert!(third != first && third != fresh);
    assert_eq!(identify(&["preamble", "task", "c1", "t1"]), third);
    assert_eq!(
        identify(&["preamble", "task", "b1", "s1", "b2", "s2"]),
        fresh
    );
}

#[test]
fn a_short_history_still_shares_its_opening_until_it_parts() {
    // Within the rewrite allowance a replay is indistinguishable from a
    // retry, so the two stay together until a departure.
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    let identify = |texts: &[&str]| tracker.identify(&prefixcache::identity_chain(texts));
    let first = identify(&["preamble", "task"]);
    assert_eq!(identify(&["preamble", "task", "a1", "r1"]), first);
    assert_eq!(identify(&["preamble", "task"]), first);
}

#[test]
fn a_conversation_that_opens_inside_anothers_preamble_is_told_apart() {
    // Deepest match wins. A conversation first seen at two messages must
    // not swallow one that opens with the same two and goes elsewhere.
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    let identify = |texts: &[&str]| tracker.identify(&prefixcache::identity_chain(texts));
    let shallow = identify(&["preamble", "task one"]);
    let deeper = identify(&["preamble", "task two", "and more"]);
    assert_ne!(shallow, deeper);
    // Each is still recognised as itself once both are known.
    assert_eq!(identify(&["preamble", "task one", "later turn"]), shallow);
    assert_eq!(
        identify(&["preamble", "task two", "and more", "later"]),
        deeper
    );
}

#[test]
fn an_empty_conversation_has_no_identity() {
    let tracker = prefixcache::PrefixTracker::new(Duration::ZERO);
    assert!(tracker.identify(&[]).is_none());
    assert!(conversation_opening(&[]).is_empty());
}

#[test]
fn a_streamed_request_is_recognised_without_being_parsed() {
    let headers = HeaderMap::new();
    assert!(unparsed_asks_to_stream(
        br#"{"model":"gpt-5","stream":true,"messages":[]}"#,
        &headers
    ));
    assert!(unparsed_asks_to_stream(br#"{"stream" : true }"#, &headers));
    assert!(!unparsed_asks_to_stream(
        br#"{"stream":false,"messages":[]}"#,
        &headers
    ));
    assert!(!unparsed_asks_to_stream(br#"{"messages":[]}"#, &headers));
    assert!(!unparsed_asks_to_stream(
        br#"{"note":"the word stream appears here"}"#,
        &headers
    ));

    let mut accepts = HeaderMap::new();
    accepts.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("text/event-stream"),
    );
    assert!(
        unparsed_asks_to_stream(br#"{}"#, &accepts),
        "some SDKs say it in the Accept header and nowhere else"
    );
}

#[test]
fn a_stream_with_no_content_type_is_still_the_stream_we_asked_for() {
    // chatgpt.com sends the Responses SSE stream with no Content-Type.
    // Requiring the header put every subscription stream on the buffered
    // path, where the relay never runs — so the model's retrieve call went
    // to the client, which rejected it, and the answer was wrong.
    let bare = HeaderMap::new();
    assert!(is_event_stream(&bare, true));
    // Nothing was asked for, so nothing is assumed.
    assert!(!is_event_stream(&bare, false));
}

#[test]
fn a_content_type_that_is_present_is_believed_over_what_we_asked_for() {
    // An upstream answering JSON to a streamed request is answering
    // something else — an error, most likely. Relaying that as SSE would
    // find no frames in it and hand the client an empty body.
    let mut json = HeaderMap::new();
    json.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    assert!(!is_event_stream(&json, true));

    let mut sse = HeaderMap::new();
    sse.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    assert!(is_event_stream(&sse, true));
    // A provider that labels the stream is believed whatever we asked.
    assert!(is_event_stream(&sse, false));
    sse.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("Text/Event-Stream; charset=utf-8"),
    );
    assert!(is_event_stream(&sse, true));
}

/// `stream_options` is only legal beside `"stream": true`. The rewrite decided
/// "streaming" from the `Accept` header too, so a Chat request with no stream
/// flag and `Accept: text/event-stream` had the option added and came back 400.
#[test]
fn usage_is_only_forced_on_a_body_that_itself_asks_to_stream() {
    use super::rewrite::force_usage;
    use kompressor_wire::ApiFamily;

    let mut unflagged = json!({"model": "m", "messages": []});
    assert!(!force_usage(&mut unflagged, ApiFamily::OpenAiChat));
    assert!(unflagged.get("stream_options").is_none(), "{unflagged}");

    let mut off = json!({"model": "m", "messages": [], "stream": false});
    assert!(!force_usage(&mut off, ApiFamily::OpenAiChat));
    assert!(off.get("stream_options").is_none(), "{off}");

    let mut on = json!({"model": "m", "messages": [], "stream": true});
    assert!(force_usage(&mut on, ApiFamily::OpenAiChat));
    assert_eq!(on["stream_options"]["include_usage"], json!(true));

    // Already asked for: nothing to strip afterwards.
    assert!(!force_usage(&mut on, ApiFamily::OpenAiChat));
    // And only Chat has the knob.
    let mut responses = json!({"model": "m", "input": [], "stream": true});
    assert!(!force_usage(&mut responses, ApiFamily::OpenAiResponses));
}

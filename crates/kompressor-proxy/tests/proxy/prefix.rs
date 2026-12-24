//! The provider's cached prefix: what is frozen, what thaws, and whose it is.

use crate::support::{Harness, answering, log_payload};
use serde_json::{Value, json};

#[tokio::test]
async fn a_cold_prefix_is_compressed_even_where_cache_control_pinned_it() {
    // The whole point of `PrefixCache::Cold`, end to end. The enum, the
    // `effective_frozen` rule and its tests all shipped; nothing ever
    // constructed anything but `Warm`, so the cold path was unreachable.
    //
    // Turn one: the client pins a prefix with `cache_control` and the provider
    // reports it read nothing from cache. Turn two: the same prefix arrives,
    // and the freeze that was protecting a cache which does not exist is
    // lifted.
    //
    // Anthropic-shaped because `cache_control` is Anthropic's; an OpenAI Chat
    // body freezes nothing, so there is no prefix to have an opinion about.
    let harness = Harness::new().await;
    answering_warm_then_without_cache(&harness).await;

    let pinned = log_payload(400);
    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0",
                 "cache_control": {"type": "ephemeral"}, "content": pinned}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1",
                 "content": log_payload(400)}
            ]}
        ]
    });

    // Three turns, because a lapse takes two observations to establish. Turn
    // one is served from cache, so the prefix is known to be cacheable at all;
    // turn two is served nothing, which is the lapse; turn three acts on it.
    // A bare zero on turn one would mean "new", not "cold" — the provider
    // reads nothing because the entry does not exist yet.
    harness.post("/v1/messages", &body).await;
    harness.post("/v1/messages", &body).await;
    harness.post("/v1/messages", &body).await;

    let seen = harness.upstream_json().await;
    let sent = harness.upstream_bodies().await;
    assert_eq!(sent.len(), 3, "all three turns reached the provider");

    // Compared on the parsed field, not the serialized body: the payload has
    // newlines and the body escapes them, so a substring check against the raw
    // JSON fails on content that is in fact byte-identical.
    let pinned_first = seen[1]["messages"][0]["content"][0]["content"]
        .as_str()
        .expect("the pinned tool_result survives as text");
    assert_eq!(
        pinned_first, pinned,
        "the turns before the lapse must forward the pinned prefix untouched"
    );
    // Turn two is smaller. Both halves of `PrefixCache::Cold` are now in
    // place: the message freeze lifts via `effective_frozen`, and the slot
    // pinned by `cache_control` lifts because its protection says it is only
    // load-bearing `WhileCached`. Either half alone changes nothing here,
    // because on Anthropic the same marker does both jobs.
    //
    // Strictly smaller, not merely not-larger: `<=` is true when nothing
    // happens, which is how an earlier version of this test passed while the
    // cold path never ran.
    assert!(
        sent[2].len() < sent[1].len(),
        "the provider reported no cache read, so turn two should compress the \
         prefix it froze: {} then {}",
        sent[1].len(),
        sent[2].len()
    );
}

#[tokio::test]
async fn a_miss_the_provider_wrote_back_keeps_the_freeze() {
    // The same three turns as above, except the miss on turn two also wrote
    // the prefix back, as Anthropic does whenever `cache_control` asks it to.
    // The provider then holds exactly what turn two sent, so turn three must
    // send it again: lifting the freeze would rewrite the entry just paid for.
    let harness = Harness::new().await;
    answering_warm_then_missing(&harness, 22_363).await;

    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0",
                 "cache_control": {"type": "ephemeral"}, "content": log_payload(400)}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1",
                 "content": log_payload(400)}
            ]}
        ]
    });
    harness.post("/v1/messages", &body).await;
    harness.post("/v1/messages", &body).await;
    harness.post("/v1/messages", &body).await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 3, "all three turns reached the provider");
    assert_eq!(
        seen[2]["messages"][0], seen[1]["messages"][0],
        "the prefix the miss wrote back must go out unchanged"
    );
}

#[tokio::test]
async fn the_tail_the_provider_has_not_cached_yet_is_compressed() {
    // `FrozenPrefix::FirstSeen`, end to end.
    //
    // Claude Code marks `cache_control` on its FINAL message, so the
    // marker-derived floor is `max(i) + 1` — the whole conversation, including
    // what arrived this turn. Measured across a 20-turn Harbor run,
    // `frozen + opaque == messages_total` on every single turn: the engine was
    // handed nothing it was allowed to move, while 19,431 tokens of
    // conversation tail went into the cache untouched.
    //
    // Those tail bytes are in no cache entry when they arrive, so compressing
    // them invalidates nothing — and the prefix in front of them is left
    // exactly as it was, so the existing hit still lands.
    let harness = Harness::with(|config| {
        config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
    })
    .await;
    answering(&harness).await;

    let opening = log_payload(400);
    let mut messages = vec![json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_0", "content": opening.clone()}
    ]})];
    // Turn one establishes the watermark: whatever the client had already
    // arranged to be cached before this proxy wrote anything.
    messages[0]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
    let body = |messages: &Vec<Value>| json!({"model": "claude-sonnet-4-5", "max_tokens": 1024, "messages": messages});
    harness.post("/v1/messages", &body(&messages)).await;

    // Turn two: the breakpoint moves to the new final message, as an agent
    // advancing its cache does. Everything between is the tail.
    messages[0]["content"][0]
        .as_object_mut()
        .expect("a tool_result block")
        .remove("cache_control");
    let tail = log_payload(400);
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": tail.clone()},
    ]}));
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_2",
         "cache_control": {"type": "ephemeral"}, "content": "the newest turn"}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 2, "both turns reached the provider");

    // The half that protects the bill: message zero was cached before this
    // proxy touched anything, and must go out byte-identical or the provider
    // re-reads everything after it at full price.
    let cached = seen[1]["messages"][0]["content"][0]["content"]
        .as_str()
        .expect("the cached prefix survives as text");
    assert_eq!(
        cached, opening,
        "the prefix the provider already holds must not move"
    );

    // The half that earns it.
    let sent_tail = seen[1]["messages"][1]["content"][0]["content"]
        .as_str()
        .expect("the tail survives as text");
    assert!(
        sent_tail.len() < tail.len(),
        "the tail is in no cache entry yet, so it should have been compressed: \
         {} of {}",
        sent_tail.len(),
        tail.len()
    );
}

#[tokio::test]
async fn a_marked_final_message_is_compressed_on_arrival_and_never_again() {
    // The other half of `first_seen`. The test above ends on a tiny marked
    // message, so it never asked what happens to a compressible one. It went
    // out whole, pinned by its own `cache_control`, and was compressed on the
    // next turn once the marker had moved on — rewriting bytes the provider
    // had just cached, every turn. Measured on the 89-task run of 2026-10-30:
    // 134,355 tokens re-written one turn after being cached, and two losses
    // of ~49,000 tokens where a run of those rewrites outlasted the provider's
    // lookback.
    let harness = Harness::with(|config| {
        config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
    })
    .await;
    answering(&harness).await;

    let body = |messages: &Vec<Value>| json!({"model": "claude-sonnet-4-5", "max_tokens": 1024, "messages": messages});
    let mut messages = vec![json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_0",
         "cache_control": {"type": "ephemeral"}, "content": "the opening"}
    ]})];
    harness.post("/v1/messages", &body(&messages)).await;

    // Turn two: a compressible result arrives as the marked final message.
    messages[0]["content"][0]
        .as_object_mut()
        .expect("a tool_result block")
        .remove("cache_control");
    let arrived = log_payload(400);
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1",
         "cache_control": {"type": "ephemeral"}, "content": arrived.clone()}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    // Turn three: the marker moves on, as Claude Code moves it.
    messages[1]["content"][0]
        .as_object_mut()
        .expect("a tool_result block")
        .remove("cache_control");
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_2",
         "cache_control": {"type": "ephemeral"}, "content": "the newest turn"}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 3, "every turn reached the provider");
    let on_arrival = seen[1]["messages"][1]["content"][0]["content"]
        .as_str()
        .expect("the new result survives as text");
    assert!(
        on_arrival.len() < arrived.len(),
        "the marked final message is in no cache entry yet, so it should be \
         compressed the turn it arrives: {} of {}",
        on_arrival.len(),
        arrived.len()
    );
    assert_eq!(
        seen[1]["messages"][1]["content"][0]["cache_control"],
        json!({"type": "ephemeral"}),
        "the client's breakpoint stays where it put it"
    );
    assert_eq!(
        seen[2]["messages"][1]["content"][0]["content"].as_str(),
        Some(on_arrival),
        "what was cached on arrival must go out byte-identical the turn after"
    );
}

#[tokio::test]
async fn a_conversation_moved_to_a_fallback_model_keeps_its_compression() {
    // Claude Code answers a refusal by re-sending the same request under a
    // fallback model and staying there. The model is part of the conversation
    // identity, so the proxy saw a new conversation, froze it to the client's
    // marker on first sight, and the tool result the earlier model had been
    // sent compressed went out whole on every turn after. Measured on
    // 2026-11-10 (`11-03-18`): dna-insert compressed 3.8–5.2% per attempt
    // against about 30% before the switch.
    let harness = Harness::with(|config| {
        config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
    })
    .await;
    answering(&harness).await;

    let body = |model: &str, messages: &Vec<Value>| json!({"model": model, "max_tokens": 1024, "messages": messages});
    let mut messages = vec![json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_0",
         "cache_control": {"type": "ephemeral"}, "content": "the opening"}
    ]})];
    harness
        .post("/v1/messages", &body("claude-opus-5-5", &messages))
        .await;

    messages[0]["content"][0]
        .as_object_mut()
        .expect("a tool_result block")
        .remove("cache_control");
    let arrived = log_payload(400);
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1",
         "cache_control": {"type": "ephemeral"}, "content": arrived.clone()}
    ]}));
    harness
        .post("/v1/messages", &body("claude-opus-5-5", &messages))
        .await;
    // The refused request again, under the fallback model.
    harness
        .post("/v1/messages", &body("claude-opus-5", &messages))
        .await;
    // And the session carries on there, the marker moving to the newest turn.
    messages[1]["content"][0]
        .as_object_mut()
        .expect("a tool_result block")
        .remove("cache_control");
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_2",
         "cache_control": {"type": "ephemeral"}, "content": "the newest turn"}
    ]}));
    harness
        .post("/v1/messages", &body("claude-opus-5", &messages))
        .await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 4, "every request reached the provider");
    let before = seen[1]["messages"][1]["content"][0]["content"]
        .as_str()
        .expect("the result survives as text");
    assert!(
        before.len() < arrived.len(),
        "the earlier model was sent it compressed"
    );
    assert_eq!(
        seen[2]["messages"][1]["content"][0]["content"].as_str(),
        Some(before),
        "nothing is cached under the fallback model, so the result should go \
         out as the earlier model was sent it, not whole"
    );
    assert_eq!(
        seen[3]["messages"][1]["content"][0]["content"].as_str(),
        Some(before),
        "and every later turn under the fallback model must send it the same way"
    );
}

#[tokio::test]
async fn two_conversations_behind_one_preamble_file_different_identities() {
    // The other half of the identity contract, and the one that was missing.
    // Stability without discrimination is a key that names the CLIENT: an
    // agent harness opens every task with the same preamble, so hashing the
    // first message alone put unrelated conversations in one bucket.
    // Measured on a four-task Harbor run — all 76 turns of four tasks filed
    // ONE fingerprint, and the same one a different run had filed two hours
    // earlier.
    //
    // It costs more than tidy accounting. Under `first_seen` a shared key is
    // a shared watermark, and the floor may fall but never rise: the second
    // task opening at 0 drags the first task's floor down with it, and the
    // first task's next turn rewrites a prefix the provider is holding.
    let harness = Harness::new().await;
    answering(&harness).await;

    let preamble = "you are a terminal agent. answer briefly.";
    for task in ["fix the failing test in parser.rs", "add a changelog entry"] {
        harness
            .post(
                "/v1/chat/completions",
                &json!({"model": "gpt-5.5", "messages": [
                    {"role": "system", "content": preamble},
                    {"role": "user", "content": format!("{task}\n{}", log_payload(40))},
                ]}),
            )
            .await;
    }

    let filed: Vec<Option<String>> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::ProxyRequest(e) => Some(e.conversation),
            _ => None,
        })
        .collect();
    assert_eq!(filed.len(), 2, "two conversations, two rows");
    assert!(
        filed.iter().all(|c| c.is_some()),
        "both must be identified: {filed:?}"
    );
    assert_ne!(
        filed[0], filed[1],
        "two tasks behind one preamble must not share a conversation: {filed:?}"
    );
}

#[tokio::test]
async fn every_turn_of_one_conversation_files_the_same_identity() {
    // What makes the savings headline priceable. `tokens_in`/`tokens_out` are
    // per-request sums, so a message compressed on turn ten is counted again
    // on every turn after it and the total over-counts by roughly how long a
    // message survives; grouping by this column is what turns that windowed
    // sum into unique bytes.
    //
    // The property that matters is STABILITY across turns, which is the same
    // one the prefix tracker needs: an agent advances its breakpoint every
    // turn, so a naive key over the whole frozen prefix moves with it. Three
    // turns, one identity.
    let harness = Harness::new().await;
    answering(&harness).await;

    let mut messages: Vec<Value> = Vec::new();
    for turn in 0..3 {
        for message in messages.iter_mut() {
            message["content"][0]
                .as_object_mut()
                .expect("a tool_result block")
                .remove("cache_control");
        }
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": format!("toolu_{turn}"),
             "cache_control": {"type": "ephemeral"},
             "content": format!("turn {turn} {}", log_payload(40))}
        ]}));
        harness
            .post(
                "/v1/messages",
                &json!({"model": "claude-sonnet-4-5", "max_tokens": 1024,
                        "messages": messages}),
            )
            .await;
    }

    let filed: Vec<Option<String>> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::ProxyRequest(e) => Some(e.conversation),
            _ => None,
        })
        .collect();
    assert_eq!(filed.len(), 3, "three turns, three rows");
    assert!(
        filed.iter().all(|c| c.is_some()),
        "a frozen prefix has an identity: {filed:?}"
    );
    assert_eq!(
        filed
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        1,
        "one conversation must file one identity, not one per turn: {filed:?}"
    );
    let id = filed[0].clone().expect("an identity");
    assert_eq!(
        id.len(),
        16,
        "fixed-width hex groups and sorts cleanly: {id}"
    );
}

#[tokio::test]
async fn a_conversation_with_nothing_frozen_still_has_an_identity() {
    // The gap the first version shipped with. The identity was taken from the
    // *frozen* head, and OpenAI has no `cache_control` markers, so its floor is
    // always 0 and every row filed a null conversation — measured at 66 of 66
    // on a gpt-5.5 run, i.e. the accounting was missing on exactly the provider
    // where the engine removes 61% of what it sees.
    let harness = Harness::new().await;
    answering(&harness).await;

    // A conversation grows: message zero stays put and later turns append,
    // which is what makes the head a stable key. A first version of this test
    // sent a different single message each turn and was really asserting that
    // two unrelated conversations collide.
    let mut messages = vec![json!({"role": "user", "content": "the opening turn"})];
    for turn in 0..2 {
        messages.push(json!({
            "role": "user",
            "content": format!("turn {turn} {}", log_payload(200))
        }));
        harness
            .post(
                "/v1/chat/completions",
                &json!({"model": "gpt-4o", "messages": messages}),
            )
            .await;
    }

    let filed: Vec<Option<String>> = harness
        .events
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            kompressor_stats::events::Event::ProxyRequest(e) => Some(e.conversation),
            _ => None,
        })
        .collect();
    assert_eq!(filed.len(), 2, "two turns, two rows");
    assert!(
        filed.iter().all(|c| c.is_some()),
        "a conversation with no frozen prefix is still a conversation: {filed:?}"
    );
    assert_eq!(
        filed
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        1,
        "and both turns belong to the same one: {filed:?}"
    );
}

#[tokio::test]
async fn a_first_turn_that_creates_cache_must_not_thaw_the_next_one() {
    // The field bug. A provider answering the FIRST request of a conversation
    // reports `cache_read = 0` with a nonzero `cache_creation`: it read
    // nothing because nothing was cached yet, and it is busy writing the
    // entry. Reading that zero as a lapse inverted the feature — the next turn
    // ran with the freeze lifted and rewrote the prefix just written.
    //
    // Measured on a Claude Code subscription session: turn one
    // `cache_read=0` / `cache_creation=22,363`; turn three then ran with
    // `frozen_messages=0` and the provider served only 14,176 of the 22,363 it
    // held — 8,187 tokens re-read at full price, once per conversation. Turn
    // four returned to `frozen_messages=2` as soon as a nonzero read arrived,
    // which is what identified this as the per-turn cache state rather than
    // the monotonic watermark.
    //
    // Same two-message shape as the cold-prefix test above, deliberately: a
    // first version used one message, which never reached the lift at all and
    // passed with the guard removed.
    let harness = Harness::new().await;
    answering_by_creating_cache(&harness).await;

    let pinned = log_payload(400);
    let body = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_0",
                 "cache_control": {"type": "ephemeral"}, "content": pinned}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1",
                 "content": log_payload(400)}
            ]}
        ]
    });
    harness.post("/v1/messages", &body).await;
    harness.post("/v1/messages", &body).await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 2, "both turns reached the provider");
    let sent = |turn: usize| {
        seen[turn]["messages"][0]["content"][0]["content"]
            .as_str()
            .expect("the pinned prefix survives as text")
            .to_string()
    };
    assert_eq!(
        sent(0),
        pinned,
        "turn one forwards the pinned prefix untouched"
    );
    assert_eq!(
        sent(1),
        pinned,
        "turn one CREATED that cache entry, so turn two must not rewrite it — \
         zero reads on a first turn mean new, not lapsed"
    );
}

/// A provider that always serves this prefix from cache.
async fn answering_from_cache(harness: &Harness) {
    use wiremock::matchers::method;
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 2, "output_tokens": 2,
                      "cache_read_input_tokens": 20733,
                      "cache_creation_input_tokens": 2870}
        })))
        .mount(&harness.server)
        .await;
}

#[tokio::test]
async fn a_discard_does_not_cache_raw_bytes_a_later_turn_will_rewrite() {
    // The second transition. Discarding forwards the client's ORIGINAL bytes,
    // so the provider caches those; a later turn that compresses the same
    // messages sends different bytes and the prefix misses from there on.
    //
    // Measured on a 39-request Opus run: turns four and five discarded, turn
    // six compressed, and the cache fell back to turn four's prefix — losing
    // exactly `cw[4] + cw[5]` = 8,299 tokens, 11.1% of everything that run
    // wrote. The flip is raw-to-compressed, so suppressing the reverse would
    // not have helped.
    //
    // The guard stays in force while nothing is cached, which is why this test
    // establishes a cached prefix first.
    let harness = Harness::with(|config| {
        config.proxy.frozen_prefix = kompressor_core::config::FrozenPrefix::FirstSeen;
        // The shape the field runs discarded on: a small request whose saving
        // is outweighed by the injected retrieve tool, so the serialized body
        // comes out larger than it went in.
        config.proxy.retrieve_tool = kompressor_core::config::RetrieveTool::Always;
        config.proxy.min_tokens = 16;
        config.engine.min_compress_chars = 64;
    })
    .await;
    answering_from_cache(&harness).await;

    let mut messages = vec![json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_0",
         "cache_control": {"type": "ephemeral"}, "content": "the opening turn"}
    ]})];
    let body = |messages: &Vec<Value>| {
        json!({
            "model": "claude-sonnet-4-5", "max_tokens": 1024,
            // A `tools` array for the retrieve tool to be appended to: with no
            // tools field there is nothing to inject into, the body never
            // grows, and the guard this test is about never fires.
            "tools": [{"name": "read_file", "description": "Read a file",
                       "input_schema": {"type": "object"}}],
            "messages": messages
        })
    };
    // Turn one teaches the tracker the prefix is cached.
    harness.post("/v1/messages", &body(&messages)).await;

    // Then a compressible message arrives and stays for the rest of the
    // conversation. Whatever the proxy sends for it on the turn it arrives, it
    // must keep sending.
    // Just big enough to be looked at, small enough that what it saves is
    // outweighed by the injected retrieve tool -- so the serialized body comes
    // out LARGER and the guard discards the whole request.
    let payload = log_payload(22);
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": payload}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_2", "content": log_payload(200)}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    let seen = harness.upstream_json().await;
    assert_eq!(seen.len(), 3, "three turns reached the provider");
    let sent = |turn: usize| {
        seen[turn]["messages"][1]["content"][0]["content"]
            .as_str()
            .expect("the message survives as text")
            .to_string()
    };
    assert_eq!(
        sent(1),
        sent(2),
        "the bytes sent for a message on the turn it arrives are the bytes the \
         provider cached; sending different ones later misses the prefix"
    );
}

#[tokio::test]
async fn the_marker_rule_still_freezes_the_whole_conversation() {
    // The control, and the shipped default. Same traffic, same assertions,
    // `FrozenPrefix::Marker` — the tail must come back untouched, or the test
    // above is measuring something other than the setting it names.
    let harness = Harness::new().await;
    answering(&harness).await;

    let opening = log_payload(400);
    let mut messages = vec![json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_0",
         "cache_control": {"type": "ephemeral"}, "content": opening.clone()}
    ]})];
    let body = |messages: &Vec<Value>| json!({"model": "claude-sonnet-4-5", "max_tokens": 1024, "messages": messages});
    harness.post("/v1/messages", &body(&messages)).await;

    messages[0]["content"][0]
        .as_object_mut()
        .expect("a tool_result block")
        .remove("cache_control");
    let tail = log_payload(400);
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": tail.clone()},
    ]}));
    messages.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_2",
         "cache_control": {"type": "ephemeral"}, "content": "the newest turn"}
    ]}));
    harness.post("/v1/messages", &body(&messages)).await;

    let seen = harness.upstream_json().await;
    let sent_tail = seen[1]["messages"][1]["content"][0]["content"]
        .as_str()
        .expect("the tail survives as text");
    assert_eq!(
        sent_tail, tail,
        "under the marker rule the newest breakpoint freezes the tail too"
    );
}

/// A provider that answers with usage reporting **zero** cache reads.
/// A provider that serves this prefix from cache once, then stops.
///
/// Warm THEN zero, because a bare zero is not a lapse. The first request of any
/// conversation reads nothing — the entry does not exist yet — so treating that
/// as evidence of a cold prefix thaws a cache the previous turn had just
/// created. A lapse is a prefix that *was* served and now is not, and only that
/// sequence produces `PrefixCache::Cold`.
async fn answering_warm_then_without_cache(harness: &Harness) {
    answering_warm_then_missing(harness, 0).await;
}

/// Served from cache once, then never again, each miss writing `written`
/// tokens back — the provider re-creating the entry it just missed.
async fn answering_warm_then_missing(harness: &Harness, written: u32) {
    use wiremock::matchers::method;
    use wiremock::{Mock, ResponseTemplate};
    let usage = |read: u32, written: u32| {
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 1000, "output_tokens": 2,
                      "cache_read_input_tokens": read,
                      "cache_creation_input_tokens": written}
        }))
    };
    // Mounted first and capped, so it answers the opening turn only.
    Mock::given(method("POST"))
        .respond_with(usage(41_116, 0))
        .up_to_n_times(1)
        .mount(&harness.server)
        .await;
    Mock::given(method("POST"))
        .respond_with(usage(0, written))
        .mount(&harness.server)
        .await;
}

/// A provider that never serves from cache, and says so by *creating* one.
///
/// The first turn of every conversation looks like this, which is why zero
/// reads alone must not be read as a lapse.
async fn answering_by_creating_cache(harness: &Harness) {
    use wiremock::matchers::method;
    use wiremock::{Mock, ResponseTemplate};
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 1000, "output_tokens": 2,
                      "cache_read_input_tokens": 0,
                      "cache_creation_input_tokens": 22363}
        })))
        .mount(&harness.server)
        .await;
}

#[tokio::test]
async fn a_growing_conversation_keeps_one_cache_identity() {
    // The fix, end to end. An agent advances its cache breakpoint as the
    // conversation extends, so the *frozen prefix* grows every turn — measured
    // on a Claude Code run, `frozen_messages` went 0, 3, 4, 5, 7 … 26 across
    // 24 requests. The first fingerprint hashed that whole prefix, so the key
    // moved with it and evidence filed on one turn was looked up under a key
    // the next turn never asked about: 23 keys, one conversation, never a
    // match.
    //
    // The breakpoint has to *move* for this to test anything. A first version
    // pinned only message zero, which froze exactly one message every turn and
    // therefore passed with the old key too.
    let harness = Harness::new().await;
    answering_warm_then_without_cache(&harness).await;

    let mut messages: Vec<Value> = Vec::new();
    for turn in 0..3 {
        // Everything so far loses the breakpoint; the newest turn carries it.
        for message in messages.iter_mut() {
            message["content"][0]
                .as_object_mut()
                .expect("a tool_result block")
                .remove("cache_control");
        }
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": format!("toolu_{turn}"),
             "cache_control": {"type": "ephemeral"},
             "content": log_payload(200)}
        ]}));
        harness
            .post(
                "/v1/messages",
                &json!({"model": "claude-sonnet-4-5", "max_tokens": 1024,
                        "messages": messages}),
            )
            .await;
    }
    assert_eq!(harness.upstream_bodies().await.len(), 3);

    // One conversation, one entry. With the whole-prefix key this is three.
    assert_eq!(
        harness.state.prefixes().tracked(),
        1,
        "a growing conversation must keep one cache identity"
    );
}

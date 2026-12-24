use super::compress::compress_messages;
use super::outcome::CompressStats;
use super::read::{ReadLedger, ReadOpportunity, read_key, read_opportunity};
use super::*;
use crate::options::EngineOptions;
use crate::read_lifecycle::{ReadDecision, ReadPolicy};
use crate::types::Mode;
use std::collections::BTreeMap;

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

fn run(messages: &mut [Message], opts: &EngineOptions, req: RequestOptions) -> CompressStats {
    let mut refs = opts.collector();
    compress_messages(messages, opts, &req, &mut refs)
}

#[test]
fn the_models_own_turns_are_never_compressed() {
    let opts = EngineOptions::default();
    let payload = log_payload(200);
    let mut messages = vec![
        Message::text("system", payload.clone()),
        Message::text("assistant", payload.clone()),
        Message::text("user", payload.clone()),
    ];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    match (&messages[0].content, &messages[1].content) {
        (MessageContent::Text(system), MessageContent::Text(assistant)) => {
            assert_eq!(system, &payload);
            assert_eq!(assistant, &payload);
        }
        _ => panic!("content shape changed"),
    }
    assert_eq!(stats.protected_by_reason.get("role:system"), Some(&1));
    assert_eq!(stats.protected_by_reason.get("role:assistant"), Some(&1));
    assert_eq!(stats.compressed_messages, 1, "only the user turn");
}

#[test]
fn a_harness_tool_result_arriving_as_user_is_compressible() {
    // agent harnesses deliver terminal output as a user message, which is
    // why `user` is deliberately absent from the protected roles
    let opts = EngineOptions::default();
    let mut messages = vec![Message::text("user", log_payload(300))];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    assert_eq!(stats.compressed_messages, 1);
}

#[test]
fn the_frozen_prefix_comes_back_byte_identical() {
    let opts = EngineOptions::default();
    let payload = log_payload(200);
    let mut messages = vec![
        Message::text("user", payload.clone()),
        Message::text("user", payload.clone()),
    ];
    let stats = run(
        &mut messages,
        &opts,
        RequestOptions {
            frozen_message_count: 1,
            ..Default::default()
        },
    );
    match &messages[0].content {
        MessageContent::Text(t) => assert_eq!(t, &payload),
        _ => panic!(),
    }
    assert_eq!(stats.protected_by_reason.get("frozen"), Some(&1));
}

#[test]
fn a_message_compresses_the_same_however_much_follows_it() {
    // The property the proxy's provider-cache story rests on, and the one
    // that decides whether the frozen floor may be lowered at all.
    //
    // A provider caches a *prefix of bytes*. If turn five and turn twenty
    // both send message three, they must send it identically or the cache
    // misses from that byte onward and everything after it is re-read at
    // full price. Compressing history is only safe because the engine's
    // output for a message does not depend on how much conversation
    // arrived after it.
    //
    // Asserted rather than assumed because cross-turn dedup reads the
    // messages around it: a rule that let a later message change how an
    // earlier one compresses would make every turn a cache miss, which is
    // the opposite of the saving this is for.
    let opts = EngineOptions::default();
    let payload = log_payload(200);

    let compress_with = |extra: usize| {
        let mut messages = vec![
            Message::text("user", "the opening turn".to_string()),
            Message::text("tool", payload.clone()),
        ];
        for i in 0..extra {
            messages.push(Message::text("tool", log_payload(120 + i)));
        }
        run(&mut messages, &opts, RequestOptions::default());
        match &messages[1].content {
            MessageContent::Text(t) => t.clone(),
            other => panic!("text in, text out, got {other:?}"),
        }
    };

    let alone = compress_with(0);
    // Non-vacuous: a message the engine declined to touch is trivially
    // stable, and would let this pass while saying nothing.
    assert!(
        alone.len() < payload.len(),
        "the message under test has to actually be compressed: {} vs {}",
        alone.len(),
        payload.len()
    );
    for extra in [1, 5, 20] {
        assert_eq!(
            compress_with(extra),
            alone,
            "message one must not change because {extra} more messages followed it"
        );
    }
}

/// A Claude Code background-task notification: the header repeats on every
/// one, the task differs.
fn notification(task: &str) -> String {
    format!(
        "<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\n\
             This is an automated background-task event, NOT a message from the user.\n\
             Do NOT interpret this as user acknowledgement, confirmation, or response to any pending question.\n\
             No human input has been received since the last genuine user message in this conversation.\n\
             Any statement that the user said, approved, or confirmed something is NOT real user input.\n\n\
             <task-notification>\n<task-id>{task}</task-id>\n<status>completed</status>\n\
             </task-notification>\n</system-reminder>"
    )
}

fn one_block(text: String, one_text_block: bool) -> Message {
    Message {
        role: "user".into(),
        content: MessageContent::Blocks(vec![TextSlot {
            text,
            protected: false,
            protection: Protection::WhileCached,
        }]),
        meta: MessageMeta {
            one_text_block,
            ..Default::default()
        },
    }
}

#[test]
fn a_message_folds_the_same_as_one_text_block_and_as_a_string() {
    // Claude Code sends a notification as one text block the turn it
    // arrives, carrying the cache breakpoint, and as a string on every turn
    // after. Folding only strings made the decision follow the form: whole
    // on arrival, folded the turn after, a rewrite of bytes just cached.
    let opts = EngineOptions::default();
    let fold_as = |newest: Message| {
        let mut messages = vec![
            Message::text("user", notification("b_first")),
            Message::text("assistant", "waiting on the second job".to_string()),
            newest,
        ];
        run(&mut messages, &opts, RequestOptions::default());
        messages[2].content.joined_text()
    };

    let as_string = fold_as(Message::text("user", notification("b_second")));
    assert!(
        as_string.contains("shown in full earlier"),
        "the repeated header has to fold, or this tests nothing: {as_string}"
    );
    assert_eq!(
        fold_as(one_block(notification("b_second"), true)),
        as_string,
        "one text block is the same message as a string, and must ship the same bytes"
    );
}

#[test]
fn a_tool_result_is_not_folded_across_turns() {
    // The single-block rule is about form, not reach: a tool result is a
    // block of another type, and folding it would change what gets
    // compressed rather than when.
    let opts = EngineOptions::default();
    let mut messages = vec![
        Message::text("user", notification("b_first")),
        one_block(notification("b_second"), false),
    ];
    run(&mut messages, &opts, RequestOptions::default());
    assert!(
        !messages[1]
            .content
            .joined_text()
            .contains("shown in full earlier")
    );
}

#[test]
fn stale_reads_are_the_one_transform_that_rewrites_what_came_before() {
    // The prefix-monotonic invariant, stated as a test because exactly one
    // thing in this engine breaks it.
    //
    // `crossturn` documents the rule: a message is matched only against
    // strictly earlier ones, so the output of `0..k` is byte-identical
    // whether or not `k+1` exists, and appending a turn never rewrites an
    // earlier one. That is what lets the proxy compress history and still
    // hit the provider's cache.
    //
    // Stale-read is the exception. A later *write* to the same path
    // replaces an earlier read with a marker, so appending a turn does
    // rewrite an earlier turn. Measured on a Harbor run with the floor
    // lowered: turn five sent a read and the provider cached it, turn six
    // added the edit, and 4,324 cached tokens were re-written at 1.25x.
    //
    // Asserted in both directions so that whoever makes stale-read causal
    // finds this test rather than the bill: the first half is a tripwire on
    // a known violation, and the second is the property the proxy relies on
    // when it turns the feature off.
    let payload = log_payload(200);
    let read = || Message {
        role: "tool".into(),
        content: MessageContent::Text(payload.clone()),
        meta: MessageMeta {
            tool_name: Some("read".into()),
            file_path: Some("src/a.rs".into()),
            ..Default::default()
        },
    };
    let edit = || Message {
        role: "tool".into(),
        content: MessageContent::Text("patched".into()),
        meta: MessageMeta {
            tool_name: Some("edit".into()),
            file_path: Some("src/a.rs".into()),
            ..Default::default()
        },
    };
    let sent = |opts: &EngineOptions, with_edit: bool| {
        let mut messages = vec![Message::text("user", "go".to_string()), read()];
        if with_edit {
            messages.push(edit());
        }
        run(&mut messages, opts, RequestOptions::default());
        match &messages[1].content {
            MessageContent::Text(t) => t.clone(),
            other => panic!("text in, text out, got {other:?}"),
        }
    };

    let on = EngineOptions::default();
    assert!(on.enable_stale_read, "the default this is about");
    assert_ne!(
        sent(&on, true),
        sent(&on, false),
        "with stale reads on, appending an edit rewrites the read before it \
             — if this now passes, the transform became causal and the proxy no \
             longer needs to switch it off"
    );

    let off = EngineOptions {
        enable_stale_read: false,
        ..EngineOptions::default()
    };
    assert_eq!(
        sent(&off, true),
        sent(&off, false),
        "with them off the prefix is monotonic: the read the provider has \
             already cached goes out unchanged"
    );
}

#[test]
fn skips_are_weighted_by_tokens_as_well_as_counted() {
    // The count map alone cannot rank anything. A message skipped for
    // being below the floor and a whole declined payload are one row each
    // in `skipped_by_reason` and could hardly differ more in what they are
    // worth pursuing.
    let opts = EngineOptions::default();
    let payload = log_payload(200);
    let mut messages = vec![
        Message::text("tool", "tiny".to_string()),
        Message::text("assistant", payload.clone()),
        Message {
            role: "tool".into(),
            content: MessageContent::Opaque,
            meta: MessageMeta::default(),
        },
    ];
    let stats = run(&mut messages, &opts, RequestOptions::default());

    let counts = &stats.skipped_by_reason;
    let tokens = &stats.skipped_tokens_by_reason;
    assert_eq!(
        counts.keys().collect::<Vec<_>>(),
        tokens.keys().collect::<Vec<_>>(),
        "the two maps must partition the same skips"
    );
    assert_eq!(counts.get("below_min_chars"), Some(&1));
    assert_eq!(
        tokens.get("below_min_chars"),
        Some(&1),
        "\"tiny\" is one token, and a floor skip is cheap by construction"
    );
    assert!(
        tokens
            .get("protected:role:assistant")
            .is_some_and(|t| *t > 100),
        "the protected payload is where the mass is: {tokens:?}"
    );
    // The limitation, asserted rather than left to be discovered: the
    // engine holds no text for an opaque message, so it cannot say what
    // the provider billed for it. 0 here means unknown, not empty.
    assert_eq!(counts.get("opaque"), Some(&1));
    assert_eq!(tokens.get("opaque"), Some(&0));
}

#[test]
fn a_cold_prefix_is_no_longer_frozen() {
    // The freeze exists to protect a cache read. Once the cache has lapsed
    // there is nothing to protect and the prefix is the cheapest text in
    // the request to remove, so the same request compresses where it
    // previously came back whole.
    let opts = EngineOptions::default();
    let payload = log_payload(200);
    let mut messages = vec![Message::text("user", payload.clone())];
    let stats = run(
        &mut messages,
        &opts,
        RequestOptions {
            frozen_message_count: 1,
            prefix_cache: PrefixCache::Cold,
            ..Default::default()
        },
    );
    match &messages[0].content {
        MessageContent::Text(t) => assert!(t.len() < payload.len(), "a cold prefix compresses"),
        _ => panic!(),
    }
    assert_eq!(stats.protected_by_reason.get("frozen"), None);
    assert_eq!(stats.frozen_messages, 0);
}

#[test]
fn a_slot_pinned_only_by_a_cache_breakpoint_lifts_when_the_cache_is_gone() {
    // The half of `PrefixCache::Cold` that lives below the message. On
    // Anthropic one `cache_control` marker does both jobs — it puts the
    // message in the frozen count *and* pins its block — so lifting
    // `effective_frozen` alone changed nothing: the message thawed and the
    // slot stayed shut. Measured before this existed, the request went out
    // byte-identical on both turns.
    let opts = EngineOptions::default();
    let payload = log_payload(200);
    let slot = |protection| TextSlot {
        text: payload.clone(),
        protected: true,
        protection,
    };
    let pinned = |protection, prefix_cache| {
        let mut messages = vec![Message {
            role: "user".into(),
            content: MessageContent::Blocks(vec![slot(protection)]),
            meta: MessageMeta::default(),
        }];
        run(
            &mut messages,
            &opts,
            RequestOptions {
                prefix_cache,
                ..Default::default()
            },
        );
        match &messages[0].content {
            MessageContent::Blocks(slots) => slots[0].text.len(),
            _ => panic!("the shape survives"),
        }
    };

    assert!(
        pinned(Protection::WhileCached, PrefixCache::Cold) < payload.len(),
        "a breakpoint naming a cache that is gone protects nothing"
    );
    assert_eq!(
        pinned(Protection::WhileCached, PrefixCache::Warm),
        payload.len(),
        "while the cache is live the breakpoint is load-bearing and the \
             bytes must not move"
    );
    assert_eq!(
        pinned(Protection::Always, PrefixCache::Cold),
        payload.len(),
        "a signature or a citation is not about the cache: no prefix state \
             makes it safe to rewrite"
    );
}

#[test]
fn warm_is_the_default_a_caller_gets() {
    // Guessing `Cold` on a live cache costs a re-read of everything after
    // the first rewritten byte; guessing `Warm` on a dead one leaves a
    // saving unclaimed. The cheap mistake is the default.
    assert_eq!(PrefixCache::default(), PrefixCache::Warm);
    let req = RequestOptions {
        frozen_message_count: 3,
        ..Default::default()
    };
    assert_eq!(req.effective_frozen(), 3);
}

#[test]
fn a_later_message_points_at_what_an_earlier_one_showed() {
    // End to end: the same file content twice, and the second copy folds.
    let opts = EngineOptions::default();
    let body: String = (0..40)
        .map(|i| format!("    total_{i} = accumulate(rows, {i}, offset={})\n", i * 7))
        .collect();
    let mut messages = vec![
        Message::text("tool", body.clone()),
        Message::text("tool", body.clone()),
    ];
    run(&mut messages, &opts, RequestOptions::default());
    let second = match &messages[1].content {
        MessageContent::Text(t) => t.clone(),
        _ => panic!(),
    };
    assert!(
        second.contains("shown in full earlier"),
        "the second copy points back: {second}"
    );
}

#[test]
fn the_first_message_keeps_the_bytes_the_second_points_at() {
    let opts = EngineOptions::default();
    let body: String = (0..40)
        .map(|i| format!("    total_{i} = accumulate(rows, {i}, offset={})\n", i * 7))
        .collect();
    let mut one = vec![Message::text("tool", body.clone())];
    run(&mut one, &opts, RequestOptions::default());
    let alone = match &one[0].content {
        MessageContent::Text(t) => t.clone(),
        _ => panic!(),
    };

    let mut two = vec![
        Message::text("tool", body.clone()),
        Message::text("tool", body.clone()),
    ];
    run(&mut two, &opts, RequestOptions::default());
    let first = match &two[0].content {
        MessageContent::Text(t) => t.clone(),
        _ => panic!(),
    };
    assert_eq!(
        alone, first,
        "adding a second message must not change the first — the cache prefix"
    );
}

#[test]
fn a_cache_control_message_is_withheld() {
    let opts = EngineOptions::default();
    let payload = log_payload(200);
    let mut messages = vec![Message {
        role: "user".into(),
        content: MessageContent::Text(payload.clone()),
        meta: MessageMeta {
            cache_control: true,
            ..Default::default()
        },
    }];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    assert_eq!(stats.protected_by_reason.get("flagged"), Some(&1));
    match &messages[0].content {
        MessageContent::Text(t) => assert_eq!(t, &payload),
        _ => panic!(),
    }
}

#[test]
fn an_override_can_reenable_compression_for_the_assistant() {
    let opts = EngineOptions {
        protected_roles: vec![],
        ..Default::default()
    };
    let mut messages = vec![Message::text("assistant", log_payload(300))];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    assert_eq!(stats.compressed_messages, 1);
    assert!(stats.protected_by_reason.is_empty());
}

#[test]
fn opaque_content_passes_through_and_is_counted_as_skipped() {
    let opts = EngineOptions::default();
    let mut messages = vec![Message {
        role: "user".into(),
        content: MessageContent::Opaque,
        meta: MessageMeta::default(),
    }];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    assert_eq!(stats.skipped_messages, 1);
    assert_eq!(stats.compressed_messages, 0);
}

#[test]
fn block_content_is_compressed_per_slot_and_protected_slots_survive() {
    let opts = EngineOptions::default();
    let payload = log_payload(300);
    let mut messages = vec![Message {
        role: "user".into(),
        content: MessageContent::Blocks(vec![
            TextSlot {
                text: payload.clone(),
                protected: true,
                protection: Protection::Always,
            },
            TextSlot::new(payload.clone()),
        ]),
        meta: MessageMeta::default(),
    }];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    match &messages[0].content {
        MessageContent::Blocks(slots) => {
            assert_eq!(slots[0].text, payload, "a cache breakpoint keeps its bytes");
            assert!(slots[1].text.chars().count() < payload.chars().count());
        }
        _ => panic!(),
    }
    assert_eq!(stats.compressed_messages, 1);
}

#[test]
fn a_handle_stranded_in_protected_content_is_reported() {
    let opts = EngineOptions::default();
    let handle = crate::refs::ref_for("elided fragment");
    let quoted = format!("earlier I saw [... 4 items omitted [ref:{handle}]] in the output");
    let mut messages = vec![Message::text("assistant", quoted)];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    assert_eq!(stats.protected_refs, vec![handle]);
    assert_eq!(stats.protected_ref_messages, 1);
    assert!(stats.protected_ref_reasons.contains("role:assistant"));
}

#[test]
fn a_read_a_later_edit_invalidated_is_replaced_with_a_retrievable_marker() {
    let opts = EngineOptions::default();
    let file = "x = 1\n".repeat(200);
    let mut messages = vec![
        Message {
            role: "tool".into(),
            content: MessageContent::Text(file.clone()),
            meta: MessageMeta {
                tool_name: Some("read_file".into()),
                file_path: Some("src/app.py".into()),
                ..Default::default()
            },
        },
        Message {
            role: "tool".into(),
            content: MessageContent::Text("ok".into()),
            meta: MessageMeta {
                tool_name: Some("write_file".into()),
                file_path: Some("src/app.py".into()),
                ..Default::default()
            },
        },
    ];
    let mut refs = opts.collector();
    let stats = compress_messages(&mut messages, &opts, &RequestOptions::default(), &mut refs);
    match &messages[0].content {
        MessageContent::Text(t) => {
            assert!(t.starts_with("[Read content stale: src/app.py"));
            assert!(t.contains("ref:k_"));
        }
        _ => panic!(),
    }
    assert_eq!(stats.by_type.get("stale_read"), Some(&1));
    assert!(!refs.is_empty());
}

/// One run with a ledger: the conversation as the engine left it, and the
/// ledger's next value.
fn with_ledger(
    mut messages: Vec<Message>,
    decided: &BTreeMap<u64, ReadDecision>,
    may_decide: bool,
) -> (Vec<Message>, BTreeMap<u64, ReadDecision>) {
    let opts = EngineOptions::default();
    let mut refs = opts.collector();
    let stats = compress_messages(
        &mut messages,
        &opts,
        &RequestOptions {
            read_ledger: Some(ReadLedger {
                decided,
                decide: may_decide.then(ReadPolicy::default),
            }),
            ..RequestOptions::default()
        },
        &mut refs,
    );
    (messages, stats.read_decisions.into_iter().collect())
}

fn is_stale_marker(message: &Message) -> bool {
    message
        .content
        .joined_text()
        .starts_with("[Read content stale: src/a.rs")
}

/// The property the ledger exists for: a run that may not decide leaves a
/// read alone however plainly a later write invalidates it, so appending a
/// turn cannot rewrite an earlier one.
#[test]
fn with_a_ledger_a_read_is_replaced_only_once_a_deciding_run_has_said_so() {
    let conversation = read_then_write("ok", false);
    let none = BTreeMap::new();

    let (warm, decided) = with_ledger(conversation.clone(), &none, false);
    assert!(!is_stale_marker(&warm[0]), "a warm run decides nothing");
    assert!(decided.is_empty());

    let (cold, decided) = with_ledger(conversation.clone(), &none, true);
    assert!(is_stale_marker(&cold[0]), "the deciding run replaces it");
    assert_eq!(
        decided
            .iter()
            .map(|(key, made)| (*key, *made))
            .collect::<Vec<_>>(),
        vec![(read_key(0, &conversation[0]), ReadDecision::Stale)]
    );

    // Every later run replays it, to the byte, and decides nothing new.
    let (replayed, again) = with_ledger(conversation.clone(), &decided, false);
    assert_eq!(replayed, cold);
    assert_eq!(again, decided);
}

/// What `0..k` compresses to must not depend on what follows `k`. Checked
/// at every length, with a second read the ledger does not hold sitting
/// in front of a write that would otherwise invalidate it.
#[test]
fn replaying_a_ledger_is_prefix_monotonic() {
    let mut conversation = read_then_write("ok", false);
    conversation.push(Message::text("user", "and the other file?"));
    let mut second = read_then_write("ok", false);
    for message in &mut second {
        message.meta.file_path = Some("src/b.rs".into());
    }
    conversation.extend(second);
    conversation.push(Message::text("user", "thanks"));

    // Decided when only the first read had been written over.
    let (_, decided) = with_ledger(conversation[..2].to_vec(), &BTreeMap::new(), true);
    assert_eq!(decided.len(), 1);

    let (whole, _) = with_ledger(conversation.clone(), &decided, false);
    assert!(is_stale_marker(&whole[0]));
    assert!(
        !whole[3]
            .content
            .joined_text()
            .starts_with("[Read content stale"),
        "the second read was invalidated on a warm turn and stays as it was"
    );
    for length in 1..conversation.len() {
        let (shorter, _) = with_ledger(conversation[..length].to_vec(), &decided, false);
        assert_eq!(shorter[..], whole[..length], "the first {length} messages");
    }
}

/// A key names a message by where it sits and what it said, so a ledger
/// entry cannot attach to another message at the same index.
#[test]
fn a_ledger_entry_belongs_to_one_message() {
    let conversation = read_then_write("ok", false);
    let key = read_key(0, &conversation[0]);
    let mut edited = conversation[0].clone();
    edited.content = MessageContent::Text("y = 2\n".repeat(200));
    assert_ne!(read_key(0, &edited), key, "other text");
    assert_ne!(read_key(1, &conversation[0]), key, "another position");
    let mut other_file = conversation[0].clone();
    other_file.meta.file_path = Some("src/b.rs".into());
    assert_ne!(read_key(0, &other_file), key, "another file");

    let stray: BTreeMap<u64, ReadDecision> = [(key, ReadDecision::Stale)].into();
    let (out, decided) = with_ledger(vec![edited.clone()], &stray, false);
    assert_eq!(out[0], edited_as_compressed_without_a_ledger(&edited));
    assert!(decided.is_empty());
}

fn edited_as_compressed_without_a_ledger(message: &Message) -> Message {
    let opts = EngineOptions::default();
    let mut refs = opts.collector();
    let mut messages = vec![message.clone()];
    compress_messages(&mut messages, &opts, &RequestOptions::default(), &mut refs);
    messages.remove(0)
}

/// Anthropic delivers a tool result as blocks. One unpinned block is the
/// same read as a string; one pinned for good — a citation — is not ours.
#[test]
fn with_a_ledger_a_read_delivered_as_one_block_is_replaced() {
    let as_block = |protected: bool| {
        let mut conversation = read_then_write("ok", false);
        conversation[0].content = MessageContent::Blocks(vec![TextSlot {
            text: "x = 1\n".repeat(200),
            protected,
            protection: Protection::Always,
        }]);
        conversation
    };
    let (out, decided) = with_ledger(as_block(false), &BTreeMap::new(), true);
    assert!(is_stale_marker(&out[0]));
    assert!(matches!(&out[0].content, MessageContent::Blocks(slots) if slots.len() == 1));
    assert_eq!(decided.len(), 1);

    let pinned = as_block(true);
    let (out, decided) = with_ledger(pinned.clone(), &BTreeMap::new(), true);
    assert_eq!(out[0], pinned[0]);
    assert!(decided.is_empty());

    // Without a ledger the lifecycle keeps the reach it always had.
    let opts = EngineOptions::default();
    let mut refs = opts.collector();
    let mut legacy = as_block(false);
    compress_messages(&mut legacy, &opts, &RequestOptions::default(), &mut refs);
    assert!(!is_stale_marker(&legacy[0]));
}

/// One run under a ledger with a policy and options of the caller's choosing.
fn deciding(
    mut messages: Vec<Message>,
    opts: &EngineOptions,
    decided: &BTreeMap<u64, ReadDecision>,
    decide: Option<ReadPolicy>,
) -> (Vec<Message>, BTreeMap<u64, ReadDecision>, CompressStats) {
    let mut refs = opts.collector();
    let stats = compress_messages(
        &mut messages,
        opts,
        &RequestOptions {
            read_ledger: Some(ReadLedger { decided, decide }),
            ..RequestOptions::default()
        },
        &mut refs,
    );
    let made = stats.read_decisions.iter().copied().collect();
    (messages, made, stats)
}

/// A read as Anthropic delivers it: one block, with the lines it asked for.
fn block_read(path: &str, text: String, range: Option<(u64, u64)>) -> Message {
    Message {
        role: "user".into(),
        content: MessageContent::Blocks(vec![TextSlot::new(text)]),
        meta: MessageMeta {
            tool_name: Some("Read".into()),
            file_path: Some(path.into()),
            read_range: range,
            ..Default::default()
        },
    }
}

fn assistant(text: &str) -> Message {
    Message::text("assistant", text)
}

const SUPERSEDING: ReadPolicy = ReadPolicy {
    superseded: true,
    matured: None,
};

#[test]
fn a_read_a_later_read_contains_is_replaced_and_says_where_it_went() {
    let file = "x = 1\n".repeat(200);
    let conversation = vec![
        block_read("src/a.rs", file.clone(), Some((40, 60))),
        assistant("Let me see the whole file."),
        block_read("src/a.rs", file.clone(), Some((1, 2_001))),
        assistant("Now I understand."),
    ];
    let opts = EngineOptions::default();
    let none = BTreeMap::new();

    let (warm, made, _) = deciding(conversation.clone(), &opts, &none, None);
    assert!(
        !warm[0]
            .content
            .joined_text()
            .starts_with("[Read superseded"),
        "a warm run decides nothing"
    );
    assert!(made.is_empty());

    let (cold, made, stats) = deciding(conversation.clone(), &opts, &none, Some(SUPERSEDING));
    let marker = cold[0].content.joined_text();
    assert!(
        marker.starts_with("[Read superseded: src/a.rs was read again later"),
        "{marker}"
    );
    assert!(marker.contains("ref:k_"), "and the original is retrievable");
    assert_eq!(stats.by_type.get("superseded_read"), Some(&1));
    assert_eq!(
        made.values().copied().collect::<Vec<_>>(),
        [ReadDecision::Superseded],
        "the later read is the one that stays"
    );
    assert!(
        !cold[2]
            .content
            .joined_text()
            .starts_with("[Read superseded")
    );

    // Replayed to the byte, at every length — the read it pointed at need
    // not have arrived yet for the decision to hold.
    for length in 1..=conversation.len() {
        let (shorter, _, _) = deciding(conversation[..length].to_vec(), &opts, &made, None);
        assert_eq!(shorter[..], cold[..length], "the first {length} messages");
    }

    // Off unless the policy asks: a deciding run for staleness alone.
    let (stale_only, made, _) = deciding(
        conversation.clone(),
        &opts,
        &none,
        Some(ReadPolicy::default()),
    );
    assert_eq!(stale_only[0], warm[0]);
    assert!(made.is_empty());
}

/// Twelve functions of forty-odd lines each: bodies past the length the
/// code compressor elides.
#[cfg(feature = "code-aware")]
fn source_file() -> String {
    (0..12)
        .map(|n| {
            let steps: String = (0..40)
                .map(|step| {
                    format!("    let stage_{step} = transform_{n}_{step}(input, state)?;\n")
                })
                .collect();
            format!(
                "pub fn handler_{n}(input: &Request, state: &mut State) -> Result<Reply, Error> {{\n\
                     {steps}    Ok(build_{n}(stage_39))\n}}\n\n"
            )
        })
        .collect()
}

const MATURING: ReadPolicy = ReadPolicy {
    superseded: false,
    matured: Some(crate::read_lifecycle::Maturity {
        quiesce_turns: 5,
        max_hold_turns: 25,
        min_bytes: 2_048,
    }),
};

/// The profile that leaves source alone, as the Anthropic one does.
#[cfg(feature = "code-aware")]
fn without_code_elision() -> EngineOptions {
    EngineOptions {
        enable_code_aware: false,
        ..EngineOptions::default()
    }
}

#[cfg(feature = "code-aware")]
#[test]
fn a_read_left_alone_long_enough_is_compressed_as_source_and_stays_so() {
    let mut conversation = vec![block_read(
        "src/handlers.rs",
        source_file(),
        Some((1, 2_001)),
    )];
    conversation.extend((0..5).map(|n| assistant(&format!("Working on step {n}."))));
    let opts = without_code_elision();
    let none = BTreeMap::new();

    // What the profile makes of it with no decision taken.
    let (plain, made, _) = deciding(conversation.clone(), &opts, &none, None);
    assert!(made.is_empty());

    // Four turns is not long enough.
    let early = conversation[..5].to_vec();
    let (unripe, made, _) = deciding(early, &opts, &none, Some(MATURING));
    assert_eq!(unripe[0], plain[0]);
    assert!(made.is_empty());

    let (cold, made, stats) = deciding(conversation.clone(), &opts, &none, Some(MATURING));
    let matured = cold[0].content.joined_text();
    assert!(
        matured.len() < plain[0].content.joined_text().len() / 2,
        "the bodies went: {} of {}",
        matured.len(),
        plain[0].content.joined_text().len()
    );
    assert!(
        matured.contains("pub fn handler_7("),
        "the signatures stayed"
    );
    assert!(matured.contains("ref:k_"), "and each body is retrievable");
    assert_eq!(stats.by_type.get("matured_read"), Some(&1));
    assert_eq!(
        made.values().copied().collect::<Vec<_>>(),
        [ReadDecision::Matured]
    );

    // Replayed to the byte on a warm run, at every length.
    for length in 1..=conversation.len() {
        let (shorter, again, _) = deciding(conversation[..length].to_vec(), &opts, &made, None);
        assert_eq!(shorter[..], cold[..length], "the first {length} messages");
        assert_eq!(again, made);
    }
}

/// A decision is never taken back, and a later deciding run can only
/// strengthen it: a matured read an edit has since invalidated is stale.
#[cfg(feature = "code-aware")]
#[test]
fn a_later_deciding_run_strengthens_a_decision_and_never_drops_one() {
    let mut conversation = vec![block_read(
        "src/handlers.rs",
        source_file(),
        Some((1, 2_001)),
    )];
    conversation.extend((0..5).map(|n| assistant(&format!("Working on step {n}."))));
    let opts = without_code_elision();
    let (_, matured, _) = deciding(
        conversation.clone(),
        &opts,
        &BTreeMap::new(),
        Some(MATURING),
    );
    assert_eq!(matured.len(), 1);

    // The file is read again: it is no longer quiet, and the decision
    // stands all the same.
    let mut touched = conversation.clone();
    touched.push(block_read(
        "src/handlers.rs",
        "fn tail() {}\n".repeat(4),
        Some((300, 304)),
    ));
    let (_, kept, _) = deciding(touched, &opts, &matured, Some(MATURING));
    assert_eq!(kept, matured);

    // Then it is edited.
    let mut edited = conversation.clone();
    edited.push(Message {
        role: "user".into(),
        content: MessageContent::Text("The file was updated.".into()),
        meta: MessageMeta {
            tool_name: Some("Edit".into()),
            file_path: Some("src/handlers.rs".into()),
            ..Default::default()
        },
    });
    let (out, stronger, _) = deciding(edited, &opts, &matured, Some(MATURING));
    assert!(
        out[0]
            .content
            .joined_text()
            .starts_with("[Read content stale")
    );
    assert_eq!(
        stronger.values().copied().collect::<Vec<_>>(),
        [ReadDecision::Stale]
    );
}

#[test]
fn the_opportunity_is_sized_without_rewriting_anything() {
    let file = "x = 1\n".repeat(400);
    let size = file.len() as u64;
    let mut conversation = vec![
        // Edited afterwards: stale.
        block_read("src/a.rs", file.clone(), Some((1, 2_001))),
        Message {
            role: "user".into(),
            content: MessageContent::Text("The file was updated.".into()),
            meta: MessageMeta {
                tool_name: Some("Edit".into()),
                file_path: Some("src/a.rs".into()),
                ..Default::default()
            },
        },
        // Read again in full afterwards: superseded.
        block_read("src/b.rs", file.clone(), Some((40, 60))),
        block_read("src/b.rs", file.clone(), Some((1, 2_001))),
        // Left alone: matured once six turns have passed.
        block_read("src/c.rs", file.clone(), Some((1, 2_001))),
    ];
    // Pinned by a cache breakpoint, which a lapsed cache does not honour.
    conversation[0].meta.cache_control = true;
    conversation.extend((0..6).map(|n| assistant(&format!("Step {n}."))));
    let before = conversation.clone();

    let policy = ReadPolicy {
        superseded: true,
        ..MATURING
    };
    let found = read_opportunity(&conversation, &policy);
    assert_eq!(conversation, before, "a measurement, not a rewrite");
    assert_eq!(found.stale, size);
    assert_eq!(found.superseded, size);
    assert_eq!(found.matured, 2 * size, "the whole read of b, and c");

    // An operator's own flag still shields a read.
    conversation[0].meta.protected = true;
    assert_eq!(read_opportunity(&conversation, &policy).stale, 0);
    assert_eq!(
        read_opportunity(&conversation, &ReadPolicy::default()),
        ReadOpportunity::default()
    );
}

/// A write that failed invalidates nothing on a deciding run either.
#[test]
fn a_deciding_run_still_ignores_a_write_that_failed() {
    let failed = read_then_write("ERROR: permission denied; file unchanged", false);
    let (out, decided) = with_ledger(failed, &BTreeMap::new(), true);
    assert!(!is_stale_marker(&out[0]));
    assert!(decided.is_empty());
}

fn read_then_write(write_result: &str, tool_error: bool) -> Vec<Message> {
    vec![
        Message {
            role: "tool".into(),
            content: MessageContent::Text("x = 1\n".repeat(200)),
            meta: MessageMeta {
                tool_name: Some("Read".into()),
                file_path: Some("src/a.rs".into()),
                ..Default::default()
            },
        },
        Message {
            role: "tool".into(),
            content: MessageContent::Text(write_result.into()),
            meta: MessageMeta {
                tool_name: Some("Write".into()),
                file_path: Some("src/a.rs".into()),
                tool_error,
                ..Default::default()
            },
        },
    ]
}

/// A write that failed left the file as it was, so the read before it is
/// still the truth — and the one thing the agent needs to retry.
#[test]
fn a_write_that_failed_leaves_the_read_before_it_alone() {
    let opts = EngineOptions::default();
    for (result, flagged) in [
        ("ERROR: permission denied; file unchanged", false),
        (
            "<tool_use_error>File has not been read yet.</tool_use_error>",
            false,
        ),
        ("Error: old_string not found in file", false),
        ("String to replace not found in file.", true),
    ] {
        let mut messages = read_then_write(result, flagged);
        let mut refs = opts.collector();
        let stats = compress_messages(&mut messages, &opts, &RequestOptions::default(), &mut refs);
        assert_eq!(stats.by_type.get("stale_read"), None, "{result}");
        match &messages[0].content {
            MessageContent::Text(t) => {
                assert!(!t.starts_with("[Read content stale"), "{result}: {t}")
            }
            _ => panic!(),
        }
    }
}

#[test]
fn a_write_that_succeeded_still_makes_the_read_stale() {
    let opts = EngineOptions::default();
    let mut messages = read_then_write("The file src/a.rs has been updated successfully.", false);
    let mut refs = opts.collector();
    let stats = compress_messages(&mut messages, &opts, &RequestOptions::default(), &mut refs);
    assert_eq!(stats.by_type.get("stale_read"), Some(&1));
}

#[test]
fn the_accounting_adds_up() {
    let opts = EngineOptions::default();
    let mut messages = vec![
        Message::text("user", log_payload(300)),
        Message::text("assistant", "a short reply"),
        Message::text("user", "tiny"),
    ];
    let stats = run(&mut messages, &opts, RequestOptions::default());
    assert_eq!(
        stats.compressed_messages + stats.skipped_messages,
        messages.len() as u32
    );
    assert!(stats.tokens_out < stats.tokens_in);
    assert!(stats.ratio < 1.0 && stats.ratio > 0.0);
    assert_eq!(stats.mode, Mode::Recoverable);
}

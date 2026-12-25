//! The order of [`Pass::message`]'s steps, one contract at a time.
//!
//! The behaviour of the whole pass is pinned in `tests.rs` and
//! `skip_reason_tests.rs`. Here a step is looked at through the state it leaves
//! for the next one, which the outside cannot see.

use super::*;
use crate::messages::MessageMeta;
use crate::types::Mode;

/// Cross-message folding off, so that a repeat reaches the compressors.
fn opts() -> EngineOptions {
    EngineOptions {
        mode: Mode::Recoverable,
        enable_cross_turn_dedup: false,
        ..Default::default()
    }
}

/// A log the engine elides most of, in a fragment small enough to be kept
/// inline on a second read.
fn log(name: &str) -> String {
    (0..60)
        .map(|i| format!("2026-01-02T03:04:{i:02}Z INFO {name} heartbeat seq={i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn file_read(text: String) -> Message {
    Message {
        role: "tool".into(),
        content: MessageContent::Text(text),
        meta: MessageMeta {
            tool_name: Some("Read".into()),
            file_path: Some("src/a.log".into()),
            ..Default::default()
        },
    }
}

/// Every handle compressing `message` alone elides.
fn handles(message: &Message, opts: &EngineOptions) -> Vec<RefId> {
    let mut refs = opts.collector();
    let mut messages = vec![message.clone()];
    compress_messages(&mut messages, opts, &RequestOptions::default(), &mut refs);
    let ids: Vec<RefId> = refs.pairs().iter().map(|(id, _)| *id).collect();
    assert!(
        !ids.is_empty(),
        "the payload has to be elided behind a handle"
    );
    ids
}

fn text(message: &Message) -> String {
    message.content.joined_text()
}

#[test]
fn a_keep_inline_rollback_does_not_change_what_the_next_message_sees() {
    // `elided_before` is taken before the rollback: whether message 0 was put
    // back whole is this turn's business, and what message 1 does with the
    // same bytes has to be the same on every turn.
    let opts = opts();
    let payload = Message::text("tool", log("worker"));
    let keep = handles(&payload, &opts);
    let fetches: Vec<(RefId, u32)> = keep.iter().map(|id| (*id, u32::MAX)).collect();

    let run = |keep_inline: &[RefId]| {
        let req = RequestOptions {
            keep_inline,
            fetches: &fetches,
            ..Default::default()
        };
        let mut refs = opts.collector();
        let mut messages = vec![payload.clone(), payload.clone()];
        let mut pass = Pass::new(&messages, &opts, &req, &mut refs);
        pass.message(0, &mut messages, true);
        let seen_by_the_next = pass.elided_before.clone();
        let first = text(&messages[0]);
        pass.message(1, &mut messages, true);
        (first, seen_by_the_next, text(&messages[1]), pass.finish())
    };

    let (elided, before_elided, next_to_elided, _) = run(&[]);
    let (kept, before_kept, next_to_kept, stats) = run(&keep);
    assert_ne!(elided, text(&payload), "elided when nothing asks for it");
    assert_eq!(kept, text(&payload), "and rolled back when it is fetched");
    assert_eq!(stats.kept_inline_refs.len(), keep.len());

    assert_eq!(before_elided, keep.iter().copied().collect());
    assert_eq!(before_kept, before_elided);
    assert_eq!(next_to_kept, next_to_elided);
    assert_eq!(next_to_kept, text(&payload), "a second read stays whole");
    assert_eq!(stats.skipped_by_reason.get("read_again"), Some(&1));
    assert_eq!(stats.skipped_by_reason.get("retrieved_before"), Some(&1));
}

#[test]
fn a_message_is_not_a_second_read_of_what_it_elides_itself() {
    // Its own handles join `elided_before` only after it was compared with it.
    let opts = opts();
    let req = RequestOptions::default();
    let mut refs = opts.collector();
    let mut messages = vec![Message::text("tool", log("worker")); 2];
    let mut pass = Pass::new(&messages, &opts, &req, &mut refs);

    for (index, second) in [(0, false), (1, true)] {
        let mut work = pass.begin(index, &messages[index]);
        assert_eq!(
            work.before_compression.is_some(),
            second,
            "the original is kept only when it may have to come back"
        );
        pass.compress_content(index, &mut messages[index], &opts, &mut work);
        assert!(work.compressed_here);
        pass.refuse_re_elision(&mut work);
        assert_eq!(!work.read_again.is_empty(), second, "message {index}");
    }
}

#[test]
fn a_handle_quoted_in_a_protected_message_counts_as_elided_before() {
    let opts = opts();
    let payload = Message::text("tool", log("worker"));
    let quoted = handles(&payload, &opts)[0];
    let req = RequestOptions::default();
    let mut refs = opts.collector();
    let mut messages = vec![
        Message::text("assistant", format!("It said [ref:{quoted}] there.")),
        payload.clone(),
    ];
    let mut pass = Pass::new(&messages, &opts, &req, &mut refs);
    pass.message(0, &mut messages, true);
    assert!(pass.elided_before.contains(&quoted));
    pass.message(1, &mut messages, true);
    assert_eq!(messages[1], payload, "read again, so not elided again");
    assert_eq!(pass.finish().protected_refs, [quoted]);
}

#[test]
fn a_stale_read_is_never_put_back_for_having_been_read_before() {
    // Its content is wrong, not wanted, even though the marker holds bytes an
    // earlier message elided.
    let opts = opts();
    let mut messages = vec![file_read(log("worker"))];
    let decided = BTreeMap::from([(read_key(0, &messages[0]), ReadDecision::Stale)]);
    let req = RequestOptions {
        read_ledger: Some(ReadLedger {
            decided: &decided,
            decide: None,
        }),
        ..Default::default()
    };
    let mut refs = opts.collector();
    let mut pass = Pass::new(&messages, &opts, &req, &mut refs);
    let mut work = pass.begin(0, &messages[0]);
    pass.replace_stale_read(0, &mut messages[0], &mut work);
    assert_eq!(work.applied, [Kind::StaleRead]);
    let stashed = pass.refs.stashed_since(work.inline_mark);
    assert_eq!(stashed.len(), 1);
    pass.elided_before.extend(stashed);

    pass.refuse_re_elision(&mut work);
    assert!(work.read_again.is_empty());

    // The same handle under any other kind is a second read.
    work.applied = vec![Kind::Log];
    pass.refuse_re_elision(&mut work);
    assert_eq!(work.read_again.len(), 1);
}

#[test]
fn the_ledger_records_a_read_after_a_promotion_may_have_put_it_back() {
    // It holds what was replaced, under the key of the message as it arrived.
    let opts = opts();
    // Too short for the compressors, so what is put back is the original.
    let read = file_read("The quick brown fox jumps over the lazy dog. ".repeat(6));
    let key = read_key(0, &read);
    let decided = BTreeMap::from([(key, ReadDecision::Stale)]);
    let run = |keep_inline: &[RefId]| {
        let req = RequestOptions {
            keep_inline,
            read_ledger: Some(ReadLedger {
                decided: &decided,
                decide: None,
            }),
            ..Default::default()
        };
        let mut refs = opts.collector();
        let mut messages = vec![read.clone()];
        let stats = compress_messages(&mut messages, &opts, &req, &mut refs);
        let held: Vec<RefId> = refs.pairs().iter().map(|(id, _)| *id).collect();
        (messages.remove(0), stats.read_decisions, held)
    };

    let (replaced, recorded, held) = run(&[]);
    assert_ne!(replaced, read);
    assert_eq!(recorded, [(key, ReadDecision::Stale)]);

    let (restored, recorded, _) = run(&held);
    assert_eq!(restored, read, "fetched back, so it ships whole");
    assert_eq!(recorded, [], "and nothing was replaced");
}

#[test]
fn a_matured_read_is_recorded_even_when_nothing_shrank() {
    let opts = opts();
    let mut messages = vec![file_read("too short to compress".into())];
    let key = read_key(0, &messages[0]);
    let decided = BTreeMap::from([(key, ReadDecision::Matured)]);
    let req = RequestOptions {
        read_ledger: Some(ReadLedger {
            decided: &decided,
            decide: None,
        }),
        ..Default::default()
    };
    let mut refs = opts.collector();
    let stats = compress_messages(&mut messages, &opts, &req, &mut refs);
    assert_eq!(stats.read_decisions, [(key, ReadDecision::Matured)]);
    assert_eq!(stats.compressed_messages, 0);
    assert!(
        stats.by_type.is_empty(),
        "and is not counted as a compression"
    );
}

#[test]
fn only_a_matured_read_is_compressed_under_other_options() {
    let opts = EngineOptions {
        enable_code_aware: false,
        ..opts()
    };
    let messages = vec![file_read("a".into()), file_read("b".into())];
    let decided = BTreeMap::from([(read_key(0, &messages[0]), ReadDecision::Matured)]);
    let req = RequestOptions {
        read_ledger: Some(ReadLedger {
            decided: &decided,
            decide: None,
        }),
        ..Default::default()
    };
    let mut refs = opts.collector();
    let pass = Pass::new(&messages, &opts, &req, &mut refs);
    for (index, code_aware) in [(0, true), (1, false)] {
        let work = pass.begin(index, &messages[index]);
        assert_eq!(pass.options_for(&work).enable_code_aware, code_aware);
    }
}

#[test]
fn a_later_message_folds_against_what_an_earlier_one_shipped() {
    // `seen` is fed after the promotion: message 0 is compressed and then put
    // back whole, and message 1 may point at the whole of it.
    let folding = EngineOptions {
        enable_cross_turn_dedup: true,
        ..opts()
    };
    let payload = Message::text("tool", log("worker"));
    let keep = handles(&payload, &folding);
    let req = RequestOptions {
        keep_inline: &keep,
        ..Default::default()
    };
    let mut refs = folding.collector();
    let mut messages = vec![payload.clone()];
    let mut pass = Pass::new(&messages, &folding, &req, &mut refs);
    pass.message(0, &mut messages, true);
    assert_eq!(messages[0], payload);
    let folded = pass
        .seen
        .fold(&text(&payload), &folding)
        .expect("every line of it is on screen");
    assert!(folded.contains("shown in full earlier"), "{folded}");

    // Elided, it is not there to be pointed at.
    let req = RequestOptions::default();
    let mut refs = folding.collector();
    let mut pass = Pass::new(&messages, &folding, &req, &mut refs);
    pass.message(0, &mut messages, true);
    assert_ne!(messages[0], payload);
    let against_elided = pass.seen.fold(&text(&payload), &folding);
    assert_ne!(against_elided, Some(folded));
}

#[test]
fn a_message_folds_what_it_ships_and_not_what_it_arrived_with() {
    // The fold comes after the compressors, so only the lines they left are
    // folded. Taken first, it would have pointed away the whole payload, and
    // there would be no handle.
    let folding = EngineOptions {
        enable_cross_turn_dedup: true,
        ..opts()
    };
    let mut messages = vec![
        Message::text("assistant", log("worker")),
        Message::text("tool", log("worker")),
    ];
    let mut refs = folding.collector();
    let stats = compress_messages(
        &mut messages,
        &folding,
        &RequestOptions::default(),
        &mut refs,
    );
    let shipped = text(&messages[1]);
    assert_eq!(stats.by_type.get("cross_turn"), Some(&1), "{shipped}");
    assert!(shipped.contains("shown in full earlier"), "{shipped}");
    assert_eq!(refs_in(&shipped).len(), 1, "{shipped}");
}

#[test]
fn an_opaque_message_still_takes_its_place_among_the_seen() {
    let opts = opts();
    let req = RequestOptions::default();
    let mut refs = opts.collector();
    let mut messages = vec![
        Message {
            role: "tool".into(),
            content: MessageContent::Opaque,
            meta: MessageMeta::default(),
        },
        Message::text("system", "kept"),
        Message::text("tool", log("worker")),
    ];
    let mut pass = Pass::new(&messages, &opts, &req, &mut refs);
    for index in 0..messages.len() {
        pass.message(index, &mut messages, true);
        assert_eq!(pass.seen.len(), index + 1, "one entry for every message");
    }
}

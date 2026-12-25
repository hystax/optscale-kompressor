use super::compress::{compress_messages, count_tokens};
#[cfg(feature = "code-aware")]
use super::outcome::CompressStats;
use super::pricing::{
    CACHE_DISCOUNT, CachePricing, KEEP_INLINE_MAX_FORFEIT, fetches_to_repay_a_break,
    keeping_it_inline_is_worth_it, tokens_a_rewrite_rereads,
};
use super::read::READ_AGAIN_MAX_TOKENS;
use super::*;
use crate::options::EngineOptions;
use crate::refs::RefCollector;
#[cfg(feature = "code-aware")]
use crate::refs::RefId;
use crate::tokens::estimate_tokens;
use crate::types::Mode;

fn opts() -> EngineOptions {
    EngineOptions {
        mode: Mode::Recoverable,
        ..Default::default()
    }
}

#[cfg(feature = "code-aware")]
#[test]
fn fetched_shared_bodies_do_not_expose_an_unfetched_body() {
    // Exercise both source compressors and both message representations.
    for python in [true, false] {
        for (blocks, json_envelope, keep_count) in
            [(false, false), (true, false), (false, true), (true, true)]
                .into_iter()
                .flat_map(|(blocks, json)| {
                    [1, 8].into_iter().map(move |count| (blocks, json, count))
                })
        {
            let source = |variant: &str| -> String {
                (0..18)
                    .map(|function| {
                        let mut body = String::new();
                        for step in 0..26 {
                            let value = if function == 17 && step == 17 {
                                format!("\"{variant}\"")
                            } else {
                                (function * 26 + step).to_string()
                            };
                            body.push_str(&if python {
                                format!("    step_{step} = compute(entries, {value})\n")
                            } else {
                                format!("    const step_{step} = compute(entries, {value});\n")
                            });
                        }
                        if python {
                            format!("def reconcile_{function:02}(entries):\n{body}\n")
                        } else {
                            format!("function reconcile_{function:02}(entries) {{\n{body}}}\n")
                        }
                    })
                    .collect()
            };
            let message = |text: &str| {
                let wrapped = if json_envelope {
                    serde_json::json!({"output": text, "exit_code": 0}).to_string()
                } else {
                    text.to_string()
                };
                let text = wrapped.as_str();
                let mut message = msg("tool", text);
                if blocks {
                    let mut protected = TextSlot::new("protected context");
                    protected.protected = true;
                    message.content = MessageContent::Blocks(vec![protected, TextSlot::new(text)]);
                }
                message
            };
            let mut warmup_handles = Vec::new();
            for variant in ["decoy-one", "decoy-two"] {
                let mut messages = vec![message(&source(variant))];
                let mut refs = RefCollector::new(1 << 20);
                compress_messages(
                    &mut messages,
                    &opts(),
                    &RequestOptions::default(),
                    &mut refs,
                );
                assert_eq!(refs.len(), 18);
                warmup_handles.push(refs.pairs().iter().map(|(id, _)| *id).collect::<Vec<_>>());
            }
            assert_eq!(&warmup_handles[0][..17], &warmup_handles[1][..17]);
            assert_ne!(warmup_handles[0][17], warmup_handles[1][17]);
            let keep = &warmup_handles[0][..keep_count];
            let original = message(&source("unfetched-ledger-secret"));
            let mut messages = vec![original.clone()];
            let mut refs = RefCollector::new(1 << 20);
            let stats = compress_messages(
                &mut messages,
                &opts(),
                &RequestOptions {
                    keep_inline: keep,
                    ..Default::default()
                },
                &mut refs,
            );
            let output = messages[0].content.joined_text();
            assert_eq!(stats.compressed_messages, 1);
            assert_eq!(stats.kept_inline_refs.len(), keep_count);
            assert_eq!(refs.len(), 18 - keep_count);
            assert_eq!(
                output.matches("body lines omitted").count(),
                18 - keep_count
            );
            assert!(output.contains("step_0 = compute(entries, 0)"));
            assert!(!output.contains("unfetched-ledger-secret"));
            assert!(refs.pairs().iter().all(|(id, _)| !keep.contains(id)));
            assert!(
                refs.pairs()
                    .iter()
                    .any(|(_, text)| text.contains("unfetched-ledger-secret"))
            );
            for (id, _) in refs.pairs() {
                assert!(output.contains(&id.to_string()), "no orphan references");
            }
            if let MessageContent::Blocks(slots) = &messages[0].content {
                assert_eq!(slots[0].text, "protected context");
                assert!(slots[0].protected);
            }
            if keep_count == 1 {
                // Selective recovery is cheaper, not exempt from the cache
                // rewrite guard. A rejected candidate must not leak refs.
                let mut denied = vec![
                    original.clone(),
                    msg("system", &"cached tail ".repeat(5000)),
                ];
                let mut denied_refs = RefCollector::new(1 << 20);
                let denied_stats = compress_messages(
                    &mut denied,
                    &opts(),
                    &RequestOptions {
                        keep_inline: keep,
                        ..Default::default()
                    },
                    &mut denied_refs,
                );
                assert!(denied_stats.kept_inline_refs.is_empty());
                assert_eq!(denied_refs.len(), 18);
                assert_eq!(
                    denied[0]
                        .content
                        .joined_text()
                        .matches("body lines omitted")
                        .count(),
                    18
                );
            }
            // Protection belongs to this retry, not the reusable collector.
            let mut fresh = vec![original.clone()];
            let later =
                compress_messages(&mut fresh, &opts(), &RequestOptions::default(), &mut refs);
            assert_eq!(later.compressed_messages, 1);
            assert_eq!(
                fresh[0]
                    .content
                    .joined_text()
                    .matches("body lines omitted")
                    .count(),
                18
            );
            // Once every body is fetched, keeping the complete original is
            // still correct, and must not leave orphan references behind.
            let all: Vec<_> = refs.pairs().iter().map(|(id, _)| *id).collect();
            let mut fetched = vec![original.clone()];
            let mut final_refs = RefCollector::new(1 << 20);
            let final_stats = compress_messages(
                &mut fetched,
                &opts(),
                &RequestOptions {
                    keep_inline: &all,
                    ..Default::default()
                },
                &mut final_refs,
            );
            assert_eq!(fetched[0].content, original.content);
            assert!(final_refs.is_empty());
            assert_eq!(
                final_stats.skipped_by_reason.get("retrieved_before"),
                Some(&1)
            );
        }
    }
}

fn msg(role: &str, text: &str) -> Message {
    Message {
        role: role.to_string(),
        content: MessageContent::Text(text.to_string()),
        meta: MessageMeta::default(),
    }
}

/// Eliding a fragment is a bet that nobody will ask for it. A retrieval
/// settles that bet badly: the round answering it re-sends the whole prompt
/// upstream, and the fetched bytes never reach the client's history, so the
/// next turn asks again. Measured on a real run: the same three handles
/// fetched on three consecutive turns, ~274,000 prompt tokens spent to
/// deliver 3,815 tokens of fragment.
#[test]
fn content_already_fetched_back_is_kept_inline_from_then_on() {
    // Lines sharing a template but differing in their values, so the fold
    // cannot be reversed from a `[xN]` count and a handle is retained.
    let payload: String = (0..200)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker seq={i} value={i}\n",
                i % 60
            )
        })
        .collect();
    let original = msg("tool", &payload);

    // Turn one: nothing has been retrieved, so it compresses and mints a
    // handle. Without this the rest of the test would prove nothing.
    let mut first = vec![original.clone()];
    let mut refs = RefCollector::new(1 << 20);
    let before = compress_messages(&mut first, &opts(), &RequestOptions::default(), &mut refs);
    assert_eq!(before.compressed_messages, 1, "the fixture must compress");
    assert!(!refs.pairs().is_empty(), "and must mint a handle");
    let fetched = refs.pairs()[0].0;

    // Turn two, same bytes, after the model fetched that handle back.
    let mut second = vec![original.clone()];
    let mut refs2 = RefCollector::new(1 << 20);
    let keep = [fetched];
    let after = compress_messages(
        &mut second,
        &opts(),
        &RequestOptions {
            keep_inline: &keep,
            ..Default::default()
        },
        &mut refs2,
    );
    assert_eq!(after.compressed_messages, 0, "it must not compress again");
    assert_eq!(
        second[0].content.joined_text(),
        original.content.joined_text(),
        "the message ships exactly as it arrived"
    );
    assert_eq!(
        after.skipped_by_reason.get("retrieved_before"),
        Some(&1),
        "and says why, rather than hiding in declined:*: {:?}",
        after.skipped_by_reason
    );
    assert!(
        refs2.pairs().is_empty(),
        "the rolled-back fragment must not be left in the store for a \
             marker that no longer points at it"
    );
}

/// Where the message sits decides whether keeping it inline is affordable,
/// and the ratio rule above cannot see position at all.
///
/// Measured 2026-10-08 on `claude-opus-5`: a 309-token fragment held inline
/// at 15.9% of the prompt cost 46,379 tokens of cache -- $0.21 in forfeited
/// reads and $0.29 to write it again, 17.6% of a $2.83 run -- to avoid
/// about $0.04 of retrieve rounds. The recurring rule waved it through
/// because 309 tokens comfortably justified what that one message gave up.
/// The proxy's own promotion path already priced the break; this one did
/// not, and the loss came through here.
#[test]
fn a_fetched_fragment_early_in_the_prompt_is_not_kept_inline() {
    let payload: String = (0..200)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker seq={i} value={i}\n",
                i % 60
            )
        })
        .collect();
    let original = msg("tool", &payload);

    let mut first = vec![original.clone()];
    let mut refs = RefCollector::new(1 << 20);
    compress_messages(&mut first, &opts(), &RequestOptions::default(), &mut refs);
    let fetched = refs.pairs()[0].0;

    // The same fetched fragment, with a conversation after it. Everything
    // following has to be read again if this message is rewritten, and
    // there is far more of it than the fragment can repay.
    // Big enough to pass `protected * KEEP_INLINE_BREAK_PAYBACK_FETCHES`.
    // The field case was 309 tokens protected against 46,379 behind it, a
    // ratio of 150; this fixture's fragment is 4,514 tokens, so the tail
    // has to clear 36,112 rather than that. Measured here at ~67,000.
    let tail: String = (0..6_000)
        .map(|i| format!("a later turn carrying its own text, line {i}\n"))
        .collect();
    let mut later = vec![original.clone(), msg("user", &tail)];
    let keep = [fetched];
    let mut refs2 = RefCollector::new(1 << 20);
    let after = compress_messages(
        &mut later,
        &opts(),
        &RequestOptions {
            keep_inline: &keep,
            ..Default::default()
        },
        &mut refs2,
    );

    assert_eq!(
        after.skipped_by_reason.get("retrieved_before"),
        None,
        "a promotion this expensive must not be taken: {:?}",
        after.skipped_by_reason
    );
    assert!(
        later[0].content.joined_text().len() < original.content.joined_text().len(),
        "the message stays compressed, so the prefix in front of the tail \
             does not move"
    );
}

/// And the same fragment, once it has been asked for often enough.
///
/// The unit tests above pin the rule; this one proves the count reaches it.
/// `RequestOptions::fetches` is the only route by which the engine learns
/// how often a handle has been demanded, and a rule fed a default of one
/// demand would refuse everything early in a prompt for ever.
#[test]
fn a_fragment_asked_for_often_enough_is_kept_inline_despite_the_rewrite() {
    let payload: String = (0..200)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker seq={i} value={i}\n",
                i % 60
            )
        })
        .collect();
    let original = msg("tool", &payload);

    let mut first = vec![original.clone()];
    let mut refs = RefCollector::new(1 << 20);
    compress_messages(&mut first, &opts(), &RequestOptions::default(), &mut refs);
    let fetched = refs.pairs()[0].0;

    let tail: String = (0..6_000)
        .map(|i| format!("a later turn carrying its own text, line {i}\n"))
        .collect();
    let mut later = vec![original.clone(), msg("user", &tail)];
    let keep = [fetched];
    // Demanded more times than the rewrite can cost, which is at most
    // the full multiple even at the very front of the prompt.
    let counts = [(fetched, CACHE_DISCOUNT)];
    let mut refs2 = RefCollector::new(1 << 20);
    let after = compress_messages(
        &mut later,
        &opts(),
        &RequestOptions {
            keep_inline: &keep,
            fetches: &counts,
            ..Default::default()
        },
        &mut refs2,
    );

    assert_eq!(
        after.skipped_by_reason.get("retrieved_before"),
        Some(&1),
        "a fragment this often demanded must be promoted: {:?}",
        after.skipped_by_reason
    );
    assert_eq!(
        later[0].content.joined_text(),
        original.content.joined_text(),
        "and ships whole"
    );
}

/// A source file whose function bodies are elided one handle each, the
/// handles in order, and a tail long enough that rewriting the file's
/// message is far from free.
#[cfg(feature = "code-aware")]
fn source_with_handles() -> (Message, Vec<(RefId, String)>, Message) {
    let source: String = (0..18)
        .map(|function| {
            let body: String = (0..26)
                .map(|step| {
                    format!(
                        "    step_{step} = compute(entries, {})\n",
                        function * 26 + step
                    )
                })
                .collect();
            format!("def reconcile_{function:02}(entries):\n{body}\n")
        })
        .collect();
    let original = msg("tool", &source);
    let mut first = vec![original.clone()];
    let mut refs = RefCollector::new(1 << 20);
    compress_messages(&mut first, &opts(), &RequestOptions::default(), &mut refs);
    let handles = refs
        .pairs()
        .iter()
        .map(|(id, f)| (*id, f.clone()))
        .collect();
    let tail: String = (0..6_000)
        .map(|i| format!("a later turn carrying its own text, line {i}\n"))
        .collect();
    (original, handles, msg("user", &tail))
}

#[cfg(feature = "code-aware")]
fn ship(original: &Message, tail: &Message, fetches: &[(RefId, u32)]) -> (String, CompressStats) {
    let keep: Vec<RefId> = fetches.iter().map(|(id, _)| *id).collect();
    let mut messages = vec![original.clone(), tail.clone()];
    let mut refs = RefCollector::new(1 << 20);
    let stats = compress_messages(
        &mut messages,
        &opts(),
        &RequestOptions {
            keep_inline: &keep,
            fetches,
            ..Default::default()
        },
        &mut refs,
    );
    (messages[0].content.joined_text(), stats)
}

/// Three bodies of a file already shipped whole, and a fourth fetched once.
///
/// The fourth used to borrow its siblings' unbounded demand, so one fetch
/// of 309 tokens re-wrote the message with 22,528 cached tokens behind it
/// (`ret-off` run of 2026-11-09, conversation `21c3fb30`). Priced on its
/// own it does not repay that, and refusing it must leave the message
/// exactly as the turn before shipped it — not re-elide the three.
#[cfg(feature = "code-aware")]
#[test]
fn a_fragment_fetched_beside_pinned_ones_is_priced_on_its_own_demand() {
    let (original, handles, tail) = source_with_handles();
    let pinned: Vec<(RefId, u32)> = handles[..3].iter().map(|(id, _)| (*id, u32::MAX)).collect();
    let (before, _) = ship(&original, &tail, &pinned);

    let mut fetched_once = pinned.clone();
    fetched_once.push((handles[3].0, 1));
    let (after, stats) = ship(&original, &tail, &fetched_once);

    assert_eq!(
        after, before,
        "the message must not move in front of the tail"
    );
    for (_, body) in &handles[..3] {
        assert!(after.contains(body.as_str()), "a pinned body was re-elided");
    }
    assert!(
        !after.contains(handles[3].1.as_str()),
        "one fetch must not buy the rewrite"
    );
    assert!(
        after.contains(handles[3].0.to_string().as_str()),
        "the fetched body stays recoverable"
    );
    let mut kept: Vec<RefId> = handles[..3].iter().map(|(id, _)| *id).collect();
    kept.sort();
    assert_eq!(stats.kept_inline_refs, kept);
}

/// And once the newcomer is asked for often enough, it joins them.
#[cfg(feature = "code-aware")]
#[test]
fn a_fragment_fetched_beside_pinned_ones_is_promoted_on_enough_demand() {
    let (original, handles, tail) = source_with_handles();
    let mut fetches: Vec<(RefId, u32)> =
        handles[..3].iter().map(|(id, _)| (*id, u32::MAX)).collect();
    fetches.push((handles[3].0, CACHE_DISCOUNT));
    let (after, stats) = ship(&original, &tail, &fetches);
    for (_, body) in &handles[..4] {
        assert!(after.contains(body.as_str()));
    }
    assert!(
        !after.contains(handles[4].1.as_str()),
        "unfetched bodies stay elided"
    );
    assert_eq!(stats.kept_inline_refs.len(), 4);
}

#[cfg(feature = "code-aware")]
fn reconcile(functions: std::ops::Range<usize>) -> String {
    functions
        .map(|function| {
            let body: String = (0..26)
                .map(|step| {
                    format!(
                        "    step_{step} = compute(entries, {})\n",
                        function * 26 + step
                    )
                })
                .collect();
            format!("def reconcile_{function:02}(entries):\n{body}\n")
        })
        .collect()
}

#[cfg(feature = "code-aware")]
fn shipped(messages: &mut [Message]) -> (Vec<String>, CompressStats) {
    let mut refs = RefCollector::new(1 << 20);
    let stats = compress_messages(messages, &opts(), &RequestOptions::default(), &mut refs);
    (
        messages.iter().map(|m| m.content.joined_text()).collect(),
        stats,
    )
}

/// A body the model reads a second time ships whole the second time.
///
/// The `ret-24h` run of 2026-11-09: an agent printed `split_recipient`
/// three times — the last a narrow line window that came back as nothing
/// but the marker — then spent a retrieve round on it.
#[cfg(feature = "code-aware")]
#[test]
fn a_body_read_again_ships_whole_the_second_time() {
    let mut messages = vec![
        msg("tool", &reconcile(0..18)),
        msg("user", "look at those two again"),
        msg("tool", &reconcile(3..5)),
    ];
    let (out, stats) = shipped(&mut messages);

    assert!(
        !out[0].contains("step_0 = compute(entries, 78)"),
        "the first read stays elided"
    );
    assert_eq!(out[2], reconcile(3..5), "the second read ships whole");
    assert_eq!(stats.skipped_by_reason.get("read_again"), Some(&1));
    assert!(
        stats.kept_inline_refs.is_empty(),
        "a re-read is not a fetch: the proxy must not pin its first copy"
    );
}

/// Only the repeated bodies come back: a body the window shows for the
/// first time is elided as it always was.
#[cfg(feature = "code-aware")]
#[test]
fn a_new_body_beside_a_repeated_one_is_still_elided() {
    let mut messages = vec![
        msg("tool", &reconcile(0..4)),
        msg("user", "and the next one"),
        msg("tool", &reconcile(3..5)),
    ];
    let (out, _) = shipped(&mut messages);

    assert!(
        out[2].contains(&reconcile(3..4)),
        "reconcile_03 was read before"
    );
    assert!(
        !out[2].contains("step_0 = compute(entries, 104)"),
        "reconcile_04 was not, and stays elided"
    );
}

/// The decision belongs to the history ahead of the message, so a later
/// turn makes it the same way and the cached prefix does not move.
#[cfg(feature = "code-aware")]
#[test]
fn a_read_again_decision_survives_the_next_turn() {
    let opening = vec![
        msg("tool", &reconcile(0..18)),
        msg("user", "look at those two again"),
        msg("tool", &reconcile(3..5)),
    ];
    let (first, _) = shipped(&mut opening.clone());
    let mut later = opening;
    later.push(msg(
        "user",
        &"a later turn with its own text\n".repeat(4_000),
    ));
    later.push(msg("tool", &reconcile(10..12)));
    let (second, _) = shipped(&mut later);

    assert_eq!(second[..3], first[..], "the prefix ships identically");
    assert_eq!(
        second[4],
        reconcile(10..12),
        "and a third read is also a re-read"
    );
}

/// The same, for a reading that won an arbitration. Such a reading is set
/// aside while its rival runs and brought back when it wins, and the
/// collector used to bring back only the fragments it had newly stored — so
/// a second read, whose fragment the first already holds, came back with
/// no stash at all and was elided again as if nobody had asked twice.
///
/// No grammar needed: a terminal that redraws a progress line is routed
/// plain and folded, and the shorter reading is the one reinstated. The
/// frames are kept under half the payload, since above that the fold wins
/// without a size contest and there is nothing to reinstate.
#[test]
fn a_reading_brought_back_from_an_arbitration_is_still_a_second_read() {
    let redrawn: String = (0..100)
        .map(|n| format!("progress {n}%\r"))
        .chain(std::iter::once("done\n".to_string()))
        .chain((0..120).map(|n| format!("step {n} ok in {}ms\n", n * 3)))
        .collect();
    let mut messages = vec![
        msg("tool", &redrawn),
        msg("user", "run it again"),
        msg("tool", &redrawn),
    ];
    let mut refs = RefCollector::new(1 << 20);
    let stats = compress_messages(
        &mut messages,
        &opts(),
        &RequestOptions::default(),
        &mut refs,
    );

    assert!(
        messages[0].content.joined_text().contains("ref:k_"),
        "the first read is elided under a handle"
    );
    assert_eq!(
        messages[2].content.joined_text(),
        redrawn,
        "the second read ships whole"
    );
    assert_eq!(stats.skipped_by_reason.get("read_again"), Some(&1));
    assert_eq!(refs.pairs().len(), 1, "and nothing is stored twice");
}

/// A large fragment read twice stays elided: shipping it whole on every
/// later turn costs more than fetching the part that is wanted.
#[test]
fn a_large_fragment_read_again_stays_elided() {
    let payload: String = (0..400)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker seq={i} value={i}\n",
                i % 60
            )
        })
        .collect();
    let mut messages = vec![
        msg("tool", &payload),
        msg("user", "again"),
        msg("tool", &payload),
    ];
    let mut refs = RefCollector::new(1 << 20);
    let stats = compress_messages(
        &mut messages,
        &opts(),
        &RequestOptions::default(),
        &mut refs,
    );

    assert!(
        refs.pairs()
            .iter()
            .all(|(_, f)| estimate_tokens(f, "tool") > READ_AGAIN_MAX_TOKENS)
    );
    assert!(messages[2].content.joined_text().len() < payload.len());
    assert_eq!(stats.skipped_by_reason.get("read_again"), None);
}

fn cached(mut message: Message, blocks: u32, breakpoint: bool) -> Message {
    message.meta.cache_blocks = Some(blocks);
    message.meta.cache_breakpoint = breakpoint;
    message
}

/// Anthropic finds an earlier cache entry only within 20 blocks of a
/// breakpoint, so a deep rewrite re-reads from the previous breakpoint —
/// the messages ahead of it included — not just from itself.
#[test]
fn a_rewrite_beyond_the_cache_lookback_rereads_from_the_previous_breakpoint() {
    let line = |n: usize| "a line of conversation text\n".repeat(n);
    let build = |tail: usize, anthropic: bool| {
        let mut messages = vec![msg("user", &line(400)), msg("tool", &line(10))];
        messages.extend((0..tail).map(|_| msg("user", &line(10))));
        if anthropic {
            let last = messages.len() - 1;
            for (n, each) in messages.iter_mut().enumerate() {
                *each = cached(each.clone(), 1, n == last);
            }
        }
        messages
    };
    let after = |messages: &[Message], from: usize| -> u32 {
        messages[from..]
            .iter()
            .map(|each| count_tokens(&each.content, &each.role))
            .sum()
    };

    // Within the lookback: the entry just ahead is reachable.
    let near = build(10, true);
    assert_eq!(tokens_a_rewrite_rereads(&near, 1), (after(&near, 2), false));
    // Beyond it, with only the system prompt cached ahead: everything.
    let far = build(30, true);
    let (cost, beyond) = tokens_a_rewrite_rereads(&far, 1);
    assert!(beyond);
    assert_eq!(cost, after(&far, 0) - after(&far[1..2], 0));
    // An earlier breakpoint is where the re-read starts instead.
    let mut marked = far.clone();
    marked[0].meta.cache_breakpoint = true;
    assert_eq!(
        tokens_a_rewrite_rereads(&marked, 1),
        (after(&marked, 2), true)
    );
    // Any-prefix providers carry no block counts and keep the old price.
    let other = build(30, false);
    assert_eq!(
        tokens_a_rewrite_rereads(&other, 1),
        (after(&other, 2), false)
    );
}

/// End to end: twice-fetched, a fragment near the tail is promoted, and the
/// same fragment deep behind the only message breakpoint is not — unless the
/// provider can reuse any prefix.
#[test]
fn a_promotion_beyond_the_cache_lookback_needs_the_demand_of_a_full_rewrite() {
    let payload: String = (0..200)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker seq={i} value={i}\n",
                i % 60
            )
        })
        .collect();
    let original = msg("tool", &payload);
    let mut first = vec![original.clone()];
    let mut refs = RefCollector::new(1 << 20);
    compress_messages(&mut first, &opts(), &RequestOptions::default(), &mut refs);
    let fetched = refs.pairs()[0].0;
    let head: String = (0..3_000)
        .map(|i| format!("the opening task statement, line {i}\n"))
        .collect();

    let promoted = |tail: usize, anthropic: bool| {
        // Held as sent, so it weighs in the prompt at its full size.
        let mut opening = msg("user", &head);
        opening.meta.protected = true;
        let mut messages = vec![opening, original.clone()];
        messages.extend((0..tail).map(|n| msg("user", &format!("ok {n}"))));
        if anthropic {
            let last = messages.len() - 1;
            for (n, each) in messages.iter_mut().enumerate() {
                *each = cached(each.clone(), 1, n == last);
            }
        }
        let keep = [fetched];
        let counts = [(fetched, 2)];
        let mut refs = RefCollector::new(1 << 20);
        let stats = compress_messages(
            &mut messages,
            &opts(),
            &RequestOptions {
                keep_inline: &keep,
                fetches: &counts,
                cache_hit_per_mille: 947,
                ..Default::default()
            },
            &mut refs,
        );
        stats.kept_inline_refs.contains(&fetched)
    };

    assert!(promoted(5, true), "near the tail, two demands repay it");
    assert!(
        !promoted(30, true),
        "43 blocks deep it rewrites the head too"
    );
    assert!(
        promoted(30, false),
        "an any-prefix cache rereads only the tail"
    );
}

/// A retrieve round re-sends the system prompt and tool schemas, so they
/// make a rewrite relatively cheaper; billed content behind the message
/// makes it dearer again. Both are invisible to the engine's own count.
#[test]
fn a_promotion_is_priced_in_what_the_provider_bills() {
    let payload: String = (0..200)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker seq={i} value={i}\n",
                i % 60
            )
        })
        .collect();
    let original = msg("tool", &payload);
    let mut first = vec![original.clone()];
    let mut refs = RefCollector::new(1 << 20);
    compress_messages(&mut first, &opts(), &RequestOptions::default(), &mut refs);
    let fetched = refs.pairs()[0].0;
    let tail: String = (0..2_000)
        .map(|i| format!("a later turn, line {i}\n"))
        .collect();

    let promoted = |outside: u32, unseen_behind: u32| {
        let mut later = msg("user", &tail);
        later.meta.unseen_tokens = unseen_behind;
        let mut messages = vec![original.clone(), later];
        let keep = [fetched];
        let counts = [(fetched, 2)];
        let mut refs = RefCollector::new(1 << 20);
        compress_messages(
            &mut messages,
            &opts(),
            &RequestOptions {
                keep_inline: &keep,
                fetches: &counts,
                cache_hit_per_mille: 947,
                outside_tokens: outside,
                ..Default::default()
            },
            &mut refs,
        )
        .kept_inline_refs
        .contains(&fetched)
    };
    assert!(
        !promoted(0, 0),
        "messages alone: nearly the whole prompt is behind it"
    );
    assert!(
        promoted(10_000_000, 0),
        "a prompt mostly outside the messages repays it"
    );
    assert!(
        !promoted(10_000_000, 1_000_000_000),
        "and tool calls behind it that the engine cannot read make it dear again"
    );
}

/// The hit-rate reading caps the bar at nine demands whatever the rates.
/// Real prices do not: a twentieth-of-fresh read and a 2x write put a
/// rewrite of most of the prompt well above it.
#[test]
fn real_cache_prices_can_ask_for_more_than_the_hit_rate_reading_allows() {
    let reading = CachePricing::from_hit_rate(1000);
    let opus_one_hour = CachePricing {
        rewrite_ppm: 1_950_000,
        round_ppm: 137_500,
    };
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, reading), 9);
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, opus_one_hour), 14);
    assert!(keeping_it_inline_is_worth_it(
        10, 10, 1_000, 1_000, 9, reading
    ));
    assert!(!keeping_it_inline_is_worth_it(
        10,
        10,
        1_000,
        1_000,
        9,
        opus_one_hour
    ));
    // and the reading is exactly the old formula
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, 913), 5);
}

/// The guard's whole job is the ratio, so it is tested as a ratio.
///
/// `break_cost` is 0 throughout: these cases pin the recurring bound, and a
/// break would be a second reason to refuse that would hide which one fired.
/// The break bound has its own test below.
#[test]
fn keeping_a_fragment_inline_is_refused_when_it_costs_far_more_than_it_saves() {
    // The measured healthy case: ~1,980 tokens forfeited to protect ~233,
    // a ratio of 8.5. It is the tightest of the four field observations
    // against a bound of 10, so it is the one that pins the floor: lower
    // the constant and this is what breaks first.
    assert!(keeping_it_inline_is_worth_it(1_980, 233, 0, 0, 0, 1000));
    // The three later runs that kept one, two and three messages inline,
    // at ratios of 3.0, 2.4 and 3.4. All comfortably inside.
    for (forfeited, protected) in [(1_720, 576), (3_958, 1_668), (5_675, 1_668)] {
        assert!(
            keeping_it_inline_is_worth_it(forfeited, protected, 0, 0, 0, 1000),
            "{forfeited}/{protected} was measured working and must not be refused"
        );
    }
    // The bound is the cache discount, solved from seven live runs at
    // $5.00 fresh against $0.50 cached per MTok. A decision past it pays
    // more to hold the fragment than to fetch it again.
    assert_eq!(
        KEEP_INLINE_MAX_FORFEIT, 10,
        "the threshold is the provider's cache discount, not a free choice; \
             changing it means the discount was re-measured"
    );
    // The pathological one: a 50,000-token log held inline for 233 tokens
    // adds more to every prompt than the retrieve round it avoids.
    assert!(!keeping_it_inline_is_worth_it(50_000, 233, 0, 0, 0, 1000));
    // Exactly at the budget is still worth it; one token past is not.
    assert!(keeping_it_inline_is_worth_it(
        233 * KEEP_INLINE_MAX_FORFEIT,
        233,
        0,
        0,
        0,
        1000
    ));
    assert!(!keeping_it_inline_is_worth_it(
        233 * KEEP_INLINE_MAX_FORFEIT + 1,
        233,
        0,
        0,
        0,
        1000
    ));
    // A message that gives up nothing is always worth keeping inline.
    assert!(keeping_it_inline_is_worth_it(0, 1, 0, 0, 0, 1000));
    // Nothing fetched, nothing to protect: the guard never applies.
    assert!(!keeping_it_inline_is_worth_it(0, 0, 0, 0, 0, 1000));
    // A protected fragment large enough to overflow the multiply must not
    // wrap into a refusal.
    assert!(keeping_it_inline_is_worth_it(
        u32::MAX,
        u32::MAX,
        0,
        0,
        0,
        1000
    ));
}

/// The one-off bound, held apart from the recurring one.
///
/// What repays a prefix rewrite is how often the fragment would otherwise
/// be fetched again, so this is tested in fetches — the quantity the old
/// rule named and did not use. Both field cases are here, and they pull in
/// opposite directions: the rule has to get both right or it is just a
/// differently-wrong constant.
#[test]
fn a_promotion_is_priced_against_how_often_the_fragment_is_asked_for() {
    // Anthropic, 2026-10-08. A fragment 84% of the way back through the
    // prompt, asked for twice. Promoting cost 46,379 tokens of cache --
    // $0.50 -- to save about $0.04 of rounds. Must refuse.
    assert!(!keeping_it_inline_is_worth_it(
        600, 309, 8_400, 10_000, 2, 1000
    ));
    // OpenAI, 2026-10-08. The same shape of fragment, asked for four times
    // and refused seventeen times over; nine avoidable rounds at $0.35
    // against $0.25 to promote. At 40% back, four demands clear it.
    assert!(keeping_it_inline_is_worth_it(
        600, 309, 4_000, 10_000, 4, 1000
    ));
    // Position is the whole difference. The same four demands do not buy a
    // rewrite of nearly the entire prompt.
    assert!(!keeping_it_inline_is_worth_it(
        600, 309, 9_500, 10_000, 4, 1000
    ));

    // The tail has nothing behind it and stays free, whatever the demand.
    // Without this nothing would ever be promotable.
    assert!(keeping_it_inline_is_worth_it(600, 309, 0, 10_000, 0, 1000));

    // The front of the prompt is the full multiple: nine demands.
    assert!(!keeping_it_inline_is_worth_it(
        600, 309, 10_000, 10_000, 8, 1000
    ));
    assert!(keeping_it_inline_is_worth_it(
        600, 309, 10_000, 10_000, 9, 1000
    ));
    assert_eq!(
        CACHE_DISCOUNT, 10,
        "the discount is the measured $5.00 against $0.50, not a free \
             choice; changing it means the rates were re-measured"
    );

    // The recurring bound still applies on top: a decision can be worth it
    // on demand and still give up far too much on every later turn.
    assert!(!keeping_it_inline_is_worth_it(
        50_000, 309, 0, 10_000, 1_000, 1000
    ));

    // A break larger than the prompt it is part of cannot ask for more than
    // the full multiple -- the engine's two sums are taken at different
    // moments and the ratio must not run away.
    assert!(keeping_it_inline_is_worth_it(
        0,
        309,
        u32::MAX,
        10_000,
        9,
        1000
    ));
}

/// The bar follows the measured cache hit rate, because that is what sets
/// the price of the round a promotion avoids.
///
/// Held to the arithmetic rather than to behaviour: a constant here is a
/// constant that is right for one run, which this rule has now been twice.
#[test]
fn the_bar_is_computed_from_the_hit_rate_not_assumed() {
    // At the front of the prompt the ratio is 1, so this reads the multiple
    // straight off. The three rates these runs actually saw.
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, 913), 5);
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, 961), 6);
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, 975), 7);
    // A prompt entirely served from cache is the old fixed value, and the
    // default: a round is then at its cheapest, so the bar is at its
    // highest. That is the reading an unmeasured caller gets.
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, 1_000), 9);
    assert_eq!(RequestOptions::default().cache_hit_per_mille, 1_000);

    // Position scales it: the tail is free however the cache behaves.
    assert_eq!(fetches_to_repay_a_break(0, 1_000, 961), 0);
    assert_eq!(fetches_to_repay_a_break(500, 1_000, 1_000), 4);

    // The run that showed the assumption was wrong: 96.1% cached, a break
    // 83.1% of the way back. The rule asked 7 where the economics said 5.5,
    // and now asks 5.
    assert_eq!(fetches_to_repay_a_break(831, 1_000, 961), 5);

    // Degenerate inputs must not divide by zero or run away.
    assert_eq!(fetches_to_repay_a_break(1_000, 0, 961), 0);
    assert_eq!(fetches_to_repay_a_break(u32::MAX, 1_000, 1_000), 9);
    assert_eq!(fetches_to_repay_a_break(1_000, 1_000, u32::MAX), 9);
}

/// The control. An unrelated handle must change nothing, or the test above
/// would pass for a message that simply stopped compressing.
#[test]
fn a_handle_from_another_conversation_does_not_keep_anything_inline() {
    // Lines sharing a template but differing in their values, so the fold
    // cannot be reversed from a `[xN]` count and a handle is retained.
    let payload: String = (0..200)
        .map(|i| {
            format!(
                "2026-01-02T03:04:{:02}Z INFO worker seq={i} value={i}\n",
                i % 60
            )
        })
        .collect();
    let mut messages = vec![msg("tool", &payload)];
    let mut refs = RefCollector::new(1 << 20);
    let elsewhere = [crate::refs::ref_for("a fragment this run never saw")];
    let stats = compress_messages(
        &mut messages,
        &opts(),
        &RequestOptions {
            keep_inline: &elsewhere,
            ..Default::default()
        },
        &mut refs,
    );
    assert_eq!(stats.compressed_messages, 1);
    assert!(!stats.skipped_by_reason.contains_key("retrieved_before"));
}

/// The property the whole breakdown rests on: every skip is accounted for
/// exactly once, so the map can be read as a partition of `skipped_messages`
/// rather than a sample of it.
#[test]
fn every_skipped_message_is_accounted_for_exactly_once() {
    let mut refs = RefCollector::disabled();
    let messages = vec![
        msg("assistant", "a protected role, whatever it says"),
        msg("user", "short"),
        msg("tool", &"unique line\n".repeat(3)),
        Message {
            role: "tool".to_string(),
            content: MessageContent::Opaque,
            meta: MessageMeta::default(),
        },
    ];
    let mut messages = messages;
    let stats = compress_messages(
        &mut messages,
        &opts(),
        &RequestOptions::default(),
        &mut refs,
    );

    let counted: u32 = stats.skipped_by_reason.values().sum();
    assert_eq!(
        counted, stats.skipped_messages,
        "every skip must carry exactly one reason: {:?}",
        stats.skipped_by_reason
    );
    assert!(stats.skipped_by_reason.contains_key("opaque"));
}

/// The key that answers the question this was built for. A payload the
/// compressors looked at and declined names the type they declined it as,
/// which `by_type` cannot report because it only counts successes.
#[test]
fn a_declined_payload_names_the_type_it_was_declined_as() {
    let mut refs = RefCollector::disabled();
    // Distinct lines, nothing to fold, comfortably over the size gate.
    let text: String = (0..80)
        .map(|i| format!("unrepeatable sentence number {i} about nothing in particular\n"))
        .collect();
    let mut messages = vec![msg("tool", &text)];
    let stats = compress_messages(
        &mut messages,
        &opts(),
        &RequestOptions::default(),
        &mut refs,
    );

    if stats.skipped_messages > 0 {
        let declined: Vec<&String> = stats
            .skipped_by_reason
            .keys()
            .filter(|k| k.starts_with("declined:"))
            .collect();
        assert!(
            !declined.is_empty(),
            "a declined payload over the size gate must name its type, got {:?}",
            stats.skipped_by_reason
        );
    }
}

#[test]
fn a_payload_under_the_size_gate_says_so_rather_than_naming_a_type() {
    // Nothing ran on it, so naming a type would describe a classification
    // the engine never performed.
    let mut refs = RefCollector::disabled();
    let mut messages = vec![msg("tool", "tiny")];
    let stats = compress_messages(
        &mut messages,
        &opts(),
        &RequestOptions::default(),
        &mut refs,
    );
    assert_eq!(stats.skipped_by_reason.get("below_min_chars"), Some(&1));
}

#[test]
fn a_payload_the_saving_gate_ships_whole_says_so_rather_than_declining() {
    // The compressors succeeded on it; the gate threw the result away.
    let listing: String = (0..60)
        .map(|i| format!("src/module_{i:03}/mod.rs\n"))
        .collect();
    let run = |min_elision_saving_chars| {
        let mut refs = RefCollector::new(1 << 20);
        let mut messages = vec![msg("tool", &listing)];
        let opts = EngineOptions {
            min_elision_saving_chars,
            ..opts()
        };
        compress_messages(&mut messages, &opts, &RequestOptions::default(), &mut refs)
    };
    assert_eq!(run(0).compressed_messages, 1, "the fixture must compress");

    let gated = run(4000);
    assert_eq!(gated.compressed_messages, 0);
    assert_eq!(
        gated.skipped_by_reason.keys().collect::<Vec<_>>(),
        ["below_min_saving"]
    );
}

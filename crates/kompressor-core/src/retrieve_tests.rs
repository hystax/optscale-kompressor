use super::{RangeParse, RetrieveRange};
use serde_json::json;

use super::slice;

const LOG: &str = "alpha one\nbravo two\ncharlie three\ndelta four";

/// The case that cost a real answer: a `grep` range that matched nothing
/// came back `found: true` with empty content and no hint, so the model
/// learned only that it had wasted a round. Two of four rounds went that
/// way before the budget ran out.
/// The HTTP surface used to call this `range_hint` while the proxy and the
/// MCP tool called the same thing `hint`, so a client that handled one had
/// no reason to look for the other. One name, checked on the wire.
#[test]
fn the_hint_is_called_hint_on_the_wire() {
    let missed = slice(
        LOG,
        Some(&RetrieveRange::Grep {
            pattern: "absent".into(),
            context: 0,
        }),
        10_000,
    );
    let json = serde_json::to_value(&missed).unwrap();
    assert!(json.get("hint").is_some(), "serialized as {json}");
    assert!(json.get("range_hint").is_none(), "one name, not two");

    // and it is absent entirely when there is nothing to say
    let fine = slice(LOG, None, 10_000);
    let json = serde_json::to_value(&fine).unwrap();
    assert!(json.get("hint").is_none(), "serialized as {json}");
}

#[test]
fn a_range_that_matches_nothing_says_how_it_missed() {
    let got = slice(
        LOG,
        Some(&RetrieveRange::Grep {
            pattern: "seq=1978".into(),
            context: 2,
        }),
        10_000,
    );
    assert!(got.found, "the handle resolved; this is a hit");
    assert_eq!(got.content.as_deref(), Some(""));
    let hint = got
        .range_hint
        .expect("an empty range has to explain itself");
    assert!(hint.contains("seq=1978"), "{hint}");
    assert!(
        hint.contains("literally"),
        "a model that sent a regex needs to be told it is not one: {hint}"
    );
    assert!(hint.contains("omit the range"), "{hint}");
}

#[test]
fn each_variant_explains_its_own_miss() {
    let lines = slice(
        LOG,
        Some(&RetrieveRange::Lines { start: 90, end: 99 }),
        10_000,
    );
    let hint = lines.range_hint.expect("a window past the end misses");
    assert!(hint.contains("90-99") && hint.contains("4 lines"), "{hint}");

    let chars = slice(
        LOG,
        Some(&RetrieveRange::Chars {
            start: 9_000,
            end: 9_100,
        }),
        10_000,
    );
    assert!(chars.range_hint.is_some_and(|h| h.contains("characters")));

    let pointer = slice(
        LOG,
        Some(&RetrieveRange::JsonPointer {
            pointer: "/nope".into(),
        }),
        10_000,
    );
    assert!(
        pointer
            .range_hint
            .is_some_and(|h| h.contains("not be JSON"))
    );
}

#[test]
fn a_range_that_selects_something_carries_no_hint() {
    let got = slice(
        LOG,
        Some(&RetrieveRange::Grep {
            pattern: "bravo".into(),
            context: 0,
        }),
        10_000,
    );
    assert_eq!(got.content.as_deref(), Some("bravo two"));
    assert_eq!(got.range_hint, None, "nothing went wrong, so say nothing");
}

#[test]
fn an_unranged_retrieval_never_carries_a_range_hint() {
    let whole = slice(LOG, None, 10_000);
    assert_eq!(whole.range_hint, None);
    assert!(!whole.ranged);
    // and a miss keeps using the miss hint, which is a different thing
    assert_eq!(super::Retrieved::miss().range_hint, None);
}

#[test]
fn a_single_variant_parses_exactly() {
    let (range, how) = RetrieveRange::parse_loose(&json!({"lines": {"start": 1, "end": 80}}));
    assert_eq!(range, Some(RetrieveRange::Lines { start: 1, end: 80 }));
    assert_eq!(how, RangeParse::Exact);
}

/// The literal argument a model sent on 2026-09-18, which used to
/// deserialize to nothing at all.
#[test]
fn the_four_variant_payload_salvages_the_line_window() {
    let (range, how) = RetrieveRange::parse_loose(&json!({
        "lines": {"start": 1, "end": 80},
        "chars": {"start": 0, "end": 0},
        "json_pointer": {"pointer": ""},
        "grep": {"pattern": "", "context": 0}
    }));
    assert_eq!(range, Some(RetrieveRange::Lines { start: 1, end: 80 }));
    assert_eq!(how, RangeParse::Salvaged { offered: 4 });
}

#[test]
fn filler_only_is_unusable_rather_than_a_wrong_window() {
    let (range, how) = RetrieveRange::parse_loose(&json!({
        "chars": {"start": 0, "end": 0},
        "json_pointer": {"pointer": ""},
        "grep": {"pattern": ""}
    }));
    assert_eq!(range, None);
    assert_eq!(how, RangeParse::Unusable);
}

/// A one-line window is a real request, not filler: `lines` counts from 1
/// inclusive, so `{5, 5}` is line five.
#[test]
fn a_single_line_window_survives_the_filler_test() {
    let (range, how) = RetrieveRange::parse_loose(&json!({
        "lines": {"start": 5, "end": 5},
        "grep": {"pattern": ""}
    }));
    assert_eq!(range, Some(RetrieveRange::Lines { start: 5, end: 5 }));
    assert_eq!(how, RangeParse::Salvaged { offered: 2 });
}

/// Two variants that both say something is the only genuinely ambiguous
/// case, and it resolves by the documented priority rather than by whatever
/// order the map happened to iterate in.
#[test]
fn a_genuinely_ambiguous_request_resolves_deterministically() {
    for _ in 0..8 {
        let (range, how) = RetrieveRange::parse_loose(&json!({
            "grep": {"pattern": "needle", "context": 1},
            "chars": {"start": 10, "end": 20}
        }));
        assert_eq!(range, Some(RetrieveRange::Chars { start: 10, end: 20 }));
        assert_eq!(how, RangeParse::Salvaged { offered: 2 });
    }
}

/// The argument recorded on the 2026-11-10 Harbor run (`08f3d50`), logged
/// as unusable and answered with the whole fragment.
#[test]
fn the_recorded_flat_line_window_is_read_as_the_window_it_names() {
    let (range, how) = RetrieveRange::parse_loose(&json!({"lines": 1, "end": 60}));
    assert_eq!(range, Some(RetrieveRange::Lines { start: 1, end: 60 }));
    assert_eq!(how, RangeParse::Normalized);
    assert_eq!(how.as_str(), "normalized");
}

#[test]
fn other_shapes_with_one_reading_are_normalized() {
    for (value, want) in [
        (
            json!({"lines": [3, 9]}),
            RetrieveRange::Lines { start: 3, end: 9 },
        ),
        (
            json!({"lines": "3-9"}),
            RetrieveRange::Lines { start: 3, end: 9 },
        ),
        (
            json!({"chars": 0, "end": 500}),
            RetrieveRange::Chars { start: 0, end: 500 },
        ),
        (
            json!({"chars": [10, 20]}),
            RetrieveRange::Chars { start: 10, end: 20 },
        ),
        (
            json!({"grep": "error"}),
            RetrieveRange::Grep {
                pattern: "error".into(),
                context: 2,
            },
        ),
        (
            json!({"pattern": "error", "context": 0}),
            RetrieveRange::Grep {
                pattern: "error".into(),
                context: 0,
            },
        ),
        (
            json!({"pointer": "/items/0"}),
            RetrieveRange::JsonPointer {
                pointer: "/items/0".into(),
            },
        ),
        (
            json!({"json_pointer": "/items/0"}),
            RetrieveRange::JsonPointer {
                pointer: "/items/0".into(),
            },
        ),
    ] {
        let (range, how) = RetrieveRange::parse_loose(&value);
        assert_eq!(range, Some(want), "{value}");
        assert_eq!(how, RangeParse::Normalized, "{value}");
    }
}

/// Two readings is no reading: these stay unusable, and the caller is
/// told so, rather than handed whichever window a guess picked.
#[test]
fn shapes_with_more_than_one_reading_stay_unusable() {
    for value in [
        json!({"lines": 60}),                   // the first 60, or line 60?
        json!({"start": 1, "end": 60}),         // lines or characters?
        json!({"lines": 1, "end": 60, "x": 1}), // and what is x?
        json!({"lines": 0, "end": 60}),         // lines count from 1
        json!({"lines": 60, "end": 1}),         // backwards
        json!({"chars": 5, "end": 5}),          // empty
        json!({"grep": ""}),
        json!({"pointer": ""}),
    ] {
        let (range, how) = RetrieveRange::parse_loose(&value);
        assert_eq!((range, how), (None, RangeParse::Unusable), "{value}");
    }
}

#[test]
fn a_range_that_is_not_an_object_is_unusable() {
    let (range, how) = RetrieveRange::parse_loose(&json!("lines 1-80"));
    assert_eq!(range, None);
    assert_eq!(how, RangeParse::Unusable);
}

use super::*;

const FRAGMENT: &str = "alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot";

#[test]
fn a_whole_fragment_comes_back_with_its_measurements() {
    let got = slice(FRAGMENT, None, 1000);
    assert_eq!(got.content.as_deref(), Some(FRAGMENT));
    assert!(got.found && !got.ranged && !got.truncated);
    assert_eq!(got.total_lines, 6);
    assert_eq!(got.total_chars, FRAGMENT.chars().count());
}

#[test]
fn a_line_window_is_one_based_and_inclusive() {
    let got = slice(
        FRAGMENT,
        Some(&RetrieveRange::Lines { start: 2, end: 4 }),
        1000,
    );
    assert_eq!(got.content.as_deref(), Some("bravo\ncharlie\ndelta"));
    assert!(got.ranged);
    assert_eq!(
        got.total_lines, 6,
        "totals describe the fragment, not the slice"
    );
}

#[test]
fn a_reversed_or_out_of_range_window_yields_nothing_rather_than_everything() {
    let reversed = slice(
        FRAGMENT,
        Some(&RetrieveRange::Lines { start: 4, end: 2 }),
        1000,
    );
    assert_eq!(reversed.content.as_deref(), Some(""));
    let past_end = slice(
        FRAGMENT,
        Some(&RetrieveRange::Lines { start: 50, end: 60 }),
        1000,
    );
    assert_eq!(past_end.content.as_deref(), Some(""));
}

#[test]
fn a_json_pointer_reaches_one_record_of_many() {
    let fragment = r#"[{"id":1,"name":"a"},{"id":2,"name":"b"},{"id":3,"name":"c"}]"#;
    let got = slice(
        fragment,
        Some(&RetrieveRange::JsonPointer {
            pointer: "/1/name".into(),
        }),
        1000,
    );
    assert_eq!(got.content.as_deref(), Some("\"b\""));
}

#[test]
fn a_pointer_that_does_not_resolve_does_not_widen_the_answer() {
    // handing back the whole fragment would turn a narrowed retrieval into
    // the expensive one the caller was trying to avoid
    let fragment = r#"[{"id":1}]"#;
    let missing = slice(
        fragment,
        Some(&RetrieveRange::JsonPointer {
            pointer: "/9/nope".into(),
        }),
        1000,
    );
    assert_eq!(missing.content.as_deref(), Some(""));
    let not_json = slice(
        "plain text",
        Some(&RetrieveRange::JsonPointer {
            pointer: "/0".into(),
        }),
        1000,
    );
    assert_eq!(not_json.content.as_deref(), Some(""));
}

#[test]
fn a_pattern_brings_its_context_with_it() {
    let got = slice(
        FRAGMENT,
        Some(&RetrieveRange::Grep {
            pattern: "delta".into(),
            context: 1,
        }),
        1000,
    );
    assert_eq!(got.content.as_deref(), Some("charlie\ndelta\necho"));
}

/// A context larger than the fragment means "all of it", not nothing.
///
/// `context` is an unrestricted `usize` off the wire. `index + context`
/// overflowed on a large valid integer: a debug build panicked, and a
/// release build wrapped to a `high` below `low` and returned the lines
/// around the match *without the matching line* — a retrieval that answers
/// with text not containing what was asked for, and no empty-range hint.
#[test]
fn a_context_wider_than_the_fragment_selects_all_of_it() {
    for context in [usize::MAX, usize::MAX / 2, 1_000_000] {
        let got = slice(
            FRAGMENT,
            Some(&RetrieveRange::Grep {
                pattern: "delta".into(),
                context,
            }),
            10_000,
        );
        let content = got.content.unwrap_or_default();
        assert!(
            content.contains("delta"),
            "context {context} dropped the matching line: {content:?}"
        );
        assert_eq!(content, FRAGMENT.trim_end(), "context {context}");
    }
}

#[test]
fn dense_grep_windows_cover_the_fragment_once() {
    let fragment = "match\n".repeat(100_000);
    let range = RetrieveRange::Grep {
        pattern: "match".into(),
        context: 50_000,
    };
    let got = slice(&fragment, Some(&range), fragment.len());
    assert_eq!(got.content.as_deref(), Some(fragment.trim_end()));
}

#[test]
fn overlapping_matches_are_not_duplicated() {
    let got = slice(
        FRAGMENT,
        Some(&RetrieveRange::Grep {
            pattern: "a".into(),
            context: 2,
        }),
        1000,
    );
    let content = got.content.unwrap();
    assert_eq!(content.matches("alpha").count(), 1);
    assert_eq!(content.matches("charlie").count(), 1);
}

#[test]
fn an_oversized_result_is_cut_and_says_so() {
    let big = "x".repeat(5000);
    let got = slice(&big, None, 100);
    assert!(got.truncated);
    assert_eq!(got.content.unwrap().chars().count(), 100);
    assert_eq!(
        got.total_chars, 5000,
        "the caller learns what it is missing"
    );
}

#[test]
fn the_cap_respects_character_boundaries() {
    let text = "é".repeat(100);
    let got = slice(&text, None, 10);
    assert_eq!(got.content.unwrap().chars().count(), 10);
}

#[test]
fn a_miss_tells_the_model_to_regenerate_rather_than_invent() {
    let miss = Retrieved::miss();
    assert!(!miss.found && !miss.expired);
    assert!(miss.miss_hint().contains("Re-run"));

    let expired = Retrieved::expired();
    assert!(expired.expired);
    assert!(expired.miss_hint().contains("expired"));
    assert!(expired.miss_hint().contains("do not reconstruct"));
}

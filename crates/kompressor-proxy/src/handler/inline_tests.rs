use super::*;
use kompressor_engine::refs::ref_for;

fn sized(sizes: &[u32]) -> Vec<(RefId, u32)> {
    sizes
        .iter()
        .enumerate()
        .map(|(n, size)| (ref_for(&format!("fragment {n}")), *size))
        .collect()
}

#[test]
fn a_fragment_that_lands_exactly_on_the_ceiling_is_kept() {
    let set = sized(&[600, 400, 1]);
    let (kept, refused, spent) = inline_set_under_ceiling(&set, 1_000);
    assert_eq!(kept, vec![set[0].0, set[1].0]);
    assert_eq!((refused, spent), (1, 1_000));
}

#[test]
fn costs_that_would_overflow_are_refused_rather_than_wrapped() {
    let set = sized(&[u32::MAX - 1, 10]);
    let (kept, refused, spent) = inline_set_under_ceiling(&set, u32::MAX - 1);
    assert_eq!(kept, vec![set[0].0]);
    assert_eq!((refused, spent), (1, u32::MAX - 1));
}

#[test]
fn an_empty_set_costs_nothing() {
    assert_eq!(inline_set_under_ceiling(&[], 0), (Vec::new(), 0, 0));
}

#[test]
fn a_word_counts_from_four_letters_and_once_however_often_it_is_said() {
    // Three letters are too few, four are enough.
    assert!(!query_is_about("the log dir", "the log dir"));
    assert!(query_is_about("disk full", "the disk is full"));
    // The same word twice is one word in common.
    assert!(!query_is_about("disk disk disk", "disk disk"));
    // Letters are counted, not bytes.
    assert!(!query_is_about(
        "\u{e9}t\u{e9} \u{e0}ge",
        "\u{e9}t\u{e9} \u{e0}ge"
    ));
}

#[test]
fn repeated_markers_are_read_once_even_on_misses() {
    let ids: Vec<_> = sized(&[0; 8]).into_iter().map(|(id, _)| id).collect();
    let messages: Vec<_> = ids
        .iter()
        .flat_map(|id| vec![Message::text("tool", format!("[ref:{id}]")); 5])
        .collect();
    let mut reads = Vec::new();
    let query = "disk full";
    let hits = matching_fragments(&messages, query, &ids[..1], |id| {
        reads.push(*id);
        if id == &ids[1] {
            None
        } else if id == &ids[2] {
            Some("unrelated".into())
        } else {
            Some("full disk".into())
        }
    });
    assert_eq!(reads, ids[1..7]);
    assert_eq!(hits.len(), 4);
    assert_eq!(hits[0], (ids[3], estimate_tokens("full disk", "")));
    assert!(
        matching_fragments(&messages, "disk disk", &[], |_| panic!(
            "a one-word query cannot match"
        ))
        .is_empty()
    );
}

#[test]
fn pricing_reuses_the_suffix_after_the_first_carrier() {
    let a = ref_for("first");
    let b = ref_for("second");
    let c = ref_for("absent");
    let first = format!("{a}, [ref:{b}]");
    let last = format!("again {b}");
    let messages = [
        Message::text("tool", "prefix"),
        Message::text("tool", &first),
        Message::text("tool", &last),
    ];
    let costs = inline_costs(&messages, &[a, b, c]);
    assert_eq!(
        costs[&a],
        (estimate_tokens(&first, ""), estimate_tokens(&last, ""))
    );
    assert_eq!(costs[&a], costs[&b]);
    assert!(!costs.contains_key(&c));
}

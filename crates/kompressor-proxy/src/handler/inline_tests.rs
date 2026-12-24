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

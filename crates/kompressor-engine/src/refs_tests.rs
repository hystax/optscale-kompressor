#[test]
fn a_fragment_remembers_the_kind_it_was_stashed_under() {
    let mut refs = RefCollector::new(1024);
    let text = refs.stash("plain").unwrap();
    refs.set_kind(Kind::Json);
    let json = refs.stash("{\"a\":1}").unwrap();
    assert_eq!(refs.kind_of(&text), Kind::Text);
    assert_eq!(refs.kind_of(&json), Kind::Json);

    let mut scratch = refs.scratch();
    scratch.set_kind(Kind::SourceCode);
    let code = scratch.stash("fn main() {}").unwrap();
    refs.set_kind(Kind::Log);
    refs.adopt(scratch);
    assert_eq!(refs.kind_of(&code), Kind::SourceCode);
}

use super::*;

#[test]
fn a_handle_is_twelve_url_safe_characters() {
    let id = ref_for("hello world");
    assert_eq!(id.body().len(), HANDLE_WIDTH);
    assert!(id.body().bytes().all(is_handle_byte));
    assert!(id.to_string().starts_with("k_"));
}

#[test]
fn handles_are_content_addressed() {
    assert_eq!(ref_for("same payload"), ref_for("same payload"));
    assert_ne!(ref_for("alpha"), ref_for("beta"));
}

#[test]
fn a_handle_round_trips_through_its_text_form() {
    let id = ref_for("fragment");
    assert_eq!(RefId::parse(&id.to_string()), Some(id));
    assert_eq!(RefId::parse(id.body()), Some(id));
    assert_eq!(RefId::parse("k_short"), None);
    assert_eq!(RefId::parse("k_thirteenchars!"), None);
}

#[test]
fn the_scanner_finds_handles_in_every_marker_shape() {
    let id = ref_for("x");
    let text =
        format!("[... 4 items omitted [ref:{id}]] and […[+9 chars ref:{id}]] and [×3 ref:{id}]");
    assert_eq!(refs_in(&text), vec![id]);
}

#[test]
fn the_scanner_leaves_ordinary_prose_alone() {
    assert!(refs_in("see refs/heads/main").is_empty());
    assert!(refs_in("git ref:abcdef123456789").is_empty(), "too long");
    assert!(
        refs_in("xref:k_abcdefghijkl").is_empty(),
        "no word boundary"
    );
    assert!(refs_in("no handles here").is_empty());
}

#[test]
fn a_handle_whose_body_begins_with_the_prefix_round_trips() {
    // The body is 12 characters from `[A-Za-z0-9_-]`, so one in a few
    // hundred starts with `k_` and the rendered handle reads `k_k_…`.
    // Observed live: `k_k_b306r9LLlg`, one of 67 handles in a single run.
    // It looks like a model doubling the prefix and is not -- a reading
    // this test exists to stop anyone repeating, including by "fixing" the
    // parser to strip a second prefix, which would break exactly these
    // handles and only these.
    let rendered = "k_k_b306r9LLlg";
    let id = RefId::parse(rendered).expect("a legal handle");
    assert_eq!(
        id.to_string(),
        rendered,
        "parsing then rendering must give back the same handle"
    );
    assert_eq!(
        refs_in("[... 9 lines omitted [ref:k_k_b306r9LLlg]]"),
        vec![id],
        "and the scanner must find it in a marker"
    );
}

#[test]
fn a_disabled_collector_mints_nothing() {
    let mut refs = RefCollector::disabled();
    assert_eq!(refs.stash("anything"), None);
    assert!(refs.is_empty());
}

/// `parse` takes "`k_XXXXXXXXXXXX` or the bare 12-character body". A body
/// that itself begins with `k_` is still a body: stripping the prefix
/// first cut it to ten characters and refused a legal handle.
#[test]
fn a_bare_body_that_begins_with_the_prefix_parses_as_a_body() {
    let id = RefId::parse("k_k_b306r9LLlg").expect("rendered");
    assert_eq!(id.body(), "k_b306r9LLlg");
    assert_eq!(RefId::parse(id.body()), Some(id), "the bare body");
    // Every handle round-trips through both spellings.
    for fragment in ["a", "b", "some fragment", "k_"] {
        let id = ref_for(fragment);
        assert_eq!(RefId::parse(&id.to_string()), Some(id));
        assert_eq!(RefId::parse(id.body()), Some(id));
    }
    // Still refused: wrong widths, and a prefix with nothing legal behind it.
    assert_eq!(RefId::parse("k_short"), None);
    assert_eq!(RefId::parse("k_k_k_b306r9LLlg"), None);
    assert_eq!(RefId::parse("x_k_b306r9LLlg"), None);
    assert_eq!(RefId::parse("k_b306r9LL!g"), None);
    assert_eq!(RefId::parse(""), None);
}

/// A candidate that is set aside and then wins after all ships its text,
/// so the refusals it collected must come back with its fragments. With
/// only `rollback` + `restash_all`, the count stayed at zero and an
/// elision with no handle passed the oversized veto.
#[test]
fn a_reinstated_candidate_brings_its_refusals_back() {
    let mut refs = RefCollector::new(16);
    refs.stash("before");
    let mark = refs.mark();
    let kept = refs.stash("fits").expect("under the cap");
    assert_eq!(
        refs.stash("this one is well over the sixteen byte cap"),
        None
    );
    assert_eq!(refs.oversized_attempts(), 1);

    let shelved = refs.shelve(mark);
    assert_eq!(
        refs.oversized_attempts(),
        0,
        "a shelved candidate vetoes nothing"
    );
    assert_eq!(refs.pairs().len(), 1, "and holds nothing");

    // The rival runs, is refused something of its own, and loses.
    assert_eq!(refs.stash("the rival is also far beyond the cap"), None);
    refs.stash("rival");

    refs.reinstate(mark, &shelved);
    assert_eq!(
        refs.oversized_attempts(),
        1,
        "its own refusal, not the rival's"
    );
    let held: Vec<RefId> = refs.pairs().iter().map(|(id, _)| *id).collect();
    assert_eq!(held, vec![ref_for("before"), kept]);
    assert_eq!(refs.stashed_since(mark), vec![kept]);
}

/// Shelving a candidate that was refused nothing changes nothing.
#[test]
fn shelving_and_reinstating_a_clean_candidate_is_exact() {
    let mut refs = RefCollector::new(1024);
    let mark = refs.mark();
    let a = refs.stash("alpha").unwrap();
    let b = refs.stash("beta").unwrap();
    let shelved = refs.shelve(mark);
    assert!(refs.is_empty());
    refs.reinstate(mark, &shelved);
    assert_eq!(refs.stashed_since(mark), vec![a, b]);
    assert_eq!(refs.oversized_attempts(), 0);
}

#[test]
fn reinstating_preserves_handles_already_held_by_earlier_messages() {
    let mut refs = RefCollector::new(1024);
    let earlier = refs.stash("earlier message's fragment").unwrap();
    let mark = refs.mark();
    let new = refs.stash("new fragment").unwrap();
    refs.stash("earlier message's fragment");
    let shelved = refs.shelve(mark);
    refs.stash("losing candidate");
    refs.reinstate(mark, &shelved);
    assert_eq!(refs.stashed_since(mark), vec![new, earlier]);
    assert_eq!(refs.pairs().len(), 2);
}

/// A mark can outlive what it points at: an arbitration is handed the
/// caller's mark, and a rollback in between leaves it past the end.
#[test]
fn shelving_from_a_mark_past_the_end_sets_nothing_aside() {
    let mut refs = RefCollector::new(1024);
    let start = refs.mark();
    refs.stash("gone before the shelve");
    let later = refs.mark();
    refs.rollback(start);
    let shelved = refs.shelve(later);
    refs.reinstate(start, &shelved);
    assert!(refs.is_empty());
    assert!(refs.stashed_since(start).is_empty());
}

#[test]
fn an_oversized_fragment_is_refused_rather_than_dangled() {
    let mut refs = RefCollector::new(8);
    assert_eq!(refs.stash("a fragment well over the cap"), None);
    assert!(refs.is_empty());
    assert!(refs.stash("small").is_some());
}

#[test]
fn the_cap_counts_utf8_bytes() {
    // four code points, eight bytes
    let mut refs = RefCollector::new(7);
    assert_eq!(refs.stash("ééé"), Some(ref_for("ééé")), "6 bytes fits");
    let mut refs = RefCollector::new(5);
    assert_eq!(refs.stash("ééé"), None, "6 bytes does not");
}

#[test]
fn a_repeated_fragment_is_stashed_once() {
    let mut refs = RefCollector::new(1024);
    let a = refs.stash("dup").unwrap();
    let b = refs.stash("dup").unwrap();
    assert_eq!(a, b);
    assert_eq!(refs.len(), 1);
}

#[test]
fn rollback_discards_only_what_came_after_the_mark() {
    let mut refs = RefCollector::new(1024);
    refs.stash("kept");
    let mark = refs.mark();
    refs.stash("rejected");
    refs.rollback(mark);
    assert_eq!(refs.len(), 1);
    // and the rolled-back fragment can be stashed again later
    refs.stash("rejected");
    assert_eq!(refs.len(), 2);
}

#[test]
fn adopting_a_scratch_reproduces_its_handles() {
    let mut real = RefCollector::new(1024);
    let mut scratch = real.scratch();
    let id = scratch.stash("candidate").unwrap();
    real.adopt(scratch);
    assert_eq!(real.pairs()[0].0, id);
}

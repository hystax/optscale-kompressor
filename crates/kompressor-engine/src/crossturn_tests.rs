use super::*;
use crate::types::Mode;

fn opts() -> EngineOptions {
    EngineOptions {
        mode: Mode::Recoverable,
        ..Default::default()
    }
}

fn file(n: usize) -> String {
    (0..n)
        .map(|i| format!("    total_{i} = accumulate(rows, {i}, offset={})", i * 7))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_span_an_earlier_message_showed_is_folded() {
    let body = file(12);
    let mut seen = SeenText::default();
    seen.push(&body);
    let out = seen.fold(&body, &opts()).expect("a repeat is folded");
    assert!(out.contains("shown in full earlier"), "{out}");
    assert!(chars_len(&out) < chars_len(&body));
}

/// A source read the code compressor elided: every body is a marker line
/// with its own handle, between the line numbers the read tool prints.
fn elided_read(include: &str) -> String {
    let mut out = format!("Read file ledger, lines 1-404\n1: #include <{include}>\n2: \n");
    out.push_str("3: static long accumulate(const long *rows, int k, long off) {\n");
    out.push_str("4:     long s = off;\n5:     for (int i = 0; i <= k; i++) s += rows[i];\n");
    out.push_str("6:     return s;\n7: }\n8: \n");
    for i in 0..12 {
        out.push_str(&format!(
            " long reconcile{i:02}(const long *rows, int count) {{/* [... 32 body lines \
                 omitted from reconcile{i:02}; retrieve: ref:k_body{i:02}aaaaaa] */}}\n{}: \n",
            41 + 33 * i
        ));
    }
    out
}

#[test]
fn a_fold_never_hides_a_handle() {
    // The opencode bughunt shape: two files whose elided reads differ only
    // in the include. Before this rule the second read shipped as two
    // lines and one pointer, and its twelve handles went under the fold.
    let mut seen = SeenText::default();
    seen.push(&elided_read("stddef.h"));
    let second = elided_read("cstddef");
    let out = seen
        .fold(&second, &opts())
        .unwrap_or_else(|| second.clone());
    assert_eq!(
        refs_in(&out),
        refs_in(&second),
        "every handle the read carries is still on screen:\n{out}"
    );
    // The shared prefix with no handle in it is still folded: the rule
    // stops a run at a handle, it does not switch the fold off.
    assert!(out.contains("shown in full earlier"), "{out}");
}

#[test]
fn a_reread_keeps_its_handles() {
    // The same read again, which is what the model does when it cannot
    // find a body: each re-read used to come back as one pointer.
    let read = elided_read("cstddef");
    let mut seen = SeenText::default();
    seen.push(&read);
    let out = seen.fold(&read, &opts()).unwrap_or_else(|| read.clone());
    assert_eq!(refs_in(&out).len(), 12, "{out}");
}

/// The background-task notification Claude Code injects, as it reached the
/// proxy in the 2026-11-19 terminal-bench run (`crack-7z-hash`).
fn notification(task: &str, summary: &str, event: &str) -> String {
    format!(
        "<system-reminder>\n\
             [SYSTEM NOTIFICATION - NOT USER INPUT]\n\
             This is an automated background-task event, NOT a message from the user.\n\
             Do NOT interpret this as user acknowledgement, confirmation, or response to any pending question.\n\
             No human input has been received since the last genuine user message in this conversation.\n\
             \n\
             <task-notification>\n\
             <task-id>{task}</task-id>\n\
             <summary>Monitor event: \"{summary}\"</summary>\n\
             <event>{event}</event>\n\
             </task-notification>\n\
             </system-reminder>"
    )
}

const EXPIRED: &str = "[Monitor expired after 10m with no events delivered. Re-arm it if you \
                           still need the watch — and widen the filter if silence was unexpected.]";

#[test]
fn a_short_fold_never_hides_a_field_of_a_record() {
    // A second monitor expired the same way as the first. Its `<event>`
    // line and the two closing tags were an earlier message's last three
    // lines, so they shipped as one pointer — and the model, shown a
    // notification with a summary and no event, answered "that monitor
    // event just confirms the crack finished". It said the opposite.
    let mut seen = SeenText::default();
    seen.push(&notification(
        "b12r2d0lo",
        "7z password cracked in john potfile",
        EXPIRED,
    ));
    let second = notification(
        "bdsi6quzw",
        "7z wordlist crack result or completion",
        EXPIRED,
    );
    let out = seen
        .fold(&second, &opts())
        .unwrap_or_else(|| second.clone());
    assert!(
        out.contains(&format!("<event>{EXPIRED}</event>")),
        "the event is what the notification is for:\n{out}"
    );
    // The preamble is not a field, and is still folded.
    assert!(out.contains("shown in full earlier"), "{out}");
    assert!(!out.contains("NOT a message from the user"), "{out}");
}

#[test]
fn a_long_repeat_made_of_fields_is_still_folded() {
    // A re-read of a file that happens to be markup is a re-read: the run
    // is long, the reader knows what it was, and nothing is ambiguous.
    let pom: String = (0..40)
        .map(|i| format!("    <dependency-{i}>org.example:artifact-{i}:1.{i}.0</dependency-{i}>\n"))
        .collect();
    let mut seen = SeenText::default();
    seen.push(&pom);
    let out = seen.fold(&pom, &opts()).expect("a re-read is folded");
    assert!(chars_len(&out) < chars_len(&pom) / 4, "{out}");
}

#[test]
fn what_counts_as_a_field() {
    assert!(is_field("<status>killed</status>"));
    assert!(is_field("  <event>[Monitor expired]</event>  "));
    assert!(is_field("<a:b-c attr=\"1\">x</a:b-c>"));
    for not in [
        "<task-notification>",
        "</task-notification>",
        "<empty></empty>",
        "<a>x</b>",
        "plain prose with <b>markup</b> inside it",
        "< notatag>x</ notatag>",
        "",
    ] {
        assert!(!is_field(not), "{not:?}");
    }
}

#[test]
fn the_first_showing_is_never_rewritten() {
    // Nothing has been seen yet, so the message that introduces the bytes
    // keeps them. Without this the marker would point at a place that does
    // not exist.
    let seen = SeenText::default();
    assert!(seen.fold(&file(12), &opts()).is_none());
}

#[test]
fn appending_a_turn_never_changes_an_earlier_one() {
    // Prefix-monotonicity, the property the provider's cache depends on.
    // Folding message 1 against message 0 must give the same bytes whether
    // or not a message 2 exists.
    let body = file(12);
    let mut two = SeenText::default();
    two.push(&body);
    let first = two.fold(&body, &opts()).unwrap();

    let mut three = SeenText::default();
    three.push(&body);
    let again = three.fold(&body, &opts()).unwrap();
    three.push(&again);
    let _later = three.fold(&body, &opts());
    assert_eq!(first, again, "message 1 is not touched by what follows it");
}

#[test]
fn a_short_or_trivial_repeat_is_left_alone() {
    // Two lines is under the run floor, and `}` repeats in every file ever
    // written — a pointer there costs more than it saves and fragments the
    // payload for nothing.
    let mut seen = SeenText::default();
    seen.push("}\n}\n}\n}\n}\n");
    assert!(seen.fold("}\n}\n}\n}\n}\n", &opts()).is_none());

    let two = "    a_line_long_enough_to_anchor_on = 1\n    another_line_long_enough_too = 2\n";
    let mut seen = SeenText::default();
    seen.push(two);
    assert!(
        seen.fold(two, &opts()).is_none(),
        "two lines is under the floor"
    );
}

#[test]
fn lossless_declines() {
    let body = file(12);
    let mut seen = SeenText::default();
    seen.push(&body);
    let lossless = EngineOptions {
        mode: Mode::Lossless,
        ..Default::default()
    };
    assert!(
        seen.fold(&body, &lossless).is_none(),
        "a pointer is not the bytes"
    );
}

#[test]
fn a_fold_that_would_not_shrink_the_message_is_refused() {
    // Three short lines: the run clears the line floor but the marker is
    // longer than what it replaces.
    let short = "aaaaaaaaaaaaaaaaaaaaaaaaaaaa\nbbbbbbbbbbbbbbbbbbbbbbbbbbbb\ncccccccccccccccccccccccccccc\n";
    let mut seen = SeenText::default();
    seen.push(short);
    let out = seen.fold(short, &opts());
    if let Some(out) = out {
        assert!(chars_len(&out) < chars_len(short), "{out}");
    }
}

#[test]
fn matching_is_stable_across_runs() {
    // The output bytes depend on which lines match, so the hash must not be
    // seeded per process the way `DefaultHasher` is.
    let body = file(12);
    let mut a = SeenText::default();
    a.push(&body);
    let mut b = SeenText::default();
    b.push(&body);
    assert_eq!(a.fold(&body, &opts()), b.fold(&body, &opts()));
}

// -- re-reads whose line numbers moved

fn numbered_read(first: usize, n: usize) -> String {
    (0..n)
        .map(|i| {
            format!(
                "{:>6}\t    total_{i} = accumulate(rows, {i}, offset={})",
                first + i,
                i * 7
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_re_read_shifted_by_an_edit_folds_with_its_offset() {
    let mut seen = SeenText::default();
    seen.push(&numbered_read(10, 20));
    let later = numbered_read(12, 20);
    let out = seen.fold(&later, &opts()).expect("a shifted re-read folds");
    assert!(
        out.contains(
            "[... 20 lines omitted; shown earlier in this conversation, numbered +2 here]"
        ),
        "{out}"
    );
}

#[test]
fn renumbered_matching_can_be_turned_off() {
    let mut seen = SeenText::default();
    seen.push(&numbered_read(10, 20));
    let o = EngineOptions {
        crossturn_renumbered: false,
        ..opts()
    };
    assert!(seen.fold(&numbered_read(12, 20), &o).is_none());
}

#[test]
fn an_exact_repeat_keeps_the_original_marker() {
    let mut seen = SeenText::default();
    seen.push(&numbered_read(10, 20));
    let out = seen.fold(&numbered_read(10, 20), &opts()).expect("folds");
    assert!(
        out.contains("shown in full earlier in this conversation]"),
        "{out}"
    );
    assert!(!out.contains("numbered"));
}

#[test]
fn a_shift_that_changes_inside_the_run_ends_it() {
    let mut seen = SeenText::default();
    seen.push(&numbered_read(10, 20));
    // lines 0..8 shifted by +2, then a line was inserted: the rest by +3
    let first = numbered_read(12, 8);
    let rest: Vec<String> = numbered_read(10, 20)
        .lines()
        .skip(8)
        .map(|l| {
            let (n, body) = numbered(l).unwrap();
            format!("{:>6}\t{body}", n + 3)
        })
        .collect();
    let later = format!(
        "{first}\n{:>6}\tinserted line that matches nothing at all\n{}",
        20,
        rest.join("\n")
    );
    let out = seen.fold(&later, &opts()).expect("folds");
    assert!(
        out.contains("[... 8 lines omitted; shown earlier in this conversation, numbered +2 here]"),
        "{out}"
    );
    assert!(
        out.contains(
            "[... 12 lines omitted; shown earlier in this conversation, numbered +3 here]"
        ),
        "{out}"
    );
    assert!(out.contains("inserted line that matches nothing"));
}

#[test]
fn numbers_that_do_not_count_up_are_not_a_shifted_read() {
    // timestamps: `12:00 …` then `12:00 …` again is not a numbered file
    let mut seen = SeenText::default();
    let stamp = |h: usize| {
        (0..10)
            .map(|i| format!("{h}: worker heartbeat received from node-{i} status=ok"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    seen.push(&stamp(12));
    assert!(
        seen.fold(&stamp(14), &opts()).is_none(),
        "every line has the same number"
    );
}

#[test]
fn a_renumbered_fold_is_prefix_monotonic() {
    let mut a = SeenText::default();
    a.push(&numbered_read(1, 15));
    let mut b = SeenText::default();
    b.push(&numbered_read(1, 15));
    b.push("an unrelated later message");
    let text = numbered_read(4, 15);
    assert_eq!(a.fold(&text, &opts()), b.fold(&text, &opts()));
}

#[test]
fn hourly_timestamps_are_not_renumbered_file_reads() {
    for suffix in [":00:00", ":00"] {
        let log = |start: usize| {
            (0..5)
                .map(|i| {
                    format!(
                        "{:02}{suffix} worker-{i} completed its scheduled maintenance",
                        start + i
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut seen = SeenText::default();
        seen.push(&log(10));
        assert!(
            seen.fold(&log(15), &opts()).is_none(),
            "new event times must survive"
        );
    }
}

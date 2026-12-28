use super::outcome::{CompressStats, Outcome};

fn stats(compressed: u32, skipped: u32, frozen: u32, other_protected: u32) -> CompressStats {
    let mut stats = CompressStats {
        compressed_messages: compressed,
        skipped_messages: skipped,
        frozen_messages: frozen,
        ..Default::default()
    };
    if frozen > 0 {
        stats
            .protected_by_reason
            .insert("frozen".to_string(), frozen);
    }
    if other_protected > 0 {
        stats
            .protected_by_reason
            .insert("role:assistant".to_string(), other_protected);
    }
    stats
}

#[test]
fn a_run_that_removed_something_is_simply_compressed() {
    assert_eq!(stats(3, 20, 20, 0).outcome(), Outcome::Compressed);
}

/// The shape a wrapped Claude Code session produces: every message inside
/// the provider-cached prefix, nothing touchable.
#[test]
fn a_wholly_pinned_prompt_is_prefix_frozen() {
    assert_eq!(stats(0, 6, 6, 0).outcome(), Outcome::PrefixFrozen);
}

#[test]
fn a_wholly_role_protected_prompt_is_not_blamed_on_the_cache() {
    assert_eq!(stats(0, 4, 0, 4).outcome(), Outcome::AllProtected);
}

/// Eligible content that no compressor took is the one worth chasing, and
/// it must not hide behind either protection reason.
#[test]
fn eligible_content_nothing_took_is_named_separately() {
    assert_eq!(stats(0, 9, 2, 3).outcome(), Outcome::NoCompressibleContent);
    assert_eq!(stats(0, 5, 0, 0).outcome(), Outcome::NoCompressibleContent);
}

#[test]
fn every_outcome_has_a_stable_name() {
    for (outcome, name) in [
        (Outcome::Compressed, "compressed"),
        (Outcome::PrefixFrozen, "prefix_frozen"),
        (Outcome::AllProtected, "all_protected"),
        (Outcome::NoCompressibleContent, "no_compressible_content"),
        (Outcome::TimedOut, "timed_out"),
    ] {
        assert_eq!(outcome.as_str(), name);
    }
}

#[test]
fn a_run_that_ran_out_of_time_is_sized_and_claims_nothing() {
    use crate::messages::{Message, MessageContent};
    use crate::types::Mode;

    let opaque = Message {
        content: MessageContent::Opaque,
        ..Message::text("user".to_string(), String::new())
    };
    let messages = [
        Message::text("user".to_string(), "why did it fail?".to_string()),
        Message::text("tool".to_string(), "error: no such file\n".repeat(50)),
        opaque,
    ];
    let stats = CompressStats::timed_out(&messages, Mode::Recoverable);
    assert_eq!(stats.outcome(), Outcome::TimedOut);
    assert_eq!((stats.compressed_messages, stats.skipped_messages), (0, 3));
    assert_eq!(stats.chars_in, 16 + 20 * 50);
    assert!(stats.tokens_in > 0);
    assert_eq!(
        (stats.tokens_out, stats.chars_out),
        (stats.tokens_in, stats.chars_in)
    );
    // Still a partition of the messages skipped, and of their tokens.
    assert_eq!(stats.skipped_by_reason["timed_out"], 2);
    assert_eq!(stats.skipped_by_reason["opaque"], 1);
    assert_eq!(stats.skipped_tokens_by_reason["timed_out"], stats.tokens_in);
}

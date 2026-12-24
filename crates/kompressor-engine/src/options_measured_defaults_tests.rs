use super::*;

/// Two knobs ship off because measurement said so, not because they are
/// unfinished. Pinning the defaults keeps a later reader from "fixing" them
/// on the reasoning alone, which is what makes them tempting.
#[test]
fn the_knobs_that_measured_worse_are_off() {
    let opts = EngineOptions::default();
    assert!(
        !opts.enable_preamble_aware_detection,
        "classifying without the harness frame is more accurate and compressed \
             0.30pp worse on a real corpus"
    );
    assert_eq!(
        opts.token_guard,
        TokenGuard::Chars,
        "the A/B is in (2 of 894 corpus payloads, 0 of 161 captured); turning it \
             on is a baseline re-record, see `TokenGuard::Tokens`"
    );
}

/// And the ones that measured better are on.
#[test]
fn the_knobs_that_measured_better_are_on() {
    let opts = EngineOptions::default();
    assert!(opts.enable_fold_fallback, "worth +0.92pp coverage");
    assert!(
        opts.enable_line_gutter,
        "worth +0.61pp coverage, but only arbitrated"
    );
    assert!(opts.enable_lossy_key_factoring);
    assert!(opts.strict_lossless);
}

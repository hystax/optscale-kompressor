use super::pull::intercepted_too_long;
use std::time::Duration;

const MIB: usize = 1024 * 1024;

#[test]
fn a_hold_inside_both_bounds_keeps_intercepting() {
    let (bytes, time) = intercepted_too_long(MIB, 512, Duration::from_secs(90), Duration::ZERO);
    assert!(!bytes && !time);
}

/// The measured failure: 2.5 MB held against a 256 KiB buffering limit that
/// stopped applying the moment the turn was recognised.
#[test]
fn passing_the_byte_bound_ends_the_interception() {
    let (bytes, _) = intercepted_too_long(MIB, 2_551_425, Duration::from_secs(90), Duration::ZERO);
    assert!(bytes);
}

/// The same failure seen on the clock. The client gave up at 300 s; the
/// bound has to fire well before that to be worth having.
#[test]
fn passing_the_time_bound_ends_the_interception() {
    let (_, time) = intercepted_too_long(MIB, 0, Duration::from_secs(90), Duration::from_secs(300));
    assert!(time);
    let (_, still_waiting) =
        intercepted_too_long(MIB, 0, Duration::from_secs(90), Duration::from_secs(14));
    assert!(
        !still_waiting,
        "a legitimate retrieve round took fourteen seconds and must survive"
    );
}

#[test]
fn a_zero_byte_bound_leaves_the_decision_to_the_clock() {
    let (bytes, time) =
        intercepted_too_long(0, usize::MAX, Duration::from_secs(90), Duration::ZERO);
    assert!(!bytes && !time);
}

#[test]
fn both_bounds_off_means_the_old_unbounded_behaviour() {
    let (bytes, time) =
        intercepted_too_long(0, usize::MAX, Duration::ZERO, Duration::from_secs(86_400));
    assert!(!bytes && !time);
}

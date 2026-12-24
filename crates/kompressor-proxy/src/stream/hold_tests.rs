use super::pull::held_too_long;
use super::*;

#[test]
fn a_zero_bound_never_fires() {
    // The shipped default. Flushing on a timer hands whatever comes next to
    // the client, and when that was a `optscale_kompressor_retrieve` call the client
    // could not answer it — one benchmark run, 52 minutes, task failed.
    assert!(!held_too_long(Duration::ZERO, Duration::from_secs(3600)));
}

#[test]
fn a_set_bound_fires_once_it_is_reached_and_not_before() {
    let bound = Duration::from_secs(45);
    assert!(!held_too_long(bound, Duration::from_secs(44)));
    assert!(held_too_long(bound, bound));
    assert!(held_too_long(bound, Duration::from_secs(46)));
}

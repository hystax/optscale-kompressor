use super::*;

#[test]
fn a_refusal_is_remembered_for_its_upstream_and_no_other() {
    let keepwarm = KeepWarm::default();
    let now = Instant::now();
    assert!(!keepwarm.zero_refused("gateway", now));
    keepwarm.refuse_zero("gateway", now);
    assert!(keepwarm.zero_refused("gateway", now));
    assert!(!keepwarm.zero_refused("anthropic", now));
    assert_eq!(keepwarm.zero_refusals(), 1);
}

#[test]
fn a_remembered_refusal_expires() {
    let keepwarm = KeepWarm::default();
    let now = Instant::now();
    keepwarm.refuse_zero("gateway", now);
    let last = ZERO_REFUSAL_MEMORY - Duration::from_secs(1);
    assert!(keepwarm.zero_refused("gateway", now + last));
    assert!(!keepwarm.zero_refused("gateway", now + ZERO_REFUSAL_MEMORY));
    // Refused again, it is remembered from then.
    keepwarm.refuse_zero("gateway", now + ZERO_REFUSAL_MEMORY);
    assert!(keepwarm.zero_refused("gateway", now + ZERO_REFUSAL_MEMORY + last));
    assert_eq!(keepwarm.zero_refusals(), 2);
}

fn watched(messages: usize, cached_at: Instant) -> Watched {
    Watched {
        kind: WaitKind::Tool,
        interval: Duration::from_secs(270),
        cached_at,
        messages,
    }
}

const ODDS: Odds = Odds {
    read_ppm: 50_000,
    write_ppm: 1_250_000,
};

#[test]
fn a_watched_wait_is_counted_when_its_client_comes_back_and_once() {
    let keepwarm = KeepWarm::default();
    let start = Instant::now();
    // Enough waits that end behind the second ping to outweigh the assumption
    // every ping starts with, each a conversation of its own.
    for conversation in 0..40 {
        keepwarm.watch(conversation, watched(3, start), start);
        // Another conversation that opened the same way is not this one back.
        keepwarm.returned(conversation, Some(2), start + Duration::from_secs(300));
        keepwarm.returned(conversation, Some(5), start + Duration::from_secs(600));
        keepwarm.returned(conversation, Some(7), start + Duration::from_secs(2_000));
    }
    let returns = keepwarm.returns.lock().unwrap();
    let untouched = Returns::default();
    assert!(
        returns.chance(WaitKind::Tool, 2, ODDS) > 0.8,
        "all forty, behind the second"
    );
    for ping in [1, 3, 7] {
        assert!(
            returns.chance(WaitKind::Tool, ping, ODDS)
                <= untouched.chance(WaitKind::Tool, ping, ODDS),
            "nothing was counted behind ping {ping}: not for the shorter request, not twice"
        );
    }
    assert!(
        returns.chance(WaitKind::Tool, 3, ODDS) == untouched.chance(WaitKind::Tool, 3, ODDS),
        "and no wait outlived the second ping"
    );
}

#[test]
fn a_wait_nobody_came_back_to_is_counted_once_it_is_past_counting() {
    let keepwarm = KeepWarm::default();
    let start = Instant::now();
    for conversation in 0..40 {
        keepwarm.watch(conversation, watched(3, start), start);
    }
    assert!(keepwarm.worth_sending(WaitKind::Tool, 1, 11, ODDS));
    // The next wait armed, long after, finds them all unanswered.
    let later = start + Duration::from_secs(270 * (TRACKED as u64 + 2));
    keepwarm.watch(99, watched(3, later), later);
    assert!(!keepwarm.worth_sending(WaitKind::Tool, 1, 11, ODDS));
    assert_eq!(keepwarm.watched.lock().unwrap().len(), 1);
}

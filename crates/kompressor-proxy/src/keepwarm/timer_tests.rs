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

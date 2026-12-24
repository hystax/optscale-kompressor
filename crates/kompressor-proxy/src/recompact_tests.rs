use super::*;
use std::sync::Arc;

/// Reserve and commit in one step, as the request that finds a
/// conversation cold does when nothing is in its way.
fn recompact(state: &Arc<Recompact>, conversation: u64, decided: &[(u64, ReadDecision)]) -> usize {
    let ticket = state.ticket();
    // Whatever held it before has been answered.
    state.settled(conversation, ticket);
    state
        .reserve(conversation, ticket)
        .expect("nothing holds the conversation")
        .commit(decided)
}

#[test]
fn a_ledger_only_grows_and_counts_its_cold_turns() {
    use ReadDecision::{Matured, Stale, Superseded};
    let state = Arc::new(Recompact::default());
    assert!(state.reads(1).is_empty());
    assert_eq!(state.epoch(1), 0);
    assert_eq!(recompact(&state, 1, &[(10, Stale), (20, Matured)]), 2);
    // The next cold turn replays both, finds the matured one has since
    // been read again in full, and decides one more.
    assert_eq!(
        recompact(&state, 1, &[(10, Stale), (20, Superseded), (30, Matured)]),
        3
    );
    // One that decided nothing new forgets nothing, and a weaker answer
    // does not weaken what is held.
    assert_eq!(recompact(&state, 1, &[(20, Matured)]), 3);
    assert_eq!(
        state.reads(1).into_iter().collect::<Vec<_>>(),
        [(10, Stale), (20, Superseded), (30, Matured)]
    );
    assert_eq!(state.epoch(1), 3);
    assert!(
        state.reads(2).is_empty(),
        "another conversation's is its own"
    );
}

#[test]
fn a_recompaction_is_unsettled_until_the_provider_answers_it() {
    let state = Arc::new(Recompact::default());
    assert!(!state.unsettled(1), "nothing has been recompacted");
    let ticket = state.ticket();
    let reserved = state.reserve(1, ticket).unwrap();
    reserved.commit(&[(10, ReadDecision::Stale)]);
    assert!(state.unsettled(1));
    assert!(!state.unsettled(2));
    state.settled(1, ticket);
    assert!(!state.unsettled(1));
    state.settled(9, ticket);
    assert_eq!(
        state.tracked(),
        1,
        "settling an unknown conversation records nothing"
    );
}

/// Two requests of one conversation arrive together and both find it
/// cold. One recompacts; the other is told the conversation is taken.
#[test]
fn of_two_requests_that_find_a_conversation_cold_one_recompacts() {
    let state = Arc::new(Recompact::default());
    let (first, second) = (state.ticket(), state.ticket());
    let reserved = state.reserve(1, first).expect("the first to ask has it");
    assert!(
        state.unsettled(1),
        "held from the decision, not from the send"
    );
    assert!(state.reserve(1, second).is_none());
    assert!(
        state.reserve(2, second).is_some(),
        "another conversation is free"
    );
    reserved.commit(&[(10, ReadDecision::Stale)]);
    assert!(
        state.reserve(1, state.ticket()).is_none(),
        "and still held once sent"
    );
    assert_eq!(state.epoch(1), 1);
}

/// A reservation that never commits — the engine declined, the rewrite
/// could not be encoded, the client hung up mid-compression — is let go.
#[test]
fn a_reservation_that_sends_nothing_is_released() {
    let state = Arc::new(Recompact::default());
    drop(state.reserve(1, state.ticket()).unwrap());
    assert!(!state.unsettled(1));
    assert_eq!(state.tracked(), 0, "and leaves no ledger behind");
    assert_eq!(state.epoch(1), 0);
    // After a real recompaction, an abandoned second one keeps the ledger.
    recompact(&state, 1, &[(10, ReadDecision::Stale)]);
    let later = state.ticket();
    state.settled(1, later);
    drop(state.reserve(1, state.ticket()).unwrap());
    assert!(!state.unsettled(1));
    assert_eq!(state.reads(1).len(), 1);
}

/// A request sent before the recompaction and answered after it says
/// nothing about the recompacted prefix.
#[test]
fn only_a_request_sent_after_the_recompaction_settles_it() {
    let state = Arc::new(Recompact::default());
    let older = state.ticket();
    let recompacting = state.ticket();
    assert!(!state.predates(1, older), "nothing recompacted yet");
    state
        .reserve(1, recompacting)
        .unwrap()
        .commit(&[(10, ReadDecision::Stale)]);
    assert!(state.predates(1, older));
    assert!(!state.predates(1, recompacting));
    state.settled(1, older);
    assert!(state.unsettled(1), "an older request's answer ends nothing");
    // The recompacting request's own answer does, and so would a later one.
    state.settled(1, recompacting);
    assert!(!state.unsettled(1));
    assert!(state.predates(1, older), "and it stays older for good");
    assert!(!state.predates(1, state.ticket()));
}

/// Letting go is by the ticket that took hold: a stale release — a
/// request ending long after another has taken the conversation — and
/// one for a conversation nobody holds change nothing.
#[test]
fn only_the_holder_releases_and_only_before_it_commits() {
    let state = Arc::new(Recompact::default());
    let (first, second) = (state.ticket(), state.ticket());
    assert!(second > first, "tickets order requests by arrival");
    state.release(1, first);
    assert_eq!(state.tracked(), 0, "nothing to release, nothing recorded");

    let held = state.reserve(1, second).unwrap();
    state.release(1, first);
    assert!(
        state.unsettled(1),
        "another request's ticket lets nothing go"
    );
    held.commit(&[(10, ReadDecision::Stale)]);
    state.release(1, second);
    assert!(
        state.unsettled(1),
        "a committed recompaction waits for the provider, not for a release"
    );
    assert_eq!(state.reads(1).len(), 1);
}

/// A reservation takes a place in the table like a ledger does, and at
/// the cap it evicts the conversation idle longest.
#[test]
fn reservations_keep_the_table_bounded() {
    let state = Arc::new(Recompact::default());
    let mut held = Vec::new();
    for conversation in 0..(REMEMBER as u64 + 16) {
        held.push(state.reserve(conversation, state.ticket()).unwrap());
    }
    assert_eq!(state.tracked(), REMEMBER);
    // Dropping a reservation whose entry was evicted is harmless, and the
    // rest let go of theirs.
    drop(held);
    assert_eq!(state.tracked(), 0);
}

/// A poisoned table fails towards doing nothing: no reservation, so no
/// recompaction, and nothing claimed about a ledger that cannot be read.
#[test]
fn a_poisoned_table_recompacts_nothing() {
    let state = Arc::new(Recompact::default());
    recompact(&state, 1, &[(10, ReadDecision::Stale)]);
    let poisoner = state.clone();
    let _ = std::thread::spawn(move || {
        let _held = poisoner.ledgers.lock().unwrap();
        panic!("poison the table");
    })
    .join();
    let ticket = state.ticket();
    assert!(state.reserve(1, ticket).is_none());
    assert!(!state.unsettled(1));
    assert!(!state.predates(1, 0));
    assert!(state.reads(1).is_empty());
    assert_eq!(state.would_hold(1, &[(10, ReadDecision::Stale)]), 1);
    assert_eq!(state.commit(1, ticket, &[(10, ReadDecision::Stale)]), 0);
    state.release(1, ticket);
    state.settled(1, ticket);
    assert_eq!((state.epoch(1), state.tracked()), (0, 0));
}

#[test]
fn what_a_ledger_would_hold_counts_each_read_once() {
    use ReadDecision::{Matured, Stale};
    let state = Arc::new(Recompact::default());
    assert_eq!(state.would_hold(1, &[(10, Stale), (20, Matured)]), 2);
    recompact(&state, 1, &[(10, Stale), (20, Matured)]);
    assert_eq!(state.would_hold(1, &[(10, Stale), (30, Stale)]), 3);
    assert_eq!(state.would_hold(1, &[]), 2);
}

/// At the cap the ledger idle longest goes, not the one committed first.
#[test]
fn a_ledger_still_in_use_is_not_the_one_evicted() {
    let state = Arc::new(Recompact::default());
    recompact(&state, 0, &[(1, ReadDecision::Stale)]);
    for conversation in 1..REMEMBER as u64 {
        recompact(&state, conversation, &[(1, ReadDecision::Stale)]);
    }
    std::thread::sleep(Duration::from_millis(2));
    assert_eq!(state.reads(0).len(), 1, "a warm turn replays it");
    recompact(&state, u64::MAX, &[(1, ReadDecision::Stale)]);
    assert_eq!(state.reads(0).len(), 1, "and it is still there");
}

#[test]
fn three_wrong_predictions_in_an_hour_end_prediction() {
    let state = Arc::new(Recompact::default());
    let start = Instant::now();
    assert!(state.wrong_at(start));
    // Old enough to have left the window by the time the third arrives.
    assert!(state.wrong_at(start + WINDOW / 2));
    assert!(state.wrong_at(start + WINDOW + Duration::from_secs(1)));
    assert!(state.predicting(), "only two fall inside any one hour");
    assert!(!state.wrong_at(start + WINDOW + Duration::from_secs(2)));
    assert!(!state.predicting());
    assert_eq!(state.wrong_predictions(), 4);
}

#[test]
fn the_table_stays_bounded() {
    let state = Arc::new(Recompact::default());
    for conversation in 0..(REMEMBER as u64 + 16) {
        recompact(&state, conversation, &[(1, ReadDecision::Stale)]);
    }
    assert_eq!(state.tracked(), REMEMBER);
}

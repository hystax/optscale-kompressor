use super::*;
use crate::events::{OptimizationEvent, Surface};
use kompressor_engine::types::Mode;

const T0: i64 = 1_700_000_000_000;

fn optimization(
    time_ms: i64,
    tenant: &str,
    request_id: &str,
    tokens_in: u32,
    tokens_out: u32,
) -> Event {
    let mut event = OptimizationEvent::new(
        time_ms,
        tenant,
        request_id,
        Surface::Proxy,
        Mode::Recoverable,
    );
    event.tokens_in = tokens_in;
    event.tokens_out = tokens_out;
    Event::Optimization(event)
}

#[test]
fn a_full_channel_drops_the_event_instead_of_blocking_and_counts_the_drop() {
    // the receiver is held and never drained, so the queue fills and stays full
    let (sink, _receiver) = detached_sink(2);
    for i in 0..5 {
        sink.send(optimization(T0, "acme", &format!("req-{i}"), 10, 1));
    }
    assert_eq!(
        sink.dropped(),
        3,
        "two fit in the queue, three were dropped"
    );
}

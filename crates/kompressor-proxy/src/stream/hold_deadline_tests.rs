use super::pull::{Pull, next_chunk};
use super::*;
use futures_util::stream::BoxStream;

/// A stalled upstream must not hold the client past the bound.
///
/// The deadline used to be checked only inside frame processing, reached
/// after a chunk arrives AND a complete frame decodes. While holding the
/// client back the relay is parked in `next_chunk`, whose other branches
/// are "the client left" and "send a heartbeat" — the last of which loops.
/// An upstream that simply stopped sending was never measured against the
/// bound, and the hold lasted until the separate upstream read timeout,
/// 600 s by default, against a stated interception bound of 90 s.
#[tokio::test]
async fn a_quiet_upstream_ends_the_hold_at_its_deadline() {
    let (tx, _rx) = tokio::sync::mpsc::channel::<ClientChunk>(64);
    let mut stalled: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::pending());

    let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
    let pulled = tokio::time::timeout(
        Duration::from_millis(500),
        next_chunk(
            &mut stalled,
            &tx,
            Duration::from_millis(2),
            true,
            true,
            Some(deadline),
        ),
    )
    .await
    .expect("the deadline has to fire on its own, not be rescued by this timeout");

    assert!(
        matches!(pulled, Pull::HeldTooLong),
        "a quiet upstream past the bound must end the hold, got {pulled:?}"
    );
}

/// And with no hold in force there is no deadline to fire.
#[tokio::test]
async fn passthrough_has_no_deadline_and_waits() {
    let (tx, _rx) = tokio::sync::mpsc::channel::<ClientChunk>(16);
    let mut stalled: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::pending());

    let waited = tokio::time::timeout(
        Duration::from_millis(60),
        next_chunk(
            &mut stalled,
            &tx,
            Duration::from_millis(5),
            false,
            false,
            None,
        ),
    )
    .await;

    assert!(
        waited.is_err(),
        "passthrough holds nothing back, so nothing is overdue"
    );
}

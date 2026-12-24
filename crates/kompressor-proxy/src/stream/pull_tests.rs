use super::emit::{KEEPALIVE, KEEPALIVE_BUFFERING};
use super::pull::{Pull, next_chunk, next_chunk_since};
use super::*;
use futures_util::stream::BoxStream;

fn idle_stream() -> BoxStream<'static, reqwest::Result<Bytes>> {
    Box::pin(futures_util::stream::pending())
}

/// Drive `next_chunk` concurrently with reading the client's side, because
/// the heartbeat only exists while the pull is being polled.
async fn beat_while(ping: bool, intercepting: bool) -> Option<Bytes> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ClientChunk>(4);
    let mut stream = idle_stream();
    tokio::select! {
        _ = next_chunk(&mut stream, &tx, Duration::from_millis(10), ping, intercepting, None) => None,
        got = rx.recv() => got.and_then(Result::ok),
        _ = tokio::time::sleep(Duration::from_millis(400)) => None,
    }
}

/// The gap that let a real agent give up: while the relay is *deciding*
/// whose turn a stream is it holds every frame back, and it used to do that
/// in silence — only a retrieve round pinged.
#[tokio::test]
async fn a_buffering_relay_keeps_the_client_warm() {
    let beat = beat_while(true, false)
        .await
        .expect("a heartbeat arrives rather than silence");
    assert_eq!(
        beat.as_ref(),
        KEEPALIVE_BUFFERING,
        "and it says what is actually happening: nothing is being retrieved yet"
    );
}

#[tokio::test]
async fn a_retrieve_round_still_says_it_is_retrieving() {
    let beat = beat_while(true, true).await.expect("a heartbeat");
    assert_eq!(beat.as_ref(), KEEPALIVE);
}

/// Passthrough is the provider's own stream. A stall there is the
/// provider's to explain, and inserting our heartbeat would hide it.
#[tokio::test]
async fn passthrough_is_not_padded_with_heartbeats() {
    assert!(
        beat_while(false, false).await.is_none(),
        "with ping off nothing is sent, however long the provider is quiet"
    );
}

/// The reason the incident left no `proxy_requests` row. A relay that only
/// learns of a disconnect when a send fails never learns while buffering —
/// it holds a stalled provider open, pays for tokens nobody will read, and
/// its recorder never runs.
#[tokio::test]
async fn a_client_that_leaves_while_held_back_is_noticed_at_once() {
    let (tx, rx) = tokio::sync::mpsc::channel::<ClientChunk>(4);
    drop(rx); // the client hung up while it was waiting on us
    let mut stream = idle_stream();
    let pull = tokio::time::timeout(
        Duration::from_secs(5),
        // A keepalive an hour away, so the only thing that can notice the
        // departure is the closed channel itself.
        next_chunk(
            &mut stream,
            &tx,
            Duration::from_secs(3600),
            true,
            false,
            None,
        ),
    )
    .await
    .expect("it must not wait on an upstream nobody is listening to");
    assert!(
        matches!(pull, Pull::ClientGone),
        "a closed channel is a departed client"
    );
}

/// The regression the first version of that caused. An SSE client closes its
/// connection the moment it reads the terminal frame, so in passthrough a
/// closed channel is what a *finished* request looks like. Watching for it
/// there labelled 36 of 37 ordinary completions on a benchmark run as
/// abandonments — each ending in a few seconds rather than the five minutes
/// a real give-up takes — and dropped the usage frame, which arrives last.
#[tokio::test]
async fn a_client_that_leaves_in_passthrough_is_not_called_abandoned() {
    let (tx, rx) = tokio::sync::mpsc::channel::<ClientChunk>(4);
    drop(rx); // the client read the answer and closed, as clients do
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::once(async {
            Ok(Bytes::from_static(b"data: [DONE]\n\n"))
        }));
    let pull = tokio::time::timeout(
        Duration::from_secs(5),
        next_chunk(
            &mut stream,
            &tx,
            Duration::from_millis(10),
            false,
            false,
            None,
        ),
    )
    .await
    .expect("it must still read the stream out");
    assert!(
        matches!(pull, Pull::Chunk(_)),
        "in passthrough the close is normal; the frame is delivered and the \
             departure is found on the next send, if there is one"
    );
}

#[tokio::test]
async fn an_upstream_that_ends_is_not_mistaken_for_a_departed_client() {
    let (tx, _rx) = tokio::sync::mpsc::channel::<ClientChunk>(4);
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::empty());
    let pull = next_chunk(
        &mut stream,
        &tx,
        Duration::from_millis(10),
        true,
        false,
        None,
    )
    .await;
    assert!(matches!(pull, Pull::Done));
}

#[tokio::test]
async fn a_chunk_comes_through_unchanged() {
    let (tx, _rx) = tokio::sync::mpsc::channel::<ClientChunk>(4);
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::once(async {
            Ok(Bytes::from_static(b"data: hi\n\n"))
        }));
    let pull = next_chunk(
        &mut stream,
        &tx,
        Duration::from_millis(10),
        true,
        false,
        None,
    )
    .await;
    match pull {
        Pull::Chunk(c) => assert_eq!(c.as_ref(), b"data: hi\n\n"),
        _ => panic!("the chunk must be delivered, not swallowed"),
    }
}

/// A held stream that keeps arriving. Each read returns on its chunk, and the
/// keepalive used to be a timer started inside the read: an upstream sending a
/// reasoning delta every few milliseconds restarted it every time, and the
/// client was sent nothing for as long as the model went on thinking.
#[tokio::test(start_paused = true)]
async fn a_busy_held_stream_still_keeps_the_client_warm() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ClientChunk>(64);
    // A chunk every 5 ms, against a 40 ms keepalive: no single gap reaches it.
    let mut stream: BoxStream<'static, reqwest::Result<Bytes>> =
        Box::pin(futures_util::stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Some((Ok(Bytes::from_static(b"held")), ()))
        }));
    let mut last_beat = tokio::time::Instant::now();
    let started = tokio::time::Instant::now();
    let mut chunks = 0;
    while started.elapsed() < Duration::from_millis(400) {
        let pull = next_chunk_since(
            &mut stream,
            &tx,
            Duration::from_millis(40),
            true,
            false,
            None,
            &mut last_beat,
        )
        .await;
        assert!(
            matches!(pull, Pull::Chunk(_)),
            "the upstream keeps arriving"
        );
        chunks += 1;
    }
    assert!(chunks > 10, "the stream really was busy: {chunks} chunks");
    let mut beats = 0;
    while let Ok(Ok(beat)) = rx.try_recv() {
        assert_eq!(beat.as_ref(), KEEPALIVE_BUFFERING);
        beats += 1;
    }
    assert!(
        (3..=12).contains(&beats),
        "one beat per keepalive interval, not none and not one per chunk: {beats}"
    );
}

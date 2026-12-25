//! Reading from the upstream.

use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use tokio::sync::mpsc::Sender;

use super::ClientChunk;
use super::emit::{KEEPALIVE, KEEPALIVE_BUFFERING, send};

/// Whether a hold of `elapsed` has run past `bound`.
///
/// Zero is off, and is the shipped default — see `proxy.stream_buffer_timeout`
/// for the run this cost.
pub(super) fn held_too_long(bound: Duration, elapsed: Duration) -> bool {
    !bound.is_zero() && elapsed >= bound
}

/// Whether an interception has run past either of its bounds, and which.
///
/// A free function, like [`held_too_long`], so the rule can be tested without
/// standing up a relay: the bounds are the whole of the decision and the relay
/// contributes nothing to it but the numbers. Zero disables a bound.
pub(super) fn intercepted_too_long(
    byte_bound: usize,
    bytes: usize,
    time_bound: Duration,
    elapsed: Duration,
) -> (bool, bool) {
    (
        byte_bound > 0 && bytes > byte_bound,
        held_too_long(time_bound, elapsed),
    )
}

/// What reading the upstream produced.
#[derive(Debug)]
pub(super) enum Pull {
    Chunk(Bytes),
    /// The upstream stream ended, cleanly or not.
    Done,
    UpstreamError(String),
    /// The client hung up. Nothing further is worth reading.
    ClientGone,
    /// The hold outlasted its bound with nothing arriving.
    ///
    /// The deadline used to be checked only inside frame processing, which is
    /// reached after a chunk arrives *and* a complete frame decodes. While the
    /// client is held back this loop is parked waiting for upstream bytes, and
    /// its only other branches send a heartbeat and loop again — so an upstream
    /// that simply stopped sending was never measured against the bound. The
    /// hold then lasted until the separate upstream read timeout, 600 s by
    /// default, against a stated interception bound of 90 s.
    HeldTooLong,
}

/// The next chunk, keeping the client's connection warm while we wait.
///
/// Two things happen here besides reading.
///
/// **The client is pinged while it can see nothing.** `silent` is set whenever the
/// relay is holding frames back — while a retrieve round runs, and while the
/// machine is still deciding whose turn this is. That second case is the one
/// that matters in practice: buffering is the state every streamed round starts
/// in, reasoning deltas deliberately do not end it, and a provider that goes
/// quiet there leaves the client watching a silent socket it never asked for.
/// A real agent gave up on exactly that after five minutes — "stream
/// disconnected before completion: idle timeout waiting for SSE" — while this
/// proxy sat waiting out its own ten-minute upstream read timeout.
///
/// **A departed client is noticed without having to write to it — but only
/// while it is being held back.** Discovering the disconnect solely when a send
/// fails means a relay that is buffering never discovers it at all: it holds the
/// connection open against a stalled provider, bills for tokens nobody will
/// read, and records no row because its recorder never runs. Watching the
/// channel close covers that. Watching it in *passthrough* would be wrong for
/// the opposite reason — a finished client closes its connection, and treating
/// that as a give-up mislabels every ordinary completion.
#[cfg(test)]
pub(super) async fn next_chunk(
    stream: &mut BoxStream<'static, reqwest::Result<Bytes>>,
    tx: &Sender<ClientChunk>,
    keepalive: Duration,
    silent: bool,
    intercepting: bool,
    deadline: Option<tokio::time::Instant>,
) -> Pull {
    let mut last_beat = tokio::time::Instant::now();
    next_chunk_since(
        stream,
        tx,
        keepalive,
        silent,
        intercepting,
        deadline,
        &mut last_beat,
    )
    .await
}

/// [`next_chunk`], with the keepalive measured from `last_beat`: when the
/// client was last sent anything during this hold, which the caller keeps
/// across calls.
///
/// This returns on every upstream chunk, so a timer started inside it only
/// ever measured one gap between two chunks. A held stream that is *busy* --
/// reasoning deltas every few tens of milliseconds, which do not end
/// buffering -- restarted it on every call and never reached it: the client
/// got no byte, not even a comment, for the whole of a thinking phase that can
/// run for minutes. That is the silent socket the keepalive exists to prevent,
/// in the one state where it is most likely.
pub(super) async fn next_chunk_since(
    stream: &mut BoxStream<'static, reqwest::Result<Bytes>>,
    tx: &Sender<ClientChunk>,
    keepalive: Duration,
    silent: bool,
    intercepting: bool,
    // How much longer this hold may last, when one is in force. `None` in
    // passthrough, where the client already has what arrived and nothing is
    // being held from it.
    deadline: Option<tokio::time::Instant>,
    last_beat: &mut tokio::time::Instant,
) -> Pull {
    loop {
        if let Some(deadline) = deadline
            && tokio::time::Instant::now() >= deadline
        {
            return Pull::HeldTooLong;
        }
        tokio::select! {
            // Zero disables the bound, which is what a zero timeout means
            // everywhere else in this module.
            _ = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => return Pull::HeldTooLong,
            item = stream.next() => return match item {
                Some(Ok(chunk)) => Pull::Chunk(chunk),
                Some(Err(error)) => {
                    let detail = format!("upstream body read failed: {:?}", error.without_url());
                    tracing::warn!(error = %detail, "upstream stream ended early");
                    Pull::UpstreamError(detail)
                }
                None => Pull::Done,
            },
            // Only while the client is being held back. In passthrough it has
            // the answer as it arrives, and an SSE client closes its connection
            // the moment it reads the terminal frame — so watching for the close
            // there labels every ordinary completion an abandonment. Measured:
            // 36 of 37 "abandoned" requests on a benchmark run were that, each
            // ending after a few seconds rather than the five minutes a real
            // give-up takes, and each losing the usage frame that arrives last.
            //
            // Passthrough needs no watcher anyway: a departed client is found
            // the next time there is a frame to hand it, which is precisely when
            // the departure costs something.
            // The caller logs this, with what was being held at the time.
            _ = tx.closed(), if silent => return Pull::ClientGone,
            // Zero is "off", as for every other duration here. `sleep(ZERO)`
            // is ready at once, so without the guard the loop spun, writing a
            // keepalive comment to the client on every pass.
            _ = tokio::time::sleep_until(*last_beat + keepalive), if silent && !keepalive.is_zero() => {
                *last_beat = tokio::time::Instant::now();
                let beat = if intercepting { KEEPALIVE } else { KEEPALIVE_BUFFERING };
                if !send(tx, Bytes::from_static(beat)).await {
                    return Pull::ClientGone;
                }
            }
        }
    }
}

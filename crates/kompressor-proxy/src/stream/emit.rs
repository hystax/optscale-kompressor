//! Writing to the client.

use std::time::Duration;

use bytes::Bytes;
use serde_json::Value;
use tokio::sync::mpsc::Sender;

use super::ours::{OurCalls, close_gaps};
use super::usage::{is_usage_only_chunk, rewrite_usage};
use super::{ClientChunk, StreamRelay};
use crate::sse::{SseFrame, parse as parse_frame};
use crate::upstream::Outbound;

/// Sent to the client while a retrieve round is in flight.
///
/// A comment is a valid SSE frame that every client ignores, which is what
/// makes it a keep-alive rather than an event the client has to understand.
/// Sent while a retrieve round is in flight.
pub(super) const KEEPALIVE: &[u8] = b": kompressor retrieving\n\n";

/// Sent while the relay is still deciding whose turn this is.
///
/// A distinct comment because it means something different: nothing is being
/// fetched, the frames the provider has sent so far are simply being held back
/// until the machine knows whether this turn is ours. Both are SSE comments, so
/// no client parses either.
pub(super) const KEEPALIVE_BUFFERING: &[u8] = b": kompressor\n\n";

impl StreamRelay {
    /// Send a frame of a turn our call may have been taken out of: as it came,
    /// or as `rewritten`, with what follows our call moved up into its place.
    pub(super) async fn emit_kept(
        &self,
        tx: &Sender<ClientChunk>,
        frame: &SseFrame,
        rewritten: Option<Bytes>,
        ours: &OurCalls,
        rounds: u32,
        hidden: &Value,
    ) -> bool {
        let scrubbed = rewritten.map(parse_frame);
        let frame = scrubbed.as_ref().unwrap_or(frame);
        match close_gaps(self.family, frame, ours) {
            Some(bytes) => self.emit_rewritten(tx, bytes, rounds, hidden).await,
            None => self.emit(tx, frame, rounds, hidden).await,
        }
    }

    /// Send a frame this relay rewrote, with the usage treatment still applied.
    ///
    /// Rewritten bytes used to go straight to `send`, which skips everything
    /// `emit` does: folding a hidden retrieval round's usage into the frame the
    /// client sees, and dropping a usage-only chunk the client never asked for.
    /// A terminal frame is exactly the frame that needs scrubbing *and* carries
    /// usage, so the two met: after a hidden round of 20 output tokens, a
    /// `response.completed` reporting 30 reached the client as 30 rather than
    /// the combined 50, and the proxy's own accounting disagreed with what the
    /// client was told.
    async fn emit_rewritten(
        &self,
        tx: &Sender<ClientChunk>,
        bytes: Bytes,
        rounds: u32,
        hidden: &Value,
    ) -> bool {
        let reparsed = parse_frame(bytes);
        self.emit(tx, &reparsed, rounds, hidden).await
    }

    /// Write one frame to the client, rewriting only what §12.9 allows.
    pub(super) async fn emit(
        &self,
        tx: &Sender<ClientChunk>,
        frame: &SseFrame,
        rounds: u32,
        hidden: &Value,
    ) -> bool {
        // the common case: nothing to inspect, so nothing is parsed
        if !self.strip_usage && rounds == 0 {
            return send(tx, frame.raw().clone()).await;
        }
        if self.strip_usage && is_usage_only_chunk(self.family, frame) {
            // we asked for this chunk to measure the saving; the client did
            // not, and a client that did not ask for usage is one whose parser
            // may not expect a choice-less chunk
            return true;
        }
        if rounds > 0
            && let Some(rewritten) = rewrite_usage(self.family, frame, hidden)
        {
            return send(tx, rewritten).await;
        }
        send(tx, frame.raw().clone()).await
    }
}

pub(super) async fn send(tx: &Sender<ClientChunk>, bytes: Bytes) -> bool {
    tx.send(Ok(bytes)).await.is_ok()
}

/// Open the next round's stream, pinging the client while the provider thinks.
pub(super) async fn send_with_keepalive(
    outbound: &Outbound,
    tx: &Sender<ClientChunk>,
    keepalive: Duration,
) -> Option<reqwest::Result<reqwest::Response>> {
    let mut sending = Box::pin(outbound.send());
    loop {
        tokio::select! {
            result = &mut sending => return Some(result),
            _ = tokio::time::sleep(keepalive), if !keepalive.is_zero() => {
                if !send(tx, Bytes::from_static(KEEPALIVE)).await {
                    return None;
                }
            }
        }
    }
}

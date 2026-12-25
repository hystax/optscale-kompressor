//! One upstream round, frame by frame.

use std::ops::ControlFlow;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use kompressor_wire::ApiFamily;
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;

use super::ours::{
    ChatFilter, OurCalls, belongs_to_our_call, filter_our_chat_calls, opens_client_call, scrub,
};
use super::pull::{Pull, next_chunk_since};
use super::turn::{Signal, StreamTurn};
use super::turn_chat::ChatCompletion;
use super::usage::{frame_stop_reason, frame_usage, observe_terminal};
use super::{ClientChunk, HandOver, Held, RoundEnd, State, StreamRelay};
use crate::sse::{SseDecoder, SseFrame};
use crate::turn;

/// What reading one upstream round has come to so far.
struct Round<'a> {
    tx: &'a Sender<ClientChunk>,
    rounds: u32,
    hidden: &'a Value,
    intercept: bool,
    decoder: SseDecoder,
    terminal: Option<bool>,
    chat: ChatCompletion,
    turn: StreamTurn,
    buffered: Vec<Held>,
    buffered_bytes: usize,
    // What the held-bytes bounds are measured against: frame bytes, except
    // that a reasoning frame is charged its text when interception is
    // enabled. See `Signal::Reasoning`.
    // `buffered_bytes` stays the true size, bounded by `hold_ceiling`.
    charged_bytes: usize,
    // Content held so far in this round, bounded by `content_grace`.
    content_bytes: usize,
    usage: Value,
    stop_reason: Option<String>,
    state: State,
    // Set once our call has been taken out of what the client is being
    // sent, carrying whether the turn still has a call of the client's own.
    // The frames after the hand-over are relayed one at a time, and on the
    // Responses family the last of them repeats the entire output list —
    // which would put the call straight back in front of a client that has
    // just been spared it.
    elided: Option<bool>,
    // Item ids of our own call, collected as its frames go by so the
    // argument deltas — which name no tool, only an `item_id` — can be
    // dropped with it, and the places it leaves empty.
    our_items: OurCalls,
    // A call of the client's seen after hand-over; see passthrough.
    foreign_seen: bool,
    held_since: std::time::Instant,
    // When the client was last sent a keepalive during this hold, or when
    // the hold began. Kept here because one read returns per upstream chunk.
    last_beat: tokio::time::Instant,
    first_byte: Option<std::time::Instant>,
}

/// What one read of the upstream gave.
enum Read {
    /// Bytes for the decoder, or the end of the stream.
    Frames { eof: bool },
    /// Nothing, for longer than the client may be held: what was held is with
    /// the client now, and the next read is a passthrough one.
    Released,
}

impl StreamRelay {
    /// Read one upstream stream to its end, forwarding what the client should
    /// see.
    pub(super) async fn read_round(
        &self,
        stream: &mut BoxStream<'static, reqwest::Result<Bytes>>,
        tx: &Sender<ClientChunk>,
        rounds: u32,
        hidden: &Value,
        intercept: bool,
    ) -> RoundEnd {
        let mut round = Round {
            tx,
            rounds,
            hidden,
            intercept,
            decoder: SseDecoder::new(),
            terminal: None,
            chat: ChatCompletion::default(),
            turn: StreamTurn::new(self.family),
            buffered: Vec::new(),
            buffered_bytes: 0,
            charged_bytes: 0,
            content_bytes: 0,
            usage: json!({}),
            stop_reason: None,
            state: State::Buffering,
            elided: None,
            our_items: OurCalls::default(),
            foreign_seen: false,
            held_since: std::time::Instant::now(),
            last_beat: tokio::time::Instant::now(),
            first_byte: None,
        };
        if self.log_payloads {
            tracing::debug!(intercept, rounds, "relay round begins");
        }

        loop {
            let eof = match self.read_some(stream, &mut round).await {
                ControlFlow::Break(end) => return end,
                ControlFlow::Continue(Read::Released) => continue,
                ControlFlow::Continue(Read::Frames { eof }) => eof,
            };
            // A final event without its blank line must pass through the same
            // call filtering and interception decisions as a complete frame.
            while let Some(frame) = if eof {
                round.decoder.flush()
            } else {
                round.decoder.next_frame()
            } {
                if let ControlFlow::Break(end) = self.take_frame(frame, &mut round).await {
                    return end;
                }
            }
            if let ControlFlow::Break(end) = self.check_ceilings(&mut round).await {
                return end;
            }
            if eof {
                break;
            }
        }
        self.end_round(round).await
    }

    /// Wait for the upstream, no longer than what is held allows.
    async fn read_some(
        &self,
        stream: &mut BoxStream<'static, reqwest::Result<Bytes>>,
        round: &mut Round<'_>,
    ) -> ControlFlow<RoundEnd, Read> {
        let intercepting = round.state == State::Intercepting;
        // Ping whenever the client can see nothing *because of us*. In
        // passthrough it is watching the provider's own stream, and a stall
        // there is the provider's to explain — inserting our own heartbeat
        // would hide it.
        let silent = round.state != State::Passthrough;
        // The bound that applies to whatever is being held right now:
        // the interception timeout once a retrieve call is being waited on,
        // the buffering timeout before that, and none in passthrough.
        // Zero means "no bound", as it does everywhere else here.
        let bound = match round.state {
            State::Passthrough => None,
            State::Intercepting => Some(self.intercept_timeout),
            State::Buffering => Some(self.buffer_timeout),
        }
        .filter(|bound| !bound.is_zero())
        .map(|bound| tokio::time::Instant::from_std(round.held_since + bound));
        match next_chunk_since(
            stream,
            round.tx,
            self.keepalive,
            silent,
            intercepting,
            bound,
            &mut round.last_beat,
        )
        .await
        {
            Pull::Chunk(chunk) => {
                round.first_byte.get_or_insert_with(std::time::Instant::now);
                round.decoder.push(&chunk);
                ControlFlow::Continue(Read::Frames { eof: false })
            }
            Pull::Done => ControlFlow::Continue(Read::Frames { eof: true }),
            // The hold outlasted its bound with nothing arriving. Give the
            // client what is held and relay the rest, which is the same
            // answer every other bound in this module gives.
            Pull::HeldTooLong => {
                tracing::warn!(
                    state = ?round.state,
                    held_ms = round.held_since.elapsed().as_millis() as u64,
                    "the upstream went quiet while the client was held; \
                     relaying the rest of this turn"
                );
                self.release(round).await?;
                ControlFlow::Continue(Read::Released)
            }
            Pull::UpstreamError(detail) => {
                let _ = round
                    .tx
                    .send(Err(std::io::Error::other(detail.clone())))
                    .await;
                ControlFlow::Break(RoundEnd::Failed(detail))
            }
            // What the client was waiting on when it gave up. Without this
            // there is no way to tell "the provider sent nothing at all"
            // from "the provider was talking and we were holding it back" —
            // and only the second is something this proxy can fix.
            Pull::ClientGone => {
                tracing::info!(
                    state = ?round.state,
                    held_ms = round.held_since.elapsed().as_millis() as u64,
                    first_byte_ms = round.first_byte.map(|t| t.duration_since(round.held_since).as_millis() as u64),
                    frames_held = round.buffered.len(),
                    bytes_held = round.buffered_bytes,
                    "client gave up while the relay was reading"
                );
                ControlFlow::Break(RoundEnd::ClientGone)
            }
        }
    }

    /// Give the client everything held and relay from here on.
    async fn release(&self, round: &mut Round<'_>) -> ControlFlow<RoundEnd> {
        round.state = State::Passthrough;
        let held = std::mem::take(&mut round.buffered);
        match self
            .hand_over(
                round.tx,
                &held,
                &round.turn,
                round.rounds,
                round.hidden,
                &mut round.our_items,
            )
            .await
        {
            HandOver::ClientGone => return ControlFlow::Break(RoundEnd::ClientGone),
            // Armed by removal: `hand_over` took one of ours out
            // of the buffer.
            HandOver::Sent { elided: true } => {
                round.elided = Some(round.turn.has_foreign_call());
            }
            HandOver::Sent { elided: false } => {}
        }
        ControlFlow::Continue(())
    }

    /// Account for one frame, then relay it or hold it.
    async fn take_frame(&self, frame: SseFrame, round: &mut Round<'_>) -> ControlFlow<RoundEnd> {
        observe_terminal(self.family, &frame, &mut round.terminal, &mut round.chat);
        if round.terminal == Some(false) {
            // Preserve the provider's error payload instead of replacing
            // it with a generic EOF or attempting a recovery call.
            if !self
                .emit(round.tx, &frame, round.rounds, round.hidden)
                .await
            {
                return ControlFlow::Break(RoundEnd::ClientGone);
            }
            return ControlFlow::Break(RoundEnd::Failed(
                "upstream provider error event".to_string(),
            ));
        }
        if let Some(carried) = frame_usage(self.family, &frame) {
            // The maximum, not the sum: these frames are two reports of
            // one call, and summing them doubled the whole input side.
            // Rounds still sum, in the caller.
            turn::max_usage(&mut round.usage, &carried);
        }
        if let Some(reason) = frame_stop_reason(self.family, &frame) {
            round.stop_reason = Some(reason);
        }
        match round.state {
            State::Passthrough => {
                if self.relay_frame(&frame, round).await {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(RoundEnd::ClientGone)
                }
            }
            State::Buffering | State::Intercepting => self.hold_frame(frame, round).await,
        }
    }

    /// Relay one frame of a turn the client is already reading. False when the
    /// client has gone.
    async fn relay_frame(&self, frame: &SseFrame, round: &mut Round<'_>) -> bool {
        // Our call's own frames are dropped rather than
        // rewritten: there is nothing in them for the client.
        //
        // Gated on having a retriever, not on `elided`. Without
        // one this request never offered the tool, so a
        // `optscale_kompressor_retrieve` call in the stream is the
        // *client's* own and removing it would be the proxy
        // eating a call it does not own. Dropping one of ours
        // here is also what arms the rewrite, which covers the
        // ordering `hand_over` cannot see.
        if self.retriever.is_some() {
            // Chat coalesces several calls into one frame, so
            // ours is filtered out of it rather than the frame
            // being dropped whole — the client's call and its
            // text are in the same bytes.
            if self.family == ApiFamily::OpenAiChat {
                match filter_our_chat_calls(frame, &mut round.our_items) {
                    ChatFilter::Dropped => return true,
                    ChatFilter::Rewritten(bytes) => {
                        return self
                            .emit_kept(
                                round.tx,
                                frame,
                                Some(bytes),
                                &round.our_items,
                                round.rounds,
                                round.hidden,
                            )
                            .await;
                    }
                    ChatFilter::Untouched => {}
                }
            } else {
                // As for Chat above: the turn no longer
                // observes, so the client's call that starts
                // here is noted here. Missed, a turn holding
                // both was told `end_turn` and the client never
                // ran its own tool.
                round.foreign_seen |= opens_client_call(self.family, frame);
                if let Some(remain) = round.elided.as_mut() {
                    *remain |= round.foreign_seen;
                }
                if belongs_to_our_call(self.family, frame, &mut round.our_items) {
                    round.elided = Some(round.turn.has_foreign_call() || round.foreign_seen);
                    return true;
                }
            }
        }
        let rewritten = round
            .elided
            .and_then(|others| scrub(self.family, frame, others));
        self.emit_kept(
            round.tx,
            frame,
            rewritten,
            &round.our_items,
            round.rounds,
            round.hidden,
        )
        .await
    }

    /// Hold one frame, and stop holding when it settles what the turn is.
    async fn hold_frame(&self, frame: SseFrame, round: &mut Round<'_>) -> ControlFlow<RoundEnd> {
        let (signal, call) = round.turn.observe(&frame);
        if self.log_payloads {
            tracing::debug!(
                state = ?round.state,
                signal = ?signal,
                intercept = round.intercept,
                bytes = round.buffered_bytes,
                frame = %String::from_utf8_lossy(frame.raw()).trim(),
                "relay frame"
            );
        }
        let frame_len = frame.raw().len();
        self.trace_frame(&signal, frame_len, round);
        round.buffered_bytes += frame_len;
        round.charged_bytes += match signal {
            Signal::Reasoning(text_len) if round.intercept => text_len,
            _ => frame_len,
        };
        round.buffered.push(Held { frame, call });

        if self.leaves_hold(&signal, round) {
            self.trace_give_up(&signal, round);
            self.release(round).await?;
        }
        ControlFlow::Continue(())
    }

    /// Whether what `signal` says ends the hold. Moves the round to
    /// interception when it is our call.
    fn leaves_hold(&self, signal: &Signal, round: &mut Round<'_>) -> bool {
        match *signal {
            Signal::RetrieveCall => {
                if round.intercept {
                    round.state = State::Intercepting;
                }
                !round.intercept
                    || self.intercepted_too_long(
                        round.charged_bytes,
                        round.buffered_bytes,
                        round.held_since,
                        round.buffered.len(),
                    )
            }
            // A call the client declared really is its own turn, and
            // it must have it.
            Signal::OtherCall => true,
            // Content is different, and treating the two alike was a
            // defect. A model that says one sentence before calling
            // our tool has not made the turn the client's — but the
            // old rule handed the buffer over on that sentence, went
            // passthrough, and relayed the retrieve calls that
            // followed straight to a client that could not answer
            // them. So content is now *bounded* rather than fatal.
            Signal::Content(text_len) => match round.state {
                // Only a turn that could retrieve pays for the wait.
                // Without an injected tool there is nothing to wait
                // for, and holding a word of it would be latency
                // bought for nothing.
                State::Buffering if round.intercept => {
                    // The text, not the frame that carried it.
                    round.content_bytes += text_len;
                    round.content_bytes > self.content_grace
                        || self.over_deciding_limit(round.charged_bytes, round.buffered_bytes)
                        || self.held_too_long(round.held_since)
                }
                State::Buffering => true,
                // The turn is already known to be ours. A model
                // narrating between its own retrieve calls does not
                // hand it back; the interception bounds still apply.
                State::Intercepting => self.intercepted_too_long(
                    round.charged_bytes,
                    round.buffered_bytes,
                    round.held_since,
                    round.buffered.len(),
                ),
                State::Passthrough => false,
            },
            // Both bounds now apply in either held state. They used to
            // be gated on `Buffering`, which meant interception — the
            // state that holds *everything* — was bounded by nothing.
            Signal::None | Signal::Reasoning(_) => match round.state {
                State::Buffering => {
                    self.over_deciding_limit(round.charged_bytes, round.buffered_bytes)
                        || self.held_too_long(round.held_since)
                }
                State::Intercepting => self.intercepted_too_long(
                    round.charged_bytes,
                    round.buffered_bytes,
                    round.held_since,
                    round.buffered.len(),
                ),
                State::Passthrough => false,
            },
        }
    }

    fn trace_frame(&self, signal: &Signal, frame_len: usize, round: &Round<'_>) {
        if let Some(path) = self.capture.as_ref() {
            // Why the relay did what it did, frame by frame. The
            // question this answers is the one the request bodies
            // cannot: a retrieve call that reached the client did so
            // because the turn had already gone passthrough, and only
            // the running content total says why.
            crate::bodycapture::append_line(
                path,
                &serde_json::json!({
                    "at_ms": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|since| since.as_millis() as u64)
                        .unwrap_or(0),
                    "dir": "upstream->client",
                    "state": format!("{:?}", round.state),
                    "signal": format!("{signal:?}"),
                    "intercept": round.intercept,
                    "content_bytes": round.content_bytes,
                    "content_grace": self.content_grace,
                    "buffered_bytes": round.buffered_bytes,
                    "bytes": frame_len,
                })
                .to_string(),
            );
        }
    }

    fn trace_give_up(&self, signal: &Signal, round: &Round<'_>) {
        if let Some(path) = self.capture.as_ref() {
            // The give-up itself, stated rather than implied. Once
            // the relay is in passthrough it stops observing, so
            // the frame trace simply ends -- and an absence is a
            // poor diagnostic for the one event the trace exists to
            // explain.
            crate::bodycapture::append_line(
                path,
                &serde_json::json!({
                    "at_ms": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|since| since.as_millis() as u64)
                        .unwrap_or(0),
                    "dir": "upstream->client",
                    "state": "Passthrough",
                    // Which signal ended it, and for a content
                    // give-up which bound. Without this the record
                    // printed the content totals beside every
                    // give-up and invited the reading that content
                    // caused it: on the first live capture 28 of 31
                    // turns ended on `OtherCall` -- the model using
                    // a tool the client declared, which is correct
                    // and uninteresting -- with content at 0 to 299
                    // against a grace of 8,192, and the trace made
                    // that look alarming for a minute.
                    "reason": match *signal {
                        Signal::OtherCall => "the model called a tool the \
                            client declared, so the turn is its own",
                        Signal::Content(_) if round.content_bytes > self.content_grace =>
                            "narration passed the content grace",
                        Signal::Content(_)
                            if self.over_deciding_limit(round.charged_bytes, round.buffered_bytes) =>
                            "the deciding window passed the buffer limit",
                        Signal::Content(_) => "held too long",
                        _ => "the turn ended without a retrieve call",
                    },
                    "signal": format!("{signal:?}"),
                    "content_bytes": round.content_bytes,
                    "content_grace": self.content_grace,
                    "buffered_bytes": round.buffered_bytes,
                    "charged_bytes": round.charged_bytes,
                    "buffer_limit": self.buffer_limit,
                })
                .to_string(),
            );
        }
    }

    /// Hold the round to the ceilings on what is unframed and on what is held.
    async fn check_ceilings(&self, round: &mut Round<'_>) -> ControlFlow<RoundEnd> {
        // Only the tail left after draining complete events is unframed.
        // A transport chunk can contain a whole round. Charging it as one
        // unfinished event made interception depend on packet boundaries.
        // Hand-over releases held frames but cannot release this tail:
        // even passthrough needs a complete event to filter private calls.
        if self.over_ceiling(round.decoder.pending()) {
            let detail = "unfinished upstream SSE event exceeds proxy.max_body_bytes".to_string();
            let _ = round
                .tx
                .send(Err(std::io::Error::other(detail.clone())))
                .await;
            return ControlFlow::Break(RoundEnd::Failed(detail));
        }
        // Until a frame is complete we cannot tell whether its charge
        // is just reasoning text or whether it opens interception. Apply
        // the raw ceiling here and the state-specific limits on delivery.
        if round.state != State::Passthrough
            && self.over_ceiling(round.buffered_bytes.saturating_add(round.decoder.pending()))
        {
            tracing::warn!(
                pending = round.decoder.pending(),
                held = round.buffered_bytes,
                "held frames and partial event passed the hold ceiling"
            );
            self.release(round).await?;
        }
        ControlFlow::Continue(())
    }

    /// Settle a round whose upstream has ended.
    async fn end_round(&self, mut round: Round<'_>) -> RoundEnd {
        if round.terminal != Some(true) {
            let detail = if round.terminal == Some(false) {
                "upstream reported a stream error"
            } else {
                "upstream stream ended without a terminal event"
            }
            .to_string();
            // Never execute a partial retrieval call or manufacture a successful
            // end to a truncated stream. Already-forwarded output is not retried.
            let _ = round
                .tx
                .send(Err(std::io::Error::other(detail.clone())))
                .await;
            return RoundEnd::Failed(detail);
        }
        if round.state == State::Intercepting && round.turn.has_calls() {
            return RoundEnd::Intercepted {
                turn: round.turn,
                usage: round.usage,
            };
        }
        // a stream that ended while we were still deciding carried nothing the
        // machine had an opinion about; the client gets all of it
        if matches!(
            self.hand_over(
                round.tx,
                &round.buffered,
                &round.turn,
                round.rounds,
                round.hidden,
                &mut round.our_items
            )
            .await,
            HandOver::ClientGone
        ) {
            return RoundEnd::ClientGone;
        }
        RoundEnd::Finished {
            usage: round.usage,
            stop_reason: round.stop_reason,
        }
    }
}

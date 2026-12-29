//! The relay as a sequence of rounds, and the bounds on each.

use bytes::Bytes;
use futures_util::stream::BoxStream;
use kompressor_wire::ApiFamily;
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;

use super::emit::send_with_keepalive;
use super::ours::{ChatFilter, OurCalls, filter_our_chat_calls, note_our_item, scrub};
use super::pull::{held_too_long, intercepted_too_long};
use super::turn::StreamTurn;
use super::{ClientChunk, HandOver, Held, RoundEnd, StreamOutcome, StreamRelay};
use crate::failopen::Stage;
use crate::turn;

impl StreamRelay {
    /// Drive the relay to completion, writing the client's stream into `tx`.
    pub(crate) async fn run(
        mut self,
        first: reqwest::Response,
        tx: Sender<ClientChunk>,
    ) -> StreamOutcome {
        let mut stream: BoxStream<'static, reqwest::Result<Bytes>> = Box::pin(first.bytes_stream());
        let mut outcome = StreamOutcome::default();
        let base = crate::replay::message_count(self.outbound.json());
        // usage of the rounds the client never sees, folded into the usage
        // frame of the round it does
        let mut hidden = json!({});
        let mut total = json!({});
        let mut refusals = 0u32;

        loop {
            let intercept = self.retriever.is_some();
            let end = self
                .read_round(&mut stream, &tx, outcome.rounds, &hidden, intercept)
                .await;
            let (turn, usage) = match end {
                RoundEnd::ClientGone => {
                    outcome.client_gone = true;
                    break;
                }
                RoundEnd::Failed(detail) => {
                    outcome.error_detail = Some(detail);
                    outcome.upstream_error = true;
                    break;
                }
                RoundEnd::Finished { usage, stop_reason } => {
                    turn::add_usage(&mut total, &usage);
                    outcome.stop_reason = stop_reason;
                    break;
                }
                RoundEnd::Intercepted { turn, usage } => (turn, usage),
            };
            turn::add_usage(&mut total, &usage);

            if self.budget.is_spent() {
                refusals += 1;
                if refusals > crate::nonstream::MAX_REFUSAL_ROUNDS {
                    self.recovery_error(&tx, "retrieve_loop_not_terminating")
                        .await;
                    outcome.upstream_error = true;
                    break;
                }
            }
            match self.next_round(&turn, &tx).await {
                Some(next) => {
                    turn::add_usage(&mut hidden, &usage);
                    outcome.rounds += 1;
                    outcome.injected_tokens = self.budget.tokens;
                    stream = next;
                }
                None => {
                    if tx.is_closed() {
                        outcome.client_gone = true;
                    } else {
                        self.recovery_error(&tx, "retrieve_round_failed").await;
                        outcome.upstream_error = true;
                    }
                    break;
                }
            }
        }

        let carried = total.as_object().is_some_and(|usage| !usage.is_empty());
        outcome.usage = carried.then_some(total);
        if outcome.rounds > 0 && !outcome.client_gone && !outcome.upstream_error {
            outcome.exchange = crate::replay::appended(self.outbound.json(), base);
        }
        outcome
    }

    /// End a hidden recovery failure visibly, without inventing a successful answer.
    async fn recovery_error(&self, tx: &Sender<ClientChunk>, code: &str) {
        let message = "kompressor: could not complete the retrieval loop";
        let error = match self.family {
            ApiFamily::OpenAiChat => format!(
                "data: {}\n\n",
                json!({"error": {
                    "type": "kompressor_retrieve_loop", "code": code, "message": message
                }})
            ),
            ApiFamily::OpenAiResponses => format!(
                "event: error\ndata: {}\n\n",
                json!({
                    "type": "error", "code": code, "message": message
                })
            ),
            ApiFamily::AnthropicMessages => format!(
                "event: error\ndata: {}\n\n",
                json!({
                    "type": "error", "error": {"type": "api_error", "message": message, "code": code}
                })
            ),
        };
        let _ = tx.send(Ok(Bytes::from(error))).await;
    }

    /// Whether the relay has held the client waiting long enough to stop
    /// trying to decide.
    ///
    /// Buffering exists so a turn that turns out to be ours can be swallowed
    /// whole. It costs the client's patience: until the machine decides, the
    /// client sees nothing. The byte limit already bounds one side of that
    /// trade — an overflowing buffer relays rather than growing — and this
    /// bounds the other.
    ///
    /// It is needed because the heartbeat is not always enough. Keepalives are
    /// SSE *comments*, and a client is free to ignore comments when deciding
    /// whether a stream has gone idle; one real agent does exactly that, and
    /// gave up after five minutes having been sent thirty of them. Frames the
    /// client can actually see are the only thing guaranteed to reset its
    /// timer, so after this long the relay hands over what it has.
    ///
    /// **What it costs**: a round that flushes can no longer be intercepted, so
    /// a retrieve call arriving after the flush goes to the client, which did
    /// not declare the tool. That is the same trade the byte limit already
    /// makes, and it is the better one: losing one interception costs a
    /// retrieval, while losing the client costs the whole request, its tokens,
    /// and a retry.
    pub(super) fn over_deciding_limit(&self, charged: usize, held: usize) -> bool {
        charged > self.buffer_limit || self.over_ceiling(held)
    }

    /// The hard bound on what is really in memory, whatever it was charged.
    pub(super) fn over_ceiling(&self, held: usize) -> bool {
        self.hold_ceiling > 0 && held > self.hold_ceiling
    }

    pub(super) fn held_too_long(&self, since: std::time::Instant) -> bool {
        held_too_long(self.buffer_timeout, since.elapsed())
    }

    /// Execute the turn's retrievals and open the next upstream stream.
    ///
    /// `None` means the round could not be run and the caller must hand the
    /// buffered turn back to the client.
    async fn next_round(
        &mut self,
        turn: &StreamTurn,
        tx: &Sender<ClientChunk>,
    ) -> Option<BoxStream<'static, reqwest::Result<Bytes>>> {
        let retriever = self.retriever.as_ref()?;
        let calls = turn.calls();
        let spent = self.budget.is_spent();
        let mut results = Vec::with_capacity(calls.len());
        let mut tokens = 0u32;
        // Reserved per answer, as on the buffered path: the round is charged
        // after it is built, so without this one call could carry the request
        // past the configured ceiling before anything checked.
        let mut left = self.budget.remaining();
        for call in &calls {
            let (payload, cost) = if spent {
                retriever.refuse(call)
            } else {
                let measured = retriever.measure(call);
                let cost = measured.tokens();
                if cost > left {
                    tracing::warn!(
                        stage = "retrieve_round",
                        tokens = cost,
                        remaining = left,
                        "refusing a retrieval that would pass the per-request token budget"
                    );
                    retriever.refuse(call)
                } else {
                    retriever.commit(measured)
                }
            };
            left = left.saturating_sub(cost);
            tokens = tokens.saturating_add(cost);
            results.push((call.clone(), payload));
        }

        let synthetic = turn.as_response();
        let mut next = self.outbound.json().cloned()?;
        // The first response established the streaming format even if
        // the original request omitted the flag.
        next.as_object_mut()?
            .insert("stream".into(), Value::Bool(true));
        if !turn::append_round(self.family, &mut next, &synthetic, &results)
            || !self.outbound.set_json(next)
        {
            self.failopen
                .record(Stage::RetrieveRound, &"could not build the next round");
            return None;
        }
        self.budget.spend(tokens);

        let response = match send_with_keepalive(&self.outbound, tx, self.keepalive).await {
            Some(Ok(response)) => response,
            Some(Err(error)) => {
                self.failopen.record(Stage::RetrieveRound, &error);
                return None;
            }
            None => return None,
        };
        if !response.status().is_success() {
            self.failopen
                .record(Stage::RetrieveRound, &response.status());
            return None;
        }
        Some(Box::pin(response.bytes_stream()))
    }

    /// Whether interception has run past what a client will wait for.
    ///
    /// Same trade as the buffering bounds, made for the same reason. Holding is
    /// what interception *is*, so there is no version of this that costs
    /// nothing: past the bound the round cannot be intercepted any more and the
    /// retrieval does not happen. What it buys is that the failure is ours and
    /// takes ninety seconds, instead of the client's and taking five minutes,
    /// a full retry, and a second five minutes.
    pub(super) fn intercepted_too_long(
        &self,
        bytes: usize,
        held: usize,
        since: std::time::Instant,
        frames: usize,
    ) -> bool {
        let (over_bytes, over_time) = intercepted_too_long(
            self.intercept_limit,
            bytes,
            self.intercept_timeout,
            since.elapsed(),
        );
        let over_bytes = over_bytes || self.over_ceiling(held);
        if over_bytes || over_time {
            tracing::warn!(
                held_ms = since.elapsed().as_millis() as u64,
                frames,
                bytes,
                over_bytes,
                over_time,
                "giving up on intercepting this turn; the retrieve call will be dropped"
            );
        }
        over_bytes || over_time
    }

    /// Give the client frames the relay was holding, without our own call.
    ///
    /// The old behaviour was to replay the buffer byte for byte, on the
    /// reasoning that half a turn cannot be satisfied. That is right about the
    /// *client's* calls and wrong about ours: a `optscale_kompressor_retrieve` call the
    /// client never declared comes back "unsupported call", which is a wasted
    /// round trip and a model told its own tool does not exist. It happened on
    /// a measured run, on a turn that carried one call we could answer and one
    /// we then handed over anyway.
    ///
    /// So our call's frames are dropped, and the two frames that would still
    /// mention it — the Responses terminal frame, which repeats the whole
    /// output list, and whatever says the turn ended in a tool call — are
    /// rewritten. Returns false if the client has gone.
    pub(super) async fn hand_over(
        &self,
        tx: &Sender<ClientChunk>,
        held: &[Held],
        turn: &StreamTurn,
        rounds: u32,
        hidden: &Value,
        ours_seen: &mut OurCalls,
    ) -> HandOver {
        // No retriever, no call of ours. This request never offered the tool —
        // execution is the client's, or the client declares it itself — so a
        // call by that name in the held frames belongs to the client, exactly
        // as the passthrough branch of `read_round` already treats it. Without
        // this the frame opening the call was dropped, its arguments went out
        // orphaned and the stop reason was rewritten to say no tool was called.
        if self.retriever.is_none() {
            for h in held {
                if !self.emit(tx, &h.frame, rounds, hidden).await {
                    return HandOver::ClientGone;
                }
            }
            return HandOver::Sent { elided: false };
        }
        // Chat first, and before the `ours` question is even asked. `Held.call`
        // attributes a whole frame to ONE call, which a coalesced Chat delta
        // carrying both sides cannot be: with foreign-call precedence such a
        // frame is attributed to the client's call, so the `!ours` path below
        // would forward it verbatim — ours included. Filtering is per entry, so
        // it is the only thing that can split a frame like that.
        if self.family == ApiFamily::OpenAiChat {
            for h in held {
                let rewritten = match filter_our_chat_calls(&h.frame, ours_seen) {
                    ChatFilter::Dropped => continue,
                    ChatFilter::Rewritten(bytes) => Some(bytes),
                    ChatFilter::Untouched => None,
                };
                if !self
                    .emit_kept(tx, &h.frame, rewritten, ours_seen, rounds, hidden)
                    .await
                {
                    return HandOver::ClientGone;
                }
            }
            // Chat tracks endings per choice in the filter itself.
            return HandOver::Sent { elided: false };
        }
        let ours = held
            .iter()
            .any(|h| h.call.is_some_and(|slot| turn.is_ours(slot)));
        if !ours {
            for h in held {
                if !self.emit(tx, &h.frame, rounds, hidden).await {
                    return HandOver::ClientGone;
                }
            }
            return HandOver::Sent { elided: false };
        }
        // With another call still in the turn the client has something to
        // answer and the turn's ending is already correct; with none, a turn
        // that still says "I called a tool" leaves the client waiting for a
        // result it will never be asked for.
        let others_remain = turn.has_foreign_call();
        for h in held {
            if h.call.is_some_and(|slot| turn.is_ours(slot)) {
                // Remember the item this frame belonged to before dropping it.
                // The buffer is the only place these ids appear: an argument
                // delta names its item by id and nothing else, so a delta that
                // arrives after hand-over is unrecognisable unless the opening
                // frame was recorded here. Without this the client received the
                // arguments of a call whose opening frame it never saw.
                note_our_item(self.family, &h.frame, ours_seen);
                continue;
            }
            let rewritten = scrub(self.family, &h.frame, others_remain);
            if !self
                .emit_kept(tx, &h.frame, rewritten, ours_seen, rounds, hidden)
                .await
            {
                return HandOver::ClientGone;
            }
        }
        HandOver::Sent { elided: true }
    }
}

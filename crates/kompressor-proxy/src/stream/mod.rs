//! The streamed path: the relay state machine of §12.9.
//!
//! This is the case that gives the crate its shape. A server-side retrieve loop
//! that runs only on buffered responses is worse than no loop at all: every
//! `optscale_kompressor_retrieve` call on a streamed response reaches a client that never
//! declared the tool and comes back "unsupported call", while the elision it was
//! meant to undo stays elided. A compression mode whose recovery path works only
//! when the client happens not to be streaming is not a recovery path.
//!
//! The machine has three states:
//!
//! - **Buffering.** Read frames without forwarding any, until the stream says
//!   what kind of turn this is. Tool-call *names* arrive in the first frame of
//!   a call on all three families, so this window is normally a handful of
//!   frames; it costs time to first byte only on turns that actually retrieve.
//!   It is bounded by `proxy.stream_buffer_bytes`, and overflowing it means
//!   passthrough rather than unbounded memory.
//! - **Intercepting.** The turn is ours alone. Consume the rest of it, execute
//!   the retrievals, open the next upstream stream, and start over. The client
//!   has seen nothing of this round and never will — it asked for one
//!   completion. Keep-alive comments go out while this happens, or client SDK
//!   read timeouts fire on a round that takes longer than they expect a first
//!   byte to.
//! - **Passthrough.** Relay frames as bytes, rewriting nothing except a usage
//!   frame once a round has been hidden from the client's accounting.
//!
//! A turn that mixes our call with any other is replayed to the client
//! verbatim, from the buffer, exactly as it arrived: half a turn cannot be
//! satisfied, and a client that never saw the call it is expected to answer
//! cannot continue the conversation.

mod emit;
mod ours;
mod pull;
mod relay;
mod round;
mod turn;
mod turn_anthropic;
mod turn_chat;
mod turn_responses;
mod usage;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use kompressor_wire::ApiFamily;
use serde_json::Value;

use crate::failopen::FailOpen;
use crate::retrieve::{Budget, Retriever};
use crate::sse::SseFrame;
use crate::upstream::Outbound;

use self::turn::StreamTurn;

/// What a client-bound channel carries. The error type exists only because
/// `axum::body::Body::from_stream` wants a fallible stream; nothing produces
/// one.
pub(crate) type ClientChunk = Result<Bytes, std::io::Error>;

/// What the relay did, for the stats event the request records at the end.
#[derive(Debug, Default)]
pub(crate) struct StreamOutcome {
    pub(crate) rounds: u32,
    pub(crate) injected_tokens: u32,
    pub(crate) usage: Option<Value>,
    /// Why the model stopped, as the provider said in the round the client
    /// was given. Anthropic only; what decides whether to keep the
    /// conversation's cache warm.
    pub(crate) stop_reason: Option<String>,
    /// The client hung up before the stream finished.
    ///
    /// Recorded because the row is otherwise indistinguishable from a completed
    /// request: same status, same upstream, a plausible duration. An operator
    /// counting statuses would see a healthy 200 for a completion nobody ever
    /// received.
    ///
    /// Such a row usually carries **no usage**, and deliberately so. Usage
    /// arrives in the stream's final frame, and waiting for it means holding a
    /// connection open for a client that has gone — which is what hid this case
    /// in the first place. The provider bills either way; an abandoned row says
    /// the cost is unknown rather than guessing at it.
    pub(crate) client_gone: bool,
    pub(crate) upstream_error: bool,
    pub(crate) error_detail: Option<String>,
    /// What the loop appended to the request, when it ran a round and the
    /// client was given the final one whole: for `proxy.retrieve_replay`.
    pub(crate) exchange: Option<Vec<Value>>,
}

/// The state machine's configured environment.
pub(crate) struct StreamRelay {
    pub(crate) outbound: Outbound,
    pub(crate) family: ApiFamily,
    /// `None` once no further round may be intercepted: client-side execution,
    /// or a budget that has already been refused once.
    pub(crate) retriever: Option<Retriever>,
    pub(crate) budget: Budget,
    pub(crate) buffer_limit: usize,
    /// The bound on the bytes *really* held, in either held state.
    ///
    /// In a round that can intercept, `buffer_limit` and `intercept_limit`
    /// charge a reasoning frame only its text (`Signal::Reasoning`), so on
    /// their own they no longer bound memory on a turn that reasons at length. This does, at `proxy.max_body_bytes`:
    /// the most this proxy already accepts holding for one request. 0 disables.
    pub(crate) hold_ceiling: usize,
    /// How long the relay may hold frames back before giving up on deciding.
    ///
    /// The byte limit above bounds how *much* is held; this bounds how *long*.
    /// Both exist for the same reason and cost the same thing — see
    /// `should_stop_buffering`. `Duration::ZERO` disables it.
    pub(crate) buffer_timeout: Duration,
    /// How much may be held once the turn is known to be ours.
    ///
    /// `buffer_limit` bounds the *deciding* window and stops applying the
    /// moment the machine decides, which left interception with no bound at
    /// all: a turn that opened with a retrieve call and then kept generating
    /// held 2.5 MB across 9,392 frames for five full minutes, twice, until the
    /// client gave up and retried. Ten minutes of a seventeen-minute run.
    pub(crate) intercept_limit: usize,
    /// How long interception may run before the relay gives up on it.
    ///
    /// Deliberately shorter than any client's first-byte timeout. The two
    /// legitimate retrieve rounds measured on the same workload finished in
    /// fourteen seconds; a minute and a half is six times that and half of the
    /// five minutes the client waits.
    pub(crate) intercept_timeout: Duration,
    pub(crate) keepalive: Duration,
    /// How much content may be held while waiting to see whether a retrieve
    /// call follows it. `proxy.stream_content_grace_bytes`; 0 gives up at the
    /// first byte, which is what this did before.
    pub(crate) content_grace: usize,
    /// The client did not ask for usage; we did, to measure the saving.
    pub(crate) strip_usage: bool,
    pub(crate) failopen: Arc<FailOpen>,
    /// Log every frame, with what the machine made of it.
    ///
    /// `proxy.log.payloads`. Off by default because a frame carries model
    /// output verbatim — but when interception does not fire, the sequence of
    /// (frame kind → signal → state) is the whole of the evidence, and there
    /// is no way to reconstruct it after the fact.
    pub(crate) log_payloads: bool,
    /// Where to record the decision this relay makes about each frame, when
    /// `KOMPRESSOR_BODY_CAPTURE` names a file.
    ///
    /// The same file the request bodies go to, so a turn reads as one timeline:
    /// what we sent, then what came back and what the relay did about it.
    ///
    /// `log.payloads` already traces this at debug level and carries the same
    /// fields, but it is all-or-nothing -- it also logs retrieved fragments,
    /// which are tool output and can hold anything the command printed, so it
    /// is not something to leave on. This records the decision without the
    /// contents.
    pub(crate) capture: Option<std::path::PathBuf>,
}

/// What handing held frames to the client did.
enum HandOver {
    /// Arm terminal scrubbing only after removing a Responses or Anthropic
    /// call. Chat tracks removals and endings independently per choice.
    Sent {
        elided: bool,
    },
    ClientGone,
}

/// A frame the relay is holding, and the call it belongs to.
struct Held {
    frame: SseFrame,
    call: Option<usize>,
}

/// How one upstream stream ended.
enum RoundEnd {
    /// The client has the whole answer.
    Finished {
        usage: Value,
        stop_reason: Option<String>,
    },
    /// The turn was ours; here is what it asked for.
    Intercepted {
        turn: StreamTurn,
        usage: Value,
    },
    /// The client hung up. Nothing left to do for it.
    ClientGone,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Buffering,
    Intercepting,
    Passthrough,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod pull_tests;

#[cfg(test)]
mod hold_tests;

/// Taking our own call out of a turn the client is about to receive.
#[cfg(test)]
mod scrub_tests;

/// The bound that stops interception running past what a client will wait for.
#[cfg(test)]
mod intercept_bound_tests;

#[cfg(test)]
mod upstream_error_tests;

#[cfg(test)]
mod hold_deadline_tests;

#[cfg(test)]
mod completion_tests;

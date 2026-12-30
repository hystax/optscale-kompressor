//! The buffered path: forward, and run the retrieve loop over what comes back.
//!
//! The loop is an agent loop with three properties the client never sees:
//!
//! - **The base prompt never changes.** Each round appends the model's turn and
//!   our answers to it, so the provider's cached prefix still covers everything
//!   before the tail.
//! - **The intermediate rounds are hidden.** The client asked for one
//!   completion and gets one completion; it never asked for a tool it does not
//!   know about, and handing it one is how a client ends up reporting
//!   "unsupported call".
//! - **`usage` is the sum.** The client pays for every round, so it is told
//!   about every round. Reporting only the final round would make a
//!   three-round retrieval look like one cheap call, which is the accounting
//!   error that makes a retrieval loop look free when it is not.
//!
//! A failed recovery round returns an error; private tool calls never become
//! a successful client response.

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Value, json};

use kompressor_wire::ApiFamily;

use crate::failopen::{FailOpen, Stage};
use crate::retrieve::{Budget, Retriever};
use crate::turn::{self, ModelToolCall, Turn};
use crate::upstream::{BodyError, Outbound};

/// What the buffered path produced.
pub(crate) struct Relayed {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
    pub(crate) rounds: u32,
    pub(crate) injected_tokens: u32,
    /// The usage the client was shown, which is the summed usage.
    pub(crate) usage: Option<Value>,
    /// What the loop appended to the request, when it ran a round and the
    /// client was given an answer: for `proxy.retrieve_replay`.
    pub(crate) exchange: Option<Vec<Value>>,
}

/// Forward the request and, where the model asks for it, fetch fragments back.
///
/// `retriever` is `None` when the loop must not run at all — client-side
/// execution, a family with no walker, or a request that carries no handle.
pub(crate) async fn run(
    mut outbound: Outbound,
    response: reqwest::Response,
    family: Option<ApiFamily>,
    retriever: Option<&Retriever>,
    budget: Budget,
    failopen: &FailOpen,
    max_body: usize,
) -> Result<Relayed, BodyError> {
    let base = crate::replay::message_count(outbound.json());
    let mut relayed = rounds(
        &mut outbound,
        response,
        family,
        retriever,
        budget,
        failopen,
        max_body,
    )
    .await?;
    if relayed.rounds > 0 && relayed.status.is_success() {
        relayed.exchange = crate::replay::appended(outbound.json(), base);
    }
    Ok(relayed)
}

async fn rounds(
    outbound: &mut Outbound,
    mut response: reqwest::Response,
    family: Option<ApiFamily>,
    retriever: Option<&Retriever>,
    mut budget: Budget,
    failopen: &FailOpen,
    max_body: usize,
) -> Result<Relayed, BodyError> {
    let mut rounds = 0u32;
    let mut injected = 0u32;
    // usage of the rounds the client will never see
    let mut earlier_usage = json!({});
    // Deliberately not kept: the response of a round that is still running.
    //
    // A previous version held the last completed round and relayed it when a
    // later one failed, so the client got an answer rather than an error. But
    // the loop only continues past a round when that round asked to retrieve,
    // so the held body *always* contained a `optscale_kompressor_retrieve` call — a tool
    // the client never declared. Handing one over is the failure this design
    // exists to prevent: codex answers `unsupported call: optscale_kompressor_retrieve`,
    // then runs to its output cap building a huge argument string and the next
    // request 400s. It is why `stream_buffer_timeout` ships at 0.
    //
    // So a mid-loop failure is reported as the failure it is. The client sees a
    // provider-shaped error and retries; it does not see a turn it cannot act
    // on.
    //
    // The budget being spent is not an exception to that. An earlier version
    // relayed the round after a refusal whatever it contained, and a model that
    // answered the refusal by calling `optscale_kompressor_retrieve` again put the tool
    // straight into the client's hands — the very failure described above,
    // reached by a different door. Measured against codex: the router answers
    // `unsupported call: optscale_kompressor_retrieve` and the turn is wasted.
    //
    // So a refusal is answered like any other call, and the loop continues. A
    // model that ignores the refusal indefinitely cannot be allowed to spin, so
    // the refusals are counted and the request fails visibly once they run out.
    let mut refusals = 0u32;

    loop {
        let status = response.status();
        let headers = response.headers().clone();
        // Bounded like the request: a reply past `proxy.max_body_bytes` is an
        // error, never a truncated body relayed as complete.
        let body = crate::upstream::read_bounded(response, max_body)
            .await
            .inspect_err(|error| {
                if rounds > 0 {
                    failopen.record(Stage::RetrieveRound, error);
                }
            })?;

        let Some(family) = family else {
            return Ok(finish(status, headers, body, rounds, injected, None));
        };

        if !status.is_success() {
            if rounds > 0 {
                failopen.record(Stage::RetrieveRound, &status);
            }
            // The provider's own error, relayed as it arrived. Substituting an
            // earlier round would mean handing over that round's retrieve call.
            return Ok(finish(status, headers, body, rounds, injected, None));
        }

        let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
            // a success we cannot read is still a success; relay it
            return Ok(finish(status, headers, body, rounds, injected, None));
        };

        // Client-side execution and requests carrying no handle still come
        // through here, so that what the provider billed is recorded either
        // way; they simply never take a round.
        let Some(retriever) = retriever else {
            return Ok(complete(
                status,
                headers,
                body,
                parsed,
                &earlier_usage,
                rounds,
                injected,
            ));
        };

        let calls = match turn::classify(family, &parsed) {
            Turn::Retrieve(calls) => calls,
            answered => {
                let (body, parsed) = without_our_calls(family, answered, body, parsed);
                return Ok(complete(
                    status,
                    headers,
                    body,
                    parsed,
                    &earlier_usage,
                    rounds,
                    injected,
                ));
            }
        };

        let spent = budget.is_spent();
        if spent {
            refusals += 1;
            if refusals > MAX_REFUSAL_ROUNDS {
                // Not failopen.record, for the reason given at the other
                // 502 below: that counter means "forwarded the request as it
                // arrived" and says so in its log line. This answers an error.
                tracing::warn!(
                    stage = "retrieve_round",
                    "the model kept calling retrieve after the budget refused it; answering 502"
                );
                return Ok(refusals_exhausted(rounds, injected));
            }
        }
        let (results, round_tokens) = answer(retriever, &calls, spent, budget.remaining());

        if !ask_again(outbound, family, &parsed, &results) {
            // Deliberately NOT failopen.record: that counter means "forwarded
            // the request as it arrived", and logs exactly those words. This
            // path now answers 502 rather than handing over a response holding
            // a retrieve call the client cannot answer — the opposite of
            // failing open, and counting it there would make both the ledger
            // and its log line false.
            tracing::warn!(
                stage = "retrieve_round",
                "could not build the next retrieval round; answering 502"
            );
            return Ok(loop_error(
                rounds,
                injected,
                "retrieve_round_failed",
                "kompressor: could not build the next retrieval round",
            ));
        }

        if let Some(usage) = turn::usage_of(&parsed) {
            turn::add_usage(&mut earlier_usage, usage);
        }
        budget.spend(round_tokens);
        injected = injected.saturating_add(round_tokens);
        rounds += 1;
        response = outbound.send().await.map_err(|error| {
            failopen.record(Stage::RetrieveRound, &error);
            BodyError::from(error)
        })?;
    }
}

/// A final turn as the client may see it: one that calls a tool of the
/// client's own can hold a call of ours beside it, which is taken out.
fn without_our_calls(
    family: ApiFamily,
    kind: Turn,
    body: Bytes,
    mut parsed: Value,
) -> (Bytes, Value) {
    if matches!(kind, Turn::OtherTool) && turn::strip_retrieve_calls(family, &mut parsed) {
        (Bytes::from(parsed.to_string()), parsed)
    } else {
        (body, parsed)
    }
}

/// Answer one round's calls out of `remaining` tokens, or refuse them all when
/// the budget is `spent`. Returns the answers and what they cost.
fn answer(
    retriever: &Retriever,
    calls: &[ModelToolCall],
    spent: bool,
    remaining: u32,
) -> (Vec<(ModelToolCall, String)>, u32) {
    let mut results = Vec::with_capacity(calls.len());
    let mut round_tokens = 0u32;
    // The allowance is spent within the round, not after it. Each answer is
    // measured against what is left and refused when it does not fit, so a
    // single oversized fragment — or several ordinary ones — cannot carry
    // the request past the ceiling before anything checks.
    let mut left = remaining;
    for call in calls {
        let (payload, tokens) = if spent {
            retriever.refuse(call)
        } else {
            let measured = retriever.measure(call);
            let tokens = measured.tokens();
            if tokens > left {
                tracing::warn!(
                    stage = "retrieve_round",
                    tokens,
                    remaining = left,
                    "refusing a retrieval that would pass the per-request token budget"
                );
                retriever.refuse(call)
            } else {
                retriever.commit(measured)
            }
        };
        left = left.saturating_sub(tokens);
        round_tokens = round_tokens.saturating_add(tokens);
        results.push((call.clone(), payload));
    }
    (results, round_tokens)
}

/// Extend the request with a round and its answers. False when it cannot be.
fn ask_again(
    outbound: &mut Outbound,
    family: ApiFamily,
    parsed: &Value,
    results: &[(ModelToolCall, String)],
) -> bool {
    let mut next = outbound.json().cloned().unwrap_or(Value::Null);
    // A provider may have answered a streaming request with JSON.
    // Keep subsequent rounds in the format this loop can consume.
    if let Some(object) = next.as_object_mut()
        && object.get("stream").and_then(Value::as_bool) == Some(true)
    {
        object.remove("stream");
        object.remove("stream_options");
    }
    turn::append_round(family, &mut next, parsed, results) && outbound.set_json(next)
}

/// How many rounds of "no" the loop will send before giving up on the model
/// taking the hint. Two is enough for a model that misreads the first refusal
/// and few enough that a model ignoring them costs one extra round, not a
/// session.
pub(crate) const MAX_REFUSAL_ROUNDS: u32 = 2;

/// The answer when a model will not stop asking for fragments it cannot have.
///
/// Relaying its turn is not an option — it holds a call for a tool the client
/// never declared — so the request ends as a provider-shaped error the client
/// already knows how to retry.
fn refusals_exhausted(rounds: u32, injected: u32) -> Relayed {
    loop_error(
        rounds,
        injected,
        "retrieve_loop_not_terminating",
        "kompressor: the retrieval budget was spent and the model kept calling optscale_kompressor_retrieve after being told so",
    )
}

fn loop_error(rounds: u32, injected: u32, code: &str, message: &str) -> Relayed {
    let body = json!({"error": {
        "message": message, "type": "kompressor_retrieve_loop", "code": code,
    }});
    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Relayed {
        status: StatusCode::BAD_GATEWAY,
        headers,
        body: Bytes::from(body.to_string()),
        rounds,
        injected_tokens: injected,
        usage: None,
        exchange: None,
    }
}

/// Assemble the response the client sees, with the earlier rounds folded into
/// its usage.
///
/// A response nothing was added to is relayed as the exact bytes the provider
/// sent. Re-serializing it would be harmless in meaning and gratuitous in
/// practice: field order, spacing and any field we do not model would all move,
/// on every single request, to no purpose.
#[allow(clippy::too_many_arguments)]
fn complete(
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    mut parsed: Value,
    earlier_usage: &Value,
    rounds: u32,
    injected: u32,
) -> Relayed {
    if earlier_usage
        .as_object()
        .is_none_or(|usage| usage.is_empty())
    {
        let usage = turn::usage_of(&parsed).cloned();
        return finish(status, headers, body, rounds, injected, usage);
    }
    turn::merge_usage(&mut parsed, earlier_usage);
    let usage = turn::usage_of(&parsed).cloned();
    let rewritten = serde_json::to_vec(&parsed).map(Bytes::from).unwrap_or(body);
    finish(status, headers, rewritten, rounds, injected, usage)
}

fn finish(
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    rounds: u32,
    injected: u32,
    usage: Option<Value>,
) -> Relayed {
    Relayed {
        status,
        headers,
        body,
        rounds,
        injected_tokens: injected,
        usage,
        exchange: None,
    }
}

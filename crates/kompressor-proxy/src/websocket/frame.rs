//! What is done to one frame on its way through.

use kompressor_core::RequestInfo;
use kompressor_core::auth::Identity;
use kompressor_core::config::RetrieveTool;
use kompressor_engine::estimate_tokens;
use kompressor_engine::messages::PrefixCache;
use kompressor_engine::options::EngineOptionsPatch;
use kompressor_engine::refs::{RefId, refs_in};
use kompressor_stats::events::Surface;
use kompressor_wire::{ApiFamily, walker_for};
use serde_json::Value;
use std::sync::Mutex;

use super::handshake::PROVIDER;
use super::pump::Session;
use crate::ProxyState;
use crate::mode::ProxyMode;
use crate::piggyback::Piggyback;

/// One frame from the client, on its way upstream: compressed, or declined.
///
/// Two things can change it. Fragments the model asked back are appended, and
/// whatever is left is compressed. Either alone is reason enough to rewrite the
/// frame; with neither, the original bytes go out untouched.
///
/// Declining always means the same thing here as everywhere else in this crate:
/// forward what the client sent. Every early return below is a decline.
///
/// # Why this shape and not the HTTP one
///
/// The request is a whole JSON document in a single text frame — measured on a
/// live 16-payload codex sweep, where all 18 client frames were one complete
/// `response.create` each, with no incremental assembly to reassemble. That is
/// what makes this tractable at all, and it is why the walker can be handed the
/// frame directly: apart from the `type` field, a `response.create` *is* a
/// Responses body, so [`ApiFamily::OpenAiResponses`] walks it unchanged.
///
/// It is also worth compressing. In that capture, 95.5% of request bytes were
/// `input`, and inside it 85.7% of the whole request was `custom_tool_call_output`
/// — the payload class the engine is built for. The Claude Code case is the
/// mirror image, where 83% was tool *schemas* no walker can touch.
///
/// The retrieve tool is deliberately not injected. Over HTTP the proxy holds a
/// whole response, answers a `optscale_kompressor_retrieve` call and runs a second round
/// invisibly; over a websocket the turn is a live event stream, so answering one
/// means participating in the protocol. Injecting a tool this transport cannot
/// service would hand the model a call nobody answers — the defect already met
/// once on the HTTP path, deliberately not reintroduced here.
pub(super) async fn rewrite_frame(
    session: &Session,
    text: &str,
    request_id: &str,
    piggyback: &Mutex<Piggyback>,
) -> Option<String> {
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        tracing::debug!("websocket frame: not JSON");
        return None;
    };
    // The one frame shape this understands. Every other event on this socket —
    // cancellations, pings, whatever a future client adds — is relayed
    // untouched rather than guessed at.
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "response.create" {
        tracing::debug!(kind, "websocket frame: not a request, relaying untouched");
        return None;
    }

    // Three steps, and the order of all three is load-bearing.
    //
    // What the turn is about is read from the client's own text, before the
    // engine touches it, and weighed only against handles from *earlier*
    // frames. Read afterwards it would be weighed against handles minted on
    // this very frame, and a compressed log still carries the samples the
    // crusher kept — which have every word in common with the fragment behind
    // them, so the relay would restore what it had just elided, on the frame
    // that elided it.
    //
    // The append comes last for the opposite reason. A fragment put in before
    // the engine runs is content the engine weighs up, and on a frame with
    // enough else in it, elides straight back out under a fresh handle: the
    // span minted around the wrapper text is not the one `keep_inline`
    // protects. Appending afterwards cannot be undone and costs nothing — the
    // client does not know about the item and never sends it back, so it
    // crosses the wire exactly once.
    note_what_the_turn_asks_for(session, &value, piggyback);
    let compressed = compress_value(
        &session.state,
        &session.identity,
        session.mode,
        &mut value,
        request_id,
        &session.provider,
        piggyback,
    )
    .await;
    let restored = restore_fragments(session, &mut value, request_id, piggyback);

    if restored == 0 && !compressed {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// Queue anything this turn reads as being about a fragment already elided.
///
/// The second of the two signals. Naming the handle is the first and the exact
/// one; this covers the model that describes what it wants instead — the same
/// two-words-in-common test the HTTP side uses to decide what to keep inline.
///
/// Must run against the client's own text, before the engine rewrites it.
fn note_what_the_turn_asks_for(session: &Session, value: &Value, piggyback: &Mutex<Piggyback>) {
    if session
        .state
        .core
        .config_for(Some(PROVIDER))
        .proxy
        .retrieve_tool
        == RetrieveTool::Never
    {
        return;
    }
    let mut held = piggyback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let outstanding = held.outstanding();
    if outstanding.is_empty() {
        return;
    }
    let query = newest_turn_text(value);
    let Some(query) = crate::handler::QueryWords::new(&query) else {
        return;
    };
    for id in outstanding {
        // `peek`, not `retrieve`: reading a fragment to decide whether the
        // model wants it is not the model asking, and must not look like use to
        // the retention clock or like a retrieval to the statistics.
        let Some(fragment) = session.state.core.peek(&session.identity, &id) else {
            continue;
        };
        if query.matches(&fragment) {
            held.also_wants(id);
        }
    }
}

/// Append the fragments this connection owes the model.
///
/// Returns how many were appended. Nothing is appended twice, and a fragment
/// the store can no longer produce is dropped rather than announced: the model
/// asked for text, and a note saying the text is gone is worse than silence.
fn restore_fragments(
    session: &Session,
    value: &mut Value,
    request_id: &str,
    piggyback: &Mutex<Piggyback>,
) -> usize {
    let config = session.state.core.config_for(Some(PROVIDER));
    // The operator's switch for the HTTP retrieve tool governs here too. There
    // is no second knob for a second transport: "do not give elided content
    // back to the model" is one decision, however it is carried out.
    if config.proxy.retrieve_tool == RetrieveTool::Never {
        return 0;
    }

    let due = piggyback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take_pending();
    if due.is_empty() {
        return 0;
    }

    let model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let budget = config.proxy.retrieve_max_tokens_per_request;
    let mut body = String::new();
    let mut restored = 0usize;
    let mut refused = 0usize;
    for id in due {
        // Priced before it is fetched, so a fragment the budget cannot afford
        // never files a retrieval event for content the model does not receive.
        // `peek` is the read that does not count as the model asking.
        let Some(preview) = session.state.core.peek(&session.identity, &id) else {
            continue;
        };
        // Priced with the unauthored role, as `retrieval_events.returned_tokens`
        // is. The estimator scales authored prose by 0.775, and a fragment is
        // elided tool output — a command printed it, nobody wrote it — so the
        // prose discount is wrong twice over: wrong about the content, and
        // wrong against the number the budget is checked by afterwards. Priced
        // as "developer" the budget admitted 20,844 tokens against a limit of
        // 16,384 on a measured sweep, which is 16,384 / 0.775 almost exactly.
        let cost = estimate_tokens(&preview, "");
        let affordable = piggyback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .may_spend(cost, budget);
        if !affordable {
            refused += 1;
            // Filed per handle, and outside the lock the answer was read under.
            // The warning below says how many were withheld and the operator
            // cannot act on a count alone: tuning the budget means knowing
            // which fragments it keeps turning away, and only a row carries
            // the handle.
            session.state.core.record_refusal(
                &session.identity,
                &id.to_string(),
                &RequestInfo {
                    request_id,
                    api_family: Some(ApiFamily::OpenAiResponses.as_str()),
                    model: model.as_deref(),
                    provider: Some(&session.provider),
                },
                Surface::Proxy,
            );
            continue;
        }
        let got = session.state.core.retrieve(
            &session.identity,
            &id.to_string(),
            None,
            &RequestInfo {
                request_id,
                api_family: Some(ApiFamily::OpenAiResponses.as_str()),
                model: model.as_deref(),
                provider: Some(&session.provider),
            },
            Surface::Proxy,
        );
        let Some(content) = got.content else {
            tracing::debug!(handle = %id, expired = got.expired, "nothing to restore");
            continue;
        };
        piggyback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spend(estimate_tokens(&content, ""));
        body.push_str(&format!("\n[ref:{id}]\n{content}\n"));
        restored += 1;
    }
    if refused > 0 {
        // Said out loud. A fragment withheld looks exactly like one the model
        // never asked for, and the difference is the whole reason the budget
        // exists — an operator tuning it has to be able to see it bind.
        tracing::warn!(
            request_id = %request_id,
            refused,
            budget,
            spent = piggyback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .spent(),
            "withheld fragments: this connection has spent its retrieval budget"
        );
    }
    if restored == 0 {
        return 0;
    }

    let Some(input) = value.get_mut("input").and_then(Value::as_array_mut) else {
        tracing::debug!("websocket frame: no input array to restore into");
        return 0;
    };
    input.push(serde_json::json!({
        "type": "message",
        "role": "developer",
        "content": [{
            "type": "input_text",
            "text": format!(
                "<kompressor_restored>\nContent below was elided from earlier \
                 context and replaced with a handle. You referred to the \
                 handle, so the original is restored here verbatim — this is \
                 the text itself, not a summary of it.\n{body}\
                 </kompressor_restored>"
            ),
        }],
    }));
    tracing::info!(
        request_id = %request_id,
        restored,
        "restored elided fragments into a websocket request frame"
    );
    restored
}

/// The newest turn in a `response.create` — its last input item.
///
/// The last item, not all of them, and not the raw frame. Two reasons, both
/// measured on a real session. The frame itself is no use: its first one is
/// 67 KB of which 46 KB is the `additional_tools` tree, so only the keys that
/// carry conversation are descended into. And the whole of `input` is no use
/// either: the second frame of that session holds 10,754 characters of text,
/// nearly all standing developer instructions, against 196 for the turn alone.
/// Weighed against that much prose almost any fragment shares two words with
/// the "query", and everything elided looks wanted. The newest item is the new
/// thing being said, which is the same thing the HTTP side reads.
pub(super) fn newest_turn_text(value: &Value) -> String {
    fn collect(value: &Value, into: &mut String) {
        match value {
            Value::String(text) => {
                into.push_str(text);
                into.push(' ');
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, into)),
            Value::Object(fields) => {
                for (key, field) in fields {
                    if matches!(key.as_str(), "text" | "content" | "output" | "input") {
                        collect(field, into);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    if let Some(newest) = value
        .get("input")
        .and_then(Value::as_array)
        .and_then(|items| items.last())
    {
        collect(newest, &mut out);
    }
    out
}

/// Feed one upstream frame to the connection's state, if it carries model text.
///
/// The model's own output is the only place a request for an elided fragment
/// can appear on this transport, and it arrives as deltas: `delta` on both
/// `response.output_text.delta` and `response.custom_tool_call_input.delta`.
pub(super) fn observe_upstream(text: &str, piggyback: &Mutex<Piggyback>) {
    // A cheap gate before parsing. 471 frames crossed in the session this was
    // written against, and all but a handful carry no model text at all.
    if !text.contains(".delta\"") {
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return;
    };
    if !value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.ends_with(".delta"))
    {
        return;
    }
    let Some(delta) = value.get("delta").and_then(Value::as_str) else {
        return;
    };
    piggyback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .saw_output(delta);
}

async fn compress_value(
    state: &ProxyState,
    identity: &Identity,
    mode: ProxyMode,
    value: &mut Value,
    request_id: &str,
    provider: &str,
    piggyback: &Mutex<Piggyback>,
) -> bool {
    let config = state.core.config_for(Some(PROVIDER));
    let proxy = &config.proxy;
    // Every decline says why. The failure mode of this whole path is silence —
    // a frame that is not compressed looks exactly like one that had nothing to
    // compress — so the reason is logged rather than inferred.
    if mode.is_off() || !proxy.enabled {
        tracing::debug!(mode = mode.as_str(), "websocket frame: compression is off");
        return false;
    }

    let family = ApiFamily::OpenAiResponses;
    // Walked and dropped before the engine runs: the walker is a boxed trait
    // object that is not `Send`, and holding one across the compression await
    // would make this future unspawnable.
    let Some(mut walk) = walker_for(family).walk(value) else {
        tracing::debug!("websocket frame: the walker did not recognise the shape");
        return false;
    };
    let model = walk.model.clone();

    let before = crate::handler::compressible_tokens(&walk);
    if before < proxy.min_tokens {
        tracing::debug!(
            tokens = before,
            min_tokens = proxy.min_tokens,
            "websocket frame: below proxy.min_tokens"
        );
        return false;
    }

    let options = state.core.options_for_provider(
        identity,
        Some(PROVIDER),
        Some(&EngineOptionsPatch {
            mode: mode.engine_mode(),
            enable_stale_read: (!proxy.stale_read).then_some(false),
            ..Default::default()
        }),
    );
    let messages = std::mem::take(&mut walk.messages);
    // Taken before the await, not inside the call: a lock guard born in an
    // argument list lives to the end of the statement, and that statement
    // suspends. Holding it across the await makes the whole relay future
    // non-`Send` and unspawnable.
    let served = piggyback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .served();
    let Some((messages, saved)) = crate::handler::compress_with_deadline(
        state,
        identity,
        messages,
        walk.frozen_message_count,
        // Warm, because this path tracks no prefix at all: it compresses one
        // frame and keeps no cross-turn state. The two mistakes do not cost the
        // same — guessing cold rewrites a live prefix and the provider re-reads
        // everything after the first changed byte at full price, while guessing
        // warm only leaves a saving unclaimed.
        PrefixCache::Warm,
        &options,
        request_id,
        family,
        model.as_deref(),
        provider,
        // What this connection has already handed back. Eliding it again would
        // undo the restore on the very next frame, and the model would be left
        // chasing the same handle round the loop.
        served.clone(),
        // Not a cost decision here, so it is not priced like one. On the HTTP
        // path a refused promotion costs a retrieve round and the model asks
        // again; on this one there is no tool to ask with, so re-eliding a
        // fragment already handed back destroys it. `u32::MAX` demands clears
        // any break the engine can weigh.
        served.into_iter().map(|id| (id, u32::MAX)).collect(),
        // Irrelevant here, since the demands above clear any bar — but the
        // measured rate is the honest value to pass, not a placeholder that
        // would start lying the day the exemption above is reconsidered.
        state.prefixes.cache_hit_per_mille(),
        // Unpriced for the same reason: the demands above clear any bar.
        0,
        None,
        // No conversation on this transport, so nothing to pin against. The
        // `u32::MAX` demands above already make every promotion here permanent.
        None,
        proxy.compress_timeout,
    )
    .await
    else {
        return false;
    };
    walk.messages = messages;

    let rewritten = kompressor_wire::apply_walk(value, &walk);
    let after = crate::handler::compressible_tokens(&walk);
    // Same guard the HTTP path keeps: the engine checks per slot, and the total
    // is checked here, because a frame that grew is one we should never have
    // touched.
    if rewritten == 0 || after >= before {
        tracing::debug!(
            rewritten,
            before,
            after,
            "websocket frame: nothing was removed"
        );
        return false;
    }

    // Remember the handles just put in front of the model. This is the whole
    // basis for answering one back later: a handle the relay did not create is
    // not a question it can answer.
    let elided: Vec<RefId> = walk
        .messages
        .iter()
        .flat_map(|message| refs_in(&message.content.joined_text()))
        .collect();
    let handles = elided.len();
    piggyback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_elided(elided);

    tracing::info!(
        request_id = %request_id,
        tokens_saved = saved,
        handles,
        "compressed a websocket request frame"
    );
    true
}

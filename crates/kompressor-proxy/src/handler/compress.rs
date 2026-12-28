//! Compression under a deadline, and with a read ledger.

use std::time::Duration;

use kompressor_core::RequestInfo;
use kompressor_core::auth::Identity;
use kompressor_engine::estimate_tokens;
use kompressor_engine::messages::{CompressStats, Message, PrefixCache};
use kompressor_engine::read_lifecycle::{ReadDecision, ReadPolicy};
use kompressor_engine::refs::RefId;
use kompressor_stats::events::Surface;
use kompressor_wire::{ApiFamily, Walk};
use serde_json::Value;

use crate::ProxyState;
use crate::failopen::Stage;

/// Run the engine off the runtime, with a deadline.
///
/// A timeout, a panic and an error are one case: the original body is what gets
/// forwarded. The blocking task is left to finish on its own — it cannot be
/// cancelled, and abandoning it is cheaper than making every request wait for a
/// pathological payload.
/// The prompt a request carries outside its messages — system prompt,
/// instructions, tool schemas — in estimated tokens.
///
/// Every retrieve round re-sends it, so the engine prices a round with it. On
/// Claude Code it is ~13,600 tokens before the first message, and leaving it out
/// made a 23,000-token prompt read as 9,347: a fragment fetched in three
/// consecutive requests was refused twice for a rewrite it would have repaid.
pub(super) fn outside_tokens(body: &Value) -> u32 {
    ["system", "instructions", "tools"]
        .iter()
        .filter_map(|key| body.get(*key))
        .filter(|value| !value.is_null())
        .map(|value| estimate_tokens(&value.to_string(), "system"))
        .fold(0, u32::saturating_add)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn compress_with_deadline(
    state: &ProxyState,
    identity: &Identity,
    messages: Vec<Message>,
    frozen_message_count: usize,
    prefix_cache: PrefixCache,
    options: &kompressor_engine::EngineOptions,
    request_id: &str,
    family: ApiFamily,
    model: Option<&str>,
    provider: &str,
    keep_inline: Vec<RefId>,
    fetches: Vec<(RefId, u32)>,
    cache_hit_per_mille: u32,
    outside_tokens: u32,
    cache_pricing: Option<kompressor_engine::messages::CachePricing>,
    conversation: Option<u64>,
    timeout: Duration,
) -> Option<(Vec<Message>, u32)> {
    compress_with_ledger(
        state,
        identity,
        messages,
        frozen_message_count,
        prefix_cache,
        options,
        request_id,
        family,
        model,
        provider,
        keep_inline,
        fetches,
        cache_hit_per_mille,
        outside_tokens,
        cache_pricing,
        conversation,
        timeout,
        None,
    )
    .await
    .map(|(messages, saved, _)| (messages, saved))
}

async fn admitted(
    state: &ProxyState,
    deadline: tokio::time::Instant,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    // Admission. Without it every request spawned its own blocking task, and
    // a timed-out task is not cancelled: a burst of large histories queued
    // and ran without limit, each holding a full copy of its messages after
    // its caller had already fallen open. The permit is shared with the API
    // and MCP surfaces, and saturation is a fail-open like any other: the
    // request goes upstream as it arrived. (F2.)
    match tokio::time::timeout_at(deadline, state.core.engine_slots().clone().acquire_owned()).await
    {
        Ok(Ok(permit)) => Some(permit),
        Ok(Err(closed)) => {
            state.failopen.record(Stage::Admission, &closed);
            None
        }
        Err(_) => {
            state.failopen.record(
                Stage::Admission,
                &"every engine permit was busy until the compression deadline",
            );
            None
        }
    }
}

/// [`compress_with_deadline`], with the conversation's read ledger: what has
/// been decided about its file reads, and what this run may decide. Also
/// returns the decisions the run acted on. See [`crate::recompact`].
#[allow(clippy::too_many_arguments)]
pub(super) async fn compress_with_ledger(
    state: &ProxyState,
    identity: &Identity,
    messages: Vec<Message>,
    frozen_message_count: usize,
    // Whether the provider is still serving that prefix from cache. Decided by
    // the caller from what the provider reported last time; see `prefixcache`.
    prefix_cache: PrefixCache,
    options: &kompressor_engine::EngineOptions,
    request_id: &str,
    family: ApiFamily,
    model: Option<&str>,
    // The upstream mount's name, which is what a report means by "provider":
    // the thing the operator named in their own configuration, and stable
    // across the hosts one mount can send to.
    provider: &str,
    // Handles this conversation has already fetched back; the engine keeps
    // their content inline instead of eliding it again.
    keep_inline: Vec<RefId>,
    fetches: Vec<(RefId, u32)>,
    cache_hit_per_mille: u32,
    // What the provider bills outside the messages; see `outside_tokens`.
    outside_tokens: u32,
    // The provider's prices for a promotion; `None` prices it from the rate.
    cache_pricing: Option<kompressor_engine::messages::CachePricing>,
    // Which conversation to pin a promotion against. `None` for a transport
    // with no conversation of its own, which then keeps nothing pinned.
    conversation: Option<u64>,
    timeout: Duration,
    ledger: Option<(
        std::collections::BTreeMap<u64, ReadDecision>,
        Option<ReadPolicy>,
    )>,
) -> Option<(Vec<Message>, u32, Vec<(u64, ReadDecision)>)> {
    // Everything below shares one deadline: waiting for a permit, waiting
    // for a blocking thread, computing, and retaining in the store. The
    // timeout used to cover the computation alone, after which `publish` ran
    // its SQLite write on this async worker — a store behind its 5-second busy
    // timeout then held the worker, the unrelated streams sharing it, and the
    // very timers meant to bound it. (2026-11-11 review, F1.)
    let began = tokio::time::Instant::now();
    let deadline = began + timeout;

    // Sized before the messages move into the task, which keeps them if the
    // deadline wins.
    let unread = CompressStats::timed_out(&messages, options.mode);
    let request = RequestInfo {
        request_id,
        api_family: Some(family.as_str()),
        model,
        provider: Some(provider),
    };
    let record_timeout = || {
        let waited = began.elapsed();
        state
            .core
            .record_timed_out(identity, &unread, &request, Surface::Proxy, waited);
    };

    let Some(permit) = admitted(state, deadline).await else {
        if tokio::time::Instant::now() >= deadline {
            record_timeout();
        }
        return None;
    };

    // Compute and retain. A `spawn_blocking` task cannot be cancelled, so when
    // the deadline below wins this one still runs to completion. What it can
    // leave behind is bounded to fragments in the store that no forwarded
    // request names — content-addressed, re-used or expired like any other.
    // The saving, the optimization event and the promotion state are filed
    // only after the race is decided, by `file` below, so an abandoned result
    // still records nothing: it filed savings for an output never forwarded
    // and promoted handles that rewrote later prompts before that split. What
    // is filed for it is that it timed out (`record_timeout`).
    let core = state.core.clone();
    let (task_identity, task_options) = (identity.clone(), options.clone());
    let task_request_id = request_id.to_string();
    let work = move || {
        // Held until the work ends, not until the caller stops waiting.
        let _permit = permit;
        // A blocking pool with every thread busy can start this long after it
        // was submitted. Nobody is waiting for it any more; do nothing.
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let mut messages = messages;
        let computed = core.compress_only(
            &mut messages,
            &task_options,
            frozen_message_count,
            "",
            prefix_cache,
            &keep_inline,
            &fetches,
            cache_hit_per_mille,
            outside_tokens,
            cache_pricing,
            ledger.as_ref().map(
                |(decided, decide)| kompressor_engine::messages::ReadLedger {
                    decided,
                    decide: *decide,
                },
            ),
        );
        let retained = core.retain(&task_identity, computed, &task_request_id, &task_options);
        Some((messages, retained))
    };

    match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(Some((mut messages, retained)))) => {
            // The commit point: nothing a timeout discarded reaches the stats
            // or the promotion state. Filing does not block.
            let outcome = state.core.file(
                identity,
                &mut messages,
                retained,
                &request,
                options,
                Surface::Proxy,
            );
            pin_decisions(state, conversation, &outcome.stats);
            let saved = outcome
                .stats
                .tokens_in
                .saturating_sub(outcome.stats.tokens_out);
            Some((messages, saved, outcome.stats.read_decisions))
        }
        // Queued past the deadline: the closure declined to start. A deadline
        // that ran out is a timeout wherever it ran out, so it is counted with
        // the others; `admission` is kept for a permit that never came free.
        Ok(Ok(None)) => {
            record_timeout();
            gave_up(
                state,
                &"the compression deadline passed before the engine task started",
            )
        }
        // a panicked engine is a fail-open, not a 500: the invariant is that
        // compression subtracts tokens, never availability
        Ok(Err(error)) => gave_up(state, &error),
        Err(elapsed) => {
            record_timeout();
            gave_up(state, &elapsed)
        }
    }
}

/// Keep what a forwarded turn decided, for every later turn to repeat.
fn pin_decisions(state: &ProxyState, conversation: Option<u64>, stats: &CompressStats) {
    // Pinned before anything else can re-decide it. The rewrite this
    // promotion paid for is spent; weighing it again next turn, against a bar
    // that will have moved, is how a promoted fragment gets re-elided and
    // loses the prefix a second time.
    state
        .prefixes
        .record_inlined(conversation, &stats.kept_inline_refs);
    // Likewise the net-cost gate's first decisions: replayed on every later
    // turn, so the message's bytes never follow the prompt.
    state
        .prefixes
        .record_gate_pins(conversation, &stats.gate_pins);
}

/// Count a compression that came to nothing; the request goes out as it arrived.
fn gave_up<T>(state: &ProxyState, why: &dyn std::fmt::Display) -> Option<T> {
    state.failopen.record(Stage::Compress, why);
    None
}

/// Σ estimate_tokens over the slots the engine is allowed to touch.
pub(crate) fn compressible_tokens(walk: &Walk) -> u32 {
    walk.origins
        .iter()
        .filter(|origin| !origin.protected)
        .map(|origin| {
            let role = walk
                .messages
                .get(origin.message)
                .map(|message| message.role.as_str())
                .unwrap_or("");
            let text = walk.current_text(origin).unwrap_or(&origin.original);
            estimate_tokens(text, role)
        })
        .fold(0u32, |total, tokens| total.saturating_add(tokens))
}

//! Where a request stands against the conversation's cached prefix.

use std::time::Duration;

use bytes::Bytes;
use http::HeaderMap;
use kompressor_core::auth::Identity;
use kompressor_core::config::{ColdRecompact, FrozenPrefix, RetrieveExecution};
use kompressor_engine::messages::{Message, PrefixCache};
use kompressor_engine::read_lifecycle::{Maturity, ReadPolicy};
use kompressor_stats::events::Event;
use kompressor_wire::{ApiFamily, walker_for};
use serde_json::Value;

use super::{Identified, Prepared};
use crate::{ProxyState, prefixcache};

/// Whether a discard would cost more than the rewrite it throws away.
///
/// Discarding forwards the client's ORIGINAL bytes, so the provider caches
/// those. A later turn that compresses the same messages then sends different
/// bytes and the prefix misses from there on — the flip is raw-to-compressed,
/// and it happens exactly because a discard cached raw bytes for messages a
/// later turn will rewrite.
///
/// So the guard stays in force until there is a cached prefix to lose, and is
/// suppressed after. Before anything is cached a discard is free. After, a
/// body that came out slightly larger costs a few hundred tokens once, while a
/// missed prefix costs the re-read of everything following the first changed
/// byte.
pub(super) fn discard_would_break_the_prefix(state: &ProxyState, fingerprint: Option<u64>) -> bool {
    fingerprint.is_some_and(|key| state.prefixes.has_been_cached(key))
}

/// Say that a rewrite was thrown away, so the row it already wrote stops
/// claiming a saving.
///
/// The optimization event is emitted by the engine call; the decision to keep
/// the body happens afterwards, here. Rather than reorder that — the event is
/// shared by every surface and only the proxy can discard — the row is amended.
/// Events are processed in order by one writer thread, so the row is always
/// there by the time this arrives.
pub(super) fn record_discard(state: &ProxyState, identity: &Identity, request_id: &str) {
    state.core.stats().send(Event::Discarded {
        tenant: identity.tenant.as_str().to_string(),
        request_id: request_id.to_string(),
    });
}

/// Charge this request's saving with the exchanges spliced into it. The engine
/// credits the elision on every turn and never sees the splice, and a replay
/// files no retrieval, so without this the net would count the fragment as
/// saved on every turn that in fact carried it.
pub(super) fn record_replay(
    state: &ProxyState,
    identity: &Identity,
    request_id: &str,
    size: crate::replay::Size,
) {
    if size.tokens == 0 {
        return;
    }
    state.core.stats().send(Event::Replayed {
        tenant: identity.tenant.as_str().to_string(),
        request_id: request_id.to_string(),
        tokens: size.tokens,
        chars: size.chars,
    });
}

#[allow(clippy::too_many_arguments)]
/// The conversation this request belongs to, for the prefix-cache tracker —
/// and, while the body is open, the watermark that says how far its cache had
/// reached before this proxy wrote anything.
///
/// Walks the body a second time rather than reaching into `rewrite`:
/// that function has ten ways to decline and the identity has to survive all
/// of them, so computing it alongside is simpler than threading it through.
/// The walk is the cheap half of the pipeline and this only runs where the
/// engine would have run anyway.
///
/// The watermark has to be filed from here for the same reason, and learning
/// that cost a debugging round: the very first turn of a conversation is
/// usually the one that declines — everything frozen, nothing to compress —
/// so a watermark recorded inside `rewrite` was never recorded on the
/// turn that defines it. Turn two then filed its own, much higher marker count
/// as the watermark and the floor never fell. Measured: `marker=3 frozen=3`
/// where it should have read `frozen=1`.
/// The text of a conversation's opening messages, for the identity chain.
///
/// Everything, in order, capped inside
/// [`prefixcache::identity_chain_in_scope`] — not a chosen few. Choosing was
/// the bug: an agent harness opens every conversation
/// with the same preamble, so the first message, and then the first message
/// plus the first `user` message, both named the CLIENT rather than the
/// conversation. Measured on a 20-task run, 637 requests fell into five keys,
/// and the same five keys came back on a later run with different tasks.
///
/// The whole opening list does discriminate — two tasks differ somewhere in
/// it — and it stays stable because a later turn APPENDS, so the opening it
/// was first seen with is still its opening. Resolving that into an identity
/// is [`PrefixTracker::identify`]'s job. The chain is also scoped to the
/// authenticated tenant, configured upstream, API family and request model so
/// identical text across those boundaries cannot share tracker state.
pub(super) fn conversation_opening(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| message.content.joined_text())
        .collect()
}

/// Whether `proxy.retrieve_replay` applies: on, for Anthropic Messages, with
/// the loop run here. Client-side execution has no hidden round to replay.
fn replays(proxy: &kompressor_core::config::ProxyConfig, family: ApiFamily) -> bool {
    proxy.retrieve_replay
        && family == ApiFamily::AnthropicMessages
        && proxy.retrieve_execution == RetrieveExecution::Server
}

pub(super) fn prefix_identity(
    state: &ProxyState,
    identity: &Identity,
    family: Option<ApiFamily>,
    body: &Bytes,
    provider: &str,
    request_headers: &HeaderMap,
) -> Option<Identified> {
    // Identified with compression off too. The control arm of a comparison has
    // to be observed the way the treated arm is: without a conversation its
    // rows filed no conversation, its cache-read drops went untracked — an
    // off run reported zero cache loss over 992 requests — and `cache_ttl =
    // "adaptive"` could never switch there. Reading the body is all this does;
    // what is forwarded is decided elsewhere.
    let family = family?;
    let value: Value = serde_json::from_slice(body).ok()?;
    let walk = walker_for(family).walk(&value)?;
    let opening = conversation_opening(&walk.messages);
    let refs: Vec<&str> = opening.iter().map(String::as_str).collect();
    let scope = [
        identity.tenant.as_str(),
        provider,
        family.as_str(),
        walk.model.as_deref().unwrap_or(""),
    ];
    let chain = prefixcache::identity_chain_in_scope(&refs, &scope);
    // Everything up to and including the first user message: enough to tell
    // conversations apart where their first ask differs, and — because a
    // conversation's first request already carries it — the same on that
    // request as on every later one. A fixed count of messages is not: a
    // request of one message has no second to hash until the next turn.
    let first_ask = walk
        .messages
        .iter()
        .position(|message| message.role.eq_ignore_ascii_case("user"))
        .unwrap_or(0);
    let opening_key = *chain.get(first_ask.min(chain.len().checked_sub(1)?))?;
    let fingerprint = state.prefixes.identify(&chain)?;
    let tool_names = value
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .map(|tool| crate::drift::tool_name(tool).to_string())
                .collect()
        })
        .unwrap_or_default();
    let messages = value
        .get("messages")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    // Read before anything below touches the conversation's entry, and with
    // the message count `cold_turn` will ask `predicted_cold` about.
    let idle = state
        .prefixes
        .idle(fingerprint, messages)
        .map(|(idle, was_warm, continues)| crate::drift::Idle {
            idle_ms: u64::try_from(idle.as_millis()).unwrap_or(u64::MAX),
            was_warm,
            continues,
            opened_with: state.prefixes.opened_with(fingerprint),
        });
    let mut incoming = crate::drift::Segments::sized(
        &value,
        body.len() as u64,
        family,
        request_headers,
        state.drift.previous_messages(fingerprint),
    );
    // Only where it will be reported: the scan reads every byte of the
    // instructions and tool descriptions.
    if state.drift.opening_is_news(fingerprint, &incoming) {
        incoming.scan_volatile(&value, family);
    }
    let text_bytes = opening.iter().map(|text| text.len() as u64).sum();
    let proxy = &state.core.config_for(Some(family.provider())).proxy;
    let reads = kompressor_engine::messages::read_opportunity(
        &walk.messages,
        &ReadPolicy {
            superseded: true,
            matured: Some(Maturity {
                quiesce_turns: proxy.matured_quiesce_turns,
                max_hold_turns: proxy.matured_max_hold_turns,
                min_bytes: proxy.matured_min_bytes,
            }),
        },
    );
    // The same history with the model left out, so that a conversation the
    // client moves to another model is recognised as one this proxy carried;
    // see `PrefixTracker::floor_for`.
    let lineage =
        prefixcache::lineage_key(&refs, identity.tenant.as_str(), provider, family.as_str());
    // Recorded whatever the setting says, so that turning `frozen_prefix` on
    // mid-session finds a watermark describing what the client established
    // rather than whatever this turn happens to mark.
    state.prefixes.floor_for(
        fingerprint,
        walk.frozen_message_count,
        lineage,
        walk.model.as_deref().unwrap_or(""),
    );
    // Asked of the client's own messages: the anchors are in its numbering,
    // and its bytes are what the next turn will carry again.
    let replaying = replays(proxy, family);
    let client_messages = value
        .get("messages")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let replay = if replaying {
        state.replay.plan(fingerprint, client_messages)
    } else {
        crate::replay::Plan::default()
    };
    let replay_anchor = replaying
        .then(|| crate::replay::anchor_for(fingerprint, client_messages))
        .flatten();
    Some(Identified {
        replay,
        replay_anchor,
        fingerprint,
        messages,
        incoming,
        text_bytes,
        idle,
        tool_names,
        opening: opening_key,
        family,
        reads,
    })
}

/// Compare what goes upstream with the conversation's previous request, and
/// put the observation on `prepared` for the statistics row.
///
/// Last in `prepare`, after every rewrite it makes, so the outgoing side is
/// what the provider is sent. Parsing the outgoing body is the only cost that
/// is not already paid, and a body forwarded as it arrived skips it.
pub(super) fn observe_prefix(
    state: &ProxyState,
    family: Option<ApiFamily>,
    request_headers: &HeaderMap,
    // The beta header as it goes upstream, when it is not the client's.
    sent_headers: Option<&HeaderMap>,
    original: &Bytes,
    identified: &Identified,
    prepared: &mut Prepared,
) {
    let Some(family) = family else { return };
    // The outgoing chain is marked where the previous request's *outgoing*
    // body ended, which differs from the client's count once replayed retrieve
    // rounds have been spliced in.
    let mark = state
        .drift
        .previous_outgoing_messages(identified.fingerprint);
    let parsed;
    let outgoing = if prepared.body == *original {
        None
    } else {
        let value = match prepared.json.as_ref() {
            Some(value) => Some(value),
            None => {
                parsed = serde_json::from_slice::<Value>(&prepared.body).ok();
                parsed.as_ref()
            }
        };
        let sent_bytes = prepared.body.len() as u64;
        value.map(|value| {
            crate::drift::Segments::sized(value, sent_bytes, family, request_headers, mark)
        })
    };
    // The body may be the client's own while the header is not.
    let outgoing = match sent_headers {
        Some(sent) => Some(
            outgoing
                .as_ref()
                .unwrap_or(&identified.incoming)
                .with_beta(sent),
        ),
        None => outgoing,
    };
    let outgoing = outgoing.as_ref().unwrap_or(&identified.incoming);
    let compared = state.drift.observe(
        identified.fingerprint,
        &identified.incoming,
        outgoing,
        prepared.ticket,
    );
    let mut observation = crate::drift::observation(
        family,
        &identified.incoming,
        outgoing,
        compared,
        identified.text_bytes,
        identified.idle,
    );
    observation.reasoning_elided_bytes =
        u32::try_from(prepared.reasoning_elided_bytes).unwrap_or(u32::MAX);
    let clamp = |bytes: u64| u32::try_from(bytes).unwrap_or(u32::MAX);
    observation.tools_compactable_bytes = clamp(prepared.tools_compactable_bytes as u64);
    observation.stale_read_bytes = clamp(identified.reads.stale);
    observation.superseded_read_bytes = clamp(identified.reads.superseded);
    observation.quiet_read_bytes = clamp(identified.reads.matured);
    observation.tools_compacted_bytes =
        u32::try_from(prepared.tools_compacted_bytes).unwrap_or(u32::MAX);
    if let Some((kind, held)) = prepared.recompacted {
        observation.recompacted = Some(kind.as_str().to_string());
        observation.ledger_reads = u32::try_from(held).unwrap_or(u32::MAX);
    }
    prepared.observation = Some(observation);
}

/// Whether this request finds its conversation's provider cache gone, and
/// how that is known, under `proxy.cold_recompact`. See [`crate::recompact`].
///
/// `None` with the setting off, under any freeze but `first_seen` — lowering
/// the freeze for good is what makes a recompaction hold on later turns — and
/// for every request of a conversation whose cache is, as far as can be told,
/// alive.
///
/// A turn found cold is reserved for this request before it is returned: the
/// check that no recompaction is under way and the claim on the next one are
/// made under one lock, so two requests arriving together cannot both decide.
pub(super) fn cold_turn(
    state: &ProxyState,
    family: Option<ApiFamily>,
    found: &Identified,
    ticket: u64,
) -> Option<(crate::recompact::Cold, crate::recompact::Reservation)> {
    let kind = cold_kind(state, family, found)?;
    let reservation = state.recompact.reserve(found.fingerprint, ticket)?;
    Some((kind, reservation))
}

/// How this request's conversation is known to be cold, if it is.
fn cold_kind(
    state: &ProxyState,
    family: Option<ApiFamily>,
    found: &Identified,
) -> Option<crate::recompact::Cold> {
    use crate::recompact::Cold;
    let proxy = &state.core.config_for(family.map(ApiFamily::provider)).proxy;
    if proxy.cold_recompact == ColdRecompact::Off || proxy.frozen_prefix != FrozenPrefix::FirstSeen
    {
        return None;
    }
    // A recompaction is being prepared, or the last one has not been answered
    // yet: whatever the tracker holds describes the prefix before it. See
    // `Recompact::unsettled`. Asked again, under the lock, by `reserve`.
    if state.recompact.unsettled(found.fingerprint) {
        return None;
    }
    // The provider's own answer first: evidence, where the rest is inference.
    if state.prefixes.state(found.fingerprint) == PrefixCache::Cold {
        return Some(Cold::Observed);
    }
    if proxy.cold_recompact != ColdRecompact::Predicted
        || family != Some(ApiFamily::AnthropicMessages)
        || !state.recompact.predicting()
    {
        return None;
    }
    // The lifetime the conversation's last request asked for. Unknown when
    // this process has not seen one, and then nothing is predicted.
    let lifetime = match state.drift.previous_one_hour(found.fingerprint)? {
        true => Duration::from_secs(3_600),
        false => Duration::from_secs(300),
    };
    state
        .prefixes
        .predicted_cold(
            found.fingerprint,
            found.messages,
            lifetime + proxy.cold_recompact_margin,
        )
        .then_some(Cold::Predicted)
}

/// Let the engine reach the messages `first_seen` says the provider has not
/// cached yet, cache breakpoint or not.
///
/// The floor moves `frozen` below the client's marker, but on Anthropic the
/// marker protects at three levels — the frozen count, the message's
/// `cache_control` flag and the slot — and lowering the count alone left the
/// other two holding. Claude Code marks its final message, so every new message
/// went out whole on the turn it arrived and was compressed on the next, once
/// the marker had moved on: a rewrite of bytes the provider had just cached.
/// One turn of that costs the newest entry; a run of them — a `Monitor` watch
/// delivering an event a turn — leaves every later entry holding a version of
/// some message that no longer goes out, so the read stays pinned to the last
/// entry before the run until the provider's 20-block lookback cannot reach it.
/// Measured on the 89-task run of 2026-10-30 (`14-37-11`): schemelike read
/// 62,020 tokens on twelve consecutive turns while writing 265 to 1,470, then
/// 13,687 and wrote 49,938; across the run 134,355 tokens were re-written one
/// turn after they were cached, and the off-mode control re-wrote none.
///
/// Compressed on arrival, a message is cached in the form every later turn
/// sends, so nothing is rewritten. Only `WhileCached` protection lifts: a
/// signature or a citation still pins its block.
pub(super) fn thaw_the_uncached_tail(walk: &mut kompressor_wire::Walk, frozen: usize) {
    use kompressor_engine::messages::{MessageContent, Protection};
    for message in walk.messages.iter_mut().skip(frozen) {
        message.meta.cache_control = false;
        if let MessageContent::Blocks(slots) = &mut message.content {
            for slot in slots
                .iter_mut()
                .filter(|slot| slot.protection == Protection::WhileCached)
            {
                slot.protected = false;
            }
        }
    }
    let messages = &walk.messages;
    for origin in walk.origins.iter_mut().filter(|o| o.message >= frozen) {
        let lifted = match messages.get(origin.message).map(|m| &m.content) {
            Some(MessageContent::Blocks(slots)) => slots
                .get(origin.slot)
                .is_some_and(|slot| slot.protection == Protection::WhileCached),
            _ => false,
        };
        if lifted {
            origin.protected = false;
        }
    }
}

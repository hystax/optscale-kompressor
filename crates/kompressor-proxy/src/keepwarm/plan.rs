//! Whether a request leaves a keep-warm ping behind, and on what schedule.

use std::time::Instant;

use bytes::Bytes;
use kompressor_wire::ApiFamily;
use serde_json::Value;

use super::ping::{Ping, PingContext};
use super::returns::{Odds, WaitKind};
use super::timer::Schedule;
use super::wait::{Wait, client_background_wait};
use crate::ProxyState;
use crate::handler::Prepared;

/// The keep-warm ping this request would leave behind, if its conversation is
/// one to keep warm. Whether it is armed is decided when the response ends,
/// on how the model stopped. See the module documentation.
pub(crate) fn keep_warm_for(
    state: &ProxyState,
    family: Option<ApiFamily>,
    prepared: &Prepared,
    client: &Bytes,
    context: PingContext<'_>,
) -> Option<KeepWarmPlan> {
    if family != Some(ApiFamily::AnthropicMessages) || prepared.one_hour {
        return None;
    }
    let proxy = &state.core.config_for(Some("anthropic")).proxy;
    if !proxy.cache_keep_warm {
        return None;
    }
    let conversation = prepared.prefix?;
    let parsed;
    let sent = match prepared.json.as_ref() {
        Some(value) => value,
        None => {
            parsed = serde_json::from_slice::<Value>(&prepared.body).ok()?;
            &parsed
        }
    };
    // A request with no marker wrote nothing to the cache, so a ping would
    // read nothing either: the whole prompt again at full price, with no later
    // read to pay it back.
    if !crate::cachettl::marks_cache(sent) {
        return None;
    }
    // Nor one whose markers all ask for an hour already, which is the
    // client's doing where `prepared.one_hour` is ours.
    if !crate::cachettl::marks_five_minutes(sent) {
        return None;
    }
    let mut ping = Ping::for_request(
        sent,
        prepared.model.clone(),
        conversation,
        proxy.cache_keep_warm_zero_tokens
            && !state
                .keepwarm
                .zero_refused(context.upstream, Instant::now()),
        context,
    )?;
    // In the client's own numbering, which is what `cancel` compares it with.
    // The body sent can hold replayed retrieve exchanges, two messages each,
    // and counted from it the client's next request looked shorter than the
    // one being pinged and never stopped the pings.
    if let Some(messages) = prepared.messages {
        ping.messages = messages;
    }
    // Read from what the client sent, not what compression made of it: see
    // `client_background_wait`. Parsed again only when the two differ.
    let rewritten = (prepared.body != *client).then_some(client.as_ref());
    // A lapse is written again at the price the next request asks for, and
    // under `adaptive` that request is the one that moves to an hour.
    let odds = proxy.cache_keep_warm_learned_stop.then(|| {
        let prices = crate::prefixcache::CachePrices::for_model(
            ApiFamily::AnthropicMessages,
            prepared.model.as_deref(),
            proxy.cache_ttl == kompressor_core::config::CacheTtl::Adaptive,
        );
        Odds {
            read_ppm: prices.read_ppm,
            write_ppm: prices.write_ppm,
        }
    });
    let background = (proxy.cache_keep_warm_background_pings > 0)
        .then(|| client_background_wait(rewritten, sent))
        .flatten()
        .map(|wait| Schedule {
            // The client comes back when a wake fires, whatever other waits
            // did, so one due at a known time is pinged to it.
            kind: (!matches!(wait, Wait::Wake(Some(_)))).then_some(WaitKind::Background),
            odds,
            interval: proxy.cache_keep_warm_interval,
            max_pings: wait.max_pings(
                proxy.cache_keep_warm_interval,
                wait.cap(
                    proxy.cache_keep_warm_background_pings,
                    proxy.cache_keep_warm_max_pings,
                ),
            ),
        });
    Some(KeepWarmPlan {
        state: state.clone(),
        ping,
        schedule: Schedule {
            interval: proxy.cache_keep_warm_interval,
            max_pings: proxy.cache_keep_warm_max_pings,
            kind: Some(WaitKind::Tool),
            odds,
        },
        background,
    })
}

/// A ping ready to arm, held by the `Recorder` until the response ends.
pub(crate) struct KeepWarmPlan {
    pub(crate) state: ProxyState,
    pub(crate) ping: Ping,
    pub(crate) schedule: Schedule,
    /// The schedule for an `end_turn` while a background task runs, or `None`
    /// when there is no such task (or that case is turned off).
    pub(crate) background: Option<Schedule>,
}

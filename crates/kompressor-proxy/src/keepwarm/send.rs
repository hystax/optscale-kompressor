//! Sending one ping, and reading what it found.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use kompressor_stats::events::{Event, ProxyRequestEvent};
use serde_json::Value;

use super::ping::{Ping, PingBudget};
use crate::{ProxyState, headers};

/// How long one ping may take before it is abandoned. Generous for one output
/// token at most, and well inside the interval, so a slow ping cannot overlap the next.
const PING_TIMEOUT: Duration = Duration::from_secs(60);

/// The most of a ping's reply that is read. A ping asks for one token at most, so its
/// reply is a few hundred bytes; anything near this is not an answer to it.
const PING_BODY_LIMIT: usize = 1024 * 1024;

/// What one ping found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The provider served the prefix from cache, so it is good for another
    /// interval.
    Warm,
    /// Anything else: an error, a refusal, or a prefix that had already gone.
    Stop,
}

/// Send `ping` once, or twice when the provider's edge refused the first.
async fn post(
    state: &ProxyState,
    ping: &Ping,
    headers: &HeaderMap,
) -> Result<reqwest::Response, reqwest::Error> {
    let post = |lease: &crate::client::Lease| {
        lease
            .client
            .post(&ping.url)
            .headers(headers.clone())
            .body(ping.body.clone())
            .timeout(PING_TIMEOUT)
            .send()
    };
    // A ping refused by the provider's edge on a connection the network has
    // left behind goes again on a new one, as a request would: refused, it
    // would end keep-warm for this conversation. The edge refused it before
    // the API saw it, so only the second is billed.
    let lease = state.upstream.get();
    let response = post(&lease).await?;
    let path = ping
        .url
        .parse::<http::Uri>()
        .map(|uri| uri.path().to_string())
        .unwrap_or_default();
    match crate::upstream::after_edge_refusal(&state.upstream, &lease, response, &path).await? {
        crate::upstream::EdgeRefusal::Relay(response) => Ok(response),
        crate::upstream::EdgeRefusal::Retry(fresh) => post(&fresh).await,
    }
}

/// Send one ping and file it.
pub(super) async fn send(state: &ProxyState, ping: &mut Ping, sent: u32) -> Outcome {
    let request_id = format!("{}.keepwarm{sent}", ping.request_id);
    let mut headers = ping.headers.clone();
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        headers.insert(http::HeaderName::from_static(headers::REQUEST_ID), value);
    }
    let time_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let slot = Instant::now();
    // Another conversation may have found out since this one was armed.
    if ping.budget == PingBudget::Zero && state.keepwarm.zero_refused(&ping.upstream, slot) {
        ping.fall_back_to_one();
    }
    let mut began = slot;
    let mut result = post(state, ping, &headers).await;
    // Refused for its budget, the ping goes again for one token now, not at the
    // next interval: the entry is one interval old, and would lapse before it.
    // Only a 400 says that. Any other failure is a ping that failed, and only
    // the ping that decided the slot is filed: this one was never billed.
    if ping.budget == PingBudget::Zero
        && result
            .as_ref()
            .is_ok_and(|response| response.status() == http::StatusCode::BAD_REQUEST)
    {
        ping.fall_back_to_one();
        began = Instant::now();
        result = post(state, ping, &headers).await;
        // Refused again, it was not the budget the upstream objected to, and
        // the other conversations there have learned nothing.
        if !result
            .as_ref()
            .is_ok_and(|response| response.status() == http::StatusCode::BAD_REQUEST)
        {
            state.keepwarm.refuse_zero(&ping.upstream, began);
        }
    }
    let waited = began.elapsed();

    let mut event = ProxyRequestEvent {
        prefix: None,
        context: None,
        timing: None,
        time_ms,
        tenant: ping.tenant.clone(),
        request_id,
        api_family: kompressor_wire::ApiFamily::AnthropicMessages
            .as_str()
            .to_string(),
        model: ping.model.clone(),
        upstream: ping.upstream.clone(),
        status: None,
        stream: false,
        strip_usage: false,
        prompt_tokens: None,
        completion_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        shadow_prompt_tokens: None,
        conversation: Some(format!("{:016x}", ping.conversation)),
        retrieve_rounds: 0,
        retrieve_tokens_injected: 0,
        upstream_ms: Some(waited.as_secs_f64() * 1000.0),
        total_ms: None,
        error: None,
        keep_warm: true,
    };
    let outcome = match result {
        Err(error) => {
            event.error = Some(error.to_string());
            Outcome::Stop
        }
        Ok(response) => {
            let status = response.status();
            event.status = Some(status.as_u16());
            // A body that fails to arrive is recorded as the failure it is.
            // Read as empty, it looked like a ping that read no cache: the
            // conversation stopped being kept warm with nothing saying why.
            let body = match crate::upstream::read_bounded(response, PING_BODY_LIMIT).await {
                Ok(body) => body,
                Err(error) => {
                    event.error = Some(match error {
                        crate::upstream::BodyError::TooLarge { limit } => format!(
                            "keep-warm reply body: exceeds the fixed 1 MiB ping limit ({limit} bytes)"
                        ),
                        crate::upstream::BodyError::Transport(error) => {
                            format!("keep-warm reply body: {error}")
                        }
                    });
                    Bytes::new()
                }
            };
            let usage = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|value| value.get("usage").cloned());
            if let Some(usage) = &usage {
                let count = |key: &str| usage.get(key).and_then(Value::as_u64).map(|n| n as u32);
                event.prompt_tokens = count("input_tokens");
                event.completion_tokens = count("output_tokens");
                event.cache_read_tokens = count("cache_read_input_tokens");
                event.cache_write_tokens = count("cache_creation_input_tokens");
                event.cache_write_1h_tokens = usage
                    .pointer("/cache_creation/ephemeral_1h_input_tokens")
                    .and_then(Value::as_u64)
                    .map(|n| n as u32);
            }
            if event.error.is_some() {
                tracing::warn!(
                    conversation = format!("{:016x}", ping.conversation),
                    error = event.error.as_deref().unwrap_or_default(),
                    "a keep-warm reply could not be read; this conversation is no longer kept warm"
                );
                Outcome::Stop
            } else if !status.is_success() {
                // Said once per conversation, at the ping that ends it: a
                // provider that refuses the ping for some request shape would
                // otherwise turn this off without a word.
                tracing::warn!(
                    status = status.as_u16(),
                    max_tokens = ping.budget.max_tokens(),
                    conversation = format!("{:016x}", ping.conversation),
                    "a keep-warm ping was refused; this conversation is no longer kept warm"
                );
                event.error = Some(format!("keep-warm ping refused with {status}"));
                Outcome::Stop
            } else if event.cache_read_tokens.unwrap_or(0) == 0 {
                Outcome::Stop
            } else {
                // The prefix was read just now, so a pause the adaptive TTL
                // would otherwise see is not one.
                state.prefixes.kept_warm(ping.conversation);
                Outcome::Warm
            }
        }
    };
    event.total_ms = Some(slot.elapsed().as_secs_f64() * 1000.0);
    // Beside the bodies, when those are being captured: a replay of the file
    // has no other way to know which pauses this run bridged.
    crate::bodycapture::record_ping(
        &crate::bodycapture::path(),
        &event.request_id,
        event.status,
        event.cache_read_tokens,
    );
    state.core.stats().send(Event::ProxyRequest(event));
    outcome
}

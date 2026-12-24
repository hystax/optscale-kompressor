//! The request a ping sends.

use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use serde_json::{Map, Value, json};

/// How many output tokens a ping asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PingBudget {
    /// None. The provider reads the prompt, refreshes the cache entry and
    /// returns at once with no content.
    Zero,
    /// One, where zero is refused: a request shape the provider rejects it
    /// for, or an upstream that does not know it.
    One,
}

impl PingBudget {
    pub(crate) fn max_tokens(self) -> u32 {
        match self {
            PingBudget::Zero => 0,
            PingBudget::One => 1,
        }
    }
}

/// The budget for a ping that repeats `sent`, or `None` when no cheap ping
/// exists for it. `zero_allowed` is false when the configuration, or an
/// upstream that recently refused a zero-token ping, rules zero out.
///
/// The provider rejects `max_tokens: 0` beside structured output, beside a
/// `tool_choice` that forces a call, and beside `stream: true`, which no ping
/// carries. `compaction` is refused too according to the SDK reference, though
/// not to the prompt-caching guide, so it is treated as refused.
pub(super) fn ping_budget(sent: &Value, zero_allowed: bool) -> Option<PingBudget> {
    if thinking_has_budget(sent) {
        return None;
    }
    let set = |pointer: &str| sent.pointer(pointer).is_some_and(|value| !value.is_null());
    let forces_a_tool = matches!(
        sent.pointer("/tool_choice/type").and_then(Value::as_str),
        Some("tool" | "any")
    );
    // `output_format` is the name structured output had in its beta.
    let refused_at_zero = set("/output_config/format")
        || set("/output_format")
        || set("/compaction")
        || forces_a_tool;
    Some(if zero_allowed && !refused_at_zero {
        PingBudget::Zero
    } else {
        PingBudget::One
    })
}

/// Where a ping goes and whom it is filed under: what it takes from the
/// request it repeats, beside the body.
#[derive(Clone, Copy)]
pub(crate) struct PingContext<'a> {
    pub(crate) url: &'a str,
    pub(crate) upstream_headers: &'a HeaderMap,
    pub(crate) request_id: &'a str,
    pub(crate) tenant: &'a str,
    pub(crate) upstream: &'a str,
}

/// Everything needed to repeat one request as a ping.
pub(crate) struct Ping {
    pub(crate) url: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
    /// What `body` asks for.
    pub(crate) budget: PingBudget,
    pub(crate) request_id: String,
    pub(crate) tenant: String,
    pub(crate) model: Option<String>,
    pub(crate) upstream: String,
    pub(crate) conversation: u64,
    /// Messages in the request this pings, as the client counts them, which a
    /// later request must reach to be this conversation coming back.
    pub(crate) messages: usize,
}

impl Ping {
    /// The ping for the request that sent `body` upstream, or `None` when no
    /// cheap ping exists for it.
    ///
    /// The body is the one the provider cached — what this proxy sent, not
    /// what the client did — and every field that shapes the prompt is kept as
    /// it was. Only `max_tokens` and `stream` change, and neither is part of
    /// the cache key.
    pub(crate) fn for_request(
        sent: &Value,
        model: Option<String>,
        conversation: u64,
        zero_allowed: bool,
        context: PingContext<'_>,
    ) -> Option<Ping> {
        let messages = sent
            .get("messages")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let body = sent.as_object()?.clone();
        let budget = ping_budget(sent, zero_allowed)?;
        let body = body_for(body, budget)?;

        let mut headers = context.upstream_headers.clone();
        // The body is re-serialized here and goes out plain, whatever coding
        // the client's arrived in; `reqwest` sets the length.
        headers.remove(http::header::CONTENT_ENCODING);
        headers.remove(http::header::CONTENT_LENGTH);
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("application/json"),
        );
        Some(Ping {
            url: context.url.to_string(),
            headers,
            body,
            budget,
            request_id: context.request_id.to_string(),
            tenant: context.tenant.to_string(),
            model,
            upstream: context.upstream.to_string(),
            conversation,
            messages,
        })
    }

    /// Ask for one token from here on. The body is rebuilt from the one held
    /// and replaces it, so a timer never holds two copies of a prompt.
    pub(super) fn fall_back_to_one(&mut self) {
        if self.budget == PingBudget::One {
            return;
        }
        if let Ok(body) = serde_json::from_slice::<Map<String, Value>>(&self.body)
            && let Some(body) = body_for(body, PingBudget::One)
        {
            self.body = body;
            self.budget = PingBudget::One;
        }
    }
}

/// `body` as a ping asking for `budget`.
fn body_for(mut body: Map<String, Value>, budget: PingBudget) -> Option<Bytes> {
    body.insert("max_tokens".to_string(), json!(budget.max_tokens()));
    body.insert("stream".to_string(), json!(false));
    serde_json::to_vec(&Value::Object(body))
        .ok()
        .map(Bytes::from)
}

/// `thinking` with a token budget, which `max_tokens` must exceed. The two
/// tests coincide on every request seen so far; the provider's documentation
/// names the type, and the field is what the constraint is about.
fn thinking_has_budget(body: &Value) -> bool {
    body.pointer("/thinking/budget_tokens").is_some()
        || body.pointer("/thinking/type").and_then(Value::as_str) == Some("enabled")
}

#[cfg(test)]
#[path = "ping_tests.rs"]
mod tests;

//! Answering a `optscale_kompressor_retrieve` call, and the budget that bounds doing so.
//!
//! Every answer here is content the model pays for again on the next round, and
//! the round after that re-sends it along with everything else. A loop with no
//! ceiling can re-inject far more than the compression ever removed — measured
//! at roughly 67K tokens re-injected against 7K saved, on one request — so the
//! ceiling is not a safety valve, it is part of the feature.
//!
//! The other rule is that a miss is a miss. A handle that does not resolve is
//! answered with an instruction to regenerate the content, never with something
//! plausible: a model that fills the gap from memory produces an answer that
//! looks identical to a correct one and is not.

use std::sync::Arc;

use serde_json::{Value, json};

use kompressor_core::auth::Identity;
use kompressor_core::retrieve::{RangeParse, RetrieveRange, Retrieved};
use kompressor_core::{AppCore, RequestInfo};
use kompressor_engine::estimate_tokens;
use kompressor_engine::refs::RefId;
use kompressor_stats::events::Surface;

use crate::tool::arguments_object;
use crate::turn::ModelToolCall;

/// What the loop has spent so far, and what it may spend.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Rounds already run.
    pub rounds: u32,
    /// Tokens already handed back to the model.
    pub tokens: u32,
    max_rounds: u32,
    max_tokens: u32,
}

impl Budget {
    pub fn new(max_rounds: u32, max_tokens: u32) -> Budget {
        Budget {
            rounds: 0,
            tokens: 0,
            max_rounds,
            max_tokens,
        }
    }

    /// Whether the next call must be refused.
    pub fn is_spent(&self) -> bool {
        self.rounds >= self.max_rounds || self.tokens >= self.max_tokens
    }

    /// Tokens still available to answer with.
    ///
    /// The loop charges a whole round after building it, so the ceiling used to
    /// bound only the *next* round: one call could return a fragment many times
    /// the configured allowance and the request went upstream carrying it.
    /// Measured with `retrieve_max_tokens_per_request = 1`, a single round
    /// injected 12,999 tokens and succeeded. Answers are now reserved against
    /// this before they are added to the next request.
    pub fn remaining(&self) -> u32 {
        self.max_tokens.saturating_sub(self.tokens)
    }

    /// Record a round's cost.
    pub fn spend(&mut self, tokens: u32) {
        self.rounds += 1;
        self.tokens = self.tokens.saturating_add(tokens);
    }
}

/// One answer, built and measured but not yet filed. Holds the read it was
/// built from, so filing records what was delivered.
pub struct Measured {
    text: String,
    tokens: u32,
    filing: Option<Filing>,
    began: std::time::Instant,
}

impl Measured {
    /// What the next round would cost in tokens.
    pub fn tokens(&self) -> u32 {
        self.tokens
    }
}

/// The store read behind an answer, to be filed once the budget accepts it.
struct Filing {
    handle: String,
    result: Retrieved,
    status: Option<RangeParse>,
}

/// Runs retrieve calls for one request.
pub struct Retriever {
    core: Arc<AppCore>,
    identity: Identity,
    request_id: String,
    api_family: String,
    model: Option<String>,
    /// Where a hit is filed, so the engine stops eliding what was fetched.
    prefixes: Arc<crate::prefixcache::PrefixTracker>,
    /// The conversation this request belongs to. `None` when the request
    /// carries no identity, in which case a hit is served and not remembered:
    /// there is nothing to remember it against.
    conversation: Option<u64>,
    timing: Option<Arc<std::sync::Mutex<kompressor_stats::context::ProxyTiming>>>,
}

impl Retriever {
    pub fn new(
        core: Arc<AppCore>,
        identity: Identity,
        request_id: String,
        api_family: String,
        model: Option<String>,
        prefixes: Arc<crate::prefixcache::PrefixTracker>,
        conversation: Option<u64>,
    ) -> Retriever {
        Retriever {
            core,
            identity,
            request_id,
            api_family,
            model,
            prefixes,
            conversation,
            timing: None,
        }
    }

    pub(crate) fn with_timing(
        mut self,
        timing: Arc<std::sync::Mutex<kompressor_stats::context::ProxyTiming>>,
    ) -> Self {
        self.timing = Some(timing);
        self
    }
    fn measured(&self, began: std::time::Instant) {
        if let Some(t) = &self.timing {
            t.lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_retrieval(began.elapsed().as_secs_f64() * 1000.0);
        }
    }

    /// Answer one call, returning the tool-result payload and what it costs the
    /// next round in tokens. Measures and files in one step, for a caller with
    /// no budget to consult first.
    pub fn answer(&self, call: &ModelToolCall) -> (String, u32) {
        let measured = self.measure(call);
        self.commit(measured)
    }

    /// Build the answer to one call and what it costs the next round, without
    /// filing anything: no success, no retention refresh, no promotion demand.
    /// The fragment is read once, here; the budget decides on the returned
    /// cost. An accepted answer is then passed to [`Retriever::commit`], which
    /// files the very read that was measured. A rejected one is filed by
    /// [`Retriever::refuse`] instead, so it never reads as a delivered retrieval.
    pub fn measure(&self, call: &ModelToolCall) -> Measured {
        let began = std::time::Instant::now();
        let mut filing = None;
        let payload = self.result_for(call, &mut filing);
        let text = payload.to_string();
        let tokens = estimate_tokens(&text, "tool");
        Measured {
            text,
            tokens,
            filing,
            began,
        }
    }

    /// File the retrieval of an answer the budget accepted: the retrieval
    /// itself, retention refresh, and promotion demand, all from the read that
    /// `measure` made. Returns what the model is sent and what it costs.
    pub fn commit(&self, measured: Measured) -> (String, u32) {
        let Measured {
            text,
            tokens,
            filing,
            began,
        } = measured;
        if let Some(filing) = filing {
            self.core.file_retrieval(
                &self.identity,
                &filing.handle,
                &filing.result,
                &self.request_info(),
                Surface::Proxy,
                filing.status,
            );
            // Filed against the conversation. A *second* fetch from a different
            // request is what makes the engine keep this content inline: the
            // round that answers a retrieval never reaches the client's
            // history, so a handle wanted across turns is asked for again and
            // again, while one fetched once is simply a fragment the model
            // happened to need.
            if let (true, Some(conversation), Some(id)) = (
                filing.result.found,
                self.conversation,
                RefId::parse(&filing.handle),
            ) {
                self.prefixes
                    .record_retrieved(conversation, &self.request_id, &[id]);
            }
        }
        self.measured(began);
        (text, tokens)
    }

    fn request_info(&self) -> RequestInfo<'_> {
        RequestInfo {
            request_id: &self.request_id,
            api_family: Some(&self.api_family),
            model: self.model.as_deref(),
            provider: None,
        }
    }

    /// Answer a call the budget will not pay for.
    ///
    /// Still a tool result rather than a dropped call: the provider rejects the
    /// next request if a call goes unanswered, and the model needs to be told
    /// to finish with what it has rather than to keep asking.
    ///
    /// Recorded as well as answered. Both HTTP paths funnel their refusals
    /// through here — `spent` before the round and over-budget within it — so
    /// this is the one place that can file them, and until it did the budget
    /// was the only part of the retrieve loop with no trace in the database.
    /// The handle is taken from the call rather than from the caller: a refusal
    /// is worth nothing to an operator without the handle it was asked for, and
    /// `"ref"` is the only place it exists. A call whose arguments do not parse
    /// is filed under the empty handle, which is honest — the model asked for
    /// something unreadable and was refused for an unrelated reason, and
    /// dropping the row would lose the refusal to keep a field tidy.
    pub fn refuse(&self, call: &ModelToolCall) -> (String, u32) {
        let began = std::time::Instant::now();
        let handle = arguments_object(&call.arguments)
            .and_then(|arguments| {
                arguments
                    .get("ref")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        self.core.record_refusal(
            &self.identity,
            &handle,
            &RequestInfo {
                request_id: &self.request_id,
                api_family: Some(&self.api_family),
                model: self.model.as_deref(),
                provider: None,
            },
            Surface::Proxy,
        );
        let payload = json!({
            "found": false,
            "error": "retrieval budget exhausted",
            "hint": "no further fragments can be fetched for this request; answer from what the \
                    conversation already contains, and say what you could not see rather than \
                    reconstructing it",
        });
        let text = payload.to_string();
        let tokens = estimate_tokens(&text, "tool");
        self.measured(began);
        (text, tokens)
    }

    /// The payload for one call. When the call reaches the store, `filing` is
    /// set to the read it was built from, so that `commit` files exactly that.
    fn result_for(&self, call: &ModelToolCall, filing: &mut Option<Filing>) -> Value {
        let Some(arguments) = arguments_object(&call.arguments) else {
            return json!({
                "found": false,
                "error": "arguments were not valid JSON",
                "hint": "call optscale_kompressor_retrieve with {\"ref\": \"k_…\"} taken verbatim from an \
                        omission marker",
            });
        };
        let Some(handle) = arguments.get("ref").and_then(Value::as_str) else {
            return json!({
                "found": false,
                "error": "no ref argument",
                "hint": "the handle is the k_… inside the omission marker",
            });
        };
        // A range we cannot read is treated as no range at all: the cap on a
        // whole retrieval still applies, so the failure mode is a larger answer
        // rather than a wrong one. But "no range" is the expensive answer — the
        // whole fragment is re-injected and paid for — so a request that is
        // merely over-specified is salvaged rather than dropped, and whatever
        // happens is said out loud. This used to be a `debug!`, and two paid
        // runs narrowed nothing at all without anyone noticing.
        let asked = arguments.get("range").filter(|range| !range.is_null());
        let (range, status) = match asked {
            None => (None, None),
            Some(asked) => {
                let (parsed, how) = RetrieveRange::parse_loose(asked);
                match how {
                    RangeParse::Exact => {}
                    RangeParse::Salvaged { offered } => tracing::warn!(
                        offered,
                        chose = ?parsed,
                        "the model asked for several ranges at once; kept the only substantive one"
                    ),
                    RangeParse::Normalized => tracing::info!(
                        range = %asked,
                        read_as = ?parsed,
                        "read a flat range as the one window it names"
                    ),
                    RangeParse::Unusable => tracing::warn!(
                        range = %asked,
                        "ignoring a range that names no usable window; sending the fragment whole"
                    ),
                }
                (parsed, Some(how))
            }
        };

        let got = self.core.preview(&self.identity, handle, range.as_ref());
        *filing = Some(Filing {
            handle: handle.to_string(),
            result: got.clone(),
            status,
        });

        if !got.found {
            return json!({
                "found": false,
                "ref": handle,
                "expired": got.expired,
                "hint": got.miss_hint(),
            });
        }
        let mut payload = json!({
            "found": true,
            "ref": handle,
            "content": got.content.unwrap_or_default(),
            "ranged": got.ranged,
            "truncated": got.truncated,
            "total_lines": got.total_lines,
            "total_chars": got.total_chars,
        });
        // A range that matched nothing is a hit with empty content, which on
        // its own tells the model only that it wasted a round. Saying how the
        // range missed is what lets it spend the next one better.
        if let Some(hint) = got.range_hint {
            payload["hint"] = Value::String(hint);
        }
        // Whether the window asked for is the window served. Without it a
        // narrowing that failed reads exactly like a whole fragment asked
        // for, and the model learns that the malformed shape works.
        if let Some(status) = status {
            payload["range_status"] = Value::String(status.as_str().to_string());
            match status {
                RangeParse::Unusable => {
                    payload["hint"] = Value::String(format!(
                        "the range {} could not be read, so this is the whole fragment{}. To \
                         narrow, send exactly one variant, e.g. \
                         {{\"lines\":{{\"start\":1,\"end\":60}}}} or \
                         {{\"grep\":{{\"pattern\":\"error\"}}}}",
                        asked.map(Value::to_string).unwrap_or_default(),
                        if got.truncated {
                            ", cut to the cap"
                        } else {
                            ""
                        },
                    ));
                }
                RangeParse::Normalized if payload.get("hint").is_none() => {
                    if let Some(read_as) =
                        range.as_ref().and_then(|r| serde_json::to_string(r).ok())
                    {
                        payload["hint"] = Value::String(format!(
                            "read the range as {read_as}; send it in that shape next time"
                        ));
                    }
                }
                _ => {}
            }
        }
        payload
    }
}

#[cfg(test)]
#[path = "retrieve_tests.rs"]
pub(crate) mod tests;

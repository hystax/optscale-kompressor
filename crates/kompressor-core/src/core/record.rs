//! What the statistics are told.

use kompressor_engine::RefCollector;
use kompressor_engine::messages::{CompressStats, Outcome};
use kompressor_stats::events::{
    Event, OptimizationEvent, ProtectedRefEvent, RetrievalEvent, Surface,
};

use super::{AppCore, Attribution, RequestInfo, now_ms};
use crate::auth::Identity;
use crate::retrieve::Retrieved;

impl AppCore {
    pub(super) fn record_compression(
        &self,
        identity: &Identity,
        stats: &CompressStats,
        request: &RequestInfo<'_>,
        surface: Surface,
        time_ms: i64,
        engine_ms: f64,
    ) {
        self.record_compression_attributed(
            identity,
            stats,
            request,
            surface,
            time_ms,
            engine_ms,
            &Attribution::default(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_compression_attributed(
        &self,
        identity: &Identity,
        stats: &CompressStats,
        request: &RequestInfo<'_>,
        surface: Surface,
        time_ms: i64,
        engine_ms: f64,
        attribution: &Attribution<'_>,
    ) {
        if !self.stats.is_enabled() {
            return;
        }
        let mut event = OptimizationEvent::new(
            time_ms,
            identity.tenant.as_str(),
            request.request_id,
            surface,
            stats.mode,
        );
        event.api_family = request.api_family.map(str::to_string);
        event.model = request.model.map(str::to_string);
        event.provider = request.provider.map(str::to_string);
        event.tokens_in = stats.tokens_in;
        event.tokens_out = stats.tokens_out;
        event.chars_in = stats.chars_in;
        event.chars_out = stats.chars_out;
        event.messages_total = stats.compressed_messages + stats.skipped_messages;
        event.messages_compressed = stats.compressed_messages;
        event.messages_skipped = stats.skipped_messages;
        event.refs_emitted = stats.refs_emitted;
        event.ref_bytes_emitted = stats.ref_bytes_emitted;
        event.content_types = stats.by_type.clone();
        event.protected_by_reason = stats.protected_by_reason.clone();
        event.skipped_by_reason = stats.skipped_by_reason.clone();
        event.skipped_tokens_by_reason = stats.skipped_tokens_by_reason.clone();
        event.frozen_messages = stats.frozen_messages;
        event.engine_ms = engine_ms;
        // Name the zero. A request that removed nothing is not an error, but an
        // operator who is only shown the zero cannot tell a client that pinned
        // its whole prompt from a payload the engine had nothing for.
        let outcome = stats.outcome();
        if outcome == Outcome::PrefixFrozen {
            tracing::warn!(
                messages = stats.skipped_messages,
                chars = stats.chars_in,
                "nothing was compressible: the client pinned the whole prompt with cache_control"
            );
        }
        event.outcome = Some(outcome.as_str().to_string());
        event.tool = attribution.tool.map(str::to_string);
        event.conversation = attribution.conversation.map(str::to_string);
        event.shadow = attribution.shadow;
        self.stats.send(Event::Optimization(event));

        if !stats.protected_refs.is_empty() {
            self.stats.send(Event::ProtectedRefs(ProtectedRefEvent {
                time_ms,
                tenant: identity.tenant.as_str().to_string(),
                request_id: Some(request.request_id.to_string()),
                refs: stats.protected_refs.iter().map(|r| r.to_string()).collect(),
                reasons: stats.protected_ref_reasons.iter().cloned().collect(),
                messages: stats.protected_ref_messages,
                touched: stats.protected_refs.len() as u32,
            }));
        }
    }

    /// File a compression that ran out of its deadline: `stats` from
    /// [`CompressStats::timed_out`], and how long the request waited, which
    /// stands where the engine's time does.
    ///
    /// Without it the database held nothing about such a request, and a
    /// deployment losing its prompt cache to the deadline could only be told
    /// from a healthy one by the rows that were missing.
    pub fn record_timed_out(
        &self,
        identity: &Identity,
        stats: &CompressStats,
        request: &RequestInfo<'_>,
        surface: Surface,
        waited: std::time::Duration,
    ) {
        let waited_ms = waited.as_secs_f64() * 1000.0;
        self.record_compression(identity, stats, request, surface, now_ms(), waited_ms);
    }

    /// File a retrieval the budget refused before the store was read.
    ///
    /// The three refusal sites — the buffered path, the SSE path and the
    /// websocket relay — all answered the model and logged a warning, and left
    /// nothing in the database. `retrieval_events` recorded what came back, so
    /// the one metric an operator reads to tune
    /// `proxy.retrieve_max_tokens_per_request` was computed entirely over the
    /// asks that got past it. On a measured sweep that printed
    /// `hits 7 (100.0%)` for a connection that had been refused 11 times.
    ///
    /// Filed with no sizes, because nothing was read. `peek` is still not
    /// called here: pricing a refusal would mean reading the fragment to
    /// measure what was withheld, which is the read this whole gate exists to
    /// avoid paying for.
    pub fn record_refusal(
        &self,
        identity: &Identity,
        handle: &str,
        request: &RequestInfo<'_>,
        surface: Surface,
    ) {
        if !self.stats.is_enabled() {
            return;
        }
        self.stats.send(Event::Retrieval(RetrievalEvent {
            context: None,
            time_ms: now_ms(),
            tenant: identity.tenant.as_str().to_string(),
            request_id: Some(request.request_id.to_string()).filter(|r| !r.is_empty()),
            surface,
            reference: handle.to_string(),
            found: false,
            expired: false,
            ranged: false,
            fragment_bytes: 0,
            fragment_chars: 0,
            fragment_tokens: 0,
            returned_chars: 0,
            returned_tokens: 0,
            withheld: true,
            range_status: None,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_retrieval(
        &self,
        identity: &Identity,
        handle: &str,
        result: &Retrieved,
        request: &RequestInfo<'_>,
        surface: Surface,
        time_ms: i64,
        range_status: Option<&str>,
    ) {
        if !self.stats.is_enabled() {
            return;
        }
        let returned = result.content.as_deref().unwrap_or("");
        self.stats.send(Event::Retrieval(RetrievalEvent {
            context: None,
            time_ms,
            tenant: identity.tenant.as_str().to_string(),
            request_id: Some(request.request_id.to_string()).filter(|r| !r.is_empty()),
            surface,
            reference: handle.to_string(),
            found: result.found,
            expired: result.expired,
            ranged: result.ranged,
            fragment_bytes: returned.len() as u64,
            fragment_chars: result.total_chars as u64,
            // What the model is actually re-charged for is what came back, not
            // what the fragment holds, so a narrowed retrieval is priced as the
            // cheaper thing it is.
            fragment_tokens: kompressor_engine::estimate_tokens(returned, ""),
            returned_chars: returned.chars().count() as u64,
            returned_tokens: kompressor_engine::estimate_tokens(returned, ""),
            withheld: false,
            range_status: range_status.map(str::to_string),
        }));
    }
}

/// Record fragments the engine refused to retain, so a 0.00% that came from
/// `max_ref_bytes` is distinguishable from one that came from having nothing to
/// compress.
///
/// Both read the same in a stats report otherwise, and `--explain` is the only
/// place that currently tells them apart — which is no help to an operator
/// looking at a dashboard. A refusal the compressor handled by keeping its
/// content retracts itself and never reaches here; what is left is a marker
/// that could not be honoured, which is why the payload came back whole.
pub(super) fn note_oversized_refusals(
    stats: &mut CompressStats,
    refs: &RefCollector,
    request_id: &str,
) {
    let refused = refs.oversized_refusals();
    if refused == 0 {
        return;
    }
    *stats
        .skipped_by_reason
        .entry("refs_oversized".to_string())
        .or_insert(0) += refused as u32;
    tracing::warn!(
        request_id,
        refused,
        max_ref_bytes = refs.max_ref_bytes(),
        "declined to compress: an elision was larger than `max_ref_bytes` and could not be \
         retained, so the payload was returned uncompressed; raise `[engine] max_ref_bytes` \
         or lower the amount elided"
    );
}

pub(super) fn discard_compression_stats(stats: &mut CompressStats) {
    stats.tokens_out = stats.tokens_in;
    stats.chars_out = stats.chars_in;
    stats.skipped_messages = stats
        .skipped_messages
        .saturating_add(stats.compressed_messages);
    stats.compressed_messages = 0;
    stats.by_type.clear();
    stats.refs_emitted = 0;
    stats.ref_bytes_emitted = 0;
    stats.ratio = 1.0;
}

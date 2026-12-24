//! Compressing, and filing what was elided.

use std::time::Instant;

use kompressor_engine::messages::{
    CompressStats, Message, PrefixCache, RequestOptions, compress_messages,
};
use kompressor_engine::pipeline::compress_content;
use kompressor_engine::refs::RefId;
use kompressor_engine::types::{Context, ForcedType, Kind};
use kompressor_engine::{EngineOptions, Mode};
use kompressor_stats::events::Surface;

use super::record::{discard_compression_stats, note_oversized_refusals};
use super::{AppCore, CompressOutcome, Computed, RequestInfo, Retained, now_ms};
use crate::auth::Identity;

impl AppCore {
    /// Compress a conversation in place, retain what it elided, and record it.
    ///
    /// The parameter list is long because each one is a separate decision a
    /// caller has to make; folding them into one struct would hide that behind
    /// a default and make a forgotten frozen prefix silent.
    #[allow(clippy::too_many_arguments)]
    pub fn compress(
        &self,
        identity: &Identity,
        messages: &mut [Message],
        request: &RequestInfo<'_>,
        options: &EngineOptions,
        frozen_message_count: usize,
        context: &str,
        surface: Surface,
        // Whether the provider is still serving that prefix from cache. The
        // caller decides, because only the caller has seen what the provider
        // reported last time; `Warm` is the answer for one that cannot tell.
        prefix_cache: PrefixCache,
        // Handles the model has already fetched back in this conversation.
        // A caller with no conversation of its own passes `&[]`; only the
        // proxy, which runs the retrieve loop, has anything else to say.
        keep_inline: &[RefId],
        // How many distinct requests asked for each of those handles. The
        // engine weighs a promotion's one-off prefix rewrite against it; an
        // empty slice prices every candidate at a single demand.
        fetches: &[(RefId, u32)],
        // What share of billed prompt tokens this provider has served from
        // cache, per thousand. Sets the price of a retrieve round against a
        // rewritten prefix. A caller that has measured nothing sends 1000, the
        // reading that demands most before rewriting anything.
        cache_hit_per_mille: u32,
    ) -> CompressOutcome {
        let started = Instant::now();
        let time_ms = now_ms();
        let mut refs = options.collector();
        let original = (options.mode == Mode::Recoverable).then(|| messages.to_vec());
        let req = RequestOptions {
            frozen_message_count,
            context,
            // Guessing `Cold` on a live cache costs a re-read of everything
            // after the first rewritten byte; guessing `Warm` on a dead one
            // only leaves a saving unclaimed. See `messages::PrefixCache`.
            prefix_cache,
            keep_inline,
            fetches,
            cache_hit_per_mille,
            // This surface sees messages alone; nothing outside them to price.
            outside_tokens: 0,
            cache_pricing: None,
            read_ledger: None,
        };
        let computed = Computed {
            stats: compress_messages(messages, options, &req, &mut refs),
            refs,
            original,
            time_ms,
            engine_ms: started.elapsed().as_secs_f64() * 1000.0,
        };
        self.publish(identity, messages, computed, request, options, surface)
    }

    /// Compress without retaining, recording or promoting anything.
    ///
    /// The second half is [`AppCore::publish`], and the split exists because a
    /// caller can decide *after* the work finishes that it will not use the
    /// result. The proxy races compression against a deadline on a
    /// `spawn_blocking` task, and a blocking task cannot be cancelled: when
    /// the deadline won, the abandoned task ran on to completion and stored
    /// fragments nothing could fetch, filed an optimization event for an
    /// output that was never forwarded, and moved inline-promotion state that
    /// rewrote later prompts. Measured once at 16,435 saved tokens recorded
    /// after the request had already fallen back to its original body.
    ///
    /// A cancellation flag consulted inside the work would narrow that window
    /// rather than close it — the check and the publication cannot be made
    /// atomic against a deadline that fires between them. Computing here and
    /// publishing on the caller's side closes it: nothing is published until
    /// the caller has decided, and a result it abandons is simply dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn compress_only(
        &self,
        messages: &mut [Message],
        options: &EngineOptions,
        frozen_message_count: usize,
        context: &str,
        prefix_cache: PrefixCache,
        keep_inline: &[RefId],
        fetches: &[(RefId, u32)],
        cache_hit_per_mille: u32,
        // Tokens the provider bills outside the messages — system prompt and
        // tool schemas — which a retrieve round re-sends. Zero when unknown.
        outside_tokens: u32,
        // The provider's prices for a promotion, when the caller knows them.
        // `None` prices it from `cache_hit_per_mille`.
        cache_pricing: Option<kompressor_engine::messages::CachePricing>,
        // What this conversation has decided about its file reads, and
        // whether this run may decide more. `None` is the read lifecycle as it
        // always was; see `kompressor_engine::messages::ReadLedger`.
        read_ledger: Option<kompressor_engine::messages::ReadLedger<'_>>,
    ) -> Computed {
        let started = Instant::now();
        let time_ms = now_ms();
        let mut refs = options.collector();
        let original = (options.mode == Mode::Recoverable).then(|| messages.to_vec());
        let req = RequestOptions {
            frozen_message_count,
            context,
            prefix_cache,
            keep_inline,
            fetches,
            cache_hit_per_mille,
            outside_tokens,
            cache_pricing,
            read_ledger,
        };
        let stats = compress_messages(messages, options, &req, &mut refs);
        Computed {
            stats,
            refs,
            original,
            time_ms,
            engine_ms: started.elapsed().as_secs_f64() * 1000.0,
        }
    }

    /// Retain what a compression elided, then file it.
    ///
    /// Every side effect of compressing lives here: fragment retention, the
    /// fallback when retention fails, the protected-role refresh and the
    /// optimization event. A [`Computed`] that is never passed to this has
    /// touched nothing outside its own allocations.
    ///
    /// The composition of [`AppCore::retain`] and [`AppCore::file`], for a
    /// caller already on a blocking thread that has nothing to decide between
    /// the two. The proxy calls them separately so the store I/O falls inside
    /// its deadline and the filing outside it.
    pub fn publish(
        &self,
        identity: &Identity,
        messages: &mut [Message],
        computed: Computed,
        request: &RequestInfo<'_>,
        options: &EngineOptions,
        surface: Surface,
    ) -> CompressOutcome {
        let retained = self.retain(identity, computed, request.request_id, options);
        self.file(identity, messages, retained, request, options, surface)
    }

    /// Put a computed result's fragments in the store, and refresh the handles
    /// it found in protected content.
    ///
    /// Blocking: a SQLite write behind a mutex and a 5-second busy timeout.
    /// Run it where blocking is allowed — on the proxy, inside the same
    /// `spawn_blocking` task and the same deadline as the computation, so a
    /// stalled store falls the request open instead of stalling the runtime
    /// worker every other stream on it shares.
    pub fn retain(
        &self,
        identity: &Identity,
        computed: Computed,
        request_id: &str,
        options: &EngineOptions,
    ) -> Retained {
        let retained = self.retain_fragments(identity, &computed.refs, request_id, options);
        self.refresh_protected(identity, &computed.stats);
        Retained { computed, retained }
    }

    /// Accept a retained result: revert it if retention failed, then record it.
    ///
    /// Nothing here blocks — the event goes to the statistics writer's bounded
    /// queue, which drops rather than waits — so it is safe on an async worker,
    /// and it is the commit point: a result never filed has recorded nothing.
    pub fn file(
        &self,
        identity: &Identity,
        messages: &mut [Message],
        retained: Retained,
        request: &RequestInfo<'_>,
        options: &EngineOptions,
        surface: Surface,
    ) -> CompressOutcome {
        let Retained {
            computed:
                Computed {
                    mut stats,
                    refs,
                    original,
                    time_ms,
                    engine_ms,
                },
            retained,
        } = retained;

        // On this side of the split rather than in `compress_only`: the note
        // is part of what gets filed, so a computed result the caller abandons
        // should not produce one.
        note_oversized_refusals(&mut stats, &refs, request.request_id);

        if !retained && let Some(original) = original {
            messages.clone_from_slice(&original);
            discard_compression_stats(&mut stats);
        }
        self.record_compression(identity, &stats, request, surface, time_ms, engine_ms);

        CompressOutcome {
            stats,
            mode: options.mode,
        }
    }

    /// Compress one standalone payload.
    ///
    /// Routed as a tool result, because that is what a raw payload is: the size
    /// gate decides, not a role the caller had to invent.
    pub fn compress_raw(
        &self,
        identity: &Identity,
        content: &str,
        forced: Option<ForcedType>,
        request: &RequestInfo<'_>,
        options: &EngineOptions,
        surface: Surface,
    ) -> (String, CompressOutcome) {
        let started = Instant::now();
        let time_ms = now_ms();
        let mut refs = options.collector();
        let mut applied: Vec<Kind> = Vec::new();
        let ctx = Context::for_role("tool");
        let (out, kind) = compress_content(
            content,
            "tool",
            options,
            forced,
            &mut refs,
            &ctx,
            &mut applied,
        );
        let engine_ms = started.elapsed().as_secs_f64() * 1000.0;

        let mut stats = CompressStats {
            tokens_in: kompressor_engine::estimate_tokens(content, "tool"),
            tokens_out: kompressor_engine::estimate_tokens(&out, "tool"),
            chars_in: content.chars().count() as u64,
            chars_out: out.chars().count() as u64,
            compressed_messages: u32::from(kind.is_some()),
            skipped_messages: u32::from(kind.is_none()),
            mode: options.mode,
            refs_emitted: refs.len() as u32,
            ref_bytes_emitted: refs.bytes(),
            router_version: "algorithmic-v2-rs",
            ..Default::default()
        };
        stats.ratio = if stats.tokens_in > 0 {
            stats.tokens_out as f32 / stats.tokens_in as f32
        } else {
            1.0
        };
        if let Some(kind) = kind {
            for applied_kind in if applied.is_empty() {
                vec![kind]
            } else {
                applied
            } {
                *stats
                    .by_type
                    .entry(applied_kind.as_str().to_string())
                    .or_insert(0) += 1;
            }
        }

        note_oversized_refusals(&mut stats, &refs, request.request_id);
        let retained = self.retain_fragments(identity, &refs, request.request_id, options);
        if !retained && options.mode == Mode::Recoverable {
            discard_compression_stats(&mut stats);
        }
        self.record_compression(identity, &stats, request, surface, time_ms, engine_ms);

        let out = if !retained && options.mode == Mode::Recoverable {
            content.to_string()
        } else {
            out.into_owned()
        };
        (
            out,
            CompressOutcome {
                stats,
                mode: options.mode,
            },
        )
    }
}

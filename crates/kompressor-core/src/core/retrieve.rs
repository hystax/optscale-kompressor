//! Reading fragments back, and keeping the ones still named.

use kompressor_engine::messages::CompressStats;
use kompressor_engine::refs::RefId;
use kompressor_engine::types::Kind;
use kompressor_engine::{EngineOptions, RefCollector};
use kompressor_stats::events::Surface;
use kompressor_store::types::{Lookup, PutMeta, Tenant};

use super::{AppCore, RequestInfo, now_ms};
use crate::auth::Identity;
use crate::retrieve::{RetrieveRange, Retrieved, slice};

impl AppCore {
    /// Fetch an elided fragment back.
    /// Read a fragment without it counting as use.
    ///
    /// [`retrieve`](Self::retrieve) is the model asking: it touches the
    /// retention clock, files a `retrieval_events` row and feeds the
    /// keep-inline machinery. This is the proxy looking at its own stored
    /// bytes to make a decision about them, which is none of those things —
    /// counting it would inflate the retrieval rate with reads nobody
    /// requested and keep fragments alive because the proxy glanced at them.
    ///
    /// `None` for a miss, an expiry, a store error, or a fragment that is not
    /// UTF-8.
    pub fn peek(&self, identity: &Identity, id: &RefId) -> Option<String> {
        let tenant = Tenant::new(identity.tenant.as_str().to_string());
        match self.refs.get(&tenant, id, false) {
            Ok(Lookup::Hit(record)) => Some(record.fragment),
            _ => None,
        }
    }

    pub fn retrieve(
        &self,
        identity: &Identity,
        handle: &str,
        range: Option<&RetrieveRange>,
        request: &RequestInfo<'_>,
        surface: Surface,
    ) -> Retrieved {
        // A typed surface either deserialized the range exactly or refused
        // the call; there is no salvage on those paths to report.
        let status = range.map(|_| crate::retrieve::RangeParse::Exact);
        self.retrieve_as(identity, handle, range, status, request, surface)
    }

    /// [`AppCore::retrieve`], saying how the range was read, so the retrieval
    /// event can tell a failed narrowing from a whole fragment asked for.
    /// `status` is `None` when the caller sent no range at all.
    pub fn retrieve_as(
        &self,
        identity: &Identity,
        handle: &str,
        range: Option<&RetrieveRange>,
        status: Option<crate::retrieve::RangeParse>,
        request: &RequestInfo<'_>,
        surface: Surface,
    ) -> Retrieved {
        let status = status.map(crate::retrieve::RangeParse::as_str);
        let time_ms = now_ms();
        let Some(id) = kompressor_engine::RefId::parse(handle) else {
            // A malformed handle is not a store miss, but the caller learns the
            // same thing either way and nothing is gained by telling it which.
            self.record_retrieval(
                identity,
                handle,
                &Retrieved::miss(),
                request,
                surface,
                time_ms,
                status,
            );
            return Retrieved::miss();
        };

        let result = self.read(identity, &id, range, true);

        self.record_retrieval(identity, handle, &result, request, surface, time_ms, status);
        result
    }

    /// File a retrieval whose answer was already read by [`AppCore::preview`]
    /// and accepted by the budget. Records exactly the result that was built
    /// and delivered, so a store that expires or evicts between the two steps
    /// cannot make a delivered fragment read as a miss, and an expired one,
    /// which `preview` deletes as it reads, is filed once as expired. A hit
    /// also refreshes its retention; that refresh is best-effort.
    pub fn file_retrieval(
        &self,
        identity: &Identity,
        handle: &str,
        result: &Retrieved,
        request: &RequestInfo<'_>,
        surface: Surface,
        range_status: Option<crate::retrieve::RangeParse>,
    ) {
        let time_ms = now_ms();
        if result.found
            && let Some(id) = kompressor_engine::RefId::parse(handle)
        {
            let _ = self.refs.get(&identity.tenant, &id, true);
        }
        let status = range_status.map(crate::retrieve::RangeParse::as_str);
        self.record_retrieval(identity, handle, result, request, surface, time_ms, status);
    }

    /// [`AppCore::retrieve_as`] without its side effects: the fragment is read
    /// without refreshing its retention and nothing is filed. Used to measure a
    /// candidate answer before the budget decides whether it is delivered; the
    /// result is then filed with [`AppCore::file_retrieval`], not read again.
    pub fn preview(
        &self,
        identity: &Identity,
        handle: &str,
        range: Option<&RetrieveRange>,
    ) -> Retrieved {
        let Some(id) = kompressor_engine::RefId::parse(handle) else {
            return Retrieved::miss();
        };
        self.read(identity, &id, range, false)
    }

    /// The store's answer for `id`, sliced to `range`. `touch` says whether a
    /// hit restarts its idle window: [`AppCore::retrieve_as`] does, and
    /// [`AppCore::preview`] does not. A store error is logged and read as a
    /// miss, so a locked or corrupt store shows up in the logs rather than as
    /// ordinary misses.
    fn read(
        &self,
        identity: &Identity,
        id: &RefId,
        range: Option<&RetrieveRange>,
        touch: bool,
    ) -> Retrieved {
        match self.refs.get(&identity.tenant, id, touch) {
            Ok(Lookup::Hit(record)) => slice(
                &record.fragment,
                range,
                self.config.retrieve.max_retrieve_chars,
            ),
            Ok(Lookup::Expired { .. }) => Retrieved::expired(),
            Ok(Lookup::Miss) => Retrieved::miss(),
            Err(error) => {
                // Retrieval is fail-open: a store that cannot answer costs the
                // model its fragment, never the request.
                tracing::warn!(%error, "ref store read failed; reporting a miss");
                Retrieved::miss()
            }
        }
    }

    /// Retain and verify fragments before publishing their handles.
    ///
    /// Returns false when any fragment cannot be retained or verified. Callers
    /// must then discard the handle-bearing output and return the original.
    pub fn retain_fragments(
        &self,
        identity: &Identity,
        refs: &RefCollector,
        request_id: &str,
        options: &EngineOptions,
    ) -> bool {
        if refs.is_empty() {
            return true;
        }
        let base = PutMeta::new(Kind::Text)
            .with_ttl(options.ref_ttl_seconds)
            // Saturating, as `with_ttl` already is. `validate()` accepts any
            // positive TTL, including one a per-request patch supplies, so the
            // product overflows on a large one: a debug build panics inside
            // compression, and a release build wraps to zero and advertises a
            // handle that is already dead.
            .with_max_lifetime(
                options
                    .ref_ttl_seconds
                    .saturating_mul(options.ref_max_lifetime_multiplier as u64),
            )
            .with_request_id(request_id.to_string());
        // One batch per kind: the store records a kind per `PutMeta`, and a
        // request's fragments come out of payloads of different types.
        let mut by_kind: Vec<(Kind, Vec<_>)> = Vec::new();
        for (id, fragment) in refs.pairs() {
            let kind = refs.kind_of(id);
            let pair = (*id, fragment.clone());
            match by_kind.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, group)) => group.push(pair),
                None => by_kind.push((kind, vec![pair])),
            }
        }
        for (kind, group) in &by_kind {
            let meta = PutMeta {
                kind: *kind,
                ..base.clone()
            };
            if let Err(error) = self.refs.put_many(&identity.tenant, group, &meta) {
                tracing::warn!(%error, "could not retain elided fragments");
                return false;
            }
        }
        // A store can accept a batch and immediately evict part of it to obey
        // its byte cap. Never ship a handle that already misses at this point.
        //
        // Length, not content. The handle *is* a hash of the fragment, so a hit
        // under it is that fragment by construction; what a byte cap can do
        // that content addressing cannot rule out is drop or truncate the row.
        // Comparing the bytes as well would mean an equality pass over every
        // fragment on every request — up to `max_ref_bytes` each, now a
        // mebibyte — for a difference the id already excludes.
        for (_, group) in &by_kind {
            match self.refs.first_unretained(&identity.tenant, group) {
                Ok(None) => {}
                Ok(Some(id)) => {
                    tracing::warn!(handle = %id, "newly emitted fragment is not retrievable");
                    return false;
                }
                Err(error) => {
                    tracing::warn!(%error, "could not verify newly emitted fragments");
                    return false;
                }
            }
        }
        true
    }

    /// Push out the retention window of handles sitting in content we declined
    /// to recompress.
    ///
    /// A handle cannot be *created* in protected content, because protection
    /// short-circuits compression. It drifts there: a tool result compressed on
    /// an early turn keeps its marker verbatim, and later the frozen prefix
    /// grows past it or the model quotes the marker into its own turn. In the
    /// re-compression alone refreshed retention, the fragment would be on a
    /// fixed clock from that moment and the marker would outlive it — leaving
    /// the model invited to ask for something already gone.
    pub(super) fn refresh_protected(&self, identity: &Identity, stats: &CompressStats) {
        if stats.protected_refs.is_empty() {
            return;
        }
        let ids: Vec<_> = stats.protected_refs.clone();
        match self.refs.touch_many(&identity.tenant, &ids) {
            Ok(touched) => tracing::debug!(touched, "refreshed handles found in protected content"),
            Err(error) => tracing::warn!(%error, "could not refresh protected handles"),
        }
    }
}

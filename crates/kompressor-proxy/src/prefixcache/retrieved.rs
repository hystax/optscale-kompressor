//! The fragments a conversation has fetched back, and wanted to.

use kompressor_engine::refs::RefId;

use super::PrefixTracker;

/// One handle the model has fetched back, and whether it has earned its place
/// inline yet.
///
/// # Why one retrieval is not enough
///
/// The cross-turn loop this guards against has a signature: the *same* handle
/// fetched in *different* requests, because the server-side round that answers
/// a retrieval never reaches the client's history, so the next turn elides the
/// same bytes again and the model asks again.
///
/// A single retrieval does not match that signature, and acting on it is a bet
/// that the fragment will be wanted again. Measured on a Harbor run
/// (2026-10-02, 39 requests): all 11 fetched handles were fetched in exactly
/// one request each, and keeping them inline anyway cost 503,355 tokens —
/// **24% of everything the engine looked at** — for nothing. Waiting for a
/// second request costs one extra round on a handle that really is looping,
/// and costs nothing at all on the common case.
#[derive(Clone, Debug)]
pub(super) struct Fetched {
    /// The request the first fetch happened in. A fetch from any *other*
    /// request is the second data point, and the one that proves a loop.
    first_request: String,
    /// Whether the engine should now keep this fragment's content inline.
    promoted: bool,
    /// How many *distinct requests* have fetched this handle.
    ///
    /// The engine prices a promotion against the prefix it rewrites, and that
    /// trade turns on how often the fragment would otherwise be fetched again.
    /// That number used to be unobservable: a promoted fragment is never asked
    /// for again, so nothing reveals what it would have cost. **Refusing a
    /// promotion is what makes it observable** — a handle the model still
    /// wants announces itself, once per round, until it is promoted.
    ///
    /// Counted per request and not per retrieval, for the same reason
    /// `promoted` is: a model narrowing twice inside one request is one
    /// demand, not two.
    fetches: u32,
    /// Whether the engine has already shipped this fragment's message whole.
    ///
    /// Once it has, the decision is not re-taken. The bar it was weighed
    /// against moves — the prompt grows behind the message, and the measured
    /// cache hit rate converges as a run proceeds — so a fragment promoted on
    /// one turn can be refused on the next, re-eliding a message the provider
    /// has cached whole and losing the prefix a second time. Measured
    /// 2026-10-08: promoted while the running rate read 82%, demoted at 94%,
    /// 8,192 tokens. The rewrite is paid once, so the decision is taken once.
    inlined: bool,
    /// The conversation turns that fetched this handle, most recent last and
    /// at most `DEMAND_WINDOW` of them. What [`PrefixTracker::demand`]
    /// counts.
    recent: Vec<u64>,
}

/// Most handles one conversation may hold inline. A conversation that has
/// fetched back this many fragments is not being helped by compression.
pub(super) const RETRIEVED_PER_CONVERSATION: usize = 64;
/// Most conversations the retrieved map tracks at once.
pub(super) const RETRIEVED_CONVERSATIONS: usize = 1024;
/// How many of a conversation's latest requests count as current demand.
///
/// Replayed over every promotion decision in two Harbor runs (93 decisions,
/// 18 fragment groups): no decision taken five or more requests after the
/// fragment's last fetch was ever followed by another fetch (0 of 45), against
/// 11 of 37 taken right after one. Windows of three to six requests decided
/// all 18 groups identically; four is the middle of that range.
const DEMAND_WINDOW: u32 = 4;

impl PrefixTracker {
    /// Record that `ids` were fetched back in `conversation`.
    ///
    /// Called by the retrieve loop after a hit. From this point the engine
    /// stops eliding that content for this conversation: see
    /// [`RequestOptions::keep_inline`](kompressor_engine::messages::RequestOptions::keep_inline)
    /// for why a retrieval is the signal that eliding it was a bad trade.
    pub fn record_retrieved(&self, conversation: u64, request_id: &str, ids: &[RefId]) {
        if ids.is_empty() {
            return;
        }
        let Ok(mut map) = self.retrieved.lock() else {
            return;
        };
        // Evicting a whole conversation only costs it its inline-keeping, so
        // an arbitrary victim is acceptable where a leak is not.
        if map.len() >= RETRIEVED_CONVERSATIONS
            && !map.contains_key(&conversation)
            && let Some(&victim) = map.keys().next()
        {
            map.remove(&victim);
        }
        let turn = self.turn(conversation);
        let held = map.entry(conversation).or_default();
        for id in ids {
            match held.get_mut(id) {
                // Seen before, in a different request: that is the loop, and
                // from here the engine stops eliding it.
                Some(fetched) => {
                    if fetched.first_request != request_id {
                        fetched.promoted = true;
                        fetched.fetches = fetched.fetches.saturating_add(1);
                    }
                    if fetched.recent.last() != Some(&turn) {
                        fetched.recent.push(turn);
                        if fetched.recent.len() > DEMAND_WINDOW as usize {
                            fetched.recent.remove(0);
                        }
                    }
                }
                // First sight. Recorded, not acted on: a model narrowing twice
                // inside one request is not a loop, and charging the whole
                // fragment to every later turn for it is how the first version
                // of this spent 24% of the engine's input for nothing.
                None => {
                    if held.len() < RETRIEVED_PER_CONVERSATION {
                        held.insert(
                            *id,
                            Fetched {
                                first_request: request_id.to_string(),
                                promoted: false,
                                fetches: 1,
                                inlined: false,
                                recent: vec![turn],
                            },
                        );
                    }
                }
            }
        }
    }

    /// Promote `ids` because this turn appears to be asking about them.
    ///
    /// The other route to promotion is evidence after the fact — the same
    /// handle fetched in two different requests. This one is evidence before
    /// it: the marker is in the request the model is answering now, and the
    /// text of that turn is about the fragment behind it. It exists because a
    /// relayed websocket has no retrieve loop, so a marker the model cannot
    /// resolve is content it has simply lost.
    ///
    /// Promotes on sight rather than on a second sighting, because there will
    /// be no second sighting: nothing on that transport can ask.
    pub fn record_wanted(&self, conversation: u64, ids: &[RefId]) {
        if ids.is_empty() {
            return;
        }
        let Ok(mut map) = self.retrieved.lock() else {
            return;
        };
        if map.len() >= RETRIEVED_CONVERSATIONS
            && !map.contains_key(&conversation)
            && let Some(&victim) = map.keys().next()
        {
            map.remove(&victim);
        }
        let held = map.entry(conversation).or_default();
        for id in ids {
            match held.get_mut(id) {
                Some(fetched) => fetched.promoted = true,
                None => {
                    if held.len() < RETRIEVED_PER_CONVERSATION {
                        held.insert(
                            *id,
                            Fetched {
                                // No request owns this: it was not fetched.
                                first_request: String::new(),
                                promoted: true,
                                // Nor counted as a demand. This route promotes
                                // because the transport cannot ask, so there is
                                // no fetch to count and the engine must not
                                // price it as though a round had been spent.
                                fetches: 0,
                                inlined: false,
                                recent: Vec::new(),
                            },
                        );
                    }
                }
            }
        }
    }

    /// Handles already fetched back in `conversation`, for the engine to keep
    /// inline. Empty for a conversation that has never retrieved anything,
    /// which is almost all of them.
    pub fn retrieved(&self, conversation: Option<u64>) -> Vec<RefId> {
        self.retrieved_with_counts(conversation)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// Pin fragments the engine has shipped whole, so the decision is not
    /// re-taken against a bar that has since moved.
    pub fn record_inlined(&self, conversation: Option<u64>, ids: &[RefId]) {
        if ids.is_empty() {
            return;
        }
        let Some(conversation) = conversation else {
            return;
        };
        let Ok(mut map) = self.retrieved.lock() else {
            return;
        };
        let Some(held) = map.get_mut(&conversation) else {
            return;
        };
        for id in ids {
            if let Some(fetched) = held.get_mut(id) {
                fetched.inlined = true;
            }
        }
    }

    /// Start a client request in `conversation` and return what the engine
    /// should keep inline for it, each handle with its **current** demand: the
    /// requests among the last `DEMAND_WINDOW` that fetched it.
    ///
    /// A lifetime count is the wrong predictor. A fragment fetched in four
    /// consecutive requests is being worked with; one fetched at requests 4, 9,
    /// 12 and 16 reaches the same count and is browsed. Priced on the lifetime
    /// count, the second is promoted and its rewrite — 69% of the prompt, beyond
    /// the cache lookback — buys two rounds that cost a fraction of it. A
    /// pinned promotion keeps `u32::MAX`, as it always has.
    pub fn demand(&self, conversation: Option<u64>) -> Vec<(RefId, u32)> {
        let Some(conversation) = conversation else {
            return Vec::new();
        };
        let now = self.advance_turn(conversation);
        let Ok(map) = self.retrieved.lock() else {
            return Vec::new();
        };
        map.get(&conversation)
            .map(|held| {
                held.iter()
                    .filter(|(_, fetched)| fetched.promoted)
                    .map(|(id, fetched)| {
                        let current = if fetched.inlined {
                            u32::MAX
                        } else {
                            let since = now.saturating_sub(u64::from(DEMAND_WINDOW));
                            fetched
                                .recent
                                .iter()
                                .filter(|&&turn| turn >= since && turn < now)
                                .count() as u32
                        };
                        (*id, current)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The same handles, each with how many distinct requests have asked for
    /// it. The engine weighs a promotion's one-off prefix rewrite against this.
    ///
    /// A fragment already shipped whole reports [`u32::MAX`] demands, which
    /// clears any bar: the prefix rewrite it would have paid for is already
    /// paid, and re-eliding it now would pay for a second one.
    pub fn retrieved_with_counts(&self, conversation: Option<u64>) -> Vec<(RefId, u32)> {
        let Some(conversation) = conversation else {
            return Vec::new();
        };
        let Ok(map) = self.retrieved.lock() else {
            return Vec::new();
        };
        map.get(&conversation)
            .map(|held| {
                held.iter()
                    .filter(|(_, fetched)| fetched.promoted)
                    .map(|(id, fetched)| {
                        (
                            *id,
                            if fetched.inlined {
                                u32::MAX
                            } else {
                                fetched.fetches
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

//! Keep a conversation's provider cache alive while the client runs a tool.
//!
//! Anthropic keeps a cache entry for five minutes from its last read. An agent
//! that hands a ten-minute build to its shell sends nothing in that time, so
//! the entry lapses and the next request writes the whole conversation again —
//! at $5 per million tokens on Claude Opus 5.5, against $0.20 to read it. On
//! the 89-task Harbor runs that was the largest single cost the proxy could
//! still influence: 19–38 pauses past 270s per run, worth $2.2–$3.4 between
//! the rewrites and the one-hour entries `cache_ttl = "adaptive"` bought to
//! avoid them, against $0.07–$0.26 a run that compression is worth at the
//! shipped Anthropic settings, net of fetches.
//!
//! A read refreshes the entry, so this re-sends the request the provider last
//! cached — the same bytes, with `max_tokens` of 0 and no streaming — every
//! [`ProxyConfig::cache_keep_warm_interval`] until the client's next request in
//! that conversation arrives. Each ping costs the prefix at the cache-read
//! price and nothing else: the provider reads the prompt and returns at once
//! with no content.
//!
//! # When it arms
//!
//! After a response that stopped on `tool_use`. That is the one point at which
//! the client is known to come back with this conversation extended: it owes
//! the model a tool result.
//!
//! And after one that stopped on `end_turn` while the conversation has a
//! background task running — one Claude Code reported starting ("running in
//! background with ID: …", "moved to the background (ID: …)", or a `Monitor`
//! watch, "Monitor started (task …") and has not yet reported the end of: a
//! notification naming it (`<task-id>…</task-id>`) with a `<status>`, a
//! watch's "[Monitor expired" notice — a watch's other notifications are its
//! events, sent while it keeps running — or "Successfully stopped task: …"
//! when the model stopped it; or while a wake the model set
//! with `ScheduleWakeup` has not yet been delivered. The model is
//! woken when the job ends, so the client will most likely be back; but an
//! agent can also give its final answer with a job still running, and then no
//! request ever comes. Those waits get their own cap,
//! [`ProxyConfig::cache_keep_warm_background_pings`], and a wait on `Monitor`
//! watches alone stops at the longest one's stated lifetime ("expires in 10m").
//! A wake whose due time is known bounds the wait whatever else is running,
//! and is no dead end — the client comes back when it fires, even after a
//! final answer — so it stops at its due time under
//! [`ProxyConfig::cache_keep_warm_max_pings`] alone. In the second keep-warm
//! run they were 13 of the 30 pauses past five minutes; any other `end_turn`
//! may be the last turn the conversation has, and is not kept warm.
//!
//! It does not arm for a request that asked for one-hour entries, which outlast
//! any pause this would cover, nor for one whose `thinking` has a token budget:
//! `max_tokens` must exceed the budget there, and changing `thinking` changes
//! the cache key, so no cheap ping exists. Nor below [`MIN_PREFIX_TOKENS`].
//! Nor for one that carries no `cache_control` marker where the API reads one:
//! it wrote nothing to the cache, so a ping would read nothing and pay the
//! whole prompt at full price.
//!
//! # When a ping asks for one token
//!
//! `max_tokens: 0` is the provider's own way to do this ("Pre-warming the
//! cache" in its prompt-caching guide), and it rejects it beside structured
//! output or a `tool_choice` that forces a call. A request like that is pinged
//! for one token, which reads the same prefix and generates one token nobody
//! wants.
//!
//! So is every request to an upstream that answered a zero-token ping with a
//! 400. The guide does not say which platforms take it, and the upstream here
//! may be a gateway in front of any of them, so it is found out: the refused
//! ping goes again for one token in the same slot, because the entry would
//! lapse before the next. If that succeeds, for an hour ([`ZERO_REFUSAL_MEMORY`]) no other
//! conversation on that upstream asks for zero.
//! [`ProxyConfig::cache_keep_warm_zero_tokens`] turns zero off outright.
//!
//! # When it stops
//!
//! At the client's next request in the conversation, which cancels the timer
//! before that request is sent — a request with fewer messages than the one
//! being pinged is another conversation that opened the same way, and neither
//! cancels nor replaces the timer; after the configured number of pings; and at
//! the first ping that fails, is refused, or finds nothing in the cache. A ping
//! that reads nothing has just written the prefix at full price, which is the
//! cost this exists to avoid, so the next one would only repeat it.
//!
//! And, under [`ProxyConfig::cache_keep_warm_learned_stop`], at the first ping
//! that is not worth its price: the proxy counts how long into a wait clients
//! come back, a tool wait and a background wait apart, and leaves unsent a
//! ping that the clients of waits this long have stopped coming back behind.
//! The caps above still bound it. See the `returns` module. A wake due at a known time
//! is exempt: it is pinged to that time.
//!
//! # How many at once
//!
//! A timer holds the request it re-sends for as long as it runs, so the
//! conversations kept warm at one moment are bounded by
//! [`ProxyConfig::cache_keep_warm_max_conversations`]. Past it a new wait is
//! not armed and its cache is left to lapse — the cost of not having the
//! feature, for that wait only — while a conversation that already has a
//! timer goes on replacing it as before.
//!
//! [`ProxyConfig::cache_keep_warm_max_conversations`]: kompressor_core::config::ProxyConfig::cache_keep_warm_max_conversations
//!
//! [`ProxyConfig::cache_keep_warm_learned_stop`]: kompressor_core::config::ProxyConfig::cache_keep_warm_learned_stop
//! [`ProxyConfig::cache_keep_warm_zero_tokens`]: kompressor_core::config::ProxyConfig::cache_keep_warm_zero_tokens
//! [`ProxyConfig::cache_keep_warm_interval`]: kompressor_core::config::ProxyConfig::cache_keep_warm_interval
//! [`ProxyConfig::cache_keep_warm_max_pings`]: kompressor_core::config::ProxyConfig::cache_keep_warm_max_pings
//! [`ProxyConfig::cache_keep_warm_background_pings`]: kompressor_core::config::ProxyConfig::cache_keep_warm_background_pings

// `plan` decides, `timer` waits, `send` sends; `ping`, `wait` and `returns` are
// pure and depend on nothing here. `plan -> timer -> send -> ping`,
// `plan -> wait`, and `timer -> returns`.
mod ping;
mod plan;
mod returns;
mod send;
mod timer;
mod wait;

pub(crate) use ping::PingContext;
pub(crate) use plan::{KeepWarmPlan, keep_warm_for};
pub use returns::WaitKind;
use std::time::Duration;
pub use timer::KeepWarm;

/// How long an upstream's refusal of a zero-token ping is remembered. Long
/// enough that a gateway without it costs one wasted request an hour, short
/// enough that an upgraded one is noticed without a restart.
pub const ZERO_REFUSAL_MEMORY: Duration = Duration::from_secs(3600);

/// The smallest prompt any Anthropic model caches; some models need more.
/// Below it there is no cache entry to keep alive.
pub const MIN_PREFIX_TOKENS: u32 = 1024;

//! The choices `[proxy]`'s keys take, and `[proxy.intercept]`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The CONNECT listener that lets a client which pins its own base URL be
/// compressed anyway.
///
/// A client that reads `ANTHROPIC_BASE_URL` needs none of this: point it at the
/// proxy and the bytes arrive. Claude Desktop sets that variable itself when it
/// spawns a session, overwriting both the inherited environment and
/// `settings.json`, so there is no value to set. What it does honour is a proxy
/// and a certificate authority, which is what this serves.
///
/// Off unless [`Self::listen`] names an address. A CONNECT proxy that appeared
/// because somebody upgraded would be an unpleasant surprise, and a listener
/// holding a signing key more so.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InterceptConfig {
    /// Where to accept CONNECT. `None`, the default, serves nothing.
    ///
    /// One field rather than a bool beside an address, which can contradict
    /// itself.
    pub listen: Option<String>,
    /// Hosts whose TLS this terminates. Everything else is tunnelled blind.
    ///
    /// Exact, lowercased hostnames; no globs and no patterns. mitmproxy takes a
    /// regex here and the anchors in `'^api\.anthropic\.com:443$'` are doing
    /// real work — a pattern that loses them intercepts hosts nobody meant it
    /// to, quietly, while still appearing to function. Equality cannot.
    pub intercept_hosts: Vec<String>,
    /// Directory holding `ca.pem` and `ca.key`, created on first use.
    pub ca_path: PathBuf,
    /// What to advertise in ALPN.
    ///
    /// Both, in preference order, because `http/1.1` alone does not work.
    /// Claude Desktop's client offers **only** `h2` for `api.anthropic.com`,
    /// and a server that cannot speak it answers `no_application_protocol`:
    /// the client hangs up mid-handshake and the listener logs a handshake
    /// EOF, which looks exactly like an untrusted certificate and is not one.
    /// Measured with `openssl s_client -alpn h2` against this listener —
    /// alert 120 with `Verify return code: 0 (ok)`, trust intact, protocol
    /// refused.
    pub alpn: Vec<String>,
    /// How many minted leaves to keep. Bounds memory, not disk; nothing about a
    /// leaf is written down.
    pub leaf_cache_entries: usize,
}

impl Default for InterceptConfig {
    fn default() -> Self {
        InterceptConfig {
            listen: None,
            intercept_hosts: Vec::new(),
            ca_path: PathBuf::from("./data/ca"),
            alpn: vec!["h2".to_string(), "http/1.1".to_string()],
            leaf_cache_entries: 64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetrieveTool {
    /// Offer the tool only when the outgoing request carries a handle.
    #[default]
    Auto,
    Always,
    Never,
}

/// How long Anthropic should keep the cache entries a request writes.
///
/// The client's `cache_control` markers ask for the provider's default, five
/// minutes. An agent that waits on a long build or test run outlives it, and
/// the next request writes the whole conversation again: on aset-check04 that
/// was 698,697 tokens over five turns, 63% of every cache write in the run.
/// A one-hour entry costs 2x the input price to write instead of 1.25x, so it
/// pays only where gaps actually exceed five minutes. Replayed over eight
/// Anthropic runs, upgrading every marker cost 2.3% more overall (up to 27%
/// on runs with no long gap); upgrading a conversation only after it first
/// idled past five minutes cost 7.7% less, and never more than 1.6% more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CacheTtl {
    /// The client's markers go out as written. The shipped default.
    #[default]
    Default,
    /// Every marker asks for one hour.
    #[serde(rename = "1h")]
    OneHour,
    /// One hour, from the request that finds a conversation idle longer than
    /// the five-minute default. That request has lost its prefix anyway, so it
    /// writes it once at the one-hour price. Switching a request later costs
    /// the prefix twice: a request asking for an hour does not read the
    /// five-minute entry its predecessor wrote.
    Adaptive,
}

/// How long OpenAI should keep the prompt-cache entries a request writes.
///
/// OpenAI caches every prompt of 1,024 tokens or more without being asked and
/// bills nothing to write it. How long an entry lives is the request's
/// `prompt_cache_retention`: `in_memory`, typically five to ten minutes idle,
/// or `24h`, around 30 minutes and up to a day. Which one a request gets when
/// it names neither depends on the organization (zero-data-retention
/// organizations get `in_memory`), and Codex names neither.
///
/// Measured over 12,114 archived Codex requests on gpt-5.5 (2026-09-18 to
/// 10-31), turns that followed more than five minutes idle failed to read back
/// 46–76% of their cached prefix: the in-memory lifetime, not a day. Those
/// losses came to about 0.35% of the Codex bill, because Codex seldom idles,
/// so this is a small, free saving rather than the large one keep-warm is on
/// Anthropic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheRetention {
    /// The client's request goes out as written. The shipped default.
    #[default]
    Default,
    /// Ask for `24h` retention where the client named none, on the models
    /// OpenAI documents it for. Free to write on those models.
    #[serde(rename = "24h")]
    Extended,
}

/// What to do on the turn that finds a conversation's provider cache gone.
///
/// A request that arrives after the cache has lapsed is written to the cache
/// again at the write price whatever it contains, so it is the one turn on
/// which rewriting the whole conversation costs nothing: the frozen prefix can
/// be compressed, and a file read a later edit invalidated can be replaced.
/// What that turn decides is recorded per conversation and replayed on every
/// later turn, so the bytes it wrote are the bytes sent from then on.
///
/// Acts only under `frozen_prefix = "first_seen"`, which is what lets a
/// conversation's freeze be lowered for good; under `marker` it does nothing.
/// With it on, `first_seen` no longer withholds the stale-read replacement:
/// that is decided on these turns and on no other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ColdRecompact {
    /// A lapse is handled as it always was. The shipped default.
    #[default]
    Off,
    /// Recompact when the provider's last answer showed the cache gone: it
    /// read nothing and wrote nothing.
    Observed,
    /// Also when this request arrives longer after the conversation's last one
    /// than the cache lifetime that one asked for, plus
    /// `cold_recompact_margin`. Anthropic Messages only, where the lifetime is
    /// in the request. Three wrong predictions in an hour turn it off for the
    /// life of the process.
    Predicted,
}

/// The order tool definitions go upstream in.
///
/// A provider renders the tool list ahead of the conversation, so a client
/// that sends the same tools in another order on a later turn loses the cache
/// from the first tool that moved. `pinned` keeps each conversation's tools in
/// the order its first request sent them; a tool that appears later is added
/// after those. Nothing is sorted, so the first request of every conversation
/// goes out exactly as written, and a client that never reorders is never
/// touched. Built on the evidence of the `/prefix` dashboard's `tool_order`
/// row, and off until that row says it is worth having.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolsOrder {
    /// The client's order, as written. The shipped default.
    #[default]
    Client,
    /// The order the conversation's first request used.
    Pinned,
}

/// Whether OpenAI requests that name no `prompt_cache_key` are given one.
///
/// OpenAI routes a request to a cache by a hash of its opening, and combines
/// that with `prompt_cache_key` when the request carries one. A client that
/// sends none leaves two conversations with the same instructions and tools
/// competing for one route. `conversation` names the conversation by its
/// opening messages, so every turn of it is routed alike. Codex sets its own
/// key and is never overridden.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheKey {
    /// The client's request goes out as written. The shipped default.
    #[default]
    Client,
    /// Add a key derived from the conversation's opening where the client
    /// named none.
    Conversation,
}

/// Where the frozen prefix ends: what the client says, or what the provider
/// has actually cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FrozenPrefix {
    /// The client's own `cache_control` marker decides, which is where the
    /// cache will be **after** this request. The shipped default, and the
    /// behaviour every measurement so far was taken under.
    #[default]
    Marker,
    /// Only as far as the provider's cache reached when this proxy first saw
    /// the conversation. Everything after that is not in any cache entry yet,
    /// so compressing it cannot invalidate one.
    ///
    /// **Off by default, and it changes what the provider is billed for.** On
    /// a 20-turn Harbor run the marker rule froze `frozen + opaque ==
    /// messages_total` on every single turn — the engine was handed nothing it
    /// could move — while 19,431 tokens of conversation tail were written to
    /// cache across those turns at a lifecycle cost of $0.1417 out of a $0.4202
    /// bill. That tail is what this unlocks.
    ///
    /// The risk it takes is the transition. A conversation the proxy joins
    /// mid-way keeps whatever floor the client had already established, so
    /// nothing already cached is rewritten; but the engine's output must be
    /// byte-stable turn over turn or every later turn misses the cache from the
    /// first compressed byte. That property is tested
    /// (`a_message_compresses_the_same_however_much_follows_it`) and handles
    /// are content-addressed, which is why this is offered at all — but it is
    /// the assumption to check first if a run with this on bills more, not
    /// less.
    FirstSeen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetrieveExecution {
    /// Run the retrieve loop here, so recoverable mode works for any client.
    #[default]
    Server,
    /// Hand the tool call to the client, which resolves it itself.
    Client,
}

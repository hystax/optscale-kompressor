//! `[proxy]`: the configuration reference for the proxy, whole.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::policy::{
    CacheTtl, ColdRecompact, ElisionGate, FrozenPrefix, GuardMode, InterceptConfig, PromptCacheKey,
    PromptCacheRetention, RetrieveExecution, RetrieveTool, ToolsOrder,
};
use super::providers::ProviderOverrides;
use super::upstream::Upstream;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    /// Whether the proxy surface is served at all.
    ///
    /// False does not mean "forward unchanged" -- `serve` does not mount the
    /// proxy router, so every proxied path answers 404. Use [`compress`] for a
    /// proxy that runs and forwards without compressing.
    ///
    /// [`compress`]: ProxyConfig::compress
    pub enabled: bool,
    /// Whether a served proxy compresses, as opposed to forwarding unchanged.
    ///
    /// False is the uncompressed control arm: the router is mounted, bodies are
    /// parsed, usage and cache reads are recorded, and nothing is rewritten --
    /// so a baseline run differs from a compressed one in compression and in
    /// nothing else, over the same network path. Turning the proxy off instead
    /// removes the hop and the telemetry with it, and then the comparison
    /// measures several things at once.
    ///
    /// It resolves to `ProxyMode::Off`, so the response says so on
    /// `x-kompressor-mode`: a control arm indistinguishable from a compressed
    /// one in its own telemetry is not a control arm.
    pub compress: bool,
    /// Skip the whole compression path below this much compressible text.
    pub min_tokens: u32,
    /// How long a request waits for compression before going out as it arrived.
    #[serde(with = "humantime_serde")]
    pub compress_timeout: Duration,
    /// The same for a conversation that has already gone out compressed; the
    /// longer applies. Its original misses the cached prefix, so giving up
    /// writes the history again: 5.5% of the input bill over 14 days (§12.3).
    #[serde(with = "humantime_serde")]
    pub compress_timeout_cached: Duration,
    pub max_body_bytes: usize,
    /// Check that every Anthropic `thinking` and `redacted_thinking` block,
    /// and every Responses `reasoning` item carrying `encrypted_content`, goes
    /// upstream byte-identical and in order to what the client sent. See
    /// [`GuardMode`]; **observe** by default.
    ///
    /// The provider verifies a thinking block's `signature` against its bytes
    /// and refuses the whole request with a 400 when they differ. The walker
    /// never offers those blocks to the engine, so no rewrite is meant to
    /// touch them; this is the assertion that none did, re-serialisation
    /// included. Headroom forwards a mutated body only behind the same
    /// fingerprint.
    pub guard_thinking: GuardMode,
    /// Check the Anthropic Messages body going upstream for three faults the
    /// provider answers with a 400: more than four `cache_control`
    /// breakpoints across tools, system and messages; a one-hour breakpoint
    /// after a five-minute one in that order; a `tool_result` whose
    /// `tool_use_id` names no `tool_use` in the assistant message before it.
    /// See [`GuardMode`]; **observe** by default.
    ///
    /// Only a fault the rewrite introduced trips it. Headroom hit the
    /// five-breakpoint 400 twice from its own rewrites.
    pub guard_upstream_body: GuardMode,
    #[serde(with = "humantime_serde")]
    pub upstream_connect_timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub upstream_read_timeout: Duration,
    /// Replace the upstream HTTP client, and so its pooled connections, once
    /// it is this old; `"0s"` keeps it until the provider's edge refuses one.
    ///
    /// A pooled connection otherwise lives as long as requests keep it busy,
    /// and one opened before a VPN came up stays on the route it was opened
    /// on: traffic that leaves outside the tunnel, or that the provider's edge
    /// refuses for the network it comes from. Requests in flight keep their
    /// connection; the next one opens a new connection.
    #[serde(with = "humantime_serde")]
    pub upstream_reconnect_interval: Duration,
    pub retrieve_tool: RetrieveTool,
    pub retrieve_execution: RetrieveExecution,
    /// Where the frozen prefix ends. See [`FrozenPrefix`].
    pub frozen_prefix: FrozenPrefix,
    /// The cache TTL Anthropic requests ask for. See [`CacheTtl`].
    pub cache_ttl: CacheTtl,
    /// The prompt-cache retention OpenAI requests ask for. See
    /// [`PromptCacheRetention`].
    ///
    /// Applied only to Chat Completions and Responses requests through the
    /// `openai` upstream (or any upstream on `api.openai.com`), never on its
    /// ChatGPT-subscription route, never to a request that names a retention
    /// of its own, and only for the models OpenAI documents `24h` for. A 400
    /// that names the field is answered by sending the request again without
    /// it, and the field is not added again for that upstream and model.
    pub prompt_cache_retention: PromptCacheRetention,
    /// Whether an OpenAI request that names no `prompt_cache_key` is given
    /// one. See [`PromptCacheKey`]. Applied where
    /// [`Self::prompt_cache_retention`] is: Chat Completions and Responses
    /// through the `openai` upstream or one on `api.openai.com`, never on the
    /// ChatGPT-subscription route, and a 400 naming the field is answered by
    /// sending again without it.
    pub prompt_cache_key: PromptCacheKey,
    /// The order tool definitions go upstream in. See [`ToolsOrder`].
    pub tools_order: ToolsOrder,
    /// The models whose earlier-turn reasoning is left out of the requests
    /// that re-send it. **Empty by default**, and nothing is elided for a model
    /// that is not named.
    ///
    /// Some providers return reasoning as plain text (`reasoning_content`, or
    /// a `<think>` span) and bill it as input when the client sends it back.
    /// For a model named here, an OpenAI Chat Completions request has the
    /// reasoning of every assistant message *before its last user message*
    /// replaced by a marker, with a handle in `recoverable` mode. A tool round
    /// in progress keeps all of its reasoning, which is when a provider needs
    /// it back.
    ///
    /// The step from one user turn to the next rewrites the turn just
    /// finished, and so costs its cached prefix once per user turn. Name a
    /// model only where its provider documents that earlier reasoning need not
    /// be sent, and where conversations run long enough to repay that. An
    /// entry ending in `*` matches by prefix.
    pub reasoning_elide_models: Vec<String>,
    /// Take out of each tool's schema what says nothing to a model: the
    /// dialect, comments, an unreferenced identifier, a `title` that only
    /// restates a property's name. **Off by default.**
    ///
    /// Nothing a model might act on is touched — descriptions, examples,
    /// defaults, enums and constraints stay as written. Decided per
    /// conversation when it is first seen, and never for one that was already
    /// under way: the tool block sits at the front of the cached prefix and
    /// must not change part-way. On Claude Code's own tools it removes about
    /// 2% of the tool block; it exists for clients whose tools come from a
    /// schema generator.
    pub tools_compact: bool,
    /// Mark the tools a conversation does not use every turn `defer_loading`
    /// and add Anthropic's tool-search tool, so their schemas are not
    /// rendered into the prompt until the model searches for one. **Off by
    /// default.**
    ///
    /// Anthropic Messages to the first-party API only (gateways, Bedrock and
    /// Vertex refuse or gate the shape). Decided on a conversation's first
    /// request and held for its life, like [`Self::tools_compact`]; never
    /// applied when the client already defers, or to fewer than
    /// [`Self::tools_defer_min_tools`] tools. The tools named in
    /// [`Self::tools_defer_keep`] stay in the prompt. It changes what the
    /// model sees: a deferred tool takes one search before its first use.
    pub tools_defer: bool,
    /// The fewest tools a request must carry for `tools_defer` to act.
    pub tools_defer_min_tools: usize,
    /// Tools `tools_defer` never defers, compared lower-cased with leading
    /// underscores dropped: the ones an agent calls every turn, which would
    /// otherwise cost a search round each.
    pub tools_defer_keep: Vec<String>,
    /// Append [`Self::output_shaping_text`] to the instructions ahead of the
    /// conversation, as an experiment. **Off by default.** Anthropic Messages:
    /// the last `system` block. OpenAI Responses: the tail of `instructions`.
    /// OpenAI Chat: the leading `system`/`developer` message, or a `system`
    /// message put in front when there is none. Not applied on the websocket
    /// relay.
    ///
    /// The only setting that changes what the model is asked rather than how
    /// the request is carried. It goes after every `system` block, with no
    /// breakpoint of its own, so no cached byte before it moves; decided on a
    /// conversation's first request and held for its life (a conversation
    /// first seen part-way through is never treated), and
    /// [`Self::output_shaping_holdout_pct`] of conversations are held out so
    /// the statistics can compare the two arms. `max_tokens`, thinking and
    /// effort are left alone.
    pub output_shaping: bool,
    /// The share of conversations, in percent, that `output_shaping` holds
    /// out as the control arm. 30 to 100; 100 runs the experiment with nobody
    /// treated.
    pub output_shaping_holdout_pct: u8,
    /// The instruction `output_shaping` appends. Fixed per conversation from
    /// its first request, so changing it affects only conversations that
    /// start afterwards.
    pub output_shaping_text: String,
    /// Keep sending the `anthropic-beta` tokens a conversation has already
    /// sent. **Off by default.**
    ///
    /// A beta token can change how the provider renders the prompt, so a
    /// client that sends one on some turns of a conversation and not on others
    /// can lose its cache each time the set changes. With this on, a request
    /// carrying fewer tokens than the conversation has sent before goes out
    /// with all of them, in the order they were first seen. A token the client
    /// never sent in this conversation is never added. Anthropic Messages
    /// only.
    pub sticky_beta: bool,
    /// Put the server-side retrieve loop's hidden rounds back into the
    /// conversation on every later turn. **Off by default.** Anthropic
    /// Messages only, and only with `retrieve_execution = "server"`.
    ///
    /// The loop answers `optscale_kompressor_retrieve` itself and hands the
    /// client only the model's final answer, so the fetched text never reaches
    /// the client's history. On the next turn the model sees the same marker
    /// and asks again, and every round re-reads the whole prompt. Measured on
    /// 30 days of Claude Code traffic (2026-11-16 to 2026-12-16): 62% of the
    /// fetches re-fetched a handle an earlier request had already fetched;
    /// 994 of 1,783 requests that fetched fetched nothing new, spending 1,249
    /// rounds. Promotion (`keep_inline`) does not stop it deep in a
    /// conversation: it puts the content back where it was elided, which
    /// rewrites everything after it, and at Opus 5.5 prices that takes about
    /// thirty fetches to repay.
    ///
    /// With this on, each answered exchange (the assistant turn that called the
    /// tool and the tool results) is remembered per conversation, byte for
    /// byte as it went upstream, anchored on the message it followed. Every
    /// later request whose history still holds that message and the answer
    /// after it has the exchange spliced back at the same place. The prompt is
    /// then what the provider was shown during the round, the fragment stays
    /// in context, and the splice is the same on every later turn, so it is
    /// cached like any other history. A conversation whose history no longer
    /// matches — rewound, compacted, or seen by another process — simply goes
    /// without, which is how every conversation behaved before this existed.
    pub retrieve_replay: bool,
    /// What to do on the turn that finds the provider's cache gone. See
    /// [`ColdRecompact`].
    pub cold_recompact: ColdRecompact,
    /// How far past the cache lifetime a request must arrive before
    /// `cold_recompact = "predicted"` calls the cache gone. A wrong call
    /// rewrites a live prefix, so the margin is what keeps a slow clock or a
    /// late response from being read as a lapse.
    #[serde(with = "humantime_serde")]
    pub cold_recompact_margin: Duration,
    /// On a recompacted turn, also replace a file read that a later read of
    /// the same file contains. **Off by default**, and does nothing unless
    /// [`Self::cold_recompact`] is on.
    ///
    /// An agent that reads lines 40 to 60 of a file and later reads the whole
    /// of it carries the twenty lines twice for the rest of the session. The
    /// earlier read is replaced by a marker that says the file was read again
    /// and keeps a handle to what it held. Decided only where the walker can
    /// tell which lines each read asked for — Anthropic Messages, for a read
    /// tool taking a path, an `offset` and a `limit`.
    pub superseded_reads: bool,
    /// On a recompacted turn, also compress as source a file read nothing has
    /// touched for [`Self::matured_quiesce_turns`] assistant turns. **Off by
    /// default**, and does nothing unless [`Self::cold_recompact`] is on.
    ///
    /// Function bodies go behind handles and signatures stay, whatever
    /// `enable_code_aware` says for the provider: a profile turns that off
    /// because a body elided from a file in use is fetched straight back, and
    /// a file the conversation has finished with is where it is not.
    pub matured_reads: bool,
    /// Assistant turns a file must go unread and unwritten before a read of it
    /// is matured. Five is where Headroom's audit of its own traffic put it
    /// (the next touch of a file came a median of four turns later); it has
    /// not been measured here.
    pub matured_quiesce_turns: u32,
    /// Assistant turns after which a read is matured however recently its file
    /// was touched again.
    pub matured_max_hold_turns: u32,
    /// The smallest read worth maturing, in bytes.
    pub matured_min_bytes: usize,
    /// Keep an Anthropic conversation's cached prefix alive while the client
    /// is busy running a tool. **On by default**; only Anthropic Messages
    /// traffic is ever pinged, so this is in effect Anthropic's default, and
    /// `false` here or under `[proxy.providers.anthropic]` turns it off.
    ///
    /// An agent that waits on a long build or test run outlives the provider's
    /// five-minute cache entry, and its next request writes the whole
    /// conversation again at 25x the price of reading it. A read refreshes the
    /// entry, so after a response that stopped on `tool_use` (or on `end_turn`
    /// with a background task running, under
    /// [`Self::cache_keep_warm_background_pings`]) the proxy re-sends
    /// that request every [`Self::cache_keep_warm_interval`] with `max_tokens`
    /// of 0 until the client's next request arrives, at most
    /// [`Self::cache_keep_warm_max_pings`] times. Each ping is billed as cache
    /// reads and nothing else, and is filed as its own `proxy_requests`
    /// row with `keep_warm = 1` so the cost is in the bill.
    ///
    /// Replayed over the request logs of seven 89-task Harbor runs on Claude
    /// Opus 5.5, it would have saved $1.84–$3.00 per run (5–9%) against what
    /// expiry and one-hour writes actually cost, net of $0.34–$0.58 of pings.
    /// Measured live on one such run: cache-write spend per agent step −20% and
    /// cache-loss turns 13 → 2, for 25 pings costing $0.15.
    ///
    /// Anthropic only. OpenAI does not bill cache writes on the models Codex
    /// runs, and Codex seldom idles past five minutes: on archived Codex runs
    /// the expiry a ping could prevent came to about 0.35% of the bill, less
    /// than the pings would cost. There the lever is
    /// [`Self::prompt_cache_retention`]. Not armed for a
    /// request that asked for one-hour entries, which do not need it, nor for
    /// one whose `thinking` has a token budget, since `max_tokens` cannot go
    /// below the budget without changing the cache key.
    pub cache_keep_warm: bool,
    /// Whether a ping asks for no output at all (`max_tokens: 0`), the shape
    /// the provider documents for this, rather than for one token.
    ///
    /// On, a ping still asks for one token where zero is known to be refused:
    /// for a request with structured output or a forced tool call, and for an
    /// hour after an upstream answered a zero-token ping with a 400, that ping
    /// going again for one token at once. So this is an escape hatch, not a
    /// tuning knob: `false` is for an upstream that takes zero and does not
    /// refresh the cache entry for it, which no refusal would reveal.
    pub cache_keep_warm_zero_tokens: bool,
    /// How long after the cached request started the first keep-warm ping goes
    /// out, and after each ping the next. Below the provider's five-minute TTL
    /// with room for a slow ping, which is why the shipped 270s is not 299s;
    /// zero and anything from five minutes up are rejected.
    #[serde(with = "humantime_serde")]
    pub cache_keep_warm_interval: Duration,
    /// The most pings one wait may send: 11 at 270s is about 50 minutes, which
    /// covers every pause in those seven runs bar one (4,924 s, of 192).
    pub cache_keep_warm_max_pings: u32,
    /// The most pings for a wait on a background task, and `0` to not keep
    /// those warm at all.
    ///
    /// Claude Code can run a command in the background and end its turn on
    /// `end_turn`; the model is woken by a notification when the job is done.
    /// Those waits are kept warm too, while the conversation has a background
    /// task it has started and not yet been told has finished. In the second
    /// keep-warm run they were 13 of 30 pauses past five minutes, every one a
    /// miss.
    ///
    /// This wait can be a dead end: an agent that gives its final answer with
    /// a job still running never sends another request, and 0–4 conversations
    /// a run did. That was the reason for a lower cap, four pings (about 20
    /// minutes), and it priced the wrong way round. A ping costs 0.1x the
    /// prefix; the wait it fails to bridge is re-written at 2x, because
    /// `cache_ttl = "adaptive"` moves the conversation to one-hour entries on
    /// that very request — so one bridged wait pays for about 19 pings, and a
    /// dead end at 11 costs at most seven more than one at 4. Measured on the
    /// 89-task run of 2026-10-30 (`14-37-11`): three background waits of 26,
    /// 43 and 60 minutes outran four pings and re-wrote 97,535 tokens at the
    /// one-hour price, about $0.76, where the pings to bridge them would have
    /// cost about $0.12; trailing pings after a conversation's last request
    /// came to $0.03–$0.11 a run across the three final runs. It ships at 4
    /// again (about 20 minutes) with keep-warm on by default, so a deployment
    /// that never chose the feature does not leave conversations that have
    /// ended pinging for 50 minutes; [`Self::cache_keep_warm_max_pings`] also
    /// caps it.
    pub cache_keep_warm_background_pings: u32,
    /// Stop a wait's pings short of its cap once a ping is no longer worth
    /// its price. **On by default**; `false` sends every ping up to the caps.
    ///
    /// A ping costs the prefix at the read price and pays only if the client
    /// comes back behind it, so the proxy counts how many pings into a wait
    /// clients return — a tool wait and a background wait apart — and leaves
    /// unsent the ping whose chance of a return, with the pings after it, no
    /// longer beats `read / (write - read)`: about 4% at Claude Opus 5.5
    /// prices, 2.6% under `cache_ttl = "adaptive"`, where a lapse is written
    /// again at the one-hour price. The caps above still apply, and a wake
    /// due at a known time is pinged to it regardless.
    ///
    /// Measured on 30 days of Claude Code traffic to 2026-12-24 with the caps
    /// at 11 and 4: of 317 waits that reached a fifth ping, six came back
    /// before the eleventh and none after it, and the 295 that ran all eleven
    /// cost 71% of everything spent on pings (about 4% of the input bill).
    ///
    /// The counts are held in memory and start empty with the process. Until
    /// about eight waits have outlived a given ping with no return behind it,
    /// that ping is still sent, so a fresh process behaves as the caps say.
    /// Returns are counted for 32 pings into a wait; past that no ping is
    /// sent while this is on.
    pub cache_keep_warm_learned_stop: bool,
    /// Stop pinging a background wait in a conversation whose earlier
    /// background waits did not come back. Off by default.
    ///
    /// Each background wait the proxy arms (or would have armed, had this
    /// held it back) is scored at the conversation's next request: it came
    /// back if that request arrived before its pings ran out or within one
    /// interval of the last, and did not otherwise. A later background wait
    /// gets no pings when at least two have been scored and the
    /// Laplace-smoothed share that came back, `(back + 1) / (scored + 2)`, is
    /// under a third;
    /// the first background wait of a conversation is always pinged as
    /// before. The rule and its constants are in `keepwarm::Prior`.
    ///
    /// Replayed over 20 days of interactive Claude Code traffic
    /// (`scripts/harbor/keepwarm-replay.py`, 2026-11-05 to 11-24) it changed
    /// nothing: no conversation had a second background wait after one that
    /// did not come back, and 1,254 of the 1,274 trailing pings the current
    /// rule sends follow a `tool_use`, which this does not touch. It is here
    /// for agent runs, where a dead-end background wait is the common case.
    pub cache_keep_warm_background_prior: bool,
    /// Send one ping [`Self::cache_keep_warm_one_hour_delay`] after a request
    /// whose every cache marker asks for an hour and that stopped on
    /// `tool_use`. Off by default.
    ///
    /// Such a request is otherwise not pinged at all: its entry outlives any
    /// pause eleven pings would cover. One read just before the hour is out
    /// keeps it for another, for the price of one read, against a rewrite at
    /// 2x if the client comes back after the hour. Replayed over the same 20
    /// days it would have sent two pings and bridged nothing: no `tool_use`
    /// wait on one-hour entries lasted past 55 minutes and came back.
    pub cache_keep_warm_one_hour: bool,
    /// When the [`Self::cache_keep_warm_one_hour`] ping goes out, counted from
    /// the start of the request it repeats. Must be above zero and below the
    /// hour, or the entry has lapsed before the ping reads it.
    #[serde(with = "humantime_serde")]
    pub cache_keep_warm_one_hour_delay: Duration,
    /// The most conversations kept warm at one moment, and `0` for no limit.
    ///
    /// Each one holds the request it re-sends — the whole prompt as this proxy
    /// sent it — until its wait ends or its pings run out, and nothing else
    /// bounded how many did: the per-wait caps above limit how long a timer
    /// lives, not how many live together. Past the limit a new wait is not
    /// armed and its cache is left to lapse; a conversation already being
    /// kept warm is unaffected. Deployment-wide, like the interval and the
    /// caps: it is one map for every provider.
    ///
    /// 1,024 is not a measurement: no deployment has been seen near it. It is
    /// where a number has to be — at a megabyte a prompt, about a gigabyte
    /// held — and it was set by review (2026-11-22), not after an incident.
    pub cache_keep_warm_max_conversations: usize,
    /// How many retrieve rounds may be **answered** in one request.
    ///
    /// The metric counts one more than this. Reaching the cap does not end the
    /// exchange: the next call is answered with `retrieval budget exhausted` so
    /// the model learns it has run out rather than being cut off mid-turn, and
    /// that refusal is a round trip too, so `proxy_requests.retrieve_rounds`
    /// reads `retrieve_max_rounds + 1` on a request that spent the budget.
    /// Documented here because a metric that exceeds its own configured cap
    /// reads as a bug to everyone who meets it for the first time.
    pub retrieve_max_rounds: u32,
    pub retrieve_max_tokens_per_request: u32,
    /// Answer a retrieve call with the other handles of the same tool output
    /// too, within `retrieve_max_tokens_per_request`. **Off by default.**
    ///
    /// A model that has just asked for one handle has said what it is working
    /// on, and the other elisions of the same output are the obvious next
    /// asks. On the 89-task run of 2026-10-12, 71 of 181 retrieve rounds were
    /// second-or-later, and a multi-round request billed 102,011 prompt tokens
    /// against 56,577 for a single-round one (DESIGN §20 item 13). Attaching
    /// only ever extends a round the proxy builds itself, after the model's
    /// call, so no byte the provider has cached moves. Whether the rule would
    /// have attached what the next round asked for is what
    /// `scripts/bench/sibling-rounds.py` measures on a capture.
    pub retrieve_attach_siblings: bool,
    /// Which gate decides whether a handle-bearing compression ships:
    /// `fixed` (`engine.min_elision_saving_chars`, the default) or `net_cost`
    /// ([`Self::net_cost_gate`]). Only `recoverable` mode mints handles, so
    /// only it is gated.
    ///
    /// The fixed 4,000 characters was fitted at $0.03 a retrieve round, and a
    /// round re-reads the whole prompt: at 300K tokens it costs about $0.06
    /// before output. The net-cost gate loosens on a short conversation and
    /// tightens on a long one. It decides each message once, against the
    /// prompt size the provider last billed for the conversation, and replays
    /// that decision on every later turn so the message's bytes never move.
    /// The pins live in memory: a restart re-decides what it forgot.
    pub elision_gate: ElisionGate,
    /// The net-cost gate's configuration; see `kompressor_engine::gate`.
    /// Cache read and write prices come from the provider's price list for
    /// the request's model, not from here.
    pub net_cost_gate: kompressor_engine::gate::NetCostModel,
    /// Ceiling on everything kept inline for one request, as a percent of the
    /// tokens the engine looked at. 0 disables the ceiling.
    ///
    /// The per-message guard in the engine asks whether *this* message is worth
    /// keeping whole; this asks whether the set has grown too large. They catch
    /// different things, and the second exists because the first cannot see the
    /// difference. That guard prices a single turn and commits to every
    /// remaining one: measured across four runs of one terminal-bench task, a
    /// decision that looked like 2.4x forfeit-to-protected when it was taken
    /// cost 80.7x over the 34 turns it then applied to, and the guard still had
    /// roughly 13x headroom. A share of the context bounds the total however
    /// many individually-reasonable decisions produce it, and scales with the
    /// conversation rather than needing a number per deployment.
    ///
    /// **Calibrated, not derived**, unlike `KEEP_INLINE_MAX_FORFEIT`, which it
    /// backs up. That one is now the provider's measured cache discount and
    /// refuses any single decision that does not pay; this one is a blunt
    /// ceiling on the total, for the case where many individually-paying
    /// decisions still add up to a prompt that is mostly protected content.
    ///
    /// Observed peaks are 17.9%, 26.9% and 37.5% of context as one, two and
    /// three messages were kept, so 40 has about two points of headroom and
    /// will bind on the next promotion. That is tighter than intended -- the
    /// economics cross nearer 55% of context at the scale measured -- and it is
    /// left at 40 only because the per-message guard, now derived rather than
    /// guessed, is the bound that should be doing this work. Raise it if this
    /// one starts refusing decisions the other one passed.
    pub keep_inline_max_percent: u32,
    pub stream_buffer_bytes: usize,
    /// How long the streamed relay may hold frames back while it decides
    /// whether a turn is its own. **Zero — off — and it should stay off.**
    ///
    /// It was added because the keepalive is an SSE comment and a client may
    /// ignore comments when judging a stream idle; one agent gave up after five
    /// minutes having been sent thirty of them. Flushing early would let it see
    /// real frames instead.
    ///
    /// The first benchmark run with it enabled at 45s failed outright, and the
    /// reasoning that justified it was wrong. It looked like the same trade the
    /// byte bound makes. It is not: the byte bound fires only after the model
    /// has produced 256 KiB, by which point the turn is plainly not a bare tool
    /// call, while this fires on a timer with *nothing* buffered — precisely the
    /// window in which a reasoning model is about to emit one. It did:
    ///
    /// ```text
    /// error=unsupported call: optscale_kompressor_retrieve
    /// Incomplete response returned, reason: max_output_tokens
    /// Invalid 'input[14].arguments': string too long ... got 1552051
    /// ```
    ///
    /// The flush handed the retrieve call to a client that never declared the
    /// tool; the model then ran to its output cap building a 1.5 MB argument,
    /// and the next request was rejected. One run, 52 minutes, task failed.
    ///
    /// The mechanism is kept, and tested, because the problem it was aimed at is
    /// real — but nothing should enable it without a way to keep a retrieve call
    /// from being flushed with the rest.
    #[serde(with = "humantime_serde")]
    pub stream_buffer_timeout: Duration,
    /// How much the relay may hold once a turn is known to be a retrieve turn.
    ///
    /// Unlike [`Self::stream_buffer_timeout`] this one ships on, because the
    /// hazard that kept that one off does not apply: reaching this bound drops
    /// our own call rather than flushing it to a client that cannot answer it.
    /// The cost of reaching it is one lost interception — the model asks again
    /// next turn — against a five-minute hang and a full retry, which is what
    /// no bound bought on two requests of one measured run.
    ///
    /// `0` disables it.
    pub stream_intercept_bytes: usize,
    /// How long interception may run. `0` disables it.
    ///
    /// Has to sit below the client's own first-byte timeout to be worth
    /// anything, since the relay sends nothing the client counts as activity
    /// while it holds. Measured: legitimate retrieve rounds took ~14 s, and the
    /// client gave up at exactly 300 s.
    #[serde(with = "humantime_serde")]
    pub stream_intercept_timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub stream_keepalive: Duration,
    /// How much model *content* the relay may hold while still waiting to see
    /// whether a retrieve call follows it.
    ///
    /// A reasoning model often says a sentence before it calls a tool — "I'll
    /// look at the omitted section" — and the relay used to read that sentence
    /// as proof the turn was not ours, hand the buffer over and relay the rest
    /// untouched. The `optscale_kompressor_retrieve` calls that followed then reached a
    /// client that never declared the tool, which answered `unsupported call`
    /// and lost the fragment. Measured against codex on `gpt-5.5`: 13 calls
    /// leaked in one session and nothing was fetched back, while the same
    /// commit on `gpt-6-sol` — which calls without narrating — retrieved 20.
    ///
    /// The cost is paid only where the benefit is possible: content is held
    /// solely on turns where the retrieve tool was actually injected, so a
    /// turn that could not retrieve streams as immediately as it ever did.
    /// Within such a turn, the first request's narration is discarded anyway
    /// when a retrieve round runs, so holding it costs nothing unless no call
    /// arrives — and then it costs this many bytes of delay, once.
    ///
    /// `0` restores the old behaviour: give up on the turn at the first byte
    /// of content.
    pub stream_content_grace_bytes: usize,
    /// Ask for usage on streaming completions so savings can be measured
    /// against what the provider actually billed.
    pub force_usage: bool,
    pub stale_read: bool,
    /// Relay a websocket upgrade to the upstream instead of letting it fall
    /// through. **On.**
    ///
    /// Codex opens `/v1/responses` over a websocket first. Off, the upgrade
    /// reaches the forward path as a plain GET, the upstream answers 405, and
    /// codex falls back to HTTPS after about eight seconds — where this proxy
    /// reads the body and compresses it. On, the upgrade is relayed and codex
    /// keeps the transport it asked for.
    ///
    /// # The table that used to justify shipping this off
    ///
    /// ```text
    ///            405s  fallbacks  relays  compression events  tokens saved
    ///   off        21          1       0                  23     1,768,634
    ///   on          0          0       1                   0             0
    /// ```
    ///
    /// Read that as history. Those zeroes are a property of the *first* relay,
    /// which only forwarded; this one compresses. `websocket::rewrite_frame`
    /// puts a `response.create` through the same engine the HTTP path uses —
    /// that frame shape carries a whole request in one JSON message — and
    /// relays everything else byte for byte. The measurement was taken before
    /// that existed and was never re-run after it landed, which is the one
    /// number missing from this comment.
    ///
    /// # What relaying still costs
    ///
    /// Two things, both structural rather than unfinished work.
    ///
    /// **No provider usage.** The relay never reads a `response.completed`, so
    /// `prompt_tokens`, `cache_read_tokens` and the rest are filed null rather
    /// than zero. Traffic on this transport is compressed and *unmeasured*:
    /// cost reports and the Harbor token table have nothing to say about it,
    /// which is why a relayed sweep is read on frame counts instead.
    ///
    /// **No retrieve loop.** The tool is deliberately not offered here — a
    /// capture of a live codex session says why, and DESIGN §12.5b carries it —
    /// so an elided fragment comes back through `piggyback`, on the *next*
    /// frame rather than inside the turn.
    ///
    /// # Why it is on
    ///
    /// Because the fallback was never ours. With this off, every token saved on
    /// the codex path depends on a client choosing to retry over HTTPS after
    /// its own transport fails; a build that drops that retry, or ships with it
    /// disabled, reaches the provider over a socket an off relay does not touch
    /// — nothing compressed, every health check green, no error anywhere.
    /// On, that case is compressed, and the cost is that its tokens are not
    /// counted.
    ///
    /// Turning it off is still a supported, one-variable decision for an
    /// operator who would rather have the numbers:
    /// `KOMPRESSOR__PROXY__WEBSOCKET_RELAY=false`.
    ///
    /// # It does not touch the HTTP path
    ///
    /// This gates exactly one branch, behind `websocket::is_upgrade`, which
    /// needs both `Connection: upgrade` and `Upgrade: websocket`. An ordinary
    /// request matches neither and is routed, compressed, measured and offered
    /// the retrieve loop exactly as before. The two transports run side by
    /// side; enabling one has never disabled the other.
    pub websocket_relay: bool,
    /// Age past which a provider-cached prefix is assumed lapsed. **Zero — off
    /// — and that is the shipped default.**
    ///
    /// The proxy already has a signal that is evidence rather than inference:
    /// the provider telling it, for this exact prefix, that it read nothing
    /// from cache. That one needs no configuration and is always on. This is
    /// the other half — assuming a prefix went stale because it has not been
    /// used for a while — and it is a guess about someone else's eviction
    /// policy.
    ///
    /// The two mistakes do not cost the same. Wrongly cold rewrites a live
    /// prefix and the provider re-reads everything after the first changed
    /// byte at full price; on the workloads measured here 90–100% of the
    /// billed prompt is cache reads, so that turns the cheapest part of a
    /// request into the most expensive. Wrongly warm leaves a saving
    /// unclaimed and breaks nothing. Hence off unless an operator knows their
    /// provider's TTL and wants it.
    ///
    /// Anthropic's default is five minutes and its extended one an hour; set
    /// this *below* whichever applies, never above.
    #[serde(with = "humantime_serde")]
    pub prefix_cache_ttl: Duration,
    /// Where the proxy saves what it remembers about each conversation, so a
    /// restart does not forget it. **Empty — off — and that is the shipped
    /// default.**
    ///
    /// The prefix tracker's freeze watermark, cache evidence, learned
    /// conversation identities and fetch history, the cold-turn read ledger,
    /// the pinned tool order and beta tokens, and the tool-compaction
    /// decision: every per-conversation decision that changes the bytes sent
    /// upstream. Without them, every conversation open across a restart is
    /// new to the next process, which freezes it to the client's marker and
    /// sends bytes the provider holds in compressed form: one lost prefix per
    /// open conversation. Hashes, counts, flags and fragment handles only —
    /// never message text (DESIGN §12.10).
    ///
    /// Written atomically on graceful shutdown and every
    /// [`Self::state_save_interval`], read once at start. A file that is
    /// missing, unreadable, or written by another format version is ignored
    /// with a log line and the proxy starts with nothing remembered. One
    /// path per process: two proxies writing one file overwrite each other.
    pub state_path: String,
    /// How often the state file is rewritten while serving, so a crash loses
    /// at most this much. `0s` writes only on graceful shutdown.
    #[serde(with = "humantime_serde")]
    pub state_save_interval: Duration,
    /// Whether the state file is read at start. On by default; it does
    /// nothing unless [`Self::state_path`] is set. The rollback: `false`
    /// starts every process with nothing remembered, as before the file
    /// existed, and ignores what the file holds. The file is still written.
    pub state_load: bool,
    pub upstreams: Vec<Upstream>,
    pub default_upstream: String,
    pub allow_insecure_upstream: bool,
    /// See [`InterceptConfig`]. Off unless its `listen` is set.
    pub intercept: InterceptConfig,
    /// Settings that apply to one provider's traffic only, keyed `anthropic`
    /// (Messages) or `openai` (Chat Completions and Responses). See
    /// [`ProviderOverrides`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderOverrides>,
}

/// The tools `proxy.tools_defer` keeps in the prompt unless configured
/// otherwise: the file, shell and planning tools coding agents call every
/// turn, as Claude Code, opencode and Codex spell them, and Claude Code's own
/// `ToolSearch`, which loads tools nothing else can reach.
pub const DEFAULT_TOOLS_DEFER_KEEP: [&str; 16] = [
    "bash",
    "read",
    "write",
    "edit",
    "multiedit",
    "apply_patch",
    "glob",
    "grep",
    "ls",
    "task",
    "todowrite",
    "todoread",
    "webfetch",
    "notebookedit",
    "skill",
    "toolsearch",
];

/// What `proxy.output_shaping` asks for unless configured otherwise: shorter
/// prose, and nothing taken from the work itself. It names what to leave out
/// rather than a length, so code, commands and tool calls are not squeezed.
pub const DEFAULT_OUTPUT_SHAPING_TEXT: &str = "Keep answers concise. Do not restate the \
     question, repeat what a tool returned, or summarise work already shown; \
     state the result and anything the user must act on. Code, commands and \
     tool calls are as long as they need to be.";

impl Default for ProxyConfig {
    fn default() -> Self {
        ProxyConfig {
            enabled: true,
            compress: true,
            min_tokens: 512,
            compress_timeout: Duration::from_secs(2),
            compress_timeout_cached: Duration::from_secs(10),
            max_body_bytes: 64 * 1024 * 1024,
            guard_thinking: GuardMode::Observe,
            guard_upstream_body: GuardMode::Observe,
            upstream_connect_timeout: Duration::from_secs(10),
            upstream_read_timeout: Duration::from_secs(600),
            upstream_reconnect_interval: Duration::from_secs(300),
            retrieve_tool: RetrieveTool::Auto,
            frozen_prefix: FrozenPrefix::Marker,
            cache_ttl: CacheTtl::Default,
            prompt_cache_retention: PromptCacheRetention::Default,
            prompt_cache_key: PromptCacheKey::Client,
            tools_order: ToolsOrder::Client,
            sticky_beta: false,
            retrieve_replay: false,
            reasoning_elide_models: Vec::new(),
            tools_compact: false,
            tools_defer: false,
            tools_defer_min_tools: 12,
            tools_defer_keep: DEFAULT_TOOLS_DEFER_KEEP
                .iter()
                .map(|name| name.to_string())
                .collect(),
            output_shaping: false,
            output_shaping_holdout_pct: 50,
            output_shaping_text: DEFAULT_OUTPUT_SHAPING_TEXT.to_string(),
            cold_recompact: ColdRecompact::Off,
            cold_recompact_margin: Duration::from_secs(60),
            superseded_reads: false,
            matured_reads: false,
            matured_quiesce_turns: 5,
            matured_max_hold_turns: 25,
            matured_min_bytes: 2_048,
            cache_keep_warm: true,
            cache_keep_warm_zero_tokens: true,
            cache_keep_warm_interval: Duration::from_secs(270),
            cache_keep_warm_max_pings: 11,
            cache_keep_warm_background_pings: 4,
            cache_keep_warm_learned_stop: true,
            cache_keep_warm_background_prior: false,
            cache_keep_warm_one_hour: false,
            cache_keep_warm_one_hour_delay: Duration::from_secs(55 * 60),
            cache_keep_warm_max_conversations: 1_024,
            retrieve_execution: RetrieveExecution::Server,
            retrieve_max_rounds: 3,
            retrieve_max_tokens_per_request: 16_384,
            retrieve_attach_siblings: false,
            elision_gate: ElisionGate::Fixed,
            net_cost_gate: kompressor_engine::gate::NetCostModel::default(),
            keep_inline_max_percent: 40,
            stream_buffer_bytes: 256 * 1024,
            stream_buffer_timeout: Duration::ZERO,
            stream_intercept_bytes: 1024 * 1024,
            stream_intercept_timeout: Duration::from_secs(90),
            stream_keepalive: Duration::from_secs(10),
            stream_content_grace_bytes: 8192,
            force_usage: true,
            stale_read: true,
            // Off: on this costs every token of compression on the codex path.
            websocket_relay: true,
            // Off: an age rule is a guess, and guessing cold is the expensive
            // mistake. The observed-zero-cache-read signal needs no config.
            prefix_cache_ttl: Duration::ZERO,
            // Off: a file on disk is a deployment's decision to make.
            state_path: String::new(),
            state_save_interval: Duration::from_secs(60),
            state_load: true,
            upstreams: Vec::new(),
            default_upstream: String::new(),
            allow_insecure_upstream: false,
            intercept: InterceptConfig::default(),
            providers: BTreeMap::new(),
        }
    }
}

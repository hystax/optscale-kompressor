# Prompt-cache savings: design

**Status: proposed; nothing here is built.** This is the design for the next
round of savings from Anthropic's prompt cache. It starts from what 14 days of
real traffic lost, not from what the API offers, and it is laid out in tiers
that can be executed one step at a time.

It applies to both lines of the code, which differ (§3.3):

| Line | Version | State of cache management |
|---|---|---|
| `main` | 2.8.1 | keep-warm with the learned stop, adaptive TTL, `first_seen`, `cold_recompact`, `retrieve_replay` |
| `feat/komporessor-next` | 3.1.1 (`f8cf9d4`) | the above, plus the two-stage compression timeout, `state_path`, the stability guards, `tools_defer`, output shaping |

Every claim is tagged with how it is known:

- **[measured]**: computed from `/var/lib/kompressor/stats.db`, 14 days to
  2026-12-29. Appendix A has the method.
- **[replayed]**: a rule simulated over that log. An estimate, not a live result.
- **[runs]**: computed from saved Harbor runs with full request bodies (§2.5).
- **[docs]**: stated by Anthropic's documentation. §13 has the links.
- **[code]**: read from this repository at `f8cf9d4`.
- **[unverified]**: an assumption. Each one names the step that tests it.

## Contents

1. [Summary](#1-summary)
2. [What the traffic loses today](#2-what-the-traffic-loses-today)
3. [Rules the design has to respect](#3-rules-the-design-has-to-respect)
4. [The plan at a glance](#4-the-plan-at-a-glance)
5. [Tier 0: configuration and release](#5-tier-0-configuration-and-release)
6. [Tier 1: instruments](#6-tier-1-instruments)
7. [Tier 2: thinking-prefix safety](#7-tier-2-thinking-prefix-safety)
8. [Tier 3: remember compressed messages](#8-tier-3-remember-compressed-messages)
9. [Tier 4: keep-warm state across restarts](#9-tier-4-keep-warm-state-across-restarts)
10. [Tier 5: the sibling gate](#10-tier-5-the-sibling-gate)
11. [Tier 6: experiments](#11-tier-6-experiments)
12. [Considered and not proposed](#12-considered-and-not-proposed)
13. [Documentation](#13-documentation)
14. [Appendix A: method](#appendix-a-method)
15. [Appendix B: open questions](#appendix-b-open-questions)

## 1. Summary

Cache handling is already close to what the API allows. Losses with a cause
this design can act on come to about 5% of the bill, and the largest is not a
caching rule at all: it is compression running out of time.

| Mechanism | Tier | Worth, 14 days | Share of bill | Basis |
|---|---|---:|---:|---|
| Give a cached conversation longer to compress | 0 | $93.5 | 2.8% | [measured] |
| Cap keep-warm at 4 pings | 0 | $3–25 over the learned stop, depending on restarts | 0.1–0.7% | [replayed] |
| Record what the provider says about the cache | 1 | none directly | n/a | [docs] |
| Do not invalidate thinking blocks | 2 | risk, not saving | n/a | [docs] |
| Remember compressed messages | 3 | makes the first row hold at any size; median 0.23 s off a large turn | n/a | [measured] |
| Save the learned stop across restarts | 4 | $4–8 once the cap is 4; $9–30 at cap 11 | 0.1–0.9% | [replayed] |
| Hold a parallel start for its sibling | 5 | $21.4 | 0.6% | [replayed], and 0.6% again in [runs] |
| Defer tools beside a client that already defers | 6 | part of $221.6 | up to 6.5%; 7.2% before search costs in [runs] | [measured] ceiling |
| Recompact on a predicted lapse | on hold | **nothing in 23 live recompactions** | 0% | [runs] |

The rows overlap and must not be added up. The tool row is a ceiling on the
spend it touches, not a forecast.

**Read this before starting:** the live service already runs
`compress_timeout = "10s"`, so most of the first row has already been stopped
on this machine. Since 2026-12-29 it also runs 3.1.1, which has
`compress_timeout_cached`, so step 0.1 is done here and the global value can go
back to 2 s (with 10 s it also applies to a first compression). The loss is
still open for any other deployment of `main` or of a release up to 3.1.0.

## 2. What the traffic loses today

### 2.1 The bill

14 days of Anthropic Messages traffic, at list prices **[measured]**. A
subscription does not pay these amounts; they are weights for comparing causes.

| Part | Cost | Share |
|---|---:|---:|
| Cache reads (keep-warm pings included, $167.5) | $1,198.7 | 35.3% |
| One-hour cache writes | $891.9 | 26.2% |
| Output | $852.1 | 25.1% |
| Five-minute cache writes | $417.2 | 12.3% |
| Uncached input | $39.4 | 1.2% |
| **Total** | **$3,399.2** | |

### 2.2 Where cache writes come from

| Source | Cost | Can caching reduce it? |
|---|---:|---|
| New turns, one-hour | $521.4 | only by writing less: compression |
| First request of a conversation | $297.3 | partly: Tier 5 |
| New turns, five-minute | $233.3 | only by writing less |
| Prefix lost and written again | §2.3 | yes |
| Turns with a retrieve round (rounds summed) | $57.6 | see §2.4 |
| Side requests with a shorter history | $34.6 | no: these are new content |

### 2.3 Prefix lost and written again

| Cause | Turns | Cost | Answer |
|---|---:|---:|---|
| Compression timed out; the original went out | 75 | $81.8 | Tier 0, Tier 3 |
| The turn after such a timeout | 52 | $11.7 | same |
| Idle for more than an hour | 34 | $54.8 | on hold, §11.2 |
| Under five minutes, other causes | 166 | $3.0 | Tier 1 names them |
| Idle for 5 to 60 minutes | 2 | $1.2 | none needed |

By model, timeouts and the turns after them cost $58.3 on Opus 5.6, $22.2 on
Fable 5.2 and $13.0 on Opus 5.5.

About 238 requests timed out, on six of the 14 days. The timeouts are not
random: compression time grows with the conversation.

| Tokens examined | Requests | p50 | p90 | p99 | Over 1 s |
|---|---:|---:|---:|---:|---:|
| under 50K | 7,865 | 35 ms | 237 ms | 695 ms | 34 |
| 50K–150K | 16,817 | 234 ms | 761 ms | 1,657 ms | 864 |
| 150K–300K | 393 | 774 ms | 1,598 ms | 1,974 ms | 120 |

No finished row is over 2 s because the old 2 s limit cut those off. The real
tail is longer than this table shows.

### 2.4 Questions this analysis closed

- **Retrieval does not lose the cache.** An earlier reading put about $21 of
  loss on the turns after a retrieval. That compared the next turn with a sum
  over several rounds. Against round 0 of the same request, from
  `retrieve_round_usage`, 10 of 49 turns fall short, for $1.04. Round rows
  exist for only 49 of 345 such turns, all since 2026-12-27.
- **Five-minute gaps are handled.** Only $1.2 was lost to pauses of 5 to 60
  minutes. Keep-warm and `cache_ttl = "adaptive"` cover them.
- **Client-side drift is small.** Turns under five minutes apart where only the
  client changed something cost about $7.

### 2.5 Estimates made before building anything

46 saved Harbor runs (2026-11-20 to 2026-12-26) keep every request body as the
client sent it and as it went upstream, beside their own `stats.db`: 6,022
conversation requests, about $158 at list prices, on Opus 5.5, Opus 5 and
Opus 4.8. They
answer questions the live log cannot, because it holds no bodies **[runs]**.

| Tier | Question | Answer | Effect on the plan |
|---|---|---|---|
| 0 | Does a cap of 4 pings hurt agent runs? | In 11 keep-warm runs, one of 204 bridged pauses is lost, about $0.10 | the cap is safe to try |
| 0 | How often does compression time out? | Never; the slowest took 381 ms on short histories | no information; use live data |
| 1 | Which `system` block changes? | Only block 0, `x-anthropic-billing-header`, in 5,595 consecutive pairs | step 1.2 is mostly answered |
| 2 | How often does the proxy change history it already sent? | 2 of 5,595 pairs; one was ahead of a thinking block, on Opus 5.5, and returned 200 | exposure comes from long live sessions, not from normal compression |
| 3 | How much compression work is repeated? | 92% of the history text was already seen on the previous turn | AC-3.4 is realistic |
| 4 | What does a restart cost? | The runs hold no restart | no information |
| 5 | Do parallel starts miss a shared opening? | 28 of 427 starts were parallel with an **identical** opening, 17 missed it, $0.97, 0.6% of spend; waits 0.46 s at the median and 1.15 s at most | confirms the live estimate with content instead of size |
| 6.1 | Are there large tools nobody calls? | Five tools take about 8,000 tokens per request and were called 3 times in 6,022 requests: $11.3, 7.2% | the best remaining prize |
| 6.1 | Does loading a deferred tool cost the cache? | 99 loads mid-conversation, none lost any | the mechanism is cache-safe |
| 6.2 | What does recompaction remove? | 23 predicted recompactions on the real API changed no message already sent | on hold |

For Tier 3, the live log gives the same picture from token counts: a turn adds
4.1% to a prompt of 50K–150K tokens and 1.7% to a larger one **[measured]**.

**What this does not replace.** The runs are short agent tasks with 12 to 14
tools, none of them on Opus 5.6 or Fable 5.2. They say nothing about thinking
blocks on the models that reject a changed prefix, and nothing about whether a
model works as well with fewer tools in view. Those still need the **[live]**
steps.

**A fault found on the way, now fixed.** The offline cache simulators
(`crates/kompressor-proxy/tests/support/cachesim.rs` and
`scripts/bench/replay-bodies.py`) counted a newly loaded deferred tool as a
change to `tools` and billed a full rewrite. The real API billed none in 99
cases. They now leave a deferred tool out of the prefix and count it where the
conversation refers to it. Over 35 captured task runs, losses blamed on `tools`
fell from 101 to 2, and the simulated input saving moved from 21.4% to 22.1%.
The two that remain are real: another trial with the same first message, on
another model and with a different `Read` definition.

## 3. Rules the design has to respect

### 3.1 How the cache works

| # | Rule | Source |
|---|---|---|
| R1 | Order is `tools`, `system`, `messages`. A change invalidates its level and everything after it | [prompt caching][pc-inval] |
| R2 | Writes happen only at a breakpoint. Reads look back at most 20 positions from each one; a run of parallel tool calls counts as one | [prompt caching][pc-lookback] |
| R3 | At most four breakpoints, automatic caching included | [prompt caching][pc-auto] |
| R4 | A read restarts a five-minute entry's life at no extra cost | [prompt caching][pc] |
| R5 | A five-minute hit does not count when a one-hour marker after it misses, so changing TTL rewrites the prefix | [mixed TTLs][pc-mixed] |
| R6 | An entry can be read only after the first response **starts** | [prompt caching][pc-limits] |
| R7 | `max_tokens: 0` reads or writes the cache and bills no output | [pre-warming][pc-prewarm] |
| R8 | Dropping a thinking block changes the cached prefix from that block on | [invalidation][pc-inval] |

Prices, as multiples of the input price ([pricing][pricing]):

| Model | Read | Write, 5 min | Write, 1 h | Input per MTok |
|---|---:|---:|---:|---:|
| Fable 5.2 | 0.025x | 1.25x | 2x | $8 |
| Opus 5.6, Opus 5.5 | 0.05x | 1.25x | 2x | $4 |
| Sonnet 5.6, Sonnet 5.5 | 0.05x | 1.25x | 2x | $2 |
| Haiku 5.5, up to 100K tokens | 0.1x | 1.25x | 2x | $0.10 |

On every model above but Haiku, **one avoided five-minute write pays for 25 to
50 reads of the same tokens**. That is why this design goes after writes.

### 3.2 Thinking blocks now depend on the prefix

This is the newest constraint, and nothing in the code checks it **[code]**.
The existing `guard_thinking` only asserts that a thinking block's own bytes go
out as they came, not that what precedes it is unchanged.
On models with preserved thinking, each thinking block records what came before
it. If `system`, `tools` or an earlier message changes, later blocks become
invalid ([prefix checks][pt-checks]).

| Model | A failed check, by default |
|---|---|
| Fable 5.2, Mythos 5.2 and 5.1, Opus 5.6, Sonnet 5.6 | 400 error |
| Opus 5.5, Sonnet 5.5, Haiku 5.5, Fable 5.1 | 400 error, or the stale block reaches the model |

- The API compares what was **sent**, so sending the same compressed bytes on
  every turn is safe.
- `cache_control`, effort and `tool_choice` are not compared.
- `thinking.block_binding.prefix_mismatch_behavior: "drop_block"` (the setting
  is nested, not top-level) avoids the error, but the dropped
  blocks also cost the cache from that point ([what dropping costs][pt-drop]).
- A proxy must not hide the error, and must return `input_transformations` to
  the caller ([libraries, proxies and gateways][pt-proxy]).

**What the traffic shows.** 288 requests went out with history this proxy had
changed: 119 on Opus 5.6, 102 on Fable 5.2 and 67 on Opus 5.5. All 288 returned
200 **[measured]**. The installed Claude Code contains code that sets
`prefix_mismatch_behavior` itself, so the blocks may be getting dropped
silently **[unverified: step 1.5]**. It is also possible that those requests
had no thinking block after the change.

### 3.3 What each branch has

Paths are under `crates/kompressor-proxy/src/`, except `config/`, which is in
`crates/kompressor-core/src/`.

| Piece | Where | `main` | next |
|---|---|:-:|:-:|
| `compress_timeout` | `handler/compress.rs` | yes | yes |
| `compress_timeout_cached` | `handler/rewrite.rs`, `time_to_compress` | no | yes |
| Learned keep-warm stop | `keepwarm/returns.rs` | yes | yes |
| `cache_keep_warm_max_pings` | `config/proxy.rs` | yes | yes |
| `cold_recompact` | `recompact.rs` | yes | yes |
| `state_path` | `persist.rs` | no | yes |
| Stability guards | `guard.rs` | no | yes |
| `tools_defer` | `tooldefer.rs` | no | yes |
| `diagnostics`, `input_transformations` | none | no | no |
| Sibling gate, message memo | none | no | no |

### 3.4 Invariants for every tier

- **I1. Same history, same bytes.** What is sent for messages `0..k` does not
  depend on what follows `k`.
- **I2. Fail open.** A new mechanism that errs forwards what would have been
  sent without it. It never causes a failed request.
- **I3. Decide once per conversation.** Anything that changes `tools` or
  `system` is decided on the first request and then held.
- **I4. First-party only for new fields.** A field Anthropic added is sent only
  to `api.anthropic.com`, never to Bedrock, Vertex or a gateway, until checked.
- **I5. Off until its gate passes.** A change to what the model sees ships off.
- **I6. No message text in statistics or state files.**

## 4. The plan at a glance

```
Tier 0 ──▶ Tier 1 ──▶ Tier 2 ──┬──▶ Tier 3 ──┐
config     instruments  safety  ├──▶ Tier 4 ──┼──▶ Tier 6
release                         └──▶ Tier 5 ──┘    experiments
```

| Tier | Name | Model sees a change | Size | Decision at its exit |
|---|---|---|---|---|
| 0 | Configuration and release | no | none | is the timeout loss gone? |
| 1 | Instruments | no | medium | are thinking blocks being lost? |
| 2 | Thinking-prefix safety | no | small to medium | observe or enforce |
| 3 | Remember compressed messages | no | large | on by default? |
| 4 | Keep-warm state across restarts | no | small | n/a |
| 5 | Sibling gate | no | medium | on by default? |
| 6 | Experiments | **yes** | per experiment | go or stop, each |

Tiers 3, 4 and 5 are independent of each other.

**Rules in every tier**

1. `make check` is green before and after every step.
2. A step is one commit or one small pull request.
3. A step marked **[live]** costs money or quota. It is run by hand, with
   approval, and is never part of `make check`.
4. If a criterion cannot be met, change it here with the reason. Otherwise the
   tier is not finished.
5. Every new setting is added to `config/proxy.rs`, `config/env.rs` and
   `tests/fixtures/keys.txt` (all in `kompressor-core`) and to DESIGN §13 in
   the same commit.

## 5. Tier 0: configuration and release

**Goal.** Stop the largest known loss without writing code.

**Entry gate:** none.

**Steps**

| # | Step | Branch | Output |
|---|---|---|---|
| 0.1 | Release the current branch, which carries `compress_timeout_cached` | next | a release later than 3.1.0 |
| 0.2 | If `main` must ship first, set `compress_timeout = "10s"` in its packaged configurations | `main` | a one-line change per file |
| 0.3 | Set `cache_keep_warm_max_pings = 4` in the live configuration, and restart | both | `/etc/kompressor/config.toml` |
| 0.4 | After seven days, change the default and the packaged value from 11 to 4 if AC-0.3 holds | both | `config/proxy.rs`, DESIGN §12.10 |

**Why not cherry-pick `f8cf9d4` onto `main`?** A dry run conflicts in
`handler/compress.rs`, `config/env.rs`, `config/env_tests.rs`, the Cargo files
and `module-size.json`, and one file it changes does not exist on `main`. Step
0.2 gets most of the benefit. Its cost is that a **first** compression may also
wait up to 10 s, where the two-stage timeout keeps that at 2 s.

**Why 4 pings?** 497 waits got at least one ping in the 11.3 days before the
learned stop was live. 346 of them were on one-hour entries: 252 of those
clients came back within the hour and none after it, so their pings bridged
nothing, and since 2026-12-25 such a wait is no longer pinged at all
**[measured]** (`keepwarm/plan.rs`).
The replay therefore covers the other 151, the five-minute waits
**[replayed]**. Only 21 of those clients ever came back, 16 of them between 5
and 60 minutes later.

| Rule | Pings | Cost | Rewrites avoided | Net |
|---|---:|---:|---:|---:|
| Cap 11, no learned stop | 1,511 | $77.8 | $21.1 | −$56.7 |
| Cap 4, no learned stop | 565 | $29.7 | $15.0 | −$14.6 |
| Learned stop, cap 11, counts reset every 24 h | 759 | $39.3 | $13.9 | −$25.3 |
| Learned stop, cap 11, counts reset every 72 h | 386 | $18.5 | $10.0 | −$8.5 |
| Learned stop, cap 11, counts kept | 231 | $11.9 | $11.0 | −$0.9 |
| Learned stop, cap 4, counts reset every 24 h | 353 | $19.0 | $13.9 | −$5.0 |
| Learned stop, cap 4, counts reset every 72 h | 218 | $11.4 | $10.0 | −$1.4 |
| **Learned stop, cap 4, counts kept** | 175 | $9.6 | $11.0 | **+$1.5** |

On interactive traffic keep-warm about breaks even at best; what a rule decides
is how much it wastes on clients that never return. With the learned stop on,
cap 4 is better than cap 11 by $2.4 when the counts survive and by $20.3 when
they are reset daily, because the cap bounds what a restart costs while the
rule learns again. Four pings bridge about 23 minutes, and the cap loses no
pause the learned stop would have bridged. The sample is small: one pause
decides a row's "avoided" column by $1–2.

An earlier version of this table counted all 497 waits as five-minute ones and
showed $310–350 of rewrites avoided and a net of about +$230. That overstated
the value of pinging by the one-hour waits, which need no ping.

Agent runs with long builds can differ; the Harbor runs behind the value 11 had
such waits, on five-minute entries. Leave the learned stop on: it is what stops
the dead ends below the cap.

**Acceptance criteria**

- **AC-0.1**: over seven days, `optimization_events` rows with
  `outcome = 'timed_out'` are under 0.1% of Anthropic requests. On `main`, which
  does not write that outcome, count streams with no `optimization_events` row
  and a wait before the provider at or above the configured timeout.
- **AC-0.2**: rewrites caused by timeouts are under 0.2% of the bill (2.8% today).
- **AC-0.3**: `scripts/harbor/keepwarm-replay.py` over the new week, run with
  `--max-pings 4` and `--max-pings 11`, shows cap 4 at least equal on net.
- **AC-0.4**: pauses of 5 to 60 minutes cost under 0.2% of the bill.

**Exit gate**

| Result | Decision |
|---|---|
| All hold | go to Tier 1 |
| AC-0.1 fails | raise `compress_timeout_cached` to 20 s, and move Tier 3 ahead of Tier 2 |
| AC-0.3 or AC-0.4 fails | go back to 11 and rely on Tier 4 |

**Rollback:** restore the two values and restart.

## 6. Tier 1: instruments

**Goal.** Replace inference about cache misses and lost thinking with the
provider's own answer.

**Entry gate:** Tier 0's settings are live.

### 6.1 What the provider can say

**Cache diagnostics** ([docs][diag]). A request that carries
`diagnostics: {"previous_message_id": <id or null>}` gets back, in
`message_start`, the first place it differs from that earlier request. The
page's curl examples send no beta header, but it does not say none is needed
and its SDK examples use the beta client **[unverified: step 1.7]**.

| `diagnostics` in the response | Cache read | Meaning | Filed as |
|---|---|---|---|
| `null` | high | hit | `match` |
| `null` | low or zero | same prompt, no entry: expired or evicted | `match`, scored as a lapse |
| `model_changed`, `system_changed`, `tools_changed`, `messages_changed` | low | the request changed | the type, with its token estimate |
| `cache_miss_reason: null` | any | comparison unfinished | `pending` |
| `previous_message_not_found` | any | no fingerprint to compare | `not_found` |
| `unavailable` | any | another parameter changed, or history too long | `unavailable` |

It compares requests as they went **upstream**, so it covers the proxy's own
rewrites as well. It arrives with the response, so it can score a prediction
but never make one. Fingerprints are kept only briefly, so a long pause may
answer `not_found`.

**Input transformations** ([docs][pt-watch]). With the beta header
`thinking-binding-controls-2026-08-01`, the response lists, as
`thinking_mismatch_allowed`, every thinking block that was let through after
failing the check. That dropped blocks are listed too is not stated
**[unverified: step 1.5]**.

### 6.2 Design

- **Passive first.** Claude Code can already send both, depending on its own
  settings. Read them whenever they are present; add nothing before step 1.8.
- **Where it is read.** `stream/usage.rs` already parses `message_start`. The
  same frame carries the message `id`, `diagnostics` and possibly
  `input_transformations`. `nonstream.rs` reads the same fields from the body.
- **Where it is stored.** New optional fields on `PrefixObservation`, set when
  `Recorder::finish` runs. They live inside the existing `prefix_json` column,
  so no schema migration is needed.

| Field | Type | Content |
|---|---|---|
| `provider_diff` | string | the "Filed as" value above |
| `provider_missed` | integer | `cache_missed_input_tokens`, when given |
| `thinking_dropped` | integer | blocks dropped |
| `thinking_mismatched` | integer | `thinking_mismatch_allowed` entries |
| `mismatch_policy` | string | the client's `thinking.block_binding.prefix_mismatch_behavior`: `error`, `drop_block` or unset |

- **Active mode**, only if passive data is too thin:
  `proxy.cache_diagnostics = "passive" | "inject"`, default `passive`. Under
  `inject`, a first-party request with no `diagnostics` of its own gets one,
  with the last upstream message id of the conversation. The id is kept in
  memory beside the drift tracker's entry. A client's own value is never
  replaced. A 400 that names the field is retried without it and remembered,
  as `retention::Guard` does for OpenAI's fields.
- **Not injected:** the `thinking-binding-controls` header. The set of active
  beta headers can itself affect the prompt ([diagnostics][diag-reasons]), so
  adding one may cost a cache miss **[unverified: step 1.7]**.

### 6.3 Steps

| # | Step | Files |
|---|---|---|
| 1.1 | Add `scripts/bench/cache-ledger.py`: the tables of §2 from any `stats.db`, with a self-test in `make bench-selftest` | `scripts/bench/` |
| 1.2 | Find which `system` block changes every turn, and leave it out of the drift comparison (below) | `drift/segments.rs` |
| 1.3 | Read `diagnostics` and the message id, streamed and not | `stream/usage.rs`, `nonstream.rs`, `handler/recorder.rs` |
| 1.4 | Store the fields, and show them on the `/prefix` page beside the proxy's own `drift_in` and `drift_out` | `kompressor-stats/src/context.rs`, `prefix.rs` |
| 1.5 | Read `input_transformations`, and the client's `prefix_mismatch_behavior` | same |
| 1.6 | Record per-tool size: tool **name** and rendered bytes, once per distinct tool list | `drift/segments.rs`, stats |
| 1.7 | **[live]** Three-request probe: does adding the thinking header, or `diagnostics`, change `cache_read_input_tokens`? | a script under `scripts/bench/` |
| 1.8 | Add `inject`, only if AC-1.3 fails | `handler/outbound.rs`, config |

**Step 1.2 comes first because the drift tracker is blind on `system` today.** It
reports a client change there on 24,290 of 24,297 compared turns, while the
cache keeps hitting **[measured]**. So one block changes on every request and is
not part of what the provider caches. In the saved runs the only
block that ever changed is the first, `x-anthropic-billing-header` **[runs]**. It
changed on 23 of 5,595 pairs there and on nearly every turn in live traffic, so
confirm on two live turns with `KOMPRESSOR_BODY_CAPTURE` that it is the same one. Until then a real change to `system` cannot be told from the noise.

Step 1.6 stores tool names, which can reveal a private MCP server. Keep it
behind a setting that is off by default, and state this in `docs/STATISTICS.md`.

**Probe for step 1.7.** One short conversation, a prefix of about 5,000 tokens,
five-minute markers. Request A writes. Request B is identical and must read.
Request C adds the field or header and nothing else. If C reads as much as B,
the addition is free. Repeat with a fresh prefix for each addition.

### 6.4 Acceptance criteria

- **AC-1.1**: `cache-ledger.py` over the 14-day copy reproduces §2.1 and §2.3
  within 1%.
- **AC-1.2**: fixture tests cover all six rows of the table in §6.1, streamed
  and not. A malformed `diagnostics` leaves the relayed bytes unchanged.
- **AC-1.3**: after seven days, at least 80% of continuing Anthropic turns
  carry a `provider_diff` other than `not_found`, `pending` or `unavailable`.
- **AC-1.4**: after step 1.2, where both speak, the provider and the drift tracker agree on
  whether the prompt changed on at least 95% of turns. Each disagreement is
  listed on the page.
- **AC-1.5**: response bytes to the client are identical with the feature on and
  off, asserted end to end. `input_transformations` reaches the client.
- **AC-1.6**: a test greps a populated `stats.db` and finds no message text.
- **AC-1.7**: step 1.7's result is written into this document.
- **AC-1.8**: after step 1.2, the drift tracker reports a `system` change on under
  5% of compared turns, and a test shows a real edit to `system` is still seen.

**Exit gate**

| Result | Decision |
|---|---|
| Blocks dropped or mismatched on turns the proxy rewrote | Tier 2 is urgent: do it next, in `enforce` |
| None, with at least 50 rewritten turns observed | Tier 2 in `observe`; Tiers 3–5 can start |
| Too few rewritten turns to tell | Tier 2 in `observe`, and use Tier 2's probe |

## 7. Tier 2: thinking-prefix safety

**Goal.** The proxy never invalidates a thinking block without knowing it.

**Entry gate:** steps 1.2–1.5 are live.

### 7.1 Which transforms are exposed

| Transform | Changes sent history? | Today |
|---|---|---|
| Ordinary compression under `first_seen` | no, same bytes each turn | safe |
| Timeout falling back to the original | yes | Tier 0, then Tier 3 |
| `cold_recompact` | yes, all of it | live: `observed`, which has never fired |
| `superseded_reads`, `matured_reads` | yes, on a cold turn | off |
| `stale_read` without `first_seen` | yes | withheld under `first_seen` |
| Inline promotion of a fetched fragment | yes, from that message on | on |
| Retrieval with `retrieve_replay = false` | yes: the hidden rounds vanish on the next turn | **shipped default**; on in the live config |
| Restart without `state_path` | yes: compressed history goes out as the original | **shipped default** |
| Compacting, deferring, shaping, tool order | decided on the first request | safe while the decision is remembered |

The two in bold are inferred from the rule and the code. No failure has been
observed **[unverified: step 2.1]**.

### 7.2 Design

A third guard, `proxy.guard_thinking_prefix = "off" | "observe" | "enforce"`,
default `observe`, beside the two in `guard.rs`.

It trips when all of these hold:

1. the model is in a list of models with preserved thinking;
2. the proxy changed an already sent message, or `tools` or `system`
   (`drift_out`, with `history_out_at` for the position);
3. an assistant message after that position holds a `thinking` or
   `redacted_thinking` block. An **empty** `thinking` text still counts: the
   signature is what is checked.

`guard.rs` compares the outgoing body with the client's. This guard must
compare it with what was **sent last turn**, which is why it reads the drift
tracker.

Under `enforce`, prevent rather than repair:

| Cause | Action |
|---|---|
| `cold_recompact`, `superseded_reads`, `matured_reads` | do not recompact this conversation |
| Inline promotion | leave the marker; the model can fetch again |
| Timeout | send the remembered prefix (Tier 3) |
| Anything else | send as is, count it, log the cause |

The proxy does not set `drop_block` itself. That would hide the error from the
caller, which the docs advise against ([proxies][pt-proxy]), and lose the cache.

### 7.3 Steps

| # | Step |
|---|---|
| 2.1 | **[live]** Probe on Opus 5.6 with `prefix_mismatch_behavior: "error"`: (a) same compressed bytes twice, (b) compressed then original, (c) a retrieve round, then the next turn without it |
| 2.2 | The model list in one place, with a test that every model the price table knows is classified |
| 2.3 | The guard in `observe`, its counter on the Maintenance page |
| 2.4 | Check `cold_recompact` and promotion against the guard before they decide |
| 2.5 | `retrieve_replay = true` in the packaged Anthropic settings, if 2.1(c) fails |
| 2.6 | A `state_path` in the packaged configurations (next branch only) |
| 2.7 | `enforce` as the default, once `observe` has run for seven days without a false trip |

### 7.4 Acceptance criteria

- **AC-2.1**: probe results are recorded here: (a) 200, and the outcomes of (b)
  and (c).
- **AC-2.2**: one test per row of §7.1 marked "yes" trips the guard. One per
  safe row does not.
- **AC-2.3**: with `enforce`, a cold turn on Opus 5.6 with thinking in its
  history goes out unchanged. On Opus 5, which has no such check, it is
  recompacted.
- **AC-2.4**: over seven live days in `observe`, every trip matches a recorded
  cause.
- **AC-2.5**: no request that carried thinking is answered "bound to a different
  conversation" because of the proxy.
- **AC-2.6**: the guard adds under 1 ms at p99 on a 1 MB body.

**Exit gate**

| Result | Decision |
|---|---|
| 2.1(b) returns 400 | `enforce` ships as default |
| 2.1(b) returns 200 with blocks dropped | `enforce`, and price the lost cache |
| 2.1(b) returns 200, nothing dropped | keep `observe` and re-test each quarter |

**Rollback:** `guard_thinking_prefix = "off"`.

## 8. Tier 3: remember compressed messages

**Goal.** Compress each message once, so that a long conversation cannot time
out on history it has already compressed.

**Entry gate:** AC-0.1 measured.

### 8.1 Why

The engine goes through every message after the freeze on every request
**[code]**, although for the same history the answer is the same (I1). At
50K–150K tokens that is 234 ms at the median and 1.66 s at p99 **[measured]**.
A longer timeout hides this; it does not remove it.

### 8.2 Design

A bounded table in the proxy process, from a message to what it became.

**Key**

| Part | Why |
|---|---|
| Conversation scope (tenant, upstream, family, model) | no sharing between tenants |
| Chained hash of messages `0..=i` as the client sent them | cross-turn folding makes a message depend on those **before** it |
| Fingerprint of the effective engine options and mode | a setting change must miss |
| Hash of per-request decisions for `0..=i`: frozen floor, inline set, read ledger, gate pins | each can change the output |

Use a 128-bit hash. The existing 64-bit FNV chain is fit for telling
conversations apart, but a collision here would send the wrong text. The
existing chain also stops at 64 messages (`IDENTITY_DEPTH`) and cannot be
reused.

**Value:** the emitted text, its handles, its statistics, and whatever the
cross-turn fold needs to continue from here.

**Use**

1. Find the longest run of remembered messages from the start.
2. Restore the fold's state at that point, and compress only what follows.
3. Refresh the lifetime of every handle in the restored part. If any fragment
   is gone from the store, treat the message as not remembered.
4. Store new results only when the body is sent, as `commit_recompaction` does.

**On a timeout**, send the remembered prefix and the new tail uncompressed,
rather than the client's whole original. The loss falls from the whole history
to one turn's tail. The untouched tail must then **stay** uncompressed on later
turns, recorded as a decision for those messages, or the next turn rewrites it.

**Bounds**

| Setting | Default | Meaning |
|---|---|---|
| `proxy.message_memo` | `false` until the gate passes | on or off |
| `proxy.message_memo_bytes` | 256 MiB | oldest conversation out first |

The table holds message text **in memory only**. It is never written to
`state_path` (I6). After a restart the first turn recompresses everything once.

### 8.3 Steps

| # | Step |
|---|---|
| 3.1 | Benchmark: replay a captured long conversation and report engine time per turn. This is the baseline |
| 3.2 | Make the fold state (`SeenText`, `elided_before`) something that can be saved and resumed at a message boundary |
| 3.3 | `compress_messages` accepts a starting state and returns per-message results |
| 3.4 | The table, its key and its bound, with no caller |
| 3.5 | Use it in the proxy behind the setting |
| 3.6 | Shadow check: on 1% of hits, also compress in full and compare. Count and log any difference |
| 3.7 | The timeout path sends the remembered prefix |
| 3.8 | **[live]** Seven days with the shadow check on |

### 8.4 Acceptance criteria

- **AC-3.1**: `make replay-diff` over a captured run shows byte-identical
  upstream traffic with the setting on and off.
- **AC-3.2**: a property test over random histories, options and split points:
  resumed output equals full output.
- **AC-3.3**: the test `a_message_compresses_the_same_however_much_follows_it`
  passes with the table on.
- **AC-3.4**: on the benchmark, p50 engine time at 50K–150K tokens falls by at
  least 70%, and p99 is under 500 ms.
- **AC-3.5**: changing any key part produces a miss. One test per part.
- **AC-3.6**: a swept fragment produces a recompression, never a handle that
  cannot be fetched.
- **AC-3.7**: with a forced timeout on turn N, turn N reads back at least the
  prefix of turn N−1, and turn N+1 at least that of turn N.
- **AC-3.8**: zero shadow differences over seven live days.
- **AC-3.9**: memory stays under the bound plus 10% in a test with 2,000
  conversations.

**Exit gate**

| Result | Decision |
|---|---|
| All hold | on by default; lower `compress_timeout_cached` back towards 5 s |
| Any shadow difference | off; the difference becomes a test before another attempt |
| AC-3.4 fails, the rest hold | keep 3.7 only, for its smaller loss on a timeout |

**Rollback:** `message_memo = false`. Output is identical, so no cache is lost.

## 9. Tier 4: keep-warm state across restarts

**Goal.** A restart does not make the proxy pay again to learn when clients stop
coming back.

**Entry gate:** `state_path` is available (next branch), and Tier 0.3 is decided.

**Why.** The counts live in memory only **[code]**. After the 2026-12-27
restart, eight waits ran all 11 pings with no return, $5.4, before the rule
stopped them **[measured]**. On the 11.3-day replay of five-minute waits (§5),
keeping the counts is worth $24.4 over a restart every day and $7.6 over one
every three days at cap 11 **[replayed]**. With cap 4 from Tier 0 that falls to
$6.5 and $2.9, which is why this tier is small.

**Design**

- Save `Returns` (for each of the two kinds of wait, two arrays of 32
  counters) and its save time in the state file,
  as a defaulted field, as `output_shaping` and `tool_deferral` are. The file
  version stays 1.
- Halve every counter for each 14 days of age, so old habits fade.
- Do not save timers, credentials or open waits. Those end with the process.
- Discard counts recorded under another `cache_keep_warm_interval`, since a
  counter's index means "this many intervals".

**Steps**

| # | Step |
|---|---|
| 4.1 | A serialisable record for `Returns`, with the interval it was counted at |
| 4.2 | Save and load through `persist.rs` |
| 4.3 | Fading by age |
| 4.4 | The counts and their age on the Maintenance page |

**Acceptance criteria**

- **AC-4.1**: after nine waits with no return, a save and a load, the next wait
  stops where it would have without the restart.
- **AC-4.2**: a state file from 3.1.1 loads; a new one loads in 3.1.1 with the
  field ignored.
- **AC-4.3**: a changed interval, or a malformed record, starts from empty
  counts, logs once, and keeps the rest of the file.
- **AC-4.4**: the file contains no conversation text, URL or credential. Extend
  `the_file_holds_no_conversation_text`.

**Exit gate:** none; ships on wherever `state_path` is set.
**Rollback:** `state_load = false`, or delete the file.

## 10. Tier 5: the sibling gate

**Goal.** When several conversations start together with the same opening, one
writes it and the rest read it.

**Entry gate:** Tier 1 live, so the effect can be read from the provider.

### 10.1 Why

An entry can be read only once the first response starts (R6). Clients that
start several agents at once write the same tools and system prompt several
times.

Over 14 days, 112 conversations started while a sibling with the same model and
opening size was still waiting for its first response. 108 of them missed the
opening **[measured]**. Holding them until that response began would have saved
**$21.4**, for a wait of 0.95 s at the median, 2.5 s at p90 and 2.6 s at most
**[replayed]**. The replay matched openings by size, not content, so step 5.1
confirms the figure.

### 10.2 Design

**Placement:** in `handler/mod.rs`, just before the first `outbound.send()`.
Retrieve rounds and pings never pass through it.

**Key:** tenant, credential hash, upstream, model, active betas, TTL, and a hash
of `tools` and the cacheable part of `system` as they go upstream.
Caches are separate per organization and workspace ([docs][pc-sharing]), so the
credential must be in the key. It is hashed in memory and never logged.

> The `system` block that changes on every request (step 1.2) must be left out of
> the key. Otherwise no two openings ever match.

**Rule**

```
on a conversation's first request, with an opening of at least 4,096 tokens:
  opening seen warm within its lifetime  -> send
  a leader is in flight for this key     -> wait for it, at most gate_max_wait
  otherwise                              -> become the leader and send

the leader releases everyone when its response headers arrive,
when it fails, or when it is dropped
```

- Followers are released **together**, not one at a time.
- The leader holds a guard that releases on drop, so a client that disconnects
  cannot strand anyone.
- If a leader fails, followers go at once. No new leader is elected.
- Headers arriving are taken as "the response has started" **[unverified: 5.5]**.

| Setting | Default | |
|---|---|---|
| `proxy.sibling_gate` | `"observe"` | `off`, `observe`, `on` |
| `proxy.sibling_gate_max_wait` | `"3s"` | then send anyway |

### 10.3 Steps

| # | Step |
|---|---|
| 5.1 | `observe`: compute the key, record what the wait would have been and whether the opening was missed |
| 5.2 | Seven days of `observe`; compare with $21.4 per 14 days |
| 5.3 | The gate itself, with its release guard |
| 5.4 | An end-to-end test on the mock provider, taught to serve an entry only after a first response has started |
| 5.5 | **[live]** Four simultaneous requests with one new 5,000-token opening, gate off and then on |
| 5.6 | Waits, releases and timeouts on the Maintenance page |

### 10.4 Acceptance criteria

- **AC-5.1**: `observe` finds at least 50% of the replayed saving. If not, stop.
- **AC-5.2**: on the mock provider, five parallel starts produce one write of the
  opening and four reads.
- **AC-5.3**: a leader that fails, times out or disconnects releases every
  follower within 50 ms.
- **AC-5.4**: no request waits longer than `sibling_gate_max_wait` plus 50 ms.
- **AC-5.5**: two credentials, tenants or models never wait for each other.
- **AC-5.6**: step 5.5 shows one write with the gate on.
- **AC-5.7**: a request that is not a conversation's first is never held.

**Exit gate**

| Result | Decision |
|---|---|
| All hold, and p90 wait is under 3 s | `on` in the packaged Anthropic settings |
| Saving confirmed but the wait is noticed | leave `observe` as default and document `on` for agent fleets |
| AC-5.1 fails | remove the gate and keep the measurement |

**Rollback:** `sibling_gate = "off"`.

## 11. Tier 6: experiments

Each changes what the model sees. Each is separate, ships off, and needs a
quality result before a cost one.

### 11.1 Defer more tools beside a client that defers

**Size of the prize.** 24,923 requests carried at least 12 tools that were not
deferred. All came from a client that already defers some. Their tools average
about 45K tokens and cost **$221.6** in cache reads **[measured]**, with tokens
estimated from bytes. `tools_defer` declines all of them, because it stops when
the client defers anything (`client_defers`) **[code]**.

**Why it stops there, and what has to be solved**

1. Claude Code has its own search tool, which knows only the tools Claude Code
   deferred. It would not find the ones the proxy defers **[unverified: E1.2]**.
2. Adding Anthropic's search tool beside it gives the model two search tools.
3. Each search is another pass over the prompt.
4. Changing `defer_loading` counts as changing `tools`
   ([docs][pt-defer]), so it must be decided on the first request (I3).
5. Loading a deferred tool keeps the prompt cache, but for the thinking prefix
   check (§3.2) a deferred tool becomes part of `tools` once something refers
   to it ([docs][pt-defer]). The cache result of §2.5 does not cover that.

**Break-even.** With `D` tokens deferred, `N` tokens of prompt, `r` the read
price and `o` the output of one search:

```
requests per search needed  >  (N·r + o·5) / (D·r)
```

At `N` = 150K, `D` = 25K, `o` = 150 and Opus prices, that is about 7 requests.
Deferring only tools that are rarely called is what makes it pay.

**What the saved runs add** (§2.5). `Workflow`, `Agent`, `ReportFindings`,
`ListAgents` and `Skill` cost 7.2% of spend and were called three times. Loading
a deferred tool never cost the cache. So the open question is not caching but
whether the model finds a tool when it needs one, and solves as many tasks.

**Free alternative, today:** disconnect unused MCP servers in the client. In 31
local transcripts from the last 14 days, 8 of 21 tool families account for
almost every call, and `Bash` alone for 84%.

| # | Step |
|---|---|
| E1.1 | From step 1.6: rank resident tools by bytes × requests, beside calls |
| E1.2 | **[live]** One request with the client's search tool, the server's, and one tool deferred by the proxy. Is it found? By which? |
| E1.3 | `tools_defer = "extend"`: defer a **named** list only, with the server's search tool |
| E1.4 | **[live]** Harbor comparison, off against on, at least three attempts per task |

**Go only if**

- **AC-E1.1**: the named tools make up at least 10K tokens, and are called in
  under 5% of conversations.
- **AC-E1.2**: the solve rate is not lower than the control by more than the
  spread between two control runs.
- **AC-E1.3**: input cost per solved task is at least 3% lower.
- **AC-E1.4**: turns per task rise by no more than 2%.
- **AC-E1.5**: no 400 naming `defer_loading` or an unresolved tool reference,
  including on `/compact` and Stop-hook requests.

### 11.2 Recompact on a predicted lapse: on hold

**Size of the prize.** 34 live turns came back after more than an hour and wrote
6.1M tokens again, for **$54.8** **[measured]**. Recompacting can only shrink
that write, not avoid it.

**Why it is on hold.** Saved runs already had `cold_recompact = "predicted"` on
Opus 5.5 against the real API. It fired 23 times and changed **no** message
already sent **[runs]**. Replaying three captures offline gives the same input
cost with it off, on, and on with `superseded_reads` and `matured_reads`
**[replayed]**.

The likely reason is that `first_seen` compresses each message as it arrives, so
nothing is left to remove later. One prediction in 23 was also wrong: the cache
was still warm. If a recompaction did change history, it would run into §3.2.

**What would reopen it:** a capture of a long live session, over 150K tokens and
idle for more than an hour, where an offline replay removes at least 15% of the
tokens written. The runs' lapsed prompts were 20K to 50K tokens, while the live
ones average about 180K, so this case is untested.

## 12. Considered and not proposed

| Idea | Result | Reason |
|---|---|---|
| One-hour marker on old history, five-minute on the tail | $17 worse without pings, $5 better with one ping | [replayed]; R5 makes every promotion a rewrite |
| Move one-hour conversations to five minutes with pings | $44 at best | [replayed]; assumes every wait can be pinged |
| Turn effort changes into [per-message effort][effort] | under $7 for all client drift | too small; adds a beta |
| Turn tool changes into [appended tool messages][midconv] | same | too small, and the proxy would write system messages for the client |
| A second breakpoint for the 20-block window | no such loss seen | parallel calls already count as one position |
| [Context editing][ctx-edit] to clear old tool results | not priced | invalidates the cache when it clears; overlaps with compression, which keeps a handle |
| Keep the shared opening warm between sessions | $19 in cold openings after a pause | most openings differ, 398 in 14 days |
| Message threads | no price change | and the proxy cannot compress history it never sees |
| Lower the 1,024-token ping minimum to 512 | none | no conversation here is that small |

## 13. Documentation

**Caching:** [prompt caching][pc] ·
[what invalidates it][pc-inval] ·
[lookback][pc-lookback] ·
[limits and availability][pc-limits] ·
[sharing][pc-sharing] ·
[mixing TTLs][pc-mixed] ·
[pre-warming][pc-prewarm] ·
[cache diagnostics][diag] ·
[tool use with caching][tool-cache] ·
[pricing][pricing]

**Thinking:** [preserved thinking][pt] ·
[prefix checks][pt-checks] ·
[watching production traffic][pt-watch] ·
[fixing a block bound to another conversation][pt-fix] ·
[changing tools or instructions][pt-change] ·
[proxies and gateways][pt-proxy] ·
[thinking context and caching][think-cache]

**Tools and context:** [tool search][tool-search] ·
[mid-conversation messages][midconv] ·
[per-message effort][effort] ·
[context editing][ctx-edit] ·
[release notes][relnotes]

**In this repository:** [DESIGN](../DESIGN.md) §5.12b (cache state), §12.3
(timeouts), §12.8 (guards), §12.10 (cache lifetime, keep-warm, recompaction,
state file), §12.11 (per-provider settings) ·
[STATISTICS](../STATISTICS.md) ·
[CLAUDE-DESKTOP](../CLAUDE-DESKTOP.md) (message threads)

## Appendix A: method

**Data.** A copy of the live `stats.db` made with SQLite's `.backup`. Rows of
`proxy_requests` with `api_family = 'anthropic_messages'` in the 14 days before
2026-12-29 17:19 UTC. The live database was only read.

**Prices.** §3.1's table. `cache_write_1h_tokens` is a **part** of
`cache_write_tokens`, so five-minute writes are the difference.

**Loss.** Per conversation and model, in time order, pings excluded:
`loss = min(previous prompt − this read, this write)`, counted above 1,000
tokens and only where `prefix_json.continues` is true. Turns with a retrieve
round, and the turns after them, are left out because their rows add up several
rounds.

**Timeouts.** A request with no `optimization_events` row. On the older binaries
in this window that is the only trace a timeout leaves; a wait of at least 1.9 s
before the provider confirms it.

**Keep-warm replay.** Every wait before 2026-12-27 that got at least one ping.
From that date the learned stop hides the waits it cut short. Only waits on
five-minute entries (`prefix_json.lifetime_s` of 300 on the request that armed
them) are replayed, since a wait on one-hour entries is no longer pinged. A ping
is due every 270 s until the client's next request; a pause is bridged when it
is longer than 300 s and ends within 300 s of the last ping sent. A ping is
priced as that wait's recorded pings were, an avoided rewrite at 1.25x less a
read. The learned stop is `keepwarm/returns.rs` with tool and background waits
counted together, because the log does not say which a wait was. 14-day figures
in §1 are the 11.3-day ones times 1.24.

**Sibling replay.** First requests only, grouped by model and `opening_bytes`,
with a leader's response taken to start at `first_head_ms`.

**Tokens from bytes.** 2.1 bytes per token for tools and system, fitted to one
opening: 143,987 bytes and 68,884 tokens.

**Saved runs.** Consecutive bodies of a conversation (same metadata, model and
first message) compared message by message with `cache_control` removed. Openings
matched on a hash of `tools` and `system` without block 0. Tool tokens use 2.1
bytes per token, fitted to the runs' own openings (39,322 bytes, 18,579 tokens).
Keep-warm caps compared with `scripts/harbor/keepwarm-replay.py`. Recompaction
replayed with `a_captured_run_replayed_through_both_arms`.

**Limits of the live log.** One user, one machine, mostly interactive Claude Code. The process
history covers only two starts, so restart costs are projected. Nothing here was
tested against the live API.

## Appendix B: open questions

| # | Question | Answered by | Blocks |
|---|---|---|---|
| Q1 | Are thinking blocks being dropped today? | 1.5, 2.1 | Tier 2's default |
| Q2 | Does adding a beta header or `diagnostics` cost a cache miss? | 1.7 | 1.8 |
| Q3 | Which `system` block changes every turn without costing the cache? | §2.5: the billing header; confirm in 1.2 | AC-1.4, Tier 5's key |
| Q4 | Which message id does a client hold after a retrieve round: the first round's or the last? | 1.3 | AC-1.3 on such turns |
| Q5 | Is an entry readable when headers arrive, or at the first event? | 5.5 | Tier 5 |
| Q6 | Can the client's search tool find a tool the proxy deferred? | E1.2 | §11.1 |
| Q7 | How often is the service restarted? | `process_starts`, from 2026-12-27 on | Tier 4's value |

[pc]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
[pc-auto]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#automatic-caching
[pc-inval]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#what-invalidates-the-cache
[pc-lookback]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#how-automatic-prefix-checking-works
[pc-limits]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#cache-limitations
[pc-sharing]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#cache-storage-and-sharing
[pc-mixed]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#mixing-different-ttls
[pc-prewarm]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#pre-warming-the-cache
[pricing]: https://platform.claude.com/docs/en/about-claude/pricing#prompt-caching
[diag]: https://platform.claude.com/docs/en/build-with-claude/cache-diagnostics
[diag-reasons]: https://platform.claude.com/docs/en/build-with-claude/cache-diagnostics#cache-miss-reason-types
[tool-cache]: https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-use-with-prompt-caching
[tool-search]: https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool
[pt]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking
[pt-checks]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks
[pt-watch]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks#watch-production-traffic
[pt-fix]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/fix-bound-to-a-different-conversation
[pt-drop]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/fix-bound-to-a-different-conversation#drop-block-cost
[pt-change]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/change-tools-or-instructions
[pt-proxy]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/change-tools-or-instructions#libraries-proxies-and-gateways
[pt-defer]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/change-tools-or-instructions
[think-cache]: https://platform.claude.com/docs/en/build-with-claude/thinking/reference/context-and-caching
[midconv]: https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages
[effort]: https://platform.claude.com/docs/en/build-with-claude/effort-per-message
[ctx-edit]: https://platform.claude.com/docs/en/build-with-claude/context-editing
[relnotes]: https://platform.claude.com/docs/en/release-notes/overview

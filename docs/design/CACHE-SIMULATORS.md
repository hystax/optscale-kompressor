# Cache simulators: improvements

**Status: proposed; nothing here is built.** This is the design for making the
offline cache simulators accurate enough to carry the decisions in
[CACHE-SAVINGS](CACHE-SAVINGS.md). It starts from what the simulators get wrong
when compared with the real API, not from a list of features.

Every claim is tagged as in CACHE-SAVINGS: **[code]** read from this repository
at `f8cf9d4` plus the uncommitted deferred-tool fix, **[runs]** computed from
the 46 saved Harbor runs, **[measured]** from the live `stats.db`, **[docs]**
from Anthropic's documentation, **[unverified]** an assumption.

## Contents

1. [Summary](#1-summary)
2. [What exists](#2-what-exists)
3. [What is wrong today](#3-what-is-wrong-today)
4. [Invariants](#4-invariants)
5. [S1: one price table](#5-s1-one-price-table)
6. [S2: keep-warm replay with the learned stop](#6-s2-keep-warm-replay-with-the-learned-stop)
7. [S3: calibration against recorded usage](#7-s3-calibration-against-recorded-usage)
8. [S4: cache model fixes](#8-s4-cache-model-fixes)
9. [S5: one model, two implementations](#9-s5-one-model-two-implementations)
10. [S6: provider behaviours the tiers need](#10-s6-provider-behaviours-the-tiers-need)
11. [Order of work](#11-order-of-work)
12. [Not proposed](#12-not-proposed)
13. [Appendix: method](#appendix-method)

## 1. Summary

| # | Work item | What it fixes | Needed by | Size |
|---|---|---|---|---|
| S1 | One price table | Four of six tables lack Opus 5.6, Sonnet 5.6 and Fable 5.2; a ping on Opus 5.6 is priced at twice its cost, on Fable 5.2 at four times | every dollar figure | small |
| S2 | Keep-warm replay with the learned stop | The script cannot replay the rule the live service runs | CACHE-SAVINGS AC-0.3 | medium |
| S3 | Calibration against recorded usage | Nothing checks the model against the real API; the deferred-tool fault was found by hand | every later change here | medium |
| S4 | Cache model fixes | 205 of 207 wrong misses come from expiry; parallel starts always hit; tokens are 28% low | Tier 5, dollar estimates | medium |
| S5 | One model, two implementations | The Rust and Python models differ in five ways | `make replay-diff` | small |
| S6 | Provider behaviours the tiers need | No mock can answer `diagnostics`, fail a thinking prefix check, or delay an entry | Tiers 1, 2, 5 | medium, per tier |

The headline number: over the saved runs, the Rust model's rules agree with the
real API on whether a continuing turn hit the cache for 5,370 of 5,580 turns
(96.2%). Of the 210 it gets wrong, 205 are one fault: it expires an entry the
real API still served **[runs]**. So the model is sound, pessimistic, and wrong
in one known place.

## 2. What exists

| Simulator | File | Used for | Clock | Unit |
|---|---|---|---|---|
| Rust cache model | `crates/kompressor-proxy/tests/support/cachesim.rs` | `tests/cachesavings.rs`: what a session costs through the proxy and direct | simulated, set by the test | content block |
| Python cache model | `scripts/bench/replay-bodies.py`, `PromptCache` | `make replay-diff`: gives the proxy plausible cache reads to act on | none; nothing expires | message |
| Keep-warm replay | `scripts/harbor/keepwarm-replay.py` | ping rules over a `stats.db` | the log's own times | wait |
| First change | `first_change` in `tests/cachesavings.rs` | names the segment where two upstream bodies differ | n/a | segment |

Price tables **[code]**:

| Table | Models it knows at their own price |
|---|---|
| `prefixcache/pricing.rs` (`CachePrices`) | Opus 5.5/5.6, Sonnet 5.5/5.6, Fable and Mythos 5.1/5.2 |
| `kompressor-stats/src/breakdown.rs` | the same |
| `tests/support/cachesim.rs` (`Prices`) | Opus 5.5, Sonnet 5.5; all else as Opus 5 |
| `scripts/harbor/prices.py` | Opus 5.5, Opus 5, Opus 4.8, Sonnet 5.5, Haiku 5.5; all else unpriced |
| `scripts/harbor/keepwarm-replay.py` (`read_rate`) | Opus 5.5, Sonnet 5.5, Fable and Mythos 5.1; all else 0.1x |
| `scripts/bench/sibling-rounds.py` | the same as `keepwarm-replay.py` |

## 3. What is wrong today

### 3.1 Against the real API

The upstream bodies of the 46 saved runs were billed through a Python port of
`cachesim.rs`, with their recorded times, and compared with the usage the real
API reported for the same requests **[runs]**. The appendix has the method.

| Turns | Count | Real read share | Simulated |
|---|---:|---:|---:|
| Continuing a conversation | 5,580 | 95.6% | 91.5% |
| First of a conversation | 472 | 63.9% | 59.0% |

Hit or miss, a hit being at least half the prompt read:

| | Simulated hit | Simulated miss |
|---|---:|---:|
| **Continuing, real hit** | 5,343 | 207 |
| **Continuing, real miss** | 3 | 27 |
| **First, real hit** | 287 | 41 |
| **First, real miss** | 18 | 126 |

Why the simulator missed where the API hit:

| Cause | Continuing | First |
|---|---:|---:|
| The entry had expired in the simulator, within an hour of being written at five minutes | 205 | 36 |
| The prefix was never written in this run | 2 | 4 |
| Expired, over an hour | 0 | 1 |

All 205 are in the `kompressor-250` to `kompressor-281` keep-warm and
recompaction runs. The likely cause is pings the capture does not hold: older
captures have no `keep-warm` lines, while their `stats.db` has the ping rows
**[unverified: S3.2]**. The second candidate is renewal (§8.1).

Where the simulator hit and the API missed, 18 are first requests. CACHE-SAVINGS
§2.5 counts 17 parallel starts that missed an identical opening in the same
runs, so this is almost certainly the entry that cannot be read until the first
response starts, which the model does not have.

Two changes that looked worthwhile made **no** difference on these runs:
counting a run of parallel tool calls as one lookback position, and a 512-token
minimum. They are still wrong against the documentation and are fixed in S4,
but they are not where the error is.

Bytes per real token: 2.9 on Opus 5.5 and 4.8, 2.74 on Opus 5, over whole
prompts. The model divides by 4, so its token counts are about 28% low.

### 3.2 Against the documentation and the code

| # | Fault | Where | Effect |
|---|---|---|---|
| F1 | No price for Opus 5.6, Sonnet 5.6, Fable 5.2, Mythos 5.2 | `cachesim.rs`, `prices.py`, `keepwarm-replay.py`, `sibling-rounds.py` | a ping costs 2x or 4x too much; `row_dollars` returns `None` |
| F2 | The learned stop is not modelled | `keepwarm-replay.py` | "current" sends 1,449 pings where the live rule would send about 231 **[measured]** |
| F3 | A hit renews the entry at the TTL of the request's next breakpoint, not the TTL it was written with | `cachesim.rs`, `bill` | a one-hour entry read under a five-minute marker shrinks to five minutes |
| F4 | An entry is readable the moment it is written | both models | parallel starts always hit; Tier 5 cannot be tested |
| F5 | Lookback counts blocks, not positions | both models | too short after parallel tool calls ([docs][pc-lookback]) |
| F6 | Lookback is 21 in Python, 20 in Rust | `replay-bodies.py` | the two disagree at the edge |
| F7 | Minimum cacheable prefix is 1,024 for every model | `cachesim.rs`; absent in Python | 512 on current models ([docs][pc-limits]) |
| F8 | Tokens are bytes over four | both | thresholds and dollars about 28% low |
| F9 | Only a block's own `cache_control` is a breakpoint in Rust; any depth in Python; top-level automatic caching in neither | both | a marker inside a `tool_result` is seen by one and not the other |
| F10 | The billing header is left out in Rust and kept in Python | `replay-bodies.py` | conversations do not share an opening in the replay |
| F11 | One block per message in Python, per content block in Rust | `replay-bodies.py` | lookback reaches 20 messages, not 20 blocks |
| F12 | More than four breakpoints, or a one-hour marker after a five-minute one, is accepted | both | the real API answers 400; the guards cannot be tested against the model |
| F13 | Doc comments point at `keepwarm.rs`, `kompressor_stats::cache::rates` and `HEADROOM-PLAN`, none of which exist | `keepwarm-replay.py`, `sibling-rounds.py` | misleading |

## 4. Invariants

- **V1. Deterministic.** The same bodies and times give the same usage. No wall
  clock, no random seed, no hash that differs between processes in anything
  written to disk.
- **V2. Pessimistic when unsure.** Where the provider's behaviour is not known,
  the model misses. A saving must not be an artefact of the model.
- **V3. Checked against the API.** A rule is added or changed only with a
  conformance vector (S5) and a calibration run (S3) before and after.
- **V4. Same ruler in both arms.** A change to token counting or prices applies
  to every arm of a comparison in the same commit.
- **V5. Standard library only** in the Python scripts, and no new dependency in
  the Rust test support.
- **V6. No provider, no spend** in anything `make check` runs.

## 5. S1: one price table

**Goal.** A model's price is written once.

**Design**

- A data file, `fixtures/anthropic-prices.json`: per model prefix, the input
  price per million tokens, the read multiplier, the output price, and for
  Haiku 5.5 the over-100K row. The two write multipliers (1.25 and 2) are
  top-level. A `checked` date and the source URL sit beside them.
- `scripts/harbor/prices.py` loads it and keeps `PRICE`, `row_dollars` and a new
  `read_rate(model)`. `keepwarm-replay.py` and `sibling-rounds.py` import from
  it and lose their own tables. `sibling-rounds.py` is in `scripts/bench/`, so
  it adds `scripts/harbor` to `sys.path` as `bench.py` does not need to.
- `cachesim.rs` reads the file with `include_str!` and builds `Prices` from it.
- The two production tables stay code, because they must not read a file at run
  time. One unit test in each crate asserts that every row of the file gives
  the same multipliers as `CachePrices::for_model` and as `breakdown.rs`.
- Longest prefix wins, and `anthropic/<id>` is priced as `<id>`, as today.
- An unknown model stays priced as the most expensive row in `cachesim.rs` (V2),
  and stays `None` in `row_dollars`, which callers already handle.

**Steps**

| # | Step |
|---|---|
| S1.1 | The file, with every model in `pricing.rs` plus Opus 5, Opus 4.8 and Haiku 5.5 |
| S1.2 | `prices.py` loads it; the two scripts import `read_rate` |
| S1.3 | `cachesim.rs` builds `Prices` from it |
| S1.4 | The two conformance tests against the production tables |

**Acceptance criteria**

- **AC-S1.1**: `grep -rn "claude-opus-5-5" scripts crates/*/tests/support` finds
  the model only in the data file and in tests.
- **AC-S1.2**: adding a model to `pricing.rs` without the file fails a test,
  and the reverse.
- **AC-S1.3**: `row_dollars` over the 14-day live copy returns no `None` for an
  Anthropic row and reproduces CACHE-SAVINGS §2.1 within 0.1%.
- **AC-S1.4**: `keepwarm-replay.py` prices the recorded pings of the 14-day copy
  within 2% of their own recorded usage ($168.6).

## 6. S2: keep-warm replay with the learned stop

**Goal.** `keepwarm-replay.py` can replay the rule the service runs, so that
CACHE-SAVINGS AC-0.3 compares what it says it compares.

### 6.1 What the live rule does **[code]**

`keepwarm/returns.rs`: for each kind of wait (tool, background), two arrays of
32 counters. `outlived[k]` counts waits still open when ping `k + 1` was due;
`returned[k]` counts those whose client came back before the ping after it.
Ping `k` is sent when the value of sending it, worked backwards from the last
ping the wait may send, is positive. The chance of a return starts from a prior
worth eight waits at twice the break-even chance.

### 6.2 Design

- **A port, not a re-derivation.** `Returns` with `record`, `chance` and
  `worth_sending` is ported line for line into the script. Arithmetic is
  `float`, as in Rust `f64`; `saturating_sub` becomes `max(0, …)`.
- **Shared vectors.** `fixtures/keepwarm-returns-vectors.json`: a list of
  `{records: [[kind, interval_s, after_s or null], …], asks: [[kind, ping,
  max_pings, read_ppm, write_ppm, expected], …]}`. `returns_tests.rs` runs
  them, and so does the script's self-test. A change to the rule that is not
  made in both fails `make check`.
- **Event order.** A wait's outcome is known to the live rule only when its
  client returns, or when the last tracked ping is long past. The replay
  therefore runs on a time-ordered queue of two events, "ping `k` of wait `w` is
  due" and "wait `w` ended", instead of the per-wait loop it has now. A ping
  decision sees exactly the counts recorded before its due time.
- **Kinds.** `tool_use` and `background` waits are counted apart, as live. An
  `unknown` wait is counted as `tool_use`, which is what it most often is and
  which keeps the background counts from being credited with returns they did
  not have. `--unknown-as background` gives the other bound.
- **Lifetime.** `prefix_json.lifetime_s` on the request that armed the wait
  where the row has it; the present inference from write splits where not.
- **Resets.** `--counts-reset-hours N` empties the counts every `N` hours, to
  price restarts without `state_path`. `--counts-reset-at-starts` empties them
  at each `process_starts` row instead, which is what happened.
- **Dollars.** Each rule's ping cost, avoided rewrites and net are also given
  in dollars, from S1. The input-equivalent columns stay for comparison across
  models.

New rows:

| Row | Rule |
|---|---|
| `learned` | `current` with the learned stop, counts kept |
| `learned/reset` | the same, with the reset the flags ask for |

`current` keeps its meaning: caps and the one-hour exemption, no learned stop.
The module documentation says so in its first paragraph.

### 6.3 Steps

| # | Step |
|---|---|
| S2.1 | The vectors file, generated once from the cases in `returns_tests.rs`, and the Rust test that reads it |
| S2.2 | The Python port and its self-test over the same vectors |
| S2.3 | The event queue, with `current` and the other existing rows unchanged on the 14-day copy |
| S2.4 | The `learned` rows, the reset flags and the dollar columns |
| S2.5 | `lifetime_s` from `prefix_json`; fix the stale references (F13) |

### 6.4 Acceptance criteria

- **AC-S2.1**: every vector passes in both languages.
- **AC-S2.2**: after S2.3, every existing row prints the same numbers as before
  on the 14-day copy, except ping cost, which changes with S1.
- **AC-S2.3**: on the 11.3 days before 2026-12-27, `learned` at cap 11 and at
  cap 4 is within 5% of the pings in CACHE-SAVINGS §5 (231 and 175).
- **AC-S2.4**: from the 2026-12-27 restart on, `learned/reset` with
  `--counts-reset-at-starts` predicts the recorded pings within 15%: 88 on
  2026-12-27, eight waits run to the cap, then none **[measured]**. This is the
  only check of the port against the live rule on real traffic.
- **AC-S2.5**: `--max-pings 4` against `--max-pings 11` gives the comparison
  AC-0.3 asks for in one command each.

## 7. S3: calibration against recorded usage

**Goal.** One command says how far the cache model is from the real API on a
captured run, and which rule is responsible.

### 7.1 Design

A new script, `scripts/bench/cachesim-calibrate.py`:

```
cachesim-calibrate.py --run runs/<job> [--run …] [--json] [--explain N]
```

For each run it reads `kompressor-bodies.jsonl` and `kompressor-stats.db`.

1. Take every `proxy->upstream` and `keep-warm` line, in `at_ms` order.
2. Where the capture has no `keep-warm` lines, synthesise each ping from its
   `proxy_requests` row (`keep_warm = 1`): the body of the request it re-sends,
   at the ping's `time_ms`.
3. Bill each body through `PromptCache` with the clock at the line's time.
4. Compare with the request's recorded usage. Requests with a retrieve round are
   left out, because their row sums several rounds; where `retrieve_round_usage`
   has rows, each round is compared with its own.

Output per run and in total:

| Measure | Meaning |
|---|---|
| read share, real and simulated | for continuing turns and first requests apart |
| the four hit and miss counts | as in §3.1 |
| cause of each wrong miss | expired (by TTL and age), never written, out of lookback |
| cause of each wrong hit | sibling in flight, other |
| bytes per real token | by model, and for `tools` + `system` alone from first requests |

`--explain N` prints the first `N` disagreements with the request id, the gap
since the entry was written, and the block the lookup stopped at.

**Where it runs.** A captured run is too large to commit, and the committed
`fixtures/claude-capture.jsonl.gz` has no usage beside it. So the script's
self-test uses three synthetic runs built in the test (a hit, an expiry bridged
by a ping, a parallel start). The real calibration is run by hand over saved
runs and its totals are written into §3.1 of this document, with the date.

### 7.2 Steps

| # | Step |
|---|---|
| S3.1 | The script over `PromptCache` as it is, reproducing §3.1 after S5 has made the Python model equal to the Rust one |
| S3.2 | Ping synthesis from `stats.db`; record how many of the 205 it explains |
| S3.3 | Per-round comparison from `retrieve_round_usage` |
| S3.4 | Self-test in `scripts/bench/test_cachesim_calibrate.py` |

### 7.3 Acceptance criteria

- **AC-S3.1**: before any model change, the script reproduces §3.1 within ten
  turns per cell.
- **AC-S3.2**: the cause of the 205 is settled in this document: pings missing
  from the capture, renewal, or something else, with counts.
- **AC-S3.3**: after S4, continuing turns agree on at least 99%, and first
  requests on at least 95%.
- **AC-S3.4**: simulated read share is within one point of the real one for
  continuing turns.
- **AC-S3.5**: the script changes nothing in a run's directory.

**Exit gate**

| Result | Decision |
|---|---|
| AC-S3.3 holds | simulator figures in CACHE-SAVINGS may be tagged [replayed] without a caveat |
| Wrong misses remain above 1% with one cause | fix that rule, add its vector, repeat |
| Wrong misses remain with no single cause | keep the model, and quote its error beside every figure taken from it |

## 8. S4: cache model fixes

Each fix lands with a vector (S5) and a calibration run before and after (V3).

### 8.1 Renewal (F3)

An entry is `(expires, ttl)`, not `expires` alone. A hit sets
`expires = now + ttl` with the entry's own `ttl`. Every entry the hit prefix
**contains** and that is still live is renewed as well **[unverified: S4.1]**:
the documentation says a read refreshes "the cache", and the probe in S4.1
decides between renewing the entry read and renewing the prefix. Until then the
model renews only the entry read (V2).

**S4.1 probe [live], by hand:** two breakpoints, A early and B late, both five
minutes. Write both. At 4 minutes read through B only. At 8 minutes send a
request that can match A but not B. A read at 8 minutes means the earlier entry
was renewed by the read of the later one.

### 8.2 An entry is readable only once the first response starts (F4)

`bill` takes two times: when the request arrives and when its response starts.
An entry carries `available_at`, the second. A lookup at `now` skips an entry
with `available_at > now`.

- In `cachesim.rs` as a wiremock responder, `available_at = now +
  first_byte_ms`, a field of `CacheSim` that defaults to zero, which is today's
  behaviour. `with_first_byte(ms)` sets it and also delays the response by as
  much, so a test with real concurrency sees the same order.
- In the offline scripts, the response start is `time_ms + first_head_ms` from
  `timing_json`.

A second writer of the same prefix inside that window writes it again and is
billed for it, as the API does.

### 8.3 Lookback positions (F5, F6)

Walking back from a breakpoint, a block of type `tool_use` that follows another
`tool_use` in the same message counts with it as one position, and the same for
`tool_result`. The breakpoint is position one, and the walk stops after
position 20 ([docs][pc-lookback]). Python's range becomes 20.

### 8.4 Minimum cacheable prefix (F7)

Per model, from a column of the S1 data file: 512 for the models the
documentation lists at 512, 1,024 for Opus 4.8, 4,096 where listed, and 1,024
for an unknown model (V2 would say the highest; 1,024 keeps today's tests
meaning what they mean).

### 8.5 Token estimate (F8)

`BYTES_PER_TOKEN` becomes a named constant per segment kind, fitted by S3:

| Segment | Bytes per token | Source |
|---|---:|---|
| `tools`, `system` | 2.1 | first requests, live and runs |
| messages | fitted in S3 so that the whole prompt comes to 2.9 | runs |

Both arms of every comparison change together (V4). Thresholds in tests that
were written against bytes over four are restated in bytes, not retuned to
pass. Dollar figures in documents are regenerated in the same commit.

### 8.6 Breakpoints (F9, F12)

- A `cache_control` at any depth of a content block makes that block a
  breakpoint, in both models.
- A top-level `cache_control` on the body is automatic caching: it marks the
  last cacheable block and uses one of the four slots.
- More than four breakpoints, or a one-hour marker after a five-minute one in
  prompt order, is answered 400 with the API's error type. This is off unless
  the test asks (`CacheSim::strict()`), because most tests want usage, and on
  in the guard tests.

### 8.7 Steps and acceptance criteria

| # | Step |
|---|---|
| S4.1 | The renewal probe; then `(expires, ttl)` and the rule it shows |
| S4.2 | `available_at`, in both models |
| S4.3 | Positions and the Python off-by-one |
| S4.4 | Per-model minimum |
| S4.5 | Per-segment token estimate |
| S4.6 | Breakpoint depth, automatic caching, `strict()` |

- **AC-S4.1**: the probe's result is written into §8.1, and the rule matches it.
- **AC-S4.2**: with `with_first_byte(500)`, five simultaneous starts with one
  opening produce five writes; started 600 ms apart, one write and four reads.
- **AC-S4.3**: a breakpoint 25 blocks after an entry, 10 of them one run of
  parallel `tool_use`, reads it; with 25 separate blocks it does not.
- **AC-S4.4**: a 700-token prefix is cached on Opus 5.6 and not on Opus 4.8.
- **AC-S4.5**: simulated prompt tokens over the saved runs are within 5% of the
  real total, by model.
- **AC-S4.6**: in `strict()`, five breakpoints and a one-hour marker behind a
  five-minute one each get a 400; `tests/guards.rs` gains one case of each that
  passes against the model with the guard in `enforce`.
- **AC-S4.7**: `tests/cachesavings.rs` passes, with every changed threshold
  explained in its commit.
- **AC-S4.8**: AC-S3.3 and AC-S3.4 hold.

## 9. S5: one model, two implementations

**Goal.** The Rust and Python models cannot drift apart again.

**Why not one implementation.** The replay script is standard library only and
drives a built binary; the Rust model is test support inside a crate. Sharing
code would mean a new binary or a Python dependency in `cargo test`. Sharing
**cases** costs one file.

**Design**

`fixtures/cachesim-vectors.json`, a list of cases:

```json
{"name": "a deferred tool is written where it is referred to",
 "steps": [
   {"at_ms": 0, "first_byte_ms": 0, "body": { … },
    "expect": {"read_blocks": 0, "written_to_block": 3, "status": 200}},
   {"at_ms": 10000, "body": { … },
    "expect": {"read_blocks": 3, "written_to_block": 5}}]}
```

Expectations are in **blocks**, not tokens: how many leading blocks were read,
and the index the last write ended at. Token counts depend on the estimate and
on JSON spelling; block positions do not. Both models expose that pair beside
their usage, and both lay the prompt out per content block (F11), leave the
billing header out (F10) and treat deferred tools alike.

One case per rule: each row of §3.2, the three properties `cachesavings.rs`
already asserts of the simulator, and every rule S4 adds.

`PromptCache` gains an optional clock. `usage(path, body, at_ms=None)`: with
`None`, nothing expires, which is what `make replay-diff` needs and keeps; with
a time, entries expire as in Rust. The vectors run with times.

**Steps**

| # | Step |
|---|---|
| S5.1 | The file, from the cases the Rust tests already have |
| S5.2 | The Rust runner: one test, one assertion per step, the case name in the message |
| S5.3 | Python: per-content-block layout, billing header, the clock, the runner |
| S5.4 | `make replay-diff` on `fixtures/claude-capture.jsonl.gz` before and after S5.3 |

**Acceptance criteria**

- **AC-S5.1**: every vector passes in both languages, in `make check`.
- **AC-S5.2**: a rule changed in one model only fails the other's runner.
- **AC-S5.3**: `make replay-diff` of a binary against itself stays identical.
  Between before and after S5.3 the upstream bodies may differ, because the
  proxy acts on the reads it is told; the number of bodies that differ is
  recorded in the commit, and each kind of difference is explained.
- **AC-S5.4**: the replay summary's reduction on the committed capture moves by
  less than half a point, or the reason is written down.

## 10. S6: provider behaviours the tiers need

Each of these is built with the tier that needs it, not before. They are here
so that the model's shape allows for them.

### 10.1 Cache diagnostics, for Tier 1

The mock assigns each response an id, `msg_sim_<n>`, and remembers, for each id,
the model and the hashes of `tools`, `system` and each message as sent. A
request with `diagnostics.previous_message_id` gets a `diagnostics` object in
the response, and in `message_start` when streamed:

| Previous id | Comparison | Answer |
|---|---|---|
| `null` | n/a | no comparison |
| unknown | n/a | `previous_message_not_found` |
| known | identical | no difference |
| known | model differs | `model_changed` |
| known | `tools` differs | `tools_changed`, with `cache_missed_input_tokens` |
| known | `system` differs | `system_changed`, likewise |
| known | an earlier message differs | `messages_changed`, likewise |
| known | beta headers differ | `unavailable` |

The exact JSON is copied from the documentation and corrected from the live
probe of CACHE-SAVINGS step 1.7 **[unverified]**. A `pending()` switch makes the
mock answer with `cache_miss_reason: null`, for the sixth row of AC-1.2.

This also gives `first_change` a second opinion: one test asserts that the mock's
answer and `first_change` name the same segment for every pair of a captured
run.

### 10.2 Thinking prefix checks, for Tier 2

The mock cannot verify a signature, but it can bind one. The first time it sees
a `thinking` or `redacted_thinking` block, it records the block's signature
against the hash of everything before it, as sent: `tools`, `system` and the
earlier messages, with `cache_control` left out. Deferred tools count from the
message that refers to them on ([docs][pt-defer]). On a later request, a
block whose recorded hash differs has failed the check.

| Model | `thinking.block_binding.prefix_mismatch_behavior` | Answer |
|---|---|---|
| in the 400 list | unset or `error` | 400, with the API's message |
| any | `drop_block` | 200; the block is dropped from what is billed, so the cache misses from there |
| in the "possible" list | unset | 200, and `input_transformations` names the block when the beta header is present |
| no preserved thinking | any | 200, no check |

The model list is the one Tier 2 step 2.2 creates, read from one place. This
is what AC-2.2 and AC-2.3 run against. It shows that the **proxy** did not
change a prefix; it shows nothing about the real API, which is step 2.1's job.

### 10.3 The sibling gate, for Tier 5

Step 5.4 asks for a mock "taught to serve an entry only after a first response
has started". That is §8.2. Nothing more is needed here, and AC-5.2 becomes
AC-S4.2 with the gate on.

## 11. Order of work

```
S1 ──▶ S2 ──────────────────────────▶ CACHE-SAVINGS AC-0.3
 │
 └──▶ S5 ──▶ S3 ──▶ S4 ──▶ S6 (with Tiers 1, 2, 5)
```

| Order | Item | Why here |
|---|---|---|
| 1 | S1 | every dollar after it depends on it |
| 2 | S2 | Tier 0 is waiting on its seven-day comparison |
| 3 | S5 | calibrating two models that differ gives two answers |
| 4 | S3 | no model change before there is a number to move |
| 5 | S4 | in the order S3's causes rank them: renewal and pings, then `available_at`, then the rest |
| 6 | S6 | each part with its tier |

Rules for every step: `make check` green before and after; one commit or one
small pull request per step; a step marked **[live]** is run by hand with
approval and is never part of `make check`.

## 12. Not proposed

| Idea | Reason |
|---|---|
| A real tokenizer | no offline tokenizer for these models; a fitted ratio is within 5% and costs nothing |
| One simulator in Rust, called from Python | a new binary, or `cargo` inside the Python scripts; S5 gets the same guarantee from one data file |
| Modelling eviction before expiry | not observed: 2 of 5,580 continuing turns missed with no cause the model lacks |
| Simulating model output, retrieval rounds or extra agent steps | behaviour, not caching; Harbor runs measure those |
| Replaying elapsed time in `make replay-diff` | the gate needs determinism across machines; expiry belongs to S3 |
| Toolsets that defer through `configs` | none in any capture; add with the first one |

## Appendix: method

**Calibration, §3.1.** For each of the 46 runs under
`~/workspace/session/runs` on the benchmark host: every `proxy->upstream` and
`keep-warm` line of `kompressor-bodies.jsonl`, in `at_ms` order, billed through
a Python port of `cachesim.rs` as of this branch (content blocks, billing
header left out, deferred tools placed at their reference, 20-block lookback,
1,024-token minimum, bytes over four, five-minute and one-hour expiry, the
entry read renewed). One cache per run. Compared with the `proxy_requests` row
of the same request id; pings and requests with a retrieve round are billed but
not compared. A conversation is its metadata, model and first message; its
first request in a run is "first". A hit is a read of at least half the prompt.
Three variants were run: as above, with positions, and with positions and a
512-token minimum on current models. All three gave the same counts.

**Cause of a wrong miss.** The model keeps every entry it ever wrote. For a
simulated miss, the longest prefix of the request that was ever written is
looked up: absent or under half the prompt is "never written"; present and live
is "out of lookback"; otherwise "expired", with the entry's TTL and its age.

**Limits.** One cache per run, while the real cache is shared with whatever ran
before, which is why first requests are reported apart. The saved runs are
Opus 5.5, Opus 5 and Opus 4.8 only, short agent tasks; nothing here was checked
on Opus 5.6 or Fable 5.2, or on a session of more than about 50K tokens.

**Learned stop, F2.** The figures 1,449 and 231 are from
`keepwarm-replay.py`'s `current` row and from the replay in CACHE-SAVINGS §5,
both over the 11.3 days before 2026-12-27.

[pc-lookback]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#how-automatic-prefix-checking-works
[pc-limits]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching#cache-limitations
[pt-defer]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/change-tools-or-instructions

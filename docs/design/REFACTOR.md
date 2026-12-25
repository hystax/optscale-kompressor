# Refactor design: smaller modules, and zero-token keep-warm pings

Status: **implemented**, except the two paid checks of tier 2 (below). The plan
is kept as it was written; [§6](#6-as-implemented) says how the result differs.
Baseline: branch `audit/3` at `e8b7c32`, workspace version 2.7.4.

Two goals:

1. **Split the large modules** into smaller ones along the seams they already
   have, without changing behaviour, public API or crate boundaries.
2. **Keep-warm pings ask for `max_tokens: 0`** instead of `1`, with every
   change that follows from it (request shape rules, fallback, stats, mocks,
   scripts, docs, tests).

The work is cut into seven tiers. Each tier is independently mergeable, has its
own acceptance criteria, and ends at a gate that must be green before the next
tier starts. Tiers 0–2 are ordered; tiers 3, 4 and 5 touch disjoint crates and
can run in parallel once tier 1 has landed; tier 6 closes.

| Tier | What | Behaviour change | Risk |
|---|---|---|---|
| 0 | Baseline, conventions, size ratchet | none | none |
| 1 | Move inline test modules to sibling files | none | very low |
| 2 | Keep-warm: split the module, then `max_tokens: 0` | **yes** (ping body) | medium |
| 3 | Proxy request path: `handler`, `stream`, `prefixcache`, `drift` | none | medium |
| 4 | Core, engine, store: `config`, `messages`, `pipeline`, `logs`, `backup`, `sqlite` | none | medium |
| 5 | Server, CLI, stats: `maintenance`, `serve`, `setup`, `wrap`, long report functions | none | low |
| 6 | Integration tests, e2e runner, docs, final ratchet | none | low |

---

## 1. Where the code stands

### 1.1 Sizes

Ten crates, about 126,000 lines of Rust under `src/` and 26,000 under `tests/`.
The crate graph is already clean (`engine` at the bottom; `store`, `stats`,
`wire` on it; `core` on those; `proxy`, `server`, `mcp` on `core`; `cli` on
everything) and **is not changed by this design**. The problem is inside the
crates: 25 files are over 1,300 lines.

Production and test lines are counted separately, because the split between
them decides what kind of work a file needs:

| File | Total | Production | Inline tests |
|---|---:|---:|---:|
| `proxy/src/stream.rs` | 4,332 | 2,520 | 1,813 |
| `core/src/config.rs` | 4,035 | 2,673 | 1,363 |
| `engine/src/messages.rs` | 3,997 | 1,660 | 2,338 |
| `proxy/src/handler.rs` | 3,966 | 3,449 | 518 |
| `engine/src/pipeline.rs` | 2,542 | 1,098 | 1,445 |
| `store/src/sqlite.rs` | 2,536 | 1,558 | 979 |
| `proxy/src/prefixcache.rs` | 2,485 | 1,536 | 950 |
| `engine/src/logs.rs` | 2,283 | 1,008 | 1,276 |
| `stats/src/lib.rs` | 2,254 | 92 | 2,163 |
| `core/src/backup.rs` | 2,172 | 1,238 | 935 |
| `server/src/maintenance.rs` | 2,109 | 1,979 | 131 |
| `cli/src/serve.rs` | 1,804 | 1,120 | 685 |
| `proxy/src/drift.rs` | 1,740 | 1,005 | 736 |
| `engine/src/detect.rs` | 1,689 | 1,284 | 406 |
| `engine/src/crusher.rs` | 1,593 | 847 | 747 |
| `engine/src/mixed.rs` | 1,457 | 973 | 485 |
| `cli/src/setup/mod.rs` | 1,446 | 1,293 | 154 |
| `cli/src/wrap/mod.rs` | 1,432 | 1,189 | 244 |
| `core/src/core.rs` | 1,432 | 932 | 501 |
| `stats/src/dashboards.rs` | 1,417 | 1,306 | 112 |
| `cli/src/wrap/configfile.rs` | 1,403 | 756 | 648 |
| `stats/src/cache.rs` | 1,378 | 973 | 406 |
| `engine/src/code.rs` | 1,357 | 1,358 | 0 |
| `stats/src/reader.rs` | 1,344 | 1,345 | 0 |
| `proxy/src/keepwarm.rs` | 1,341 | 887 | 455 |

Two different problems hide in that table:

- **Files that are mostly tests** (`messages`, `pipeline`, `logs`, `stats/lib`):
  the production code is a reasonable size and the file is long because the
  tests sit under it. Moving the tests fixes these. `kompressor-stats` already
  does this (`footprint.rs` + `footprint_tests.rs`, ten such pairs), so the
  convention exists and only needs applying everywhere.
- **Files with too much production code** (`handler`, `stream`, `config`,
  `maintenance`, `sqlite`, `prefixcache`): these need real seams.

### 1.2 Functions

The longest production functions, which a file split alone does not fix:

| Lines | Function |
|---:|---|
| 653 | `engine::messages::compress_messages` |
| 445 | `proxy::stream::StreamRelay::read_round` |
| 432 | `proxy::handler::prepare_inner` |
| 420 | `proxy::handler::run` |
| 385 | `stats::quality::quality` |
| 357 | `cli::stats::stats` |
| 355 | `cli::setup::run` |
| 320 | `stats::health::assess` |
| 271 | `stats::prefix::prefix_with_rows` |
| 253 | `core::backup::restore` |
| 233 | `server::dashboards::respond` |
| 226 | `engine::detect::detect_content_with` |
| 217 | `core::config::Config::apply_proxy_field` |

### 1.3 What already works and is kept

- The crate graph and every crate's public API.
- The directory-module pattern where it is already used: `proxy/src/intercept/`,
  `mcp/src/proxy/`, `cli/src/wrap/`, `cli/src/setup/`, `core/src/backup/`,
  `stats/src/cache/`.
- The comments. In this codebase they carry the measurements and the reasons
  (run ids, token counts, dates). **Every comment moves with the code it
  explains, verbatim.** A refactor that drops one loses the reason a rule exists.
- The gates: `make lint` (fmt, clippy `-D warnings`, rustdoc `-D warnings`),
  `make test`, `make bench` (corpus replay against `fixtures/baseline.json`),
  `make bench-selftest`, `make docs-check`, `make smoke`, `make e2e`.

---

## 2. Rules for every tier

These apply to tiers 1 and 3–6 (the behaviour-preserving ones). Tier 2 states
its own exceptions.

**R1. Move, do not rewrite.** A split commit moves items between files and
adjusts `use` lines and visibility. It does not rename, reorder logic, change
signatures or "tidy" while it is there. Function decomposition is a separate
commit from the file move that precedes it, so each diff can be reviewed as
either "pure move" or "pure extraction".

**R2. Public paths are stable.** Every path that another crate or an
integration test uses today still resolves: `kompressor_core::config::ProxyConfig`,
`kompressor_proxy::prefixcache::PrefixTracker`,
`kompressor_engine::messages::compress_messages`, and so on. A file that becomes
a directory keeps its name as the directory's `mod.rs`, and `mod.rs` re-exports
(`pub use`) whatever moved into children. No downstream `use` line changes in a
split commit; if one has to, the split is wrong.

**R3. Visibility widens by one step at most.** Splitting a file turns private
items shared between the halves into `pub(super)`; never `pub`, and `pub(crate)`
only where a sibling module outside the directory already needs it. The
`unreachable_pub` lint is switched on for the workspace in tier 0 to hold this.

**R4. One direction of dependency inside a directory.** Children do not import
from each other in a cycle. Where two halves need each other, the shared types
go in a `types.rs` (or stay in `mod.rs`) that both import. The intended
direction is written at the top of each `mod.rs`.

**R5. Tests move with the code they test.** Unit tests for `foo/bar.rs` live in
`foo/bar_tests.rs`, wired as

```rust
#[cfg(test)]
#[path = "bar_tests.rs"]
mod tests;
```

which is the form `kompressor-stats` uses today. The test module stays a child
of the module it tests, so `use super::*` and access to private items keep
working and no test body changes.

**R6. No test is deleted, renamed or weakened in a split commit.** The count of
tests can only go up. The gate checks the number.

**R7. Size targets.** After tier 6: no production file over **800** lines, no
test file over **1,200**, no function over **150** lines. These are ratchets,
not styles: `scripts/dev/module-size.py` (tier 0) records today's numbers and
fails when any file or function grows past its recorded value, and each tier
lowers the recorded values it has earned. Exceptions are listed by name in the
ratchet file with a reason (for example a single SQL migration ladder).

**R8. One module per pull request for the risky ones.** `handler`, `stream`,
`config` and `messages` each get their own PR. The mechanical moves of tier 1
can be batched per crate.

---

## Tier 0 — Baseline and guardrails

Nothing in `crates/` changes except lint configuration.

### Work

1. **Record the baseline** in the PR description (not in the repo): test count
   from `cargo test --workspace 2>&1 | grep 'test result'`, `make bench` output,
   binary size, `cargo build --release --timings` wall time.
2. **`scripts/dev/module-size.py`** and its data file
   `scripts/dev/module-size.json`. For every `crates/*/src/**/*.rs`: production
   lines (up to the first `#[cfg(test)]`), test lines, and the longest function.
   Modes: `--check` (fail if anything exceeds its recorded value or, for a new
   file, the R7 targets), `--update` (rewrite the file; deliberate, like
   `make bench-save`). Its own unit tests go in `scripts/dev/test_module_size.py`.
3. **Makefile**: `size-check` target, hung off `lint` after `sync-check` (pure
   Python, no toolchain, about a second). `bench-selftest` gains
   `python3 -m unittest discover -s scripts/dev -p 'test_*.py'`.
4. **Workspace lints** in the root `Cargo.toml` (`[workspace.lints.rust]`,
   inherited by each crate with `lints.workspace = true`):
   `unreachable_pub = "warn"` (an error under the existing `-D warnings`).
   Fix what it reports by narrowing to `pub(crate)`; these are the only source
   edits in this tier.
5. **Byte-identity harness.** `make replay-diff` already byte-compares the
   upstream traffic of two binaries on a capture (with keep-warm pings off and
   the compression deadline raised, so nothing time-dependent intervenes). Build the baseline binary
   once (`target/baseline/kompressor` from `e8b7c32`) and document the
   invocation each later tier uses:
   `make replay-diff BODIES=fixtures/claude-capture.jsonl.gz BASE_BIN=target/baseline/kompressor`.
   If `replay-diff` cannot read the committed `.gz` capture directly, add that
   to the script here.
6. **`CONTRIBUTING.md`**: a short "Module layout" section stating R2–R5 and R7.

### Acceptance criteria

- `make check` is green with the new `size-check` and lint.
- `module-size.json` is committed and reflects the tree exactly
  (`module-size.py --update` produces no diff).
- `replay-diff` of the baseline binary against itself reports zero differing
  requests (proves the harness, not the code).
- No behaviour change: `make bench` matches `fixtures/baseline.json`; golden
  vectors unchanged.

### Gate G0

```bash
make check
```

```bash
make replay-diff BODIES=fixtures/claude-capture.jsonl.gz BASE_BIN=target/baseline/kompressor
```

---

## Tier 1 — Move inline tests to sibling files

Purely mechanical, and the cheapest large win: it removes roughly 20,000 lines
from production files and brings `messages`, `pipeline`, `logs`, `crusher`,
`mixed`, `drift` and `keepwarm` under or near the production target before any
real split.

### Work

For every file whose inline tests exceed 150 lines, move each `#[cfg(test)] mod`
body to a sibling file per R5. A file with several test modules (`stream.rs`
has eight: `tests`, `pull_tests`, `hold_tests`, `scrub_tests`,
`intercept_bound_tests`, `upstream_error_tests`, `hold_deadline_tests`,
`completion_tests`) gets one file per module, named after it
(`stream_pull_tests.rs`, …), so no test changes its fully qualified name beyond
what the module already was.

Special case, `stats/src/lib.rs`: 2,163 of its 2,254 lines are one `mod tests`
with 70 tests that exercise the writer, reader and retention together. Move it
to `stats/src/lib_tests.rs` here; tier 6 decides whether those belong under
`stats/tests/` as integration tests.

Order: one PR per crate — `engine`, `proxy`, `core`, `store`, `cli`, `server`,
`mcp`, `stats`.

### Tests

No test is added or changed. Each PR's description carries the
before-and-after output of

```bash
cargo test -p <crate> -- --list 2>/dev/null | sort
```

and the two listings must be identical except where a module name is part of
the path and was kept.

### Acceptance criteria

- Test names: identical sets before and after, per crate.
- Test count: unchanged for the workspace.
- `git diff --stat` for each moved file shows deletions in the source file equal
  to insertions in the new test file, less the three wiring lines. No production
  line differs (`git diff -M --color-moved=zebra` shows only moved blocks).
- `module-size.json` updated: the test-line column drops to zero for moved
  files; no production number changes.
- Release binary is byte-for-byte unchanged in behaviour: `replay-diff` reports
  zero differing requests.

### Gate G1

```bash
make lint && make test && make bench
```

```bash
make replay-diff BODIES=fixtures/claude-capture.jsonl.gz BASE_BIN=target/baseline/kompressor
```

---

## Tier 2 — Keep-warm: split, then `max_tokens: 0`

Two steps in two PRs: the split (no behaviour change, R1–R6 apply), then the
ping change.

### 2A. Split `proxy/src/keepwarm.rs`

The file holds four separable things. After tier 1 it is 887 production lines.

```
proxy/src/keepwarm/
  mod.rs      module doc (the existing header, verbatim), MIN_PREFIX_TOKENS,
              re-exports: KeepWarm, Ping, Schedule, Wait, background_wait,
              client_background_wait
  ping.rs     Ping, Ping::for_request, thinking_has_budget     (~110 lines)
  wait.rs     Wait, background_wait, client_background_wait, every marker
              constant and text parser (watch_lifetimes, duration_in,
              ends_its_task, wake_delay, wake_prompt_in, user_texts,
              wake_stopped, ids_after, texts)                  (~370 lines)
  timer.rs    KeepWarm, Armed, Schedule, arm, cancel, armed, refused
                                                               (~170 lines)
  send.rs     send, Outcome, PING_TIMEOUT, PING_BODY_LIMIT     (~170 lines)
  ping_tests.rs, wait_tests.rs
```

Dependency direction: `timer → send → ping`; `wait` depends on nothing in the
directory. `wait.rs` is pure (a `serde_json::Value` in, a `Wait` out) and after
the split has no `tokio`, `http` or `ProxyState` import, which is what makes it
testable and reusable on its own.

Also moved here from `handler.rs`: `keep_warm_for` and `KeepWarmPlan`, into
`keepwarm/plan.rs`. They are keep-warm policy that happens to sit in the
handler; `handler` keeps one call and `Recorder::arm_keep_warm` keeps its body.
`keep_warm_for` takes eight positional arguments under
`#[allow(clippy::too_many_arguments)]`; in this move it takes a
`PingContext<'_>` struct instead, and `Ping::for_request` the same. That is the
one signature change in 2A, and both functions are `pub(crate)`.

**Acceptance (2A):** as tier 1 — identical test list, zero `replay-diff`
difference, `tests/keepwarm.rs` and the e2e keep-warm section green untouched.

### 2B. Why zero

What the provider documents (Anthropic prompt-caching guide, section
"Pre-warming the cache", read 2026-12-24):

- `max_tokens: 0` is accepted. The API reads the prompt, reads or writes the
  cache at the `cache_control` breakpoints, and returns at once with
  `content: []`, `stop_reason: "max_tokens"` and a full `usage` block with
  `output_tokens: 0`.
- The guide says to prefer it over the `max_tokens: 1` workaround: no output is
  produced, no output tokens are billed, there is no reply to discard.
- A cache read refreshes the entry's lifetime at no extra cost, and the lifetime
  counts from the **start** of the request. Both match what the module assumes
  today (`cached_at` is the request start).
- It is **rejected with `invalid_request_error`** when combined with any of:
  `stream: true`; `thinking.type: "enabled"`; structured outputs
  (`output_config.format`); `tool_choice` of `{"type":"tool"}` or
  `{"type":"any"}`; inside a Message Batches request. The SDK reference bundled
  with Claude Code also lists the top-level `compaction` parameter; the docs
  page as read did not, so it is treated as rejected until a live probe says
  otherwise.
- The guide does **not** say which platforms accept it. Kompressor's Anthropic
  upstream is whatever `[[proxy.upstreams]]` names: the first-party API, a
  subscription host, Bedrock, Vertex, or a gateway in front of any of them. So
  acceptance cannot be assumed; it has to be detected.

What changes for the user: a ping today costs the prefix at the cache-read
price plus one output token, and makes the model generate. At zero it costs the
cache read alone and returns without generation, so it is also faster — the
ping's own latency eats into the 30 s of headroom between the 270 s interval and
the 300 s lifetime. The output token itself is small money (about $0.00002 a
ping at Opus 5.5 output prices); the reasons to do this are the latency, a ping
that cannot be mistaken for a real one-token answer, and following the
provider's stated shape before the workaround is deprecated.

### 2C. Design

**Ping budget.** A new enum in `keepwarm/ping.rs`:

```rust
/// How many output tokens a ping asks for.
pub(crate) enum PingBudget { Zero, One }
```

`Ping` gains `budget: PingBudget` and holds the two bodies lazily: the body for
its current budget is serialized at arm time as today; the other is built only
if a fallback needs it, from the same parsed object, so a timer does not hold
two megabyte-sized bodies.

**Choosing the budget** — `ping_budget(sent, zero_allowed) -> Option<PingBudget>`,
a pure function:

| Request shape | Today | After |
|---|---|---|
| `thinking.budget_tokens` present, or `thinking.type == "enabled"` | no ping | no ping (unchanged: neither 0 nor 1 is valid) |
| `output_config.format` present | ping at 1 | ping at **1** (zero is rejected) |
| `tool_choice.type` is `"tool"` or `"any"` | ping at 1 | ping at **1** |
| top-level `compaction` present | ping at 1 | ping at **1** |
| `proxy.cache_keep_warm_zero_tokens = false` | — | ping at **1** |
| upstream recently refused a zero ping (see below) | — | ping at **1** |
| anything else | ping at 1 | ping at **0** |

`stream` is already forced to `false` on every ping, which is also what zero
requires. The explicit `thinking.type == "enabled"` test is added beside the
existing `budget_tokens` one: they coincide on every request seen so far, and
the docs name the type, not the field.

The rows that stay at 1 preserve today's behaviour exactly for those shapes, so
the change cannot turn a working ping into a refused one by rule.

**Runtime fallback.** A zero ping answered with HTTP 400 is the upstream saying
it does not take this shape. In `send`:

1. Rebuild the body at `One` and send it **immediately**, in the same slot. The
   entry is 270 s old at that moment; waiting for the next interval would let
   it lapse, which is the cost the feature exists to avoid.
2. The timer stays at `One` for the rest of its wait.
3. If the retry succeeds, record the refusal against the upstream name in
   `KeepWarm::zero_refused: Mutex<HashMap<String, Instant>>`. For the next hour
   `ping_budget` answers `One` for that upstream, so a gateway that does not
   take zero costs one wasted request an hour, not one per conversation. The
   memo expires so that a gateway upgrade is picked up without a restart.
4. Log once per upstream at `warn` (the existing "said once, then quietly"
   pattern used for `cache_keep_warm_max_conversations`), then at `debug`.

Only a 400 triggers this. 401, 403, 429, 5xx and transport errors keep today's
meaning: the ping failed, the conversation is no longer kept warm. The edge
refusal retry (`after_edge_refusal`) is unchanged and runs before this.

A slot still files **one** `proxy_requests` row, for the attempt that decided
it. The refused zero attempt is not filed: the stats walk in
`stats/src/cache/keepwarm.rs` counts rows as pings, and a 400 was never billed.
It is counted instead in `KeepWarm::zero_refusals()` and reported through
`runtime::Held`, where the number of armed timers already is.

**Reading the reply.** No logic change: `Warm` if and only if the status is 2xx
and `cache_read_input_tokens > 0`. Nothing reads `content` or `stop_reason`.
The comment at the refusal branch ("a provider that refuses `max_tokens: 1`")
is updated to name the budget that was sent.

**Configuration.** One key:

```toml
[proxy]
cache_keep_warm_zero_tokens = true   # false: pings ask for one token, as before 2.8
```

Plumbed like `cache_keep_warm`: `ProxyConfig` field with the default, the
`KOMPRESSOR__PROXY__CACHE_KEEP_WARM_ZERO_TOKENS` environment form through
`apply_proxy_field`, and `ProviderOverrides` so `[proxy.providers.anthropic]`
can set it. It is an escape hatch, not a tuning knob; the documentation says so.

**Minimum prefix (optional, same PR only if small).** `MIN_PREFIX_TOKENS` is a
flat 1,024. The provider's minimum is now 512 on the newest models and up to
4,096 on older ones. A conversation of 600 tokens on Opus 5.x is cacheable and
not kept warm; one of 2,000 on Haiku 4.5 is armed and its first ping reads
nothing and stops. Neither is expensive, so this is recorded as follow-up K7
below and not required for the tier.

### 2D. Everything that follows from the change

| # | Where | Change |
|---|---|---|
| K1 | `proxy/src/keepwarm/ping.rs` | `PingBudget`, `ping_budget`, body built for the budget; `thinking.type == "enabled"` check |
| K2 | `proxy/src/keepwarm/send.rs` | 400-on-zero fallback, single row per slot, refusal comment |
| K3 | `proxy/src/keepwarm/timer.rs` | `zero_refused` memo with expiry, `zero_refusals()` counter |
| K4 | `core/src/config.rs` (`config/proxy.rs` after tier 4) | `cache_keep_warm_zero_tokens`: field, default, env, provider override, doc comment; the `cache_keep_warm` doc comment's "`max_tokens` of 1" and "plus one output token" |
| K5 | `core/src/runtime.rs` (`Held`), `server/src/running.rs` | `Held` carries `zero_refusals` beside `keep_warm`; `running.rs` lists the proxy keys it reports (`cache_keep_warm` among them) and gains the new key |
| K6 | Module doc of `keepwarm/mod.rs` | "with `max_tokens` of 0 … costs the prefix at the cache-read price"; the paragraph on `thinking` budgets; a new "When a ping asks for one token" section |
| K7 | follow-up | model-aware `MIN_PREFIX_TOKENS` |
| K8 | `e2e/provider/mock_provider.py` | recognise a ping by `max_tokens` 0 **or** 1; answer zero with `content: []`, `output_tokens: 0`; a `KEEPWARM:…:refuse-zero` marker that answers zero with a 400 `invalid_request_error` |
| K9 | `e2e/runner/run_e2e.py` | `pings_seen` matches 0 or 1; expected body `max_tokens=0`; new fallback case |
| K10 | `e2e/README.md`, `e2e/kompressor.toml` | wording; nothing to configure (default on) |
| K11 | `scripts/harbor/cache-loss-diff.py` | docstring only ("`max_tokens` and `stream` changed") — still true |
| K12 | `stats/src/cache.rs` test fixture (`completion_tokens: Some(if keep_warm { 1 } else { 40 })`) | add zero-output ping rows; keep the one-token rows, since old databases hold them |
| K13 | `README.md:427`, `docs/CLAUDE-CODE.md:623`, `docs/DESIGN.md` §12.10 and §13 reference block, `docs/BENCHMARK.md:627`, `docs/STATISTICS.md` | wording and the new key in the configuration reference (`docs-check` parses that block) |
| K14 | `docs/charts/keepwarm/*.drawio.png` | relabel the ping box; re-export with `make diagrams` |

Verified as needing **no** change: the stats schema (a ping is identified by the
`keep_warm` column and the `.keepwarmN` request id, never by its token count);
`stats/src/cache/keepwarm.rs` (`last_client_output == Some(0)` is set only from
non-ping rows, so a zero-output ping cannot make a pause look "unarmable");
ping cost in the cache report (already "output excluded");
`bodycapture::record_ping`; `tests/support/cachesim.rs`.

### 2E. Tests

**Unit — `keepwarm/ping_tests.rs`**

- `a_ping_asks_for_no_output` — replaces the body assertion in
  `a_ping_changes_only_what_the_cache_key_ignores`: `max_tokens == 0`,
  `stream == false`, everything else equal to what was sent.
- `ping_budget` table test, one case per row of the table in 2C: adaptive
  thinking → Zero; `budget_tokens` → None; `thinking.type: "enabled"` without a
  budget → None; `output_config.format` → One; `tool_choice` `tool` → One; `any`
  → One; `auto` and `none` → Zero; `compaction` → One; config off → One; upstream
  memo set → One; `output_config.effort` alone → Zero (effort is not format).
- `the_fallback_body_differs_only_in_max_tokens`.

**Unit — `keepwarm/timer` (in `ping_tests.rs` or a small `timer_tests.rs`)**

- `a_refusal_is_remembered_for_its_upstream_and_no_other`.
- `a_remembered_refusal_expires` (drive the clock; the memo takes an `Instant`).

**Integration — `proxy/tests/keepwarm.rs`** (existing 27 tests stay; every
`body_partial_json(json!({"max_tokens": 1}))` matcher and `== 1` filter becomes
`0`, through one shared `is_ping` helper so the next change is one line)

- `a_ping_asks_for_no_output_and_its_empty_reply_keeps_the_cache_warm` — mock
  answers `content: []`, `output_tokens: 0`, `cache_read_input_tokens > 0`;
  assert the next ping is sent and the row has `completion_tokens = 0`,
  `keep_warm = 1`.
- `a_request_that_forces_a_tool_is_pinged_for_one_token`.
- `a_request_with_structured_output_is_pinged_for_one_token`.
- `a_refused_zero_ping_goes_again_for_one_token_at_once` — mock answers 400 to
  zero, 200 to one; assert two upstream requests in the first slot, one row
  filed, later pings in the same wait go straight to one.
- `after_a_refusal_other_conversations_on_that_upstream_start_at_one`.
- `a_ping_refused_for_another_reason_still_ends_the_wait` — 401 and 429 to a
  zero ping: no retry at one, wait ends (regression guard for the fallback
  being too eager).
- `zero_token_pings_can_be_turned_off` — config false, every ping is one token,
  no zero request is ever sent.
- `a_streamed_tool_use_stop_is_kept_warm` (existing) — assert the ping body has
  `stream: false` and `max_tokens: 0` although the client streamed.

**Regression — `stats`**

- `stats/src/cache/keepwarm` tests: a window whose pings have zero completion
  tokens produces the same `bridged`, `trailing`, `unneeded` and
  `unarmable_expired` counts as the same window with one-token pings, and a
  `ping_cost` lower by nothing (output was already excluded).
- `stats/tests/migration.rs`: unchanged, and must stay green — no schema change.

**Config — `core/src/config_tests.rs`**

- default is `true`; the TOML key, the environment variable and
  `[proxy.providers.anthropic]` each set it; `check-config` accepts it;
  `redacted_toml` prints it.

**End to end — `e2e/runner/run_e2e.py`, keep-warm section**

- Case 1 (existing): expected ping body is `dict(forwarded, max_tokens=0,
  stream=False)`.
- New case 6: a conversation carrying `KEEPWARM:tool_use:refuse-zero` — the
  provider records one zero request answered 400 and then one-token pings to the
  cap, the first of them in the same slot as the refusal.
- New case 7: after case 6, a second conversation on the same upstream is
  pinged at one from its first ping.

**Live probe — not in CI, required once before merge.** A script,
`scripts/bench/probe-zero-ping.sh`, that sends one cached request and then the
same request with `max_tokens: 0` to a named upstream with the caller's own
credentials, and prints status, `stop_reason`, `usage`. Run against (a) the
first-party API with an API key and (b) the subscription path through
`kompressor wrap claude`. It costs a few cents and is the only check that the
provider behaves as documented for the request shapes Claude Code actually
sends (adaptive thinking, `context_management`, beta headers). Results go in the
PR description and, if they hold, in `docs/BENCHMARK.md`.

### Acceptance criteria (tier 2)

- By default a ping for a request without forced tools, structured output or a
  thinking budget carries `max_tokens: 0`, `stream: false`, and is otherwise
  byte-equal (as JSON) to what the proxy sent upstream.
- A request shape the provider rejects at zero is pinged at one from the start;
  no 400 is ever caused by a rule this design knew about.
- A 400 to a zero ping costs the wait nothing: the one-token ping goes out in
  the same slot and the cache is still warm at the client's next request
  (asserted in the integration test by `cache_read > 0` on the follow-up).
- Exactly one `proxy_requests` row per ping slot; `keep_warm = 1`;
  `completion_tokens = 0` for zero pings.
- With `cache_keep_warm_zero_tokens = false` every ping body equals what the
  baseline sends: the pre-change assertions (`max_tokens: 1`) are kept as one
  integration test under that setting. `replay-diff` cannot show this, since it
  runs with keep-warm off; it must still report zero differences, proving the
  change touched nothing but pings.
- The live probe returned 200, `content: []`, `output_tokens: 0` and a non-zero
  `cache_read_input_tokens` on both paths — or, if it did not, the default ships
  as `false` and this tier's documentation says why.
- Every document in K13 says zero; `grep -rn 'max_tokens. of 1\|max_tokens: 1'`
  over `README.md docs e2e crates` returns only the fallback's own description
  and the unrelated curl example in `docs/CLAUDE-DESKTOP.md`.
- The 18-trial Harbor keep-warm check (the run the measurements in the
  module's comments come from; costs money, run once) shows cache-loss turns no
  higher than the last recorded run on 2.7.x.

### Gate G2

```bash
make check-full
```

```bash
cargo test -p kompressor-proxy --test keepwarm
```

```bash
scripts/bench/probe-zero-ping.sh
```

`make check-full` includes the e2e suite with the new keep-warm cases. The probe
and the Harbor check are manual and recorded in the PR.

---

## Tier 3 — Proxy request path

The crate with the most production code in single files. Four modules, four
PRs, in this order (smallest blast radius first).

### 3A. `drift.rs` (1,005 production lines)

```
proxy/src/drift/
  mod.rs       re-exports; DriftTracker, Entry, Compared, Idle, observation
  hash.rs      Fnv, message_hash, hash_value, hash_of, hash_message, Counter,
               size_of, clamp
  segments.rs  Hashes, Segments and its two impls, role_of, is_instruction,
               tool_name, is_tool_search, tool_description, asks_one_hour,
               any_one_hour, think_spans, reasoning_in, beta_fingerprint,
               beta_hash, leading_instructions, collect_strings
  volatile.rs  digits, two, is_date, is_time, is_uuid, base64url, jwt_len,
               bump, scan_volatile, Volatile
```

### 3B. `prefixcache.rs` (1,536)

`PrefixTracker` has 34 methods in two `impl` blocks over one lock. The state
stays one struct; the methods are grouped by what they answer, each group in its
own file as an `impl PrefixTracker` block:

```
proxy/src/prefixcache/
  mod.rs        PrefixTracker, new, clock (now, since, advance_clock_for_test),
                state, held, tracked; re-exports
  identity.rs   Identity, Identities, identify, identity_chain, lineage_key,
                identity_chain_in_scope, fingerprint
  record.rs     record, record_opening, opened_with, record_rewritten,
                note_messages, turn, advance_turn
  retrieved.rs  Fetched, record_retrieved, record_wanted, retrieved,
                retrieved_with_counts, record_inlined, demand
  pricing.rs    CachePrices, cache_hit_per_mille, promotion_pricing,
                record_cache_writes, is_a_cache_loss
  ttl.rs        long_ttl, idle, predicted_cold, kept_warm
  floor.rs      lower_floor, held_floor, floor, floor_for, has_been_cached
```

`Seen` and `Lineage`, which every group touches, stay in `mod.rs` with
`pub(super)` fields.

### 3C. `stream.rs` (2,520)

The header comment already describes three states and a turn observer; the file
layout follows it.

```
proxy/src/stream/
  mod.rs       the module doc (verbatim), ClientChunk, StreamOutcome,
               StreamRelay (struct), State, HandOver, Held, RoundEnd
  relay.rs     impl StreamRelay: run, recovery_error, the bound checks
               (over_deciding_limit, over_ceiling, held_too_long,
               intercepted_too_long), next_round, hand_over
  round.rs     read_round and what it is decomposed into (below)
  emit.rs      emit, emit_kept, emit_rewritten, send, send_with_keepalive,
               KEEPALIVE, KEEPALIVE_BUFFERING
  pull.rs      Pull, next_chunk, held_too_long (free fn), intercepted_too_long
  ours.rs      OurCalls, close_gaps, opens_client_call, ChatFilter,
               filter_our_chat_calls, note_our_item, note_output_index,
               belongs_to_our_call, scrub, reframe
  turn.rs      Signal, PartialCall, StreamTurn and its impl, named, item_key
  turn_chat.rs       observe_chat, keep_chat_prose, observe_chat_calls,
                     merge_reasoning_detail, chat_reasoning, ChatCompletion
  turn_responses.rs  observe_responses
  turn_anthropic.rs  observe_anthropic, assemble_anthropic
  usage.rs     observe_terminal, usage_pointer, frame_usage, frame_stop_reason,
               is_usage_only_chunk, rewrite_usage
```

Note `proxy/src/turn.rs` already exists (the non-streamed turn); the new file is
`stream/turn.rs`, a different module path. If the two prove to share code, that
is a later change, not this one.

**`read_round` (445 lines)** is then decomposed, in a second commit, along the
states its own comments name: a `Buffering` step that returns a decision
(`Decide::{Ours, Theirs, Mixed, Overflow}`), an `Intercepting` drain, and the
`Passthrough` relay. Each becomes a method taking `&mut self` and the round's
local state gathered in a `Round` struct. Target: no piece over 150 lines.

### 3D. `handler.rs` (3,449)

```
proxy/src/handler/
  mod.rs        the module doc, handle, run (orchestration only), Prepared,
                Identified
  ingress.rs    body read and decode, is_json, streams_by_header,
                unparsed_asks_to_stream, request_id, new_request_id,
                model_for_upstream, resolve_identity, resolve_mode
  prefix.rs     prefix_identity, observe_prefix, cold_turn, cold_kind,
                conversation_opening, replays, discard_would_break_the_prefix,
                record_discard, record_replay, thaw_the_uncached_tail
  prepare.rs    prepare, prepare_inner, extend_cache_ttl, splice_replay,
                ask_for_retention, offers_retrieve_tool,
                passthrough_with_stable_tools, compact_tool_schemas,
                pin_tool_order, elide_reasoning, force_usage
  compress.rs   compress_with_deadline, compress_with_ledger,
                compressible_tokens, outside_tokens
  inline.rs     WANTED_PER_REQUEST, affordable_inline, forfeit_for,
                inline_set_under_ceiling, KEEP_INLINE_BREAK_PAYBACK_FETCHES,
                query_is_about, wanted_fragments
  respond.rs    buffered_response, stream_response, is_event_stream,
                log_upstream_status, error_response
  recorder.rs   Recorder, new, arm_keep_warm, finish, billed
```

`keep_warm_for` and `KeepWarmPlan` already left for `keepwarm/plan.rs` in 2A.

`pub(crate)` items other modules call (`compress_with_deadline`,
`compressible_tokens`, `resolve_identity`, `resolve_mode`, `query_is_about`,
`Recorder`) are re-exported from `handler/mod.rs`, so `crate::handler::…` paths
in `nonstream`, `stream`, `websocket` and `piggyback` do not change.

**`run` (420 lines) and `prepare_inner` (432 lines)** are decomposed in follow-up
commits into the numbered steps of DESIGN §12.3, one function per step, each
taking and returning the `Prepared` it builds on. `run` ends as a readable
sequence: route → websocket branch → read and decode → identify → prepare →
retention → cancel keep-warm → capture → headers → plan keep-warm → encode →
send → respond. The "every step can decline, and declining means forward what
the client sent" property stated in the module doc is the thing to preserve:
each extracted step returns the unchanged input on decline, never an error.

### Tests (tier 3)

Existing coverage is the main safety net and is large: 12,500 lines across 20
integration files in `proxy/tests/`, plus the moved unit tests. Added here:

- **Characterisation tests before the function decomposition**, where a long
  function has a branch no test pins. Run
  `cargo llvm-cov -p kompressor-proxy --html` once on the baseline; for
  `read_round`, `run` and `prepare_inner`, every region not covered gets a test
  **in the commit before** the extraction, so the extraction is proven against
  a test that predates it. Expected additions (to be confirmed by the coverage
  run): the buffering-overflow-to-passthrough path of `read_round` for each of
  the three API families; `run`'s re-encode-failure path (it has the
  `fail_next_encode_for_test` hook already); `prepare_inner` declining on a body
  that parses but has no messages.
- **Unit tests for the newly pure modules** that had none because they were
  buried: `drift/volatile.rs` (date, time, UUID, JWT scanners — table tests with
  boundary lengths), `handler/inline.rs` (`inline_set_under_ceiling`,
  `query_is_about`), `stream/usage.rs` (`rewrite_usage` per family).
- **Decline property test** in `proxy/tests/proxy.rs`: for each step that can
  decline, a request built to make it decline reaches the upstream byte-equal to
  what the client sent. Several of these exist; the gap list comes from the
  coverage run.

### Acceptance criteria (tier 3)

- R1–R6 hold; each PR is either "move" or "extract", never both.
- No production file in `kompressor-proxy` over 800 lines; no function over 150.
- `replay-diff` against the baseline binary: zero differing upstream requests on
  the committed capture.
- `cargo test -p kompressor-proxy`: every pre-existing test passes unmodified.
- Line coverage of `kompressor-proxy` is not lower than the baseline figure.
- Criterion-free performance check: `make bench` timing for the proxy replay is
  within noise of the baseline (the split must not add allocation on the hot
  path; `Prepared` is still moved, not cloned, between steps).

### Gate G3

```bash
make check-full
```

```bash
make replay-diff BODIES=fixtures/claude-capture.jsonl.gz BASE_BIN=target/baseline/kompressor
```

```bash
make harbor-lab
```

`harbor-lab` replays a codex-shaped turn offline against a recording upstream;
it covers the Responses family the Claude capture does not.

---

## Tier 4 — Core, engine, store

### 4A. `core/src/config.rs` (2,673)

The largest public surface in the workspace; every other crate imports from
`kompressor_core::config::*`. Every type keeps that path through re-exports.

```
core/src/config/
  mod.rs        Config, default_listen; pub use of every type below
  load.rs       discover, user_config_in, system_path(_in), load, read_layered,
                from_table, load_file, overlay_dir, overlay_files, merge_toml,
                named_tables, read_table
  env.rs        EnvOverride, EnvEffect, apply_env, settings, apply_structured,
                apply_flat, apply_engine_field, apply_proxy_field, parse_bool,
                parse_bool_setting, parse_duration
  validate.rs   validate, validate_upstream_url
  redact.rs     redacted_toml
  server.rs     ServerConfig, AuthMode, AuthConfig, ApiKey, LogConfig
  maintenance.rs  MaintenanceConfig, S3Config
  storage.rs    RefsBackend, RefsConfig, StatsFileConfig, RetrieveConfig
  mcp.rs        McpServerConfig, McpConfig
  proxy.rs      ProxyConfig and its Default, the eight policy enums
                (RetrieveTool, CacheTtl, PromptCacheRetention, ColdRecompact,
                ToolsOrder, PromptCacheKey, FrozenPrefix, RetrieveExecution),
                InterceptConfig
  upstream.rs   Upstream, SubscriptionUpstream
  providers.rs  ProviderOverrides, patch_is_empty, for_provider
```

`proxy.rs` will still be about 650 lines, almost all of it doc comments on
`ProxyConfig`'s fields. That is the configuration reference and stays whole.

**`apply_proxy_field` (217 lines) and `apply_structured` (161)** are long
`match` ladders on a key string. They are not decomposed by hand: a
`macro_rules!` table (`key => field, parser`) would cut them to a third, but it
also changes how an unknown or malformed value is reported. That is a behaviour
question, so it is **out of scope** here and they are listed as named
exceptions in the size ratchet.

### 4B. `engine/src/messages.rs` (1,660) and `compress_messages` (653 lines)

```
engine/src/messages/
  mod.rs       TextSlot, Protection, MessageContent, MessageMeta, Message,
               PrefixCache, RequestOptions; re-exports
  outcome.rs   Outcome, CompressStats, decline_reason
  pricing.rs   CachePricing, fetches_to_repay_a_break,
               tokens_a_rewrite_rereads, billed_tokens,
               keeping_it_inline_is_worth_it
  read.rs      ReadLedger, read_key, ReadOpportunity, read_opportunity
  compress.rs  compress_messages, protection_for, compress_preserving_code,
               texts_of, count_tokens
```

`compress_messages` is one loop over messages with about a dozen sequenced
decisions per message, sharing eight pieces of mutable state (`stats`,
`protected_ref_ids`, `kept_inline_ids`, `elided_before`, `decisions`,
`read_states`, `preceding_user_text`, `seen`). The extraction:

1. Gather the shared state in a private `Pass<'a>` struct, built by
   `Pass::new(messages, req, opts)` — which is the 80 lines of setup before the
   loop (ledger replay, read keys, read states).
2. The loop body becomes `Pass::message(&mut self, index, &mut messages[index])`,
   itself a sequence of calls to methods named for the decisions the comments
   already describe: `replace_stale_read`, `compress_content`,
   `fold_against_earlier`, `refuse_re_elision`, `keep_inline_if_worth_it`,
   `record_matured_read`.
3. `Pass::finish(self) -> CompressStats`.

Order of the steps is the contract — the comments explain why each comes where
it does ("taken before any keep-inline rollback, so a message's answer depends
only on the messages ahead of it") — so the extraction keeps the sequence in
one visible place, `Pass::message`, and moves only the bodies out.

### 4C. `engine/src/pipeline.rs` (1,098), `logs.rs` (1,008), `detect.rs` (1,284)

After tier 1 these are close to target. Split only where a seam is obvious:

- `pipeline/`: `mod.rs` (`compress_content`, `compress_framed`, `route`),
  `gutter.rs` (`lift_gutter`), `whole.rs` (`route_whole`, `code_behind_a_lead_in`,
  `code_across_files`), `arbitrate.rs` (`arbitrate_text`, `arbitrate_config`,
  `fold_reversibly`, `clip_after_win`, `clip_overlong`, `shrank`, `accounted`).
  `engine/src/gutter.rs` already exists for the gutter *format*; the pipeline's
  file is `pipeline/gutter.rs` and only holds the lift.
- `logs/`: `mod.rs` (`crush_log`, `fold_log`, framing), `fold.rs`
  (`fold`, `fold_templates`, `Identity`, `template`), `score.rs`
  (`crush_scored`, `exception_names`, `hidden_names_note`, `warning_fingerprint`,
  `is_error_line`, `is_summary_line`).
- `detect.rs`, `crusher.rs`, `mixed.rs`, `code.rs`: left as files. They are one
  algorithm each; `detect_content_with` (226 lines) is an ordered rule chain
  whose order is the specification (DESIGN §6) and stays as one function, a
  named exception in the ratchet.

### 4D. `store/src/sqlite.rs` (1,558)

```
store/src/sqlite/
  mod.rs       SqliteOptions, SqliteRefStore, open/open_with/scan/…, configure,
               migrate, latest_version, clamp_i64
  store.rs     impl RefStore for SqliteRefStore; enforce_byte_cap, lookup
  browse.rs    Filter, impl RefBrowse for SqliteRefStore, utf8_prefix,
               into_stats
  admin.rs     snapshot, DatabaseFacts, facts, snapshot_has_tables,
               integrity_check, in_use, Checkpointed, checkpoint, Vacuumed,
               vacuum, vacuum_incremental, optimize, Space, space, on_disk,
               read_only, read_write
```

`scripts/docs/check.py` reads `crates/kompressor-store/src/sqlite.rs` by path to
find `SCHEMA_V1`. The schema constants stay in `sqlite/mod.rs` and the script's
path is updated in the same commit; `docs-check` proves it.

### 4E. `core/src/backup.rs` (1,238)

`backup/recovery.rs` exists. Add `backup/archive.rs` (naming, listing, pruning,
scheduling, `write_archive`, `pack`), `backup/verify.rs` (checksums,
`verify_archive`), `backup/restore.rs` (`restore`, `restore_targets`,
`adopt_ownership`, `take`). `restore` (253 lines) is decomposed per database
target, after the move.

### Tests (tier 4)

- **Config round-trip regression**, new in `core/tests/config_compat.rs`: for
  every fixture in `core/tests/fixtures/configs`, `Config::load` → `redacted_toml` →
  parse again yields an equal `Config`. Guards the type moves against a dropped
  `#[serde(default)]` or renamed field.
- **Config key census**, new: the set of keys accepted by `check-config`
  (generated by serializing `Config::default()`) is compared with a committed
  list, `core/tests/fixtures/keys.txt`. A split that loses a field fails here
  by name; the tier 2 key is the one expected addition.
- **Engine determinism**: `engine/tests/golden.rs`, `invariants.rs`,
  `efficiency.rs` and `make bench` are the proof for 4B and 4C and are run
  unmodified. `make test-matrix` (with and without tree-sitter grammars) is in
  the gate because `code.rs` and `pipeline` have `cfg`-gated paths.
- **`Pass` step tests**, new in `messages/compress_tests.rs`: after extraction,
  each step method gets a focused test for the ordering rule its comment states
  (for example: a keep-inline rollback of message *n* does not change what
  message *n+1* sees in `elided_before`). These pin the contracts that until now
  were only held by one 653-line function staying in one piece.
- **Store**: `store` has no `tests/` directory; the moved unit tests cover
  `RefStore` and `RefBrowse`. Add `store/tests/admin.rs` for the maintenance
  functions against a real temp-file database: snapshot → facts →
  integrity_check → vacuum → optimize, asserting sizes and versions.
  `make bench-db` (equal answers with and without `ANALYZE`) is in the gate.
- **Backup**: `server/tests/maintenance.rs` (2,097 lines) drives backup and
  restore end to end and runs unmodified.

### Acceptance criteria (tier 4)

- R1–R6. No `use kompressor_core::config::…`, `kompressor_engine::messages::…`
  or `kompressor_store::sqlite::…` line changes anywhere outside the split
  modules themselves.
- Golden vectors byte-identical; `make bench` equals `fixtures/baseline.json`
  exactly (not "within tolerance" — compression output is deterministic).
- `kompressor check-config` output on every fixture config is identical to the
  baseline binary's.
- `replay-diff`: zero differences.
- No production file over 800 lines in `core`, `engine`, `store`, apart from the
  named exceptions; `compress_messages` gone as a single function, its longest
  piece under 150 lines.

### Gate G4

```bash
make check && make test-matrix && make bench-db
```

```bash
make replay-diff BODIES=fixtures/claude-capture.jsonl.gz BASE_BIN=target/baseline/kompressor
```

---

## Tier 5 — Server, CLI, stats

Lower risk: these are handlers, command drivers and report builders with clear
edges, and none is on the request hot path.

### 5A. `server/src/maintenance.rs` (1,979)

```
server/src/maintenance/
  mod.rs       maintenance_routes, page, page_on_stats_listener, Slot,
               MaintenanceQuery, wants_html
  permit.rs    Wanted, refusal, grant, permit, Grant
  status.rs    status handler and its response types (DatabaseStatus, Volume,
               Storage, StatsRetention, RefsRetention, Retention,
               ScheduleStatus, LastBackup, RestoreHint, BuildInfo,
               MaintenanceStatus), database(s), schedule, retention, storage,
               volume, last_backup, running_binary
  database.rs  check, checkpoint, vacuum, optimize, space, alone, busy,
               vacuum_needs, named, located, expected_schema
  erase.rs     EraseRequest, erase, DeleteRequest, delete
  backup.rs    take_backup, stored_backup, verify, stored_archive, spool_dir,
               Spooled, attachment
  s3.rs        S3Status, s3_status, s3_ready, s3_failure, s3_list, s3_test,
               UploadRequest, s3_upload
```

The route table in `maintenance_routes` is the contract; `server/tests/api.rs`
and `tests/maintenance.rs` hold it and `docs-check` probes the endpoints.

### 5B. CLI

- `cli/src/serve.rs` → `serve/mod.rs` (`run`, `run_stdio`, `Surfaces`,
  `compose`, `build_core`), `serve/schedule.rs` (`maintenance`,
  `scheduled_backups`, `upload_if_needed`, `optimize_due`, `scheduled_optimize`,
  `optimize_what_is_due`), `serve/logging.rs`, `serve/shutdown.rs`
  (`shutdown_signal`, `hangup_ignored`, `is_stop_line`, `stdin_stop`,
  `stop_when_unused`, `Supervision`).
- `cli/src/setup/mod.rs`: `run` (355 lines), `status`, `remove` each move to
  their own file (`setup/apply.rs`, `setup/status.rs`, `setup/remove.rs`);
  `Manifest` to `setup/manifest.rs`; overlay read/write to `setup/overlay.rs`.
  `run` is then cut into plan → confirm → write → restart → report.
- `cli/src/wrap/mod.rs`: `Termination` and `Interrupts` to `wrap/signals.rs`;
  `claim_*`/`release_*`/`Injected` to `wrap/inject.rs`; `launch`, `attach`,
  `manual`, `shutdown` to `wrap/session.rs`.
- `cli/src/stats.rs`: `stats` (357 lines) is a renderer; cut per report section.
- `cli/src/main.rs`: `run` (200 lines) is the subcommand dispatch and stays.

### 5C. Stats

`stats` is in the best shape already (tests are in sibling files). Work is on
long functions and two large files:

- `quality::quality` (385), `health::assess` (320), `prefix::prefix_with_rows`
  (271): each builds one report from several independent sub-queries or
  sub-assessments. Extract one function per sub-result; the top function
  becomes the list of what the report contains.
- `dashboards.rs` (1,306): six dashboards in one file
  (`trends`, `yield`, `store-health`, `keepwarm`, `upstream`, `engine`).
  → `dashboards/{mod,trends,yield_,store_health,upstream,engine}.rs`.
- `reader.rs` (1,345, no tests of its own): split by what is read —
  `reader/{mod,summary,buckets,proxy_rows,retrievals,sessions}.rs`, each an
  `impl StatsReader` block.

### Tests (tier 5)

- **Report snapshot regression**, new in `stats/tests/reports.rs`: one seeded
  database (the generator `report_bench.rs` already has), every report function
  called once, each result serialized to JSON and compared with a committed
  snapshot under `stats/tests/fixtures/reports/`. This is the test that makes
  the long-function extractions safe: the existing per-report tests assert
  selected fields, the snapshot asserts all of them. Written and committed
  **before** any extraction, against the baseline code.
- **HTTP contract**: `server/tests/api.rs` and `tests/maintenance.rs` unmodified.
  Add a route census: the set of `(method, path)` the router serves, compared
  with a committed list, so a handler lost in the move fails by name.
- **CLI**: `cli/tests/cli.rs` (2,786 lines) unmodified. Add `--help` snapshot
  tests for `kompressor`, `setup`, `wrap`, `stats` (clap output is
  deterministic) to catch an argument dropped while moving `*Args` structs.
- `make smoke` starts every surface and is the end-to-end check for `serve`.

### Acceptance criteria (tier 5)

- R1–R6. Report snapshots identical before and after every extraction.
- Route census and `--help` snapshots unchanged.
- `make bench-db` digests identical to the baseline's (same answers, with and
  without `ANALYZE`).
- No production file over 800 lines in `server`, `cli`, `stats`; no function
  over 150 lines apart from named exceptions.

### Gate G5

```bash
make check-full && make bench-db
```

---

## Tier 6 — Tests, tooling, documentation, closing the ratchet

### 6A. Large integration test files

| File | Lines | Split by |
|---|---:|---|
| `server/tests/api.rs` | 3,041 | endpoint group: `api_compress.rs`, `api_refs.rs`, `api_stats.rs`, `api_auth.rs`, `api_dashboards.rs` |
| `cli/tests/cli.rs` | 2,786 | subcommand: `cli_compress.rs`, `cli_setup.rs`, `cli_wrap.rs`, `cli_stats.rs`, `cli_backup.rs` |
| `proxy/tests/proxy.rs` | 2,582 | concern: `proxy_routing.rs`, `proxy_compress.rs`, `proxy_headers.rs`, `proxy_failopen.rs`, `proxy_retrieve.rs` |
| `server/tests/maintenance.rs` | 2,097 | as 5A: status, database, backup, s3 |

Each integration file is its own binary, so more files means more link steps.
Shared helpers go in `tests/support/mod.rs` (the pattern `proxy/tests/support/`
uses). If link time grows by more than 20% on the tier 0 `--timings` baseline,
fall back to one binary per crate with submodules (`tests/api/main.rs` +
`mod compress; mod refs; …`), which keeps the file split and the single link.

`stats/src/lib_tests.rs` (2,163 lines, from tier 1): these use only the crate's
public API, so they move to `stats/tests/` split by subject (`writer.rs`,
`reader.rs`, `retention.rs`, `rollups.rs`). Any that need a private item stay
as unit tests beside that item.

### 6B. `e2e/runner/run_e2e.py` (1,367) and scripts

Split the runner into a package: `e2e/runner/{main.py, http.py, checks.py}` and
one module per section (`modes.py`, `refs.py`, `retrieve_loop.py`,
`efficiency.py`, `keep_warm.py`, `mcp.py`). `main.py` keeps the order and the
exit code; `Dockerfile.harness` copies the directory. The section list printed
at the end is compared with `e2e/README.md`'s table by a new line in
`scripts/docs/check.py`, so a section cannot be dropped silently.

`scripts/harbor/bench.py` (2,489) and the three `kompressor-sweep/*.sh` scripts
(up to 1,959 lines) are benchmark tooling with their own self-tests. They are
**out of scope** for this design and noted as such; splitting them is worth a
separate plan with its owner.

### 6C. Documentation

- `docs/DESIGN.md` §3.2 (crate layout) and the per-crate sections: module paths
  updated (`engine::messages` stays valid; file names in prose such as
  "`handler.rs` lifts …" at line 3299 are corrected). §18 (testing) gains the
  new regression suites: config key census, report snapshots, route census,
  module-size ratchet.
- The test count claimed in `README.md` and `docs/DESIGN.md` (`**N tests**`,
  held equal by `docs-check`) is updated once, here, to the final number.
- `docs/charts/structure.drawio.png` and `crates.drawio.png`: the crate diagram
  is unchanged (and `docs-check` verifies it against the manifests); the
  structure chart is redrawn if it names files.
- `docs/design/INTERCEPT.md` says the intercept tree sits "beside the existing
  nineteen" modules; corrected to the new count.
- `llms.txt`: file references, if any, updated.
- This document: status changed to **implemented**, with the final size table.

### 6D. Close the ratchet

`module-size.json` is regenerated; the default limits in `module-size.py` become
the R7 targets (800 / 1,200 / 150), and the exceptions list is reviewed line by
line. Expected final exceptions: `core::config::env::apply_proxy_field` and
`apply_structured`, `engine::detect::detect_content_with`, `config/proxy.rs`
(doc-comment reference), SQL schema constants.

### Acceptance criteria (tier 6)

- Workspace test count ≥ baseline + the tests added in tiers 2–5; no test from
  the baseline list is missing (compare `--list` output by name, allowing for
  the file-level module rename of moved integration tests — a mapping file is
  attached to the PR).
- `make e2e` runs the same sections with the same check count as before the
  runner split, plus the tier 2 keep-warm cases.
- `make docs-check` green: test counts agree, § references resolve, endpoint and
  command probes pass.
- `module-size.py --check` passes with the R7 defaults and only the named
  exceptions.
- Full `cargo build --release` wall time and `cargo test --workspace` wall time
  within 10% of the tier 0 baseline (more, smaller modules should not cost
  compile time inside a crate; this proves it).
- Release binary size within 1% of baseline.

### Gate G6 (release gate)

```bash
make check-full
```

```bash
make test-matrix && make bench-db
```

```bash
make replay-diff BODIES=fixtures/claude-capture.jsonl.gz BASE_BIN=target/baseline/kompressor
```

The replay runs with keep-warm off, so the one intended difference from the
baseline binary across the whole refactor — the ping body — is not in it, and
the result must be **zero differing requests**.
Then one paid run, recorded in `docs/BENCHMARK.md`: the 18-trial keep-warm
check on the final binary with defaults.

---

## 3. Sequencing and effort

```
T0 ──► T1 ──► T2A ──► T2B
        │
        ├──► T3 (proxy)   ─┐
        ├──► T4 (core,     ├──► T6
        │        engine,   │
        │        store)    │
        └──► T5 (server,  ─┘
                 cli, stats)
```

T2A must land before T3D, because it takes `keep_warm_for` out of `handler.rs`.
T2B's config key lands in `config.rs` if tier 4 has not run, and in
`config/proxy.rs` + `config/env.rs` + `config/providers.rs` if it has; whichever
merges second rebases a five-line change.

Rough size, in reviewable PRs: T0 1, T1 8, T2 2, T3 4 moves + 3 extractions,
T4 5 moves + 2 extractions, T5 4 moves + 3 extractions, T6 3. About 35 PRs,
most of them moves that review in minutes with `--color-moved`.

## 4. Risks

| Risk | Where | Mitigation |
|---|---|---|
| A move silently changes behaviour (a `use` now resolves to a different item of the same name) | everywhere | R1; `replay-diff` byte comparison at every gate; clippy `-D warnings` catches shadowed imports |
| Private item becomes reachable | splits | R3, `unreachable_pub` |
| Upstream rejects `max_tokens: 0` | T2 | shape rules, immediate one-token fallback, per-upstream memo, config switch, live probe before merge |
| A zero ping is accepted but does not refresh the entry | T2 | it would show as `cache_read == 0` at the next ping, which already ends the wait; the Harbor check compares cache-loss turns with the last 2.7.x run before the default ships |
| Step order inside `compress_messages` / `run` changes during extraction | T3D, T4B | characterisation tests written first; golden vectors and corpus replay must be exact; sequence stays in one function |
| Merge conflicts with feature work during a long refactor | T3, T4 | one module per PR, merged quickly; freeze feature PRs on a module for the day its move lands |
| `git blame` loses history across moves | all | pure-move commits (`git log --follow`, `blame -C -C` see through them); list the move commits in `.git-blame-ignore-revs` |
| Compile or link time grows | T6A | measured against the T0 baseline; single-binary fallback described in 6A |

## 5. Out of scope

- The crate graph, crate names and public API.
- Any change to compression output, wire behaviour or the stats schema, other
  than the keep-warm ping body in tier 2.
- Rewriting the `apply_*_field` ladders as a table (behaviour of error
  reporting would change; needs its own decision).
- `scripts/harbor/bench.py` and `scripts/kompressor-sweep/*.sh`.
- A model-aware keep-warm minimum prefix (K7), recorded as follow-up.

## 6. As implemented

Production lines before, and after the split:

| Module | Before | Files now | Largest |
|---|---:|---:|---|
| `proxy/src/handler` | 3,449 | 11 | 674 (`rewrite.rs`) |
| `proxy/src/stream` | 2,529 | 11 | 589 (`round.rs`) |
| `proxy/src/prefixcache` | 1,536 | 7 | 378 (`identity.rs`) |
| `proxy/src/keepwarm` | 887 | 6 | 370 (`wait.rs`) |
| `proxy/src/drift` | 996 | 4 | 410 (`segments.rs`) |
| `core/src/config` | 2,673 | 13 | 672 (`env.rs`) |
| `core/src/backup` | 1,238 | 5 | 568 (`recovery.rs`) |
| `engine/src/messages` | 1,663 | 6 | 696 (`compress.rs`) |
| `engine/src/pipeline` | 1,102 | 4 | 390 (`whole.rs`) |
| `engine/src/logs` | 1,008 | 3 | 465 (`fold.rs`) |
| `store/src/sqlite` | 1,559 | 4 | 513 (`mod.rs`) |
| `server/src/maintenance` | 1,979 | 7 | 644 (`status.rs`) |
| `cli/src/setup` | a directory | 12 | 697 (`apply.rs`) |
| `cli/src/wrap` | a directory | 11 | 794 (`opencode.rs`) |
| `cli/src/serve` | 1,121 | 4 | 516 (`mod.rs`) |
| `cli/src/stats` | 936 | 5 | 409 (`reports.rs`) |

No function is over 150 lines and no file over its limit, apart from the eight
entries of `scripts/dev/module-size.json`: `detect_content_with`,
`apply_proxy_field`, `apply_structured`, the command dispatch
`cli::main::run`, and the four engine files 4C leaves whole.

Not done, because they need credentials and money:

- `scripts/bench/probe-zero-ping.sh` has not been run against a provider, by
  either path. `cache_keep_warm_zero_tokens` is `true` on the strength of the
  provider's documentation and the one-token fallback; the criterion in tier 2
  still stands, and a failed probe means shipping `false`.
- The 18-trial Harbor keep-warm check.

Line coverage was not measured: `cargo-llvm-cov` is not part of the toolchain
here.

Where the result differs from the plan:

- **6A uses the single-binary fallback.** One binary per file made rebuilding
  the tests 26–31% slower, over the 20% line. The files are modules of
  `server/tests/api/`, `cli/tests/cli/`, `proxy/tests/proxy/` and
  `stats/tests/database/`, which brings it back level. Integration tests moved:
  `api::t` to `api::<subject>::t`, `maintenance::t` to
  `api::maintenance_<subject>::t`, `cli::t` and `proxy::t` likewise. No test
  was renamed. The CLI's fifth subject is `serve`, not `wrap`, which had no
  integration tests.
- **6B has no `mcp.py`**: the runner had no MCP section to move.
- **3D** has three more files than planned: `rewrite.rs`, `tools.rs` and
  `outbound.rs`.
- **4B**: `Pass::message` takes the index and the whole slice, since pricing a
  promotion reads the conversation. Keep-inline logs now carry the target
  `kompressor_engine::messages::compress::promote`; a filter on
  `kompressor_engine::messages` still matches them.
- **2C**: a refusal of a zero ping is remembered for the upstream only when the
  one-token retry is not refused too, so a request that is bad for another
  reason does not turn zero pings off.
- K7, a model-aware minimum prefix, remains a follow-up.

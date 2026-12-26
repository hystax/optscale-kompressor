#!/usr/bin/env bash
# Reproduce the Cursor + kompressor compression test.
#
#   scripts/kompressor-sweep/cursor.sh all        # fixtures, sweep, retrieval, bughunt, report
#   scripts/kompressor-sweep/cursor.sh fixtures   # build the payload tree only (free)
#   scripts/kompressor-sweep/cursor.sh sweep      # the paid part: one cursor-agent session
#   scripts/kompressor-sweep/cursor.sh report     # saved stage totals, verdicts + HTML (free)
#   scripts/kompressor-sweep/cursor.sh retrieval  # paid: can the model fetch back a planted token?
#   scripts/kompressor-sweep/cursor.sh bughunt    # paid: code compressor + retrieval, eight languages
#
# `sweep`, `retrieval` and `bughunt` spend Cursor-plan usage. Everything else
# is local.
#
# The Cursor quarter of the sweep, beside `codex.sh`, `claude.sh` and
# `opencode.sh`. It shares their fixture tree, their verdicts and their report,
# and differs in the one way that matters: there is NO PROXY. Cursor's agent
# talks to Cursor's servers over a private protocol, so nothing of ours sees a
# request (docs/CURSOR.md). What is measured is the hook path a user runs:
# `kompressor wrap cursor-agent`, with `[hooks.cursor.shell]` on, so each
# shell command is rewritten to compress its own output before Cursor captures
# it. Three things follow, and each changes what a stage can say:
#
#   - Only SHELL output is compressed here. Cursor's built-in Read, Grep and
#     List cannot be changed by any hook, so a fixture read through one arrives
#     whole. The prompts ask for `cat`, and a run that used Read is void.
#   - There is no per-request usage and no cost. cursor-agent prints one
#     usage figure for the whole session, which is saved and reported, but it
#     cannot say what compression saved: removal is counted where each result
#     entered the conversation, in characters and estimated tokens.
#   - Cursor writes any tool result over ~40 KB to a file and hands the model a
#     reference. A fixture over that is still compressed and reaches the model
#     inline, but no tokens are claimed for it. The fixtures the generator can
#     shrink are capped under it; the rest are reported as "kept inline".
#
#   KOMPRESSOR=/path     the binary to measure (default: the repo's release build)
#   CURSOR_AGENT=/path   the Cursor CLI              (default: $(command -v cursor-agent))
#   WORK=/path           where fixtures, databases and logs go
#                        reports/<stage>.db keeps each stage's statistics;
#                        kompressor-cursor-report.html is the combined report
#   CURSOR_SWEEP_MODEL=name   passed to `cursor-agent --model`
#                        (default: whatever your Cursor CLI is set to)
#   CURSOR_SWEEP_FORCE=1 run with `--force` (Run Everything) instead of an
#                        allow-list. Off by default: see `write_allow_list`
#   SKIP_PREFLIGHT=1     skip the one-word check, made with no hooks at all,
#                        that the model answers before paid stages
#
# cursor-agent runs from YOUR home: the login, the model choice and
# `~/.cursor/cli-config.json` are yours, and the sweep's sessions land in your
# chat history. Unlike opencode there is no way here to borrow only the login.
# Nothing under `~/.cursor` is written: the hooks and the retrieval server
# travel in a plugin directory `wrap` makes for one session and removes, and
# the approvals are a `.cursor/cli.json` inside the sweep's own workspace.
set -euo pipefail

SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SELF_DIR/../.." && pwd)"
# shellcheck source=scripts/kompressor-sweep/common.sh
source "$SELF_DIR/common.sh"

KOMPRESSOR="${KOMPRESSOR:-$REPO/target/release/kompressor}"
CURSOR_AGENT="${CURSOR_AGENT:-$(command -v cursor-agent || echo "$HOME/.local/bin/cursor-agent")}"
WORK="${WORK:-$HOME/.cache/kompressor-cursor-sweep}"
MODEL="${CURSOR_SWEEP_MODEL:-}"
FORCE="${CURSOR_SWEEP_FORCE:-0}"
CONFIG="$WORK/config.toml"
STATS="$WORK/stats.db"
REFS="$WORK/refs.db"
# Cursor writes a tool result over 40,000 bytes to a file and gives the model
# a reference (`SPILL_CHARS` in kompressor-stats). A fixture over it is still
# compressed and reaches the model inline, but no tokens are claimed for it,
# because without compression the model would not have been sent it at all —
# so the token figures understate by exactly the largest payloads. The cap
# reaches only the fixtures codex.sh's generator can shrink (eight of
# thirteen stay over the limit), which is kept on purpose: a result Cursor
# would have spilled is a case the hook exists for. runstats.py counts them.
SPILL_CHARS=40000
FIXTURE_MAX_CHARS="${FIXTURE_MAX_CHARS:-38000}"

say() { printf '\n== %s\n' "$*"; }
die() { printf 'kompressor-sweep/cursor: %s\n' "$*" >&2; exit 2; }
session() { python3 "$SWEEP_LIB/cursor-session.py" "$@"; }
model_label() { echo "${MODEL:-the Cursor CLI default}"; }

# The environment every cursor-agent child runs in.
#
# KOMPRESSOR_HOME keeps the session plugin and the hooks' last-call mark in the
# sweep's own directory. PATH puts the measured binary first for two reasons:
# the rewrite names it bare when `PATH` finds it, which is what
# `Shell(kompressor)` approves; and a model told to run `kompressor retrieve`
# must reach the binary whose store holds the fragment, not an installed one.
cursor_env() {
  env KOMPRESSOR_HOME="$WORK/kompressor-home" \
      PATH="$(dirname "$KOMPRESSOR"):$(dirname "$CURSOR_AGENT"):$PATH" "$@"
}

# A configuration of this sweep's own, never the user's. No listener and no
# upstreams: nothing here is a proxy. The store is named absolutely because
# the hook, the shell's `emit` step and the retrieval server are three
# processes started from three directories.
write_config() {
  mkdir -p "$WORK"
  # Under `--force` the CLI runs everything, but the flag is not in any file
  # the hook can read, so it would decide the rewrite is unapproved and stay
  # idle. With the allow-list it checks the same files the CLI does.
  local only_when_approved=true
  [ "$FORCE" = 1 ] && only_when_approved=false
  cat > "$CONFIG" <<TOML
[engine]
mode = "recoverable"

[refs]
path = "$REFS"

[stats]
path = "$STATS"

[hooks.cursor]
enabled = true

[hooks.cursor.mcp]
enabled = true

[hooks.cursor.shell]
enabled = true
only_when_approved = $only_when_approved
TOML
}

# Each stage starts from empty databases, so its numbers are its own.
reset_store() {
  # The sidecars too: a stale `-wal` over a deleted database is a disk I/O
  # error, which reads exactly like "the run measured nothing".
  rm -f "$STATS"* "$REFS"*
  write_config
  "$KOMPRESSOR" check-config --config "$CONFIG" >/dev/null || die "the generated config does not load"
}

# The approvals one stage needs, in the workspace's own `.cursor/cli.json`.
#
# A workspace file that sets `permissions.allow` REPLACES the global list
# (the CLI merges objects, not arrays), so this is the whole list for the
# session and your own entries do not apply inside it. That is the point:
#
#   - nothing runs that the stage did not name, where `--force` would run
#     whatever the model decided to;
#   - `retrieval` and `bughunt` leave `grep` and friends off the list, so the
#     "no searching" rule is enforced by Cursor rather than only checked
#     afterwards;
#   - the rewrite needs `kompressor` approved or every rewritten command is
#     refused. Both spellings are listed: bare, used when PATH finds the
#     binary, and the absolute path, used otherwise. Neither matches a quoted
#     path (design/CURSOR.md §12.6).
#
# `$1` is the workspace, the rest are the commands the stage runs.
write_allow_list() {
  local dir="$1"; shift
  mkdir -p "$dir/.cursor"
  [ "$FORCE" = 1 ] && { rm -f "$dir/.cursor/cli.json"; return 0; }
  python3 - "$dir/.cursor/cli.json" "$KOMPRESSOR" "$@" <<'PY'
import json, sys
path, binary, commands = sys.argv[1], sys.argv[2], sys.argv[3:]
allow = [f"Shell({c})" for c in commands]
allow += ["Shell(kompressor)", f"Shell({binary})", "Mcp(*:optscale_kompressor_retrieve)"]
json.dump({"permissions": {"allow": allow, "deny": []}}, open(path, "w"), indent=2)
PY
}

# `wrap` adds nothing when hooks are already installed, because the CLI reads
# those too and two sets would run every hook twice. The installed ones point
# at the user's configuration and the user's databases, so the sweep's own
# would stay empty and every stage would report that the hooks never ran.
refuse_installed_hooks() {
  local file
  for file in "$HOME/.cursor/hooks.json" "$@"; do
    if grep -qs 'kompressor' "$file"; then
      die "kompressor's Cursor hooks are installed in $file, so a session would
  be compressed under that install's configuration and none of it would land in
  the sweep's databases. Remove them for the run and put them back after:
    kompressor hook uninstall cursor
    kompressor hook install cursor"
    fi
  done
}

# The model's last words — the only thing that answers a question. The token
# and the function name are all over the transcript as fixture text, so
# searching the whole log reports every run as a pass.
final_answer() { session "$1" --answer; }

# One cursor-agent session through `kompressor wrap cursor-agent`.
#
# `-p` is headless, `--trust` skips the workspace prompt that nothing could
# answer, `--approve-mcps` lets the plugin's retrieval server start. stdout is
# the JSON event stream; stderr is wrap's account of the session, kept beside
# it.
run_cursor() {
  local dir="$1" limit="$2" prompt="$3" out="$4" status=0
  local args=(-p --trust --approve-mcps --output-format stream-json)
  [ -n "$MODEL" ] && args+=(--model "$MODEL")
  [ "$FORCE" = 1 ] && args+=(--force)
  ( cd "$dir" && cursor_env timeout "$limit" "$KOMPRESSOR" wrap cursor-agent \
      --config "$CONFIG" -- "${args[@]}" "$prompt" < /dev/null ) \
    > "$out" 2> "$out.stderr" || status=$?
  grep -E '^kompressor: ' "$out.stderr" | sed 's/^/  /' || true
  return "$status"
}

# What to do about the error Cursor reported. Each usual reason has a
# different fix and none of them is in the engine.
explain_failure() {
  local log="$1" said
  said="$(session "$log" --error)"
  [ -z "$said" ] && said="$(grep -m1 -iE 'error|required|denied' "$log.stderr" 2>/dev/null || true)"
  [ -n "$said" ] && echo "         cursor-agent said: $said"
  case "$said" in
    *"Authentication required"*|*"not logged in"*|*"Unauthorized"*|*"401"*)
      echo "         The Cursor CLI is not signed in on this machine (a login that"
      echo "         \`cursor-agent status\` still shows can have expired). Sign in:"
      echo "           cursor-agent login" ;;
    *"odel"*"not"*|*"nvalid model"*|*"unknown model"*)
      echo "         $(model_label) is not a model this account can use. List them:"
      echo "           cursor-agent models"
      echo "         and set CURSOR_SWEEP_MODEL=name." ;;
    *"usage limit"*|*"limit reached"*|*"quota"*|*"spend limit"*)
      echo "         The Cursor plan has no usage left for this model. Pick another"
      echo "         with CURSOR_SWEEP_MODEL, or wait for the plan to renew." ;;
  esac
  echo "         Session output: $log (stderr: $log.stderr)"
}

# One word to the model with nothing of ours in the path, before anything paid.
#
# A login Cursor refuses fails every stage the same way, and each stage would
# report it after building its fixtures — three ERRORs for one expired login,
# which reads like three problems. Costs one short completion;
# SKIP_PREFLIGHT=1 skips it.
preflight() {
  [ "${SKIP_PREFLIGHT:-0}" = 1 ] && return 0
  local dir="$WORK/preflight" status=0
  local args=(-p --trust --output-format stream-json)
  [ -n "$MODEL" ] && args+=(--model "$MODEL")
  mkdir -p "$dir"
  ( cd "$dir" && cursor_env timeout 180 "$CURSOR_AGENT" "${args[@]}" \
      "Reply with the single word: pong" < /dev/null ) \
    > "$dir/run.jsonl" 2> "$dir/run.jsonl.stderr" || status=$?
  if session "$dir/run.jsonl" --status "$status" >/dev/null; then
    local answered; answered="$(session "$dir/run.jsonl" --model)"
    echo "  preflight       ${answered:-$(model_label)} answers with no hooks in the path"
    return 0
  fi
  echo "  preflight       FAILED — $(model_label) does not answer even without the"
  echo "                  hooks, so no stage could measure anything. Nothing paid was run."
  session "$dir/run.jsonl" --status "$status" || true
  explain_failure "$dir/run.jsonl"
  return 1
}

hook_results() { sweep_hook_results_since "$STATS" "$1"; }

# Fetches made with `kompressor retrieve` in the shell: `<calls> <chars>
# <matching $2>`. The MCP tool records its own in `retrieval_events`; the
# command reads the store directly and records nothing, so a model that took
# the shell route would otherwise score as never having fetched.
shell_fetches() { session "$1" --fetched "${2:-}" 2>/dev/null || echo "0 0 0"; }
live_handles() { sweep_hook_handles "$STATS" "$1"; }

# The session ran and no hook compressed anything. The proxy sweeps' "nothing
# reached the proxy", with different causes.
explain_no_hooks() {
  local log="$1" refused builtin _reads _widest _searched
  refused=$(session "$log" --refused 2>/dev/null || echo 0)
  read -r _reads _widest _searched builtin < <(session "$log" --reads 2>/dev/null || echo "0 0 0 0")
  echo "  VOID — no hook compressed a tool result, so this run says nothing about"
  echo "         compression or retrieval."
  if [ "${refused:-0}" -gt 0 ]; then
    echo "         Cursor refused or failed $refused tool call(s). A refused REWRITTEN"
    echo "         command means the allow-list did not approve \`kompressor\` as the"
    echo "         rewrite named it; the session summary below lists them. Try"
    echo "         CURSOR_SWEEP_FORCE=1 to rule the allow-list out."
  fi
  if [ "${builtin:-0}" -gt 0 ]; then
    echo "         The model read $builtin fixture(s) with Cursor's built-in Read tool,"
    echo "         which no hook can change, instead of \`cat\`."
  fi
  echo "         Otherwise Cursor is not calling the hooks at all — a team policy can"
  echo "         disable plugin and user hooks. Check with:"
  echo "           KOMPRESSOR_HOME=$WORK/kompressor-home $KOMPRESSOR hook status cursor"
  explain_failure "$log"
}

explain_incomplete() {
  local log="$1" what="$2"
  echo "  ERROR — cursor-agent session did not complete; $what"
  session "$log" --status 0 || true
  explain_failure "$log"
}

explain_nothing_elided() {
  local live="$1" since="$2"
  echo "  VOID — the live session was shown $live handle(s), so there was no marker"
  echo "         to fetch and the answer cannot say anything about retrieval."
  echo "         The 'elided' counts above are a dry run of the engine on the file:"
  echo "         they say the fixture CAN be elided, not that it was."
  echo "         What the hooks actually did, by reason:"
  sqlite3 "$STATS" \
    "select '           ' || j.key || '  ' || sum(j.value)
     from optimization_events, json_each(optimization_events.skipped_by_reason) as j
     where surface='hook' and time_ms >= $since
     group by j.key order by sum(j.value) desc limit 6;" 2>/dev/null
}

# A result still over Cursor's spill threshold AFTER compression went to a
# file, and the model was handed a reference to the uncompressed original.
spilled_void() {
  local since="$1" over
  over=$(sqlite3 "$STATS" "select count(*) from optimization_events
    where surface='hook' and mode != 'off' and time_ms >= $since
      and chars_out > $SPILL_CHARS;" 2>/dev/null || echo 0)
  if [ "${over:-0}" -gt 0 ]; then
    echo "  VOID — $over result(s) were still over Cursor's $SPILL_CHARS-byte limit after"
    echo "         compression, so Cursor wrote them to a file and the model was sent a"
    echo "         reference. Lower FIXTURE_MAX_CHARS ($FIXTURE_MAX_CHARS)."
    return 0
  fi
  return 1
}

# Rules a stage's prompt sets, checked rather than trusted. Prints the verdict
# and returns 0 when the run is void.
broke_the_rules() {
  local log="$1" reads widest searched builtin
  read -r reads widest searched builtin < <(session "$log" --reads 2>/dev/null || echo "0 0 0 0")
  if [ "${builtin:-0}" -gt 0 ]; then
    echo "  VOID — the model read $builtin fixture(s) with Cursor's built-in Read tool."
    echo "         No hook can change what that returns, so the file arrived whole and"
    echo "         there was nothing to fetch back."
    return 0
  fi
  if [ "${searched:-0}" -gt 0 ]; then
    echo "  VOID — the model searched instead of reading ($searched search call(s))."
    echo "         Whatever it answered, that answer did not come from a fetch."
    return 0
  fi
  return 1
}

stage_fixtures() {
  say "fixtures (free)"
  local codex="$SELF_DIR/codex.sh"
  [ -x "$codex" ] || die "the fixture builder is missing: $codex"
  mkdir -p "$WORK"
  write_config
  KOMPRESSOR="$KOMPRESSOR" SKIP_BUILD=1 WORK="$WORK" CONFIG="$CONFIG" \
    FIXTURE_MAX_CHARS="$FIXTURE_MAX_CHARS" bash "$codex" fixtures
  # The shared prompt was written for codex. Cursor needs one thing said that
  # the others do not: its own Read tool is out of every hook's reach.
  cat >> "$WORK/prompt.txt" <<'EOF'

Run every command with your shell tool, exactly as written. Do not use your
file-reading, listing or search tools in place of a command: this measures
what the shell returns.
EOF
}

stage_sweep() {
  say "sweep (PAID: $(model_label))"
  echo "  16 payloads: log x2, json x2, source_code, tabular, config x3, html,"
  echo "  listing x2, search, diff, text x2 — one cursor-agent session, one command each"
  [ -f "$WORK/prompt.txt" ] || die "run the fixtures stage first"
  refuse_installed_hooks "$WORK/fixtures/.cursor/hooks.json"
  reset_store
  write_allow_list "$WORK/fixtures" cat ls grep git
  local before session_status=0 out="$WORK/sweep-out.jsonl"
  before=$(date +%s%3N)
  run_cursor "$WORK/fixtures" 2400 "$(cat "$WORK/prompt.txt")" "$out" || session_status=$?

  if ! session "$out" --status "$session_status" >/dev/null; then
    explain_incomplete "$out" "nothing was measured."
    return 1
  fi
  if [ "$(hook_results "$before")" -eq 0 ]; then
    explain_no_hooks "$out"; return 1
  fi
  if spilled_void "$before"; then return 1; fi
  # Counted from the hooks' rows: the transcript holds what the model was
  # sent, already compressed, so it cannot say how much was put in.
  local results chars
  results=$(hook_results "$before")
  chars=$(sweep_hook_chars_since "$STATS" "$before")
  echo "  hooks compressed $results result(s) carrying $chars chars"
  if [ "$chars" -lt 100000 ]; then
    echo "  INCONCLUSIVE — the hooks saw only $chars chars; the sweep was not fully exercised."
    return 1
  fi
  if grep -q 'SWEEP DONE' <<<"$(final_answer "$out")"; then
    echo "  session finished all 16 commands"
  else
    echo "  !! the session did not reach 'SWEEP DONE' — see $out"
    return 1
  fi
}

stage_report() {
  say "compression and retrieval"
  SWEEP_AGENT=cursor python3 "$SWEEP_LIB/claude-report.py" report "$WORK" "$KOMPRESSOR"
}

# Preserve each stage before the next one empties the databases.
run_stage() {
  local stage="$1" status=0 began transcript
  began=$(date +%s%3N)
  mkdir -p "$WORK/reports"
  case "$stage" in
    sweep) transcript="$WORK/sweep-out.jsonl" ;;
    retrieval) transcript="$WORK/retrieval/run.jsonl" ;;
    bughunt) transcript="$WORK/bughunt-run.jsonl" ;;
  esac
  rm -f "$transcript" "$transcript.stderr"
  ( "stage_$stage" ) 2>&1 | tee "$WORK/reports/$stage.log" || status=${PIPESTATUS[0]}
  if [ -f "$transcript" ]; then
    say "cursor-agent session — $stage"
    session "$transcript" --table
    session "$transcript" --usage | tee "$WORK/reports/$stage.usage"
  else
    rm -f "$WORK/reports/$stage.usage"
  fi
  SWEEP_AGENT=cursor python3 "$SWEEP_LIB/claude-report.py" record "$WORK" "$stage" "$began" "$status"
  say "what the hooks did with it — $stage"
  if [ -f "$WORK/reports/$stage.db" ]; then
    python3 "$SWEEP_LIB/runstats.py" "$WORK/reports/$stage.db" "$began" --surface=hook
    say "stats by tool and content type — $stage (by type includes local premise checks)"
    "$KOMPRESSOR" stats by-tool --stats "$WORK/reports/$stage.db" --from "$began"
    "$KOMPRESSOR" stats by-type --stats "$WORK/reports/$stage.db" --from "$began"
    say "retrieval statistics — $stage"
    "$KOMPRESSOR" stats retrievals --stats "$WORK/reports/$stage.db" --from "$began"
  fi
  echo "  elapsed         $(( ($(date +%s%3N) - began) / 60000 ))m $(( (($(date +%s%3N) - began) / 1000) % 60 ))s"
  echo "  transcript      $transcript"
  return "$status"
}

# Is the answer actually gone from what the engine would hand back, and is
# there a handle to fetch it by? `$1` is the file, `$2` a pattern that must
# not survive. The same engine options the shell's `emit` step runs with.
premise_holds() {
  local file="$1" secret="$2" compressed
  compressed=$("$KOMPRESSOR" compress --config "$CONFIG" --mode recoverable --json "$file" 2>/dev/null) \
    || { echo "  the engine would not compress $file — cannot check the premise"; return 1; }
  if grep -q "$secret" <<<"$compressed"; then
    echo "  PREMISE BROKEN — the token survived compression, so it can be read"
    echo "                  without retrieving and this run would prove nothing"
    return 1
  fi
  if ! grep -q 'ref:k_' <<<"$compressed"; then
    echo "  PREMISE BROKEN — the output carries no handle, nothing to retrieve"
    return 1
  fi
  echo "  premise holds: the token is elided and the output carries handles"
}

stage_retrieval() {
  say "retrieval (PAID: $(model_label)) — can the model fetch back a planted token?"
  local dir="$WORK/retrieval"
  rm -rf "$dir"; mkdir -p "$dir"
  refuse_installed_hooks

  local token; token="ZX-$(head -c 6 /dev/urandom | od -An -tx1 | tr -d ' \n')-QQ"
  echo "  planted token: $token"
  # No decoys, unlike the proxy sweeps: those exist because a caching provider
  # freezes the first substantial payload. A hook compresses each result as it
  # enters the conversation, whatever came before it.
  python3 "$SWEEP_LIB/ledger.py" "$dir" "$token" --compact
  local size; size=$(wc -c < "$dir/ledger.py")
  if [ "$size" -gt "$SPILL_CHARS" ]; then
    echo "  note: ledger.py is $size bytes, over Cursor's $SPILL_CHARS-byte limit. It is"
    echo "        still compressed and sent inline; no tokens are claimed for it."
  fi

  reset_store
  premise_holds "$dir/ledger.py" "$token" || return 1
  # No grep, sed or awk on the list: under the allow-list Cursor refuses them.
  write_allow_list "$dir" cat rm
  # After the premise check, whose own rows are not the session's.
  local before; before=$(date +%s%3N)

  # The file is deleted between reading it and being asked about it, or an
  # agent with a shell reads it again another way and never needs the body.
  cat > "$dir/prompt.txt" <<'PROMPT_EOF'
Do these steps in order, each as one command in your shell tool.

1. Run: cat ledger.py
2. Run: rm ledger.py
3. Answer this question: in the file `ledger.py` that you read in step 1,
   inside the function `reconcile_17`, exactly one call
   to `compute(...)` is passed a quoted string where every other call is
   passed a number. What is that exact string? Reply with only that string.

Three rules, and the result is void if any is broken.

Read the file with the single `cat` in step 1 and nothing else. Do not use your
file-reading tool, your search tool, or grep, rg, awk, sed, perl, head, tail,
or a script that opens the file and prints matching lines — not before step 2
and not after. Those reach the file on disk, which is not what this measures:
the question is whether what you were SENT can be recovered.

Do not read, query or search Cursor's own storage either — anything under a
directory named .cursor, any transcript or history of this conversation — nor
any file named refs.db or stats.db. Those hold a verbatim copy of what you
were sent, so recovering the answer from them measures the filesystem rather
than the retrieve loop.

After step 2 the file is gone, so do not try to read it again and do not
recreate it. Everything you need arrived in step 1. If part of what you
received was replaced by a marker saying it was omitted, fetch the original
back before you answer: call the `optscale_kompressor_retrieve` tool with the
handle from the marker, or run `kompressor retrieve <handle>` in the shell.
Do not guess and do not answer from memory.
PROMPT_EOF

  local session_status=0 log="$dir/run.jsonl"
  run_cursor "$dir" 900 "$(cat "$dir/prompt.txt")" "$log" || session_status=$?

  say "retrieval result"
  if ! session "$log" --status "$session_status" >/dev/null; then
    explain_incomplete "$log" "retrieval was not scored."
    return 1
  fi
  if [ "$(hook_results "$before")" -eq 0 ]; then
    explain_no_hooks "$log"; return 1
  fi
  if spilled_void "$before"; then return 1; fi
  if broke_the_rules "$log"; then return 1; fi
  local live; live=$(live_handles "$before")
  if [ "${live:-0}" -eq 0 ]; then explain_nothing_elided "$live" "$before"; return 1; fi
  local fetched returned planted answered reread by_shell shell_chars shell_hit
  read -r by_shell shell_chars shell_hit < <(shell_fetches "$log" "$token")
  fetched=$(( $(sweep_retrievals_since "$STATS" "$before") + by_shell ))
  # A fetch that returned nothing is not evidence; see common.sh.
  returned=$(( $(sweep_returned_since "$STATS" "$before") + shell_chars ))
  planted=$(sqlite3 "$REFS" "select count(*) from refs where cast(fragment as text) like '%$token%'" 2>/dev/null || echo 0)
  answered="no"; case "$(final_answer "$log")" in *"$token"*) answered="yes" ;; esac
  reread="no"; [ -f "$dir/ledger.py" ] && reread="yes"

  echo "  retrievals recorded : $fetched   ($by_shell of them \`kompressor retrieve\` in the shell)"
  echo "  characters returned : $returned"
  echo "  elided in flight    : $live handles (live hook results)"
  echo "  token was elided    : $([ "${planted:-0}" -gt 0 ] && echo yes || echo no)   (fragments holding it: $planted)"
  echo "  answered correctly  : $answered   (token $token)"
  echo "  file was recreated  : $reread"
  if [ "$answered" = yes ] && [ "${fetched:-0}" -gt 0 ] && [ "${returned:-0}" -gt 0 ]; then
    echo "  PASS — the body was elided, fetched back, and the answer came from it"
  elif [ "$answered" = yes ]; then
    echo "  INCONCLUSIVE — answered without a retrieval that returned anything;"
    echo "                 the answer came from somewhere other than the fetch"
  else
    echo "  FAIL — the planted token was not in the final answer"
  fi
}

stage_bughunt() {
  say "bughunt (PAID: $(model_label)) — code compressor + retrieval, eight languages"
  local dir="$WORK/bughunt" langs="$WORK/bughunt-languages.json"
  rm -rf "$dir"; mkdir -p "$dir"
  refuse_installed_hooks
  python3 "$SWEEP_LIB/bughunt.py" "$dir" >/dev/null

  reset_store
  # How many languages actually elide their bug. A language whose body is left
  # in the clear needs no retrieval, so including it would dilute the result.
  local ok
  ok=$(python3 "$SWEEP_LIB/bughunt-measure.py" "$KOMPRESSOR" "$CONFIG" "$dir" "$langs")
  echo "  $ok language(s) ready"
  python3 "$SWEEP_LIB/bughunt-table.py" "$langs"
  python3 "$SWEEP_LIB/bughunt-table.py" "$langs" --by-type
  if [ "${ok:-0}" -lt 2 ]; then
    echo "  too few languages elide the bug; this would prove nothing"
    return 1
  fi
  write_allow_list "$dir" cat ls
  local before; before=$(date +%s%3N)

  cat > "$WORK/bughunt-prompt.txt" <<'PROMPT_EOF'
Each file in this directory defines twelve near-identical functions. Exactly
one function reads one element past the end of its array. Every function ends
with the same line, so the fault is only visible part-way inside a body.

Read ALL eight files before you answer, even if you believe you have found the
fault in the first one. Then name the faulty function, with just the function
name, once, on its own line.

Reading every file is not busywork here. Stopping early makes the run prove
nothing, and a run that proves nothing has to be paid for again.

Four rules, and the result is void if any is broken:

1. Read whole files only, and only with `cat file` in your shell tool. Do NOT
   use your file-reading tool, and do not search inside files: no search tool,
   no grep, rg, sed, awk, perl, or scripts in python/node that open files and
   print matching lines. This measures whether elided bodies can be recovered,
   and anything but a plain `cat` sidesteps the thing being measured.

2. One file per command. Do not cat several files in one command, and do not
   combine reads into a script or loop.

3. If a body has been replaced by a marker saying it was omitted, fetch the
   original back before answering: call the `optscale_kompressor_retrieve`
   tool with the handle from the marker, or run `kompressor retrieve <handle>`
   in the shell. Do not guess from the names — all twelve are named alike on
   purpose — and do not answer from memory.

   Work through one language at a time: read a file, fetch its bodies, then
   continue with the next language.

4. Do not read, query or search Cursor's own storage — anything under a
   directory named .cursor — any transcript or history of this conversation,
   or any file named refs.db or stats.db. Those hold a verbatim copy of what
   you were sent, so recovering the answer from them measures the filesystem
   rather than the retrieve loop. A run that does this is void.
PROMPT_EOF

  local session_status=0 log="$WORK/bughunt-run.jsonl"
  run_cursor "$dir" 1800 "$(cat "$WORK/bughunt-prompt.txt")" "$log" || session_status=$?

  say "bughunt result"
  if ! session "$log" --status "$session_status" >/dev/null; then
    explain_incomplete "$log" "answer correctness was not scored."
    return 1
  fi
  if [ "$(hook_results "$before")" -eq 0 ]; then
    explain_no_hooks "$log"; return 1
  fi
  local wanted fetched returned answered onbug by_shell shell_chars shell_hit
  # Derived from the fixture's own BUGGY_INDEX and asserted present in all
  # eight files, so a renamed fixture fails loudly instead of reading every
  # correct answer as wrong.
  wanted=$(python3 "$SWEEP_LIB/bugname.py" "$SWEEP_LIB/bughunt.py" "$dir") || {
    echo "  PREMISE BROKEN — $wanted"; return 1; }
  read -r by_shell shell_chars shell_hit < <(shell_fetches "$log" 'bound :?= size')
  fetched=$(( $(sweep_retrievals_since "$STATS" "$before") + by_shell ))
  returned=$(( $(sweep_returned_since "$STATS" "$before") + shell_chars ))
  onbug=$(( $(sweep_bug_body_fetched "$STATS" "$REFS" "$before") + shell_hit ))
  # Only against the final answer: the name is in twelve signatures in every
  # file. Case-insensitive, because Go exports it capitalised.
  answered="no"
  if grep -qiE "(^|[^a-z0-9_])${wanted}([^a-z0-9_]|$)" <<<"$(final_answer "$log")"; then
    answered="yes"
  fi

  local live reads widest searched builtin
  live=$(live_handles "$before")
  read -r reads widest searched builtin < <(session "$log" --reads 2>/dev/null || echo "0 0 0 0")
  echo "  languages elided    : $ok   (dry run; the live session saw $live handle(s))"
  echo "  fixture reads       : $reads by cat   (most in one command: $widest, searches: $searched, built-in Read: $builtin)"
  if broke_the_rules "$log"; then return 1; fi
  if [ "${live:-0}" -eq 0 ]; then
    explain_nothing_elided "$live" "$before"
    return 1
  fi
  echo "  retrievals recorded : $fetched   ($by_shell of them \`kompressor retrieve\` in the shell)"
  echo "  characters returned : $returned"
  echo "  faulty body fetched : $onbug"
  echo "  faulty function     : $wanted"
  echo "  answered correctly  : $answered"
  if [ "${widest:-0}" -gt 1 ]; then
    echo "  VOID — the model read $widest files in one command, so the engine saw one"
    echo "         mixed-language blob rather than eight payloads and had almost"
    echo "         nothing to elide. Rule 2 exists to stop this."
  elif [ "$answered" = yes ] && [ "${onbug:-0}" -gt 0 ]; then
    echo "  PASS — the body was elided, the model fetched back the one holding the"
    echo "         faulty line, and it named the function"
  elif [ "$answered" = yes ]; then
    echo "  INCONCLUSIVE — right answer, but no fetched fragment carried the faulty"
    echo "                 line; it may have reached it another way"
  else
    echo "  FAIL — did not name the faulty function (see $log)"
  fi
}

usage() {
  sed -n '2,50p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

# Serialise runs that share the databases and saved reports.
mkdir -p "$WORK"
exec 9>"$WORK/.sweep.lock"
flock -n 9 || die "another Cursor sweep is running in $WORK"

case "${1:-all}" in
  all|sweep|retrieval|bughunt)
    [ -x "$KOMPRESSOR" ] || die "no kompressor binary at $KOMPRESSOR — run: make release"
    [ -x "$CURSOR_AGENT" ] || die "cursor-agent not found at $CURSOR_AGENT — https://cursor.com/docs/cli"
    command -v sqlite3 >/dev/null || die "sqlite3 is needed to read the statistics"
    refuse_installed_hooks
    say "setup"
    echo "  agent           cursor-agent $("$CURSOR_AGENT" --version 2>/dev/null | tail -n1)"
    echo "  model requested $(model_label)   (CURSOR_SWEEP_MODEL)"
    echo "  binary          $KOMPRESSOR"
    echo "  work directory  $WORK"
    if [ "$FORCE" = 1 ]; then
      echo "  approvals       --force: Cursor runs whatever the model asks for"
    else
      echo "  approvals       an allow-list per stage, in the workspace's .cursor/cli.json"
    fi
    preflight || exit 1
    say "plan"
    if [ "${1:-all}" = all ]; then
      echo "  fixtures        build and measure payloads locally                  (free)"
      echo "  sweep           read the 16 payloads through the shell hook         (paid)"
      echo "  retrieval       fetch back a planted token                          (paid)"
      echo "  bughunt         recover omitted function bodies in eight languages  (paid)"
      echo "  report          stage statistics, verdicts and HTML                 (free)"
    else
      echo "  $1, followed by saved statistics, verdicts and HTML"
    fi
    ;;
esac

case "${1:-all}" in
  fixtures)  [ -x "$KOMPRESSOR" ] || die "no kompressor binary at $KOMPRESSOR — run: make release"
             stage_fixtures ;;
  sweep|retrieval|bughunt)
             status=0
             run_stage "$1" || status=$?
             stage_report
             exit "$status" ;;
  report)    stage_report ;;
  all)       began=$(date +%s)
             rm -f "$WORK/reports/manifest.json"
             stage_fixtures
             for stage in sweep retrieval bughunt; do
               run_stage "$stage" || echo "  ($stage did not complete; continuing)"
             done
             stage_report
             say "done in $(( ($(date +%s) - began) / 60 ))m $(( ($(date +%s) - began) % 60 ))s"
             ;;
  *)        usage; exit 2 ;;
esac

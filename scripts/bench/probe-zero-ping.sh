#!/usr/bin/env bash
# Does an upstream take a keep-warm ping of `max_tokens: 0`?
#
#   ANTHROPIC_API_KEY=…    scripts/bench/probe-zero-ping.sh
#   ANTHROPIC_AUTH_TOKEN=… scripts/bench/probe-zero-ping.sh https://gateway.example
#
# Sends one request with a cached prefix, shaped like Claude Code's (adaptive
# thinking, a system prompt marked for caching), then the same request the way
# the proxy pings it: `max_tokens: 0`, `stream: false`. Prints the status, the
# stop reason and the usage of both, and exits non-zero unless the second one
# was answered 200 with no content, no output tokens and a cache read.
#
# It uses the caller's own credentials and COSTS MONEY: a few cents, for one
# cache write of about 6,000 tokens and one read of it. Nothing in CI runs it.
#
#   MODEL=…   the model to ask (default claude-opus-5-5)
#   BETA=…    an `anthropic-beta` header to send, as the client under test does
set -euo pipefail

BASE="${1:-https://api.anthropic.com}"
MODEL="${MODEL:-claude-opus-5-5}"

for tool in curl python3; do
  command -v "$tool" >/dev/null || { echo "$tool is not installed" >&2; exit 2; }
done
if [[ -n "${ANTHROPIC_API_KEY:-}" ]]; then
  auth="x-api-key: $ANTHROPIC_API_KEY"
elif [[ -n "${ANTHROPIC_AUTH_TOKEN:-}" ]]; then
  auth="authorization: Bearer $ANTHROPIC_AUTH_TOKEN"
else
  echo "set ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN" >&2
  exit 2
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
umask 077
# In a file, not in the arguments, where `ps` would show it.
{
  echo "$auth"
  echo "content-type: application/json"
  echo "anthropic-version: 2023-06-01"
  if [[ -n "${BETA:-}" ]]; then echo "anthropic-beta: $BETA"; fi
} > "$work/headers"

# A prefix of its own each time, so the first request writes the cache.
python3 - "$MODEL" "$work" <<'PY'
import json, sys, uuid
model, work = sys.argv[1:]
prefix = f"Probe {uuid.uuid4()}.\n" + "\n".join(
    f"Rule {n}: answer the question that was asked and nothing else." for n in range(400)
)
first = {
    "model": model,
    "max_tokens": 64,
    "stream": False,
    "thinking": {"type": "adaptive"},
    "system": [{"type": "text", "text": prefix, "cache_control": {"type": "ephemeral"}}],
    "messages": [{"role": "user", "content": "Reply with the word ok."}],
}
json.dump(first, open(f"{work}/first.json", "w"))
json.dump(dict(first, max_tokens=0), open(f"{work}/ping.json", "w"))
PY

for step in first ping; do
  curl -sS --max-time 120 -H @"$work/headers" --data-binary @"$work/$step.json" \
    -o "$work/$step.reply" -w '%{http_code}' "${BASE%/}/v1/messages" > "$work/$step.status"
done

python3 - "$work" <<'PY'
import json, sys
work = sys.argv[1]
replies = {}
for step in ("first", "ping"):
    status = int(open(f"{work}/{step}.status").read())
    text = open(f"{work}/{step}.reply").read()
    try:
        body = json.loads(text)
    except ValueError:
        body = {"unreadable": text[:300]}
    replies[step] = status, body
    print(f"{step}: {status}")
    for key in ("stop_reason", "content", "usage", "error", "unreadable"):
        if key in body:
            print(f"  {key}: {json.dumps(body[key])}")
status, body = replies["ping"]
usage = body.get("usage") or {}
wrong = [
    what
    for what, ok in (
        ("the first request was not answered", replies["first"][0] == 200),
        ("the ping was not answered 200", status == 200),
        ("the ping came back with content", body.get("content") == []),
        ("the ping was billed for output", usage.get("output_tokens") == 0),
        ("the ping read nothing from cache", (usage.get("cache_read_input_tokens") or 0) > 0),
    )
    if not ok
]
for what in wrong:
    print(f"FAIL: {what}")
if wrong:
    print("set proxy.cache_keep_warm_zero_tokens = false for this upstream")
print("ok: this upstream takes a zero-token ping" if not wrong else "")
sys.exit(bool(wrong))
PY

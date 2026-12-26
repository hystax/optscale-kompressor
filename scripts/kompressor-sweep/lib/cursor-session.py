"""Read a `cursor-agent -p --output-format stream-json` transcript.

    cursor-session.py LOG                  summary: tool results, refusals, errors
    cursor-session.py LOG --count          `<results> <chars>`
    cursor-session.py LOG --table          the summary, plus one line per tool result
    cursor-session.py LOG --status EXIT    exit 1, saying why, unless the session completed
    cursor-session.py LOG --answer         the model's last words
    cursor-session.py LOG --reads          `<fixture_reads> <max_in_one_command> <searches> <builtin_reads>`
    cursor-session.py LOG --refused        how many tool calls Cursor did not run
    cursor-session.py LOG --fetched [REGEX]  `<calls> <chars> <matching>`: `kompressor retrieve`
                                           run in the shell, what it printed, and how
                                           many of those outputs match REGEX
    cursor-session.py LOG --error          the first error Cursor reported, if any
    cursor-session.py LOG --model          the model Cursor says answered
    cursor-session.py LOG --usage          the session's token usage, as Cursor reported it

One event per line. The ones that matter here:

    {"type":"system","subtype":"init","model":"…",…}
    {"type":"assistant","message":{"content":[{"type":"text","text":"…"}]}}
    {"type":"tool_call","subtype":"started"|"completed","call_id":"…",
        "tool_call":{"shellToolCall":{"args":{"command":"…"},"result":{"success":{…}}}}}
    {"type":"result","subtype":"success","is_error":false,"result":"…",
        "usage":{"inputTokens":…,"outputTokens":…,"cacheReadTokens":…,"cacheWriteTokens":…}}

The key under `tool_call` names the tool (`shellToolCall`, `readToolCall`,
`grepToolCall`, `mcpToolCall`, …) and the key under `result` says how it ended.
A shell result is `{"success":{"exitCode":0,"stdout":…,"stderr":…,
"interleavedOutput":…}}` and its output is read from those fields (CLI
2026.11.22). For every other tool, whose results differ by tool and between
builds, the output is every string under `result`, joined.

`usage` is the whole session's, counted by Cursor: the one provider-side
figure a `--print` session gives. It is not a bill, and it is one number per
session, so it cannot say what compression saved — only an A/B of two runs can.

What the transcript shows is what the MODEL received — under the shell hook,
already compressed. The uncompressed sizes are in `stats.db`, not here, which
is the opposite of the proxy sweeps and why this script has no `--analyse`.
"""
import json
import re
import sys

# The shell way to fetch a fragment back, which the session-start guidance
# offers beside the MCP tool. It reads the store directly and writes no
# `retrieval_events` row, so the transcript is the only record of it.
RETRIEVE = re.compile(r"\bkompressor(\s+--?\S+)*\s+retrieve\b")
SEARCH = re.compile(r"\b(grep|rg|egrep|awk|perl|sqlite3)\b|sed -n .*/p|readFileSync")
FIXTURE = re.compile(r"\b[Ll]edger\.(c|cpp|go|java|js|py|rs|ts)\b")
# Built-in tools that reach a file's text without the shell. No hook can
# change what they return, so a fixture read through one arrives whole and
# the run measures nothing; a search through one never needed a marker.
BUILTIN_READ = {"readToolCall"}
BUILTIN_SEARCH = {"grepToolCall", "semSearchToolCall"}


def events(path):
    for line in open(path, encoding="utf-8", errors="replace"):
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if isinstance(event, dict):
            yield event


def strings(value):
    """Every string under `value`, in document order."""
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item)


def message_text(message):
    content = (message or {}).get("content")
    if isinstance(content, str):
        return content
    return "".join(
        part.get("text") or ""
        for part in content or []
        if isinstance(part, dict) and part.get("type") == "text"
    )


def unpack(tool_call):
    """`(kind, args, outcome, output)` of one `tool_call` object."""
    for kind, body in (tool_call or {}).items():
        if not isinstance(body, dict):
            continue
        args = body.get("args") if isinstance(body.get("args"), dict) else {}
        result = body.get("result")
        outcome, output = None, ""
        if isinstance(result, dict) and result:
            outcome = next(iter(result))
            inner = result[outcome] if isinstance(result[outcome], dict) else {}
            if kind == "shellToolCall" and "stdout" in inner:
                # `interleavedOutput` is stdout and stderr as they arrived,
                # which is what the model is shown; the two fields are the
                # same text again, so joining every string would double it.
                output = inner.get("interleavedOutput") or (
                    str(inner.get("stdout") or "") + str(inner.get("stderr") or ""))
                if inner.get("exitCode") not in (0, None):
                    outcome = f"exit {inner.get('exitCode')}"
            else:
                output = "\n".join(strings(result))
        return kind, args, outcome, output
    return "tool", {}, None, ""


def label_of(kind, args):
    label = args.get("command") or args.get("path")
    if not label:
        # `getMcpToolsToolCall` looks a tool up and `mcpToolCall` calls it;
        # both carry the same `toolName`, so the kind has to be in the label.
        name = args.get("toolName") or args.get("name") or ""
        label = f"{kind.removesuffix('ToolCall')}: {name}" if name else kind
    return " ".join(str(label).split())


calls = []          # (kind, args, outcome, output), one per completed call
texts, errors = [], []
model, final = "", None
for event in events(sys.argv[1]):
    kind = event.get("type")
    if kind == "system" and event.get("subtype") == "init":
        model = event.get("model") or model
    elif kind == "assistant":
        text = message_text(event.get("message"))
        if text.strip():
            texts.append(text)
    elif kind == "tool_call" and event.get("subtype") == "completed":
        calls.append(unpack(event.get("tool_call")))
    elif kind == "result":
        final = event
    elif kind == "error":
        error = event.get("error")
        if isinstance(error, dict):
            error = error.get("message") or json.dumps(error)
        errors.append(str(error or event.get("message") or json.dumps(event))[:1000])

if final is not None and final.get("is_error"):
    errors.append(str(final.get("result") or final.get("subtype") or "the result is an error")[:1000])

# A call Cursor did not run ends in something other than `success`: the user
# rejected it (no approval under `-p`), or the allow-list did. A command that
# ran and failed is not a refusal.
refused = [(k, a, o) for k, a, o, _ in calls
           if o is not None and o != "success" and not o.startswith("exit ")]
results = [(label_of(k, a), out, o) for k, a, o, out in calls]

if "--count" in sys.argv:
    print(len(results), sum(len(content) for _, content, _ in results))
elif "--answer" in sys.argv:
    # The last thing the model wrote, not the `result` field: on some builds
    # that field is every assistant message of the turn joined, and the
    # bughunt's function names are all over the narration before the answer.
    answer = texts[-1] if texts else str((final or {}).get("result") or "")
    print(answer[-4000:])
elif "--error" in sys.argv:
    print(errors[0] if errors else "")
elif "--model" in sys.argv:
    print(model)
elif "--usage" in sys.argv:
    usage = (final or {}).get("usage")
    if isinstance(usage, dict) and usage:
        print("  session usage (as Cursor counted it; not a bill)")
        for key, label in (("inputTokens", "fresh input"), ("cacheReadTokens", "cache reads"),
                           ("cacheWriteTokens", "cache writes"), ("outputTokens", "output"),
                           ("reasoningTokens", "of it reasoning")):
            value = usage.get(key)
            print(f"    {label:<16}{value:,}" if isinstance(value, int) else f"    {label:<16}not reported")
        print(f"    model           {model or 'not reported'}")
    else:
        print("  session usage   not reported by this cursor-agent build")
elif "--refused" in sys.argv:
    print(len(refused))
elif "--fetched" in sys.argv:
    index = sys.argv.index("--fetched")
    wanted = re.compile(sys.argv[index + 1]) if len(sys.argv) > index + 1 else None
    outputs = [out for kind, args, outcome, out in calls
               if kind == "shellToolCall" and outcome == "success"
               and RETRIEVE.search(str(args.get("command") or ""))]
    print(len(outputs), sum(len(out) for out in outputs),
          sum(1 for out in outputs if wanted and wanted.search(out)))
elif "--reads" in sys.argv:
    reads = searches = widest = builtin = 0
    for kind, args, _, _ in calls:
        payload = json.dumps(args)
        hits = len({m.group(0) for m in FIXTURE.finditer(payload)})
        if kind in BUILTIN_SEARCH:
            searches += 1
        elif kind in BUILTIN_READ:
            builtin += hits
        elif kind == "shellToolCall":
            # A fetch names a handle, never a fixture, and is not a search.
            if RETRIEVE.search(payload):
                continue
            if SEARCH.search(payload):
                searches += 1
            reads += hits
            # Each shell command is captured and compressed on its own, so
            # side-by-side calls are fine here; several files in ONE command
            # are one mixed blob, which is what the rule is about.
            widest = max(widest, hits)
    print(reads, widest, searches, builtin)
elif "--status" in sys.argv:
    status = int(sys.argv[sys.argv.index("--status") + 1])
    if status or errors or final is None or final.get("subtype") != "success":
        if status == 124:
            print("  cursor-agent was stopped at the stage's time limit.")
        elif status:
            print(f"  cursor-agent exit status: {status}")
        if errors:
            print(f"  cursor-agent reported: {errors[0]}")
        elif final is None:
            print("  cursor-agent produced no result event.")
        elif final.get("subtype") != "success":
            print(f"  the session ended with {final.get('subtype')!r}, not 'success'.")
        sys.exit(1)
else:
    print(f"  tool results    {len(results)} carrying {sum(len(c) for _, c, _ in results):,} chars"
          " (as the model received them)")
    print(f"  not run         {len(refused)} call(s) refused or failed")
    for kind, args, outcome in refused[:5]:
        print(f"                  {outcome}: {label_of(kind, args)[:90]}")
    if model:
        print(f"  model           {model}")
    if errors:
        print(f"  errors          {len(errors)}; first: {errors[0][:300]}")
    if "--table" in sys.argv:
        print("\n  per-tool output (what the model received, after the hook)")
        print(f"  {'command / tool':<64}{'chars':>10}  outcome")
        print("  " + "-" * 88)
        for label, content, outcome in results:
            print(f"  {label[:63]:<64}{len(content):>10,}  {outcome or '?'}")

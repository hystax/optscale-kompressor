"""What each mode promises, asserted on the bytes the provider received."""

import json
import re

from .http import API, PROXY, get, post, recorded, reset_provider
from .checks import HANDLE, MODES, OMISSION_MARKERS, check, log_payload
from .refs import compress_raw


def surfaces_answer() -> None:
    print("\nsurfaces")
    for path in ("/healthz", "/readyz", "/metrics"):
        try:
            status, _ = get(f"{API}{path}")
        except Exception as error:  # noqa: BLE001
            status = repr(error)
        check(status == 200, f"GET {path}", f"got {status}")


def proxy_flow_in_every_mode() -> dict:
    """The whole path, per mode, asserted on what the upstream received."""
    print("\nproxy flow, per mode")
    handles_by_mode: dict[str, list[str]] = {}
    payload = log_payload()

    for mode in MODES:
        reset_provider()
        body = {
            "model": "gpt-4",
            "messages": [
                {"role": "user", "content": "summarise the log"},
                {"role": "user", "content": payload},
            ],
        }
        sent = len(json.dumps(body).encode())
        status, headers, _ = post(
            f"{PROXY}/v1/chat/completions", body, {"x-kompressor-mode": mode}
        )
        check(status == 200, f"[{mode}] proxy relays a completion", f"status {status}")
        check(
            headers.get("x-kompressor-mode") == mode,
            f"[{mode}] response says which mode handled it",
            f"got {headers.get('x-kompressor-mode')!r}",
        )

        seen = recorded()
        if not check(seen, f"[{mode}] the upstream was reached"):
            continue
        upstream = seen[0]["body"]
        got = seen[0]["bytes"]

        # The claim that matters for a lossy mode: the provider received less
        # than the client sent. Everything else is downstream of that.
        #
        # Lossless is exempt and must be: it drops nothing, so on a payload
        # with no reversible transform available it forwards the original —
        # and the retrieve tool the proxy appends can make the body *larger*.
        # Its guarantee is checked below instead, as the guarantee it makes.
        if mode != "lossless":
            check(
                got < sent,
                f"[{mode}] the upstream received a smaller body",
                f"{sent} sent, {got} received",
            )

        found = HANDLE.findall(upstream)
        marked = any(marker in upstream for marker in OMISSION_MARKERS)
        handles_by_mode[mode] = found

        if mode == "recoverable":
            check(marked, "[recoverable] the elision is announced")
            # "at least one", not "every": the cross-message fold elides
            # without minting anything, and `cross_turn_fold_needs_no_handle`
            # is where that form is checked. This payload is a single message,
            # so nothing here can take that path — but the label used to claim
            # more than the assertion, which is how the gap stayed invisible.
            check(bool(found), "[recoverable] what it dropped is behind a handle")
        elif mode == "aggressive":
            check(marked, "[aggressive] the elision is announced")
            check(
                not found,
                "[aggressive] and retains nothing",
                f"{len(found)} handle(s) leaked into an unrecoverable mode",
            )
        else:  # lossless
            check(
                not marked and not found,
                "[lossless] nothing is dropped and nothing is retained",
                "an omission marker or handle appeared in the one mode that promises neither",
            )
            # The size of the body is the wrong question for this mode; whether
            # the content survived is the right one. Both ends of the payload
            # have to still be there, because a compressor that kept a head and
            # dropped a tail would pass every other check here.
            lines = payload.splitlines()
            check(
                lines[0] in upstream and lines[-1] in upstream,
                "[lossless] the payload reaches the upstream intact",
                "the first or last line of the input did not survive",
            )

    return handles_by_mode


def the_control_arm_forwards_unchanged_and_says_so() -> None:
    """`off` is a real mode on the wire, not a missing one.

    This is the uncompressed baseline a cost comparison is measured against, and
    for most of this project's life it could not be run: `--mode off` was written
    into `[engine] mode`, which has three variants and no passthrough, so every
    control run died at `check-config` before spending anything. Thirty-odd
    compressed runs were collected against no baseline at all.

    Three claims, because a baseline that fails any of them is worse than none:
    the provider gets exactly what the client sent, the response says `off` so a
    run can be told apart from a compressed one afterwards, and the request is
    still *recorded* — a control arm that produces no telemetry is an expensive
    way to prove the proxy can forward bytes.
    """
    print("\ncontrol arm")
    reset_provider()
    payload = log_payload()
    body = {
        "model": "gpt-4",
        "messages": [
            {"role": "user", "content": "summarise the log"},
            {"role": "user", "content": payload},
        ],
    }
    sent = json.dumps(body)
    status, headers, _ = post(
        f"{PROXY}/v1/chat/completions", body, {"x-kompressor-mode": "off"}
    )
    check(status == 200, "[off] the proxy relays a completion", f"status {status}")
    check(
        headers.get("x-kompressor-mode") == "off",
        "[off] the response says the run was not compressed",
        f"got {headers.get('x-kompressor-mode')!r}",
    )

    seen = recorded()
    if not check(seen, "[off] the upstream was reached"):
        return
    check(
        seen[0]["body"] == sent,
        "[off] the provider received exactly what the client sent",
        f"{len(seen[0]['body'])} bytes against {len(sent)}",
    )
    check(
        "ref:k_" not in seen[0]["body"],
        "[off] and nothing was elided behind a handle",
    )


def subscription_routing() -> None:
    """The same request goes to a different place depending on who is asking.

    Codex under a ChatGPT plan sends an ordinary Responses body to
    `chatgpt.com/backend-api/codex/responses`; under an API key it sends the
    same body to `api.openai.com/v1/responses`. Only the credential
    distinguishes them, so the proxy has to route on it — and forwarding a
    subscriber to the API-key host returns 404, which Codex reads as an invalid
    session and stops using the subscription at all.

    Both halves are checked on the path the provider recorded, because the
    failure this guards against is the proxy believing it routed correctly.
    """
    print("\nsubscription routing")
    payload = log_payload()
    body = {
        "model": "gpt-5.5",
        "input": [
            {"role": "user", "content": "summarise the log"},
            {"role": "user", "content": payload},
        ],
    }
    sent = len(json.dumps(body).encode())

    # A subscription caller: a known CLI carrying something that is not a
    # per-token key. Both signals are needed; either alone classifies as payg.
    reset_provider()
    status, _, _ = post(
        f"{PROXY}/v1/responses",
        body,
        {
            "user-agent": "codex_exec/0.155.1 (Linux; x86_64)",
            "authorization": "Bearer chatgpt-plan-token-not-an-api-key",
        },
    )
    check(status == 200, "a subscription caller is relayed", f"status {status}")
    seen = recorded()
    if check(seen, "and reached the upstream"):
        check(
            seen[0]["path"] == "/backend-api/codex/responses",
            "on the subscription path",
            f"recorded {seen[0]['path']!r}",
        )
        # The rewrite has to leave a path the family detector still knows, or
        # the body is forwarded whole and nothing reports it.
        check(
            seen[0]["bytes"] < sent,
            "and the body was still compressed after the rewrite",
            f"{sent} sent, {seen[0]['bytes']} received",
        )

    # The same request under an API key must not be rewritten.
    reset_provider()
    status, _, _ = post(
        f"{PROXY}/v1/responses",
        body,
        {
            "user-agent": "codex_exec/0.155.1 (Linux; x86_64)",
            "authorization": "Bearer sk-an-ordinary-api-key",
        },
    )
    check(status == 200, "an API-key caller is relayed", f"status {status}")
    seen = recorded()
    if check(seen, "and reached the upstream"):
        check(
            seen[0]["path"] == "/v1/responses",
            "on the ordinary path, not the subscription one",
            f"recorded {seen[0]['path']!r}",
        )


def never_larger_and_deterministic() -> None:
    """Two invariants the README puts above ratio, checked over the wire."""
    print("\ninvariants")
    payloads = {
        "log": log_payload(200),
        "prose": "Some ordinary prose that no compressor should claim. " * 40,
        "tiny": "short",
        "json": json.dumps([{"id": i, "name": f"row-{i}", "ok": True} for i in range(200)]),
    }
    for mode in MODES:
        for name, text in payloads.items():
            first = compress_raw(text, mode)
            second = compress_raw(text, mode)
            check(
                len(first) <= len(text),
                f"[{mode}] {name}: never larger than its input",
                f"{len(text)} -> {len(first)}",
            )
            check(
                first == second,
                f"[{mode}] {name}: the same input gives the same bytes",
            )


def cross_turn_fold_needs_no_handle() -> None:
    """The one elision in `recoverable` that mints nothing, end to end.

    Every other fold in this mode retains what it dropped, and the suite asserts
    that. The cross-message fold is the exception and it changes what the mode
    promises, so it is checked as its own guarantee rather than left to the
    unit tests: what leaves the machine is the thing this suite exists to look
    at, and this behaviour is only reachable across *messages*, which no
    single-payload check can reach.

    The trade is only sound if the text is genuinely still there. A fold that
    elided the repeat *and* let the first copy be compressed would be lossy in
    the one mode that promises it is not — so the earlier message carrying the
    run verbatim is the assertion that matters here, not the saving.
    """
    print("\ncross-message fold")
    # The fold must save more bytes than the injected retrieve tool costs.
    # Use longer lines here. Adding more lines can trigger listing compression
    # on the first copy, leaving no verbatim run for the second to reference.
    run = "\n".join(
        f"def handler_{i}(request, context, configuration, permissions, session, metadata):"
        f"  # repeated verbatim across turns {i}"
        for i in range(40)
    )

    reset_provider()
    body = {
        "model": "gpt-4",
        "messages": [
            {"role": "user", "content": "here is the module:\n" + run},
            {"role": "user", "content": "here it is again:\n" + run},
        ],
    }
    status, _, _ = post(
        f"{PROXY}/v1/chat/completions", body, {"x-kompressor-mode": "recoverable"}
    )
    check(status == 200, "[cross-turn] the proxy relays it", f"status {status}")

    seen = recorded()
    if not check(seen, "[cross-turn] the upstream was reached"):
        return
    upstream = seen[0]["body"]
    sent = len(json.dumps(body).encode())
    got = seen[0]["bytes"]

    check(
        got < sent,
        "[cross-turn] the upstream received a smaller body",
        f"{sent} sent, {got} received",
    )
    messages = json.loads(upstream)["messages"]
    folded = messages[-1]["content"]
    check(
        "shown in full earlier in this conversation" in folded,
        "[cross-turn] the fold announces itself and says where the text went",
    )

    # The point of the whole exercise: no handle, and none needed.
    check(
        not HANDLE.findall(folded),
        "[cross-turn] the later message keeps no handle",
        "a fold whose text is still in the conversation should mint nothing",
    )
    check(
        run in messages[0]["content"],
        "[cross-turn] and the earlier message still carries the run verbatim",
        "the fold elided a repeat whose original did not survive, which is lossy",
    )


def declines_are_honest() -> None:
    """The two ways the proxy is *supposed* to remove nothing.

    A request that compresses nothing is not a failure, and the engine names
    which kind it was — `prefix_frozen`, `no_compressible_content`. Nothing
    checked either end to end, and the first is the one that matters: a client
    that pins its prompt with `cache_control` must get its bytes to the provider
    untouched, because rewriting one of them drops the cache hit rate to zero
    and raises the bill silently. Measured on a real Claude Code session, that
    is every message it sends.
    """
    print("\nhonest declines")
    payload = log_payload()

    # 1. A trailing cache_control marker pins the whole prompt. The compressible
    #    payload is in there and must still arrive byte for byte.
    reset_provider()
    body = {
        "model": "claude-3-5-sonnet-20241022",
        "max_tokens": 64,
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": payload},
                    {
                        "type": "text",
                        "text": "summarise it",
                        "cache_control": {"type": "ephemeral"},
                    },
                ],
            }
        ],
    }
    status, _, _ = post(f"{PROXY}/v1/messages", body)
    seen = recorded()
    check(status == 200, "a pinned prompt is relayed", f"status {status}")
    # Asserted on the serialized body rather than by walking it: the guarantee
    # is about bytes, and a shape-specific walk would pass a request whose
    # structure changed underneath it.
    # Any recorded body, not the last: a turn the mock answers with a tool call
    # makes the proxy send a second round, and the invariant is about what the
    # provider was shown — not about which of those requests was final.
    if seen:
        needle = json.dumps(payload)[1:-1]
        check(
            any(needle in r.get("body", "") for r in seen),
            "a cache_control-pinned prompt reaches the provider byte for byte",
            f"the frozen prefix was rewritten in all {len(seen)} recorded request(s)",
        )
    else:
        check(False, "a cache_control-pinned prompt reaches the provider", "nothing recorded")

    # 2. Prose with no structure: eligible, looked at, and correctly left alone.
    reset_provider()
    prose = (
        "The quick brown fox jumps over the lazy dog near the riverbank at dusk. "
        "Nothing in this sentence repeats, tabulates or nests, and there is no "
        "structure here for any compressor to take hold of. "
    ) * 8
    body = {"model": "gpt-4", "messages": [{"role": "user", "content": prose}]}
    status, _, _ = post(f"{PROXY}/v1/chat/completions", body)
    seen = recorded()
    check(status == 200, "unstructured prose is relayed", f"status {status}")
    if seen:
        needle = json.dumps(prose)[1:-1]
        check(
            any(needle in r.get("body", "") for r in seen),
            "prose the engine cannot compress is forwarded unchanged",
            "the engine altered a payload it had nothing to remove from",
        )
    else:
        check(False, "unstructured prose reaches the provider", "nothing recorded")


def strict_lossless_round_trips() -> None:
    """A shorter log must retain line order, blank lines and the last LF."""
    print("\nstrict lossless log folding")
    frame = "Chunk ID: alpha\nWall time: 0.1 seconds\nProcess exited with code 1\nOutput:\n"
    line = "waiting indefinitely for a response from the service"
    other = "received the next event from the service"
    # Keep both runs and separated copies outside the default 20-line tail.
    tail = [f"final event {i} acknowledged" for i in range(20)]
    lines = [line] * 18 + [other, line, "", line] + [other] * 12 + tail
    for ending in ("", "\n"):
        original = frame + "\n".join(lines) + ending
        folded = compress_raw(original, "lossless")
        label = "with final LF" if ending else "without final LF"
        check(len(folded) < len(original) and " [×18]" in folded and " [×12]" in folded,
              f"adjacent identical lines actually fold {label}")
        expanded = []
        for row in folded.split("\n"):
            match = re.fullmatch(r"(.*) \[×([1-9][0-9]*)\]", row)
            if match and int(match[2]) <= len(lines):
                expanded.extend([match[1]] * int(match[2]))
            else:
                expanded.append(row)
        check("\n".join(expanded).encode() == original.encode(),
              f"counts expand to the exact original bytes {label}")
    # A bare count would forget the exact line numbers of these grep hits.
    numbered = frame + "".join(f"{3*i:04}:{line}\n" for i in range(1, 61))
    grouped = compress_raw(numbered, "lossless")
    heading = frame + "[identical hits grouped by line number: 12,15:text]\n"
    check(len(grouped) < len(numbered) and grouped.startswith(heading),
          "repeated grep hits keep an explicit line-number list")
    expanded = []
    for row in grouped.removeprefix(heading).splitlines():
        numbers, _, text = row.partition(":")
        expanded.extend(f"{n}:{text}\n" for n in numbers.split(","))
    check(frame + "".join(expanded) == numbered,
          "grouped hits expand to the original numbered lines")
    for label, prefix in [("literal count", "literal [×3]\n"),
                          ("mixed terminators", "mixed\r\n"),
                          ("Unicode line separator", "mixed\u2028")]:
        original = frame + prefix + "\n".join(lines)
        check(compress_raw(original, "lossless") == original,
              f"strict lossless preserves {label} verbatim")

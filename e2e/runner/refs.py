"""Handles: every one resolves, and what a retrieval returns."""

import json

from .http import API, PROXY, post, recorded, reset_provider
from .checks import HANDLE, check, log_payload


def compress_raw(content: str, mode: str) -> str:
    status, _, body = post(
        f"{API}/v1/compress/raw", {"content": content, "options": {"mode": mode}}
    )
    if status != 200:
        raise SystemExit(f"/v1/compress/raw returned {status}: {body[:200]!r}")
    return json.loads(body)["content"]


def detect(content: str) -> str:
    status, _, body = post(f"{API}/v1/detect", {"content": content})
    if status != 200:
        # As loud as `compress_raw`. Answering "unknown" here filed every
        # payload under one type and left the per-type floors with nothing to
        # gate on.
        raise SystemExit(f"/v1/detect returned {status}: {body[:200]!r}")
    return json.loads(body).get("content_type", "unknown")


def every_handle_resolves(payload: str, label: str) -> None:
    """Every handle the view offers comes back with content.

    This is what `recoverable` promises and it is narrower than it sounds. The
    mode says every *elision* keeps a handle; it does not say the input can be
    reconstructed line by line, and a check that assumed so fails honestly on
    the log compressor — template normalisation rewrites a varying value into a
    placeholder rather than stashing the original, which is accounted for by
    the marker without being retained. "Accounted for" and "retained verbatim"
    are different promises and only the first is made.

    What would be a real defect is a handle in the view that resolves to
    nothing: the model is told it can ask, asks, and gets an empty answer. That
    is what this catches, over every handle rather than the first one.
    """
    view = compress_raw(payload, "recoverable")
    handles = sorted(set(HANDLE.findall(view)))
    if not check(handles, f"[{label}] recoverable mode minted handles"):
        return
    dangling, empty = [], []
    for handle in handles:
        status, _, body = post(f"{API}/v1/retrieve", {"ref": handle})
        got = json.loads(body) if status == 200 else {}
        if status != 200 or got.get("found") is not True:
            dangling.append(handle)
        elif not (got.get("content") or "").strip():
            empty.append(handle)
    check(
        not dangling,
        f"[{label}] all {len(handles)} handles resolve",
        f"dangling: {dangling[:3]}",
    )
    check(
        not empty,
        f"[{label}] and none of them resolves to nothing",
        f"empty: {empty[:3]}",
    )


def handles_are_never_dangling() -> None:
    """`every_handle_resolves` over the shapes that mint the most handles."""
    print("\nhandles")
    every_handle_resolves(search_payload(), "search")
    every_handle_resolves(log_payload(600), "log")


def search_payload(files: int = 40, per_file: int = 12) -> str:
    """grep -rn output: many files, each with several hits.

    Built rather than sampled from the corpus because this exercises the
    file-grouping and ranking path, which needs enough files to rank.
    """
    lines = []
    for f in range(files):
        for h in range(per_file):
            lines.append(
                f"crates/pkg{f:02d}/src/module_{f:02d}.rs:{100 + h * 7}:"
                f"    pub fn handler_{f:02d}_{h:02d}(request: &Request) -> Result<Response>"
            )
    return "\n".join(lines) + "\n"


def refs_and_retrievals(handles: list[str]) -> None:
    """A handle is only worth minting if it comes back."""
    print("\nrefs and retrievals")
    if not check(handles, "recoverable mode minted at least one handle"):
        return
    handle = handles[0]

    status, _, body = post(f"{API}/v1/retrieve", {"ref": handle})
    got = json.loads(body) if status == 200 else {}
    check(status == 200 and got.get("found") is True, f"{handle} resolves", f"status {status}")
    whole = got.get("content") or ""
    check(bool(whole.strip()), "and returns the fragment, not an empty hit")

    # A narrowed retrieval is the cheap path and the one a model is told to
    # prefer, so it has to actually narrow.
    status, _, body = post(
        f"{API}/v1/retrieve", {"ref": handle, "range": {"lines": {"start": 1, "end": 3}}}
    )
    ranged = json.loads(body) if status == 200 else {}
    check(
        ranged.get("found") is True and 0 < len(ranged.get("content") or "") < len(whole),
        "a line range returns less than the whole fragment",
        f"{len(ranged.get('content') or '')} of {len(whole)} chars",
    )

    # The regression this suite exists to hold: a range that selects nothing is
    # a *hit* with empty content, and used to arrive with no explanation at all,
    # so a model spent its next round learning nothing.
    status, _, body = post(
        f"{API}/v1/retrieve",
        {"ref": handle, "range": {"grep": {"pattern": "nothing-matches-this-xyzzy"}}},
    )
    empty = json.loads(body) if status == 200 else {}
    check(
        empty.get("found") is True and (empty.get("content") or "") == "",
        "a range that matches nothing is still a hit with empty content",
    )
    check(
        bool(empty.get("hint")),
        "and says how the range missed",
        f"no hint in {sorted(empty)}",
    )

    # A handle that was never minted must say so rather than invent anything.
    status, _, body = post(f"{API}/v1/retrieve", {"ref": "k_AAAAAAAAAAAA"})
    miss = json.loads(body) if status == 200 else {}
    check(miss.get("found") is False, "an unknown handle is a miss")
    check(bool(miss.get("hint")), "and the miss tells the model to regenerate")
    check("content" not in miss or not miss.get("content"), "and invents nothing")


def a_flat_range_is_served_as_the_window_it_names() -> None:
    """The retrieve argument a model sent on a real Harbor run, through the loop.

    `{"lines": 1, "end": 60}` is not the schema's shape, and the proxy used to
    log it as unusable and send the whole fragment back. It names one window;
    the round the provider sees next must carry that window, and say how the
    range was read. A range with two readings must say the narrowing failed.
    """
    print("\nretrieve ranges")
    for asked, want_status, want_ranged in (
        ({"lines": 1, "end": 60}, "normalized", True),
        ({"lines": 60}, "unusable", False),
    ):
        reset_provider()
        label = json.dumps(asked)
        body = {
            "model": "claude-x",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": log_payload(tag=f"range-{want_status}")}],
        }
        status, _, _ = post(
            f"{PROXY}/v1/messages",
            body,
            {"x-kompressor-mode": "recoverable", "x-e2e-range": json.dumps(asked)},
        )
        check(status == 200, f"[{label}] the client gets one answer", f"status {status}")
        seen = recorded()
        if not check(len(seen) >= 2, f"[{label}] the loop ran", f"{len(seen)} request(s)"):
            continue
        second = json.loads(seen[1]["body"])
        results = [
            block
            for message in second.get("messages", [])
            if isinstance(message.get("content"), list)
            for block in message["content"]
            if block.get("type") == "tool_result"
        ]
        if not check(bool(results), f"[{label}] the second round carries a tool result"):
            continue
        content = results[-1]["content"]
        text = content if isinstance(content, str) else "".join(
            part.get("text", "") for part in content if isinstance(part, dict)
        )
        try:
            answer = json.loads(text)
        except ValueError:
            check(False, f"[{label}] the tool result is the retriever's JSON", text[:120])
            continue
        check(
            answer.get("range_status") == want_status,
            f"[{label}] is reported as {want_status}",
            f"got {answer.get('range_status')!r}",
        )
        check(
            answer.get("ranged") is want_ranged,
            f"[{label}] {'narrows' if want_ranged else 'does not pretend to narrow'}",
            f"ranged {answer.get('ranged')!r}",
        )
        if want_ranged:
            lines = len((answer.get("content") or "").splitlines())
            check(lines <= 60, f"[{label}] returns at most the 60 lines asked for", f"{lines} lines")
        else:
            check(
                "could not be read" in (answer.get("hint") or ""),
                f"[{label}] says the narrowing failed",
                repr(answer.get("hint")),
            )

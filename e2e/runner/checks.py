"""What a check is, and what the sections share: failures, modes, markers, payloads."""

import re

MODES = ("aggressive", "lossless", "recoverable")

HANDLE = re.compile(r"ref:(k_[A-Za-z0-9_-]{12})")

# Markers the engine emits when it drops something. `has_marker` in the engine
# keys on the same literals; they are repeated rather than imported because a
# test that shares its subject's constants cannot catch them changing.
OMISSION_MARKERS = (" omitted", "[×", " chars]")

failures: list[str] = []

passed: list[str] = []

notes: list[str] = []


def check(ok: bool, what: str, detail: str = "") -> bool:
    if ok:
        print(f"  \033[32mok\033[0m   {what}")
        passed.append(what)
    else:
        print(f"  \033[31mFAIL\033[0m {what}" + (f"\n         {detail}" if detail else ""))
        failures.append(what)
    return ok


def log_payload(lines: int = 900, tag: str = "") -> str:
    """A redundant build log: the shape the engine is built for.

    `tag` makes the payload — and therefore the handle it compresses to, and
    the conversation the proxy identifies it as — unique to one scenario.

    Two scenarios sharing a payload are ONE conversation to the proxy, because
    identity is the conversation's opening text and these open with nothing
    else. That is not a quirk of the fixture: once a fragment has been fetched
    back in two separate requests the engine stops eliding it, so scenario
    three onward would find no handle to retrieve and the retrieve-loop checks
    would fail on a proxy that is working exactly as designed. Caught in CI by
    six checks at once.
    """
    head = f"2026-09-19T10:00:00Z INFO  scenario {tag}\n" if tag else ""
    return head + "\n".join(
        f"2026-09-19T10:{(i // 60) % 60:02d}:{i % 60:02d}Z INFO  worker[{i % 8}] "
        f"processing batch seq={i} items=128 elapsed_ms={(i * 37) % 90}"
        for i in range(lines)
    )

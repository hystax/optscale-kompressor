#!/usr/bin/env python3
"""A ratchet on the size of modules and functions.

    scripts/dev/module-size.py --check    # what `make size-check` runs
    scripts/dev/module-size.py --update   # re-record; deliberate, like bench-save

For every `crates/*/src/**/*.rs` this counts production lines, test lines and
the longest production function, and compares them with the limits:

    production file   800 lines
    test file       1,200 lines
    function          150 lines

`module-size.json` beside this script holds the sizes of whatever is over a
limit. `--check` fails when a file or function is over its limit and either is
not recorded there or has grown past the recorded value, so what is long can
only get shorter. It also fails when a recorded value is stale (the file shrank
or is gone), so the record always describes the tree.

Every entry needs a reason. `--update` keeps the ones already written and marks
a new entry `TODO`, which `--check` refuses: an exception is a decision, and
this is where it is written down.

"Test lines" are the lines of items under `#[cfg(test)]`, and the whole of a
file that is only compiled for tests (`*_tests.rs`, `tests.rs`, `*_bench.rs`,
or anything below a `tests/` directory). Files under `crates/*/tests/` are
integration tests and are held to the test limit.

Standard library only: no toolchain, about a second.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
RECORD = Path(__file__).with_suffix(".json")

LIMITS = {"production": 800, "test": 1200, "function": 150}

# One token at a time, longest construct first. Everything that can hide a
# brace (comments, strings, char literals) is matched whole so that what is
# left over is structure. A lifetime is matched before a char literal would
# swallow the text between two of them.
_OPAQUE = re.compile(
    r"""
      //[^\n]*
    | /\*
    | \b(?:br|cr|r)(?P<hashes>\#*)"
    | \b[bc]?"(?:[^"\\]|\\.)*"
    | "(?:[^"\\]|\\.)*"
    | b?'(?:[^'\\\n]|\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.))'
    """,
    re.VERBOSE | re.DOTALL,
)


def blank(source: str) -> str:
    """`source` with comments and literals replaced by spaces, newlines kept.

    Offsets and line numbers are unchanged, so positions found in the result
    are positions in the original.
    """
    out: list[str] = []
    at = 0
    while True:
        match = _OPAQUE.search(source, at)
        if match is None:
            out.append(source[at:])
            return "".join(out)
        end = match.end()
        text = match.group()
        if text == "/*":
            depth, end = 1, match.end()
            while depth and end < len(source):
                if source.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif source.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                else:
                    end += 1
        elif match.group("hashes") is not None:
            close = source.find('"' + match.group("hashes"), match.end())
            end = len(source) if close < 0 else close + 1 + len(match.group("hashes"))
        out.append(source[at : match.start()])
        out.append(re.sub(r"[^\n]", " ", source[match.start() : end]))
        at = end


def item_end(code: str, start: int) -> int:
    """The offset just past the item starting at `start`: its `;` or its `}`."""
    depth = 0
    for at in range(start, len(code)):
        char = code[at]
        if char in "([{":
            depth += 1
        elif char in ")]}":
            depth -= 1
            if depth == 0 and char == "}":
                return at + 1
        elif char == ";" and depth == 0:
            return at + 1
    return len(code)


_CFG_TEST = re.compile(r"#\[cfg\((?:test|all\(test\b[^\]]*)\)\]")
_ATTRIBUTE = re.compile(r"\s*#\[")
_FUNCTION = re.compile(r"\bfn\s+(\w+)")


def test_spans(code: str) -> list[tuple[int, int]]:
    """Offsets of every outermost `#[cfg(test)]` item, attributes included."""
    spans: list[tuple[int, int]] = []
    for match in _CFG_TEST.finditer(code):
        if spans and match.start() < spans[-1][1]:
            continue
        at = match.end()
        while attribute := _ATTRIBUTE.match(code, at):
            depth, at = 1, attribute.end()
            while depth and at < len(code):
                depth += {"[": 1, "]": -1}.get(code[at], 0)
                at += 1
        spans.append((match.start(), item_end(code, at)))
    return spans


def functions(code: str) -> list[tuple[str, int, int]]:
    """`(name, start, end)` of every function that has a body, nested included."""
    found = []
    for match in _FUNCTION.finditer(code):
        end = item_end(code, match.start())
        if code[end - 1] == "}":
            found.append((match.group(1), match.start(), end))
    return found


def is_test_file(path: Path) -> bool:
    return (
        path.stem in ("tests", "test_support")
        or path.stem.endswith(("_tests", "_bench"))
        or "tests" in path.parts[:-1]
    )


def measure(source: str, test_file: bool) -> dict:
    """Production lines, test lines, and every production function's length."""
    total = len(source.splitlines())
    if test_file:
        return {"production": 0, "test": total, "functions": {}}
    code = blank(source)
    spans = test_spans(code)
    test = sum(code.count("\n", start, end) + 1 for start, end in spans)
    lengths: dict[str, int] = {}
    for name, start, end in functions(code):
        if any(low <= start < high for low, high in spans):
            continue
        lines = code.count("\n", start, end) + 1
        lengths[name] = max(lines, lengths.get(name, 0))
    return {"production": total - test, "test": test, "functions": lengths}


def over_limits(repo: Path) -> dict[str, int]:
    """What is over a limit, as `kind path[::function]` to its size."""
    over: dict[str, int] = {}
    for path in sorted(repo.glob("crates/*/src/**/*.rs")) + sorted(
        repo.glob("crates/*/tests/**/*.rs")
    ):
        relative = path.relative_to(repo)
        sizes = measure(path.read_text(encoding="utf-8"), is_test_file(relative))
        for kind in ("production", "test"):
            if sizes[kind] > LIMITS[kind]:
                over[f"{kind} {relative.as_posix()}"] = sizes[kind]
        for name, lines in sizes["functions"].items():
            if lines > LIMITS["function"]:
                over[f"function {relative.as_posix()}::{name}"] = lines
    return over


def problems(over: dict[str, int], record: dict[str, dict]) -> list[str]:
    """Every way the tree and the record disagree, in words."""
    found = []
    for key, size in over.items():
        limit = LIMITS[key.split(" ", 1)[0]]
        entry = record.get(key)
        if entry is None:
            found.append(f"{key}: {size} lines, over the limit of {limit}")
        elif size > entry["lines"]:
            found.append(f"{key}: {size} lines, grew past its recorded {entry['lines']}")
        elif size < entry["lines"]:
            found.append(f"{key}: {size} lines, down from {entry['lines']}; run --update")
        if entry is not None and entry.get("reason", "TODO").startswith("TODO"):
            found.append(f"{key}: recorded without a reason")
    for key in record.keys() - over.keys():
        found.append(f"{key}: recorded, but no longer over a limit; run --update")
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true", help="fail if anything grew")
    mode.add_argument("--update", action="store_true", help="record the tree as it is")
    args = parser.parse_args()

    record = json.loads(RECORD.read_text()) if RECORD.exists() else {}
    over = over_limits(REPO)
    if args.update:
        updated = {
            key: {
                "lines": size,
                "reason": record.get(key, {}).get("reason", "TODO: say why"),
            }
            for key, size in sorted(over.items())
        }
        RECORD.write_text(json.dumps(updated, indent=2) + "\n")
        print(f"module-size: recorded {len(updated)} over a limit")
        return 0

    found = problems(over, record)
    for line in found:
        print(f"module-size: {line}", file=sys.stderr)
    if found:
        return 1
    print(f"module-size: ok ({len(record)} recorded exceptions)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

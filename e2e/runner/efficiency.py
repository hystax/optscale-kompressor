"""How much each kind of content shrinks through the HTTP surface."""

import gzip
import json
import os
from collections import defaultdict

from .checks import MODES, check
from .refs import compress_raw, detect

CORPUS = os.environ.get("CORPUS", "/corpus/corpus.jsonl.gz")


def a_truncated_frame_does_not_defeat_the_parser() -> None:
    """The frame codex writes when it cuts a tool result short.

    Its truncation notice sits *under* the `Output:` terminator, and a splitter
    that stops at the terminator leaves two lines of prose at the head of the
    body — which is a syntax error to every grammar, so the code compressor
    declines and a 40 KB Python result comes back whole. Measured through this
    surface: 0.00% with the notice in the body, ~87% with it in the frame.
    """
    print("\na truncated harness frame")
    body = "\n\n".join(
        "def transform_{n}(records, options=None):\n".format(n=n)
        + '    """Transform pass {n}."""\n'.format(n=n)
        + "".join(
            "    step_{k} = compute(records, {k}, offset={o})\n".format(k=k, o=n * k)
            for k in range(30)
        )
        + "    return records\n"
        for n in range(20)
    )
    framed = (
        "Chunk ID: e2e001\n"
        "Wall time: 0.0000 seconds\n"
        "Process exited with code 0\n"
        "Original token count: 16692\n"
        "Output:\n"
        "Warning: truncated output (original token count: 16692)\n"
        "Total output lines: 1577\n"
        "\n" + body
    )
    out = compress_raw(framed, "recoverable")
    removed = 100.0 * (len(framed) - len(out)) / len(framed)
    check(
        removed > 50.0,
        "a code payload under a truncated frame is still compressed",
        f"only {removed:.2f}% removed — the notice is being left in the body",
    )
    check(
        out.startswith("Chunk ID: e2e001\n"),
        "the frame itself comes back verbatim",
        out[:40],
    )
    for line in ("Warning: truncated output", "Total output lines: 1577"):
        check(line in out, f"the frame keeps {line!r}", out[:200])


def html_is_compressed_rather_than_waved_through() -> None:
    """HTML had no compressor: `strategy_for` had no arm for it.

    Detection was precise and nothing acted on it, so every HTML payload came
    back whole — 40 KB at 0.00% on a live codex session. It now routes to the
    log fold, which is the right shape for generated markup: the same element
    repeated with a number changed.
    """
    print("\nhtml")
    page = (
        "<!DOCTYPE html>\n<html>\n<head><title>Report</title></head>\n<body>\n"
        + "".join(
            '  <div class="row" id="r{i}"><span class="k">metric {i}</span>'
            '<span class="v">{v}</span></div>\n'.format(i=i, v=i * 7 % 1000)
            for i in range(600)
        )
        + "</body>\n</html>\n"
    )
    check(detect(page) == "html", "the page is detected as html", detect(page))
    out = compress_raw(page, "recoverable")
    removed = 100.0 * (len(page) - len(out)) / len(page)
    check(
        removed > 50.0,
        "a repetitive page is folded rather than waved through",
        f"only {removed:.2f}% removed",
    )
    check(
        "ref:k_" in out,
        "and the folded elements keep a handle, so their differences are fetchable",
        out[-200:],
    )
    # A page with nothing repeated has nothing to fold, and saying so is the
    # honest answer rather than a failure.
    unique = "<html>\n" + "".join(
        "<p>{}</p>\n".format("word%d " % i * (i % 7 + 1)) for i in range(200)
    )
    same = compress_raw(unique, "recoverable")
    check(
        len(same) <= len(unique),
        "a page with nothing repeated is never made larger",
        f"{len(unique)} -> {len(same)}",
    )


def a_generated_config_is_folded_rather_than_barely_touched() -> None:
    """The config route claims a payload and can remove almost nothing.

    Its transforms elide values one key at a time, which is right for a
    hand-written file and wrong for the generated kind an agent cats: 600
    repeating TOML blocks came back at 0.85%. Both readings are computed now
    and the shorter ships.
    """
    print("\ngenerated config")
    toml = "".join(
        "[worker.pool_{i}]\nsize = {a}\ntimeout_ms = {b}\nretries = {c}\n"
        'endpoint = "https://svc-{d}.internal:8443"\n\n'.format(
            i=i, a=i % 16 + 1, b=1000 + i % 900, c=i % 5, d=i % 30
        )
        for i in range(400)
    )
    check(detect(toml) == "config", "the payload is detected as config", detect(toml))
    out = compress_raw(toml, "recoverable")
    removed = 100.0 * (len(toml) - len(out)) / len(toml)
    check(
        removed > 60.0,
        "a generated config is folded rather than barely touched",
        f"only {removed:.2f}% removed",
    )
    check(
        "ref:k_" in out,
        "and what the fold removed stays fetchable",
        out[-200:],
    )


def generated_text_folds_on_its_template_not_only_on_exact_repeats() -> None:
    """A plain-text fold used to match lines byte for byte and nothing else.

    Right for prose, wrong for generated text: a markdown guide of near-identical
    fenced blocks came back at 7.15%. Both identities are computed now and the
    shorter ships, with exact winning ties so prose is untouched.
    """
    print("\ngenerated text")
    guide = "".join(
        "### Step {i}\n\nRun the helper and check the result.\n\n```python\n".format(i=i)
        + "".join(
            "    value_{k} = transform(records, {k}, offset={o})\n".format(k=k, o=i * k)
            for k in range(26)
        )
        + "```\n\n"
        for i in range(60)
    )
    out = compress_raw(guide, "recoverable")
    removed = 100.0 * (len(guide) - len(out)) / len(guide)
    check(
        removed > 60.0,
        "generated text folds on its template",
        f"only {removed:.2f}% removed — the fold is matching lines exactly",
    )
    check("ref:k_" in out, "and the values it normalised stay fetchable", out[-200:])

    # Prose whose lines do not repeat is not folded into something shorter and
    # wronger. Exact wins ties, so this is the property that ordering buys.
    prose = "".join(
        "The collector keeps a bounded queue and drops the oldest event number {i} "
        "when the writer falls behind, which must never become backpressure.\n".format(i=i)
        for i in range(200)
    )
    folded = compress_raw(prose, "recoverable")
    check(
        len(folded) <= len(prose),
        "prose is never made larger",
        f"{len(prose)} -> {len(folded)}",
    )


def json_behind_a_harness_frame_is_still_json() -> None:
    """`try_json` gives up on the first byte, and a framed payload never opens `[`.

    Every harness stamps a frame, so a valid document was being called `text`.
    The compressed bytes rarely move — the mixed segmenter finds the span
    either way — but a detector that answers `text` for a JSON array sends
    whoever is reading it somewhere wrong.
    """
    print("\njson behind a frame")
    body = json.dumps(
        [{"id": i, "name": f"item-{i}", "team": f"team-{i % 9}"} for i in range(300)],
        indent=2,
    )
    framed = (
        "Chunk ID: e2e002\n"
        "Wall time: 0.0000 seconds\n"
        "Process exited with code 0\n"
        "Original token count: 7309\n"
        "Output:\n" + body
    )
    check(detect(body) == "json_array", "the bare document is json", detect(body))
    check(
        detect(framed) == "json_array",
        "and so is the same document behind a harness frame",
        detect(framed),
    )
    out = compress_raw(framed, "recoverable")
    check(
        out.startswith("Chunk ID: e2e002\n"),
        "the frame still comes back verbatim",
        out[:40],
    )
    check(len(out) < len(framed), "and the body is compressed", f"{len(framed)} -> {len(out)}")


def efficiency(floors: dict) -> None:
    """Compression per detected type, through the HTTP surface, in every mode.

    `make bench` measures the engine; this measures a deployment. The two
    should agree closely, and a gap between them is worth knowing about because
    it lives in the walkers or the serialization rather than in a compressor.
    """
    print("\ncompression efficiency (chars removed, by detected type)")
    if not os.path.exists(CORPUS):
        # A failure, not a note. compose.yaml always mounts the corpus, so its
        # absence is a broken harness, and as a note it turned every floor in
        # floors.json into something the suite passed without measuring.
        check(False, "the corpus is mounted", f"nothing at {CORPUS}; no floor was measured")
        return

    payloads = []
    with gzip.open(CORPUS, "rt") as handle:
        for line in handle:
            record = json.loads(line)
            content = record.get("content")
            if isinstance(content, str) and content:
                payloads.append(content)

    totals: dict[str, dict[str, list[int]]] = defaultdict(
        lambda: {mode: [0, 0] for mode in MODES}
    )
    counts: dict[str, int] = defaultdict(int)
    # The same payloads grouped by size: a regression confined to one band is
    # invisible in the aggregate. Boundaries match `size_bands` in the bench.
    # There is no band above 32 KB because the harness truncates tool output at
    # roughly 40 KB, so production has no payload larger than that — the tail
    # this once had a band for turned out to be base64 image blocks, which the
    # wire walker never offers to the engine at all.
    bands: dict[str, dict[str, list[int]]] = defaultdict(
        lambda: {mode: [0, 0] for mode in MODES}
    )
    band_counts: dict[str, int] = defaultdict(int)
    for content in payloads:
        kind = detect(content)
        counts[kind] += 1
        n = len(content)
        band = "<8k" if n < 8192 else "8k-32k" if n < 32768 else ">=32k"
        band_counts[band] += 1
        for mode in MODES:
            out = compress_raw(content, mode)
            for bucket in (totals[kind][mode], bands[band][mode]):
                bucket[0] += n
                bucket[1] += len(out)

    print(f"  {'type':<16}{'n':>5}  " + "".join(f"{m:>14}" for m in MODES))
    for kind in sorted(totals):
        row = f"  {kind:<16}{counts[kind]:>5}  "
        for mode in MODES:
            chars_in, chars_out = totals[kind][mode]
            pct = 100.0 * (chars_in - chars_out) / chars_in if chars_in else 0.0
            row += f"{pct:>13.2f}%"
        print(row)

    overall = {mode: [0, 0] for mode in MODES}
    for kind in totals:
        for mode in MODES:
            overall[mode][0] += totals[kind][mode][0]
            overall[mode][1] += totals[kind][mode][1]
    row = f"  {'ALL':<16}{len(payloads):>5}  "
    for mode in MODES:
        chars_in, chars_out = overall[mode]
        pct = 100.0 * (chars_in - chars_out) / chars_in if chars_in else 0.0
        row += f"{pct:>13.2f}%"
    print("\033[1m" + row + "\033[0m")

    order = ["<8k", "8k-32k", ">=32k"]
    print(f"\n  {'size':<16}{'n':>5}  " + "".join(f"{m:>14}" for m in MODES))
    for band in order:
        if band not in bands:
            continue
        row = f"  {band:<16}{band_counts[band]:>5}  "
        for mode in MODES:
            chars_in, chars_out = bands[band][mode]
            pct = 100.0 * (chars_in - chars_out) / chars_in if chars_in else 0.0
            row += f"{pct:>13.2f}%"
        print(row)

    print("\n  floors")
    for key, floor in sorted(floors.items()):
        kind, _, mode = key.partition("@")
        if mode not in MODES:
            check(False, f"floor {key} names a mode", f"not one of {', '.join(MODES)}")
            continue
        if kind == "ALL":
            chars_in, chars_out = overall[mode]
        elif kind.startswith("size:"):
            band = kind[len("size:"):]
            if band not in bands:
                check(False, f"{kind} @ {mode} >= {floor:.2f}%",
                      "the corpus produced no payload in this size band")
                continue
            chars_in, chars_out = bands[band][mode]
        elif kind in totals:
            chars_in, chars_out = totals[kind][mode]
        else:
            # A floor nothing was measured against has not been met. As a note
            # this let a detector that stopped recognising a type -- or a
            # /v1/detect that stopped answering -- retire every per-type floor
            # at once while the suite stayed green.
            check(False, f"{kind} @ {mode} >= {floor:.2f}%",
                  "the corpus produced no payload of this type")
            continue
        pct = 100.0 * (chars_in - chars_out) / chars_in if chars_in else 0.0
        check(pct >= floor, f"{kind} @ {mode} >= {floor:.2f}%", f"measured {pct:.2f}%")

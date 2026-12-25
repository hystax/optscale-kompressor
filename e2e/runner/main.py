#!/usr/bin/env python3
"""End-to-end checks against a running kompressor, from outside the process.

What this adds over `cargo test` and `scripts/smoke.sh`:

* **It asserts on the bytes the upstream received.** Every unit test in the
  workspace checks what the engine returned; none of them checks that the
  smaller body is what actually left the machine. The mock provider records
  each request and this reads them back.
* **It covers all three modes on the same payloads**, which is where the
  mode guarantees differ and where a change to one can quietly alter another.
* **It measures compression per detected type through the HTTP surface**, and
  fails on a floor. `make bench` measures the same thing by calling the engine
  directly; this measures it through serialization, the walkers and the wire,
  which is the number a deployment actually gets.
* **It runs the retrieve loop for real**, including the streamed relay, and
  checks the client never sees the tool call the proxy answered on its behalf.

Standard library only and no network beyond the compose bridge.
"""

import json
import os
import sys

from .checks import failures, notes, passed
from .efficiency import (
    a_generated_config_is_folded_rather_than_barely_touched,
    a_truncated_frame_does_not_defeat_the_parser,
    efficiency,
    generated_text_folds_on_its_template_not_only_on_exact_repeats,
    html_is_compressed_rather_than_waved_through,
    json_behind_a_harness_frame_is_still_json,
)
from .http import API, PROVIDER, wait_for
from .keep_warm import keep_warm
from .modes import (
    cross_turn_fold_needs_no_handle,
    declines_are_honest,
    never_larger_and_deterministic,
    proxy_flow_in_every_mode,
    strict_lossless_round_trips,
    subscription_routing,
    surfaces_answer,
    the_control_arm_forwards_unchanged_and_says_so,
)
from .refs import (
    a_flat_range_is_served_as_the_window_it_names,
    handles_are_never_dangling,
    refs_and_retrievals,
)
from .retrieve_loop import (
    a_stream_the_provider_does_not_label_is_still_relayed,
    retrieve_loops,
)

# Every section in the order it runs, with the row of `e2e/README.md`'s table
# that describes it. `scripts/docs/check.py` compares the two, so a section
# cannot be dropped, or added, without the table saying so.
SECTIONS = (
    (surfaces_answer, "Surfaces"),
    (proxy_flow_in_every_mode, "Proxy flow, per mode"),
    (subscription_routing, "Subscription routing"),
    (never_larger_and_deterministic, "Never larger, and deterministic"),
    (refs_and_retrievals, "Refs and retrievals"),
    (handles_are_never_dangling, "Mode guarantees"),
    (retrieve_loops, "The retrieve loop"),
    (a_flat_range_is_served_as_the_window_it_names, "Refs and retrievals"),
    (a_stream_the_provider_does_not_label_is_still_relayed, "A stream the provider does not label"),
    (a_truncated_frame_does_not_defeat_the_parser, "Content behind a frame"),
    (html_is_compressed_rather_than_waved_through, "HTML and generated text"),
    (a_generated_config_is_folded_rather_than_barely_touched, "HTML and generated text"),
    (generated_text_folds_on_its_template_not_only_on_exact_repeats, "HTML and generated text"),
    (the_control_arm_forwards_unchanged_and_says_so, "The control arm"),
    (json_behind_a_harness_frame_is_still_json, "Content behind a frame"),
    (cross_turn_fold_needs_no_handle, "The one elision without a handle"),
    (declines_are_honest, "Declines"),
    (keep_warm, "Keep-warm"),
    (strict_lossless_round_trips, "Strict lossless"),
    (efficiency, "Compression efficiency"),
)


def main() -> int:
    print("kompressor end-to-end suite")
    wait_for(f"{PROVIDER}/_health")
    wait_for(f"{API}/readyz")

    floors_path = os.path.join(os.path.dirname(__file__), "floors.json")
    with open(floors_path) as handle:
        floors = json.load(handle)["floors"]

    handles: dict = {}
    for section, _ in SECTIONS:
        if section is proxy_flow_in_every_mode:
            handles = section()
        elif section is refs_and_retrievals:
            section(handles.get("recoverable", []))
        elif section is efficiency:
            section(floors)
        else:
            section()

    for note in notes:
        print(f"\n  \033[33mnote\033[0m {note}")
    print(f"\n{len(SECTIONS)} sections, {len(passed) + len(failures)} checks")
    if failures:
        print(f"\n\033[31m{len(failures)} check(s) failed\033[0m")
        for failure in failures:
            print(f"  - {failure}")
        return 1
    print("\n\033[32mall good\033[0m")
    return 0


if __name__ == "__main__":
    sys.exit(main())
